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

//! NNTP batch body checkout (`nnusctl fetch`), `<Message-ID>` online
//! ancestor referral (`nnusctl refer`), cache `.nnpk` rolling writer,
//! and read-only body/refer benchmarks.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use nnus_core::{Aid, CredentialSource, PackId};
use nnus_nntp::{
    ArticleResult, DEFAULT_IO_TIMEOUT, MAX_IN_FLIGHT_DEFAULT,
    NntpConn, NntpConnectConfig, ServerPool, VerbAudit,
};
use nnus_pack::{
    CACHE_TARGET_BYTES, DEFAULT_ZSTD_LEVEL, PackDict, PackWriter,
    Pool, RecordKind, init_pack_dir,
};
use nnus_store::{
    ArticleState, FetchSelector, FetchedBodyUpdate, PackMetaUpdate,
    PendingBodyTarget, ReferredArticleUpdate, StoreReader,
    StoreWriter, mid_hash, normalize_mid, parse_refs_tokens,
    parse_rfc2822_timestamp, subj_hash,
};
use nnus_thread::{
    ReferredStitchItem, stitch_referred_articles,
    verify_thread_invariants,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use xxhash_rust::xxh3::xxh3_128;

use crate::SyncError;
use crate::nntp::shutdown_writer;
use crate::runtime::{
    NntpRuntime, ResolvedNntpServer, SessionHandle,
};

/// Maximum recursive ancestor referral depth.
pub const MAX_REFER_DEPTH: usize = 74;

/// Cooldown window (30 days) before retrying a `430`
/// `xflags.remote_absent` `Message-ID`.
pub const REMOTE_ABSENT_COOLDOWN_SECS: i64 = 30 * 86_400;

/// Default article cap for [`refer_thread`] (`A T`).
pub const DEFAULT_REFER_THREAD_LIMIT: usize = 500;

const DEFAULT_ARTICLE_BATCH: usize = 400;
const BODY_CHANNEL_CAP: usize = 8;
const BODY_FLUSH_THRESHOLD: usize = 1000;

/// Depth selector for [`refer_ancestors`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReferDepth {
    /// Refer up to `n` parent hops along the ancestor chain.
    Parent(usize),
    /// Recursively refer missing ancestors up to [`MAX_REFER_DEPTH`].
    #[default]
    Root,
}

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

/// Configuration for [`refer_ancestors`].
#[derive(Debug, Clone)]
pub struct ReferConfig {
    /// NNTP server `host:port` endpoint.
    pub endpoint: String,
    /// Starting article ID whose ancestor chain should be referred.
    pub aid: Aid,
    /// Referral depth (`One` or `Root`).
    pub depth: ReferDepth,
    /// Cache pool root directory (`$XDG_CACHE_HOME/nnus/cache`).
    pub cache_dir: PathBuf,
    /// Optional 64 KiB Zstd dictionary file path.
    pub dict_path: Option<PathBuf>,
    /// Optional Unix timestamp override for cooldown evaluation
    /// (`None` uses system wall clock).
    pub now_secs: Option<i64>,
    /// Optional rich NNTP transport configuration.
    pub connect: Option<NntpConnectConfig>,
    /// Optional pluggable credential source.
    pub auth: Option<Arc<dyn CredentialSource>>,
    /// Optional shared per-server connection pool.
    pub pool: Option<ServerPool>,
}

impl ReferConfig {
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

/// Summary returned by [`refer_ancestors`].
#[derive(Debug, Clone, Serialize)]
pub struct ReferReport {
    /// Starting `aid`.
    pub start_aid: i64,
    /// Sparse rows referred (`220`) and upgraded to `Fetched`.
    pub referred: usize,
    /// Sparse marked `xflags.remote_absent` after `430`.
    pub marked_absent: usize,
    /// Sparse skipped due to active 30-day `remote_absent`
    /// cooldown (zero network requests issued).
    pub skipped_cooldown: usize,
    /// `provisional_parent` edges overridden during stitching.
    pub provisional_overrides: usize,
    /// Number of pipelined RTT waves executed.
    pub rounds: usize,
    /// Post-refer I1–I3 invariant check result.
    pub invariants_ok: bool,
    /// Combined transmitted NNTP verb audit.
    pub audit: VerbAudit,
}

/// Configuration for [`refer_thread`] (`A T`).
#[derive(Debug, Clone)]
pub struct ReferThreadConfig {
    /// NNTP server `host:port` endpoint.
    pub endpoint: String,
    /// Starting article ID inside the thread.
    pub aid: Aid,
    /// Optional group scope for reporting `group_articles`.
    pub group: Option<String>,
    /// Maximum articles to fetch/refer in one thread (default 500).
    pub limit: usize,
    /// Cache pool root directory (`$XDG_CACHE_HOME/nnus/cache`).
    pub cache_dir: PathBuf,
    /// Optional 64 KiB Zstd dictionary file path.
    pub dict_path: Option<PathBuf>,
    /// Optional Unix timestamp override for cooldown evaluation.
    pub now_secs: Option<i64>,
    /// Optional rich NNTP transport configuration.
    pub connect: Option<NntpConnectConfig>,
    /// Optional pluggable credential source.
    pub auth: Option<Arc<dyn CredentialSource>>,
    /// Optional shared per-server connection pool.
    pub pool: Option<ServerPool>,
}

impl ReferThreadConfig {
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

/// Summary returned by [`refer_thread`].
#[derive(Debug, Clone, Serialize)]
pub struct ReferThreadReport {
    /// Starting `aid`.
    pub start_aid: i64,
    /// Resolved thread root `aid`.
    pub root_aid: i64,
    /// Optional requested group scope.
    pub group: Option<String>,
    /// Effective per-call fetch limit.
    pub limit: usize,
    /// Total articles belonging to `root_aid` after referral.
    pub thread_articles: usize,
    /// Articles in `group` belonging to `root_aid` (or
    /// `thread_articles` when `group` is `None`).
    pub group_articles: usize,
    /// Sparse/forgotten articles newly fetched (`220`) and upgraded.
    pub referred: usize,
    /// Articles marked `remote_absent` after `430`.
    pub marked_absent: usize,
    /// Candidates skipped due to 30-day `remote_absent` cooldown.
    pub skipped_cooldown: usize,
    /// Whether `limit` truncated further referrals.
    pub truncated: bool,
    /// Post-refer I1–I3 thread invariant status.
    pub invariants_ok: bool,
    /// Combined transmitted NNTP verb audit.
    pub audit: VerbAudit,
}

/// Configuration for [`refer_article`] (`M-^`).
#[derive(Debug, Clone)]
pub struct ReferArticleConfig {
    /// NNTP server `host:port` endpoint.
    pub endpoint: String,
    /// Target RFC 5322 `Message-ID` (with or without `<>`).
    pub mid: String,
    /// Cache pool root directory (`$XDG_CACHE_HOME/nnus/cache`).
    pub cache_dir: PathBuf,
    /// Optional 64 KiB Zstd dictionary file path.
    pub dict_path: Option<PathBuf>,
    /// Optional Unix timestamp override for cooldown evaluation.
    pub now_secs: Option<i64>,
    /// Optional rich NNTP transport configuration.
    pub connect: Option<NntpConnectConfig>,
    /// Optional pluggable credential source.
    pub auth: Option<Arc<dyn CredentialSource>>,
    /// Optional shared per-server connection pool.
    pub pool: Option<ServerPool>,
}

impl ReferArticleConfig {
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

/// Summary returned by [`refer_article`].
#[derive(Debug, Clone, Serialize)]
pub struct ReferArticleReport {
    /// Normalized `Message-ID` (without angle brackets).
    pub mid: String,
    /// Local `article.id` (existing or newly created).
    pub aid: Option<i64>,
    /// Whether the article body is now locally present.
    pub found: bool,
    /// True if already locally stored with zero network RTTs.
    pub already_local: bool,
    /// True if fetched (`220`) from NNTP during this call.
    pub fetched: bool,
    /// True if server returned `430` or cooldown blocked fetch.
    pub remote_absent: bool,
    /// Post-refer I1–I3 thread invariant status.
    pub invariants_ok: bool,
    /// Combined transmitted NNTP verb audit.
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

/// Rolling cache-pool `.nnpk` writer flushing data before DB commit.
struct CachePackRoller {
    gen_dir: PathBuf,
    generation: i64,
    target_bytes: u64,
    dict: Option<PackDict>,
    dict_id: i64,
    active: Option<(PackWriter, PathBuf, i64, i64)>,
    packs_created: usize,
}

impl CachePackRoller {
    fn open(
        writer: &StoreWriter,
        cache_dir: &Path,
        dict_path: Option<&Path>,
    ) -> Result<Self, SyncError> {
        Self::open_with_target(
            writer,
            cache_dir,
            dict_path,
            CACHE_TARGET_BYTES,
        )
    }

