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

//! Insert-old, insert-new, persistent, and index-search limit ops.

use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};

use nnus_core::Aid;
use nnus_index::{AidFilter, SearchMode};
use nnus_proto::{
    RawFrame, RpcErrorCode, ViewLimitOpWire, ViewLimitPushParams,
    ViewLimitResult,
};
use nnus_thread::{HeaderSlab, SnapshotSpec, ThreadSnapshot};
use serde_json::json;

use super::limit::{format_limit_label, unchanged_limit_result};
use super::open::submit_single_group_sync;
use super::{
    LimitFrame, ViewEntry, lock_entry, visible_from_uncollapsed,
};
use crate::errors::{
    error_frame, error_frame_with_data, map_store_err, response_frame,
};
use crate::search::evaluate_within_view_blocking;
use crate::state::DaemonState;

/// Handle `view.limit.push` with `op = "insert-old"` (`/ o`): load
/// older articles from SQLite into the active Summary snapshot.
pub(super) async fn handle_limit_insert_old(
    id: u64,
    params: &ViewLimitPushParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let (
        gid,
        mode,
        sort,
        active_sort,
        filter,
        referred,
        base_snap,
        cur_uncollapsed,
        vis_snap,
        cur_ver,
        is_limited,
        depth,
        top_label,
        proc_count,
    ) = {
        let g = lock_entry(entry_arc);
        let Some(vis) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (
            g.group_id,
            g.mode,
            g.default_sort,
            g.active_sort.clone(),
            g.filter,
            g.referred_aids.clone(),
            Arc::clone(&g.base_snap),
            Arc::clone(&g.uncollapsed_snap),
            vis,
            g.ring.current_version(),
            !g.limit_stack.is_empty(),
            g.limit_stack.len(),
            g.limit_stack
                .last()
                .map(|f| f.label.clone())
                .unwrap_or_default(),
            g.process.len(),
        )
    };

    let count = params.count;
    let all = params.all;
    let max_auto = params.max_auto;
    let prev_total = vis_snap.len();
    let cur_snap_bg = Arc::clone(&cur_uncollapsed);
    let store = state.store.clone();

    struct OldBuilt {
        added: usize,
        added_aids: Vec<u32>,
        new_base: ThreadSnapshot,
        new_slab: HeaderSlab,
        new_cur: Option<ThreadSnapshot>,
    }

    enum OldOutcome {
        NoneAvailable,
        PromptNeeded(usize),
        Built(Box<OldBuilt>),
    }

    let task = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            let present: HashSet<u32> = base_snap
                .entries()
                .iter()
                .filter(|e| e.artnum > 0)
                .map(|e| e.aid)
                .collect();
            let absent = reader
                .group_absent_aids_desc(
                    gid,
                    base_snap.epoch,
                    &present,
                )
                .map_err(map_store_err)?;
            let available = absent.len();
            if available == 0 {
                return Ok(OldOutcome::NoneAvailable);
            }
            if count.is_none()
                && !all
                && max_auto.is_some_and(|lim| available > lim)
            {
                return Ok(OldOutcome::PromptNeeded(available));
            }
            let chosen: Vec<u32> = if all || count.is_none() {
                absent
            } else {
                absent.into_iter().take(count.unwrap_or(0)).collect()
            };
            if chosen.is_empty() {
                return Ok(OldOutcome::NoneAvailable);
            }
            let mut next_extras = referred;
            for &a in &chosen {
                next_extras.insert(a);
            }
            let next_ver = cur_ver.saturating_add(1);
            let empty_c: HashSet<u32> = HashSet::new();
            let (mut new_base, new_slab) =
                ThreadSnapshot::build_with_headers(
                    reader,
                    &SnapshotSpec {
                        group_id: gid,
                        snap: next_ver,
                        mode,
                        sort,
                        collapsed_roots: &empty_c,
                        filter,
                        extra_aids: &next_extras,
                    },
                )
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("insert-old rebuild failed: {e}"),
                    )
                })?;
            if let Some(ref sspec) = active_sort {
                new_base = new_base
                    .resort(
                        next_ver,
                        sspec,
                        Some(&new_slab),
                        reader,
                        None,
                    )
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?
                    .snapshot;
            }
            let new_cur = if is_limited {
                let chosen_set: HashSet<u32> =
                    chosen.iter().copied().collect();
                let mask: Vec<bool> = new_base
                    .entries()
                    .iter()
                    .map(|e| {
                        cur_snap_bg
                            .index_of(Aid::new(i64::from(e.aid)))
                            .is_some()
                            || chosen_set.contains(&e.aid)
                    })
                    .collect();
                Some(
                    new_base.derive_subset(next_ver, &mask, &empty_c),
                )
            } else {
                None
            };
            Ok(OldOutcome::Built(Box::new(OldBuilt {
                added: chosen.len(),
                added_aids: chosen,
                new_base,
                new_slab,
                new_cur,
            })))
        })
    })
    .await;

    match task {
        Ok(Ok(OldOutcome::NoneAvailable)) => {
            let res = unchanged_limit_result(
                &vis_snap, cur_ver, depth, top_label, proc_count,
            );
            response_frame(id, &res, Vec::new())
        }
        Ok(Ok(OldOutcome::PromptNeeded(avail))) => {
            let mut res = unchanged_limit_result(
                &vis_snap, cur_ver, depth, top_label, proc_count,
            );
            res.prompt_needed = true;
            res.available = avail;
            response_frame(id, &res, Vec::new())
        }
        Ok(Ok(OldOutcome::Built(built))) => {
            let OldBuilt {
                added,
                added_aids,
                mut new_base,
                new_slab,
                new_cur,
            } = *built;
            let mut g = lock_entry(entry_arc);
            if g.ring.current_arc().is_none() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StaleView,
                    format!(
                        "view {} has no active snapshot",
                        params.view
                    ),
                );
            }
            for a in added_aids {
                g.referred_aids.insert(a);
            }
            let ver = g.ring.current_version().saturating_add(1);
            new_base.snap = ver;
            let base_arc = Arc::new(new_base);
            let uncollapsed_arc = match new_cur {
                Some(mut c) => {
                    c.snap = ver;
                    Arc::new(c)
                }
                None => Arc::clone(&base_arc),
            };
            let prev_uncollapsed = Arc::clone(&g.uncollapsed_snap);
            let sgen = g.sort_gen;
            let label = format!("/o +{added}");
            g.limit_stack.push(LimitFrame {
                prev_uncollapsed,
                sort_gen: sgen,
                label: label.clone(),
            });
            g.base_snap = base_arc;
            g.base_sort_gen = sgen;
            g.uncollapsed_snap = Arc::clone(&uncollapsed_arc);
            g.header_slab = Some(Arc::new(new_slab));
            g.crossposts = None;
            let visible = visible_from_uncollapsed(
                &uncollapsed_arc,
                ver,
                g.mode,
                &g.collapsed_aids,
            );
            let new_total = visible.len();
            let unread = visible.unread_count();
            let unseen = visible.unseen_count();
            g.ring.push_with_uncollapsed(
                ver,
                visible,
                uncollapsed_arc,
            );
            let res = ViewLimitResult {
                snap: ver,
                total: new_total,
                unread,
                unseen,
                removed: prev_total as i64 - new_total as i64,
                depth: g.limit_stack.len(),
                label,
                unknown: 0,
                process_count: g.process.len(),
                prompt_needed: false,
                available: added,
                changed: true,
                job: None,
                partial: false,
                unindexed: 0,
            };
            response_frame(id, &res, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("insert-old task failed: {err}"),
        ),
    }
}

