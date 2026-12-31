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

//! Pipelined NNTP overview synchronization, epoch remap, and range
//! gap arithmetic.

mod pipeline;
mod ranges;

use std::sync::Arc;
use std::time::Instant;

use nnus_core::{CredentialSource, GroupId, ServerId, now_unix_secs};
use nnus_nntp::{
    Capabilities, DEFAULT_IO_TIMEOUT, MAX_IN_FLIGHT_DEFAULT,
    NntpConn, NntpConnectConfig, ServerPool, VerbAudit,
};
use nnus_store::{
    EpochRemapResult, LEVEL_SUBSCRIBED_MAX, StoreReaderPool,
    StoreWriter,
};
use nnus_thread::{rethread, verify_thread_invariants};
use serde::Serialize;
use tokio::sync::mpsc;

use self::pipeline::{
    WorkerOutcome, WriterMsg, spawn_overview_workers,
    spawn_overview_writer,
};
pub(super) use self::ranges::{
    compress_nums_to_ranges, convert_raw_overview, missing_in_span,
};
use super::runtime::ResolvedNntpServer;
use crate::SyncError;

const DEFAULT_MAX_CONNS: usize = 4;
const DEFAULT_OVER_BATCH: u32 = 1_000;
const DEFAULT_DB_BATCH: usize = 25_000;
const WRITER_CHAN_CAP: usize = 4;

/// Configuration for [`sync_nntp_overviews`].
#[derive(Debug, Clone)]
pub struct SyncConfig {
    /// NNTP server `host:port` endpoint.
    pub endpoint: String,
    /// Server name in `meta.sqlite`.
    pub server_name: String,
    /// Optional single newsgroup name (`None` syncs subscribed
    /// `level <= 5` groups on this server; never pulls zombies).
    pub group: Option<String>,
    /// Maximum concurrent NNTP connections (default 4, capped 1..=8).
    pub max_conns: usize,
    /// Articles per `OVER` / `HDR` range command (default 1,000).
    pub over_batch_size: u32,
    /// Maximum pipelined in-flight commands per connection (<= 64).
    pub max_in_flight: usize,
    /// Overview rows per SQLite write transaction (default 25,000).
    pub db_batch_size: usize,
    /// Optional rich NNTP transport configuration (TLS, compression,
    /// auth mode); falls back to plain `endpoint` when `None`.
    pub connect: Option<NntpConnectConfig>,
    /// Optional pluggable credential source for authenticated
    /// servers.
    pub auth: Option<Arc<dyn CredentialSource>>,
    /// Optional shared per-server connection pool (reuses warm
    /// sockets and enforces per-server concurrency limits).
    pub pool: Option<ServerPool>,
    /// Optional redacted JSON configuration to upsert into SQLite
    /// `server.config` via `ON CONFLICT(name) DO UPDATE`.
    pub server_config_json: Option<String>,
    /// Initial overview sliding window depth (`0` = unlimited).
    pub overview_depth: u64,
}

impl SyncConfig {
    /// Build a [`SyncConfig`] with default plain-TCP pipelining
    /// parameters.
    #[must_use]
    pub fn new(
        endpoint: impl Into<String>,
        server_name: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            server_name: server_name.into(),
            group: None,
            max_conns: DEFAULT_MAX_CONNS,
            over_batch_size: DEFAULT_OVER_BATCH,
            max_in_flight: MAX_IN_FLIGHT_DEFAULT,
            db_batch_size: DEFAULT_DB_BATCH,
            connect: None,
            auth: None,
            pool: None,
            server_config_json: None,
            overview_depth: 0,
        }
    }

    /// Build a [`SyncConfig`] from a resolved `config.toml` or
    /// database server descriptor.
    #[must_use]
    pub fn from_resolved(
        resolved: &ResolvedNntpServer,
        pool: Option<ServerPool>,
    ) -> Self {
        Self {
            endpoint: resolved.endpoint(),
            server_name: resolved.server_name.clone(),
            group: None,
            max_conns: resolved.max_conns,
            over_batch_size: DEFAULT_OVER_BATCH,
            max_in_flight: MAX_IN_FLIGHT_DEFAULT,
            db_batch_size: DEFAULT_DB_BATCH,
            connect: Some(resolved.connect.clone()),
            auth: resolved.auth.clone(),
            pool,
            server_config_json: Some(
                resolved.redacted_config_json.clone(),
            ),
            overview_depth: resolved.overview_depth,
        }
    }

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

