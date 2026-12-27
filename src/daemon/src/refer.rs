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

//! Non-blocking `article.refer` RPC handler and singleflight NNTP
//! ancestor, references, thread, and `Message-ID` referral worker.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use nnus_core::{Aid, GroupId};
use nnus_proto::{
    ArticleReferModeWire, ArticleReferParams, ArticleReferResult,
    ArticleReferredEvent, RawFrame, RpcErrorCode,
};
use nnus_store::{
    ArticleState, ReferArticleInfo, ReferServerRow,
    SERVER_STATE_DISABLED, StoreReader, StoreWriter, XFLAG_FORGOTTEN,
    XFLAG_REMOTE_ABSENT, mid_hash, normalize_mid,
};
use nnus_sync::{
    MAX_REFER_DEPTH, REMOTE_ABSENT_COOLDOWN_SECS, ResolvedNntpServer,
    extract_raw_reference_mids, fetch_nntp_mids_pipelined,
    persist_referred_articles_batch,
};
use nnus_thread::{ThreadSnapshot, decode_refs_hashes};
use tracing::warn;

use crate::groups::{map_sync_err_code, with_reader_sync};
use crate::jobs::ServerJobKind;
use crate::server::{
    ServerState, error_frame, load_cached_raw_bytes, response_frame,
};

const MAX_THREAD_REFER_LIMIT: usize = 50_000;

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

const fn is_in_cooldown(
    xflags: i64,
    arrived: Option<i64>,
    now: i64,
) -> bool {
    if (xflags & XFLAG_REMOTE_ABSENT) == 0 {
        return false;
    }
    match arrived {
        Some(ts) => {
            now.saturating_sub(ts) < REMOTE_ABSENT_COOLDOWN_SECS
        }
        None => false,
    }
}

const fn needs_refer_fetch(state: i64, xflags: i64) -> bool {
    state == ArticleState::Sparse.as_i64()
        || (state == ArticleState::Overview.as_i64()
            && (xflags & XFLAG_FORGOTTEN) != 0)
}

#[derive(Debug, Clone)]
struct LocalPlan {
    needs_remote: bool,
    aids: Vec<i64>,
    target_aid: Option<i64>,
    root: Option<i64>,
    skipped_cooldown: usize,
    truncated: bool,
    remote_absent: bool,
    server: Option<ReferServerRow>,
    cache_dir: PathBuf,
}

fn map_store_rpc(
    ctx: &str,
    err: nnus_store::StoreError,
) -> (RpcErrorCode, String) {
    (RpcErrorCode::StoreError, format!("{ctx}: {err}"))
}

fn collect_ancestor_chain(
    reader: &StoreReader,
    start_aid: i64,
    max_hops: usize,
) -> Result<Vec<ReferArticleInfo>, (RpcErrorCode, String)> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    seen.insert(start_aid);
    let mut cur = match reader
        .refer_article_info(Aid::new(start_aid))
        .map_err(|e| map_store_rpc("article lookup failed", e))?
    {
        Some(a) => a.parent,
        None => return Ok(out),
    };
    while let Some(pid) = cur {
        if out.len() >= max_hops || !seen.insert(pid) {
            break;
        }
        let Some(info) =
            reader.refer_article_info(Aid::new(pid)).map_err(
                |e| map_store_rpc("ancestor lookup failed", e),
            )?
        else {
            break;
        };
        cur = info.parent;
        out.push(info);
    }
    Ok(out)
}

fn collect_references_candidates(
    reader: &StoreReader,
    start: &ReferArticleInfo,
) -> Result<
    (Vec<ReferArticleInfo>, Vec<String>),
    (RpcErrorCode, String),
> {
    let mut seen_aids = HashSet::new();
    seen_aids.insert(start.aid);
    let mut seen_mids = HashSet::new();
    seen_mids.insert(start.mid.clone());
    let mut known: Vec<ReferArticleInfo> = Vec::new();
    let mut missing_mids: Vec<String> = Vec::new();

    for anc in
        collect_ancestor_chain(reader, start.aid, MAX_REFER_DEPTH)?
    {
        if seen_aids.insert(anc.aid) {
            seen_mids.insert(anc.mid.clone());
            known.push(anc);
        }
    }

    let hashes = decode_refs_hashes(start.refs.as_deref());
    if !hashes.is_empty() {
        let by_hash = reader
            .refer_articles_by_mid_hashes(&hashes)
            .map_err(|e| map_store_rpc("refs lookup failed", e))?;
        for row in by_hash {
            if seen_aids.insert(row.aid) {
                seen_mids.insert(row.mid.clone());
                known.push(row);
            }
        }
    }

    if let Some(raw) =
        load_cached_raw_bytes(reader, Aid::new(start.aid))
    {
        for rm in extract_raw_reference_mids(&raw) {
            if seen_mids.contains(&rm) {
                continue;
            }
            if let Some(found) = reader
                .refer_article_by_mid(&rm)
                .map_err(|e| map_store_rpc("mid lookup failed", e))?
            {
                if seen_aids.insert(found.aid) {
                    seen_mids.insert(found.mid.clone());
                    known.push(found);
                }
            } else {
                seen_mids.insert(rm.clone());
                missing_mids.push(rm);
            }
        }
    }

    Ok((known, missing_mids))
}

fn collect_thread_readable_aids(
    reader: &StoreReader,
    start_aid: i64,
    root_id: i64,
    group_id: Option<GroupId>,
    server_id: Option<i64>,
    server_wide: bool,
    limit: usize,
) -> Result<(Vec<i64>, bool), (RpcErrorCode, String)> {
    let anc_set: HashSet<i64> =
        collect_ancestor_chain(reader, start_aid, MAX_REFER_DEPTH)?
            .into_iter()
            .map(|a| a.aid)
            .collect();

    let mut merged = reader
        .refer_thread_readable_aids(
            root_id,
            group_id,
            server_id,
            server_wide,
        )
        .map_err(|e| map_store_rpc("thread query failed", e))?;

    let mut seen: HashSet<i64> = merged.iter().copied().collect();
    for anc in anc_set {
        if !seen.contains(&anc)
            && let Some(info) =
                reader.refer_article_info(Aid::new(anc)).map_err(
                    |e| map_store_rpc("ancestor lookup failed", e),
                )?
            && !needs_refer_fetch(info.state, info.xflags)
        {
            seen.insert(anc);
            merged.push(anc);
        }
    }

    let truncated = merged.len() > limit;
    if truncated {
        merged.truncate(limit);
    }
    Ok((merged, truncated))
}

