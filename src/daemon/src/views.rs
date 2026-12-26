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

//! Session-scoped Summary view manager (`ViewSnapRing`, anchored
//! virtual windows, `view.*` RPC handlers, and `view.grew` updates).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use nnus_core::{Aid, GroupId, ServerId};
use nnus_proto::{
    RawFrame, RpcErrorCode, ViewAnchorAtWire, ViewCloseParams,
    ViewCloseResult, ViewGrewEvent, ViewModeWire, ViewNextParams,
    ViewNextPredWire, ViewNextResult, ViewOpenParams, ViewOpenResult,
    ViewSortWire, ViewWindowParams,
};
use nnus_store::{GroupViewMeta, LEVEL_ZOMBIE, StoreReader};
use nnus_sync::{SyncConfig, sync_nntp_overviews};
use nnus_thread::{
    NavDir, SUMMARY_COLS, SnapshotFilter, SnapshotNavPred, SortOrder,
    ThreadError, ThreadSnapshot, ViewMode, ViewSnapRing,
    WindowAnchorPos, view_step,
};
use serde_json::json;
use tracing::warn;

use crate::groups::{
    emit_counts_for_groups, map_store_err, open_or_init_reader,
    with_writer_sync,
};
use crate::jobs::ServerJobKind;
use crate::server::{
    ServerState, error_frame, error_frame_with_data, response_frame,
};

const MAX_VIEWS_PER_SESSION: usize = 8;
const MAX_WINDOW_SPAN: usize = 1_000;

#[derive(Debug)]
struct ViewEntry {
    id: u64,
    session: String,
    group_id: GroupId,
    mode: ViewMode,
    sort: SortOrder,
    filter: SnapshotFilter,
    ephemeral: bool,
    collapsed_roots: HashSet<u32>,
    ring: ViewSnapRing,
    last_access: u64,
}

#[derive(Debug, Clone)]
struct RebuildSpec {
    view_id: u64,
    group_id: GroupId,
    mode: ViewMode,
    sort: SortOrder,
    filter: SnapshotFilter,
    collapsed_roots: HashSet<u32>,
    prev_snap: Arc<ThreadSnapshot>,
}

/// Manages session-scoped Summary view handles and their 2-version
/// [`ViewSnapRing`] instances.
#[derive(Debug)]
pub(crate) struct ViewManager {
    next_id: AtomicU64,
    access_seq: AtomicU64,
    views: StdMutex<HashMap<u64, Arc<StdMutex<ViewEntry>>>>,
}

