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

//! `view.window` and `view.next` RPC handlers.

use std::collections::HashSet;
use std::sync::Arc;

use nnus_core::Aid;
use nnus_proto::{
    RawFrame, RpcErrorCode, ViewNextParams, ViewNextPredWire,
    ViewNextResult, ViewWindowParams,
};
use nnus_thread::{
    NavDir, SnapshotNavPred, ThreadError, ThreadSnapshot,
    WindowSliceSpec, view_step, view_step_snapshot,
};
use serde_json::json;

use super::{MAX_WINDOW_SPAN, lock_entry, map_anchor_at};
use crate::errors::{
    error_frame, error_frame_with_data, map_store_err, response_frame,
};
use crate::state::{DaemonState, StoreHandles};

/// Handle `view.window`: slice an anchored viewport window from the
/// active snapshot ring (returning `snap_expired` with latest
/// version metadata on eviction) and hydrate display rows.
pub(crate) async fn handle_view_window(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ViewWindowParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.window params: {err}"),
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

    let (snap_res, proc_bm, origins_map) = {
        let g = lock_entry(&entry_arc);
        (
            g.ring.get_arc(params.snap),
            g.process.bitmap().clone(),
            g.search.as_ref().map(|m| m.origins.clone()),
        )
    };
    let snap = match snap_res {
        Ok(s) => s,
        Err(ThreadError::SnapExpired { requested, current }) => {
            return error_frame_with_data(
                Some(id),
                RpcErrorCode::SnapExpired,
                format!(
                    "snapshot {requested} expired (current {current})"
                ),
                Some(json!({
                    "requested": requested,
                    "current_snap": current,
                })),
            );
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                err.to_string(),
            );
        }
    };

    let anchor = if let Some(artnum) = params.artnum {
        let Some(found) = snap.aid_for_artnum(artnum) else {
            return error_frame(
                Some(id),
                RpcErrorCode::NotFound,
                format!("article #{artnum} is not in current view"),
            );
        };
        Some(found)
    } else {
        params.anchor.map(Aid::new)
    };

    let at = map_anchor_at(params.at);
    let prev_index = params.prev_index;
    let before = params.before.min(MAX_WINDOW_SPAN);
    let after = params.after.min(MAX_WINDOW_SPAN);
    let store = state.store.clone();

    let req_snap = params.snap;
    let sliced = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            snap.slice_window_with_spec(
                reader,
                &WindowSliceSpec {
                    snap_ver: req_snap,
                    anchor,
                    at,
                    prev_index,
                    before,
                    after,
                    process: Some(&proc_bm),
                },
            )
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("window slice failed: {e}"),
                )
            })
        })
    })
    .await;

    match sliced {
        Ok(Ok(mut slice)) => {
            for row in &mut slice.rows {
                row.subject = nnus_mime::decode_rfc2047_header(
                    std::mem::take(&mut row.subject),
                );
                row.author = nnus_mime::decode_rfc2047_header(
                    std::mem::take(&mut row.author),
                );
            }
            let mut wire = slice.to_wire_json();
            if let Some(ref omap) = origins_map {
                wire.origins = Some(
                    slice
                        .rows
                        .iter()
                        .map(|r| {
                            omap.get(&r.entry.aid).map(|o| {
                                (
                                    o.group_id.get(),
                                    o.group_name.clone(),
                                    o.artnum,
                                )
                            })
                        })
                        .collect(),
                );
            }
            response_frame(id, &wire, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("view.window task failed: {err}"),
        ),
    }
}

/// Handle `view.next`.
pub(crate) async fn handle_view_next(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ViewNextParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.next params: {err}"),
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

    let snap_res = {
        let g = lock_entry(&entry_arc);
        match params.snap {
            Some(v) => g.ring.get_arc(v),
            None => {
                g.ring.current_arc().ok_or(ThreadError::SnapExpired {
                    requested: 0,
                    current: 0,
                })
            }
        }
    };
    let snap = match snap_res {
        Ok(s) => s,
        Err(ThreadError::SnapExpired { requested, current }) => {
            return error_frame_with_data(
                Some(id),
                RpcErrorCode::SnapExpired,
                format!(
                    "snapshot {requested} expired (current {current})"
                ),
                Some(json!({
                    "requested": requested,
                    "current_snap": current,
                })),
            );
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                err.to_string(),
            );
        }
    };

    let from_idx =
        params.from.and_then(|a| snap.index_of(Aid::new(a)));
    let dir = if params.dir < 0 {
        NavDir::Backward
    } else {
        NavDir::Forward
    };
    let count = params.n.max(1);

    let hit_idx = if params.pred == ViewNextPredWire::Subject {
        let Some(anchor_aid) = params
            .from
            .or_else(|| snap.entry_at(0).map(|e| i64::from(e.aid)))
        else {
            return response_frame(
                id,
                &ViewNextResult {
                    article_id: None,
                    index: None,
                    wrapped: false,
                },
                Vec::new(),
            );
        };
        let store = state.store.clone();
        let snap_for_q = Arc::clone(&snap);
        let q = tokio::task::spawn_blocking(move || {
            find_same_subject_step(
                &store,
                &snap_for_q,
                anchor_aid,
                from_idx,
                dir,
                count,
            )
        })
        .await;
        match q {
            Ok(Ok(idx)) => idx,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("view.next task failed: {err}"),
                );
            }
        }
    } else {
        let pred = match params.pred {
            ViewNextPredWire::Unread => SnapshotNavPred::Unread,
            ViewNextPredWire::Any => SnapshotNavPred::Any,
            ViewNextPredWire::Unseen => SnapshotNavPred::Unseen,
            ViewNextPredWire::Best => SnapshotNavPred::Best,
            ViewNextPredWire::FirstUnread => {
                SnapshotNavPred::FirstUnread
            }
            ViewNextPredWire::Subject => SnapshotNavPred::Unread,
        };
        view_step_snapshot(&snap, from_idx, dir, pred, count, None)
    };

    let aid = hit_idx
        .and_then(|i| snap.entry_at(i))
        .map(|e| i64::from(e.aid));
    let res = ViewNextResult {
        article_id: aid,
        index: hit_idx,
        wrapped: false,
    };
    response_frame(id, &res, Vec::new())
}

fn find_same_subject_step(
    store: &StoreHandles,
    snap: &ThreadSnapshot,
    anchor_aid: i64,
    from_idx: Option<usize>,
    dir: NavDir,
    count: usize,
) -> Result<Option<usize>, (RpcErrorCode, String)> {
    let (target_hash, aids) = store.with_reader(|reader| {
        reader
            .same_subject_aids(snap.group_id, snap.epoch, anchor_aid)
            .map_err(map_store_err)
    })?;
    let Some(sh) = target_hash else {
        return Ok(None);
    };
    let matching_aids: HashSet<u32> = aids.into_iter().collect();
    let hashes: Vec<Option<i64>> = snap
        .entries()
        .iter()
        .map(|e| matching_aids.contains(&e.aid).then_some(sh))
        .collect();
    Ok(view_step(
        snap.entries(),
        from_idx,
        dir,
        SnapshotNavPred::SameSubject(sh),
        count,
        Some(&hashes),
    ))
}
