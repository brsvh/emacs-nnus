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

//! `marks.apply` RPC handler for single, batch, and scoped marks.

use std::sync::Arc;

use nnus_core::{Aid, GroupId};
use nnus_proto::{
    MarkScopeWire, MarksApplyParams, MarksApplyResult, RawFrame,
    RpcErrorCode,
};
use nnus_thread::{
    MFLAG_DORMANT, MFLAG_DOWNLOADABLE, MFLAG_FETCHED,
    MFLAG_PERSISTENT, MFLAG_TICKED, MFLAG_UNREAD,
};

use super::{
    filter_real_aids, lock_entry, map_mark_op, resolve_wire_targets,
    to_i64_vec,
};
use crate::errors::{error_frame, map_store_err, response_frame};
use crate::search::apply_marks_in_search_view;
use crate::state::DaemonState;

/// Handle `marks.apply`: resolve Process/Prefix targets, apply
/// primary or secondary `ArticleMark` changes in one `StoreWriter`
/// transaction with NNTP Xref propagation, sync sibling views, and
/// broadcast `group.counts`.
pub(crate) async fn handle_marks_apply(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: MarksApplyParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid marks.apply params: {err}"),
                );
            }
        };

    let action = map_mark_op(params.op);
    let view_id_opt = params.view.or(params.targets.view);

    let (gid, entry_opt, resolved_aids, consumed_process) =
        if let Some(vid) = view_id_opt {
            let Some(entry_arc) = state.views.get_owned(vid, session)
            else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StaleView,
                    format!("view {vid} is closed or invalid"),
                );
            };
            let (gid, snap, resolved, used_proc) = {
                let g = lock_entry(&entry_arc);
                let Some(s) = g.ring.current_arc() else {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::StaleView,
                        format!("view {vid} has no active snapshot"),
                    );
                };
                let (aids, used_proc) = match params.scope {
                    None => resolve_wire_targets(
                        &s,
                        &params.targets,
                        &g.process,
                        params.unread_only
                            && !params.include_protected,
                    ),
                    Some(MarkScopeWire::Thread) => {
                        let a = params
                            .targets
                            .current
                            .and_then(|x| u32::try_from(x).ok())
                            .map_or_else(Vec::new, |x| {
                                g.uncollapsed_snap.subthread_aids(x)
                            });
                        (a, false)
                    }
                    Some(MarkScopeWire::FromHere) => {
                        let a = params
                            .targets
                            .current
                            .and_then(|x| u32::try_from(x).ok())
                            .map_or_else(Vec::new, |x| {
                                s.range_aids_from(
                                    x,
                                    !params.include_protected,
                                )
                            });
                        (a, false)
                    }
                    Some(MarkScopeWire::ToHere) => {
                        let a = params
                            .targets
                            .current
                            .and_then(|x| u32::try_from(x).ok())
                            .map_or_else(Vec::new, |x| {
                                s.range_aids_to(
                                    x,
                                    !params.include_protected,
                                )
                            });
                        (a, false)
                    }
                    Some(MarkScopeWire::All) => {
                        (s.all_aids(false), false)
                    }
                    Some(MarkScopeWire::UnreadOnly) => {
                        (s.all_aids(true), false)
                    }
                    Some(MarkScopeWire::Excluded) => {
                        let mut out = Vec::new();
                        for (idx, e) in
                            g.base_snap.entries().iter().enumerate()
                        {
                            if e.artnum == 0 {
                                continue;
                            }
                            if g.uncollapsed_snap
                                .index_of(Aid::new(i64::from(e.aid)))
                                .is_some()
                            {
                                continue;
                            }
                            if !params.include_protected {
                                let mf = g.base_snap.mflags_at(idx);
                                let is_unread =
                                    (mf & MFLAG_UNREAD) != 0;
                                let protected = (mf
                                    & (MFLAG_TICKED | MFLAG_DORMANT))
                                    != 0;
                                if !is_unread || protected {
                                    continue;
                                }
                            }
                            out.push(e.aid);
                        }
                        (out, false)
                    }
                    Some(MarkScopeWire::Unhandled) => {
                        let mut out = Vec::new();
                        for (idx, e) in s.entries().iter().enumerate()
                        {
                            if e.artnum == 0 {
                                continue;
                            }
                            let mf = s.mflags_at(idx);
                            let is_unread = (mf & MFLAG_UNREAD) != 0;
                            let handled = (mf
                                & (MFLAG_PERSISTENT
                                    | MFLAG_FETCHED
                                    | MFLAG_DOWNLOADABLE
                                    | MFLAG_TICKED
                                    | MFLAG_DORMANT))
                                != 0;
                            if is_unread && !handled {
                                out.push(e.aid);
                            }
                        }
                        (out, false)
                    }
                    Some(MarkScopeWire::SameSubject) => {
                        (Vec::new(), false)
                    }
                };
                (g.group_id, s, aids, used_proc)
            };

            let aids = if params.scope
                == Some(MarkScopeWire::SameSubject)
            {
                let Some(anchor) = params.targets.current else {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InvalidParams,
                        "same-subject scope requires targets.current"
                            .to_owned(),
                    );
                };
                let store = state.store.clone();
                let epoch = snap.epoch;
                let snap_s = Arc::clone(&snap);
                let q = tokio::task::spawn_blocking(move || {
                    store.with_reader(|reader| {
                        let (_, list) = reader
                            .same_subject_aids(gid, epoch, anchor)
                            .map_err(map_store_err)?;
                        Ok(filter_real_aids(&snap_s, list))
                    })
                })
                .await;
                match q {
                    Ok(Ok(v)) => v,
                    Ok(Err((code, msg))) => {
                        return error_frame(Some(id), code, msg);
                    }
                    Err(err) => {
                        return error_frame(
                            Some(id),
                            RpcErrorCode::InternalError,
                            format!(
                                "same-subject lookup failed: {err}"
                            ),
                        );
                    }
                }
            } else {
                resolved
            };
            (gid, Some(entry_arc), aids, used_proc)
        } else if let Some(raw_gid) = params.group_id {
            let gid = GroupId::new(raw_gid);
            let aids: Vec<u32> = params
                .targets
                .article_ids
                .unwrap_or_default()
                .into_iter()
                .filter_map(|a| u32::try_from(a).ok())
                .collect();
            (gid, None, aids, false)
        } else {
            return error_frame(
                Some(id),
                RpcErrorCode::InvalidParams,
                "marks.apply requires `view` or `group`".to_owned(),
            );
        };

    let search_meta = entry_opt.as_ref().and_then(|arc| {
        let g = lock_entry(arc);
        g.search.clone().map(|m| (g.id, m))
    });

    if let Some((vid, meta)) = search_meta {
        let (affected_aids, xref) = match apply_marks_in_search_view(
            state,
            vid,
            &meta,
            resolved_aids,
            action,
        )
        .await
        {
            Ok(pair) => pair,
            Err((code, msg)) => {
                return error_frame(Some(id), code, msg);
            }
        };
        let (unread, process_count) =
            if let Some(ref entry_arc) = entry_opt {
                let mut g = lock_entry(entry_arc);
                if consumed_process {
                    g.process.consume();
                }
                let unr = g
                    .ring
                    .current_snapshot()
                    .map_or(0, |s| s.unread_count() as i64);
                (unr, g.process.len())
            } else {
                (0, 0)
            };
        let applied = affected_aids.len();
        let resolved = if params.omit_resolved {
            Vec::new()
        } else {
            to_i64_vec(&affected_aids)
        };
        let out = MarksApplyResult {
            unread,
            applied,
            resolved,
            xref,
            process_count,
        };
        return response_frame(id, &out, Vec::new());
    }

    let st = Arc::clone(state);
    let batch_res = tokio::task::spawn_blocking(move || {
        st.store.with_writer(|w| {
            w.apply_mark_batch(gid, resolved_aids, action)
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
                format!("marks.apply task failed: {err}"),
            );
        }
    };

    // Update live `mflags` across all open views for primary + Xref
    // sibling groups, and consume process set when branch `process`
    // executed.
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

    let process_count = if let Some(ref entry_arc) = entry_opt {
        let mut g = lock_entry(entry_arc);
        if consumed_process {
            g.process.consume();
        }
        g.process.len()
    } else {
        0
    };

    let mut changed_gids = Vec::with_capacity(1 + res.xref.len());
    changed_gids.push(gid.get());
    for &(sg, _) in &res.xref {
        changed_gids.push(sg);
    }
    state.notify_oplog_dirty();
    state.emit_counts_for_groups(&changed_gids, true).await;

    let applied = res.affected_aids.len();
    let resolved = if params.omit_resolved {
        Vec::new()
    } else {
        to_i64_vec(&res.affected_aids)
    };
    let out = MarksApplyResult {
        unread: res.unread,
        applied,
        resolved,
        xref: res.xref,
        process_count,
    };
    response_frame(id, &out, Vec::new())
}