impl ViewManager {
    /// Construct an empty [`ViewManager`].
    pub(crate) fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            access_seq: AtomicU64::new(1),
            views: StdMutex::new(HashMap::new()),
        }
    }

    fn touch_seq(&self) -> u64 {
        self.access_seq.fetch_add(1, Ordering::Relaxed)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "view registration captures immutable snapshot spec"
    )]
    fn insert(
        &self,
        session: String,
        group_id: GroupId,
        mode: ViewMode,
        sort: SortOrder,
        filter: SnapshotFilter,
        ephemeral: bool,
        initial: ThreadSnapshot,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let access = self.touch_seq();
        let mut ring = ViewSnapRing::new();
        ring.push(initial);
        let entry = Arc::new(StdMutex::new(ViewEntry {
            id,
            session: session.clone(),
            group_id,
            mode,
            sort,
            filter,
            ephemeral,
            collapsed_roots: HashSet::new(),
            ring,
            last_access: access,
        }));

        let mut map = match self.views.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        // Enforce per-session ceiling (8 views) by evicting LRU.
        let mut sess_views: Vec<(u64, u64)> = map
            .values()
            .filter_map(|arc| {
                let g = match arc.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                (g.session == session)
                    .then_some((g.id, g.last_access))
            })
            .collect();
        if sess_views.len() >= MAX_VIEWS_PER_SESSION {
            sess_views.sort_unstable_by_key(|&(_, ts)| ts);
            let drop_n = sess_views.len() + 1 - MAX_VIEWS_PER_SESSION;
            for (evict_id, _) in sess_views.into_iter().take(drop_n) {
                map.remove(&evict_id);
            }
        }

        map.insert(id, entry);
        id
    }

    fn get_owned(
        &self,
        view_id: u64,
        session: &str,
    ) -> Option<Arc<StdMutex<ViewEntry>>> {
        let arc = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.get(&view_id).map(Arc::clone)?
        };
        let mut guard = match arc.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.session != session {
            return None;
        }
        guard.last_access = self.touch_seq();
        drop(guard);
        Some(arc)
    }

    fn remove_owned(
        &self,
        view_id: u64,
        session: &str,
    ) -> Option<Arc<StdMutex<ViewEntry>>> {
        let mut map = match self.views.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let owned = map.get(&view_id).is_some_and(|arc| {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.session == session
        });
        if owned { map.remove(&view_id) } else { None }
    }

    /// Release all views owned by `session` on client disconnect.
    pub(crate) fn drop_session(&self, session: &str) {
        let mut map = match self.views.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.retain(|_, arc| {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.session != session
        });
    }

    fn specs_for_group(&self, gid: GroupId) -> Vec<RebuildSpec> {
        let handles: Vec<Arc<StdMutex<ViewEntry>>> = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.values().map(Arc::clone).collect()
        };
        let mut out = Vec::new();
        for arc in handles {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if g.group_id == gid
                && let Some(prev_snap) = g.ring.current_arc()
            {
                out.push(RebuildSpec {
                    view_id: g.id,
                    group_id: g.group_id,
                    mode: g.mode,
                    sort: g.sort,
                    filter: g.filter,
                    collapsed_roots: g.collapsed_roots.clone(),
                    prev_snap,
                });
            }
        }
        out
    }

    fn push_next_snapshot(
        &self,
        view_id: u64,
        expected_prev_ver: u64,
        next_snap: ThreadSnapshot,
    ) -> Option<u64> {
        let arc = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.get(&view_id).map(Arc::clone)?
        };
        let mut g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if g.ring.current_version() != expected_prev_ver {
            return None;
        }
        let ver = next_snap.snap;
        g.ring.push(next_snap);
        Some(ver)
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        let map = match self.views.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.len()
    }
}

const fn map_mode(mode: ViewModeWire) -> ViewMode {
    match mode {
        ViewModeWire::Threaded => ViewMode::Threaded,
        ViewModeWire::Flat => ViewMode::Flat,
    }
}

const fn map_sort(sort: ViewSortWire) -> SortOrder {
    match sort {
        ViewSortWire::Activity => SortOrder::Activity,
        ViewSortWire::Date => SortOrder::Date,
        ViewSortWire::Artnum => SortOrder::Artnum,
    }
}

const fn map_anchor_at(at: ViewAnchorAtWire) -> WindowAnchorPos {
    match at {
        ViewAnchorAtWire::FirstUnread => WindowAnchorPos::UnreadFirst,
        ViewAnchorAtWire::First => WindowAnchorPos::First,
        ViewAnchorAtWire::Last => WindowAnchorPos::Last,
    }
}

fn resolve_view_target_group(
    state: &ServerState,
    params: &ViewOpenParams,
) -> Result<GroupViewMeta, (RpcErrorCode, String)> {
    let reader = open_or_init_reader(&state.meta_db_file)?;
    let gid = if let Some(raw_gid) = params.group {
        GroupId::new(raw_gid)
    } else if let Some(ref gname) = params.group_name {
        let gname = gname.trim();
        if gname.is_empty() {
            return Err((
                RpcErrorCode::InvalidParams,
                "group_name must not be empty".to_owned(),
            ));
        }
        let srv = if let Some(sid) = params.server_id {
            reader.server_by_id(ServerId::new(sid))
        } else if let Some(ref sname) = params.server {
            reader.server_by_name(sname.trim())
        } else {
            return Err((
                RpcErrorCode::InvalidParams,
                "server or server_id is required with group_name"
                    .to_owned(),
            ));
        }
        .map_err(map_store_err)?
        .ok_or_else(|| {
            (RpcErrorCode::NotFound, "server not found".to_owned())
        })?;
        let sid = ServerId::new(srv.id);
        if let Some(existing) = reader
            .resolve_group_on_server(gname, Some(&srv.name))
            .map_err(map_store_err)?
        {
            existing
        } else {
            with_writer_sync(
                &state.writer,
                &state.meta_db_file,
                |w| {
                    let g = w.ensure_group(sid, gname, 0)?;
                    let _ = w.set_group_level(g, LEVEL_ZOMBIE)?;
                    Ok(g)
                },
            )?
        }
    } else {
        return Err((
            RpcErrorCode::InvalidParams,
            "view.open requires group or (server, group_name)"
                .to_owned(),
        ));
    };

    reader
        .group_view_meta(gid)
        .map_err(map_store_err)?
        .ok_or_else(|| {
            (
                RpcErrorCode::NotFound,
                format!("group {} not found", gid.get()),
            )
        })
}

