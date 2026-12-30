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

//! `view.thread` navigation, folding, and threading-toggle handlers.

use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};

use nnus_core::Aid;
use nnus_proto::{
    RawFrame, RpcErrorCode, ViewThreadOpWire, ViewThreadParams,
    ViewThreadResult,
};
use nnus_thread::{
    SearchSnapshotSpec, SnapshotSpec, ThreadSnapshot, ViewMode,
    thread_step_down, thread_step_sibling, thread_step_up,
    thread_top_index,
};

use super::thread_edit::{
    handle_view_thread_kill, handle_view_thread_rethread,
};
use super::{
    INLINE_COLLAPSE_THRESHOLD, LimitFrame, ViewEntry, lock_entry,
    map_mode_wire,
};
use crate::errors::{error_frame, map_store_err, response_frame};
use crate::state::DaemonState;

/// Rebuild the visible `ThreadSnapshot` from `uncollapsed` after a
/// fold or mode change on `spawn_blocking`.
pub(super) async fn build_visible_async(
    uncollapsed: Arc<ThreadSnapshot>,
    next_ver: u64,
    mode: ViewMode,
    collapsed_aids: HashSet<u32>,
) -> Result<Arc<ThreadSnapshot>, String> {
    if mode == ViewMode::Flat || collapsed_aids.is_empty() {
        return Ok(uncollapsed);
    }
    if uncollapsed.len() < INLINE_COLLAPSE_THRESHOLD {
        return Ok(Arc::new(
            uncollapsed.apply_collapse(next_ver, &collapsed_aids),
        ));
    }
    tokio::task::spawn_blocking(move || {
        Arc::new(
            uncollapsed.apply_collapse(next_ver, &collapsed_aids),
        )
    })
    .await
    .map_err(|e| format!("collapse task failed: {e}"))
}

/// Construct a `ViewThreadResult` summary payload from a rebuilt
/// visible `ThreadSnapshot`.
pub(super) fn thread_result_from_snap(
    snap: &ThreadSnapshot,
    ver: u64,
    mode: ViewMode,
    aid: Option<i64>,
    remaining: usize,
    changed: bool,
) -> ViewThreadResult {
    let index = aid.and_then(|a| snap.index_of(Aid::new(a)));
    ViewThreadResult {
        snap: ver,
        total: snap.len(),
        unread: snap.unread_count(),
        unseen: snap.unseen_count(),
        mode: map_mode_wire(mode),
        article_id: aid,
        index,
        remaining,
        changed,
        affected: Vec::new(),
        group_unread: None,
        xref: Vec::new(),
    }
}

/// Handle `view.thread` (arbitrary-depth collapse/expand, threading
/// toggle, 4-way subthread kill, targeted rethread, and structural
/// thread navigation).
pub(crate) async fn handle_view_thread(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ViewThreadParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.thread params: {err}"),
                );
            }
        };

    let Some(entry_arc) = state.views.get_owned(params.view, session)
    else {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} is closed or invalid", params.view),
        );
    };

    match params.op {
        ViewThreadOpWire::Next
        | ViewThreadOpWire::Prev
        | ViewThreadOpWire::Up
        | ViewThreadOpWire::Down
        | ViewThreadOpWire::Top => {
            handle_view_thread_nav(id, &params, &entry_arc).await
        }
        ViewThreadOpWire::Collapse
        | ViewThreadOpWire::Expand
        | ViewThreadOpWire::CollapseAll
        | ViewThreadOpWire::ExpandAll => {
            handle_view_thread_fold(id, &params, &entry_arc).await
        }
        ViewThreadOpWire::ToggleThreading => {
            handle_view_thread_toggle(id, &params, &entry_arc, state)
                .await
        }
        ViewThreadOpWire::Kill => {
            handle_view_thread_kill(
                id, &params, &entry_arc, state, session,
            )
            .await
        }
        ViewThreadOpWire::Rethread => {
            handle_view_thread_rethread(
                id, &params, &entry_arc, state,
            )
            .await
        }
    }
}