fn plan_refer_local(
    reader: &StoreReader,
    default_cache_dir: &Path,
    params: &ArticleReferParams,
    group_id: Option<GroupId>,
    now: i64,
) -> Result<LocalPlan, (RpcErrorCode, String)> {
    let cache_dir = reader
        .cache_pack_dir_hint()
        .ok()
        .flatten()
        .unwrap_or_else(|| default_cache_dir.to_path_buf());
    let server = reader
        .refer_resolve_nntp_server(
            group_id,
            params.aid.map(Aid::new),
            params.mode == ArticleReferModeWire::Mid,
        )
        .map_err(|e| map_store_rpc("server lookup failed", e))?;

    match params.mode {
        ArticleReferModeWire::Parent => {
            let start_aid = params.aid.ok_or_else(|| {
                (
                    RpcErrorCode::InvalidParams,
                    "parent refer requires aid".to_owned(),
                )
            })?;
            let start = reader
                .refer_article_info(Aid::new(start_aid))
                .map_err(|e| {
                    map_store_rpc("article lookup failed", e)
                })?
                .ok_or_else(|| {
                    (
                        RpcErrorCode::NotFound,
                        format!("article {start_aid} not found"),
                    )
                })?;
            let root = start.root.or(Some(start.aid));

            if params.depth < 0 {
                let skip = (params.depth.unsigned_abs() as usize)
                    .clamp(1, MAX_REFER_DEPTH);
                if let Some(raw) =
                    load_cached_raw_bytes(reader, Aid::new(start.aid))
                {
                    let refs = extract_raw_reference_mids(&raw);
                    if refs.len() >= skip {
                        let target_mid = &refs[refs.len() - skip];
                        return plan_single_mid(
                            reader, target_mid, root, server,
                            cache_dir, now,
                        );
                    }
                }
                let chain =
                    collect_ancestor_chain(reader, start.aid, skip)?;
                if chain.len() >= skip {
                    let target = &chain[skip - 1];
                    if !needs_refer_fetch(target.state, target.xflags)
                    {
                        return Ok(LocalPlan {
                            needs_remote: false,
                            aids: vec![target.aid],
                            target_aid: Some(target.aid),
                            root: target.root.or(root),
                            skipped_cooldown: 0,
                            truncated: false,
                            remote_absent: false,
                            server,
                            cache_dir,
                        });
                    }
                    if is_in_cooldown(
                        target.xflags,
                        target.arrived,
                        now,
                    ) {
                        return Ok(LocalPlan {
                            needs_remote: false,
                            aids: Vec::new(),
                            target_aid: None,
                            root,
                            skipped_cooldown: 1,
                            truncated: false,
                            remote_absent: true,
                            server,
                            cache_dir,
                        });
                    }
                    return Ok(LocalPlan {
                        needs_remote: true,
                        aids: Vec::new(),
                        target_aid: None,
                        root,
                        skipped_cooldown: 0,
                        truncated: false,
                        remote_absent: false,
                        server,
                        cache_dir,
                    });
                }
                let needs_remote = chain.last().is_some_and(|tail| {
                    needs_refer_fetch(tail.state, tail.xflags)
                        && !is_in_cooldown(
                            tail.xflags,
                            tail.arrived,
                            now,
                        )
                });
                let skipped_cooldown =
                    usize::from(chain.last().is_some_and(|tail| {
                        needs_refer_fetch(tail.state, tail.xflags)
                            && is_in_cooldown(
                                tail.xflags,
                                tail.arrived,
                                now,
                            )
                    }));
                return Ok(LocalPlan {
                    needs_remote,
                    aids: Vec::new(),
                    target_aid: None,
                    root,
                    skipped_cooldown,
                    truncated: false,
                    remote_absent: skipped_cooldown > 0,
                    server,
                    cache_dir,
                });
            }

            let hops = (params.depth.unsigned_abs() as usize)
                .clamp(1, MAX_REFER_DEPTH);
            let mut aids = Vec::new();
            let mut target_aid = None;
            let mut skipped_cooldown = 0usize;
            let mut remote_absent = false;
            let mut cur = start;

            for _ in 0..hops {
                let Some(pid) = cur.parent else {
                    if let Some(raw) = load_cached_raw_bytes(
                        reader,
                        Aid::new(cur.aid),
                    ) {
                        let refs = extract_raw_reference_mids(&raw);
                        if let Some(last_mid) =
                            refs.iter().rev().find(|m| **m != cur.mid)
                        {
                            let probe = plan_single_mid(
                                reader,
                                last_mid,
                                root,
                                server.clone(),
                                cache_dir.clone(),
                                now,
                            )?;
                            if probe.needs_remote {
                                return Ok(LocalPlan {
                                    needs_remote: true,
                                    aids,
                                    target_aid,
                                    root,
                                    skipped_cooldown,
                                    truncated: false,
                                    remote_absent: false,
                                    server,
                                    cache_dir,
                                });
                            }
                            if let Some(ta) = probe.target_aid {
                                aids.push(ta);
                                target_aid = Some(ta);
                                if let Some(next_info) = reader
                                    .refer_article_info(Aid::new(ta))
                                    .map_err(|e| {
                                        map_store_rpc(
                                            "parent lookup failed",
                                            e,
                                        )
                                    })?
                                {
                                    cur = next_info;
                                    continue;
                                }
                            } else if probe.remote_absent {
                                skipped_cooldown +=
                                    probe.skipped_cooldown;
                                remote_absent = true;
                            }
                        }
                    }
                    break;
                };
                let Some(pinfo) = reader
                    .refer_article_info(Aid::new(pid))
                    .map_err(|e| {
                        map_store_rpc("parent lookup failed", e)
                    })?
                else {
                    break;
                };
                if needs_refer_fetch(pinfo.state, pinfo.xflags) {
                    if is_in_cooldown(
                        pinfo.xflags,
                        pinfo.arrived,
                        now,
                    ) {
                        skipped_cooldown += 1;
                        remote_absent = true;
                        break;
                    }
                    return Ok(LocalPlan {
                        needs_remote: true,
                        aids,
                        target_aid,
                        root,
                        skipped_cooldown,
                        truncated: false,
                        remote_absent: false,
                        server,
                        cache_dir,
                    });
                }
                aids.push(pinfo.aid);
                target_aid = Some(pinfo.aid);
                cur = pinfo;
            }

            Ok(LocalPlan {
                needs_remote: false,
                aids,
                target_aid,
                root: cur.root.or(root),
                skipped_cooldown,
                truncated: false,
                remote_absent,
                server,
                cache_dir,
            })
        }

        ArticleReferModeWire::References => {
            let start_aid = params.aid.ok_or_else(|| {
                (
                    RpcErrorCode::InvalidParams,
                    "references refer requires aid".to_owned(),
                )
            })?;
            let start = reader
                .refer_article_info(Aid::new(start_aid))
                .map_err(|e| {
                    map_store_rpc("article lookup failed", e)
                })?
                .ok_or_else(|| {
                    (
                        RpcErrorCode::NotFound,
                        format!("article {start_aid} not found"),
                    )
                })?;
            let root = start.root.or(Some(start.aid));
            let (known, missing_mids) =
                collect_references_candidates(reader, &start)?;
            let mut local_aids = Vec::new();
            let mut skipped_cooldown = 0usize;
            let mut has_uncooled = !missing_mids.is_empty();

            for row in known {
                if !needs_refer_fetch(row.state, row.xflags) {
                    local_aids.push(row.aid);
                } else if is_in_cooldown(row.xflags, row.arrived, now)
                {
                    skipped_cooldown += 1;
                } else {
                    has_uncooled = true;
                }
            }

            Ok(LocalPlan {
                needs_remote: has_uncooled,
                aids: local_aids,
                target_aid: None,
                root,
                skipped_cooldown,
                truncated: false,
                remote_absent: !has_uncooled
                    && skipped_cooldown > 0
                    && missing_mids.is_empty(),
                server,
                cache_dir,
            })
        }

        ArticleReferModeWire::Thread => {
            let start_aid = params.aid.ok_or_else(|| {
                (
                    RpcErrorCode::InvalidParams,
                    "thread refer requires aid".to_owned(),
                )
            })?;
            let start = reader
                .refer_article_info(Aid::new(start_aid))
                .map_err(|e| {
                    map_store_rpc("article lookup failed", e)
                })?
                .ok_or_else(|| {
                    (
                        RpcErrorCode::NotFound,
                        format!("article {start_aid} not found"),
                    )
                })?;
            let root_id = start.root.unwrap_or(start.aid);
            let limit = params.limit.clamp(1, MAX_THREAD_REFER_LIMIT);

            let mut skipped_cooldown = 0usize;
            let mut needs_remote = false;

            let anc_sparse = reader
                .sparse_ancestor_chain(
                    Aid::new(start_aid),
                    MAX_REFER_DEPTH,
                )
                .map_err(|e| {
                    map_store_rpc("ancestor scan failed", e)
                })?;
            for c in &anc_sparse {
                if is_in_cooldown(c.xflags, c.checked_at, now) {
                    skipped_cooldown += 1;
                } else {
                    needs_remote = true;
                }
            }

            if !needs_remote {
                let thread_sparse = reader
                    .refer_thread_sparse_members(root_id)
                    .map_err(|e| {
                        map_store_rpc("thread scan failed", e)
                    })?;
                for c in thread_sparse {
                    if is_in_cooldown(c.xflags, c.checked_at, now) {
                        skipped_cooldown += 1;
                    } else {
                        needs_remote = true;
                        break;
                    }
                }
            }

            if needs_remote {
                return Ok(LocalPlan {
                    needs_remote: true,
                    aids: Vec::new(),
                    target_aid: None,
                    root: Some(root_id),
                    skipped_cooldown,
                    truncated: false,
                    remote_absent: false,
                    server,
                    cache_dir,
                });
            }

            let sid = server.as_ref().map(|s| s.sid);
            let (aids, truncated) = collect_thread_readable_aids(
                reader,
                start_aid,
                root_id,
                group_id,
                sid,
                params.server_wide,
                limit,
            )?;
            Ok(LocalPlan {
                needs_remote: false,
                aids,
                target_aid: None,
                root: Some(root_id),
                skipped_cooldown,
                truncated,
                remote_absent: false,
                server,
                cache_dir,
            })
        }

        ArticleReferModeWire::Mid => {
            let raw_mid = params.mid.as_deref().unwrap_or("");
            let norm = normalize_mid(raw_mid);
            if norm.is_empty()
                || norm.chars().any(char::is_whitespace)
            {
                return Err((
                    RpcErrorCode::InvalidParams,
                    concat!(
                        "mid refer requires a valid Message-ID ",
                        "without whitespace"
                    )
                    .to_owned(),
                ));
            }
            plan_single_mid(
                reader, norm, None, server, cache_dir, now,
            )
        }
    }
}