/// Summary returned by [`sync_nntp_overviews`].
#[derive(Debug, Clone, Serialize)]
pub struct OverviewSyncReport {
    /// Target NNTP endpoint.
    pub endpoint: String,
    /// Server name in `meta.sqlite`.
    pub server: String,
    /// Number of groups synchronized.
    pub groups_synced: usize,
    /// Total overview rows downloaded from the server.
    pub rows_downloaded: usize,
    /// Newly inserted `article` rows.
    pub messages_inserted: usize,
    /// Newly inserted `group_article` rows.
    pub group_articles_inserted: usize,
    /// Total raw wire payload bytes received.
    pub wire_bytes: u64,
    /// Whether any connection fell back from `OVER` to `HDR`.
    pub used_hdr_fallback: bool,
    /// Whether `OVERVIEW.FMT` advertised `Xref`.
    pub has_xref: bool,
    /// Number of group numbering resets (`epoch += 1`) executed.
    pub epoch_remaps: Vec<EpochRemapResult>,
    /// Pure network worker completion time (seconds).
    pub network_secs: f64,
    /// End-to-end wall time including SQLite + threading (seconds).
    pub total_secs: f64,
    /// Post-sync thread invariant check result.
    pub invariants_ok: bool,
    /// Combined transmitted NNTP verb audit across all connections.
    pub audit: VerbAudit,
}

/// Synchronize NNTP overview headers using pipelined `OVER` (with
/// automatic `HDR` fallback, Linux `TCP_QUICKACK`, numbering-reset
/// epoch remap, `overview_depth` sliding window, and thread
/// stitching).
///
/// When `cfg.group` is `None`, only subscribed groups (`level <= 5`)
/// belonging to `cfg.server_name` are synchronized; zombie
/// (`level = 8`) groups discovered by `sync_nntp_active_list` are
/// never pulled automatically.
///
/// # Cancellation
///
/// Cancel-safe at overview batch boundaries: committed batches remain
/// stitched with valid `sync_range` watermarks so subsequent syncs
/// resume cleanly; dropping mid-fetch discards dirty pooled sockets.
///
/// # Errors
///
/// Returns [`SyncError`] on network, protocol, store, or thread
/// failure.
pub async fn sync_nntp_overviews(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    cfg: &SyncConfig,
) -> Result<OverviewSyncReport, SyncError> {
    let total_start = Instant::now();
    let connect_cfg = cfg.effective_connect()?;
    let (acct_id, groups, explicit_gid) =
        resolve_sync_targets(writer, readers, cfg).await?;

    if groups.is_empty() {
        return Ok(empty_sync_report(cfg, total_start));
    }

    let (caps, explicit_status, mut total_audit) =
        fetch_control_caps(cfg, &connect_cfg).await?;
    let has_xref = caps.overview_fmt.has_xref();
    let bulk_mode = record_caps_and_check_bulk(
        writer,
        readers,
        acct_id,
        &caps,
        explicit_gid,
        explicit_status,
        cfg.group.is_none() && groups.len() > 1,
    )
    .await?;

    let (tx, rx) = mpsc::channel::<WriterMsg>(WRITER_CHAN_CAP);
    let writer_handle = spawn_overview_writer(
        writer.clone(),
        acct_id,
        cfg.db_batch_size.max(100),
        bulk_mode,
        rx,
    );

    let net_start = Instant::now();
    let workers = spawn_overview_workers(
        writer,
        readers,
        cfg,
        &connect_cfg,
        acct_id,
        groups,
        tx,
    );
    let (combined, worker_err) =
        collect_worker_outcomes(workers).await;
    let network_secs = net_start.elapsed().as_secs_f64();
    total_audit.merge(&combined.audit);

    let writer_out = writer_handle
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

    // Finalize bulk threading whenever unstitched rows committed,
    // even if a worker failed partway through.
    if !writer_out.used_incremental_stitch
        && writer_out.total_rows > 0
    {
        finalize_bulk_rethread(
            writer,
            readers,
            cfg,
            writer_out.missing_sparse,
        )
        .await?;
    }

    if let Some(err) = worker_err {
        return Err(err);
    }

    let invariants_ok = check_thread_invariants(readers).await?;
    Ok(OverviewSyncReport {
        endpoint: cfg.endpoint.clone(),
        server: cfg.server_name.clone(),
        groups_synced: combined.groups_synced,
        rows_downloaded: combined.rows_downloaded,
        messages_inserted: writer_out.messages_inserted,
        group_articles_inserted: writer_out.group_articles_inserted,
        wire_bytes: combined.wire_bytes,
        used_hdr_fallback: combined.used_hdr_fallback,
        has_xref,
        epoch_remaps: combined.epoch_remaps,
        network_secs,
        total_secs: total_start.elapsed().as_secs_f64(),
        invariants_ok,
        audit: total_audit,
    })
}

