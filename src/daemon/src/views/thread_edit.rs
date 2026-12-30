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

//! `view.thread` kill/mark and manual rethreading handlers.

use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};

use nnus_core::{Aid, GroupId};
use nnus_proto::{
    RawFrame, RpcErrorCode, ViewThreadKillMarkWire, ViewThreadParams,
};
use nnus_store::MarkAction;
use nnus_thread::{
    NavDir, SnapshotNavPred, SnapshotSpec, ThreadSnapshot, ViewMode,
    rethread_thread, view_step_snapshot,
};

use super::thread::{build_visible_async, thread_result_from_snap};
use super::{
    LimitFrame, ViewEntry, lock_entry, to_i64_vec,
    visible_from_uncollapsed,
};
use crate::errors::{error_frame, response_frame};
use crate::search::apply_marks_in_search_view;
use crate::state::DaemonState;

/// Handle `view.thread` with `op = "kill"` (`T k` / `C-M-k`): apply
/// subthread mark kills with Xref propagation and optionally hide
/// killed rows from the active snapshot.
pub(super) async fn handle_view_thread_kill(
    id: u64,
    params: &ViewThreadParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let Some(anchor_i64) = params.article_id else {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "view.thread kill requires article_id".to_owned(),
        );
    };
    let Ok(anchor_u32) = u32::try_from(anchor_i64) else {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "invalid article id".to_owned(),
        );
    };

    let (
        gid,
        ephemeral,
        mode,
        subthread_aids,
        has_children,
        search_meta,
    ) = {
        let g = lock_entry(entry_arc);
        let aids = g.uncollapsed_snap.subthread_aids(anchor_u32);
        let has_ch = g
            .uncollapsed_snap
            .index_of(Aid::new(anchor_i64))
            .and_then(|i| g.uncollapsed_snap.entry_at(i))
            .is_some_and(nnus_thread::SnapshotEntry::has_children);
        (
            g.group_id,
            g.ephemeral,
            g.mode,
            aids,
            has_ch,
            g.search.clone(),
        )
    };

    let (action, advance_unread, can_hide) = match params.mark {
        ViewThreadKillMarkWire::Killed => {
            (MarkAction::Killed, true, true)
        }
        ViewThreadKillMarkWire::Unread => {
            (MarkAction::Unread, false, false)
        }
        ViewThreadKillMarkWire::Expirable => {
            (MarkAction::Expirable, true, true)
        }
        ViewThreadKillMarkWire::Ticked => {
            (MarkAction::Tick, false, false)
        }
    };

    let (affected, group_unread, xref) = if subthread_aids.is_empty()
    {
        (Vec::new(), None, Vec::new())
    } else if let Some(ref smeta) = search_meta {
        match apply_marks_in_search_view(
            state,
            params.view,
            smeta,
            subthread_aids,
            action,
        )
        .await
        {
            Ok((aff, xr)) => (
                to_i64_vec(&aff),
                state.views.unread_count_for_view(params.view),
                xr,
            ),
            Err((code, msg)) => {
                return error_frame(Some(id), code, msg);
            }
        }
    } else if ephemeral {
        state.views.apply_live_mflags_for_view_ephemeral(
            params.view,
            session,
            &subthread_aids,
            action,
        );
        (to_i64_vec(&subthread_aids), None, Vec::new())
    } else {
        let st = Arc::clone(state);
        let aids_w = subthread_aids.clone();
        let batch_res = tokio::task::spawn_blocking(move || {
            st.store.with_writer(|w| {
                w.apply_mark_batch(gid, aids_w, action)
            })
        })
        .await;
        let res = match batch_res {
            Ok(Ok(r)) => r,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("view.thread kill failed: {err}"),
                );
            }
        };
        state.views.apply_live_mflags_for_group(
            gid,
            &res.affected_aids,
            action,
        );
        if let Some(set_read) = action.read_effect() {
            for (sib_gid, sib_aids) in &res.xref_aids {
                state.views.apply_read_bit_for_group(
                    GroupId::new(*sib_gid),
                    sib_aids,
                    set_read,
                );
            }
        }
        let mut changed_gids = Vec::with_capacity(1 + res.xref.len());
        changed_gids.push(gid.get());
        for &(sg, _) in &res.xref {
            changed_gids.push(sg);
        }
        state.emit_counts_for_groups(&changed_gids, true).await;
        (to_i64_vec(&res.affected_aids), Some(res.unread), res.xref)
    };

    // Apply Gnus hide/expand rule for killed subthreads.
    let want_hide = can_hide
        && params.hide_killed
        && mode == ViewMode::Threaded
        && has_children;
    let fold_plan = {
        let g = lock_entry(entry_arc);
        let mut next_c = g.collapsed_aids.clone();
        let mut fold_changed = false;
        if want_hide {
            let already = next_c.contains(&anchor_u32);
            for d in g.uncollapsed_snap.subthread_all_aids(anchor_u32)
            {
                if d != anchor_u32 && next_c.remove(&d) {
                    fold_changed = true;
                }
            }
            if !already {
                next_c.insert(anchor_u32);
                fold_changed = true;
            }
        } else {
            for d in g.uncollapsed_snap.subthread_all_aids(anchor_u32)
            {
                if next_c.remove(&d) {
                    fold_changed = true;
                }
            }
        }
        fold_changed.then(|| {
            (
                Arc::clone(&g.uncollapsed_snap),
                g.ring.current_version().saturating_add(1),
                next_c,
            )
        })
    };

    let vis_snap = if let Some((un, next_ver, next_c)) = fold_plan {
        let vis = match build_visible_async(
            un,
            next_ver,
            mode,
            next_c.clone(),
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
        let mut g = lock_entry(entry_arc);
        let ver = g.ring.current_version().saturating_add(1);
        g.collapsed_aids = next_c;
        let un_arc = Arc::clone(&g.uncollapsed_snap);
        g.ring.push_with_uncollapsed(ver, Arc::clone(&vis), un_arc);
        (vis, ver)
    } else {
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
        (cur, g.ring.current_version())
    };

    let (vis, ver) = vis_snap;
    let next_aid = if advance_unread {
        let from_idx = vis.index_of(Aid::new(anchor_i64));
        view_step_snapshot(
            &vis,
            from_idx,
            NavDir::Forward,
            SnapshotNavPred::Unread,
            1,
            None,
        )
        .and_then(|i| vis.entry_at(i))
        .map(|e| i64::from(e.aid))
        .or(Some(anchor_i64))
    } else {
        Some(anchor_i64)
    };

    let mut out = thread_result_from_snap(
        &vis,
        ver,
        mode,
        next_aid,
        0,
        !affected.is_empty() || want_hide,
    );
    out.affected = affected;
    out.group_unread = group_unread;
    out.xref = xref;
    response_frame(id, &out, Vec::new())
}