/// Handle `view.limit.push` with `op = "insert-new"` (`/ N`): adopt
/// newly synced articles into the active Summary snapshot.
pub(super) async fn handle_limit_insert_new(
    id: u64,
    params: &ViewLimitPushParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let (
        gid,
        mode,
        sort,
        active_sort,
        filter,
        referred,
        old_base,
        cur_uncollapsed,
        vis_prev_total,
        cur_ver,
        is_limited,
        pending_pair,
    ) = {
        let mut g = lock_entry(entry_arc);
        let Some(vis) = g.ring.current_snapshot() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (
            g.group_id,
            g.mode,
            g.default_sort,
            g.active_sort.clone(),
            g.filter,
            g.referred_aids.clone(),
            Arc::clone(&g.base_snap),
            Arc::clone(&g.uncollapsed_snap),
            vis.len(),
            g.ring.current_version(),
            !g.limit_stack.is_empty(),
            g.pending_base.take(),
        )
    };

    let prev_total = vis_prev_total;
    let store = state.store.clone();
    let next_ver = cur_ver.saturating_add(1);

    // Check already-built `pending_base` or fresh local SQLite state.
    let rebuilt = if let Some((pb, ps)) = pending_pair {
        Ok(Ok((pb, ps, None)))
    } else {
        tokio::task::spawn_blocking(move || {
            store.with_reader(|reader| {
                let target = reader
                    .group_view_meta(gid)
                    .map_err(map_store_err)?;
                let empty_c = HashSet::new();
                let (mut nb, ns) =
                    ThreadSnapshot::build_with_headers(
                        reader,
                        &SnapshotSpec {
                            group_id: gid,
                            snap: next_ver,
                            mode,
                            sort,
                            collapsed_roots: &empty_c,
                            filter,
                            extra_aids: &referred,
                        },
                    )
                    .map_err(|e| {
                        (
                            RpcErrorCode::StoreError,
                            format!("insert-new rebuild failed: {e}"),
                        )
                    })?;
                if let Some(ref sspec) = active_sort {
                    nb = nb
                        .resort(
                            next_ver,
                            sspec,
                            Some(&ns),
                            reader,
                            None,
                        )
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?
                        .snapshot;
                }
                Ok((Arc::new(nb), Some(Arc::new(ns)), target))
            })
        })
        .await
    };

    let (new_base, new_slab, target_meta) = match rebuilt {
        Ok(Ok(triple)) => triple,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("insert-new task failed: {err}"),
            );
        }
    };

    let new_aids: HashSet<u32> = new_base
        .entries()
        .iter()
        .filter(|e| {
            old_base.index_of(Aid::new(i64::from(e.aid))).is_none()
        })
        .map(|e| e.aid)
        .collect();

    if !new_aids.is_empty() {
        let added = new_aids.len();
        let uncollapsed_arc = if is_limited {
            let mask: Vec<bool> = new_base
                .entries()
                .iter()
                .map(|e| {
                    cur_uncollapsed
                        .index_of(Aid::new(i64::from(e.aid)))
                        .is_some()
                        || new_aids.contains(&e.aid)
                })
                .collect();
            Arc::new(new_base.derive_subset(
                next_ver,
                &mask,
                &HashSet::new(),
            ))
        } else {
            Arc::clone(&new_base)
        };
        let mut g = lock_entry(entry_arc);
        if g.ring.current_arc().is_none() {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        }
        let ver = g.ring.current_version().saturating_add(1);
        let prev_uncollapsed = Arc::clone(&g.uncollapsed_snap);
        let sgen = g.sort_gen;
        let label = format!("/N +{added}");
        g.limit_stack.push(LimitFrame {
            prev_uncollapsed,
            sort_gen: sgen,
            label: label.clone(),
        });
        g.base_snap = new_base;
        g.base_sort_gen = sgen;
        g.uncollapsed_snap = Arc::clone(&uncollapsed_arc);
        g.crossposts = None;
        if new_slab.is_some() {
            g.header_slab = new_slab;
        }
        let visible = visible_from_uncollapsed(
            &uncollapsed_arc,
            ver,
            g.mode,
            &g.collapsed_aids,
        );
        let new_total = visible.len();
        let unread = visible.unread_count();
        let unseen = visible.unseen_count();
        g.ring.push_with_uncollapsed(ver, visible, uncollapsed_arc);
        let res = ViewLimitResult {
            snap: ver,
            total: new_total,
            unread,
            unseen,
            removed: prev_total as i64 - new_total as i64,
            depth: g.limit_stack.len(),
            label,
            unknown: 0,
            process_count: g.process.len(),
            prompt_needed: false,
            available: added,
            changed: true,
            job: None,
            partial: false,
            unindexed: 0,
        };
        return response_frame(id, &res, Vec::new());
    }

    // No new local articles yet: optionally dispatch a non-blocking
    // remote sync job so Emacs never blocks on slow NNTP servers.
    let job = if params.sync_remote
        && let Some(ref meta) = target_meta
        && matches!(
            meta.server_kind.as_str(),
            "nntp" | "imap" | "maildir" | "feed"
        )
        && (meta.server_kind == "feed"
            || !state.is_server_blocked_for_kind(
                meta.server_id.get(),
                &meta.server_kind,
                meta.server_state,
            )) {
        submit_single_group_sync(state, meta)
    } else {
        None
    };

    let g = lock_entry(entry_arc);
    let Some(cur) = g.ring.current_snapshot() else {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} has no active snapshot", params.view),
        );
    };
    let mut res = unchanged_limit_result(
        cur,
        g.ring.current_version(),
        g.limit_stack.len(),
        g.limit_stack
            .last()
            .map(|f| f.label.clone())
            .unwrap_or_default(),
        g.process.len(),
    );
    res.job = job;
    response_frame(id, &res, Vec::new())
}