async fn handle_view_thread_nav(
    id: u64,
    params: &ViewThreadParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
) -> RawFrame {
    // Special case: `T d` on a collapsed node expands it first so
    // navigation can enter its first child (matching Gnus).
    let maybe_expand = {
        let g = lock_entry(entry_arc);
        let Some(cur) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        if params.op == ViewThreadOpWire::Down
            && let Some(aid_i64) = params.article_id
            && let Some(idx) = cur.index_of(Aid::new(aid_i64))
            && cur.entries()[idx].is_collapsed()
            && let Ok(a32) = u32::try_from(aid_i64)
        {
            let mut next_c = g.collapsed_aids.clone();
            for d in g.uncollapsed_snap.subthread_all_aids(a32) {
                next_c.remove(&d);
            }
            Some((
                Arc::clone(&g.uncollapsed_snap),
                g.ring.current_version().saturating_add(1),
                g.mode,
                next_c,
            ))
        } else {
            None
        }
    };

    let expanded_changed = if let Some((un, ver, mode, next_c)) =
        maybe_expand
    {
        let vis =
            match build_visible_async(un, ver, mode, next_c.clone())
                .await
            {
                Ok(v) => v,
                Err(msg) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        msg,
                    );
                }
            };
        let mut g = lock_entry(entry_arc);
        let actual_ver = g.ring.current_version().saturating_add(1);
        g.collapsed_aids = next_c;
        let un_arc = Arc::clone(&g.uncollapsed_snap);
        g.ring.push_with_uncollapsed(actual_ver, vis, un_arc);
        true
    } else {
        false
    };

    let (cur, ver, mode) = {
        let g = lock_entry(entry_arc);
        let Some(c) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (c, g.ring.current_version(), g.mode)
    };

    if cur.is_empty() {
        let res = thread_result_from_snap(
            &cur,
            ver,
            mode,
            None,
            params.n,
            expanded_changed,
        );
        return response_frame(id, &res, Vec::new());
    }

    let from_idx = params
        .article_id
        .and_then(|a| cur.index_of(Aid::new(a)))
        .unwrap_or(0);
    let step = match params.op {
        ViewThreadOpWire::Next => {
            thread_step_sibling(&cur, from_idx, false, params.n)
        }
        ViewThreadOpWire::Prev => {
            thread_step_sibling(&cur, from_idx, true, params.n)
        }
        ViewThreadOpWire::Up => {
            thread_step_up(&cur, from_idx, params.n)
        }
        ViewThreadOpWire::Down => {
            thread_step_down(&cur, from_idx, params.n)
        }
        ViewThreadOpWire::Top => thread_top_index(&cur, from_idx),
        _ => None,
    };

    let (aid, remaining) = match step {
        Some(s) => (Some(i64::from(s.aid)), s.remaining),
        None => (None, params.n),
    };
    let res = thread_result_from_snap(
        &cur,
        ver,
        mode,
        aid,
        remaining,
        expanded_changed,
    );
    response_frame(id, &res, Vec::new())
}