/// Handle `view.open`.
pub(crate) async fn handle_view_open(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: ViewOpenParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.open params: {err}"),
                );
            }
        };

    let mode = map_mode(params.mode);
    let sort = map_sort(params.sort);
    let filter = SnapshotFilter {
        include_read: params.all,
        limit_count: params.last,
        include_all_ticked: params.include_ticked,
        include_all_dormant: params.include_dormant,
    };

    let st = Arc::clone(state);
    let p_clone = params.clone();
    let built = tokio::task::spawn_blocking(move || {
        let target = resolve_view_target_group(&st, &p_clone)?;
        let reader = open_or_init_reader(&st.meta_db_file)?;
        let snap = ThreadSnapshot::build_filtered(
            &reader,
            target.group_id,
            1,
            mode,
            sort,
            &HashSet::new(),
            filter,
        )
        .map_err(|e| {
            (
                RpcErrorCode::StoreError,
                format!("failed building snapshot: {e}"),
            )
        })?;
        Ok::<_, (RpcErrorCode, String)>((target, snap))
    })
    .await;

    let (target, snap) = match built {
        Ok(Ok(pair)) => pair,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("view.open task failed: {err}"),
            );
        }
    };

    let total = snap.len();
    let unread = snap.unread_count();
    let unseen = snap.unseen_count();
    let view_id = state.views.insert(
        session.to_owned(),
        target.group_id,
        mode,
        sort,
        filter,
        params.ephemeral,
        snap,
    );

    // Zero-cache remote NNTP group (e.g. Browse RET or G M):
    // dispatch a non-blocking singleflight sync so `view.grew`
    // populates the view as soon as headers arrive.
    let job = if params.auto_sync
        && target.ov_high == 0
        && total == 0
        && target.server_kind == "nntp"
        && !state.is_server_denied(
            target.server_id.get(),
            target.server_state,
        ) {
        submit_single_group_sync(state, &target)
    } else {
        None
    };

    let res = ViewOpenResult {
        view: view_id,
        snap: 1,
        gid: target.group_id.get(),
        group: target.group_name,
        server: target.server_name,
        total,
        unread,
        unseen,
        ephemeral: params.ephemeral,
        cols: SUMMARY_COLS.iter().map(|&s| s.to_owned()).collect(),
        job,
    };
    response_frame(id, &res, Vec::new())
}

fn submit_single_group_sync(
    state: &Arc<ServerState>,
    target: &GroupViewMeta,
) -> Option<u64> {
    let resolved = state
        .nntp
        .resolve_nntp_server(
            &target.server_name,
            Some(&target.server_config),
        )
        .ok()?;
    let pool = state.nntp.pool_for(&resolved);
    let mut cfg = SyncConfig::from_resolved(&resolved, Some(pool));
    cfg.group = Some(target.group_name.clone());
    cfg.max_conns = cfg.max_conns.min(2);

    let st = Arc::clone(state);
    let sid = target.server_id.get();
    let gid = target.group_id;
    let sname = target.server_name.clone();
    let gname = target.group_name.clone();
    let events = Arc::clone(&state.events);
    let job = state.jobs.submit_singleflight(
        sid,
        ServerJobKind::SyncOverview,
        Some(gname.clone()),
        events,
        move |job_id| async move {
            let lock = st.jobs.server_sync_lock(sid);
            let _guard = lock.lock().await;
            match sync_nntp_overviews(&st.meta_db_file, &cfg).await {
                Ok(rep) => {
                    st.set_server_runtime_state(sid, "opened", None);
                    st.events.emit_sync_progress(
                        nnus_proto::SyncProgressEvent {
                            server: sname,
                            group: gname,
                            phase: "overview".to_owned(),
                            done: 1,
                            total: 1,
                        },
                        true,
                    );
                    emit_counts_for_groups(&st, &[gid.get()], true)
                        .await;
                    notify_group_updated(&st, gid).await;
                    Ok(Some(rep.rows_downloaded as u64))
                }
                Err(err) => {
                    warn!(
                        job = job_id,
                        group = %gname,
                        error = %err,
                        "on-demand view sync failed"
                    );
                    st.set_server_runtime_state(
                        sid,
                        "error",
                        Some(err.to_string()),
                    );
                    Err(err.to_string())
                }
            }
        },
    );
    Some(job)
}