fn plan_single_mid(
    reader: &StoreReader,
    norm_mid: &str,
    fallback_root: Option<i64>,
    server: Option<ReferServerRow>,
    cache_dir: PathBuf,
    now: i64,
) -> Result<LocalPlan, (RpcErrorCode, String)> {
    match reader
        .refer_article_by_mid(norm_mid)
        .map_err(|e| map_store_rpc("mid lookup failed", e))?
    {
        Some(row) if !needs_refer_fetch(row.state, row.xflags) => {
            Ok(LocalPlan {
                needs_remote: false,
                aids: vec![row.aid],
                target_aid: Some(row.aid),
                root: row.root.or(Some(row.aid)),
                skipped_cooldown: 0,
                truncated: false,
                remote_absent: false,
                server,
                cache_dir,
            })
        }
        Some(row) if is_in_cooldown(row.xflags, row.arrived, now) => {
            Ok(LocalPlan {
                needs_remote: false,
                aids: Vec::new(),
                target_aid: None,
                root: row.root.or(fallback_root),
                skipped_cooldown: 1,
                truncated: false,
                remote_absent: true,
                server,
                cache_dir,
            })
        }
        Some(row) => Ok(LocalPlan {
            needs_remote: true,
            aids: Vec::new(),
            target_aid: None,
            root: row.root.or(fallback_root),
            skipped_cooldown: 0,
            truncated: false,
            remote_absent: false,
            server,
            cache_dir,
        }),
        None => Ok(LocalPlan {
            needs_remote: true,
            aids: Vec::new(),
            target_aid: None,
            root: fallback_root,
            skipped_cooldown: 0,
            truncated: false,
            remote_absent: false,
            server,
            cache_dir,
        }),
    }
}

