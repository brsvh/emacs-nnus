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

//! NNTP batch body checkout, single-article download/persist,
//! pipelined `Message-ID` fetch, and forgotten-article restoration.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use nnus_core::{Aid, CredentialSource, now_unix_secs};
use nnus_nntp::{
    ArticleResult, DEFAULT_IO_TIMEOUT, MAX_IN_FLIGHT_DEFAULT,
    NntpConn, NntpConnectConfig, ServerPool, VerbAudit,
};
use nnus_store::{
    ArticleState, FetchSelector, FetchedBodyUpdate,
    PendingBodyTarget, ReferredArticleUpdate, StoreReaderPool,
    StoreWriter,
};
use nnus_thread::{ReferredStitchItem, stitch_referred_articles};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use xxhash_rust::xxh3::xxh3_128;

use crate::SyncError;

use super::headers::parse_rfc5322_headers;
use super::roller::{
    CachePackRoller, classify_extra, flush_referred_pack, pop_chunk,
};
use super::runtime::{
    NntpRuntime, ResolvedNntpServer, SessionHandle,
};

const BODY_CHANNEL_CAP: usize = 8;
const BODY_FLUSH_THRESHOLD: usize = 1000;

/// Configuration for [`fetch_nntp_bodies`].
#[derive(Debug, Clone)]
pub struct FetchConfig {
    /// NNTP server `host:port` endpoint.
    pub endpoint: String,
    /// Newsgroup name to fetch from.
    pub group: String,
    /// Selection strategy (`Recent`, `All`, or explicit `Aids`).
    pub selector: FetchSelector,
    /// Cache pool root directory (`$XDG_CACHE_HOME/nnus/cache`).
    pub cache_dir: PathBuf,
    /// Optional 64 KiB Zstd dictionary file path.
    pub dict_path: Option<PathBuf>,
    /// Maximum concurrent NNTP worker connections (default 4).
    pub max_conns: usize,
    /// Pipelined `ARTICLE` commands per wave (default 400).
    pub batch_size: usize,
    /// Optional rich NNTP transport configuration.
    pub connect: Option<NntpConnectConfig>,
    /// Optional pluggable credential source.
    pub auth: Option<Arc<dyn CredentialSource>>,
    /// Optional shared per-server connection pool.
    pub pool: Option<ServerPool>,
}

impl FetchConfig {
    fn effective_connect(
        &self,
    ) -> Result<NntpConnectConfig, SyncError> {
        if let Some(ref cfg) = self.connect {
            return Ok(cfg.clone());
        }
        Ok(NntpConnectConfig::plain_endpoint(
            &self.endpoint,
            DEFAULT_IO_TIMEOUT,
        )?)
    }
}

/// Summary returned by [`fetch_nntp_bodies`].
#[derive(Debug, Clone, Serialize)]
pub struct BodyFetchReport {
    /// Target newsgroup name.
    pub group: String,
    /// Deduplicated `loc IS NULL` candidates scheduled.
    pub planned: usize,
    /// Articles fetched (`220`) and durably written to `.nnpk` + DB.
    pub fetched: usize,
    /// Articles missing on server (`423`/`430`).
    pub missing: usize,
    /// Total raw RFC 5322 bytes stored.
    pub raw_bytes: u64,
    /// Total compressed payload bytes written to `.nnpk`.
    pub comp_bytes: u64,
    /// Number of `.nnpk` packfiles touched.
    pub packs_written: usize,
    /// Wall clock seconds.
    pub secs: f64,
    /// Effective articles stored per second.
    pub articles_per_sec: f64,
    /// Combined transmitted NNTP verb audit.
    pub audit: VerbAudit,
}

/// Outcome of [`fetch_nntp_article_configured`] and
/// [`persist_downloaded_article`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArticleFetchOutcome {
    /// Article body was fetched from NNTP, written to cache `.nnpk`
    /// and SQLite, upgraded to `ArticleState::Fetched`, and queued
    /// for indexing (`op = 2`).
    Fetched(Vec<u8>),
    /// Article already had a cached `.nnpk` location (for example
    /// fetched concurrently by another session).
    AlreadyCached,
    /// Article row does not exist in SQLite.
    NotFound,
    /// Remote NNTP server returned `430`/`420` (or article had no
    /// valid `Message-ID`); `remote_absent` was recorded.
    RemoteAbsent,
}