/// Handle `view.window`.
pub(crate) async fn handle_view_window(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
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

    let snap_res = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.ring.get_arc(params.snap)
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
    let db_path = state.meta_db_file.clone();

    let sliced = tokio::task::spawn_blocking(move || {
        let reader = open_or_init_reader(&db_path)?;
        snap.slice_window(
            &reader, anchor, at, prev_index, before, after,
        )
        .map_err(|e| {
            (
                RpcErrorCode::StoreError,
                format!("window slice failed: {e}"),
            )
        })
    })
    .await;

    match sliced {
        Ok(Ok(slice)) => {
            let wire = slice.to_wire_json();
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
    state: &Arc<ServerState>,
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
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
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
                    aid: None,
                    index: None,
                    wrapped: false,
                },
                Vec::new(),
            );
        };
        let db_path = state.meta_db_file.clone();
        let snap_for_q = Arc::clone(&snap);
        let q = tokio::task::spawn_blocking(move || {
            find_same_subject_step(
                &db_path,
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
        view_step(snap.entries(), from_idx, dir, pred, count, None)
    };

    let aid = hit_idx
        .and_then(|i| snap.entry_at(i))
        .map(|e| i64::from(e.aid));
    let res = ViewNextResult {
        aid,
        index: hit_idx,
        wrapped: false,
    };
    response_frame(id, &res, Vec::new())
}

fn find_same_subject_step(
    db_path: &Path,
    snap: &ThreadSnapshot,
    anchor_aid: i64,
    from_idx: Option<usize>,
    dir: NavDir,
    count: usize,
) -> Result<Option<usize>, (RpcErrorCode, String)> {
    let reader = open_or_init_reader(db_path)?;
    let (target_hash, aids) = reader
        .same_subject_aids(snap.group_id, snap.epoch, anchor_aid)
        .map_err(map_store_err)?;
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

/// Handle `view.close`.
pub(crate) async fn handle_view_close(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: ViewCloseParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.close params: {err}"),
                );
            }
        };

    let Some(entry_arc) =
        state.views.remove_owned(params.view, session)
    else {
        return response_frame(
            id,
            &ViewCloseResult {
                closed: false,
                seen_merged: 0,
            },
            Vec::new(),
        );
    };

    let merge_payload = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if params.merge_seen && !g.ephemeral {
            g.ring
                .current_snapshot()
                .map(|s| (g.group_id, s.seen_artnums_bitmap()))
        } else {
            None
        }
    };

    let seen_merged = if let Some((gid, seen_bm)) = merge_payload {
        if seen_bm.is_empty() {
            0
        } else {
            let st = Arc::clone(state);
            let res = tokio::task::spawn_blocking(move || {
                with_writer_sync(&st.writer, &st.meta_db_file, |w| {
                    w.merge_seen_bitmap(gid, seen_bm)
                })
            })
            .await;
            match res {
                Ok(Ok(n)) => n,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("view.close merge failed: {err}"),
                    );
                }
            }
        }
    } else {
        0
    };

    response_frame(
        id,
        &ViewCloseResult {
            closed: true,
            seen_merged,
        },
        Vec::new(),
    )
}