/// Handle `view.thread` with `op = "rethread"` (`T t`): recompute
/// JWZ topology for a single thread component and refresh the live
/// Summary snapshot.
pub(super) async fn handle_view_thread_rethread(
    id: u64,
    params: &ViewThreadParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let Some(anchor_i64) = params.article_id else {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "view.thread rethread requires article_id".to_owned(),
        );
    };

    let setup = {
        let g = lock_entry(entry_arc);
        let active_aids: Option<HashSet<u32>> =
            (!g.limit_stack.is_empty()).then(|| {
                g.uncollapsed_snap
                    .entries()
                    .iter()
                    .map(|e| e.aid)
                    .collect()
            });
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
        (
            g.group_id,
            g.default_sort,
            g.active_sort.clone(),
            g.filter,
            g.referred_aids.clone(),
            g.collapsed_aids.clone(),
            g.header_slab.clone(),
            g.crossposts.clone(),
            g.ring.current_version().saturating_add(1),
            active_aids,
            frame_aid_sets,
        )
    };

    let (
        gid,
        default_sort,
        active_sort,
        filter,
        referred,
        collapsed,
        slab_opt,
        crossposts,
        next_ver,
        active_aids,
        frame_aid_sets,
    ) = setup;
    let st = Arc::clone(state);

    let rebuilt = tokio::task::spawn_blocking(move || {
        let _updated = st.store.with_writer(|w| {
            rethread_thread(w, gid, Aid::new(anchor_i64)).map_err(
                |e| {
                    nnus_store::StoreError::InvalidInput(
                        e.to_string(),
                    )
                },
            )
        })?;
        st.store.with_reader(|reader| {
            let empty_c: HashSet<u32> = HashSet::new();
            let (mut new_base, new_slab) = if slab_opt.is_some() {
                let s = ThreadSnapshot::build_with_spec(
                    reader,
                    &SnapshotSpec {
                        group_id: gid,
                        snap: next_ver,
                        mode: ViewMode::Threaded,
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
                        mode: ViewMode::Threaded,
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
            let visible = visible_from_uncollapsed(
                &uncollapsed_arc,
                next_ver,
                ViewMode::Threaded,
                &collapsed,
            );
            Ok((
                base_arc,
                uncollapsed_arc,
                visible,
                new_slab,
                new_frames,
            ))
        })
    })
    .await;

    let (base_arc, uncollapsed_arc, visible, new_slab, new_frames) =
        match rebuilt {
            Ok(Ok(q)) => q,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("rethread task failed: {err}"),
                );
            }
        };

    let res = {
        let mut g = lock_entry(entry_arc);
        let ver = g.ring.current_version().saturating_add(1);
        let sgen = g.sort_gen;
        g.mode = ViewMode::Threaded;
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
            &visible,
            ver,
            ViewMode::Threaded,
            Some(anchor_i64),
            0,
            true,
        );
        g.ring.push_with_uncollapsed(ver, visible, uncollapsed_arc);
        out
    };
    response_frame(id, &res, Vec::new())
}