async fn apply_referred_to_view(
    state: &Arc<ServerState>,
    view_id: Option<u64>,
    session: &str,
    aids: &[i64],
    force_rebuild: bool,
) -> Option<u64> {
    let vid = view_id?;
    let u32_aids: Vec<u32> = aids
        .iter()
        .copied()
        .filter_map(|a| u32::try_from(a).ok())
        .filter(|&a| a > 0)
        .collect();
    if u32_aids.is_empty() && !force_rebuild {
        return None;
    }

    let spec =
        state.views.record_referred_aids(vid, session, &u32_aids)?;

    // Fast path: when all referred articles are already present in
    // the active snapshot and no Sparse nodes were upgraded, avoid
    // rebuilding large group snapshots.
    if !force_rebuild
        && u32_aids.iter().all(|&a| {
            spec.prev_snap.index_of(Aid::new(i64::from(a))).is_some()
        })
    {
        return Some(spec.prev_ver);
    }

    let db_path = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);
    let next_ver = spec.prev_ver.saturating_add(1);
    let rebuilt = tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db_path, |reader| {
            ThreadSnapshot::build_filtered_with_headers(
                reader,
                spec.group_id,
                next_ver,
                spec.mode,
                spec.sort,
                &spec.collapsed_roots,
                spec.filter,
                &spec.referred_aids,
            )
            .map_err(|e| {
                (
                    RpcErrorCode::InternalError,
                    format!("view rebuild failed: {e}"),
                )
            })
        })
    })
    .await;

    match rebuilt {
        Ok(Ok((next_snap, next_slab))) => {
            state.views.push_referred_snapshot(
                vid,
                session,
                next_snap,
                Some(Arc::new(next_slab)),
            )
        }
        Ok(Err((_, msg))) => {
            warn!(view = vid, error = %msg, "refer rebuild error");
            None
        }
        Err(err) => {
            warn!(view = vid, error = %err, "refer rebuild panic");
            None
        }
    }
}

async fn ensure_sparse_aids_for_mids(
    state: &Arc<ServerState>,
    mids: Vec<String>,
) -> Result<Vec<(Aid, String)>, String> {
    if mids.is_empty() {
        return Ok(Vec::new());
    }
    let _restore_guard = state.restore_lock.lock().await;
    let writer_slot = Arc::clone(&state.writer);
    let db_path = state.meta_db_file.clone();
    tokio::task::spawn_blocking(move || -> Result<_, String> {
        let mut guard = writer_slot
            .lock()
            .map_err(|_| "store writer lock poisoned".to_owned())?;
        if guard.is_none() {
            let w = StoreWriter::open(&db_path)
                .map_err(|e| format!("failed opening store: {e}"))?;
            *guard = Some(w);
        }
        let Some(ref writer) = *guard else {
            return Err("store writer unavailable".to_owned());
        };
        let mut out = Vec::with_capacity(mids.len());
        for mid in mids {
            let norm = normalize_mid(&mid).to_owned();
            if norm.is_empty() {
                continue;
            }
            let mh = mid_hash(&norm);
            let aid = writer
                .insert_message_with_hash(
                    mh,
                    &norm,
                    None,
                    None,
                    None,
                    ArticleState::Sparse.as_i64(),
                )
                .map_err(|e| format!("sparse insert failed: {e}"))?;
            out.push((aid, norm));
        }
        Ok(out)
    })
    .await
    .map_err(|e| format!("sparse insert task failed: {e}"))?
}

async fn persist_wave(
    state: &Arc<ServerState>,
    found: Vec<(Aid, String, Vec<u8>)>,
    absent: Vec<Aid>,
    cache_dir: PathBuf,
    now: i64,
) -> Result<(usize, usize, usize), String> {
    if found.is_empty() && absent.is_empty() {
        return Ok((0, 0, 0));
    }
    let _restore_guard = state.restore_lock.lock().await;
    let writer_slot = Arc::clone(&state.writer);
    let db_path = state.meta_db_file.clone();
    tokio::task::spawn_blocking(move || -> Result<_, String> {
        let mut guard = writer_slot
            .lock()
            .map_err(|_| "store writer lock poisoned".to_owned())?;
        if guard.is_none() {
            let w = StoreWriter::open(&db_path)
                .map_err(|e| format!("failed opening store: {e}"))?;
            *guard = Some(w);
        }
        let Some(ref writer) = *guard else {
            return Err("store writer unavailable".to_owned());
        };
        persist_referred_articles_batch(
            writer, found, absent, &cache_dir, None, now,
        )
        .map_err(|e| format!("refer persist failed: {e}"))
    })
    .await
    .map_err(|e| format!("refer persist task failed: {e}"))?
}

async fn fetch_and_persist_mids(
    state: &Arc<ServerState>,
    resolved: &ResolvedNntpServer,
    targets: Vec<(Option<Aid>, String)>,
    cache_dir: &Path,
    now: i64,
) -> Result<(Vec<Aid>, usize, usize), String> {
    if targets.is_empty() {
        return Ok((Vec::new(), 0, 0));
    }
    let mids: Vec<String> =
        targets.iter().map(|(_, m)| m.clone()).collect();
    // Network I/O runs lock-free without holding StoreWriter or
    // `restore_lock`.
    let (results, _audit) =
        fetch_nntp_mids_pipelined(&state.nntp, resolved, &mids)
            .await
            .map_err(|e| format!("NNTP refer failed: {e}"))?;

    let mut need_sparse: Vec<String> = Vec::new();
    for (aid_opt, mid) in &targets {
        if aid_opt.is_none() {
            need_sparse.push(mid.clone());
        }
    }
    let mut resolved_map = HashMap::new();
    if !need_sparse.is_empty() {
        for (aid, norm) in
            ensure_sparse_aids_for_mids(state, need_sparse).await?
        {
            resolved_map.insert(norm, aid);
        }
    }

    let mut found_batch: Vec<(Aid, String, Vec<u8>)> = Vec::new();
    let mut absent_batch: Vec<Aid> = Vec::new();
    let mut found_aids: Vec<Aid> = Vec::new();

    for ((aid_opt, mid), (_m, raw_opt)) in
        targets.into_iter().zip(results)
    {
        let aid = match aid_opt {
            Some(a) => a,
            None => match resolved_map.get(&mid).copied() {
                Some(a) => a,
                None => continue,
            },
        };
        if let Some(raw) = raw_opt {
            found_aids.push(aid);
            found_batch.push((aid, mid, raw));
        } else {
            absent_batch.push(aid);
        }
    }

    let (n_ref, n_abs, _overrides) = persist_wave(
        state,
        found_batch,
        absent_batch,
        cache_dir.to_path_buf(),
        now,
    )
    .await?;
    Ok((found_aids, n_ref, n_abs))
}