/// Rebuild next snapshots for any open views pointing at `gid` and
/// broadcast `view.grew` events without mutating the old snapshots.
pub(crate) async fn notify_group_updated(
    state: &Arc<ServerState>,
    gid: GroupId,
) {
    let specs = state.views.specs_for_group(gid);
    if specs.is_empty() {
        return;
    }

    for spec in specs {
        let db_path = state.meta_db_file.clone();
        let next_ver = spec.prev_snap.snap.saturating_add(1);
        let prev_ver = spec.prev_snap.snap;
        let prev_snap = Arc::clone(&spec.prev_snap);
        let collapsed = spec.collapsed_roots.clone();
        let rebuilt = tokio::task::spawn_blocking(move || {
            let reader = StoreReader::open(&db_path).ok()?;
            let next = ThreadSnapshot::build_filtered(
                &reader,
                spec.group_id,
                next_ver,
                spec.mode,
                spec.sort,
                &collapsed,
                spec.filter,
            )
            .ok()?;
            let pending = next
                .entries()
                .iter()
                .filter(|e| {
                    prev_snap
                        .index_of(Aid::new(i64::from(e.aid)))
                        .is_none()
                })
                .count();
            Some((next, pending))
        })
        .await;

        if let Ok(Some((next, pending))) = rebuilt
            && (pending > 0 || next.len() != spec.prev_snap.len())
            && let Some(pushed_ver) = state.views.push_next_snapshot(
                spec.view_id,
                prev_ver,
                next,
            )
        {
            state.events.emit_view_grew(ViewGrewEvent {
                view: spec.view_id,
                snap_next: pushed_ver,
                pending,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use nnus_proto::{EventEnvelope, FrameKind, ResponseEnvelope};
    use nnus_store::{
        MarkOp, StoreReader, StoreWriter, parse_overview_tsv_line,
    };
    use nnus_thread::import_and_stitch_overviews;
    use tokio::sync::{Mutex as AsyncMutex, watch};

    use super::*;
    use crate::events::EventHub;
    use crate::jobs::JobCoordinator;
    use crate::stage::StageManager;

    fn test_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nnus-views-test-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn make_state(dir: &std::path::Path) -> Arc<ServerState> {
        let (tx, _) = watch::channel(0u64);
        Arc::new(ServerState::new_for_tests(
            dir.join("meta.sqlite"),
            dir.join("cache"),
            dir.join("config.toml"),
            Arc::new(StageManager::new(None, None, None)),
            Arc::new(AsyncMutex::new(())),
            Arc::new(JobCoordinator::new()),
            tx,
            Arc::new(EventHub::new()),
        ))
    }

    fn seed_group(
        db: &std::path::Path,
        count: usize,
    ) -> Result<(ServerId, GroupId), String> {
        let w = StoreWriter::open(db).map_err(|e| e.to_string())?;
        let sid = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let mut rows = Vec::with_capacity(count);
        for i in 1..=count {
            let parent_ref = if i > 1 && i % 5 != 1 {
                format!("<msg{}@v.test>", i - 1)
            } else {
                String::new()
            };
            let line = format!(
                concat!(
                    "comp.views\t{0}\tSubject {0}\t",
                    "Alice {0} <a{0}@v.test>\t",
                    "Thu, 01 Jan 2026 00:{1:02}:{2:02} +0000\t",
                    "<msg{0}@v.test>\t{3}\t120\t10\t",
                    "Xref: local comp.views:{0}"
                ),
                i,
                (i / 60) % 60,
                i % 60,
                parent_ref
            );
            let parsed = parse_overview_tsv_line(&line)
                .ok_or_else(|| format!("bad overview: {line}"))?;
            rows.push(parsed);
        }
        import_and_stitch_overviews(&w, sid, rows)
            .map_err(|e| e.to_string())?;
        let gid = w
            .ensure_group(sid, "comp.views", 0)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
        Ok((sid, gid))
    }

    fn decode_resp<T: serde::de::DeserializeOwned>(
        frame: &RawFrame,
    ) -> Result<T, String> {
        if frame.kind != FrameKind::Response {
            return Err(format!(
                "expected response, got {:?}: {}",
                frame.kind,
                String::from_utf8_lossy(&frame.json)
            ));
        }
        let env: ResponseEnvelope =
            serde_json::from_slice(&frame.json)
                .map_err(|e| e.to_string())?;
        serde_json::from_value(env.r).map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn view_lifecycle_snap_expired_grew_and_seen_merge()
    -> Result<(), String> {
        let dir = test_dir("lifecycle");
        let state = make_state(&dir);
        let (sid, gid) = seed_group(&state.meta_db_file, 15)?;
        let mut ev_rx = state.events.subscribe();

        // Open view (all unread = 15, unseen = 15).
        let open_frame = handle_view_open(
            1,
            json!({"group": gid.get(), "all": false}),
            &state,
            "sess-a",
        )
        .await;
        let opened: ViewOpenResult = decode_resp(&open_frame)?;
        assert_eq!(opened.snap, 1);
        assert_eq!(opened.total, 15);
        assert_eq!(opened.unseen, 15);
        assert_eq!(opened.cols.len(), 9);

        // Fetch window anchored at first unread.
        let win1 = handle_view_window(
            2,
            json!({
                "view": opened.view,
                "snap": 1,
                "at": "first-unread",
                "before": 2,
                "after": 5
            }),
            &state,
            "sess-a",
        )
        .await;
        let win1_val: serde_json::Value = decode_resp(&win1)?;
        assert_eq!(win1_val["snap"], 1);
        assert_eq!(win1_val["total"], 15);
        let anchor_aid = win1_val["anchor"]
            .as_i64()
            .ok_or_else(|| "missing anchor".to_owned())?;

        // Insert 3 new articles -> notify_group_updated pushes snap 2
        // and broadcasts view.grew without mutating snap 1.
        {
            let w = StoreWriter::open(&state.meta_db_file)
                .map_err(|e| e.to_string())?;
            let new_rows: Vec<_> = (16..=18)
                .map(|i| {
                    let line = format!(
                        concat!(
                            "comp.views\t{0}\tNew {0}\t",
                            "Bob <b@v.test>\t",
                            "Thu, 01 Jan 2026 01:00:{0:02} +0000\t",
                            "<msg{0}@v.test>\t\t100\t8\t",
                            "Xref: local comp.views:{0}"
                        ),
                        i
                    );
                    parse_overview_tsv_line(&line)
                })
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| "bad new rows".to_owned())?;
            import_and_stitch_overviews(&w, sid, new_rows)
                .map_err(|e| e.to_string())?;
            w.shutdown().map_err(|e| e.to_string())?;
        }

        notify_group_updated(&state, gid).await;
        let ev_frame = ev_rx
            .try_recv()
            .map_err(|e| format!("missing view.grew: {e}"))?;
        let ev_env: EventEnvelope =
            serde_json::from_slice(&ev_frame.json)
                .map_err(|e| e.to_string())?;
        assert_eq!(ev_env.m, "view.grew");
        let grew: ViewGrewEvent = serde_json::from_value(ev_env.p)
            .map_err(|e| e.to_string())?;
        assert_eq!(grew.view, opened.view);
        assert_eq!(grew.snap_next, 2);
        assert_eq!(grew.pending, 3);

        // Old snap 1 is still readable and still has total 15.
        let win1_again = handle_view_window(
            3,
            json!({
                "view": opened.view,
                "snap": 1,
                "anchor": anchor_aid,
                "before": 2,
                "after": 5
            }),
            &state,
            "sess-a",
        )
        .await;
        let w1_val: serde_json::Value = decode_resp(&win1_again)?;
        assert_eq!(w1_val["total"], 15);
        assert_eq!(w1_val["anchor"], anchor_aid);

        // Push snap 3 so snap 1 is evicted -> snap_expired with
        // current_snap == 3.
        {
            let w = StoreWriter::open(&state.meta_db_file)
                .map_err(|e| e.to_string())?;
            let line = concat!(
                "comp.views\t19\tNew 19\tBob <b@v.test>\t",
                "Thu, 01 Jan 2026 01:05:00 +0000\t",
                "<msg19@v.test>\t\t100\t8\t",
                "Xref: local comp.views:19"
            );
            let parsed = parse_overview_tsv_line(line)
                .ok_or_else(|| "bad row 19".to_owned())?;
            import_and_stitch_overviews(&w, sid, vec![parsed])
                .map_err(|e| e.to_string())?;
            w.shutdown().map_err(|e| e.to_string())?;
        }
        notify_group_updated(&state, gid).await;

        let expired = handle_view_window(
            4,
            json!({
                "view": opened.view,
                "snap": 1,
                "anchor": anchor_aid
            }),
            &state,
            "sess-a",
        )
        .await;
        assert_eq!(expired.kind, FrameKind::Error);
        let err_env: nnus_proto::ErrorEnvelope =
            serde_json::from_slice(&expired.json)
                .map_err(|e| e.to_string())?;
        assert_eq!(err_env.e.code, "snap_expired");
        let cur = err_env
            .e
            .data
            .as_ref()
            .and_then(|d| d["current_snap"].as_u64());
        assert_eq!(cur, Some(3));

        // Close with merge_seen=true -> merges all 19 visible artnums
        // into mark[Seen].
        let closed_f = handle_view_close(
            5,
            json!({"view": opened.view, "merge_seen": true}),
            &state,
            "sess-a",
        )
        .await;
        let closed: ViewCloseResult = decode_resp(&closed_f)?;
        assert!(closed.closed);
        assert_eq!(closed.seen_merged, 19);

        // Reopen: unseen count is now 0!
        let open2_f = handle_view_open(
            6,
            json!({"group": gid.get(), "all": false}),
            &state,
            "sess-a",
        )
        .await;
        let open2: ViewOpenResult = decode_resp(&open2_f)?;
        assert_eq!(open2.unseen, 0);

        // Ephemeral view must not merge seen on close.
        let w = StoreWriter::open(&state.meta_db_file)
            .map_err(|e| e.to_string())?;
        let line20 = concat!(
            "comp.views\t20\tNew 20\tBob <b@v.test>\t",
            "Thu, 01 Jan 2026 01:06:00 +0000\t",
            "<msg20@v.test>\t\t100\t8\t",
            "Xref: local comp.views:20"
        );
        let p20 = parse_overview_tsv_line(line20)
            .ok_or_else(|| "bad row 20".to_owned())?;
        import_and_stitch_overviews(&w, sid, vec![p20])
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;

        let eph_f = handle_view_open(
            7,
            json!({
                "group": gid.get(),
                "all": true,
                "ephemeral": true
            }),
            &state,
            "sess-a",
        )
        .await;
        let eph: ViewOpenResult = decode_resp(&eph_f)?;
        assert_eq!(eph.unseen, 1);
        let eph_close_f = handle_view_close(
            8,
            json!({"view": eph.view, "merge_seen": true}),
            &state,
            "sess-a",
        )
        .await;
        let eph_close: ViewCloseResult = decode_resp(&eph_close_f)?;
        assert_eq!(eph_close.seen_merged, 0);

        // Verify 8-view-per-session cap evicts LRU and returns
        // stale_view.
        let mut handles = Vec::new();
        for _ in 0..9 {
            let f = handle_view_open(
                9,
                json!({"group": gid.get(), "all": true}),
                &state,
                "sess-cap",
            )
            .await;
            let r: ViewOpenResult = decode_resp(&f)?;
            handles.push(r.view);
        }
        let evicted = handle_view_window(
            10,
            json!({"view": handles[0], "snap": 1}),
            &state,
            "sess-cap",
        )
        .await;
        assert_eq!(evicted.kind, FrameKind::Error);
        let evicted_err: nnus_proto::ErrorEnvelope =
            serde_json::from_slice(&evicted.json)
                .map_err(|e| e.to_string())?;
        assert_eq!(evicted_err.e.code, "stale_view");
        state.views.drop_session("sess-cap");

        // Disconnect drops remaining session views cleanly.
        assert_eq!(state.views.count(), 1);
        state.views.drop_session("sess-a");
        assert_eq!(state.views.count(), 0);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn view_next_goto_artnum_and_100k_scrolls_zero_drift()
    -> Result<(), String> {
        let dir = test_dir("random-scroll-100k");
        let state = make_state(&dir);
        let (_, gid) = seed_group(&state.meta_db_file, 200)?;

        // Mark even articles read so unread navigation skips them.
        {
            let w = StoreWriter::open(&state.meta_db_file)
                .map_err(|e| e.to_string())?;
            let evens: Vec<u32> =
                (2..=200).step_by(2).map(|n| n as u32).collect();
            w.apply_marks(gid, evens, MarkOp::Read)
                .map_err(|e| e.to_string())?;
            w.shutdown().map_err(|e| e.to_string())?;
        }

        let open_f = handle_view_open(
            1,
            json!({"group": gid.get(), "all": true}),
            &state,
            "sess-scroll",
        )
        .await;
        let opened: ViewOpenResult = decode_resp(&open_f)?;
        assert_eq!(opened.total, 200);
        assert_eq!(opened.unread, 100);

        // `G g` goto by artnum resolves directly to article #77.
        let goto_f = handle_view_window(
            2,
            json!({
                "view": opened.view,
                "snap": 1,
                "artnum": 77,
                "before": 3,
                "after": 3
            }),
            &state,
            "sess-scroll",
        )
        .await;
        let goto_v: serde_json::Value = decode_resp(&goto_f)?;
        let aid77 = goto_v["anchor"]
            .as_i64()
            .ok_or_else(|| "missing anchor for #77".to_owned())?;

        // `view.next` steps forward 3 unread articles.
        let next_f = handle_view_next(
            3,
            json!({
                "view": opened.view,
                "from": aid77,
                "dir": 1,
                "pred": "unread",
                "n": 3
            }),
            &state,
            "sess-scroll",
        )
        .await;
        let next_r: ViewNextResult = decode_resp(&next_f)?;
        assert!(next_r.aid.is_some());
        assert!(
            next_r.index
                > goto_v["index"].as_u64().map(|u| u as usize)
        );

        // 100,000 deterministic random anchored window scrolls:
        // verify zero anchor drift (effective anchor == requested
        // anchor, index == snapshot.index_of(anchor), start_index
        // aligns rows[index - start_index] == anchor).
        let reader = StoreReader::open(&state.meta_db_file)
            .map_err(|e| e.to_string())?;
        let entry_arc = state
            .views
            .get_owned(opened.view, "sess-scroll")
            .ok_or_else(|| "missing view".to_owned())?;
        let snap = {
            let g = entry_arc
                .lock()
                .map_err(|_| "poisoned".to_owned())?;
            g.ring.get_arc(1).map_err(|e| e.to_string())?
        };
        let entries = snap.entries();
        let len = entries.len();
        let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut anchor_idx = 0usize;
        for step in 0..100_000usize {
            // SplitMix64 step.
            rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            let r = z ^ (z >> 31);

            let delta = ((r % 41) as isize) - 20;
            anchor_idx =
                anchor_idx.saturating_add_signed(delta).min(len - 1);
            let target_aid = entries[anchor_idx].aid;
            let before = ((r >> 8) % 25) as usize;
            let after = ((r >> 16) % 50) as usize;
            let expected_start = anchor_idx.saturating_sub(before);
            let expected_end = anchor_idx
                .saturating_add(1)
                .saturating_add(after)
                .min(len);

            // Every 500th step run full SQLite slice hydration;
            // all 100k steps validate anchor & index bounds exactly.
            if step % 500 == 0 {
                let slice = snap
                    .slice_window(
                        &reader,
                        Some(Aid::new(i64::from(target_aid))),
                        WindowAnchorPos::First,
                        Some(anchor_idx),
                        before,
                        after,
                    )
                    .map_err(|e| e.to_string())?;
                assert_eq!(slice.anchor, target_aid);
                assert_eq!(slice.index, anchor_idx);
                assert!(!slice.fallback);
                assert_eq!(slice.start_index, expected_start);
                assert_eq!(
                    slice.rows.len(),
                    expected_end - expected_start
                );
                let rel = slice.index - slice.start_index;
                assert_eq!(slice.rows[rel].entry.aid, target_aid);
            } else {
                let resolved =
                    snap.index_of(Aid::new(i64::from(target_aid)));
                assert_eq!(resolved, Some(anchor_idx));
                assert_eq!(entries[anchor_idx].aid, target_aid);
            }
        }

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
