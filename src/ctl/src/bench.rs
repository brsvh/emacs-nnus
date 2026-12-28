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

//! `nnusctl bench` subcommand and read-only NNTP benchmark runners.

use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use nnus_core::Aid;
use nnus_nntp::{
    ArticleResult, MAX_IN_FLIGHT_DEFAULT, NntpConn, VerbAudit,
};
use nnus_store::StoreWriter;
use nnus_sync::{CachePackRoller, SyncError};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use xxhash_rust::xxh3::xxh3_128;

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

#[derive(Debug, Clone, Serialize)]
struct NntpBenchReport {
    endpoint: String,
    suite: String,
    groups_scanned: usize,
    rows: usize,
    wire_bytes: u64,
    secs: f64,
    rows_per_sec: f64,
    mib_per_sec: f64,
    strictly_readonly: bool,
    audit: VerbAudit,
}

#[derive(Debug, Clone, Serialize)]
struct BodyBenchReport {
    endpoint: String,
    suite: String,
    groups: usize,
    articles: usize,
    raw_bytes: u64,
    comp_bytes: u64,
    secs: f64,
    articles_per_sec: f64,
    mib_per_sec: f64,
    strictly_readonly: bool,
    audit: VerbAudit,
}

#[derive(Debug, Clone, Serialize)]
struct ReferBenchReport {
    endpoint: String,
    suite: String,
    samples: usize,
    found: usize,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    strictly_readonly: bool,
    audit: VerbAudit,
}

struct BodyBenchSpec<'a> {
    endpoint: &'a str,
    group: Option<&'a str>,
    limit: Option<usize>,
    cache_dir: &'a Path,
    dict_path: Option<&'a Path>,
    max_conns: usize,
}

fn build_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start tokio runtime: {e}"))
}

fn pop_front<T>(queue: &Mutex<VecDeque<T>>) -> Option<T> {
    let mut guard = queue.lock().ok()?;
    guard.pop_front()
}

fn chunk_range(lo: u32, hi: u32, batch: u32) -> Vec<(u32, u32)> {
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

/// Dispatch `nnusctl bench nntp|mime ...`.
pub(crate) fn run_bench(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") | None => {
            let _ = writeln!(
                out,
                concat!(
                    "Usage:\n",
                    "  nnusctl bench nntp HOST:PORT --read-only ",
                    "--suite overview|bodies|refer [--group GROUP] ",
                    "[--limit N] [--dict FILE] [--conns N] ",
                    "[--batch N] [--json]\n",
                    "  nnusctl bench mime DIR [--json]"
                )
            );
            ExitCode::SUCCESS
        }
        Some("nntp") => run_bench_nntp(&args[1..], out, err),
        Some("mime") => {
            crate::show::run_bench_mime(&args[1..], out, err)
        }
        Some(other) => {
            let _ = writeln!(
                err,
                concat!(
                    "bench: unknown target '{}' ",
                    "(expected 'nntp' or 'mime')"
                ),
                other
            );
            ExitCode::from(2)
        }
    }
}

