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

//! Read-only NNTP benchmark runners (relocated to `nnusctl` next).

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use nnus_core::Aid;
use nnus_nntp::{
    ArticleResult, MAX_IN_FLIGHT_DEFAULT, NntpConn, VerbAudit,
};
use nnus_store::{PackMetaUpdate, StoreWriter};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use xxhash_rust::xxh3::xxh3_128;

use crate::SyncError;

use super::overview::{chunk_range, pop_next_group};
use super::roller::{CachePackRoller, pop_chunk};

const DEFAULT_ARTICLE_BATCH: usize = 400;
const BODY_CHANNEL_CAP: usize = 8;
const BODY_FLUSH_THRESHOLD: usize = 1000;

/// Default 5-group 195,207-article corpus plan for
/// `nnusctl bench nntp --read-only --suite bodies`.
const DEFAULT_BODY_BENCH_PLAN: [(&str, usize); 5] = [
    ("gmane.emacs.devel", 100_000),
    ("gmane.linux.ports.riscv", 30_000),
    ("comp.lang.c", 19_353),
    ("rec.arts.sf.written", 25_854),
    ("gmane.comp.lib.glibc.alpha", 20_000),
];

/// Summary returned by [`bench_nntp_overview_readonly`].
#[derive(Debug, Clone, Serialize)]
pub struct NntpBenchReport {
    /// Target NNTP endpoint.
    pub endpoint: String,
    /// Suite label (`"overview"`).
    pub suite: String,
    /// Number of groups scanned.
    pub groups_scanned: usize,
    /// Total overview rows read from the wire.
    pub rows: usize,
    /// Total raw wire payload bytes read.
    pub wire_bytes: u64,
    /// Wall clock seconds for pure network download.
    pub secs: f64,
    /// Effective overview lines per second.
    pub rows_per_sec: f64,
    /// Effective wire throughput in MiB/s.
    pub mib_per_sec: f64,
    /// True iff zero write/transfer verbs were emitted.
    pub strictly_readonly: bool,
    /// Combined verb audit across all connections.
    pub audit: VerbAudit,
}

/// Summary returned by [`bench_nntp_bodies_readonly`].
#[derive(Debug, Clone, Serialize)]
pub struct BodyBenchReport {
    /// Target NNTP endpoint.
    pub endpoint: String,
    /// Suite name (`"bodies"`).
    pub suite: String,
    /// Groups scanned.
    pub groups: usize,
    /// Articles fetched and stored in `.nnpk` + SQLite.
    pub articles: usize,
    /// Raw RFC 5322 bytes stored.
    pub raw_bytes: u64,
    /// Compressed bytes in `.nnpk`.
    pub comp_bytes: u64,
    /// Wall clock seconds.
    pub secs: f64,
    /// End-to-end articles per second.
    pub articles_per_sec: f64,
    /// End-to-end raw MiB/s.
    pub mib_per_sec: f64,
    /// True iff zero write/transfer verbs were emitted.
    pub strictly_readonly: bool,
    /// Combined verb audit.
    pub audit: VerbAudit,
}

/// Summary returned by [`bench_nntp_refer_readonly`].
#[derive(Debug, Clone, Serialize)]
pub struct ReferBenchReport {
    /// Target NNTP endpoint.
    pub endpoint: String,
    /// Suite name (`"refer"`).
    pub suite: String,
    /// Serial `ARTICLE <Message-ID>` probes attempted.
    pub samples: usize,
    /// Probes returning `220`.
    pub found: usize,
    /// Median serial latency in milliseconds.
    pub p50_ms: f64,
    /// P95 serial latency in milliseconds.
    pub p95_ms: f64,
    /// P99 serial latency in milliseconds.
    pub p99_ms: f64,
    /// True iff zero write/transfer verbs were emitted.
    pub strictly_readonly: bool,
    /// Combined verb audit.
    pub audit: VerbAudit,
}