#[derive(Debug, Default)]
struct JobReferOutcome {
    aids: Vec<i64>,
    target_aid: Option<i64>,
    root: Option<i64>,
    referred: usize,
    marked_absent: usize,
    skipped_cooldown: usize,
    truncated: bool,
    remote_absent: bool,
}

async fn run_remote_refer_job(
    state: Arc<ServerState>,
    params: ArticleReferParams,
    group_id: Option<GroupId>,
    server: ReferServerRow,
    cache_dir: PathBuf,
) -> Result<JobReferOutcome, String> {
    let resolved = state
        .nntp
        .resolve_nntp_server(&server.name, Some(&server.config))
        .map_err(|e| format!("server config failed: {e}"))?;
    let now = now_unix_secs();

    let mut out = JobReferOutcome::default();

    match params.mode {
        ArticleReferModeWire::Mid => {
            let norm =
                normalize_mid(params.mid.as_deref().unwrap_or(""))
                    .to_owned();
            let existing =
                read_art_by_mid_async(&state, &norm).await?;
            let aid_opt = existing.as_ref().map(|a| Aid::new(a.aid));
            let (found_aids, n_ref, n_abs) = fetch_and_persist_mids(
                &state,
                &resolved,
                vec![(aid_opt, norm.clone())],
                &cache_dir,
                now,
            )
            .await?;
            out.referred = n_ref;
            out.marked_absent = n_abs;
            if let Some(aid) = found_aids.first().copied() {
                out.aids = vec![aid.get()];
                out.target_aid = Some(aid.get());
                if let Some(info) =
                    read_art_info_async(&state, aid.get()).await?
                {
                    out.root = info.root.or(Some(info.aid));
                }
            } else {
                out.remote_absent = true;
            }
        }

        ArticleReferModeWire::Parent => {
            let start_aid =
                params.aid.ok_or_else(|| "missing aid".to_owned())?;
            if params.depth < 0 {
                let skip = (params.depth.unsigned_abs() as usize)
                    .clamp(1, MAX_REFER_DEPTH);
                run_parent_negative_job(
                    &state, &resolved, start_aid, skip, &cache_dir,
                    now, &mut out,
                )
                .await?;
            } else {
                let hops = (params.depth.unsigned_abs() as usize)
                    .clamp(1, MAX_REFER_DEPTH);
                run_parent_positive_job(
                    &state, &resolved, start_aid, hops, &cache_dir,
                    now, &mut out,
                )
                .await?;
            }
        }

        ArticleReferModeWire::References => {
            let start_aid =
                params.aid.ok_or_else(|| "missing aid".to_owned())?;
            run_references_job(
                &state, &resolved, start_aid, &cache_dir, now,
                &mut out,
            )
            .await?;
        }

        ArticleReferModeWire::Thread => {
            let start_aid =
                params.aid.ok_or_else(|| "missing aid".to_owned())?;
            let limit = params.limit.clamp(1, MAX_THREAD_REFER_LIMIT);
            run_thread_job(
                &state,
                &resolved,
                start_aid,
                group_id,
                Some(server.sid),
                params.server_wide,
                limit,
                &cache_dir,
                now,
                &mut out,
            )
            .await?;
        }
    }

    Ok(out)
}

async fn run_parent_positive_job(
    state: &Arc<ServerState>,
    resolved: &ResolvedNntpServer,
    start_aid: i64,
    hops: usize,
    cache_dir: &Path,
    now: i64,
    out: &mut JobReferOutcome,
) -> Result<(), String> {
    let mut cur = read_art_info_async(state, start_aid)
        .await?
        .ok_or_else(|| format!("article {start_aid} not found"))?;
    out.root = cur.root.or(Some(cur.aid));

    for _ in 0..hops {
        let next_target = if let Some(pid) = cur.parent {
            let pinfo = read_art_info_async(state, pid).await?;
            pinfo.map(|info| {
                let mid = info.mid.clone();
                (Some(Aid::new(info.aid)), mid, Some(info))
            })
        } else {
            let raw_mid =
                read_last_raw_ref_async(state, cur.aid, &cur.mid)
                    .await?;
            if let Some(rm) = raw_mid {
                let info = read_art_by_mid_async(state, &rm).await?;
                let aopt = info.as_ref().map(|i| Aid::new(i.aid));
                Some((aopt, rm, info))
            } else {
                None
            }
        };

        let Some((aid_opt, mid, info_opt)) = next_target else {
            break;
        };

        if let Some(info) = info_opt {
            if !needs_refer_fetch(info.state, info.xflags) {
                out.aids.push(info.aid);
                out.target_aid = Some(info.aid);
                out.root = info.root.or(out.root);
                cur = info;
                continue;
            }
            if is_in_cooldown(info.xflags, info.arrived, now) {
                out.skipped_cooldown += 1;
                out.remote_absent = true;
                break;
            }
        }

        let (found, n_ref, n_abs) = fetch_and_persist_mids(
            state,
            resolved,
            vec![(aid_opt, mid)],
            cache_dir,
            now,
        )
        .await?;
        out.referred += n_ref;
        out.marked_absent += n_abs;

        if let Some(aid) = found.first().copied() {
            out.aids.push(aid.get());
            out.target_aid = Some(aid.get());
            if let Some(refreshed) =
                read_art_info_async(state, aid.get()).await?
            {
                out.root = refreshed.root.or(out.root);
                cur = refreshed;
                continue;
            }
        } else {
            out.remote_absent = true;
        }
        break;
    }

    Ok(())
}