/// Handle `view.limit.push` with `op = "persistent"` (`/ *`) or
/// `op = "include-persistent"` (`Y c`).
pub(super) async fn handle_limit_persistent(
    id: u64,
    params: &ViewLimitPushParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<DaemonState>,
    widen_only: bool,
) -> RawFrame {
    let (
        gid,
        mode,
        sort,
        active_sort,
        filter,
        referred,
        cur_ver,
        cur_snap_bg,
        base_snap,
    ) = {
        let g = lock_entry(entry_arc);
        let Some(cur_un) = Some(Arc::clone(&g.uncollapsed_snap))
        else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (
            g.group_id,
            g.mode,
            g.default_sort,
            g.active_sort.clone(),
            g.filter,
            g.referred_aids.clone(),
            g.ring.current_version(),
            cur_un,
            Arc::clone(&g.base_snap),
        )
    };

    let store = state.store.clone();

    struct PersistBuilt {
        added_aids: Vec<u32>,
        new_base: Option<ThreadSnapshot>,
        new_slab: Option<HeaderSlab>,
        next_uncollapsed: ThreadSnapshot,
    }

    let task = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            let pers_aids = reader
                .group_persistent_aids(gid)
                .map_err(map_store_err)?;
            if pers_aids.is_empty() {
                return Err((
                    RpcErrorCode::NotFound,
                    "No persistent articles for this group"
                        .to_owned(),
                ));
            }
            let pers_set: HashSet<u32> =
                pers_aids.iter().copied().collect();
            let missing_from_base: Vec<u32> = pers_aids
                .iter()
                .copied()
                .filter(|&a| {
                    base_snap
                        .index_of(Aid::new(i64::from(a)))
                        .is_none()
                })
                .collect();

            let next_ver = cur_ver.saturating_add(1);
            let empty_c: HashSet<u32> = HashSet::new();

            let (new_base_opt, new_slab_opt, work_base) =
                if !missing_from_base.is_empty() {
                    let mut next_extras = referred;
                    for &a in &missing_from_base {
                        next_extras.insert(a);
                    }
                    let (mut nb, ns) =
                        ThreadSnapshot::build_with_headers(
                            reader,
                            &SnapshotSpec {
                                group_id: gid,
                                snap: next_ver,
                                mode,
                                sort,
                                collapsed_roots: &empty_c,
                                filter,
                                extra_aids: &next_extras,
                            },
                        )
                        .map_err(|e| {
                            (
                                RpcErrorCode::StoreError,
                                format!("persistent rebuild: {e}"),
                            )
                        })?;
                    if let Some(ref sspec) = active_sort {
                        nb = nb
                            .resort(
                                next_ver,
                                sspec,
                                Some(&ns),
                                reader,
                                None,
                            )
                            .map_err(|e| {
                                (
                                    RpcErrorCode::StoreError,
                                    e.to_string(),
                                )
                            })?
                            .snapshot;
                    }
                    let base_arc = Arc::new(nb);
                    (Some((*base_arc).clone()), Some(ns), base_arc)
                } else {
                    (None, None, base_snap)
                };

            let mask: Vec<bool> = work_base
                .entries()
                .iter()
                .map(|e| {
                    if widen_only {
                        cur_snap_bg
                            .index_of(Aid::new(i64::from(e.aid)))
                            .is_some()
                            || pers_set.contains(&e.aid)
                    } else {
                        pers_set.contains(&e.aid)
                    }
                })
                .collect();
            let next_uncollapsed =
                work_base.derive_subset(next_ver, &mask, &empty_c);
            Ok(PersistBuilt {
                added_aids: missing_from_base,
                new_base: new_base_opt,
                new_slab: new_slab_opt,
                next_uncollapsed,
            })
        })
    })
    .await;

    let built = match task {
        Ok(Ok(b)) => b,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("persistent limit task failed: {err}"),
            );
        }
    };

    let mut g = lock_entry(entry_arc);
    if g.ring.current_arc().is_none() {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} has no active snapshot", params.view),
        );
    }
    for a in built.added_aids {
        g.referred_aids.insert(a);
    }
    let ver = g.ring.current_version().saturating_add(1);
    if let Some(mut nb) = built.new_base {
        nb.snap = ver;
        g.base_snap = Arc::new(nb);
    }
    if let Some(ns) = built.new_slab {
        g.header_slab = Some(Arc::new(ns));
    }
    let mut next_un = built.next_uncollapsed;
    next_un.snap = ver;
    let next_un_arc = Arc::new(next_un);
    let visible = visible_from_uncollapsed(
        &next_un_arc,
        ver,
        g.mode,
        &g.collapsed_aids,
    );
    let total = visible.len();
    let unread = visible.unread_count();
    let unseen = visible.unseen_count();
    let label = if widen_only {
        "Yc".to_owned()
    } else {
        "/*".to_owned()
    };
    let prev_uncollapsed = Arc::clone(&g.uncollapsed_snap);
    let sgen = g.sort_gen;
    g.limit_stack.push(LimitFrame {
        prev_uncollapsed,
        sort_gen: sgen,
        label: label.clone(),
    });
    g.uncollapsed_snap = Arc::clone(&next_un_arc);
    g.ring.push_with_uncollapsed(ver, visible, next_un_arc);

    let res = ViewLimitResult {
        snap: ver,
        total,
        unread,
        unseen,
        depth: g.limit_stack.len(),
        label,
        unknown: 0,
        process_count: g.process.len(),
        prompt_needed: false,
        available: 0,
        changed: true,
        removed: 0,
        job: None,
        partial: false,
        unindexed: 0,
    };
    response_frame(id, &res, Vec::new())
}

