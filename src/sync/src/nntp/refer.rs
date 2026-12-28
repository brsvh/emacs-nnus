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

//! Online `<Message-ID>` ancestor, full-thread, and single-article
//! referral (`^`, `A ^`, `A R`, `A T`, `M-^`).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nnus_core::{Aid, CredentialSource, now_unix_secs};
use nnus_nntp::{
    ArticleResult, DEFAULT_IO_TIMEOUT, MAX_IN_FLIGHT_DEFAULT,
    NntpConn, NntpConnectConfig, ServerPool, VerbAudit,
};
use nnus_store::{
    ArticleState, FetchedBodyUpdate, ReferredArticleUpdate,
    StoreReaderPool, StoreWriter, mid_hash, normalize_mid,
};
use nnus_thread::{
    ReferredStitchItem, stitch_referred_articles,
    verify_thread_invariants,
};
use serde::Serialize;
use xxhash_rust::xxh3::xxh3_128;

use crate::SyncError;

use super::headers::parse_rfc5322_headers;
use super::roller::{
    CachePackRoller, classify_extra, flush_referred_pack,
};
use super::runtime::SessionHandle;

/// Maximum recursive ancestor referral depth.
pub const MAX_REFER_DEPTH: usize = 74;

/// Cooldown window (30 days) before retrying a `430`
/// `xflags.remote_absent` `Message-ID`.
pub const REMOTE_ABSENT_COOLDOWN_SECS: i64 = 30 * 86_400;

/// Default article cap for [`refer_thread`] (`A T`).
pub const DEFAULT_REFER_THREAD_LIMIT: usize = 500;

/// Depth selector for [`refer_ancestors`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReferDepth {
    /// Refer up to `n` parent hops along the ancestor chain.
    Parent(usize),
    /// Recursively refer missing ancestors up to [`MAX_REFER_DEPTH`].
    #[default]
    Root,
}

