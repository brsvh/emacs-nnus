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

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use nnus_core::{
    CredentialSource, Epoch, GroupId, ServerId, now_unix_secs,
};
use nnus_nntp::{
    Capabilities, DEFAULT_IO_TIMEOUT, MAX_IN_FLIGHT_DEFAULT,
    NntpConn, NntpConnectConfig, RawOverview, ServerPool, VerbAudit,
};
use nnus_store::{
    EpochRemapResult, LEVEL_SUBSCRIBED_MAX, OverviewRow,
    StoreReaderPool, StoreWriter, SyncRange, mid_hash,
};
use nnus_thread::{
    rethread, stitch_overview_batch, verify_thread_invariants,
};
use roaring::RoaringBitmap;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::SyncError;

use super::runtime::{ResolvedNntpServer, SessionHandle};

const DEFAULT_MAX_CONNS: usize = 4;
const DEFAULT_OVER_BATCH: u32 = 1_000;
const DEFAULT_DB_BATCH: usize = 25_000;
const WRITER_CHAN_CAP: usize = 4;
const WORKER_STREAM_SLICE: usize = 5_000;
const BULK_RETHREAD_THRESHOLD: usize = 10_000;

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

enum WriterMsg {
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

struct WorkerOutcome {
    groups_synced: usize,
    rows_downloaded: usize,
    wire_bytes: u64,
    used_hdr_fallback: bool,
    epoch_remaps: Vec<EpochRemapResult>,
    audit: VerbAudit,
}

struct WriterOutcome {
    messages_inserted: usize,
    group_articles_inserted: usize,
    total_rows: usize,
    used_incremental_stitch: bool,
    missing_sparse: Vec<String>,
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

    let now = now_unix_secs();
    let (caps, explicit_status, mut total_audit) =
        fetch_control_caps(cfg, &connect_cfg).await?;
    let has_xref = caps.overview_fmt.has_xref();
    let caps_json = serde_json::to_string(&caps)?;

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
    let bulk_mode =
        cfg.group.is_none() && groups.len() > 1 && existing_msgs == 0;

    let (tx, rx) = mpsc::channel::<WriterMsg>(WRITER_CHAN_CAP);
    let writer_handle = spawn_overview_writer(
        writer.clone(),
        acct_id,
        cfg.db_batch_size.max(100),
        bulk_mode,
        rx,
    );

    let net_start = Instant::now();
    let mut workers = spawn_overview_workers(
        writer,
        readers,
        cfg,
        &connect_cfg,
        acct_id,
        groups,
        tx,
    );

    let mut groups_synced = 0usize;
    let mut rows_downloaded = 0usize;
    let mut wire_bytes = 0u64;
    let mut used_hdr_fallback = false;
    let mut epoch_remaps = Vec::new();
    let mut worker_err: Option<SyncError> = None;

