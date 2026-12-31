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

//! Pipelined NNTP overview worker pool and batched SQLite writer.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use nnus_core::{CredentialSource, Epoch, GroupId, ServerId};
use nnus_nntp::{
    GroupInfo, MAX_IN_FLIGHT_DEFAULT, NntpConnectConfig, ServerPool,
    VerbAudit,
};
use nnus_store::{
    EpochRemapResult, GroupSyncState, OverviewRow, StoreReaderPool,
    StoreWriter, SyncRange, mid_hash,
};
use nnus_thread::stitch_overview_batch;
use roaring::RoaringBitmap;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use super::SyncConfig;
use super::ranges::{
    chunk_range, compute_missing_chunks, convert_raw_overview,
    pop_next_group,
};
use crate::SyncError;
use crate::nntp::runtime::SessionHandle;

const WORKER_STREAM_SLICE: usize = 5_000;
const BULK_RETHREAD_THRESHOLD: usize = 10_000;

pub(super) enum WriterMsg {
    Rows {
        rows: Vec<OverviewRow>,
    },
    MarkRanges {
        group: GroupId,
        kind: SyncRange,
        ranges: Vec<(u32, u32)>,
    },
    Watermarks {
        group: GroupId,
        active_low: Option<i64>,
        active_high: Option<i64>,
        active_count: Option<i64>,
        ov_low: Option<i64>,
        ov_high: Option<i64>,
    },
}

pub(super) struct WorkerOutcome {
    pub(super) groups_synced: usize,
    pub(super) rows_downloaded: usize,
    pub(super) wire_bytes: u64,
    pub(super) used_hdr_fallback: bool,
    pub(super) epoch_remaps: Vec<EpochRemapResult>,
    pub(super) audit: VerbAudit,
}

pub(super) struct WriterOutcome {
    pub(super) messages_inserted: usize,
    pub(super) group_articles_inserted: usize,
    pub(super) total_rows: usize,
    pub(super) used_incremental_stitch: bool,
    pub(super) missing_sparse: Vec<String>,
}

struct SyncWorkerCtx {
    connect_cfg: NntpConnectConfig,
    auth: Option<Arc<dyn CredentialSource>>,
    pool: Option<ServerPool>,
    overview_depth: u64,
    readers: StoreReaderPool,
    server: ServerId,
    queue: Arc<Mutex<VecDeque<String>>>,
    cancel: Arc<AtomicBool>,
    writer: StoreWriter,
    tx: mpsc::Sender<WriterMsg>,
    over_batch: u32,
    max_in_flight: usize,
    db_batch: usize,
}

type PendingWatermarkMap = HashMap<
    GroupId,
    (
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    ),
>;

