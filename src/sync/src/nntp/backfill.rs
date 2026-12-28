// Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

// nnus is free software: you can redistribute it and/or modify it
// under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.

// nnus is distributed in the hope that it will be useful, but
// WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
// General Public License for more details.

// You should have received a copy of the GNU General Public License
// along with nnus.  If not, see <https://www.gnu.org/licenses/>.

//! Historical NNTP overview backfill and forgotten-header recovery.

use std::sync::Arc;

use nnus_core::CredentialSource;
use nnus_nntp::{
    DEFAULT_IO_TIMEOUT, MAX_IN_FLIGHT_DEFAULT, NntpConnectConfig,
    ServerPool, VerbAudit,
};
use nnus_store::{
    OverviewRow, StoreReaderPool, StoreWriter, SyncRange,
};
use nnus_thread::stitch_overview_batch;
use serde::Serialize;

use crate::SyncError;

use super::overview::{
    compress_nums_to_ranges, convert_raw_overview, missing_in_span,
};
use super::runtime::SessionHandle;

/// Configuration for [`backfill_nntp_group`].
#[derive(Debug, Clone)]
pub struct BackfillConfig {
    /// NNTP server `host:port` endpoint.
    pub endpoint: String,
    /// Server name in `meta.sqlite`.
    pub server_name: String,
    /// Newsgroup name to backfill.
    pub group: String,
    /// Maximum historical article numbers to pull downward from
    /// `ov_low - 1`.
    pub count: u32,
    /// Re-fetch `xflags.forgotten` headers instead of pulling older
    /// history below `ov_low`.
    pub refetch_forgotten: bool,
    /// Articles per `OVER` range command (default 1,000).
    pub over_batch_size: u32,
    /// Maximum pipelined in-flight commands (<= 64).
    pub max_in_flight: usize,
    /// Optional rich NNTP transport configuration.
    pub connect: Option<NntpConnectConfig>,
    /// Optional pluggable credential source.
    pub auth: Option<Arc<dyn CredentialSource>>,
    /// Optional shared per-server connection pool.
    pub pool: Option<ServerPool>,
}

impl BackfillConfig {
    fn effective_connect(
        &self,
    ) -> Result<NntpConnectConfig, SyncError> {
        if let Some(ref cfg) = self.connect {
            return Ok(cfg.clone());
        }
        let mut cfg = NntpConnectConfig::plain_endpoint(
            &self.endpoint,
            DEFAULT_IO_TIMEOUT,
        )?;
        cfg.server_name = self.server_name.clone();
        Ok(cfg)
    }
}

/// Summary returned by [`backfill_nntp_group`].
#[derive(Debug, Clone, Serialize)]
pub struct BackfillReport {
    /// Target newsgroup name.
    pub group: String,
    /// Overview rows fetched from the server.
    pub rows_fetched: usize,
    /// Forgotten headers restored (when `refetch_forgotten = true`).
    pub restored_forgotten: usize,
    /// Count of article numbers marked `server_gone`
    /// (`< active_low`).
    pub server_gone_marked: u64,
    /// Updated `group_info.ov_low` after backfill.
    pub new_ov_low: Option<i64>,
    /// True if backfill reached or crossed `active_low`.
    pub reached_srv_low: bool,
    /// Transmitted NNTP verb audit.
    pub audit: VerbAudit,
}