    fn open_with_target(
        writer: &StoreWriter,
        cache_dir: &Path,
        dict_path: Option<&Path>,
        target_bytes: u64,
    ) -> Result<Self, SyncError> {
        let generation = 1i64;
        let gen_dir = cache_dir.join(format!("g{generation}"));
        let _ = init_pack_dir(&gen_dir)?;

        let (dict, dict_id) = if let Some(dp) = dict_path {
            let raw_dict = fs::read(dp)?;
            let digest = Sha256::digest(&raw_dict);
            let mut full_sha = [0u8; 32];
            full_sha.copy_from_slice(digest.as_slice());
            let id_u32 = writer.register_zdict(
                "cache",
                full_sha,
                &dp.display().to_string(),
                0,
            )?;
            let loaded = PackDict::load(id_u32, "cache", dp)?;
            (Some(loaded), i64::from(id_u32))
        } else {
            let zero_sha = [0u8; 32];
            writer.ensure_zdict_row(0, "none", &zero_sha, "", 0)?;
            (None, 0)
        };

        Ok(Self {
            gen_dir,
            generation,
            target_bytes: target_bytes.max(1),
            dict,
            dict_id,
            active: None,
            packs_created: 0,
        })
    }

    fn needs_roll(&self) -> bool {
        self.active.as_ref().is_some_and(|(pw, _, _, _)| {
            pw.current_offset() >= self.target_bytes
        })
    }

    fn seal_active(
        &mut self,
    ) -> Result<Option<PackMetaUpdate>, SyncError> {
        let Some((old_pw, old_path, frames, bytes)) =
            self.active.take()
        else {
            return Ok(None);
        };
        let rep = old_pw.seal()?;
        Ok(Some(PackMetaUpdate {
            pack_id: rep.pack_id,
            pool: Pool::Cache as i64,
            generation: self.generation,
            path: old_path.display().to_string(),
            dict_id: self.dict_id,
            level: i64::from(DEFAULT_ZSTD_LEVEL),
            state: 1,
            frames,
            bytes: rep.file_size as i64,
            live_frames: frames,
            live_bytes: bytes,
            sealed: Some(now_unix_secs()),
        }))
    }

    fn ensure_open(
        &mut self,
        writer: &StoreWriter,
    ) -> Result<(), SyncError> {
        if self.active.is_some() {
            return Ok(());
        }
        let pid: PackId = writer.allocate_next_pack_id()?;
        let path =
            self.gen_dir.join(format!("pk-{:06}.nnpk", pid.get()));
        let pw = PackWriter::create(
            &path,
            Pool::Cache,
            pid,
            self.dict.as_ref(),
        )?;
        // Register the new open pack row immediately so subsequent
        // rolls never reuse `pid` and startup recovery tracks
        // every open packfile even on early SIGKILL.
        writer.upsert_pack_meta(PackMetaUpdate {
            pack_id: pid,
            pool: Pool::Cache as i64,
            generation: self.generation,
            path: path.display().to_string(),
            dict_id: self.dict_id,
            level: i64::from(DEFAULT_ZSTD_LEVEL),
            state: 0,
            frames: 0,
            bytes: pw.current_offset() as i64,
            live_frames: 0,
            live_bytes: 0,
            sealed: None,
        })?;
        self.packs_created += 1;
        self.active = Some((pw, path, 0, 0));
        Ok(())
    }

    fn append(
        &mut self,
        writer: &StoreWriter,
        aid: Aid,
        raw: &[u8],
    ) -> Result<nnus_pack::AppendReceipt, SyncError> {
        self.ensure_open(writer)?;
        let Some((ref mut pw, _, ref mut frames, ref mut bytes)) =
            self.active
        else {
            return Err(SyncError::Task(
                "pack roller has no active writer".to_owned(),
            ));
        };
        let rec = pw.append(aid, RecordKind::ArticleRaw, raw)?;
        *frames += 1;
        *bytes += i64::from(rec.comp_len);
        Ok(rec)
    }

