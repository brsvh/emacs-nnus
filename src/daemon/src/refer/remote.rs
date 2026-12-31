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

//! Asynchronous remote NNTP referral jobs and bounded ancestor waves.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nnus_core::{Aid, GroupId, now_unix_secs};
use nnus_proto::{
    ArticleReferModeWire, ArticleReferParams, RpcErrorCode,
};
use nnus_store::{
    ArticleState, ReferArticleInfo, ReferServerRow, mid_hash,
    normalize_mid,
};
use nnus_sync::{
    BackendServerRef, MAX_REFER_DEPTH, extract_raw_reference_mids,
    persist_referred_articles_batch,
};

use super::plan::{
    collect_ancestor_chain, collect_references_candidates,
    collect_thread_readable_aids,
};
use super::{
    MAX_THREAD_REFER_LIMIT, is_in_cooldown, map_store_rpc,
    needs_refer_fetch,
};
use crate::article::load_cached_raw_bytes;
use crate::state::DaemonState;

async fn ensure_sparse_aids_for_mids(
    state: &Arc<DaemonState>,
    mids: Vec<String>,
) -> Result<Vec<(Aid, String)>, String> {
    if mids.is_empty() {
        return Ok(Vec::new());
    }
    let _restore_guard = state.restore_lock.lock().await;
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || -> Result<_, String> {
        let writer = store.writer().map_err(|(_, msg)| msg)?;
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
    state: &Arc<DaemonState>,
    found: Vec<(Aid, String, Vec<u8>)>,
    absent: Vec<Aid>,
    cache_dir: PathBuf,
    now: i64,
) -> Result<(usize, usize, usize), String> {
    if found.is_empty() && absent.is_empty() {
        return Ok((0, 0, 0));
    }
    let _restore_guard = state.restore_lock.lock().await;
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || -> Result<_, String> {
        let writer = store.writer().map_err(|(_, msg)| msg)?;
        persist_referred_articles_batch(
            &writer, found, absent, &cache_dir, None, now,
        )
        .map_err(|e| format!("refer persist failed: {e}"))
    })
    .await
    .map_err(|e| format!("refer persist task failed: {e}"))?
}

async fn fetch_and_persist_mids(
    state: &Arc<DaemonState>,
    server: &ReferServerRow,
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
    let backend = state
        .backends
        .get_by_kind_str("nntp")
        .ok_or_else(|| "NNTP backend unavailable".to_owned())?;
    let sref = BackendServerRef {
        server_name: &server.name,
        stored_config_json: Some(&server.config),
    };
    let results = backend
        .fetch_mids(sref, &mids)
        .await
        .map_err(|e| format!("NNTP refer failed: {e}"))?
        .results;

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

/// Summary emitted by a background remote article-referral job.
#[derive(Debug, Default)]
pub(super) struct JobReferOutcome {
    pub(super) aids: Vec<i64>,
    pub(super) target_aid: Option<i64>,
    pub(super) root: Option<i64>,
    pub(super) referred: usize,
    pub(super) marked_absent: usize,
    pub(super) skipped_cooldown: usize,
    pub(super) truncated: bool,
    pub(super) remote_absent: bool,
}

/// Execute a singleflight remote read-only `ARTICLE <Message-ID>`
/// referral job, commit stitched rows through `StoreWriter`, inject
/// hits into live Summary views, and emit `article.referred`.
pub(super) async fn run_remote_refer_job(
    state: Arc<DaemonState>,
    params: ArticleReferParams,
    group_id: Option<GroupId>,
    server: ReferServerRow,
    cache_dir: PathBuf,
) -> Result<JobReferOutcome, String> {
    let _ = state
        .nntp()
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
                &server,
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
            let start_aid = params
                .article_id
                .ok_or_else(|| "missing aid".to_owned())?;
            if params.depth < 0 {
                let skip = (params.depth.unsigned_abs() as usize)
                    .clamp(1, MAX_REFER_DEPTH);
                run_parent_negative_job(
                    &state, &server, start_aid, skip, &cache_dir,
                    now, &mut out,
                )
                .await?;
            } else {
                let hops = (params.depth.unsigned_abs() as usize)
                    .clamp(1, MAX_REFER_DEPTH);
                run_parent_positive_job(
                    &state, &server, start_aid, hops, &cache_dir,
                    now, &mut out,
                )
                .await?;
            }
        }

        ArticleReferModeWire::References => {
            let start_aid = params
                .article_id
                .ok_or_else(|| "missing aid".to_owned())?;
            run_references_job(
                &state, &server, start_aid, &cache_dir, now, &mut out,
            )
            .await?;
        }

        ArticleReferModeWire::Thread => {
            let start_aid = params
                .article_id
                .ok_or_else(|| "missing aid".to_owned())?;
            let limit = params.limit.clamp(1, MAX_THREAD_REFER_LIMIT);
            run_thread_job(
                &state,
                &server,
                &ThreadReferScope {
                    start_aid,
                    group_id,
                    server_id: Some(server.sid),
                    server_wide: params.server_wide,
                    limit,
                    cache_dir: &cache_dir,
                    now,
                },
                &mut out,
            )
            .await?;
        }
    }

    Ok(out)
}