/// Backfill historical overviews below `ov_low` or re-fetch
/// `xflags.forgotten` headers in one newsgroup.
///
/// # Cancellation
///
/// Cancel-safe at batch boundaries: completed overview batches remain
/// durably stitched in SQLite, while an in-flight network batch is
/// discarded cleanly without leaving partial state.
///
/// # Errors
///
/// Returns [`SyncError`] on network, protocol, or store failure.
pub async fn backfill_nntp_group(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    cfg: &BackfillConfig,
) -> Result<BackfillReport, SyncError> {
    let over_batch = cfg.over_batch_size.clamp(100, 2_000);
    let max_in_flight =
        cfg.max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);

    let acct_cfg = serde_json::json!({
        "endpoint": cfg.endpoint,
    })
    .to_string();
    let (acct_id, gid, state, forgotten) =
        tokio::task::spawn_blocking({
            let w = writer.clone();
            let rp = readers.clone();
            let aname = cfg.server_name.clone();
            let gname = cfg.group.clone();
            let want_fg = cfg.refetch_forgotten;
            move || -> Result<_, SyncError> {
                let acct =
                    w.ensure_server("nntp", &aname, &acct_cfg)?;
                let gid = w.ensure_group(acct, &gname, 0)?;
                let (st, fg) = rp.with_reader(|r| {
                    let st = r.group_sync_state(gid)?;
                    let fg = if want_fg {
                        r.forgotten_nums(gid)?
                    } else {
                        Vec::new()
                    };
                    Ok((st, fg))
                })?;
                Ok((acct, gid, st, fg))
            }
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

    let connect_cfg = cfg.effective_connect()?;
    let mut sess = SessionHandle::open(
        &connect_cfg,
        cfg.auth.as_ref(),
        cfg.pool.as_ref(),
    )
    .await?;
    let gi = match sess.conn_mut()?.select_group(&cfg.group).await {
        Ok(info) => info,
        Err(err)
            if sess.is_reused_pooled()
                && ServerPool::is_retryable_error(&err) =>
        {
            sess = sess
                .reopen_fresh(
                    &connect_cfg,
                    cfg.auth.as_ref(),
                    cfg.pool.as_ref(),
                )
                .await?;
            sess.conn_mut()?.select_group(&cfg.group).await?
        }
        Err(err) => return Err(err.into()),
    };

    let mut rows_fetched = 0usize;
    let mut restored_forgotten = 0usize;
    let mut server_gone_marked = 0u64;
    let mut new_ov_low = state.ov_low;
    let mut reached_srv_low = false;

    if cfg.refetch_forgotten {
        let ranges = compress_nums_to_ranges(&forgotten, over_batch);
        for wave in ranges.chunks(max_in_flight) {
            let out = sess
                .conn_mut()?
                .fetch_overviews(wave, max_in_flight)
                .await?;
            rows_fetched += out.rows.len();
            let converted: Vec<OverviewRow> = out
                .rows
                .into_iter()
                .filter_map(|r| convert_raw_overview(&cfg.group, r))
                .collect();
            if !converted.is_empty() {
                let n = tokio::task::spawn_blocking({
                    let w = writer.clone();
                    move || -> Result<usize, SyncError> {
                        let c = w.restore_forgotten_overviews(
                            converted.clone(),
                        )?;
                        if c > 0 {
                            let _ = stitch_overview_batch(
                                &w, acct_id, &converted,
                            )?;
                        }
                        Ok(c)
                    }
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))??;
                restored_forgotten += n;
            }
        }
    }
    if cfg.count > 0 {
        let hi_i64 = state
            .ov_low
            .map_or(gi.high as i64, |low| low.saturating_sub(1));
        let srv_lo = gi.low as i64;
        if hi_i64 < 1 || hi_i64 < srv_lo {
            reached_srv_low = true;
            if hi_i64 >= 1 {
                let gone_lo =
                    (hi_i64 - i64::from(cfg.count) + 1).max(1) as u32;
                let gone_hi = hi_i64 as u32;
                if gone_lo <= gone_hi {
                    server_gone_marked =
                        u64::from(gone_hi - gone_lo) + 1;
                    tokio::task::spawn_blocking({
                        let w = writer.clone();
                        move || {
                            w.mark_group_ranges(
                                gid,
                                SyncRange::ServerGone,
                                vec![(gone_lo, gone_hi)],
                            )
                        }
                    })
                    .await
                    .map_err(|e| SyncError::Task(e.to_string()))??;
                }
            }
        } else {
            let want_lo = (hi_i64 - i64::from(cfg.count) + 1).max(1);
            if want_lo < srv_lo {
                reached_srv_low = true;
                let gone_lo = want_lo as u32;
                let gone_hi = (srv_lo - 1) as u32;
                if gone_lo <= gone_hi {
                    server_gone_marked =
                        u64::from(gone_hi - gone_lo) + 1;
                    tokio::task::spawn_blocking({
                        let w = writer.clone();
                        move || {
                            w.mark_group_ranges(
                                gid,
                                SyncRange::ServerGone,
                                vec![(gone_lo, gone_hi)],
                            )
                        }
                    })
                    .await
                    .map_err(|e| SyncError::Task(e.to_string()))??;
                }
            }
            let fetch_lo = want_lo.max(srv_lo) as u32;
            let fetch_hi = hi_i64.min(gi.high as i64) as u32;
            if fetch_lo <= fetch_hi {
                let chunks = missing_in_span(
                    fetch_lo,
                    fetch_hi,
                    &state.ov_synced,
                    &state.server_gone,
                    over_batch,
                );
                for wave in chunks.chunks(max_in_flight) {
                    let out = sess
                        .conn_mut()?
                        .fetch_overviews(wave, max_in_flight)
                        .await?;
                    rows_fetched += out.rows.len();
                    let converted: Vec<OverviewRow> = out
                        .rows
                        .into_iter()
                        .filter_map(|r| {
                            convert_raw_overview(&cfg.group, r)
                        })
                        .collect();
                    let wave_vec = wave.to_vec();
                    tokio::task::spawn_blocking({
                        let w = writer.clone();
                        move || -> Result<(), SyncError> {
                            if !converted.is_empty() {
                                let _ = w.import_overviews(
                                    acct_id,
                                    converted.clone(),
                                )?;
                                let _ = stitch_overview_batch(
                                    &w, acct_id, &converted,
                                )?;
                            }
                            w.mark_group_ranges(
                                gid,
                                SyncRange::OvSynced,
                                wave_vec,
                            )?;
                            Ok(())
                        }
                    })
                    .await
                    .map_err(|e| SyncError::Task(e.to_string()))??;
                }
                let lowered = i64::from(fetch_lo);
                new_ov_low = Some(match new_ov_low {
                    Some(prev) => prev.min(lowered),
                    None => lowered,
                });
                let new_ov_high =
                    state.ov_high.max(i64::from(fetch_hi));
                tokio::task::spawn_blocking({
                    let w = writer.clone();
                    move || {
                        w.update_group_watermarks(
                            gid,
                            Some(gi.low as i64),
                            Some(gi.high as i64),
                            Some(gi.count as i64),
                            new_ov_low,
                            Some(new_ov_high),
                        )
                    }
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))??;
            }
        }
    }

    let audit = sess.finish().await?;

    Ok(BackfillReport {
        group: cfg.group.clone(),
        rows_fetched,
        restored_forgotten,
        server_gone_marked,
        new_ov_low,
        reached_srv_low,
        audit,
    })
}