async fn handle_view_thread_fold(
    id: u64,
    params: &ViewThreadParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
) -> RawFrame {
    let plan = {
        let g = lock_entry(entry_arc);
        let Some(cur) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        let ver = g.ring.current_version();
        let mode = g.mode;
        if mode == ViewMode::Flat {
            let res = thread_result_from_snap(
                &cur,
                ver,
                mode,
                params.article_id,
                0,
                false,
            );
            return response_frame(id, &res, Vec::new());
        }

        let mut next_collapsed = g.collapsed_aids.clone();
        let mut anchor_out = params.article_id;

        let changed = match params.op {
            ViewThreadOpWire::Collapse => {
                let Some(a32) = params
                    .article_id
                    .and_then(|a| u32::try_from(a).ok())
                else {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InvalidParams,
                        "collapse requires article_id".to_owned(),
                    );
                };
                let has_ch = g
                    .uncollapsed_snap
                    .index_of(Aid::new(i64::from(a32)))
                    .and_then(|i| g.uncollapsed_snap.entry_at(i))
                    .is_some_and(
                        nnus_thread::SnapshotEntry::has_children,
                    );
                if !has_ch {
                    false
                } else {
                    let already = next_collapsed.contains(&a32);
                    let mut removed_desc = false;
                    for d in
                        g.uncollapsed_snap.subthread_all_aids(a32)
                    {
                        if d != a32 && next_collapsed.remove(&d) {
                            removed_desc = true;
                        }
                    }
                    next_collapsed.insert(a32);
                    !already || removed_desc
                }
            }
            ViewThreadOpWire::Expand => {
                let Some(a32) = params
                    .article_id
                    .and_then(|a| u32::try_from(a).ok())
                else {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InvalidParams,
                        "expand requires article_id".to_owned(),
                    );
                };
                let mut any = false;
                for d in g.uncollapsed_snap.subthread_all_aids(a32) {
                    if next_collapsed.remove(&d) {
                        any = true;
                    }
                }
                any
            }
            ViewThreadOpWire::CollapseAll => {
                let mut roots_set: HashSet<u32> = HashSet::new();
                for e in g.uncollapsed_snap.entries() {
                    if e.depth == 0 && e.has_children() {
                        roots_set.insert(e.aid);
                    }
                }
                if roots_set.is_empty()
                    || roots_set == g.collapsed_aids
                {
                    false
                } else {
                    if let Some(a_i64) = params.article_id
                        && let Some(idx) = g
                            .uncollapsed_snap
                            .index_of(Aid::new(a_i64))
                    {
                        anchor_out = Some(i64::from(
                            g.uncollapsed_snap.entries()[idx].root,
                        ));
                    }
                    next_collapsed = roots_set;
                    true
                }
            }
            ViewThreadOpWire::ExpandAll => {
                if g.collapsed_aids.is_empty() {
                    false
                } else {
                    next_collapsed.clear();
                    true
                }
            }
            _ => false,
        };

        if !changed {
            let res = thread_result_from_snap(
                &cur,
                ver,
                mode,
                params.article_id,
                0,
                false,
            );
            return response_frame(id, &res, Vec::new());
        }
        (
            Arc::clone(&g.uncollapsed_snap),
            ver.saturating_add(1),
            mode,
            next_collapsed,
            anchor_out,
        )
    };

    let (uncollapsed, next_ver, mode, next_collapsed, anchor_out) =
        plan;
    let vis = match build_visible_async(
        uncollapsed,
        next_ver,
        mode,
        next_collapsed.clone(),
    )
    .await
    {
        Ok(v) => v,
        Err(msg) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                msg,
            );
        }
    };

    let res = {
        let mut g = lock_entry(entry_arc);
        let ver = g.ring.current_version().saturating_add(1);
        g.collapsed_aids = next_collapsed;
        let out = thread_result_from_snap(
            &vis, ver, mode, anchor_out, 0, true,
        );
        let un_arc = Arc::clone(&g.uncollapsed_snap);
        g.ring.push_with_uncollapsed(ver, vis, un_arc);
        out
    };
    response_frame(id, &res, Vec::new())
}