/// Downloaded NNTP article payload produced without holding a
/// [`StoreWriter`] or cache-pack lock across network I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArticleDownload {
    /// Raw RFC 5322 article bytes downloaded over NNTP.
    Downloaded {
        /// Normalized `Message-ID` stored in SQLite.
        mid: String,
        /// Raw RFC 5322 bytes received from NNTP.
        raw: Vec<u8>,
        /// True when the row was `Sparse` or `Forgotten` and needs
        /// full header upgrade + thread stitching.
        needs_header_upgrade: bool,
    },
    /// Article already had a cached `.nnpk` location.
    AlreadyCached,
    /// Article row does not exist in SQLite.
    NotFound,
    /// Remote NNTP server returned `420`/`423`/`430`.
    RemoteAbsent,
}

/// Outcome of [`restore_forgotten_nntp_article`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgottenRestoreOutcome {
    /// Article was fetched from NNTP, stored in cache `.nnpk`,
    /// upgraded to `ArticleState::Fetched` (`XFLAG_FORGOTTEN`
    /// cleared), and queued for indexing (`op = 2`).
    Restored(Vec<u8>),
    /// Row was absent or no longer in `Forgotten` state.
    NotForgotten,
    /// Remote NNTP server returned `430`/`420`; `remote_absent` was
    /// set while preserving `Forgotten`
    /// (`Overview` + `XFLAG_FORGOTTEN`).
    RemoteAbsent,
}

/// Fetch raw RFC 5322 bodies for pending (`loc IS NULL`) articles in
/// `cfg.group`, compressing into cache `.nnpk` files and flushing
/// before recording `loc`/`body_h`/`index_queue` in SQLite.
///
/// Crossposted articles sharing an `aid` are downloaded and stored
/// once; interrupted fetches resume cleanly without duplicate frames.
///
/// # Cancellation
///
/// Cancel-safe at wave boundaries: every completed wave is flushed
/// (`fdatasync`) and committed before the next wave begins; dropping
/// mid-wave leaves previously committed bodies intact and resumable.
///
/// # Errors
///
/// Returns [`SyncError`] on network, pack, or store failure.
pub async fn fetch_nntp_bodies(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    cfg: &FetchConfig,
) -> Result<BodyFetchReport, SyncError> {
    let started = Instant::now();
    let targets = load_pending_targets(readers, cfg).await?;
    let planned = targets.len();
    if planned == 0 {
        return Ok(BodyFetchReport {
            group: cfg.group.clone(),
            planned: 0,
            fetched: 0,
            missing: 0,
            raw_bytes: 0,
            comp_bytes: 0,
            packs_written: 0,
            secs: started.elapsed().as_secs_f64(),
            articles_per_sec: 0.0,
            audit: VerbAudit::default(),
        });
    }

    let batch_size = cfg.batch_size.clamp(1, 500);
    let mut work_chunks: VecDeque<Vec<PendingBodyTarget>> =
        VecDeque::new();
    for chunk in targets.chunks(batch_size) {
        work_chunks.push_back(chunk.to_vec());
    }

    let (tx, rx) =
        mpsc::channel::<Vec<(Aid, Vec<u8>)>>(BODY_CHANNEL_CAP);
    let sink_handle = spawn_body_sink(
        writer.clone(),
        cfg.cache_dir.clone(),
        cfg.dict_path.clone(),
        rx,
    );

    let connect_cfg = cfg.effective_connect()?;
    let mut workers = spawn_body_workers(
        cfg,
        &connect_cfg,
        work_chunks,
        planned,
        batch_size,
        tx,
    );

    let mut total_missing = 0usize;
    let mut total_audit = VerbAudit::default();
    let mut worker_err: Option<SyncError> = None;

    while let Some(joined) = workers.join_next().await {
        match joined {
            Ok(Ok((miss, aud))) => {
                total_missing += miss;
                total_audit.merge(&aud);
            }
            Ok(Err(e)) => {
                if worker_err.is_none() {
                    worker_err = Some(e);
                    workers.abort_all();
                }
            }
            Err(e) => {
                if worker_err.is_none() && !e.is_cancelled() {
                    worker_err = Some(SyncError::Task(e.to_string()));
                    workers.abort_all();
                }
            }
        }
    }

    // Await sink first so consumer errors surface before producer
    // channel-closed errors.
    let (fetched, raw_bytes, comp_bytes, packs_written) = sink_handle
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

    if let Some(err) = worker_err {
        return Err(err);
    }

    let secs = started.elapsed().as_secs_f64().max(1e-9);
    let articles_per_sec = (fetched as f64) / secs;

    Ok(BodyFetchReport {
        group: cfg.group.clone(),
        planned,
        fetched,
        missing: total_missing,
        raw_bytes,
        comp_bytes,
        packs_written,
        secs,
        articles_per_sec,
        audit: total_audit,
    })
}