    while let Some(joined) = workers.join_next().await {
        match joined {
            Ok(Ok(res)) => {
                groups_synced += res.groups_synced;
                rows_downloaded += res.rows_downloaded;
                wire_bytes += res.wire_bytes;
                used_hdr_fallback |= res.used_hdr_fallback;
                epoch_remaps.extend(res.epoch_remaps);
                total_audit.merge(&res.audit);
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
    let network_secs = net_start.elapsed().as_secs_f64();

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

    let invariants_ok = tokio::task::spawn_blocking({
        let rp = readers.clone();
        move || -> Result<bool, SyncError> {
            let inv = rp.with_reader(|r| {
                verify_thread_invariants(r).map_err(|e| {
                    nnus_store::StoreError::InvalidInput(
                        e.to_string(),
                    )
                })
            })?;
            Ok(inv.ok)
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    Ok(OverviewSyncReport {
        endpoint: cfg.endpoint.clone(),
        server: cfg.server_name.clone(),
        groups_synced,
        rows_downloaded,
        messages_inserted: writer_out.messages_inserted,
        group_articles_inserted: writer_out.group_articles_inserted,
        wire_bytes,
        used_hdr_fallback,
        has_xref,
        epoch_remaps,
        network_secs,
        total_secs: total_start.elapsed().as_secs_f64(),
        invariants_ok,
        audit: total_audit,
    })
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

fn spawn_overview_writer(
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

fn spawn_overview_workers(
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

    let mut sess = SessionHandle::open(
        &ctx.connect_cfg,
        ctx.auth.as_ref(),
        ctx.pool.as_ref(),
    )
    .await?;

    loop {
        if ctx.cancel.load(Ordering::Relaxed) {
            break;
        }
        let gi = match sess.conn_mut()?.select_group(&cur_group).await
        {
            Ok(info) => info,
            Err(err)
                if sess.is_reused_pooled()
                    && ServerPool::is_retryable_error(&err) =>
            {
                sess = sess
                    .reopen_fresh(
                        &ctx.connect_cfg,
                        ctx.auth.as_ref(),
                        ctx.pool.as_ref(),
                    )
                    .await?;
                sess.conn_mut()?.select_group(&cur_group).await?
            }
            Err(err) => return Err(err.into()),
        };

        let (gid, mut state) = tokio::task::spawn_blocking({
            let w = ctx.writer.clone();
            let rp = ctx.readers.clone();
            let srv = ctx.server;
            let gname = cur_group.clone();
            move || -> Result<_, SyncError> {
                let gid = w.ensure_group(srv, &gname, 0)?;
                let st =
                    rp.with_reader(|r| r.group_sync_state(gid))?;
                Ok((gid, st))
            }
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

        // NNTP numbering reset (`high < ov_high`).
        if state.ov_high > 0 && gi.high < state.ov_high as u64 {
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
        }

        // Rising `active_low` -> `sync_range[ServerGone]`.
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

        // Compute missing ranges (sliding window on initial sync).
        let (chunks, window_floor) = if state.ov_high == 0
            && ctx.overview_depth > 0
            && gi.high > 0
            && gi.high >= gi.low
        {
            let span = ctx.overview_depth.saturating_sub(1);
            let win_lo =
                gi.high.saturating_sub(span).max(gi.low).max(1);
            let lo_u32 = u32::try_from(win_lo).unwrap_or(u32::MAX);
            let hi_u32 = u32::try_from(gi.high).unwrap_or(u32::MAX);
            (
                chunk_range(lo_u32, hi_u32, ctx.over_batch),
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
                    ctx.over_batch,
                ),
                None,
            )
        };

        let mut min_synced = state.ov_low.or(window_floor);
        let mut max_synced = state.ov_high;

        // Pipelined OVER (or HDR fallback) in waves.
        for wave in chunks.chunks(ctx.max_in_flight) {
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
                    convert_raw_overview(&cur_group, raw_ov)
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
                    group: gid,
                    kind: SyncRange::OvSynced,
                    ranges: wave.to_vec(),
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))?;
        }

        if ctx.cancel.load(Ordering::Relaxed) {
            break;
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

        outcome.groups_synced += 1;

        match pop_next_group(&ctx.queue) {
            Some(next) => cur_group = next,
            None => break,
        }
    }

    outcome.audit = sess.finish().await?;
    Ok(outcome)
}

pub(super) fn pop_next_group<T>(
    queue: &Mutex<VecDeque<T>>,
) -> Option<T> {
    let mut guard = queue.lock().ok()?;
    guard.pop_front()
}

pub(super) fn convert_raw_overview(
    group: &str,
    raw: RawOverview,
) -> Option<OverviewRow> {
    let subject = nnus_mime::decode_rfc2047_header(raw.subject);
    let from = nnus_mime::decode_rfc2047_header(raw.from);
    OverviewRow::from_fields(
        group,
        raw.num,
        subject,
        from,
        &raw.date,
        &raw.message_id,
        &raw.references,
        raw.bytes,
        raw.lines,
    )
}

pub(super) fn chunk_range(
    lo: u32,
    hi: u32,
    batch: u32,
) -> Vec<(u32, u32)> {
    if lo == 0 || lo > hi {
        return Vec::new();
    }
    let step = batch.max(1);
    let mut out = Vec::new();
    let mut cur = lo;
    while cur <= hi {
        let end = cur.saturating_add(step - 1).min(hi);
        out.push((cur, end));
        if end == u32::MAX {
            break;
        }
        cur = end + 1;
    }
    out
}

fn compute_missing_chunks(
    active_low: u64,
    active_high: u64,
    ov_low: Option<i64>,
    ov_high: i64,
    ov_synced: &RoaringBitmap,
    server_gone: &RoaringBitmap,
    batch: u32,
) -> Vec<(u32, u32)> {
    if active_high == 0 || active_low > active_high {
        return Vec::new();
    }
    let lo_u32 = active_low.max(1) as u32;
    let hi_u32 = active_high as u32;

    let mut out = Vec::new();

    if let Some(ol) = ov_low
        && ov_high >= ol
        && ov_high > 0
    {
        let gap_lo = (ol.max(1) as u32).max(lo_u32);
        let gap_hi = (ov_high as u32).min(hi_u32);
        if gap_lo <= gap_hi {
            out.extend(missing_in_span(
                gap_lo,
                gap_hi,
                ov_synced,
                server_gone,
                batch,
            ));
        }
    }

    let head_lo = if ov_high > 0 {
        ((ov_high as u32).saturating_add(1)).max(lo_u32)
    } else {
        lo_u32
    };
    if head_lo <= hi_u32 {
        out.extend(chunk_range(head_lo, hi_u32, batch));
    }

    out
}

pub(super) fn missing_in_span(
    lo: u32,
    hi: u32,
    ov_synced: &RoaringBitmap,
    server_gone: &RoaringBitmap,
    batch: u32,
) -> Vec<(u32, u32)> {
    if lo > hi {
        return Vec::new();
    }
    if ov_synced.is_empty() && server_gone.is_empty() {
        return chunk_range(lo, hi, batch);
    }
    let mut covered = RoaringBitmap::new();
    covered.insert_range(lo..=hi);
    covered -= ov_synced;
    covered -= server_gone;
    if covered.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut iter = covered.iter();
    let Some(mut run_start) = iter.next() else {
        return out;
    };
    let mut run_end = run_start;
    for n in iter {
        if n == run_end + 1 && (n - run_start + 1) <= batch {
            run_end = n;
        } else {
            out.push((run_start, run_end));
            run_start = n;
            run_end = n;
        }
    }
    out.push((run_start, run_end));
    out
}

pub(super) fn compress_nums_to_ranges(
    nums: &[u32],
    batch: u32,
) -> Vec<(u32, u32)> {
    if nums.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut run_start = nums[0];
    let mut run_end = nums[0];
    for &n in &nums[1..] {
        if n == run_end + 1 && (n - run_start + 1) <= batch {
            run_end = n;
        } else {
            out.push((run_start, run_end));
            run_start = n;
            run_end = n;
        }
    }
    out.push((run_start, run_end));
    out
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