async fn run_parent_negative_job(
    state: &Arc<ServerState>,
    resolved: &ResolvedNntpServer,
    start_aid: i64,
    skip: usize,
    cache_dir: &Path,
    now: i64,
    out: &mut JobReferOutcome,
) -> Result<(), String> {
    let start = read_art_info_async(state, start_aid)
        .await?
        .ok_or_else(|| format!("article {start_aid} not found"))?;
    out.root = start.root.or(Some(start.aid));

    let direct_mid =
        read_nth_raw_ref_async(state, start_aid, skip).await?;
    if let Some(rm) = direct_mid {
        let info = read_art_by_mid_async(state, &rm).await?;
        if let Some(ref i) = info {
            if !needs_refer_fetch(i.state, i.xflags) {
                out.aids = vec![i.aid];
                out.target_aid = Some(i.aid);
                out.root = i.root.or(out.root);
                return Ok(());
            }
            if is_in_cooldown(i.xflags, i.arrived, now) {
                out.skipped_cooldown += 1;
                out.remote_absent = true;
                return Ok(());
            }
        }
        let aid_opt = info.as_ref().map(|i| Aid::new(i.aid));
        let (found, n_ref, n_abs) = fetch_and_persist_mids(
            state,
            resolved,
            vec![(aid_opt, rm)],
            cache_dir,
            now,
        )
        .await?;
        out.referred += n_ref;
        out.marked_absent += n_abs;
        if let Some(aid) = found.first().copied() {
            out.aids = vec![aid.get()];
            out.target_aid = Some(aid.get());
            if let Some(refreshed) =
                read_art_info_async(state, aid.get()).await?
            {
                out.root = refreshed.root.or(out.root);
            }
        } else {
            out.remote_absent = true;
        }
        return Ok(());
    }

    for _wave in 0..skip {
        let chain =
            read_ancestor_chain_async(state, start_aid, skip).await?;
        if chain.len() >= skip {
            let target = &chain[skip - 1];
            if !needs_refer_fetch(target.state, target.xflags) {
                out.aids = vec![target.aid];
                out.target_aid = Some(target.aid);
                out.root = target.root.or(out.root);
                return Ok(());
            }
            if is_in_cooldown(target.xflags, target.arrived, now) {
                out.skipped_cooldown += 1;
                out.remote_absent = true;
                return Ok(());
            }
            let (found, n_ref, n_abs) = fetch_and_persist_mids(
                state,
                resolved,
                vec![(
                    Some(Aid::new(target.aid)),
                    target.mid.clone(),
                )],
                cache_dir,
                now,
            )
            .await?;
            out.referred += n_ref;
            out.marked_absent += n_abs;
            if let Some(aid) = found.first().copied() {
                out.aids = vec![aid.get()];
                out.target_aid = Some(aid.get());
                if let Some(refreshed) =
                    read_art_info_async(state, aid.get()).await?
                {
                    out.root = refreshed.root.or(out.root);
                }
            } else {
                out.remote_absent = true;
            }
            return Ok(());
        }
        let Some(tail) = chain.last() else {
            break;
        };
        if !needs_refer_fetch(tail.state, tail.xflags) {
            break;
        }
        if is_in_cooldown(tail.xflags, tail.arrived, now) {
            out.skipped_cooldown += 1;
            out.remote_absent = true;
            break;
        }
        let (found, n_ref, n_abs) = fetch_and_persist_mids(
            state,
            resolved,
            vec![(Some(Aid::new(tail.aid)), tail.mid.clone())],
            cache_dir,
            now,
        )
        .await?;
        out.referred += n_ref;
        out.marked_absent += n_abs;
        if found.is_empty() {
            out.remote_absent = true;
            break;
        }
    }

    Ok(())
}