pub(super) fn spawn_overview_writer(
    writer: StoreWriter,
    acct_id: ServerId,
    db_batch: usize,
    bulk_mode: bool,
    mut rx: mpsc::Receiver<WriterMsg>,
) -> tokio::task::JoinHandle<Result<WriterOutcome, SyncError>> {
    tokio::spawn(async move {
        let mut out = WriterOutcome {
            messages_inserted: 0,
            group_articles_inserted: 0,
            total_rows: 0,
            used_incremental_stitch: !bulk_mode,
            missing_sparse: Vec::new(),
        };
        let mut seen_real_h: HashSet<i64> = HashSet::new();
        let mut missing_ph: HashMap<i64, String> = HashMap::new();
        let mut pending: Vec<OverviewRow> =
            Vec::with_capacity(db_batch);
        let mut pending_marks: HashMap<
            (GroupId, SyncRange),
            Vec<(u32, u32)>,
        > = HashMap::new();
        let mut pending_watermarks: PendingWatermarkMap =
            HashMap::new();

        while let Some(msg) = rx.recv().await {
            match msg {
                WriterMsg::Rows { rows } => {
                    for r in rows {
                        out.total_rows += 1;
                        if bulk_mode
                            || out.total_rows
                                > BULK_RETHREAD_THRESHOLD
                        {
                            out.used_incremental_stitch = false;
                        }
                        seen_real_h.insert(r.mid_h);
                        missing_ph.remove(&r.mid_h);
                        for rm in &r.ref_mids {
                            let rh = mid_hash(rm);
                            if !seen_real_h.contains(&rh) {
                                missing_ph
                                    .entry(rh)
                                    .or_insert_with(|| rm.clone());
                            }
                        }
                        pending.push(r);
                        if pending.len() >= db_batch {
                            let batch = std::mem::replace(
                                &mut pending,
                                Vec::with_capacity(db_batch),
                            );
                            flush_rows_batch(
                                &writer,
                                acct_id,
                                batch,
                                out.used_incremental_stitch,
                                &mut out,
                            )
                            .await?;
                            flush_marks_and_watermarks(
                                &writer,
                                &mut pending_marks,
                                &mut pending_watermarks,
                            )
                            .await?;
                        }
                    }
                }
                WriterMsg::MarkRanges {
                    group,
                    kind,
                    ranges,
                } => {
                    pending_marks
                        .entry((group, kind))
                        .or_default()
                        .extend(ranges);
                }
                WriterMsg::Watermarks {
                    group,
                    active_low,
                    active_high,
                    active_count,
                    ov_low,
                    ov_high,
                } => {
                    pending_watermarks.insert(
                        group,
                        (
                            active_low,
                            active_high,
                            active_count,
                            ov_low,
                            ov_high,
                        ),
                    );
                }
            }
        }

        if !pending.is_empty() {
            flush_rows_batch(
                &writer,
                acct_id,
                pending,
                out.used_incremental_stitch,
                &mut out,
            )
            .await?;
        }
        flush_marks_and_watermarks(
            &writer,
            &mut pending_marks,
            &mut pending_watermarks,
        )
        .await?;
        if !out.used_incremental_stitch {
            out.missing_sparse = missing_ph.into_values().collect();
        }
        Ok(out)
    })
}

pub(super) fn spawn_overview_workers(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    cfg: &SyncConfig,
    connect_cfg: &NntpConnectConfig,
    acct_id: ServerId,
    groups: Vec<String>,
    tx: mpsc::Sender<WriterMsg>,
) -> JoinSet<Result<WorkerOutcome, SyncError>> {
    let group_count = groups.len();
    let queue = Arc::new(Mutex::new(VecDeque::from(groups)));
    let cancel = Arc::new(AtomicBool::new(false));
    let pool_cap = cfg
        .pool
        .as_ref()
        .map_or(cfg.max_conns, ServerPool::max_conns);
    let n_workers = cfg
        .max_conns
        .min(pool_cap)
        .clamp(1, 8)
        .min(group_count.max(1));
    let over_batch = cfg.over_batch_size.clamp(100, 2_000);
    let max_in_flight =
        cfg.max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);
    let stream_slice =
        cfg.db_batch_size.clamp(100, WORKER_STREAM_SLICE);

    let mut workers = JoinSet::new();
    for _ in 0..n_workers {
        let cancel_err = Arc::clone(&cancel);
        let ctx = SyncWorkerCtx {
            connect_cfg: connect_cfg.clone(),
            auth: cfg.auth.clone(),
            pool: cfg.pool.clone(),
            overview_depth: cfg.overview_depth,
            readers: readers.clone(),
            server: acct_id,
            queue: Arc::clone(&queue),
            cancel: Arc::clone(&cancel),
            writer: writer.clone(),
            tx: tx.clone(),
            over_batch,
            max_in_flight,
            db_batch: stream_slice,
        };
        workers.spawn(async move {
            let res = run_sync_worker(ctx).await;
            if res.is_err() {
                cancel_err.store(true, Ordering::Relaxed);
            }
            res
        });
    }
    drop(tx);
    workers
}