    fn sync_current(
        &mut self,
    ) -> Result<Option<PackMetaUpdate>, SyncError> {
        let Some((ref mut pw, ref path, frames, bytes)) = self.active
        else {
            return Ok(None);
        };
        pw.sync()?;
        Ok(Some(PackMetaUpdate {
            pack_id: pw.header().pack_id,
            pool: Pool::Cache as i64,
            generation: self.generation,
            path: path.display().to_string(),
            dict_id: self.dict_id,
            level: i64::from(DEFAULT_ZSTD_LEVEL),
            state: 0,
            frames,
            bytes: pw.current_offset() as i64,
            live_frames: frames,
            live_bytes: bytes,
            sealed: None,
        }))
    }
}

fn flush_referred_pack(
    writer: &StoreWriter,
    updates: &mut Vec<ReferredArticleUpdate>,
    pack_meta: PackMetaUpdate,
) -> Result<usize, SyncError> {
    if updates.is_empty() {
        writer.upsert_pack_meta(pack_meta)?;
        Ok(0)
    } else {
        let batch = std::mem::take(updates);
        Ok(writer
            .upgrade_referred_articles(batch, Some(pack_meta))?)
    }
}

pub(crate) fn classify_extra(
    raw: &[u8],
) -> (Option<i64>, Option<String>) {
    let (cls, extra_hdrs) =
        nnus_mime::classify_and_extract_extra(raw);
    let extra =
        extra_hdrs.and_then(|e| serde_json::to_string(&e).ok());
    (Some(cls.as_i64()), extra)
}

/// Fetch raw RFC 5322 bodies for pending (`loc IS NULL`) articles in
/// `cfg.group`, compressing into cache `.nnpk` files and flushing
/// before recording `loc`/`body_h`/`index_queue` in SQLite.
///
/// Crossposted articles sharing an `aid` are downloaded and stored
/// once; interrupted fetches resume cleanly without duplicate frames.
///
/// # Errors
///
/// Returns [`SyncError`] on network, pack, or store failure.
pub async fn fetch_nntp_bodies(
    db_path: &Path,
    cfg: &FetchConfig,
) -> Result<BodyFetchReport, SyncError> {
    let started = Instant::now();
    let db_owned = db_path.to_path_buf();

    let writer = Arc::new(
        tokio::task::spawn_blocking({
            let p = db_owned.clone();
            move || StoreWriter::open(&p)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??,
    );

    let res = fetch_nntp_bodies_inner(
        &db_owned,
        cfg,
        Arc::clone(&writer),
        started,
    )
    .await;

    let shutdown_res = shutdown_writer(writer).await;
    let report = res?;
    shutdown_res?;
    Ok(report)
}

async fn fetch_nntp_bodies_inner(
    db_owned: &Path,
    cfg: &FetchConfig,
    writer: Arc<StoreWriter>,
    started: Instant,
) -> Result<BodyFetchReport, SyncError> {
    let targets: Vec<PendingBodyTarget> =
        tokio::task::spawn_blocking({
            let p = db_owned.to_path_buf();
            let fname = cfg.group.clone();
            let srv = cfg
                .connect
                .as_ref()
                .map(|c| c.server_name.clone())
                .filter(|s| !s.is_empty());
            let sel = cfg.selector.clone();
            move || -> Result<Vec<PendingBodyTarget>, SyncError> {
                let reader = StoreReader::open(&p)?;
                let Some(gid) = reader.resolve_group_on_server(
                    &fname,
                    srv.as_deref(),
                )?
                else {
                    return Err(SyncError::InvalidArg(format!(
                        "group '{fname}' not found"
                    )));
                };
                Ok(reader.pending_body_targets(gid, &sel)?)
            }
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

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

    let (tx, mut rx) =
        mpsc::channel::<Vec<(Aid, Vec<u8>)>>(BODY_CHANNEL_CAP);

    // Dedicated blocking pack+DB consumer flushing packs before DB.
    let sink_handle = tokio::task::spawn_blocking({
        let w = Arc::clone(&writer);
        let cache_dir = cfg.cache_dir.clone();
        let dict_path = cfg.dict_path.clone();
        move || -> Result<(usize, u64, u64, usize), SyncError> {
            let mut roller = CachePackRoller::open(
                &w,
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
                    if roller.needs_roll() {
                        // Seal & commit all pending frames from the
                        // closing pack BEFORE opening the next pack.
                        if let Some(sealed_meta) =
                            roller.seal_active()?
                        {
                            if !pending.is_empty() {
                                let flush =
                                    std::mem::take(&mut pending);
                                let _ = w.record_fetched_bodies(
                                    flush,
                                    Some(sealed_meta),
                                )?;
                            } else {
                                w.upsert_pack_meta(sealed_meta)?;
                            }
                        }
                    }
                    let body_h = xxh3_128(&raw).to_le_bytes();
                    let rec = roller.append(&w, aid, &raw)?;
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
                        let _ =
                            w.record_fetched_bodies(flush, meta)?;
                    }
                }
            }

            if !pending.is_empty() {
                let meta = roller.sync_current()?;
                let _ = w.record_fetched_bodies(pending, meta)?;
            }
            Ok((stored, raw_total, comp_total, roller.packs_created))
        }
    });

    // Concurrent NNTP article workers.
    let connect_cfg = cfg.effective_connect()?;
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
        let q = Arc::clone(&queue);
        let c = Arc::clone(&cancel);
        let conn_cfg = connect_cfg.clone();
        let auth_c = cfg.auth.clone();
        let pool_c = cfg.pool.clone();
        let grp = cfg.group.clone();
        let tx_c = tx.clone();
        workers.spawn(async move {
            let mut missing = 0usize;
            if c.load(Ordering::Relaxed) {
                return Ok::<(usize, VerbAudit), SyncError>((
                    0,
                    VerbAudit::default(),
                ));
            }
            let first = pop_chunk(&q);
            let Some(mut cur_chunk) = first else {
                return Ok::<(usize, VerbAudit), SyncError>((
                    0,
                    VerbAudit::default(),
                ));
            };
            let mut sess = SessionHandle::open(
                &conn_cfg,
                auth_c.as_ref(),
                pool_c.as_ref(),
            )
            .await?;
            match sess.conn_mut()?.select_group(&grp).await {
                Ok(_) => {}
                Err(err)
                    if sess.is_reused_pooled()
                        && ServerPool::is_retryable_error(&err) =>
                {
                    sess = sess
                        .reopen_fresh(
                            &conn_cfg,
                            auth_c.as_ref(),
                            pool_c.as_ref(),
                        )
                        .await?;
                    let _ =
                        sess.conn_mut()?.select_group(&grp).await?;
                }
                Err(err) => return Err(err.into()),
            }

            loop {
                if c.load(Ordering::Relaxed) {
                    break;
                }
                let nums: Vec<u32> =
                    cur_chunk.iter().map(|t| t.artnum).collect();
                let res = sess
                    .conn_mut()?
                    .article_by_num_pipelined(&nums, batch_size)
                    .await?;
                let mut found_batch = Vec::with_capacity(res.len());
                for (target, (_num, art)) in cur_chunk.iter().zip(res)
                {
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
                    tx_c.send(found_batch).await.map_err(|e| {
                        SyncError::Task(e.to_string())
                    })?;
                }
                match pop_chunk(&q) {
                    Some(next) => cur_chunk = next,
                    None => break,
                }
            }
            let audit = sess.finish().await?;
            Ok((missing, audit))
        });
    }
    drop(tx);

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
                cancel.store(true, Ordering::Relaxed);
                if worker_err.is_none() {
                    worker_err = Some(e);
                    workers.abort_all();
                }
            }
            Err(e) => {
                cancel.store(true, Ordering::Relaxed);
                if worker_err.is_none() && !e.is_cancelled() {
                    worker_err = Some(SyncError::Task(e.to_string()));
                    workers.abort_all();
                }
            }
        }
    }