async fn run_references_job(
    state: &Arc<ServerState>,
    resolved: &ResolvedNntpServer,
    start_aid: i64,
    cache_dir: &Path,
    now: i64,
    out: &mut JobReferOutcome,
) -> Result<(), String> {
    let mut attempted_mids: HashSet<String> = HashSet::new();

    let (known, missing_mids, root_opt) = {
        let db = state.meta_db_file.clone();
        let readers = Arc::clone(&state.readers);
        tokio::task::spawn_blocking(move || {
            with_reader_sync(&readers, &db, |reader| {
                let start = reader
                    .refer_article_info(Aid::new(start_aid))
                    .map_err(|e| {
                        map_store_rpc("article lookup failed", e)
                    })?
                    .ok_or_else(|| {
                        (
                            RpcErrorCode::NotFound,
                            format!("article {start_aid} not found"),
                        )
                    })?;
                let (k, m) =
                    collect_references_candidates(reader, &start)?;
                Ok((k, m, start.root.or(Some(start.aid))))
            })
        })
        .await
        .map_err(|e| format!("references scan task failed: {e}"))?
        .map_err(|(_, m)| m)?
    };
    out.root = root_opt;

    let mut targets: Vec<(Option<Aid>, String)> = Vec::new();
    for row in &known {
        if needs_refer_fetch(row.state, row.xflags) {
            if is_in_cooldown(row.xflags, row.arrived, now) {
                out.skipped_cooldown += 1;
            } else if attempted_mids.insert(row.mid.clone()) {
                targets
                    .push((Some(Aid::new(row.aid)), row.mid.clone()));
            }
        }
    }
    for rm in missing_mids {
        if attempted_mids.insert(rm.clone()) {
            targets.push((None, rm));
        }
    }

    if !targets.is_empty() {
        let (_found, n_ref, n_abs) = fetch_and_persist_mids(
            state, resolved, targets, cache_dir, now,
        )
        .await?;
        out.referred += n_ref;
        out.marked_absent += n_abs;
    }

    let (final_known, final_root) = {
        let db = state.meta_db_file.clone();
        let readers = Arc::clone(&state.readers);
        tokio::task::spawn_blocking(move || {
            with_reader_sync(&readers, &db, |reader| {
                let start = reader
                    .refer_article_info(Aid::new(start_aid))
                    .map_err(|e| {
                        map_store_rpc("article lookup failed", e)
                    })?
                    .ok_or_else(|| {
                        (
                            RpcErrorCode::NotFound,
                            format!("article {start_aid} not found"),
                        )
                    })?;
                let (k, _) =
                    collect_references_candidates(reader, &start)?;
                let readable: Vec<i64> = k
                    .into_iter()
                    .filter(|r| !needs_refer_fetch(r.state, r.xflags))
                    .map(|r| r.aid)
                    .collect();
                Ok((readable, start.root.or(Some(start.aid))))
            })
        })
        .await
        .map_err(|e| format!("references reload failed: {e}"))?
        .map_err(|(_, m)| m)?
    };
    out.aids = final_known;
    out.root = final_root;
    out.remote_absent = out.aids.is_empty()
        && (out.marked_absent + out.skipped_cooldown > 0);
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "thread refer worker accepts runtime, scope, and limit"
)]
async fn run_thread_job(
    state: &Arc<ServerState>,
    resolved: &ResolvedNntpServer,
    start_aid: i64,
    group_id: Option<GroupId>,
    server_id: Option<i64>,
    server_wide: bool,
    limit: usize,
    cache_dir: &Path,
    now: i64,
    out: &mut JobReferOutcome,
) -> Result<(), String> {
    let mut attempted: HashSet<i64> = HashSet::new();

    for _round in 0..MAX_REFER_DEPTH {
        let remaining = limit.saturating_sub(out.referred);
        if remaining == 0 {
            out.truncated = true;
            break;
        }
        let chain = {
            let db = state.meta_db_file.clone();
            let readers = Arc::clone(&state.readers);
            tokio::task::spawn_blocking(move || {
                with_reader_sync(&readers, &db, |reader| {
                    reader
                        .sparse_ancestor_chain(
                            Aid::new(start_aid),
                            MAX_REFER_DEPTH,
                        )
                        .map_err(|e| {
                            map_store_rpc("ancestor scan failed", e)
                        })
                })
            })
            .await
            .map_err(|e| format!("ancestor scan task failed: {e}"))?
            .map_err(|(_, m)| m)?
        };

        let mut wave = Vec::new();
        for cand in chain {
            if !attempted.insert(cand.aid.get()) {
                continue;
            }
            if is_in_cooldown(cand.xflags, cand.checked_at, now) {
                out.skipped_cooldown += 1;
                continue;
            }
            if wave.len() >= remaining {
                out.truncated = true;
                break;
            }
            wave.push((Some(cand.aid), cand.mid));
        }
        if wave.is_empty() {
            break;
        }
        let (_found, n_ref, n_abs) = fetch_and_persist_mids(
            state, resolved, wave, cache_dir, now,
        )
        .await?;
        out.referred += n_ref;
        out.marked_absent += n_abs;
    }

    let mut root_id = start_aid;
    for _round in 0..MAX_REFER_DEPTH {
        let remaining = limit.saturating_sub(out.referred);
        let (r_id, candidates) = {
            let db = state.meta_db_file.clone();
            let readers = Arc::clone(&state.readers);
            tokio::task::spawn_blocking(move || {
                with_reader_sync(&readers, &db, |reader| {
                    let r_id = reader
                        .refer_article_root(Aid::new(start_aid))
                        .map_err(|e| {
                            map_store_rpc("root lookup failed", e)
                        })?
                        .ok_or_else(|| {
                            (
                                RpcErrorCode::NotFound,
                                format!(
                                    "article {start_aid} not found"
                                ),
                            )
                        })?;
                    let cands = reader
                        .refer_thread_sparse_members(r_id)
                        .map_err(|e| {
                            map_store_rpc("thread scan failed", e)
                        })?;
                    Ok((r_id, cands))
                })
            })
            .await
            .map_err(|e| format!("thread scan task failed: {e}"))?
            .map_err(|(_, m)| m)?
        };
        root_id = r_id;

        let mut wave = Vec::new();
        for cand in candidates {
            if !attempted.insert(cand.aid.get()) {
                continue;
            }
            if is_in_cooldown(cand.xflags, cand.checked_at, now) {
                out.skipped_cooldown += 1;
                continue;
            }
            if wave.len() >= remaining {
                out.truncated = true;
                break;
            }
            wave.push((Some(cand.aid), cand.mid));
        }
        if wave.is_empty() {
            break;
        }
        let (_found, n_ref, n_abs) = fetch_and_persist_mids(
            state, resolved, wave, cache_dir, now,
        )
        .await?;
        out.referred += n_ref;
        out.marked_absent += n_abs;
    }

    let (aids, trunc_read) = {
        let db = state.meta_db_file.clone();
        let readers = Arc::clone(&state.readers);
        tokio::task::spawn_blocking(move || {
            with_reader_sync(&readers, &db, |reader| {
                collect_thread_readable_aids(
                    reader,
                    start_aid,
                    root_id,
                    group_id,
                    server_id,
                    server_wide,
                    limit,
                )
            })
        })
        .await
        .map_err(|e| format!("thread read task failed: {e}"))?
        .map_err(|(_, m)| m)?
    };

    out.root = Some(root_id);
    out.aids = aids;
    out.truncated = out.truncated || trunc_read;
    Ok(())
}

async fn read_art_info_async(
    state: &Arc<ServerState>,
    aid: i64,
) -> Result<Option<ReferArticleInfo>, String> {
    let db = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);
    tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db, |r| {
            r.refer_article_info(Aid::new(aid)).map_err(|e| {
                map_store_rpc("article lookup failed", e)
            })
        })
    })
    .await
    .map_err(|e| format!("article lookup task failed: {e}"))?
    .map_err(|(_, m)| m)
}

async fn read_art_by_mid_async(
    state: &Arc<ServerState>,
    norm_mid: &str,
) -> Result<Option<ReferArticleInfo>, String> {
    let db = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);
    let m = norm_mid.to_owned();
    tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db, |r| {
            r.refer_article_by_mid(&m)
                .map_err(|e| map_store_rpc("mid lookup failed", e))
        })
    })
    .await
    .map_err(|e| format!("article mid lookup task failed: {e}"))?
    .map_err(|(_, m)| m)
}

async fn read_ancestor_chain_async(
    state: &Arc<ServerState>,
    start_aid: i64,
    max_hops: usize,
) -> Result<Vec<ReferArticleInfo>, String> {
    let db = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);
    tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db, |r| {
            collect_ancestor_chain(r, start_aid, max_hops)
        })
    })
    .await
    .map_err(|e| format!("ancestor lookup task failed: {e}"))?
    .map_err(|(_, m)| m)
}

