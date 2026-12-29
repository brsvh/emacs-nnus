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

//! Local SQLite planning for `article.refer` queries.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use nnus_core::{Aid, GroupId};
use nnus_proto::{
    ArticleReferModeWire, ArticleReferParams, RpcErrorCode,
};
use nnus_store::{
    ReferArticleInfo, ReferServerRow, StoreReader, normalize_mid,
};
use nnus_sync::{MAX_REFER_DEPTH, extract_raw_reference_mids};
use nnus_thread::decode_refs_hashes;

use super::{
    LocalPlan, MAX_THREAD_REFER_LIMIT, is_in_cooldown, map_store_rpc,
    needs_refer_fetch,
};
use crate::article::load_cached_raw_bytes;

/// Walk up `article.parent` links from `start_aid` for at most
/// `max_hops`, collecting local and `Sparse` ancestor rows.
pub(super) fn collect_ancestor_chain(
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

/// Parse `References`/`In-Reply-To` tokens for `start` and split
/// them into locally known rows versus missing `Message-ID`s.
pub(super) fn collect_references_candidates(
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

/// Collect locally readable article IDs belonging to the thread
/// rooted at `root_id` (optionally scoped to `group_id`).
pub(super) fn collect_thread_readable_aids(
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

/// Plan an `article.refer` request locally on `spawn_blocking`,
/// separating immediate hits, 430 cooldowns, and remote fetch needs.
pub(super) fn plan_refer_local(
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
        .resolve_server_for_kind(
            "nntp",
            group_id,
            params.article_id.map(Aid::new),
            params.mode == ArticleReferModeWire::Mid,
        )
        .map_err(|e| map_store_rpc("server lookup failed", e))?;

    match params.mode {
        ArticleReferModeWire::Parent => {
            let start_aid = params.article_id.ok_or_else(|| {
                (
                    RpcErrorCode::InvalidParams,
                    "parent refer requires article_id".to_owned(),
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
            let start_aid = params.article_id.ok_or_else(|| {
                (
                    RpcErrorCode::InvalidParams,
                    "references refer requires article_id".to_owned(),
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
            let start_aid = params.article_id.ok_or_else(|| {
                (
                    RpcErrorCode::InvalidParams,
                    "thread refer requires article_id".to_owned(),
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