/// Pure network-only read-only overview download benchmark against
/// `endpoint`.
///
/// # Errors
///
/// Returns [`SyncError`] on connection or protocol failure.
pub async fn bench_nntp_overview_readonly(
    endpoint: &str,
    group: Option<&str>,
    max_conns: usize,
    over_batch: u32,
    max_in_flight: usize,
) -> Result<NntpBenchReport, SyncError> {
    let mut ctrl =
        NntpConn::connect_readonly(endpoint.to_owned()).await?;
    let groups: Vec<(String, u64, u64)> = if let Some(g) = group {
        let gi = ctrl.select_group(g).await?;
        vec![(gi.name, gi.low, gi.high)]
    } else {
        let mut active = ctrl.list_active().await?;
        active.retain(|g| g.high > 0 && g.high >= g.low);
        active.sort_by(|a, b| {
            let sa = a.high.saturating_sub(a.low);
            let sb = b.high.saturating_sub(b.low);
            sb.cmp(&sa)
        });
        active
            .into_iter()
            .map(|g| (g.name, g.low, g.high))
            .collect()
    };
    let mut total_audit = ctrl.quit().await?;

    let started = Instant::now();
    let queue = Arc::new(Mutex::new(VecDeque::from(groups)));
    let cancel = Arc::new(AtomicBool::new(false));
    let n_workers = max_conns.clamp(1, 8);
    let batch = over_batch.clamp(100, 2_000);
    let inflight = max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);

    let mut workers = JoinSet::new();
    for _ in 0..n_workers {
        let q = Arc::clone(&queue);
        let c = Arc::clone(&cancel);
        let ep = endpoint.to_owned();
        workers.spawn(async move {
            let mut rows = 0usize;
            let mut wire_bytes = 0u64;
            let mut scanned = 0usize;
            if c.load(Ordering::Relaxed) {
                return Ok::<_, SyncError>((
                    0usize,
                    0u64,
                    0usize,
                    VerbAudit::default(),
                ));
            }
            let Some(mut item) = pop_next_group(&q) else {
                return Ok::<_, SyncError>((
                    0usize,
                    0u64,
                    0usize,
                    VerbAudit::default(),
                ));
            };
            let mut conn = NntpConn::connect_readonly(ep).await?;
            loop {
                if c.load(Ordering::Relaxed) {
                    break;
                }
                let (name, _low_hint, _high_hint) = item;
                let gi = conn.select_group(&name).await?;
                if gi.high > 0 && gi.high >= gi.low {
                    let chunks = chunk_range(
                        gi.low.max(1) as u32,
                        gi.high as u32,
                        batch,
                    );
                    for wave in chunks.chunks(inflight) {
                        if c.load(Ordering::Relaxed) {
                            break;
                        }
                        let out = conn
                            .fetch_overviews(wave, inflight)
                            .await?;
                        rows += out.rows.len();
                        wire_bytes += out.wire_bytes;
                    }
                }
                scanned += 1;
                match pop_next_group(&q) {
                    Some(next) => item = next,
                    None => break,
                }
            }
            let audit = conn.quit().await?;
            Ok((rows, wire_bytes, scanned, audit))
        });
    }

    let mut total_rows = 0usize;
    let mut total_bytes = 0u64;
    let mut groups_scanned = 0usize;
    let mut worker_err: Option<SyncError> = None;
    while let Some(joined) = workers.join_next().await {
        match joined {
            Ok(Ok((r, b, g, a))) => {
                total_rows += r;
                total_bytes += b;
                groups_scanned += g;
                total_audit.merge(&a);
            }
            Ok(Err(err)) => {
                cancel.store(true, Ordering::Relaxed);
                if worker_err.is_none() {
                    worker_err = Some(err);
                    workers.abort_all();
                }
            }
            Err(err) => {
                cancel.store(true, Ordering::Relaxed);
                if worker_err.is_none() && !err.is_cancelled() {
                    worker_err =
                        Some(SyncError::Task(err.to_string()));
                    workers.abort_all();
                }
            }
        }
    }
    if let Some(err) = worker_err {
        return Err(err);
    }

    let secs = started.elapsed().as_secs_f64().max(1e-9);
    let rows_per_sec = (total_rows as f64) / secs;
    let mib_per_sec = (total_bytes as f64) / (1024.0 * 1024.0) / secs;
    let strictly_readonly = total_audit.is_strictly_readonly();

    Ok(NntpBenchReport {
        endpoint: endpoint.to_owned(),
        suite: "overview".to_owned(),
        groups_scanned,
        rows: total_rows,
        wire_bytes: total_bytes,
        secs,
        rows_per_sec,
        mib_per_sec,
        strictly_readonly,
        audit: total_audit,
    })
}