async fn read_last_raw_ref_async(
    state: &Arc<ServerState>,
    aid: i64,
    self_mid: &str,
) -> Result<Option<String>, String> {
    let db = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);
    let sm = self_mid.to_owned();
    tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db, |reader| {
            let Some(raw) =
                load_cached_raw_bytes(reader, Aid::new(aid))
            else {
                return Ok(None);
            };
            let refs = extract_raw_reference_mids(&raw);
            Ok(refs.into_iter().rev().find(|m| *m != sm))
        })
    })
    .await
    .map_err(|e| format!("raw ref lookup task failed: {e}"))?
    .map_err(|(_, m)| m)
}

async fn read_nth_raw_ref_async(
    state: &Arc<ServerState>,
    aid: i64,
    skip: usize,
) -> Result<Option<String>, String> {
    let db = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);
    tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db, |reader| {
            let Some(raw) =
                load_cached_raw_bytes(reader, Aid::new(aid))
            else {
                return Ok(None);
            };
            let refs = extract_raw_reference_mids(&raw);
            if refs.len() >= skip {
                Ok(Some(refs[refs.len() - skip].clone()))
            } else {
                Ok(None)
            }
        })
    })
    .await
    .map_err(|e| format!("raw ref lookup task failed: {e}"))?
    .map_err(|(_, m)| m)
}

/// Handle `article.refer` (non-blocking ancestor, `References`,
/// thread, and `Message-ID` referral with `< 1 ms` local fast path
/// and singleflight background NNTP jobs).
pub(crate) async fn handle_article_refer(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: ArticleReferParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid article.refer params: {err}"),
                );
            }
        };

    if params.mode == ArticleReferModeWire::Parent
        && params.depth == 0
    {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "parent refer depth must be non-zero".to_owned(),
        );
    }

    let group_id = if let Some(vid) = params.view {
        match state.views.view_group_and_ephemeral(vid, session) {
            Some((gid, _)) => Some(gid),
            None => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StaleView,
                    format!("view {vid} is closed or invalid"),
                );
            }
        }
    } else {
        params.group.map(GroupId::new)
    };

    let now = now_unix_secs();
    let db_path = state.meta_db_file.clone();
    let default_cache = state.cache_pack_dir.clone();
    let readers = Arc::clone(&state.readers);
    let plan_params = params.clone();

    let plan_res = tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db_path, |reader| {
            plan_refer_local(
                reader,
                &default_cache,
                &plan_params,
                group_id,
                now,
            )
        })
    })
    .await;

    let plan = match plan_res {
        Ok(Ok(p)) => p,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("refer planning failed: {err}"),
            );
        }
    };

    if !plan.needs_remote {
        let snap = apply_referred_to_view(
            state,
            params.view,
            session,
            &plan.aids,
            false,
        )
        .await;
        let result = ArticleReferResult {
            done: true,
            job: None,
            view: params.view,
            snap,
            aids: plan.aids,
            target_aid: plan.target_aid,
            root: plan.root,
            referred: 0,
            marked_absent: 0,
            skipped_cooldown: plan.skipped_cooldown,
            truncated: plan.truncated,
            remote_absent: plan.remote_absent,
        };
        return response_frame(id, &result, Vec::new());
    }

    let Some(server) = plan.server else {
        return error_frame(
            Some(id),
            RpcErrorCode::NotFound,
            "no NNTP server configured for article referral"
                .to_owned(),
        );
    };
    if server.db_state == SERVER_STATE_DISABLED
        || state
            .is_server_network_blocked(server.sid, server.db_state)
    {
        return error_frame(
            Some(id),
            RpcErrorCode::BodyUnavailable,
            format!("server '{}' is denied or offline", server.name),
        );
    }

    if let Err(err) = state
        .nntp
        .resolve_nntp_server(&server.name, Some(&server.config))
    {
        return error_frame(
            Some(id),
            map_sync_err_code(&err),
            format!("refer server config error: {err}"),
        );
    }

    let scope = format!(
        "{:?}:{}:{}:{}:{}:{}:{}",
        params.mode,
        params.aid.unwrap_or(0),
        params.mid.as_deref().map(normalize_mid).unwrap_or(""),
        params.depth,
        params.limit,
        params.server_wide,
        params.view.unwrap_or(0),
    );
    let sid = server.sid;
    let st = Arc::clone(state);
    let sess_owned = session.to_owned();
    let mode = params.mode;
    let view_id = params.view;
    let cache_dir = plan.cache_dir;
    let events = Arc::clone(&state.events);

    let job_id = state.jobs.submit_singleflight(
        sid,
        ServerJobKind::ArticleRefer,
        Some(scope),
        events,
        move |jid| async move {
            let outcome = run_remote_refer_job(
                Arc::clone(&st),
                params,
                group_id,
                server,
                cache_dir,
            )
            .await;
            match outcome {
                Ok(out) => {
                    let snap = apply_referred_to_view(
                        &st,
                        view_id,
                        &sess_owned,
                        &out.aids,
                        out.referred > 0,
                    )
                    .await;
                    let count = out.referred as u64;
                    st.events.emit_article_referred(
                        ArticleReferredEvent {
                            job: Some(jid),
                            view: view_id,
                            snap,
                            mode,
                            aids: out.aids,
                            target_aid: out.target_aid,
                            root: out.root,
                            referred: out.referred,
                            marked_absent: out.marked_absent,
                            skipped_cooldown: out.skipped_cooldown,
                            truncated: out.truncated,
                            remote_absent: out.remote_absent,
                            error: None,
                        },
                    );
                    Ok(Some(count))
                }
                Err(err) => {
                    warn!(
                        job = jid,
                        error = %err,
                        "article.refer background job failed"
                    );
                    st.events.emit_article_referred(
                        ArticleReferredEvent {
                            job: Some(jid),
                            view: view_id,
                            snap: None,
                            mode,
                            aids: Vec::new(),
                            target_aid: None,
                            root: None,
                            referred: 0,
                            marked_absent: 0,
                            skipped_cooldown: 0,
                            truncated: false,
                            remote_absent: false,
                            error: Some(err.clone()),
                        },
                    );
                    Err(err)
                }
            }
        },
    );

    let result = ArticleReferResult {
        done: false,
        job: Some(job_id),
        view: view_id,
        snap: None,
        aids: plan.aids,
        target_aid: plan.target_aid,
        root: plan.root,
        referred: 0,
        marked_absent: 0,
        skipped_cooldown: plan.skipped_cooldown,
        truncated: plan.truncated,
        remote_absent: false,
    };
    response_frame(id, &result, Vec::new())
}