    // Always await the pack/DB sink first so completed batches commit
    // and consumer errors (e.g., missing dict / pack I/O) are never
    // masked by producer `channel closed` errors.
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

/// Refer missing `Sparse` ancestors along `cfg.aid`'s parent chain
/// via pipelined `ARTICLE <Message-ID>` waves (depth cap 74, 30-day
/// `430` `remote_absent` cooldown, `provisional_parent` override).
///
/// # Errors
///
/// Returns [`SyncError`] on network, pack, store, or thread failure.
pub async fn refer_ancestors(
    db_path: &Path,
    cfg: &ReferConfig,
) -> Result<ReferReport, SyncError> {
    let db_owned = db_path.to_path_buf();

    let writer = Arc::new(
        tokio::task::spawn_blocking({
            let p = db_owned.clone();
            move || StoreWriter::open(&p)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??,
    );

    let res =
        refer_ancestors_inner(&db_owned, cfg, Arc::clone(&writer))
            .await;

    let shutdown_res = shutdown_writer(writer).await;
    let mut report = res?;
    shutdown_res?;

    let invariants_ok = tokio::task::spawn_blocking(move || {
        let r = StoreReader::open(&db_owned)?;
        let inv = r.with_conn(|c| {
            verify_thread_invariants(c).map_err(|e| {
                nnus_store::StoreError::InvalidInput(e.to_string())
            })
        })?;
        Ok::<bool, SyncError>(inv.ok)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    report.invariants_ok = invariants_ok;
    Ok(report)
}

async fn refer_ancestors_inner(
    db_owned: &Path,
    cfg: &ReferConfig,
    writer: Arc<StoreWriter>,
) -> Result<ReferReport, SyncError> {
    let now = cfg.now_secs.unwrap_or_else(now_unix_secs);
    let connect_cfg = cfg.effective_connect()?;

    let mut conn: Option<SessionHandle> = None;
    let mut refer_roller: Option<CachePackRoller> = None;
    let mut referred = 0usize;
    let mut marked_absent = 0usize;
    let mut skipped_cooldown = 0usize;
    let mut provisional_overrides = 0usize;
    let mut rounds = 0usize;
    let mut attempted: HashSet<i64> = HashSet::new();

    let max_rounds = match cfg.depth {
        ReferDepth::Parent(n) => n.clamp(1, MAX_REFER_DEPTH),
        ReferDepth::Root => MAX_REFER_DEPTH,
    };
    for _round in 0..max_rounds {
        let chain = tokio::task::spawn_blocking({
            let p = db_owned.to_path_buf();
            let start = cfg.aid;
            move || -> Result<_, SyncError> {
                let r = StoreReader::open(&p)?;
                Ok(r.sparse_ancestor_chain(start, MAX_REFER_DEPTH)?)
            }
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

        let mut wave = Vec::new();
        for cand in chain {
            if !attempted.insert(cand.aid.get()) {
                continue;
            }
            let in_cooldown =
                (cand.xflags & nnus_store::XFLAG_REMOTE_ABSENT) != 0
                    && cand.checked_at.is_some_and(|ts| {
                        now.saturating_sub(ts)
                            < REMOTE_ABSENT_COOLDOWN_SECS
                    });
            if in_cooldown {
                skipped_cooldown += 1;
                continue;
            }
            wave.push(cand);
            if matches!(cfg.depth, ReferDepth::Parent(_)) {
                break;
            }
        }

        if wave.is_empty() {
            break;
        }
        rounds += 1;

        if conn.is_none() {
            conn = Some(
                SessionHandle::open(
                    &connect_cfg,
                    cfg.auth.as_ref(),
                    cfg.pool.as_ref(),
                )
                .await?,
            );
        }
        let Some(ref mut active_conn) = conn else {
            break;
        };

        let mids: Vec<String> =
            wave.iter().map(|c| c.mid.clone()).collect();
        let results = active_conn
            .conn_mut()?
            .article_by_mid_pipelined(&mids, MAX_IN_FLIGHT_DEFAULT)
            .await?;

        let mut found_raw: Vec<(Aid, String, Vec<u8>)> = Vec::new();
        let mut absent_aids: Vec<Aid> = Vec::new();

        for (cand, (_mid, res)) in wave.into_iter().zip(results) {
            match res {
                ArticleResult::Found { raw, .. } => {
                    found_raw.push((cand.aid, cand.mid, raw));
                }
                ArticleResult::NotFound { .. } => {
                    absent_aids.push(cand.aid);
                }
            }
        }

        let (
            wave_referred,
            wave_absent,
            wave_overrides,
            returned_roller,
        ) = tokio::task::spawn_blocking({
            let w = Arc::clone(&writer);
            let cache_dir = cfg.cache_dir.clone();
            let dict_path = cfg.dict_path.clone();
            let mut roller_slot = refer_roller.take();
            move || -> Result<
                (usize, usize, usize, Option<CachePackRoller>),
                SyncError,
            > {
                let mut n_referred = 0usize;
                let mut n_overrides = 0usize;

                if !found_raw.is_empty() {
                    if roller_slot.is_none() {
                        roller_slot = Some(CachePackRoller::open(
                            &w,
                            &cache_dir,
                            dict_path.as_deref(),
                        )?);
                    }
                    let Some(ref mut roller) = roller_slot else {
                        return Err(SyncError::Task(
                            "missing refer pack roller".to_owned(),
                        ));
                    };
                    let mut updates =
                        Vec::with_capacity(found_raw.len());
                    let mut stitch_items =
                        Vec::with_capacity(found_raw.len());

                    for (aid, mid, raw) in found_raw {
                        if roller.needs_roll()
                            && let Some(sm) = roller.seal_active()?
                        {
                            if !updates.is_empty() {
                                let u =
                                    std::mem::take(&mut updates);
                                n_referred +=
                                    w.upgrade_referred_articles(
                                        u,
                                        Some(sm),
                                    )?;
                            } else {
                                w.upsert_pack_meta(sm)?;
                            }
                        }
                        let body_h = xxh3_128(&raw).to_le_bytes();
                        let parsed =
                            parse_rfc5322_headers(&raw, &mid);
                        let rec = roller.append(&w, aid, &raw)?;
                        let (mime_class, extra) =
                            classify_extra(&raw);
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
                        stitch_items.push(ReferredStitchItem {
                            aid,
                            ref_mids: parsed.ref_mids,
                            refs_malformed: parsed.refs_malformed,
                        });
                    }

                    if !updates.is_empty() {
                        let meta = roller.sync_current()?;
                        n_referred += w.upgrade_referred_articles(
                            updates, meta,
                        )?;
                    }
                    let st =
                        stitch_referred_articles(&w, &stitch_items)?;
                    n_overrides = st.provisional_overrides;
                }

                let n_absent = if !absent_aids.is_empty() {
                    w.mark_remote_absent(absent_aids, now)?
                } else {
                    0
                };
                Ok((
                    n_referred,
                    n_absent,
                    n_overrides,
                    roller_slot,
                ))
            }
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

        refer_roller = returned_roller;
        referred += wave_referred;
        marked_absent += wave_absent;
        provisional_overrides += wave_overrides;
    }

    let audit = if let Some(c) = conn {
        c.finish().await?
    } else {
        VerbAudit::default()
    };

    Ok(ReferReport {
        start_aid: cfg.aid.get(),
        referred,
        marked_absent,
        skipped_cooldown,
        provisional_overrides,
        rounds,
        invariants_ok: true,
        audit,
    })
}

/// Refer an entire thread rooted above `cfg.aid` (`A T`), referral
/// ancestors up to root and then iteratively fetching remaining
/// `Sparse` or `Forgotten` members in the thread up to `cfg.limit`
/// (default `500`), including cross-group thread members.
///
/// # Errors
///
/// Returns [`SyncError`] on network, pack, store, or thread failure.
pub async fn refer_thread(
    db_path: &Path,
    cfg: &ReferThreadConfig,
) -> Result<ReferThreadReport, SyncError> {
    let db_owned = db_path.to_path_buf();
    let limit = cfg.limit.max(1);
    let now = cfg.now_secs.unwrap_or_else(now_unix_secs);

    // 1. Refer ancestors up to root first so truncated `References`
    //    chains discover the true thread root.
    let connect_cfg = cfg.effective_connect()?;
    let anc_cfg = ReferConfig {
        endpoint: cfg.endpoint.clone(),
        aid: cfg.aid,
        depth: ReferDepth::Root,
        cache_dir: cfg.cache_dir.clone(),
        dict_path: cfg.dict_path.clone(),
        now_secs: Some(now),
        connect: Some(connect_cfg.clone()),
        auth: cfg.auth.clone(),
        pool: cfg.pool.clone(),
    };
    let anc_rep = refer_ancestors(&db_owned, &anc_cfg).await?;

    let mut total_audit = anc_rep.audit;
    let mut referred = anc_rep.referred;
    let mut marked_absent = anc_rep.marked_absent;
    let mut skipped_cooldown = anc_rep.skipped_cooldown;
    let mut truncated = false;

    let writer = Arc::new(
        tokio::task::spawn_blocking({
            let p = db_owned.clone();
            move || StoreWriter::open(&p)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??,
    );

    let loop_res: Result<i64, SyncError> = async {
        let mut conn: Option<SessionHandle> = None;
        let mut roller: Option<CachePackRoller> = None;
        let mut attempted: HashSet<i64> = HashSet::new();

        loop {
            type ThreadCand = (Aid, String, i64, Option<i64>);
            let remaining = limit.saturating_sub(referred);
            let (root_id, candidates) =
                tokio::task::spawn_blocking({
                    let p = db_owned.clone();
                    let start = cfg.aid;
                    move || -> Result<
                        (i64, Vec<ThreadCand>),
                        SyncError,
                    > {
                    let r = StoreReader::open(&p)?;
                    r.with_conn(|c| {
                        let mut root_stmt = c.prepare(concat!(
                            "SELECT COALESCE(root, id) ",
                            "FROM article WHERE id = ?1"
                        ))?;
                        let root_opt = root_stmt
                            .query_map([start.get()], |row| {
                                row.get::<_, i64>(0)
                            })?
                            .next()
                            .transpose()?;
                        let root_id = root_opt.ok_or_else(|| {
                            nnus_store::StoreError::NotFound(format!(
                                "article {}",
                                start.get()
                            ))
                        })?;
                        let mut stmt = c.prepare(concat!(
                            "SELECT id, mid, xflags, arrived ",
                            "FROM article ",
                            "WHERE (root = ?1 OR id = ?1) ",
                            "AND (state = ?2 OR (state = ?3 ",
                            "AND (xflags & ?4) <> 0)) ",
                            "ORDER BY id"
                        ))?;
                        let rows = stmt
                            .query_map(
                                (
                                    root_id,
                                    ArticleState::Sparse.as_i64(),
                                    ArticleState::Overview.as_i64(),
                                    nnus_store::XFLAG_FORGOTTEN,
                                ),
                                |row| {
                                    Ok((
                                        Aid::new(row.get(0)?),
                                        row.get::<_, String>(1)?,
                                        row.get::<_, i64>(2)?,
                                        row.get::<_, Option<i64>>(3)?,
                                    ))
                                },
                            )?
                            .collect::<Result<Vec<_>, _>>()?;
                        Ok((root_id, rows))
                    })
                    .map_err(SyncError::from)
                }
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))??;

            let mut wave = Vec::new();
            for (aid, mid, xflags, checked_at) in candidates {
                if !attempted.insert(aid.get()) {
                    continue;
                }
                let in_cooldown =
                    (xflags & nnus_store::XFLAG_REMOTE_ABSENT) != 0
                        && checked_at.is_some_and(|ts| {
                            now.saturating_sub(ts)
                                < REMOTE_ABSENT_COOLDOWN_SECS
                        });
                if in_cooldown {
                    skipped_cooldown += 1;
                    continue;
                }
                if wave.len() >= remaining {
                    truncated = true;
                    break;
                }
                wave.push((aid, mid));
            }

            if wave.is_empty() {
                if let Some(c) = conn {
                    total_audit.merge(&c.finish().await?);
                }
                return Ok(root_id);
            }

            if conn.is_none() {
                conn = Some(
                    SessionHandle::open(
                        &connect_cfg,
                        cfg.auth.as_ref(),
                        cfg.pool.as_ref(),
                    )
                    .await?,
                );
            }
            let Some(ref mut active_conn) = conn else {
                return Ok(root_id);
            };

            let mids: Vec<String> =
                wave.iter().map(|(_, m)| m.clone()).collect();
            let results = active_conn
                .conn_mut()?
                .article_by_mid_pipelined(
                    &mids,
                    MAX_IN_FLIGHT_DEFAULT,
                )
                .await?;

            let mut found_raw = Vec::new();
            let mut absent_aids = Vec::new();
            for ((aid, mid), (_m, res)) in
                wave.into_iter().zip(results)
            {
                match res {
                    ArticleResult::Found { raw, .. } => {
                        found_raw.push((aid, mid, raw));
                    }
                    ArticleResult::NotFound { .. } => {
                        absent_aids.push(aid);
                    }
                }
            }

            let (w_ref, w_abs, ret_roller) =
                tokio::task::spawn_blocking({
                    let w = Arc::clone(&writer);
                    let cdir = cfg.cache_dir.clone();
                    let dpath = cfg.dict_path.clone();
                    let mut slot = roller.take();
                    move || -> Result<
                        (usize, usize, Option<CachePackRoller>),
                        SyncError,
                    > {
                        let mut n_ref = 0usize;
                        if !found_raw.is_empty() {
                            if slot.is_none() {
                                slot = Some(CachePackRoller::open(
                                    &w,
                                    &cdir,
                                    dpath.as_deref(),
                                )?);
                            }
                            let Some(ref mut rlr) = slot else {
                                return Err(SyncError::Task(
                                    "missing pack roller".to_owned(),
                                ));
                            };
                            let mut updates =
                                Vec::with_capacity(found_raw.len());
                            let mut stitches =
                                Vec::with_capacity(found_raw.len());
                            for (aid, mid, raw) in found_raw {
                                if rlr.needs_roll()
                                    && let Some(sm) =
                                        rlr.seal_active()?
                                {
                                    n_ref += flush_referred_pack(
                                        &w,
                                        &mut updates,
                                        sm,
                                    )?;
                                }
                                let body_h =
                                    xxh3_128(&raw).to_le_bytes();
                                let parsed =
                                    parse_rfc5322_headers(&raw, &mid);
                                let rec = rlr.append(&w, aid, &raw)?;
                                let (mime_class, extra) =
                                    classify_extra(&raw);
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
                                    refs_malformed: parsed
                                        .refs_malformed,
                                });
                            }
                            if !updates.is_empty() {
                                let meta = rlr.sync_current()?;
                                n_ref += w.upgrade_referred_articles(
                                    updates, meta,
                                )?;
                            }
                            let _ = stitch_referred_articles(
                                &w, &stitches,
                            )?;
                        }
                        let n_abs = if !absent_aids.is_empty() {
                            w.mark_remote_absent(absent_aids, now)?
                        } else {
                            0
                        };
                        Ok((n_ref, n_abs, slot))
                    }
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))??;

            roller = ret_roller;
            referred += w_ref;
            marked_absent += w_abs;
        }
    }
    .await;

    let shutdown_res = shutdown_writer(writer).await;
    let root_aid = loop_res?;
    shutdown_res?;

    let (thread_articles, group_articles, invariants_ok) =
        tokio::task::spawn_blocking({
            let p = db_owned;
            let grp = cfg.group.clone();
            let srv = cfg
                .connect
                .as_ref()
                .map(|c| c.server_name.clone())
                .filter(|s| !s.is_empty());
            move || -> Result<(usize, usize, bool), SyncError> {
                let r = StoreReader::open(&p)?;
                let scoped_gid = match grp.as_deref() {
                    Some(gname) => r.resolve_group_on_server(
                        gname,
                        srv.as_deref(),
                    )?,
                    None => None,
                };
                r.with_conn(|c| {
                    let tot: i64 = c.query_row(
                        concat!(
                            "SELECT COUNT(*) FROM article ",
                            "WHERE root = ?1 OR id = ?1"
                        ),
                        [root_aid],
                        |row| row.get(0),
                    )?;
                    let gcnt: i64 = if grp.is_some() {
                        if let Some(gid) = scoped_gid {
                            c.query_row(
                                concat!(
                                    "SELECT COUNT(DISTINCT ga.aid) ",
                                    "FROM group_article ga ",
                                    "JOIN group_info g ",
                                    "ON g.id = ga.grp ",
                                    "AND g.epoch = ga.epoch ",
                                    "JOIN article a ",
                                    "ON a.id = ga.aid ",
                                    "WHERE g.id = ?1 ",
                                    "AND (a.root = ?2 OR a.id = ?2)"
                                ),
                                (gid.get(), root_aid),
                                |row| row.get(0),
                            )?
                        } else {
                            0
                        }
                    } else {
                        tot
                    };
                    let inv =
                        verify_thread_invariants(c).map_err(|e| {
                            nnus_store::StoreError::InvalidInput(
                                e.to_string(),
                            )
                        })?;
                    Ok((
                        usize::try_from(tot).unwrap_or(0),
                        usize::try_from(gcnt).unwrap_or(0),
                        inv.ok,
                    ))
                })
                .map_err(SyncError::from)
            }
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

    Ok(ReferThreadReport {
        start_aid: cfg.aid.get(),
        root_aid,
        group: cfg.group.clone(),
        limit,
        thread_articles,
        group_articles,
        referred,
        marked_absent,
        skipped_cooldown,
        truncated,
        invariants_ok,
        audit: total_audit,
    })
}

/// Fetch and stitch a single article by RFC 5322 `Message-ID`
/// (`M-^`).  Returns immediately with zero network traffic when the
/// body is already stored locally.
///
/// # Errors
///
/// Returns [`SyncError`] on invalid `mid`, network, pack, or store
/// error.
pub async fn refer_article(
    db_path: &Path,
    cfg: &ReferArticleConfig,
) -> Result<ReferArticleReport, SyncError> {
    let norm = normalize_mid(&cfg.mid).to_owned();
    if norm.is_empty() {
        return Err(SyncError::Store(
            nnus_store::StoreError::InvalidInput(
                "Message-ID must not be empty".to_owned(),
            ),
        ));
    }
    let mh = mid_hash(&norm);
    let now = cfg.now_secs.unwrap_or_else(now_unix_secs);
    let db_owned = db_path.to_path_buf();

    let writer = Arc::new(
        tokio::task::spawn_blocking({
            let p = db_owned.clone();
            move || StoreWriter::open(&p)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??,
    );

    let res: Result<ReferArticleReport, SyncError> = async {
        // Lookup or create Sparse row so we always have a stable Aid.
        type ExistingArtRow =
            (i64, i64, i64, Option<i64>, Option<i64>);
        let existing: Option<ExistingArtRow> =
            tokio::task::spawn_blocking({
                let p = db_owned.clone();
                let m = norm.clone();
                move || -> Result<_, SyncError> {
                    let r = StoreReader::open(&p)?;
                    r.with_conn(|c| {
                        let mut stmt = c.prepare(concat!(
                            "SELECT id, state, xflags, ",
                            "arrived, loc FROM article ",
                            "WHERE mid_h = ?1 AND mid = ?2"
                        ))?;
                        let found = stmt
                            .query_map((mh, &m), |row| {
                                Ok((
                                    row.get(0)?,
                                    row.get(1)?,
                                    row.get(2)?,
                                    row.get(3)?,
                                    row.get(4)?,
                                ))
                            })?
                            .next()
                            .transpose()?;
                        Ok(found)
                    })
                    .map_err(SyncError::from)
                }
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??;

        let (aid, state, xflags, checked_at) = match existing {
            Some((id, st, _, _, Some(_)))
                if st >= ArticleState::Fetched.as_i64() =>
            {
                return Ok(ReferArticleReport {
                    mid: norm.clone(),
                    aid: Some(id),
                    found: true,
                    already_local: true,
                    fetched: false,
                    remote_absent: false,
                    invariants_ok: true,
                    audit: VerbAudit::default(),
                });
            }
            Some((id, st, xf, arr, _)) => (Aid::new(id), st, xf, arr),
            None => {
                let aid = tokio::task::spawn_blocking({
                    let w = Arc::clone(&writer);
                    let m = norm.clone();
                    move || {
                        w.insert_message_with_hash(
                            mh,
                            &m,
                            None,
                            None,
                            None,
                            ArticleState::Sparse.as_i64(),
                        )
                    }
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))??;
                (aid, ArticleState::Sparse.as_i64(), 0, None)
            }
        };

        let in_cooldown = (xflags & nnus_store::XFLAG_REMOTE_ABSENT)
            != 0
            && checked_at.is_some_and(|ts| {
                now.saturating_sub(ts) < REMOTE_ABSENT_COOLDOWN_SECS
            });
        if in_cooldown {
            return Ok(ReferArticleReport {
                mid: norm.clone(),
                aid: Some(aid.get()),
                found: false,
                already_local: false,
                fetched: false,
                remote_absent: true,
                invariants_ok: true,
                audit: VerbAudit::default(),
            });
        }

        let connect_cfg = cfg.effective_connect()?;
        let (fetched, audit) = if let Some(ref p) = cfg.pool {
            let mid_ref = norm.clone();
            p.with_retry(move |conn| {
                let m = mid_ref.clone();
                Box::pin(async move {
                    let art = conn.article_by_mid(&m).await?;
                    let aud = conn.take_audit();
                    Ok((art, aud))
                })
            })
            .await?
        } else {
            let mut conn = NntpConn::connect_readonly_configured(
                connect_cfg,
                cfg.auth.clone(),
            )
            .await?;
            let art = conn.article_by_mid(&norm).await?;
            let aud = conn.quit().await?;
            (art, aud)
        };

        match fetched {
            ArticleResult::Found { raw, .. } => {
                tokio::task::spawn_blocking({
                    let w = Arc::clone(&writer);
                    let cdir = cfg.cache_dir.clone();
                    let dpath = cfg.dict_path.clone();
                    let m = norm.clone();
                    move || -> Result<(), SyncError> {
                        let mut roller = CachePackRoller::open(
                            &w,
                            &cdir,
                            dpath.as_deref(),
                        )?;
                        let body_h = xxh3_128(&raw).to_le_bytes();
                        let parsed = parse_rfc5322_headers(&raw, &m);
                        let rec = roller.append(&w, aid, &raw)?;
                        let meta = roller.sync_current()?;
                        let (mime_class, extra) =
                            classify_extra(&raw);
                        let needs_refer = state
                            == ArticleState::Sparse.as_i64()
                            || (xflags & nnus_store::XFLAG_FORGOTTEN)
                                != 0;
                        if needs_refer {
                            w.upgrade_referred_articles(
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
                                    refs_malformed: parsed
                                        .refs_malformed,
                                }],
                            )?;
                        } else {
                            w.record_fetched_bodies(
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
                        Ok(())
                    }
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))??;

                Ok(ReferArticleReport {
                    mid: norm,
                    aid: Some(aid.get()),
                    found: true,
                    already_local: false,
                    fetched: true,
                    remote_absent: false,
                    invariants_ok: true,
                    audit,
                })
            }
            ArticleResult::NotFound { .. } => {
                tokio::task::spawn_blocking({
                    let w = Arc::clone(&writer);
                    move || w.mark_remote_absent(vec![aid], now)
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))??;
                Ok(ReferArticleReport {
                    mid: norm,
                    aid: Some(aid.get()),
                    found: false,
                    already_local: false,
                    fetched: false,
                    remote_absent: true,
                    invariants_ok: true,
                    audit,
                })
            }
        }
    }
    .await;

    let shutdown_res = shutdown_writer(writer).await;
    let mut report = res?;
    shutdown_res?;

    let inv_ok = tokio::task::spawn_blocking(move || {
        let r = StoreReader::open(&db_owned)?;
        let inv = r.with_conn(|c| {
            verify_thread_invariants(c).map_err(|e| {
                nnus_store::StoreError::InvalidInput(e.to_string())
            })
        })?;
        Ok::<bool, SyncError>(inv.ok)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;
    report.invariants_ok = inv_ok;
    Ok(report)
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

/// Download a single uncached NNTP article over a read-only
/// connection without opening a [`StoreWriter`] or holding any
/// storage lock across network I/O.
///
/// Pair with [`persist_downloaded_article`] to append the payload to
/// cache `.nnpk` and commit metadata in SQLite.
///
/// # Errors
///
/// Returns [`SyncError`] on store read, auth, or network failure.
pub async fn download_nntp_article_configured(
    db_path: &Path,
    aid: Aid,
    resolved: &ResolvedNntpServer,
    pool: Option<&ServerPool>,
) -> Result<ArticleDownload, SyncError> {
    let db_owned = db_path.to_path_buf();
    let probe: Option<(String, bool)> = tokio::task::spawn_blocking(
        move || -> Result<Option<(String, bool)>, SyncError> {
            let reader = StoreReader::open(&db_owned)?;
            let Some(rec) = reader.article_record(aid)? else {
                return Ok(None);
            };
            if rec.loc.is_some() {
                return Ok(Some((String::new(), false)));
            }
            let needs_header_upgrade = rec.state
                == ArticleState::Sparse.as_i64()
                || (rec.xflags & nnus_store::XFLAG_FORGOTTEN) != 0;
            Ok(Some((rec.mid, needs_header_upgrade)))
        },
    )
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
/// Callers invoking this from an async context must run it on a
/// blocking thread and serialize concurrent cache-pack appends.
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

/// Extract ordered normalized `<Message-ID>` tokens from the raw
/// RFC 5322 `References` and `In-Reply-To` headers of an article.
#[must_use]
pub fn extract_raw_reference_mids(raw: &[u8]) -> Vec<String> {
    parse_rfc5322_headers(raw, "").ref_mids
}

/// Download a batch of articles by RFC 5322 `Message-ID` over a
/// read-only pipelined NNTP connection without holding any
/// [`StoreWriter`] or cache-pack lock across network I/O.
///
/// Each returned entry is `(mid, Some(raw_bytes))` on `220` or
/// `(mid, None)` on `430`/`420`.  Reused idle connections that fail
/// with a retryable transport error transparently reopen once on a
/// fresh connection.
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
/// Callers invoking this from async code must execute it on a
/// blocking thread and serialize concurrent cache-pack appends.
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
/// it durably into cache `.nnpk` and SQLite (pack flush strictly
/// before SQLite commit).
///
/// # Errors
///
/// Returns [`SyncError`] on network, auth, pack, store, or thread
/// failure.
pub async fn fetch_nntp_article_configured(
    db_path: &Path,
    aid: Aid,
    resolved: &ResolvedNntpServer,
    pool: Option<&ServerPool>,
    cache_dir: &Path,
    dict_path: Option<&Path>,
) -> Result<ArticleFetchOutcome, SyncError> {
    let download = download_nntp_article_configured(
        db_path, aid, resolved, pool,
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

    let db_owned = db_path.to_path_buf();
    let writer = Arc::new(
        tokio::task::spawn_blocking(move || {
            StoreWriter::open(&db_owned)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??,
    );
    let cdir = cache_dir.to_path_buf();
    let dp = dict_path.map(Path::to_path_buf);
    let persist_res = tokio::task::spawn_blocking({
        let w = Arc::clone(&writer);
        move || {
            persist_downloaded_article(
                &w,
                aid,
                download,
                &cdir,
                dp.as_deref(),
            )
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?;

    let shutdown_res = shutdown_writer(writer).await;
    let out = persist_res?;
    shutdown_res?;
    Ok(out)
}

/// Outcome of [`restore_forgotten_nntp_article`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForgottenRestoreOutcome {
    /// Article was fetched from NNTP, stored in cache `.nnpk`,
    /// upgraded to `ArticleState::Fetched` (`XFLAG_FORGOTTEN`
    /// cleared), and queued
    /// for indexing (`op = 2`).
    Restored(Vec<u8>),
    /// Row was absent or no longer in `Forgotten` state (for example
    /// already restored concurrently by another session).
    NotForgotten,
    /// Remote NNTP server returned `430`/`420`; `remote_absent` was
    /// set while preserving `Forgotten`
    /// (`Overview` + `XFLAG_FORGOTTEN`).
    RemoteAbsent,
}

/// Explicitly fetch a single `Forgotten`
/// (`Overview` + `XFLAG_FORGOTTEN`)
/// article by `Message-ID` over a read-only NNTP connection and
/// restore headers and body into SQLite + cache `.nnpk`.
///
/// # Errors
///
/// Returns [`SyncError`] on network, pack, store, or thread failure.
pub async fn restore_forgotten_nntp_article(
    db_path: &Path,
    aid: Aid,
    endpoint: &str,
    cache_dir: &Path,
    dict_path: Option<&Path>,
) -> Result<ForgottenRestoreOutcome, SyncError> {
    let resolved =
        ResolvedNntpServer::from_plain_endpoint("nntp", endpoint)?;
    restore_forgotten_nntp_article_configured(
        db_path, aid, &resolved, None, cache_dir, dict_path,
    )
    .await
}

/// Explicitly fetch a single `Forgotten` article using full
/// transport, credential, and pool configuration.
///
/// # Errors
///
/// Returns [`SyncError`] on network, auth, pack, store, or thread
/// failure.
pub async fn restore_forgotten_nntp_article_configured(
    db_path: &Path,
    aid: Aid,
    resolved: &ResolvedNntpServer,
    pool: Option<&ServerPool>,
    cache_dir: &Path,
    dict_path: Option<&Path>,
) -> Result<ForgottenRestoreOutcome, SyncError> {
    let db_owned = db_path.to_path_buf();
    let mid_opt: Option<String> = tokio::task::spawn_blocking({
        let p = db_owned.clone();
        move || -> Result<Option<String>, SyncError> {
            let reader = StoreReader::open(&p)?;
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

    let writer = Arc::new(
        tokio::task::spawn_blocking({
            let p = db_owned.clone();
            move || StoreWriter::open(&p)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??,
    );

    let persist_res: Result<ForgottenRestoreOutcome, SyncError> =
        match art {
            ArticleResult::Found { raw, .. } => {
                tokio::task::spawn_blocking({
                    let w = Arc::clone(&writer);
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
                        let parsed =
                            parse_rfc5322_headers(&raw, &mid);
                        let rec = roller.append(&w, aid, &raw)?;
                        let (mime_class, extra) =
                            classify_extra(&raw);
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
                    let w = Arc::clone(&writer);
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
        };

    let shutdown_res = shutdown_writer(writer).await;
    let out = persist_res?;
    shutdown_res?;
    Ok(out)
}

/// Default `p7a` 5-group 195,207-article corpus plan for
/// `nnusctl bench nntp --read-only --suite bodies`.
const P7A_BODY_PLAN: [(&str, usize); 5] = [
    ("gmane.emacs.devel", 100_000),
    ("gmane.linux.ports.riscv", 30_000),
    ("comp.lang.c", 19_353),
    ("rec.arts.sf.written", 25_854),
    ("gmane.comp.lib.glibc.alpha", 20_000),
];

/// Read-only end-to-end body checkout benchmark (network `ARTICLE`
/// pipelining + `.nnpk` Zstd L3 compression + SQLite `loc` updates).
///
/// # Errors
///
/// Returns [`SyncError`] on network, pack, or store failure.
pub async fn bench_nntp_bodies_readonly(
    endpoint: &str,
    group: Option<&str>,
    limit: Option<usize>,
    work_dir: &Path,
    dict_path: Option<&Path>,
    max_conns: usize,
) -> Result<BodyBenchReport, SyncError> {
    let db_path = work_dir.join("meta.sqlite");
    let cache_dir = work_dir.join("cache");

    let plan: Vec<(String, usize)> = if let Some(g) = group {
        vec![(g.to_owned(), limit.unwrap_or(5_000))]
    } else if let Some(lim) = limit {
        vec![("gmane.emacs.devel".to_owned(), lim)]
    } else {
        P7A_BODY_PLAN
            .iter()
            .map(|&(g, n)| (g.to_owned(), n))
            .collect()
    };

    // Query group watermarks and build article-number waves.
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
    let total_audit = ctrl.quit().await?;

    let writer = Arc::new(
        tokio::task::spawn_blocking({
            let p = db_path.clone();
            move || StoreWriter::open(&p)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??,
    );

    let started = Instant::now();
    let res = bench_nntp_bodies_inner(
        endpoint,
        &cache_dir,
        dict_path,
        max_conns,
        active_groups,
        work_items,
        Arc::clone(&writer),
        total_audit,
        started,
    )
    .await;

    let shutdown_res = shutdown_writer(writer).await;
    let report = res?;
    shutdown_res?;
    Ok(report)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal read-only body benchmark runner parameters"
)]
async fn bench_nntp_bodies_inner(
    endpoint: &str,
    cache_dir: &Path,
    dict_path: Option<&Path>,
    max_conns: usize,
    active_groups: usize,
    work_items: VecDeque<(String, Vec<u32>)>,
    writer: Arc<StoreWriter>,
    mut total_audit: VerbAudit,
    started: Instant,
) -> Result<BodyBenchReport, SyncError> {
    let (tx, mut rx) =
        mpsc::channel::<Vec<Vec<u8>>>(BODY_CHANNEL_CAP);

    let sink_handle = tokio::task::spawn_blocking({
        let w = Arc::clone(&writer);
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

    // Check consumer result BEFORE worker errors so missing `--dict`
    // or pack/DB failures surface instead of `channel closed`.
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

/// Read-only serial `ARTICLE <Message-ID>` referral latency benchmark
/// (target P50 <= 1 ms with Linux `TCP_QUICKACK`).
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

struct ParsedArticleHeaders {
    subject: String,
    author: String,
    date: Option<i64>,
    ref_mids: Vec<String>,
    refs_blob: Option<Vec<u8>>,
    refs_malformed: bool,
    subj_h: Option<i64>,
    lines: i64,
}

fn parse_rfc5322_headers(
    raw: &[u8],
    fallback_mid: &str,
) -> ParsedArticleHeaders {
    let header_end = find_header_end(raw).unwrap_or(raw.len());
    let header_bytes = &raw[..header_end];
    let body_bytes = if header_end < raw.len() {
        &raw[header_end..]
    } else {
        b""
    };
    let lines =
        body_bytes.iter().filter(|&&b| b == b'\n').count() as i64;

    let mut unfolded: Vec<(String, String)> = Vec::new();
    for line in header_bytes.split(|&b| b == b'\n') {
        let clean = line.strip_suffix(b"\r").unwrap_or(line);
        if clean.is_empty() {
            continue;
        }
        if clean[0] == b' ' || clean[0] == b'\t' {
            if let Some((_, val)) = unfolded.last_mut() {
                val.push(' ');
                val.push_str(String::from_utf8_lossy(clean).trim());
            }
            continue;
        }
        if let Some(colon) = clean.iter().position(|&b| b == b':') {
            let name = String::from_utf8_lossy(&clean[..colon])
                .trim()
                .to_ascii_lowercase();
            let val = String::from_utf8_lossy(&clean[colon + 1..])
                .trim()
                .to_owned();
            unfolded.push((name, val));
        }
    }

    let mut subject = String::new();
    let mut author = String::new();
    let mut date_raw = String::new();
    let mut mid_raw = String::new();
    let mut refs_raw = String::new();
    let mut in_reply_to = String::new();

    for (name, val) in unfolded {
        match name.as_str() {
            "subject" if subject.is_empty() => {
                subject = nnus_mime::decode_rfc2047_header(val);
            }
            "from" if author.is_empty() => {
                author = nnus_mime::decode_rfc2047_header(val);
            }
            "date" if date_raw.is_empty() => date_raw = val,
            "message-id" if mid_raw.is_empty() => mid_raw = val,
            "references" => {
                if !refs_raw.is_empty() {
                    refs_raw.push(' ');
                }
                refs_raw.push_str(&val);
            }
            "in-reply-to" => {
                if !in_reply_to.is_empty() {
                    in_reply_to.push(' ');
                }
                in_reply_to.push_str(&val);
            }
            _ => {}
        }
    }

    let norm_mid = if mid_raw.is_empty() {
        normalize_mid(fallback_mid)
    } else {
        normalize_mid(&mid_raw)
    };
    let self_h = mid_hash(norm_mid);

    let combined_refs = if in_reply_to.is_empty() {
        refs_raw
    } else if refs_raw.is_empty() {
        in_reply_to
    } else {
        format!("{refs_raw} {in_reply_to}")
    };
    let parsed_refs = parse_refs_tokens(&combined_refs, self_h);
    let s_hash = if parsed_refs.blob.is_none() {
        subj_hash(&subject)
    } else {
        None
    };

    ParsedArticleHeaders {
        subject,
        author,
        date: parse_rfc2822_timestamp(&date_raw),
        ref_mids: parsed_refs.mids,
        refs_blob: parsed_refs.blob,
        refs_malformed: parsed_refs.malformed,
        subj_h: s_hash,
        lines,
    }
}

fn find_header_end(raw: &[u8]) -> Option<usize> {
    let mut i = 0usize;
    while i + 1 < raw.len() {
        if i + 3 < raw.len()
            && raw[i] == b'\r'
            && raw[i + 1] == b'\n'
            && raw[i + 2] == b'\r'
            && raw[i + 3] == b'\n'
        {
            return Some(i + 4);
        }
        if raw[i] == b'\n' && raw[i + 1] == b'\n' {
            return Some(i + 2);
        }
        i += 1;
    }
    None
}

fn pop_chunk<T>(queue: &Mutex<VecDeque<T>>) -> Option<T> {
    let mut guard = queue.lock().ok()?;
    guard.pop_front()
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nnus_pack::PackReader;

    #[test]
    fn roller_rolls_before_db_flush_without_overwriting_pack_id()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-roller-roll-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let cache = dir.join("cache");

        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let mut roller = CachePackRoller::open_with_target(
            &writer, &cache, None, 100,
        )
        .map_err(|e| e.to_string())?;

        let body1 = b"From: A\r\nSubject: 1\r\n\r\n".repeat(40);
        let body2 = b"From: B\r\nSubject: 2\r\n\r\n".repeat(40);

        let r1 = roller
            .append(&writer, Aid::new(1), &body1)
            .map_err(|e| e.to_string())?;
        assert!(roller.needs_roll());
        let sm = roller
            .seal_active()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing sealed meta".to_owned())?;
        writer.upsert_pack_meta(sm).map_err(|e| e.to_string())?;

        let r2 = roller
            .append(&writer, Aid::new(2), &body2)
            .map_err(|e| e.to_string())?;
        let m2 = roller
            .sync_current()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing open meta".to_owned())?;
        writer.upsert_pack_meta(m2).map_err(|e| e.to_string())?;
        writer.shutdown().map_err(|e| e.to_string())?;

        assert_ne!(r1.loc.pack_id(), r2.loc.pack_id());

        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let p1 = reader
            .pack_location(r1.loc.pack_id())
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing p1".to_owned())?;
        let p2 = reader
            .pack_location(r2.loc.pack_id())
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing p2".to_owned())?;
        let pr1 = PackReader::open(&p1.path, None)
            .map_err(|e| e.to_string())?;
        let pr2 = PackReader::open(&p2.path, None)
            .map_err(|e| e.to_string())?;
        let got1 = pr1
            .read_at(r1.loc.offset(), None)
            .map_err(|e| e.to_string())?;
        let got2 = pr2
            .read_at(r2.loc.offset(), None)
            .map_err(|e| e.to_string())?;
        assert_eq!(got1.raw, body1);
        assert_eq!(got2.raw, body2);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn roller_assigns_distinct_zdict_ids_for_two_dictionaries()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-roller-dicts-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let cache = dir.join("cache");

        let samples_a: Vec<Vec<u8>> = (0..40)
            .map(|i| {
                format!(
                    concat!(
                        "From: a{0}@a.org\r\n",
                        "Subject: A {0}\r\n\r\n",
                        "body a {0}\r\n"
                    ),
                    i
                )
                .into_bytes()
            })
            .collect();
        let samples_b: Vec<Vec<u8>> = (0..40)
            .map(|i| {
                format!(
                    concat!(
                        "From: b{0}@b.org\r\n",
                        "Subject: B {0}\r\n\r\n",
                        "body b {0}\r\n"
                    ),
                    i
                )
                .into_bytes()
            })
            .collect();
        let da = dir.join("dict-a.zdict");
        let db_dict = dir.join("dict-b.zdict");
        let d_a = PackDict::train(1, "a", &samples_a, 16_384)
            .map_err(|e| e.to_string())?;
        fs::write(&da, d_a.bytes()).map_err(|e| e.to_string())?;
        let d_b = PackDict::train(2, "b", &samples_b, 16_384)
            .map_err(|e| e.to_string())?;
        fs::write(&db_dict, d_b.bytes())
            .map_err(|e| e.to_string())?;

        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let mut r_a =
            CachePackRoller::open(&writer, &cache, Some(&da))
                .map_err(|e| e.to_string())?;
        let rec_a = r_a
            .append(&writer, Aid::new(1), &samples_a[0])
            .map_err(|e| e.to_string())?;
        let ma = r_a
            .sync_current()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing ma".to_owned())?;
        writer.upsert_pack_meta(ma).map_err(|e| e.to_string())?;

        let mut r_b =
            CachePackRoller::open(&writer, &cache, Some(&db_dict))
                .map_err(|e| e.to_string())?;
        let rec_b = r_b
            .append(&writer, Aid::new(2), &samples_b[0])
            .map_err(|e| e.to_string())?;
        let mb = r_b
            .sync_current()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing mb".to_owned())?;
        writer.upsert_pack_meta(mb).map_err(|e| e.to_string())?;
        writer.shutdown().map_err(|e| e.to_string())?;

        assert_ne!(r_a.dict_id, r_b.dict_id);

        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        for (rec, want) in
            [(rec_a, &samples_a[0]), (rec_b, &samples_b[0])]
        {
            let pl = reader
                .pack_location(rec.loc.pack_id())
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "missing pack loc".to_owned())?;
            let dp = pl
                .dict_path
                .as_ref()
                .ok_or_else(|| "missing dict path".to_owned())?;
            let d = PackDict::load(pl.dict_id, &pl.dict_scope, dp)
                .map_err(|e| e.to_string())?;
            let pr = PackReader::open(&pl.path, Some(&d))
                .map_err(|e| e.to_string())?;
            let got = pr
                .read_at(rec.loc.offset(), None)
                .map_err(|e| e.to_string())?;
            assert_eq!(got.raw, *want);
        }
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