async fn record_caps_and_check_bulk(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    acct_id: ServerId,
    caps: &Capabilities,
    explicit_gid: Option<GroupId>,
    explicit_status: Option<String>,
    multi_group: bool,
) -> Result<bool, SyncError> {
    let now = now_unix_secs();
    let caps_json = serde_json::to_string(caps)?;
    tokio::task::spawn_blocking({
        let w = writer.clone();
        move || -> Result<(), SyncError> {
            w.update_server_caps(acct_id, &caps_json)?;
            if let (Some(gid), Some(st)) =
                (explicit_gid, explicit_status)
            {
                w.update_group_active_status(gid, &st, now)?;
            }
            Ok(())
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    if !multi_group {
        return Ok(false);
    }
    let existing_msgs = tokio::task::spawn_blocking({
        let rp = readers.clone();
        move || -> Result<i64, SyncError> {
            Ok(rp.with_reader(|r| {
                r.with_conn(|c| {
                    Ok(c.query_row(
                        "SELECT COUNT(*) FROM article",
                        [],
                        |row| row.get(0),
                    )?)
                })
            })?)
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;
    Ok(existing_msgs == 0)
}

async fn collect_worker_outcomes(
    mut workers: tokio::task::JoinSet<
        Result<WorkerOutcome, SyncError>,
    >,
) -> (WorkerOutcome, Option<SyncError>) {
    let mut combined = WorkerOutcome {
        groups_synced: 0,
        rows_downloaded: 0,
        wire_bytes: 0,
        used_hdr_fallback: false,
        epoch_remaps: Vec::new(),
        audit: VerbAudit::default(),
    };
    let mut worker_err: Option<SyncError> = None;

    while let Some(joined) = workers.join_next().await {
        match joined {
            Ok(Ok(res)) => {
                combined.groups_synced += res.groups_synced;
                combined.rows_downloaded += res.rows_downloaded;
                combined.wire_bytes += res.wire_bytes;
                combined.used_hdr_fallback |= res.used_hdr_fallback;
                combined.epoch_remaps.extend(res.epoch_remaps);
                combined.audit.merge(&res.audit);
            }
            Ok(Err(err)) => {
                if worker_err.is_none() {
                    worker_err = Some(err);
                }
            }
            Err(err) => {
                if worker_err.is_none() && !err.is_cancelled() {
                    worker_err =
                        Some(SyncError::Task(err.to_string()));
                }
            }
        }
    }
    (combined, worker_err)
}

async fn check_thread_invariants(
    readers: &StoreReaderPool,
) -> Result<bool, SyncError> {
    let rp = readers.clone();
    tokio::task::spawn_blocking(move || -> Result<bool, SyncError> {
        let inv = rp.with_reader(|r| {
            verify_thread_invariants(r).map_err(|e| {
                nnus_store::StoreError::InvalidInput(e.to_string())
            })
        })?;
        Ok(inv.ok)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

fn empty_sync_report(
    cfg: &SyncConfig,
    total_start: Instant,
) -> OverviewSyncReport {
    OverviewSyncReport {
        endpoint: cfg.endpoint.clone(),
        server: cfg.server_name.clone(),
        groups_synced: 0,
        rows_downloaded: 0,
        messages_inserted: 0,
        group_articles_inserted: 0,
        wire_bytes: 0,
        used_hdr_fallback: false,
        has_xref: false,
        epoch_remaps: Vec::new(),
        network_secs: 0.0,
        total_secs: total_start.elapsed().as_secs_f64(),
        invariants_ok: true,
        audit: VerbAudit::default(),
    }
}

async fn resolve_sync_targets(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    cfg: &SyncConfig,
) -> Result<(ServerId, Vec<String>, Option<GroupId>), SyncError> {
    let explicit_cfg = cfg.server_config_json.clone();
    let fallback_cfg = serde_json::json!({
        "endpoint": cfg.endpoint,
    })
    .to_string();
    let acct_id = tokio::task::spawn_blocking({
        let w = writer.clone();
        let name = cfg.server_name.clone();
        move || {
            if let Some(redacted) = explicit_cfg {
                w.upsert_server_config("nntp", &name, &redacted)
            } else {
                w.ensure_server("nntp", &name, &fallback_cfg)
            }
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    if let Some(ref g) = cfg.group {
        let gid = tokio::task::spawn_blocking({
            let w = writer.clone();
            let name = g.clone();
            move || w.ensure_group(acct_id, &name, 0)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;
        return Ok((acct_id, vec![g.clone()], Some(gid)));
    }

    let sub_groups = tokio::task::spawn_blocking({
        let rp = readers.clone();
        move || -> Result<Vec<String>, SyncError> {
            rp.with_reader(|r| {
                let mut list: Vec<_> = r
                    .group_list(LEVEL_SUBSCRIBED_MAX, false)?
                    .into_iter()
                    .filter(|g| g.server_id == acct_id.get())
                    .collect();
                list.sort_by(|a, b| {
                    let sa = a
                        .active_high
                        .unwrap_or(0)
                        .saturating_sub(a.active_low.unwrap_or(0));
                    let sb = b
                        .active_high
                        .unwrap_or(0)
                        .saturating_sub(b.active_low.unwrap_or(0));
                    sb.cmp(&sa).then_with(|| a.name.cmp(&b.name))
                });
                Ok(list.into_iter().map(|g| g.name).collect())
            })
            .map_err(SyncError::from)
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    Ok((acct_id, sub_groups, None))
}

async fn fetch_control_caps(
    cfg: &SyncConfig,
    connect_cfg: &NntpConnectConfig,
) -> Result<(Capabilities, Option<String>, VerbAudit), SyncError> {
    let explicit_name = cfg.group.clone();
    if let Some(ref p) = cfg.pool {
        let grp_pat = explicit_name;
        Ok(p.with_retry(move |conn| {
            let pat = grp_pat.clone();
            Box::pin(async move {
                let status = if let Some(ref g) = pat {
                    conn.list_active_wildmat(Some(g))
                        .await
                        .ok()
                        .and_then(|v| {
                            v.into_iter()
                                .find(|a| a.name == *g)
                                .map(|a| a.status)
                        })
                } else {
                    None
                };
                let caps = conn.capabilities().clone();
                let audit = conn.take_audit();
                Ok((caps, status, audit))
            })
        })
        .await?)
    } else {
        let mut ctrl = NntpConn::connect_readonly_configured(
            connect_cfg.clone(),
            cfg.auth.clone(),
        )
        .await?;
        let status = if let Some(ref g) = explicit_name {
            ctrl.list_active_wildmat(Some(g)).await.ok().and_then(
                |v| {
                    v.into_iter()
                        .find(|a| a.name == *g)
                        .map(|a| a.status)
                },
            )
        } else {
            None
        };
        let caps = ctrl.capabilities().clone();
        let audit = ctrl.quit().await?;
        Ok((caps, status, audit))
    }
}

async fn finalize_bulk_rethread(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    cfg: &SyncConfig,
    missing: Vec<String>,
) -> Result<(), SyncError> {
    let single_group = cfg.group.clone();
    let srv_name = (!cfg.server_name.is_empty())
        .then(|| cfg.server_name.clone());
    tokio::task::spawn_blocking({
        let w = writer.clone();
        let rp = readers.clone();
        move || -> Result<(), SyncError> {
            if !missing.is_empty() {
                w.ensure_sparse(missing)?;
            }
            let gid = if let Some(ref fname) = single_group {
                rp.with_reader(|r| {
                    r.resolve_group_on_server(
                        fname,
                        srv_name.as_deref(),
                    )
                })?
            } else {
                None
            };
            let _ = rethread(&w, gid)?;
            Ok(())
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use nnus_store::StoreReader;

    #[tokio::test]
    async fn early_error_leaves_shared_writer_healthy()
    -> std::result::Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-sync-early-err-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let readers = StoreReaderPool::new(db.clone(), 4);

        let mut cfg = SyncConfig::new("127.0.0.1:1", "dead-nntp");
        cfg.group = Some("comp.dead".to_owned());

        let err = sync_nntp_overviews(&writer, &readers, &cfg)
            .await
            .err()
            .ok_or_else(|| {
                "expected connection failure".to_owned()
            })?;
        assert!(
            matches!(err, SyncError::Nntp(_)),
            "unexpected error: {err}"
        );

        writer.shutdown().map_err(|e| e.to_string())?;
        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let v = reader.verify().map_err(|e| e.to_string())?;
        assert!(v.ok, "verify failed: {v:?}");
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