/// Handle `view.limit.push` with `op = "body"` (`/ b`) or
/// `op = "headers"` (`/ h`) using the Tantivy index, returning
/// `partial` and `unindexed` counts when articles lack the required
/// index tier.
pub(super) async fn handle_limit_index_search(
    id: u64,
    params: &ViewLimitPushParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let (
        cur_snap,
        cur_ver,
        vis_prev_total,
        depth,
        top_label,
        proc_count,
    ) = {
        let g = lock_entry(entry_arc);
        let Some(vis) = g.ring.current_snapshot() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (
            Arc::clone(&g.uncollapsed_snap),
            g.ring.current_version(),
            vis.len(),
            g.limit_stack.len(),
            g.limit_stack
                .last()
                .map(|f| f.label.clone())
                .unwrap_or_default(),
            g.process.len(),
        )
    };

    let pat = params.pattern.as_deref().unwrap_or("").trim();
    if pat.is_empty() {
        let res = unchanged_limit_result(
            &cur_snap, cur_ver, depth, top_label, proc_count,
        );
        return response_frame(id, &res, Vec::new());
    }

    let mut within = AidFilter::new();
    for e in cur_snap.entries() {
        if e.artnum > 0 {
            within.insert(e.aid);
        }
    }
    let search_mode = match params.op {
        ViewLimitOpWire::Body => SearchMode::BodyOnly,
        _ => SearchMode::HeadersOnly,
    };
    let st = Arc::clone(state);
    let q_str = pat.to_owned();
    let eval = tokio::task::spawn_blocking(move || {
        evaluate_within_view_blocking(
            &st,
            &q_str,
            search_mode,
            within,
        )
    })
    .await;

    let outcome = match eval {
        Ok(Ok(o)) => o,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("index limit evaluation failed: {err}"),
            );
        }
    };

    let matched_set: HashSet<u32> =
        outcome.aids.into_iter().collect();
    if !params.exclude && matched_set.is_empty() {
        return error_frame_with_data(
            Some(id),
            RpcErrorCode::NotFound,
            format!("Found no matches for \"{pat}\""),
            Some(json!({
                "partial": outcome.partial,
                "unindexed": outcome.unindexed,
            })),
        );
    }

    let mask: Vec<bool> = cur_snap
        .entries()
        .iter()
        .map(|e| {
            let hit = matched_set.contains(&e.aid);
            if params.exclude { !hit } else { hit }
        })
        .collect();
    let label = format_limit_label(params);
    let empty_c: HashSet<u32> = HashSet::new();

    let mut g = lock_entry(entry_arc);
    if g.ring.current_arc().is_none() {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} has no active snapshot", params.view),
        );
    }
    let ver = g.ring.current_version().saturating_add(1);
    let next = cur_snap.derive_subset(ver, &mask, &empty_c);
    let prev_uncollapsed = Arc::clone(&g.uncollapsed_snap);
    let next_un = Arc::new(next);
    let visible = visible_from_uncollapsed(
        &next_un,
        ver,
        g.mode,
        &g.collapsed_aids,
    );
    let new_total = visible.len();
    let unread = visible.unread_count();
    let unseen = visible.unseen_count();
    let sgen = g.sort_gen;
    g.limit_stack.push(LimitFrame {
        prev_uncollapsed,
        sort_gen: sgen,
        label: label.clone(),
    });
    g.uncollapsed_snap = Arc::clone(&next_un);
    g.ring.push_with_uncollapsed(ver, visible, next_un);

    let res = ViewLimitResult {
        snap: ver,
        total: new_total,
        unread,
        unseen,
        removed: vis_prev_total as i64 - new_total as i64,
        depth: g.limit_stack.len(),
        label,
        unknown: 0,
        process_count: g.process.len(),
        prompt_needed: false,
        available: 0,
        changed: true,
        job: None,
        partial: outcome.partial,
        unindexed: outcome.unindexed,
    };
    response_frame(id, &res, Vec::new())
}