async fn load_pending_targets(
    readers: &StoreReaderPool,
    cfg: &FetchConfig,
) -> Result<Vec<PendingBodyTarget>, SyncError> {
    tokio::task::spawn_blocking({
        let rp = readers.clone();
        let fname = cfg.group.clone();
        let srv = cfg
            .connect
            .as_ref()
            .map(|c| c.server_name.clone())
            .filter(|s| !s.is_empty());
        let sel = cfg.selector.clone();
        move || -> Result<Vec<PendingBodyTarget>, SyncError> {
            let opt = rp.with_reader(|reader| {
                let Some(gid) = reader.resolve_group_on_server(
                    &fname,
                    srv.as_deref(),
                )?
                else {
                    return Ok(None);
                };
                Ok(Some(reader.pending_body_targets(gid, &sel)?))
            })?;
            opt.ok_or_else(|| {
                SyncError::InvalidArg(format!(
                    "group '{fname}' not found"
                ))
            })
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

fn spawn_body_sink(
    writer: StoreWriter,
    cache_dir: PathBuf,
    dict_path: Option<PathBuf>,
    mut rx: mpsc::Receiver<Vec<(Aid, Vec<u8>)>>,
) -> tokio::task::JoinHandle<
    Result<(usize, u64, u64, usize), SyncError>,
> {
    tokio::task::spawn_blocking(
        move || -> Result<(usize, u64, u64, usize), SyncError> {
            let mut roller = CachePackRoller::open(
                &writer,
                &cache_dir,
                dict_path.as_deref(),
            )?;
            let mut pending: Vec<FetchedBodyUpdate> =
                Vec::with_capacity(BODY_FLUSH_THRESHOLD);
            let mut stored = 0usize;
            let mut raw_total = 0u64;
            let mut comp_total = 0u64;

            while let Some(batch) = rx.blocking_recv() {
                for (aid, raw) in batch {
                    if roller.needs_roll()
                        && let Some(sealed_meta) =
                            roller.seal_active()?
                    {
                        if !pending.is_empty() {
                            let flush = std::mem::take(&mut pending);
                            let _ = writer.record_fetched_bodies(
                                flush,
                                Some(sealed_meta),
                            )?;
                        } else {
                            writer.upsert_pack_meta(sealed_meta)?;
                        }
                    }
                    let body_h = xxh3_128(&raw).to_le_bytes();
                    let rec = roller.append(&writer, aid, &raw)?;
                    raw_total += u64::from(rec.raw_len);
                    comp_total += u64::from(rec.comp_len);
                    stored += 1;
                    let (mime_class, extra) = classify_extra(&raw);
                    pending.push(FetchedBodyUpdate {
                        aid,
                        loc: rec.loc,
                        body_h,
                        bytes: i64::from(rec.raw_len),
                        mime_class,
                        extra,
                    });

                    if pending.len() >= BODY_FLUSH_THRESHOLD {
                        let meta = roller.sync_current()?;
                        let flush = std::mem::take(&mut pending);
                        let _ = writer
                            .record_fetched_bodies(flush, meta)?;
                    }
                }
            }

            if !pending.is_empty() {
                let meta = roller.sync_current()?;
                let _ =
                    writer.record_fetched_bodies(pending, meta)?;
            }
            Ok((
                stored,
                raw_total,
                comp_total,
                roller.packs_created(),
            ))
        },
    )
}

struct BodyWorkerCtx {
    conn_cfg: NntpConnectConfig,
    auth: Option<Arc<dyn CredentialSource>>,
    pool: Option<ServerPool>,
    grp: String,
    batch_size: usize,
    queue: Arc<Mutex<VecDeque<Vec<PendingBodyTarget>>>>,
    cancel: Arc<AtomicBool>,
    tx: mpsc::Sender<Vec<(Aid, Vec<u8>)>>,
}

fn spawn_body_workers(
    cfg: &FetchConfig,
    connect_cfg: &NntpConnectConfig,
    work_chunks: VecDeque<Vec<PendingBodyTarget>>,
    planned: usize,
    batch_size: usize,
    tx: mpsc::Sender<Vec<(Aid, Vec<u8>)>>,
) -> JoinSet<Result<(usize, VerbAudit), SyncError>> {
    let queue = Arc::new(Mutex::new(work_chunks));
    let cancel = Arc::new(AtomicBool::new(false));
    let pool_cap = cfg
        .pool
        .as_ref()
        .map_or(cfg.max_conns, ServerPool::max_conns);
    let n_workers =
        cfg.max_conns.min(pool_cap).clamp(1, 8).min(planned.max(1));
    let mut workers = JoinSet::new();

    for _ in 0..n_workers {
        let c = Arc::clone(&cancel);
        let ctx = BodyWorkerCtx {
            conn_cfg: connect_cfg.clone(),
            auth: cfg.auth.clone(),
            pool: cfg.pool.clone(),
            grp: cfg.group.clone(),
            batch_size,
            queue: Arc::clone(&queue),
            cancel: Arc::clone(&cancel),
            tx: tx.clone(),
        };
        workers.spawn(async move {
            let res = run_body_worker(ctx).await;
            if res.is_err() {
                c.store(true, Ordering::Relaxed);
            }
            res
        });
    }
    drop(tx);
    workers
}

async fn run_body_worker(
    ctx: BodyWorkerCtx,
) -> Result<(usize, VerbAudit), SyncError> {
    let mut missing = 0usize;
    if ctx.cancel.load(Ordering::Relaxed) {
        return Ok((0, VerbAudit::default()));
    }
    let Some(mut cur_chunk) = pop_chunk(&ctx.queue) else {
        return Ok((0, VerbAudit::default()));
    };
    let mut sess = SessionHandle::open(
        &ctx.conn_cfg,
        ctx.auth.as_ref(),
        ctx.pool.as_ref(),
    )
    .await?;
    match sess.conn_mut()?.select_group(&ctx.grp).await {
        Ok(_) => {}
        Err(err)
            if sess.is_reused_pooled()
                && ServerPool::is_retryable_error(&err) =>
        {
            sess = sess
                .reopen_fresh(
                    &ctx.conn_cfg,
                    ctx.auth.as_ref(),
                    ctx.pool.as_ref(),
                )
                .await?;
            let _ = sess.conn_mut()?.select_group(&ctx.grp).await?;
        }
        Err(err) => return Err(err.into()),
    }

    loop {
        if ctx.cancel.load(Ordering::Relaxed) {
            break;
        }
        let nums: Vec<u32> =
            cur_chunk.iter().map(|t| t.artnum).collect();
        let res = sess
            .conn_mut()?
            .article_by_num_pipelined(&nums, ctx.batch_size)
            .await?;
        let mut found_batch = Vec::with_capacity(res.len());
        for (target, (_num, art)) in cur_chunk.iter().zip(res) {
            match art {
                ArticleResult::Found { raw, .. } => {
                    found_batch.push((target.aid, raw));
                }
                ArticleResult::NotFound { .. } => {
                    missing += 1;
                }
            }
        }
        if !found_batch.is_empty() {
            ctx.tx
                .send(found_batch)
                .await
                .map_err(|e| SyncError::Task(e.to_string()))?;
        }
        match pop_chunk(&ctx.queue) {
            Some(next) => cur_chunk = next,
            None => break,
        }
    }
    let audit = sess.finish().await?;
    Ok((missing, audit))
}

/// Download a single uncached NNTP article over a read-only
/// connection without holding any [`StoreWriter`] or cache-pack lock
/// across network I/O.
///
/// Pair with [`persist_downloaded_article`] to append the payload to
/// cache `.nnpk` and commit metadata in SQLite.
///
/// # Cancellation
///
/// Cancel-safe: performs only read-only store lookup and network
/// fetch; dropping mid-transfer discards the dirty socket without
/// modifying `.nnpk` or SQLite.
///
/// # Errors
///
/// Returns [`SyncError`] on store read, auth, or network failure.
pub async fn download_nntp_article_configured(
    readers: &StoreReaderPool,
    aid: Aid,
    resolved: &ResolvedNntpServer,
    pool: Option<&ServerPool>,
) -> Result<ArticleDownload, SyncError> {
    let probe: Option<(String, bool)> =
        tokio::task::spawn_blocking({
            let rp = readers.clone();
            move || -> Result<Option<(String, bool)>, SyncError> {
                Ok(rp.with_reader(|reader| {
                    let Some(rec) = reader.article_record(aid)?
                    else {
                        return Ok(None);
                    };
                    if rec.loc.is_some() {
                        return Ok(Some((String::new(), false)));
                    }
                    let needs_header_upgrade = rec.state
                        == ArticleState::Sparse.as_i64()
                        || (rec.xflags & nnus_store::XFLAG_FORGOTTEN)
                            != 0;
                    Ok(Some((rec.mid, needs_header_upgrade)))
                })?)
            }
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

    let Some((mid, needs_header_upgrade)) = probe else {
        return Ok(ArticleDownload::NotFound);
    };
    if mid.is_empty() {
        return Ok(ArticleDownload::AlreadyCached);
    }

    let art = if let Some(p) = pool {
        let mid_c = mid.clone();
        p.with_retry(move |conn| {
            let m = mid_c.clone();
            Box::pin(async move { conn.article_by_mid(&m).await })
        })
        .await?
    } else {
        let mut conn = NntpConn::connect_readonly_configured(
            resolved.connect.clone(),
            resolved.auth.clone(),
        )
        .await?;
        let fetch_res = conn.article_by_mid(&mid).await;
        let _ = conn.quit().await;
        fetch_res?
    };

    match art {
        ArticleResult::Found { raw, .. } => {
            Ok(ArticleDownload::Downloaded {
                mid,
                raw,
                needs_header_upgrade,
            })
        }
        ArticleResult::NotFound { .. } => {
            Ok(ArticleDownload::RemoteAbsent)
        }
    }
}

/// Persist an [`ArticleDownload`] into cache `.nnpk` and SQLite
/// using an existing [`StoreWriter`] (pack flush strictly before
/// SQLite commit).
///
/// # Errors
///
/// Returns [`SyncError`] on pack, store, or thread failure.
pub fn persist_downloaded_article(
    writer: &StoreWriter,
    aid: Aid,
    download: ArticleDownload,
    cache_dir: &Path,
    dict_path: Option<&Path>,
) -> Result<ArticleFetchOutcome, SyncError> {
    match download {
        ArticleDownload::AlreadyCached => {
            Ok(ArticleFetchOutcome::AlreadyCached)
        }
        ArticleDownload::NotFound => {
            Ok(ArticleFetchOutcome::NotFound)
        }
        ArticleDownload::RemoteAbsent => {
            let now = now_unix_secs();
            let _ = writer.mark_remote_absent(vec![aid], now)?;
            Ok(ArticleFetchOutcome::RemoteAbsent)
        }
        ArticleDownload::Downloaded {
            mid,
            raw,
            needs_header_upgrade,
        } => {
            let mut roller =
                CachePackRoller::open(writer, cache_dir, dict_path)?;
            let body_h = xxh3_128(&raw).to_le_bytes();
            let rec = roller.append(writer, aid, &raw)?;
            let (mime_class, extra) = classify_extra(&raw);
            let meta = roller.sync_current()?;
            if needs_header_upgrade {
                let parsed = parse_rfc5322_headers(&raw, &mid);
                let _ = writer.upgrade_referred_articles(
                    vec![ReferredArticleUpdate {
                        aid,
                        loc: rec.loc,
                        body_h,
                        bytes: i64::from(rec.raw_len),
                        lines: parsed.lines,
                        mime_class,
                        extra,
                        date: parsed.date,
                        subject: parsed.subject,
                        author: parsed.author,
                        refs: parsed.refs_blob,
                        subj_h: parsed.subj_h,
                    }],
                    meta,
                )?;
                let _ = stitch_referred_articles(
                    writer,
                    &[ReferredStitchItem {
                        aid,
                        ref_mids: parsed.ref_mids,
                        refs_malformed: parsed.refs_malformed,
                    }],
                )?;
            } else {
                let _ = writer.record_fetched_bodies(
                    vec![FetchedBodyUpdate {
                        aid,
                        loc: rec.loc,
                        body_h,
                        bytes: i64::from(rec.raw_len),
                        mime_class,
                        extra,
                    }],
                    meta,
                )?;
            }
            Ok(ArticleFetchOutcome::Fetched(raw))
        }
    }
}

/// Download a batch of articles by RFC 5322 `Message-ID` over a
/// read-only pipelined NNTP connection without holding any
/// [`StoreWriter`] or cache-pack lock across network I/O.
///
/// # Cancellation
///
/// Cancel-safe: holds no pack or writer locks across network I/O;
/// dropping mid-wave discards the dirty pooled socket cleanly.
///
/// # Errors
///
/// Returns [`SyncError`] on connection, authentication, or NNTP
/// protocol failure.
pub async fn fetch_nntp_mids_pipelined(
    runtime: &NntpRuntime,
    resolved: &ResolvedNntpServer,
    mids: &[String],
) -> Result<(Vec<(String, Option<Vec<u8>>)>, VerbAudit), SyncError> {
    if mids.is_empty() {
        return Ok((Vec::new(), VerbAudit::default()));
    }
    let pool = runtime.pool_for(resolved);
    let mut sess = SessionHandle::open(
        &resolved.connect,
        resolved.auth.as_ref(),
        Some(&pool),
    )
    .await?;
    let res = match sess
        .conn_mut()?
        .article_by_mid_pipelined(mids, MAX_IN_FLIGHT_DEFAULT)
        .await
    {
        Ok(items) => items,
        Err(err)
            if sess.is_reused_pooled()
                && ServerPool::is_retryable_error(&err) =>
        {
            sess = sess
                .reopen_fresh(
                    &resolved.connect,
                    resolved.auth.as_ref(),
                    Some(&pool),
                )
                .await?;
            sess.conn_mut()?
                .article_by_mid_pipelined(mids, MAX_IN_FLIGHT_DEFAULT)
                .await?
        }
        Err(err) => return Err(err.into()),
    };
    let audit = sess.finish().await?;
    let mapped = res
        .into_iter()
        .map(|(m, art)| match art {
            ArticleResult::Found { raw, .. } => (m, Some(raw)),
            ArticleResult::NotFound { .. } => (m, None),
        })
        .collect();
    Ok((mapped, audit))
}

/// Persist a batch of downloaded referred articles and `430` absent
/// candidates using an existing [`StoreWriter`] (pack flush strictly
/// before SQLite commit, followed by authoritative thread stitching).
///
/// Returns `(referred, marked_absent, provisional_overrides)`.
///
/// # Errors
///
/// Returns [`SyncError`] on pack, store, or thread-stitching error.
pub fn persist_referred_articles_batch(
    writer: &StoreWriter,
    found: Vec<(Aid, String, Vec<u8>)>,
    absent: Vec<Aid>,
    cache_dir: &Path,
    dict_path: Option<&Path>,
    now: i64,
) -> Result<(usize, usize, usize), SyncError> {
    let mut n_referred = 0usize;
    let mut n_overrides = 0usize;

    if !found.is_empty() {
        let mut roller =
            CachePackRoller::open(writer, cache_dir, dict_path)?;
        let mut updates = Vec::with_capacity(found.len());
        let mut stitches = Vec::with_capacity(found.len());

        for (aid, mid, raw) in found {
            if roller.needs_roll()
                && let Some(sm) = roller.seal_active()?
            {
                n_referred +=
                    flush_referred_pack(writer, &mut updates, sm)?;
            }
            let body_h = xxh3_128(&raw).to_le_bytes();
            let parsed = parse_rfc5322_headers(&raw, &mid);
            let rec = roller.append(writer, aid, &raw)?;
            let (mime_class, extra) = classify_extra(&raw);
            updates.push(ReferredArticleUpdate {
                aid,
                loc: rec.loc,
                body_h,
                bytes: i64::from(rec.raw_len),
                lines: parsed.lines,
                mime_class,
                extra,
                date: parsed.date,
                subject: parsed.subject,
                author: parsed.author,
                refs: parsed.refs_blob,
                subj_h: parsed.subj_h,
            });
            stitches.push(ReferredStitchItem {
                aid,
                ref_mids: parsed.ref_mids,
                refs_malformed: parsed.refs_malformed,
            });
        }

        if !updates.is_empty() {
            let meta = roller.sync_current()?;
            n_referred +=
                writer.upgrade_referred_articles(updates, meta)?;
        }
        let st = stitch_referred_articles(writer, &stitches)?;
        n_overrides = st.provisional_overrides;
    }

    let n_absent = if !absent.is_empty() {
        writer.mark_remote_absent(absent, now)?
    } else {
        0
    };

    Ok((n_referred, n_absent, n_overrides))
}

/// Fetch a single uncached NNTP article (`Overview`, `Forgotten`, or
/// `Sparse`) by `Message-ID` over a read-only connection and commit
/// it durably into cache `.nnpk` and SQLite.
///
/// # Cancellation
///
/// Cancel-safe across network I/O: if dropped before the blocking
/// pack flush and SQLite commit, no partial state is written.
///
/// # Errors
///
/// Returns [`SyncError`] on network, auth, pack, store, or thread
/// failure.
pub async fn fetch_nntp_article_configured(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    aid: Aid,
    resolved: &ResolvedNntpServer,
    pool: Option<&ServerPool>,
    cache_dir: &Path,
    dict_path: Option<&Path>,
) -> Result<ArticleFetchOutcome, SyncError> {
    let download = download_nntp_article_configured(
        readers, aid, resolved, pool,
    )
    .await?;
    match download {
        ArticleDownload::NotFound => {
            return Ok(ArticleFetchOutcome::NotFound);
        }
        ArticleDownload::AlreadyCached => {
            return Ok(ArticleFetchOutcome::AlreadyCached);
        }
        ArticleDownload::Downloaded { .. }
        | ArticleDownload::RemoteAbsent => {}
    }

    let w = writer.clone();
    let cdir = cache_dir.to_path_buf();
    let dp = dict_path.map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || {
        persist_downloaded_article(
            &w,
            aid,
            download,
            &cdir,
            dp.as_deref(),
        )
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

/// Explicitly fetch a single `Forgotten`
/// (`Overview` + `XFLAG_FORGOTTEN`) article by `Message-ID` over a
/// read-only NNTP connection and restore headers and body.
///
/// # Cancellation
///
/// Cancel-safe across network I/O: dropping before the blocking pack
/// flush and SQLite commit leaves the `Forgotten` row unchanged.
///
/// # Errors
///
/// Returns [`SyncError`] on network, pack, store, or thread failure.
pub async fn restore_forgotten_nntp_article(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    aid: Aid,
    endpoint: &str,
    cache_dir: &Path,
    dict_path: Option<&Path>,
) -> Result<ForgottenRestoreOutcome, SyncError> {
    let resolved =
        ResolvedNntpServer::from_plain_endpoint("nntp", endpoint)?;
    restore_forgotten_nntp_article_configured(
        writer, readers, aid, &resolved, None, cache_dir, dict_path,
    )
    .await
}

/// Explicitly fetch a single `Forgotten` article using full
/// transport, credential, and pool configuration.
///
/// # Cancellation
///
/// Cancel-safe across network I/O: dropping before the blocking pack
/// flush and SQLite commit leaves the `Forgotten` row unchanged.
///
/// # Errors
///
/// Returns [`SyncError`] on network, auth, pack, store, or thread
/// failure.
pub async fn restore_forgotten_nntp_article_configured(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    aid: Aid,
    resolved: &ResolvedNntpServer,
    pool: Option<&ServerPool>,
    cache_dir: &Path,
    dict_path: Option<&Path>,
) -> Result<ForgottenRestoreOutcome, SyncError> {
    let mid_opt: Option<String> = tokio::task::spawn_blocking({
        let rp = readers.clone();
        move || -> Result<Option<String>, SyncError> {
            Ok(rp.with_reader(|reader| {
                let Some(rec) = reader.article_record(aid)? else {
                    return Ok(None);
                };
                if rec.loc.is_none()
                    && rec.state == 1
                    && (rec.xflags & (1 << 2)) != 0
                {
                    Ok(Some(rec.mid))
                } else {
                    Ok(None)
                }
            })?)
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    let Some(mid) = mid_opt else {
        return Ok(ForgottenRestoreOutcome::NotForgotten);
    };

    let art = if let Some(p) = pool {
        let mid_c = mid.clone();
        p.with_retry(move |conn| {
            let m = mid_c.clone();
            Box::pin(async move { conn.article_by_mid(&m).await })
        })
        .await?
    } else {
        let mut conn = NntpConn::connect_readonly_configured(
            resolved.connect.clone(),
            resolved.auth.clone(),
        )
        .await?;
        let fetch_res = conn.article_by_mid(&mid).await;
        let _ = conn.quit().await;
        fetch_res?
    };

    match art {
        ArticleResult::Found { raw, .. } => {
            tokio::task::spawn_blocking({
                let w = writer.clone();
                let cdir = cache_dir.to_path_buf();
                let dp = dict_path.map(Path::to_path_buf);
                move || -> Result<
                    ForgottenRestoreOutcome,
                    SyncError,
                > {
                    let mut roller = CachePackRoller::open(
                        &w,
                        &cdir,
                        dp.as_deref(),
                    )?;
                    let body_h = xxh3_128(&raw).to_le_bytes();
                    let parsed = parse_rfc5322_headers(&raw, &mid);
                    let rec = roller.append(&w, aid, &raw)?;
                    let (mime_class, extra) = classify_extra(&raw);
                    let meta = roller.sync_current()?;
                    let _ = w.upgrade_referred_articles(
                        vec![ReferredArticleUpdate {
                            aid,
                            loc: rec.loc,
                            body_h,
                            bytes: i64::from(rec.raw_len),
                            lines: parsed.lines,
                            mime_class,
                            extra,
                            date: parsed.date,
                            subject: parsed.subject,
                            author: parsed.author,
                            refs: parsed.refs_blob,
                            subj_h: parsed.subj_h,
                        }],
                        meta,
                    )?;
                    let _ = stitch_referred_articles(
                        &w,
                        &[ReferredStitchItem {
                            aid,
                            ref_mids: parsed.ref_mids,
                            refs_malformed: parsed.refs_malformed,
                        }],
                    )?;
                    Ok(ForgottenRestoreOutcome::Restored(raw))
                }
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))?
        }
        ArticleResult::NotFound { .. } => {
            let now = now_unix_secs();
            tokio::task::spawn_blocking({
                let w = writer.clone();
                move || -> Result<
                    ForgottenRestoreOutcome,
                    SyncError,
                > {
                    let _ = w.mark_remote_absent(vec![aid], now)?;
                    Ok(ForgottenRestoreOutcome::RemoteAbsent)
                }
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))?
        }
    }
}