async fn flush_rows_batch(
    writer: &StoreWriter,
    server: ServerId,
    rows: Vec<OverviewRow>,
    incremental_stitch: bool,
    out: &mut WriterOutcome,
) -> Result<(), SyncError> {
    let w = writer.clone();
    let (msgs, mems) = tokio::task::spawn_blocking(move || {
        if incremental_stitch {
            let imp = w.import_overviews(server, rows.clone())?;
            let _ = stitch_overview_batch(&w, server, &rows)?;
            Ok::<(usize, usize), SyncError>((
                imp.messages_inserted,
                imp.group_articles_inserted,
            ))
        } else {
            let imp = w.import_overviews(server, rows)?;
            Ok((imp.messages_inserted, imp.group_articles_inserted))
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;
    out.messages_inserted += msgs;
    out.group_articles_inserted += mems;
    Ok(())
}

async fn flush_marks_and_watermarks(
    writer: &StoreWriter,
    pending_marks: &mut HashMap<
        (GroupId, SyncRange),
        Vec<(u32, u32)>,
    >,
    pending_watermarks: &mut PendingWatermarkMap,
) -> Result<(), SyncError> {
    if pending_marks.is_empty() && pending_watermarks.is_empty() {
        return Ok(());
    }
    let marks = std::mem::take(pending_marks);
    let wms = std::mem::take(pending_watermarks);
    let w = writer.clone();
    tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
        for ((group, kind), ranges) in marks {
            w.mark_group_ranges(group, kind, ranges)?;
        }
        for (group, (sl, sh, sc, ol, oh)) in wms {
            w.update_group_watermarks(group, sl, sh, sc, ol, oh)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;
    Ok(())
}

async fn run_sync_worker(
    ctx: SyncWorkerCtx,
) -> Result<WorkerOutcome, SyncError> {
    let mut outcome = WorkerOutcome {
        groups_synced: 0,
        rows_downloaded: 0,
        wire_bytes: 0,
        used_hdr_fallback: false,
        epoch_remaps: Vec::new(),
        audit: VerbAudit::default(),
    };

    if ctx.cancel.load(Ordering::Relaxed) {
        return Ok(outcome);
    }
    let Some(mut cur_group) = pop_next_group(&ctx.queue) else {
        return Ok(outcome);
    };

    let mut sess = Some(
        SessionHandle::open(
            &ctx.connect_cfg,
            ctx.auth.as_ref(),
            ctx.pool.as_ref(),
        )
        .await?,
    );

    loop {
        if ctx.cancel.load(Ordering::Relaxed) {
            break;
        }
        let s = sess.take().ok_or_else(|| {
            SyncError::Task("missing NNTP session handle".to_owned())
        })?;
        let (s, keep_going) =
            sync_one_group(&ctx, s, &cur_group, &mut outcome).await?;
        sess = Some(s);
        if !keep_going {
            break;
        }
        outcome.groups_synced += 1;

        match pop_next_group(&ctx.queue) {
            Some(next) => cur_group = next,
            None => break,
        }
    }

    if let Some(s) = sess {
        outcome.audit = s.finish().await?;
    }
    Ok(outcome)
}

async fn sync_one_group(
    ctx: &SyncWorkerCtx,
    sess: SessionHandle,
    cur_group: &str,
    outcome: &mut WorkerOutcome,
) -> Result<(SessionHandle, bool), SyncError> {
    let (mut sess, gi) =
        select_group_with_retry(ctx, sess, cur_group).await?;
    let (gid, mut state) =
        load_group_sync_state(ctx, cur_group).await?;

    if state.ov_high > 0 && gi.high < state.ov_high as u64 {
        handle_epoch_remap(
            ctx, &mut sess, gid, &gi, &mut state, outcome,
        )
        .await?;
    }

    record_server_gone(ctx, gid, &gi, &mut state).await?;
    let (chunks, window_floor) = compute_sync_chunks(
        &gi,
        &state,
        ctx.overview_depth,
        ctx.over_batch,
    );

    let (min_synced, max_synced) = stream_overview_waves(
        ctx,
        &mut sess,
        WaveStreamTarget {
            gid,
            group_name: cur_group,
            chunks: &chunks,
            init_min: state.ov_low.or(window_floor),
            init_max: state.ov_high,
        },
        outcome,
    )
    .await?;

    if ctx.cancel.load(Ordering::Relaxed) {
        return Ok((sess, false));
    }

    ctx.tx
        .send(WriterMsg::Watermarks {
            group: gid,
            active_low: Some(gi.low as i64),
            active_high: Some(gi.high as i64),
            active_count: Some(gi.count as i64),
            ov_low: min_synced,
            ov_high: Some(max_synced.max(gi.high as i64)),
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))?;
    Ok((sess, true))
}

async fn select_group_with_retry(
    ctx: &SyncWorkerCtx,
    mut sess: SessionHandle,
    group: &str,
) -> Result<(SessionHandle, GroupInfo), SyncError> {
    match sess.conn_mut()?.select_group(group).await {
        Ok(info) => Ok((sess, info)),
        Err(err)
            if sess.is_reused_pooled()
                && ServerPool::is_retryable_error(&err) =>
        {
            let mut fresh = sess
                .reopen_fresh(
                    &ctx.connect_cfg,
                    ctx.auth.as_ref(),
                    ctx.pool.as_ref(),
                )
                .await?;
            let info = fresh.conn_mut()?.select_group(group).await?;
            Ok((fresh, info))
        }
        Err(err) => Err(err.into()),
    }
}

async fn load_group_sync_state(
    ctx: &SyncWorkerCtx,
    group: &str,
) -> Result<(GroupId, GroupSyncState), SyncError> {
    let w = ctx.writer.clone();
    let rp = ctx.readers.clone();
    let srv = ctx.server;
    let gname = group.to_owned();
    tokio::task::spawn_blocking(move || -> Result<_, SyncError> {
        let gid = w.ensure_group(srv, &gname, 0)?;
        let st = rp.with_reader(|r| r.group_sync_state(gid))?;
        Ok((gid, st))
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

async fn handle_epoch_remap(
    ctx: &SyncWorkerCtx,
    sess: &mut SessionHandle,
    gid: GroupId,
    gi: &GroupInfo,
    state: &mut GroupSyncState,
    outcome: &mut WorkerOutcome,
) -> Result<(), SyncError> {
    let new_epoch = Epoch::new(state.epoch + 1);
    let remap_ranges = if gi.high > 0 && gi.high >= gi.low {
        chunk_range(
            gi.low.max(1) as u32,
            gi.high as u32,
            ctx.over_batch,
        )
    } else {
        Vec::new()
    };
    let (pairs, nb) = sess
        .conn_mut()?
        .hdr_field_pipelined(
            "Message-ID",
            &remap_ranges,
            ctx.max_in_flight,
        )
        .await?;
    outcome.wire_bytes += nb;

    let remap = tokio::task::spawn_blocking({
        let w = ctx.writer.clone();
        move || w.remap_group_epoch(gid, new_epoch, pairs)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;
    outcome.epoch_remaps.push(remap);

    state.epoch = new_epoch.get();
    state.active_low = None;
    state.ov_low = None;
    state.ov_high = 0;
    state.ov_synced = RoaringBitmap::new();
    state.server_gone = RoaringBitmap::new();
    Ok(())
}

async fn record_server_gone(
    ctx: &SyncWorkerCtx,
    gid: GroupId,
    gi: &GroupInfo,
    state: &mut GroupSyncState,
) -> Result<(), SyncError> {
    if let Some(prev_low) = state.active_low
        && gi.low > prev_low as u64
        && gi.low > 1
    {
        let gone_lo = prev_low.max(1) as u32;
        let gone_hi = (gi.low - 1) as u32;
        if gone_lo <= gone_hi {
            ctx.tx
                .send(WriterMsg::MarkRanges {
                    group: gid,
                    kind: SyncRange::ServerGone,
                    ranges: vec![(gone_lo, gone_hi)],
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))?;
            state.server_gone.insert_range(gone_lo..=gone_hi);
        }
    }
    Ok(())
}

fn compute_sync_chunks(
    gi: &GroupInfo,
    state: &GroupSyncState,
    overview_depth: u64,
    over_batch: u32,
) -> (Vec<(u32, u32)>, Option<i64>) {
    if state.ov_high == 0
        && overview_depth > 0
        && gi.high > 0
        && gi.high >= gi.low
    {
        let span = overview_depth.saturating_sub(1);
        let win_lo = gi.high.saturating_sub(span).max(gi.low).max(1);
        let lo_u32 = u32::try_from(win_lo).unwrap_or(u32::MAX);
        let hi_u32 = u32::try_from(gi.high).unwrap_or(u32::MAX);
        (
            chunk_range(lo_u32, hi_u32, over_batch),
            Some(i64::from(lo_u32)),
        )
    } else {
        (
            compute_missing_chunks(
                gi.low,
                gi.high,
                state.ov_low,
                state.ov_high,
                &state.ov_synced,
                &state.server_gone,
                over_batch,
            ),
            None,
        )
    }
}

struct WaveStreamTarget<'a> {
    gid: GroupId,
    group_name: &'a str,
    chunks: &'a [(u32, u32)],
    init_min: Option<i64>,
    init_max: i64,
}

async fn stream_overview_waves(
    ctx: &SyncWorkerCtx,
    sess: &mut SessionHandle,
    target: WaveStreamTarget<'_>,
    outcome: &mut WorkerOutcome,
) -> Result<(Option<i64>, i64), SyncError> {
    let mut min_synced = target.init_min;
    let mut max_synced = target.init_max;

    for wave in target.chunks.chunks(ctx.max_in_flight) {
        if ctx.cancel.load(Ordering::Relaxed) {
            break;
        }
        let out = sess
            .conn_mut()?
            .fetch_overviews(wave, ctx.max_in_flight)
            .await?;
        outcome.wire_bytes += out.wire_bytes;
        outcome.used_hdr_fallback |= out.used_hdr_fallback;
        outcome.rows_downloaded += out.rows.len();

        if let (Some(&(lo, _)), Some(&(_, hi))) =
            (wave.first(), wave.last())
        {
            min_synced = Some(match min_synced {
                Some(prev) => prev.min(i64::from(lo)),
                None => i64::from(lo),
            });
            max_synced = max_synced.max(i64::from(hi));
        }

        let mut batch_buf: Vec<OverviewRow> =
            Vec::with_capacity(ctx.db_batch);
        for raw_ov in out.rows {
            if let Some(row) =
                convert_raw_overview(target.group_name, raw_ov)
            {
                batch_buf.push(row);
                if batch_buf.len() >= ctx.db_batch {
                    let send_rows = std::mem::replace(
                        &mut batch_buf,
                        Vec::with_capacity(ctx.db_batch),
                    );
                    ctx.tx
                        .send(WriterMsg::Rows { rows: send_rows })
                        .await
                        .map_err(|e| {
                            SyncError::Task(e.to_string())
                        })?;
                }
            }
        }
        if !batch_buf.is_empty() {
            ctx.tx
                .send(WriterMsg::Rows { rows: batch_buf })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))?;
        }
        ctx.tx
            .send(WriterMsg::MarkRanges {
                group: target.gid,
                kind: SyncRange::OvSynced,
                ranges: wave.to_vec(),
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))?;
    }
    Ok((min_synced, max_synced))
}