/// Read-only end-to-end body checkout benchmark.
///
/// # Errors
///
/// Returns [`SyncError`] on network, pack, or store failure.
pub async fn bench_nntp_bodies_readonly(
    writer: &StoreWriter,
    endpoint: &str,
    group: Option<&str>,
    limit: Option<usize>,
    cache_dir: &Path,
    dict_path: Option<&Path>,
    max_conns: usize,
) -> Result<BodyBenchReport, SyncError> {
    let plan: Vec<(String, usize)> = if let Some(g) = group {
        vec![(g.to_owned(), limit.unwrap_or(5_000))]
    } else if let Some(lim) = limit {
        vec![("gmane.emacs.devel".to_owned(), lim)]
    } else {
        DEFAULT_BODY_BENCH_PLAN
            .iter()
            .map(|&(g, n)| (g.to_owned(), n))
            .collect()
    };

    let mut ctrl =
        NntpConn::connect_readonly(endpoint.to_owned()).await?;
    let mut work_items: VecDeque<(String, Vec<u32>)> =
        VecDeque::new();
    let mut active_groups = 0usize;

    for (gname, want) in &plan {
        let Ok(gi) = ctrl.select_group(gname).await else {
            continue;
        };
        if gi.high == 0 || gi.high < gi.low {
            continue;
        }
        let lo =
            gi.low
                .max(gi.high.saturating_sub(
                    (*want as u64).saturating_sub(1),
                ));
        let nums: Vec<u32> = (lo as u32..=gi.high as u32).collect();
        for chunk in nums.chunks(DEFAULT_ARTICLE_BATCH) {
            work_items.push_back((gname.clone(), chunk.to_vec()));
        }
        active_groups += 1;
    }
    let mut total_audit = ctrl.quit().await?;

    let started = Instant::now();
    let (tx, mut rx) =
        mpsc::channel::<Vec<Vec<u8>>>(BODY_CHANNEL_CAP);

    let sink_handle = tokio::task::spawn_blocking({
        let w = writer.clone();
        let cdir = cache_dir.to_path_buf();
        let dp = dict_path.map(Path::to_path_buf);
        move || -> Result<(usize, u64, u64), SyncError> {
            let mut roller =
                CachePackRoller::open(&w, &cdir, dp.as_deref())?;
            let mut next_aid = 1i64;
            let mut pending: Vec<(i64, i64, [u8; 16], i64)> =
                Vec::with_capacity(BODY_FLUSH_THRESHOLD);
            let mut count = 0usize;
            let mut raw_bytes = 0u64;
            let mut comp_bytes = 0u64;

            while let Some(batch) = rx.blocking_recv() {
                for raw in batch {
                    if roller.needs_roll()
                        && let Some(sm) = roller.seal_active()?
                    {
                        if !pending.is_empty() {
                            let flush = std::mem::take(&mut pending);
                            flush_bench_rows(&w, flush, Some(sm))?;
                        } else {
                            w.upsert_pack_meta(sm)?;
                        }
                    }
                    let aid = Aid::new(next_aid);
                    next_aid += 1;
                    let body_h = xxh3_128(&raw).to_le_bytes();
                    let rec = roller.append(&w, aid, &raw)?;
                    raw_bytes += u64::from(rec.raw_len);
                    comp_bytes += u64::from(rec.comp_len);
                    count += 1;
                    pending.push((
                        aid.get(),
                        rec.loc.as_raw(),
                        body_h,
                        i64::from(rec.raw_len),
                    ));
                    if pending.len() >= BODY_FLUSH_THRESHOLD {
                        let meta = roller.sync_current()?;
                        let flush = std::mem::take(&mut pending);
                        flush_bench_rows(&w, flush, meta)?;
                    }
                }
            }
            if !pending.is_empty() {
                let meta = roller.sync_current()?;
                flush_bench_rows(&w, pending, meta)?;
            }
            Ok((count, raw_bytes, comp_bytes))
        }
    });

    let queue = Arc::new(Mutex::new(work_items));
    let cancel = Arc::new(AtomicBool::new(false));
    let n_workers = max_conns.clamp(1, 8);
    let mut workers = JoinSet::new();

    for _ in 0..n_workers {
        let q = Arc::clone(&queue);
        let c = Arc::clone(&cancel);
        let ep = endpoint.to_owned();
        let tx_c = tx.clone();
        workers.spawn(async move {
            if c.load(Ordering::Relaxed) {
                return Ok::<VerbAudit, SyncError>(
                    VerbAudit::default(),
                );
            }
            let Some(mut item) = pop_chunk(&q) else {
                return Ok::<VerbAudit, SyncError>(
                    VerbAudit::default(),
                );
            };
            let mut conn = NntpConn::connect_readonly(ep).await?;
            let mut cur_grp = String::new();
            loop {
                if c.load(Ordering::Relaxed) {
                    break;
                }
                let (grp, nums) = item;
                if grp != cur_grp {
                    let _ = conn.select_group(&grp).await?;
                    cur_grp = grp;
                }
                let res = conn
                    .article_by_num_pipelined(
                        &nums,
                        DEFAULT_ARTICLE_BATCH,
                    )
                    .await?;
                let mut raws = Vec::with_capacity(res.len());
                for (_, art) in res {
                    if let ArticleResult::Found { raw, .. } = art {
                        raws.push(raw);
                    }
                }
                if !raws.is_empty() {
                    tx_c.send(raws).await.map_err(|e| {
                        SyncError::Task(e.to_string())
                    })?;
                }
                match pop_chunk(&q) {
                    Some(next) => item = next,
                    None => break,
                }
            }
            Ok(conn.quit().await?)
        });
    }
    drop(tx);

    let mut worker_err: Option<SyncError> = None;
    while let Some(joined) = workers.join_next().await {
        match joined {
            Ok(Ok(aud)) => total_audit.merge(&aud),
            Ok(Err(err)) => {
                cancel.store(true, Ordering::Relaxed);
                if worker_err.is_none() {
                    worker_err = Some(err);
                    workers.abort_all();
                }
            }
            Err(err) => {
                cancel.store(true, Ordering::Relaxed);
                if worker_err.is_none() && !err.is_cancelled() {
                    worker_err =
                        Some(SyncError::Task(err.to_string()));
                    workers.abort_all();
                }
            }
        }
    }

    let (articles, raw_bytes, comp_bytes) = sink_handle
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

    if let Some(err) = worker_err {
        return Err(err);
    }

    let secs = started.elapsed().as_secs_f64().max(1e-9);
    let articles_per_sec = (articles as f64) / secs;
    let mib_per_sec = (raw_bytes as f64) / (1024.0 * 1024.0) / secs;

    Ok(BodyBenchReport {
        endpoint: endpoint.to_owned(),
        suite: "bodies".to_owned(),
        groups: active_groups,
        articles,
        raw_bytes,
        comp_bytes,
        secs,
        articles_per_sec,
        mib_per_sec,
        strictly_readonly: total_audit.is_strictly_readonly(),
        audit: total_audit,
    })
}