fn run_bench_nntp(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut endpoint: Option<String> = None;
    let mut read_only = false;
    let mut suite: Option<String> = None;
    let mut group: Option<String> = None;
    let mut limit: Option<usize> = None;
    let mut dict_path: Option<PathBuf> = None;
    let mut conns = 4usize;
    let mut batch = 1_000u32;
    let mut json = false;
    let mut i = 0usize;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl bench nntp HOST:PORT ",
                        "--read-only --suite overview|bodies|refer ",
                        "[--group GROUP] [--limit N] [--dict FILE] ",
                        "[--conns N] [--batch N] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--read-only" => read_only = true,
            "--json" => json = true,
            "--suite" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --suite requires a value"
                    );
                    return ExitCode::from(2);
                };
                suite = Some(v.clone());
            }
            "--group" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --group requires a group name"
                    );
                    return ExitCode::from(2);
                };
                group = Some(v.clone());
            }
            "--limit" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --limit requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => limit = Some(n),
                    _ => {
                        let _ = writeln!(
                            err,
                            "bench nntp: invalid --limit '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--dict" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --dict requires a path"
                    );
                    return ExitCode::from(2);
                };
                dict_path = Some(PathBuf::from(v));
            }
            "--conns" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --conns requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => conns = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "bench nntp: invalid --conns '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--batch" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --batch requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<u32>() {
                    Ok(n) if n > 0 => batch = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "bench nntp: invalid --batch '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            other
                if !other.starts_with('-') && endpoint.is_none() =>
            {
                endpoint = Some(other.to_owned());
            }
            other => {
                let _ = writeln!(
                    err,
                    "bench nntp: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(ep) = endpoint else {
        let _ = writeln!(err, "bench nntp: HOST:PORT is required");
        return ExitCode::from(2);
    };
    if !read_only {
        let _ = writeln!(
            err,
            "bench nntp: --read-only flag is mandatory for safety"
        );
        return ExitCode::from(2);
    }

    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "bench nntp: {e}");
            return ExitCode::FAILURE;
        }
    };

    match suite.as_deref() {
        Some("overview") => {
            let report =
                match rt.block_on(bench_nntp_overview_readonly(
                    &ep,
                    group.as_deref(),
                    conns,
                    batch,
                    MAX_IN_FLIGHT_DEFAULT,
                )) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = writeln!(err, "bench nntp: {e}");
                        return ExitCode::FAILURE;
                    }
                };
            emit_report(
                out,
                err,
                json,
                &report,
                report.strictly_readonly,
                |o| {
                    let _ = writeln!(
                        o,
                        concat!(
                            "nntp overview bench endpoint={} ",
                            "groups={} rows={} secs={:.3} ",
                            "rate={:.0} rows/s throughput={:.1} ",
                            "MiB/s readonly={}"
                        ),
                        report.endpoint,
                        report.groups_scanned,
                        report.rows,
                        report.secs,
                        report.rows_per_sec,
                        report.mib_per_sec,
                        report.strictly_readonly,
                    );
                },
            )
        }
        Some("bodies") => {
            let work = env::temp_dir().join(format!(
                "nnus-body-bench-{}",
                std::process::id()
            ));
            let _ = fs::create_dir_all(&work);
            let db_path = work.join("meta.sqlite");
            let cache_dir = work.join("cache");
            let writer = match StoreWriter::open(&db_path) {
                Ok(w) => w,
                Err(e) => {
                    let _ = fs::remove_dir_all(&work);
                    let _ = writeln!(err, "bench nntp: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let spec = BodyBenchSpec {
                endpoint: &ep,
                group: group.as_deref(),
                limit,
                cache_dir: &cache_dir,
                dict_path: dict_path.as_deref(),
                max_conns: conns,
            };
            let res = rt
                .block_on(bench_nntp_bodies_readonly(&writer, &spec));
            let _ = writer.shutdown();
            let _ = fs::remove_dir_all(&work);
            let report = match res {
                Ok(r) => r,
                Err(e) => {
                    let _ = writeln!(err, "bench nntp: {e}");
                    return ExitCode::FAILURE;
                }
            };
            emit_report(
                out,
                err,
                json,
                &report,
                report.strictly_readonly,
                |o| {
                    let _ = writeln!(
                        o,
                        concat!(
                            "nntp bodies bench endpoint={} ",
                            "groups={} articles={} secs={:.2} ",
                            "rate={:.0} art/s throughput={:.1} ",
                            "MiB/s readonly={}"
                        ),
                        report.endpoint,
                        report.groups,
                        report.articles,
                        report.secs,
                        report.articles_per_sec,
                        report.mib_per_sec,
                        report.strictly_readonly,
                    );
                },
            )
        }
        Some("refer") => {
            let samples = limit.unwrap_or(200);
            let report = match rt.block_on(bench_nntp_refer_readonly(
                &ep,
                group.as_deref(),
                samples,
            )) {
                Ok(r) => r,
                Err(e) => {
                    let _ = writeln!(err, "bench nntp: {e}");
                    return ExitCode::FAILURE;
                }
            };
            emit_report(
                out,
                err,
                json,
                &report,
                report.strictly_readonly,
                |o| {
                    let _ = writeln!(
                        o,
                        concat!(
                            "nntp refer bench endpoint={} ",
                            "samples={} found={} p50={:.3}ms ",
                            "p95={:.3}ms p99={:.3}ms readonly={}"
                        ),
                        report.endpoint,
                        report.samples,
                        report.found,
                        report.p50_ms,
                        report.p95_ms,
                        report.p99_ms,
                        report.strictly_readonly,
                    );
                },
            )
        }
        _ => {
            let _ = writeln!(
                err,
                concat!(
                    "bench nntp: --suite must be one of ",
                    "'overview', 'bodies', or 'refer'"
                )
            );
            ExitCode::from(2)
        }
    }
}

fn emit_report<T: Serialize, F>(
    out: &mut impl Write,
    err: &mut impl Write,
    json: bool,
    report: &T,
    readonly_ok: bool,
    text_fn: F,
) -> ExitCode
where
    F: FnOnce(&mut dyn Write),
{
    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, report)
        {
            let _ = writeln!(err, "bench nntp: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        text_fn(out);
    }
    if readonly_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

async fn bench_nntp_overview_readonly(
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
            let Some(mut item) = pop_front(&q) else {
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
                match pop_front(&q) {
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

async fn bench_nntp_bodies_readonly(
    writer: &StoreWriter,
    spec: &BodyBenchSpec<'_>,
) -> Result<BodyBenchReport, SyncError> {
    let plan: Vec<(String, usize)> = if let Some(g) = spec.group {
        vec![(g.to_owned(), spec.limit.unwrap_or(5_000))]
    } else if let Some(lim) = spec.limit {
        vec![("gmane.emacs.devel".to_owned(), lim)]
    } else {
        DEFAULT_BODY_BENCH_PLAN
            .iter()
            .map(|&(g, n)| (g.to_owned(), n))
            .collect()
    };

    let mut ctrl =
        NntpConn::connect_readonly(spec.endpoint.to_owned()).await?;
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
        let cdir = spec.cache_dir.to_path_buf();
        let dp = spec.dict_path.map(Path::to_path_buf);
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
                            w.record_bench_bodies(flush, Some(sm))?;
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
                        w.record_bench_bodies(flush, meta)?;
                    }
                }
            }
            if !pending.is_empty() {
                let meta = roller.sync_current()?;
                w.record_bench_bodies(pending, meta)?;
            }
            Ok((count, raw_bytes, comp_bytes))
        }
    });

    let queue = Arc::new(Mutex::new(work_items));
    let cancel = Arc::new(AtomicBool::new(false));
    let n_workers = spec.max_conns.clamp(1, 8);
    let mut workers = JoinSet::new();

    for _ in 0..n_workers {
        let q = Arc::clone(&queue);
        let c = Arc::clone(&cancel);
        let ep = spec.endpoint.to_owned();
        let tx_c = tx.clone();
        workers.spawn(async move {
            if c.load(Ordering::Relaxed) {
                return Ok::<VerbAudit, SyncError>(
                    VerbAudit::default(),
                );
            }
            let Some(mut item) = pop_front(&q) else {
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
                match pop_front(&q) {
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
        endpoint: spec.endpoint.to_owned(),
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

async fn bench_nntp_refer_readonly(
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