async fn run_parent_positive_job(
    state: &Arc<DaemonState>,
    server: &ReferServerRow,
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
            server,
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
    state: &Arc<DaemonState>,
    server: &ReferServerRow,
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
            server,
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
                server,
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
            server,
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
    state: &Arc<DaemonState>,
    server: &ReferServerRow,
    start_aid: i64,
    cache_dir: &Path,
    now: i64,
    out: &mut JobReferOutcome,
) -> Result<(), String> {
    let mut attempted_mids: HashSet<String> = HashSet::new();

    let (known, missing_mids, root_opt) = {
        let store = state.store.clone();
        tokio::task::spawn_blocking(move || {
            store.with_reader(|reader| {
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
            state, server, targets, cache_dir, now,
        )
        .await?;
        out.referred += n_ref;
        out.marked_absent += n_abs;
    }

    let (final_known, final_root) = {
        let store = state.store.clone();
        tokio::task::spawn_blocking(move || {
            store.with_reader(|reader| {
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

struct ThreadReferScope<'a> {
    start_aid: i64,
    group_id: Option<GroupId>,
    server_id: Option<i64>,
    server_wide: bool,
    limit: usize,
    cache_dir: &'a Path,
    now: i64,
}

async fn run_thread_job(
    state: &Arc<DaemonState>,
    server: &ReferServerRow,
    scope: &ThreadReferScope<'_>,
    out: &mut JobReferOutcome,
) -> Result<(), String> {
    let start_aid = scope.start_aid;
    let group_id = scope.group_id;
    let server_id = scope.server_id;
    let server_wide = scope.server_wide;
    let limit = scope.limit;
    let mut attempted: HashSet<i64> = HashSet::new();

    for _round in 0..MAX_REFER_DEPTH {
        let remaining = limit.saturating_sub(out.referred);
        if remaining == 0 {
            out.truncated = true;
            break;
        }
        let chain = {
            let store = state.store.clone();
            tokio::task::spawn_blocking(move || {
                store.with_reader(|reader| {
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
            if is_in_cooldown(cand.xflags, cand.checked_at, scope.now)
            {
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
            state,
            server,
            wave,
            scope.cache_dir,
            scope.now,
        )
        .await?;
        out.referred += n_ref;
        out.marked_absent += n_abs;
    }

    let mut root_id = start_aid;
    for _round in 0..MAX_REFER_DEPTH {
        let remaining = limit.saturating_sub(out.referred);
        let (r_id, candidates) = {
            let store = state.store.clone();
            tokio::task::spawn_blocking(move || {
                store.with_reader(|reader| {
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
            if is_in_cooldown(cand.xflags, cand.checked_at, scope.now)
            {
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
            state,
            server,
            wave,
            scope.cache_dir,
            scope.now,
        )
        .await?;
        out.referred += n_ref;
        out.marked_absent += n_abs;
    }

    let (aids, trunc_read) = {
        let store = state.store.clone();
        tokio::task::spawn_blocking(move || {
            store.with_reader(|reader| {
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
    state: &Arc<DaemonState>,
    aid: i64,
) -> Result<Option<ReferArticleInfo>, String> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        store.with_reader(|r| {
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
    state: &Arc<DaemonState>,
    norm_mid: &str,
) -> Result<Option<ReferArticleInfo>, String> {
    let store = state.store.clone();
    let m = norm_mid.to_owned();
    tokio::task::spawn_blocking(move || {
        store.with_reader(|r| {
            r.refer_article_by_mid(&m)
                .map_err(|e| map_store_rpc("mid lookup failed", e))
        })
    })
    .await
    .map_err(|e| format!("article mid lookup task failed: {e}"))?
    .map_err(|(_, m)| m)
}

async fn read_ancestor_chain_async(
    state: &Arc<DaemonState>,
    start_aid: i64,
    max_hops: usize,
) -> Result<Vec<ReferArticleInfo>, String> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        store.with_reader(|r| {
            collect_ancestor_chain(r, start_aid, max_hops)
        })
    })
    .await
    .map_err(|e| format!("ancestor lookup task failed: {e}"))?
    .map_err(|(_, m)| m)
}

async fn read_last_raw_ref_async(
    state: &Arc<DaemonState>,
    aid: i64,
    self_mid: &str,
) -> Result<Option<String>, String> {
    let store = state.store.clone();
    let sm = self_mid.to_owned();
    tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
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
    state: &Arc<DaemonState>,
    aid: i64,
    skip: usize,
) -> Result<Option<String>, String> {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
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