async fn handle_view_thread_toggle(
    id: u64,
    params: &ViewThreadParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let setup = {
        let g = lock_entry(entry_arc);
        let Some(cur) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        let next_mode = match params.threaded {
            Some(true) => ViewMode::Threaded,
            Some(false) => ViewMode::Flat,
            None => match g.mode {
                ViewMode::Threaded => ViewMode::Flat,
                ViewMode::Flat => ViewMode::Threaded,
            },
        };
        if next_mode == g.mode {
            let res = thread_result_from_snap(
                &cur,
                g.ring.current_version(),
                g.mode,
                params.article_id,
                0,
                false,
            );
            return response_frame(id, &res, Vec::new());
        }
        let frame_aid_sets: Vec<(HashSet<u32>, String)> = g
            .limit_stack
            .iter()
            .map(|f| {
                let set = f
                    .prev_uncollapsed
                    .entries()
                    .iter()
                    .map(|e| e.aid)
                    .collect();
                (set, f.label.clone())
            })
            .collect();
        let active_aids: Option<HashSet<u32>> =
            (!g.limit_stack.is_empty()).then(|| {
                g.uncollapsed_snap
                    .entries()
                    .iter()
                    .map(|e| e.aid)
                    .collect()
            });
        (
            g.group_id,
            next_mode,
            g.default_sort,
            g.active_sort.clone(),
            g.filter,
            g.referred_aids.clone(),
            g.header_slab.clone(),
            g.crossposts.clone(),
            g.ring.current_version().saturating_add(1),
            active_aids,
            frame_aid_sets,
            g.search.clone(),
        )
    };

    let (
        gid,
        next_mode,
        default_sort,
        active_sort,
        filter,
        referred,
        slab_opt,
        crossposts,
        next_ver,
        active_aids,
        frame_aid_sets,
        search_opt,
    ) = setup;
    let store = state.store.clone();

    let rebuilt = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            let empty_c: HashSet<u32> = HashSet::new();
            let (mut new_base, new_slab) =
                if let Some(ref smeta) = search_opt {
                    let aid_objs: Vec<Aid> = smeta
                        .all_aids
                        .iter()
                        .map(|&a| Aid::new(i64::from(a)))
                        .collect();
                    let mems = reader
                        .article_active_memberships(
                            &aid_objs,
                            smeta.scope_groups.as_deref(),
                        )
                        .map_err(map_store_err)?;
                    let (s, sb) =
                        ThreadSnapshot::build_search_with_headers(
                            reader,
                            &SearchSnapshotSpec {
                                group_id: gid,
                                snap: next_ver,
                                mode: next_mode,
                                sort: default_sort,
                                collapsed_roots: &empty_c,
                                aids: &smeta.all_aids,
                                origins_by_aid: &mems,
                                scoped_groups: smeta
                                    .scope_groups
                                    .is_some(),
                            },
                        )
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?;
                    (s, Some(Arc::new(sb)))
                } else if slab_opt.is_some() {
                    let s = ThreadSnapshot::build_with_spec(
                        reader,
                        &SnapshotSpec {
                            group_id: gid,
                            snap: next_ver,
                            mode: next_mode,
                            sort: default_sort,
                            collapsed_roots: &empty_c,
                            filter,
                            extra_aids: &referred,
                        },
                    )
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?;
                    (s, slab_opt)
                } else {
                    let (s, sb) = ThreadSnapshot::build_with_headers(
                        reader,
                        &SnapshotSpec {
                            group_id: gid,
                            snap: next_ver,
                            mode: next_mode,
                            sort: default_sort,
                            collapsed_roots: &empty_c,
                            filter,
                            extra_aids: &referred,
                        },
                    )
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?;
                    (s, Some(Arc::new(sb)))
                };

            if let Some(ref sspec) = active_sort {
                new_base = new_base
                    .resort(
                        next_ver,
                        sspec,
                        new_slab.as_deref(),
                        reader,
                        crossposts.as_deref(),
                    )
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?
                    .snapshot;
            }
            let base_arc = Arc::new(new_base);
            let uncollapsed_arc = match active_aids {
                Some(ref keep_set) => {
                    let mask: Vec<bool> = base_arc
                        .entries()
                        .iter()
                        .map(|e| keep_set.contains(&e.aid))
                        .collect();
                    Arc::new(
                        base_arc
                            .derive_subset(next_ver, &mask, &empty_c),
                    )
                }
                None => Arc::clone(&base_arc),
            };
            let new_frames: Vec<(Arc<ThreadSnapshot>, String)> =
                frame_aid_sets
                    .into_iter()
                    .map(|(set, label)| {
                        let mask: Vec<bool> = base_arc
                            .entries()
                            .iter()
                            .map(|e| set.contains(&e.aid))
                            .collect();
                        let snap = Arc::new(base_arc.derive_subset(
                            next_ver, &mask, &empty_c,
                        ));
                        (snap, label)
                    })
                    .collect();
            Ok((base_arc, uncollapsed_arc, new_slab, new_frames))
        })
    })
    .await;

    let (base_arc, uncollapsed_arc, new_slab, new_frames) =
        match rebuilt {
            Ok(Ok(quad)) => quad,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("toggle-threading task failed: {err}"),
                );
            }
        };

    let res = {
        let mut g = lock_entry(entry_arc);
        let ver = g.ring.current_version().saturating_add(1);
        let sgen = g.sort_gen;
        g.mode = next_mode;
        g.collapsed_aids.clear();
        g.base_snap = base_arc;
        g.base_sort_gen = sgen;
        g.uncollapsed_snap = Arc::clone(&uncollapsed_arc);
        g.header_slab = new_slab;
        g.limit_stack = new_frames
            .into_iter()
            .map(|(prev_uncollapsed, label)| LimitFrame {
                prev_uncollapsed,
                sort_gen: sgen,
                label,
            })
            .collect();
        let out = thread_result_from_snap(
            &uncollapsed_arc,
            ver,
            next_mode,
            params.article_id,
            0,
            true,
        );
        g.ring.push_with_uncollapsed(
            ver,
            Arc::clone(&uncollapsed_arc),
            uncollapsed_arc,
        );
        out
    };
    response_frame(id, &res, Vec::new())
}