/// Configuration for [`refer_ancestors`].
#[derive(Debug, Clone)]
pub struct ReferConfig {
    /// NNTP server `host:port` endpoint.
    pub endpoint: String,
    /// Starting article ID whose ancestor chain should be referred.
    pub aid: Aid,
    /// Referral depth (`Parent` or `Root`).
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

type ThreadCand = (Aid, String, i64, Option<i64>);
type ExistingArtRow = (i64, i64, i64, Option<i64>, Option<i64>);

async fn verify_invariants_pooled(
    readers: &StoreReaderPool,
) -> Result<bool, SyncError> {
    tokio::task::spawn_blocking({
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
    .map_err(|e| SyncError::Task(e.to_string()))?
}

async fn persist_refer_wave(
    writer: &StoreWriter,
    roller_slot: Option<CachePackRoller>,
    found_raw: Vec<(Aid, String, Vec<u8>)>,
    absent_aids: Vec<Aid>,
    cache_dir: &Path,
    dict_path: Option<&Path>,
    now: i64,
) -> Result<(usize, usize, usize, Option<CachePackRoller>), SyncError>
{
    let w = writer.clone();
    let cdir = cache_dir.to_path_buf();
    let dpath = dict_path.map(Path::to_path_buf);
    let mut slot = roller_slot;
    tokio::task::spawn_blocking(
        move || -> Result<
            (usize, usize, usize, Option<CachePackRoller>),
            SyncError,
        > {
            let mut n_referred = 0usize;
            let mut n_overrides = 0usize;

            if !found_raw.is_empty() {
                if slot.is_none() {
                    slot = Some(CachePackRoller::open(
                        &w,
                        &cdir,
                        dpath.as_deref(),
                    )?);
                }
                let Some(ref mut roller) = slot else {
                    return Err(SyncError::Task(
                        "missing refer pack roller".to_owned(),
                    ));
                };
                let mut updates = Vec::with_capacity(found_raw.len());
                let mut stitches =
                    Vec::with_capacity(found_raw.len());

                for (aid, mid, raw) in found_raw {
                    if roller.needs_roll()
                        && let Some(sm) = roller.seal_active()?
                    {
                        let flushed = flush_referred_pack(
                            &w,
                            &mut updates,
                            sm,
                        )?;
                        n_referred += flushed;
                    }
                    let body_h = xxh3_128(&raw).to_le_bytes();
                    let parsed = parse_rfc5322_headers(&raw, &mid);
                    let rec = roller.append(&w, aid, &raw)?;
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
                        w.upgrade_referred_articles(updates, meta)?;
                }
                let st = stitch_referred_articles(&w, &stitches)?;
                n_overrides = st.provisional_overrides;
            }

            let n_absent = if !absent_aids.is_empty() {
                w.mark_remote_absent(absent_aids, now)?
            } else {
                0
            };
            Ok((n_referred, n_absent, n_overrides, slot))
        },
    )
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

/// Refer missing `Sparse` ancestors along `cfg.aid`'s parent chain
/// via pipelined `ARTICLE <Message-ID>` waves (depth cap 74, 30-day
/// `430` `remote_absent` cooldown, `provisional_parent` override).
///
/// # Cancellation
///
/// Cancel-safe at depth-wave boundaries: each completed ancestor wave
/// is flushed to `.nnpk` and stitched in one SQLite transaction, so
/// cancellation preserves prior waves without corrupting threads.
///
/// # Errors
///
/// Returns [`SyncError`] on network, pack, store, or thread failure.
pub async fn refer_ancestors(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    cfg: &ReferConfig,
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
            let rp = readers.clone();
            let start = cfg.aid;
            move || -> Result<_, SyncError> {
                Ok(rp.with_reader(|r| {
                    r.sparse_ancestor_chain(start, MAX_REFER_DEPTH)
                })?)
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

        let (w_ref, w_abs, w_ovr, ret_roller) = persist_refer_wave(
            writer,
            refer_roller.take(),
            found_raw,
            absent_aids,
            &cfg.cache_dir,
            cfg.dict_path.as_deref(),
            now,
        )
        .await?;

        refer_roller = ret_roller;
        referred += w_ref;
        marked_absent += w_abs;
        provisional_overrides += w_ovr;
    }

    let audit = if let Some(c) = conn {
        c.finish().await?
    } else {
        VerbAudit::default()
    };
    let invariants_ok = verify_invariants_pooled(readers).await?;

    Ok(ReferReport {
        start_aid: cfg.aid.get(),
        referred,
        marked_absent,
        skipped_cooldown,
        provisional_overrides,
        rounds,
        invariants_ok,
        audit,
    })
}

async fn query_thread_refer_candidates(
    readers: &StoreReaderPool,
    start: Aid,
) -> Result<(i64, Vec<ThreadCand>), SyncError> {
    tokio::task::spawn_blocking({
        let rp = readers.clone();
        move || -> Result<(i64, Vec<ThreadCand>), SyncError> {
            rp.with_reader(|r| {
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
            })
            .map_err(SyncError::from)
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

async fn summarize_thread_counts(
    readers: &StoreReaderPool,
    root_aid: i64,
    group: Option<String>,
    server: Option<String>,
) -> Result<(usize, usize, bool), SyncError> {
    tokio::task::spawn_blocking({
        let rp = readers.clone();
        move || -> Result<(usize, usize, bool), SyncError> {
            rp.with_reader(|r| {
                let scoped_gid = match group.as_deref() {
                    Some(gname) => r.resolve_group_on_server(
                        gname,
                        server.as_deref(),
                    )?,
                    None => None,
                };
                let (tot, gcnt) = r.with_conn(|c| {
                    let tot: i64 = c.query_row(
                        concat!(
                            "SELECT COUNT(*) FROM article ",
                            "WHERE root = ?1 OR id = ?1"
                        ),
                        [root_aid],
                        |row| row.get(0),
                    )?;
                    let gcnt: i64 = if group.is_some() {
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
                    Ok((
                        usize::try_from(tot).unwrap_or(0),
                        usize::try_from(gcnt).unwrap_or(0),
                    ))
                })?;
                let inv =
                    verify_thread_invariants(r).map_err(|e| {
                        nnus_store::StoreError::InvalidInput(
                            e.to_string(),
                        )
                    })?;
                Ok((tot, gcnt, inv.ok))
            })
            .map_err(SyncError::from)
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

/// Refer an entire thread rooted above `cfg.aid` (`A T`), referring
/// ancestors up to root and then iteratively fetching remaining
/// `Sparse` or `Forgotten` members in the thread up to `cfg.limit`.
///
/// # Cancellation
///
/// Cancel-safe at wave boundaries: completed ancestor and member
/// waves stay durably stitched; dropping mid-wave discards the dirty
/// pooled socket without partial commits.
///
/// # Errors
///
/// Returns [`SyncError`] on network, pack, store, or thread failure.
pub async fn refer_thread(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    cfg: &ReferThreadConfig,
) -> Result<ReferThreadReport, SyncError> {
    let limit = cfg.limit.max(1);
    let now = cfg.now_secs.unwrap_or_else(now_unix_secs);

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
    let anc_rep = refer_ancestors(writer, readers, &anc_cfg).await?;

    let mut total_audit = anc_rep.audit;
    let mut referred = anc_rep.referred;
    let mut marked_absent = anc_rep.marked_absent;
    let mut skipped_cooldown = anc_rep.skipped_cooldown;
    let mut truncated = false;

    let mut conn: Option<SessionHandle> = None;
    let mut roller: Option<CachePackRoller> = None;
    let mut attempted: HashSet<i64> = HashSet::new();

    let root_aid = loop {
        let remaining = limit.saturating_sub(referred);
        let (root_id, candidates) =
            query_thread_refer_candidates(readers, cfg.aid).await?;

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
            break root_id;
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
            break root_id;
        };

        let mids: Vec<String> =
            wave.iter().map(|(_, m)| m.clone()).collect();
        let results = active_conn
            .conn_mut()?
            .article_by_mid_pipelined(&mids, MAX_IN_FLIGHT_DEFAULT)
            .await?;

        let mut found_raw = Vec::new();
        let mut absent_aids = Vec::new();
        for ((aid, mid), (_m, res)) in wave.into_iter().zip(results) {
            match res {
                ArticleResult::Found { raw, .. } => {
                    found_raw.push((aid, mid, raw));
                }
                ArticleResult::NotFound { .. } => {
                    absent_aids.push(aid);
                }
            }
        }

        let (w_ref, w_abs, _w_ovr, ret_roller) = persist_refer_wave(
            writer,
            roller.take(),
            found_raw,
            absent_aids,
            &cfg.cache_dir,
            cfg.dict_path.as_deref(),
            now,
        )
        .await?;

        roller = ret_roller;
        referred += w_ref;
        marked_absent += w_abs;
    };

    let srv = cfg
        .connect
        .as_ref()
        .map(|c| c.server_name.clone())
        .filter(|s| !s.is_empty());
    let (thread_articles, group_articles, invariants_ok) =
        summarize_thread_counts(
            readers,
            root_aid,
            cfg.group.clone(),
            srv,
        )
        .await?;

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
/// # Cancellation
///
/// Cancel-safe across network I/O: dropping before the pack flush and
/// SQLite commit leaves store state unchanged and discards any dirty
/// socket.
///
/// # Errors
///
/// Returns [`SyncError`] on invalid `mid`, network, pack, or store
/// error.
pub async fn refer_article(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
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

    let existing: Option<ExistingArtRow> =
        tokio::task::spawn_blocking({
            let rp = readers.clone();
            let m = norm.clone();
            move || -> Result<_, SyncError> {
                rp.with_reader(|r| {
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
            let invariants_ok =
                verify_invariants_pooled(readers).await?;
            return Ok(ReferArticleReport {
                mid: norm,
                aid: Some(id),
                found: true,
                already_local: true,
                fetched: false,
                remote_absent: false,
                invariants_ok,
                audit: VerbAudit::default(),
            });
        }
        Some((id, st, xf, arr, _)) => (Aid::new(id), st, xf, arr),
        None => {
            let aid = tokio::task::spawn_blocking({
                let w = writer.clone();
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

    let in_cooldown = (xflags & nnus_store::XFLAG_REMOTE_ABSENT) != 0
        && checked_at.is_some_and(|ts| {
            now.saturating_sub(ts) < REMOTE_ABSENT_COOLDOWN_SECS
        });
    if in_cooldown {
        let invariants_ok = verify_invariants_pooled(readers).await?;
        return Ok(ReferArticleReport {
            mid: norm,
            aid: Some(aid.get()),
            found: false,
            already_local: false,
            fetched: false,
            remote_absent: true,
            invariants_ok,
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

    let mut report = match fetched {
        ArticleResult::Found { raw, .. } => {
            tokio::task::spawn_blocking({
                let w = writer.clone();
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
                    let (mime_class, extra) = classify_extra(&raw);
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
                                refs_malformed: parsed.refs_malformed,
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

            ReferArticleReport {
                mid: norm,
                aid: Some(aid.get()),
                found: true,
                already_local: false,
                fetched: true,
                remote_absent: false,
                invariants_ok: true,
                audit,
            }
        }
        ArticleResult::NotFound { .. } => {
            tokio::task::spawn_blocking({
                let w = writer.clone();
                move || w.mark_remote_absent(vec![aid], now)
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??;
            ReferArticleReport {
                mid: norm,
                aid: Some(aid.get()),
                found: false,
                already_local: false,
                fetched: false,
                remote_absent: true,
                invariants_ok: true,
                audit,
            }
        }
    };

    report.invariants_ok = verify_invariants_pooled(readers).await?;
    Ok(report)
}