fn flush_bench_rows(
    writer: &StoreWriter,
    rows: Vec<(i64, i64, [u8; 16], i64)>,
    meta: Option<PackMetaUpdate>,
) -> Result<(), SyncError> {
    if let Some(m) = meta {
        writer.upsert_pack_meta(m)?;
    }
    writer.with_write_tx(move |tx| {
        let mut ins = tx.prepare_cached(concat!(
            "INSERT INTO article(",
            "id, mid_h, state, xflags, thread_flags, root, ",
            "loc, body_h, bytes, mid",
            ") VALUES (?1, ?1, 2, 0, 0, ?1, ?2, ?3, ?4, ?5)"
        ))?;
        for (aid, loc, bh, bytes) in rows {
            let mid = format!("bench-{aid}@nnus.local");
            ins.execute((aid, loc, bh.as_slice(), bytes, mid))?;
        }
        Ok(())
    })?;
    Ok(())
}

/// Read-only serial `ARTICLE <Message-ID>` referral benchmark.
///
/// # Errors
///
/// Returns [`SyncError`] on connection or protocol failure.
pub async fn bench_nntp_refer_readonly(
    endpoint: &str,
    group: Option<&str>,
    samples: usize,
) -> Result<ReferBenchReport, SyncError> {
    let target_group = group.unwrap_or("gmane.emacs.devel");
    let want = samples.clamp(1, 2_000);

    let mut conn =
        NntpConn::connect_readonly(endpoint.to_owned()).await?;
    let gi = conn.select_group(target_group).await?;
    let mut mids = Vec::new();
    if gi.high > 0 && gi.high >= gi.low {
        let lo = gi.low.max(
            gi.high.saturating_sub((want as u64).saturating_sub(1)),
        );
        let out = conn
            .fetch_overviews(&[(lo as u32, gi.high as u32)], 4)
            .await?;
        for r in out.rows.into_iter().take(want) {
            if !r.message_id.trim().is_empty() {
                mids.push(r.message_id);
            }
        }
    }

    let mut found = 0usize;
    let mut latencies_ms = Vec::with_capacity(mids.len());
    for mid in &mids {
        let t0 = Instant::now();
        let res = conn.article_by_mid(mid).await?;
        let ms = t0.elapsed().as_secs_f64() * 1e3;
        if matches!(res, ArticleResult::Found { .. }) {
            found += 1;
        }
        latencies_ms.push(ms);
    }

    let audit = conn.quit().await?;
    latencies_ms.sort_by(f64::total_cmp);

    let pct = |p: usize| -> f64 {
        if latencies_ms.is_empty() {
            return 0.0;
        }
        let idx = ((latencies_ms.len() * p) / 100)
            .min(latencies_ms.len() - 1);
        latencies_ms[idx]
    };

    Ok(ReferBenchReport {
        endpoint: endpoint.to_owned(),
        suite: "refer".to_owned(),
        samples: mids.len(),
        found,
        p50_ms: pct(50),
        p95_ms: pct(95),
        p99_ms: pct(99),
        strictly_readonly: audit.is_strictly_readonly(),
        audit,
    })
}
