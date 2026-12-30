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

//! `view.open` and `view.close` RPC handlers.

use std::collections::HashSet;
use std::sync::Arc;

use nnus_core::{GroupId, ServerId};
use nnus_proto::{
    RawFrame, RpcErrorCode, ViewCloseParams, ViewCloseResult,
    ViewOpenParams, ViewOpenResult,
};
use nnus_store::{GroupKind, GroupViewMeta, LEVEL_ZOMBIE};
use nnus_sync::{SyncConfig, sync_nntp_overviews};
use nnus_thread::{
    HeaderSlab, SUMMARY_COLS, SnapshotFilter, SnapshotSpec,
    ThreadSnapshot,
};
use tracing::warn;

use super::events::notify_group_updated;
use super::{ViewInsertSpec, lock_entry, map_mode, map_sort};
use crate::errors::{error_frame, map_store_err, response_frame};
use crate::jobs::ServerJobKind;
use crate::search::{
    BuiltSearchView, execute_and_build_search_view_blocking,
    parse_saved_search_params,
};
use crate::state::DaemonState;

fn resolve_view_target_group(
    state: &DaemonState,
    params: &ViewOpenParams,
) -> Result<GroupViewMeta, (RpcErrorCode, String)> {
    state.store.with_reader(|reader| {
        let gid = if let Some(raw_gid) = params.group_id {
            GroupId::new(raw_gid)
        } else if let Some(ref gname) = params.group {
            let gname = gname.trim();
            if gname.is_empty() {
                return Err((
                    RpcErrorCode::InvalidParams,
                    "group must not be empty".to_owned(),
                ));
            }
            let srv = if let Some(sid) = params.server_id {
                reader.server_by_id(ServerId::new(sid))
            } else if let Some(ref sname) = params.server {
                reader.server_by_name(sname.trim())
            } else {
                return Err((
                    RpcErrorCode::InvalidParams,
                    "server or server_id is required with group"
                        .to_owned(),
                ));
            }
            .map_err(map_store_err)?
            .ok_or_else(|| {
                (
                    RpcErrorCode::NotFound,
                    "server not found".to_owned(),
                )
            })?;
            let sid = ServerId::new(srv.id);
            if let Some(existing) = reader
                .resolve_group_on_server(gname, Some(&srv.name))
                .map_err(map_store_err)?
            {
                existing
            } else {
                state.store.with_writer(|w| {
                    let g = w.ensure_group(sid, gname, 0)?;
                    let _ = w.set_group_level(g, LEVEL_ZOMBIE)?;
                    Ok(g)
                })?
            }
        } else {
            return Err((
                RpcErrorCode::InvalidParams,
                "view.open requires group_id or (server, group)"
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
    })
}

fn compute_group_read_only(
    server_kind: &str,
    group_kind: i64,
    server_config: &str,
) -> bool {
    if group_kind == GroupKind::Feed.as_i64() || server_kind == "feed"
    {
        return true;
    }
    if group_kind == GroupKind::Search.as_i64()
        || server_kind == "search"
    {
        return false;
    }
    let cfg_ro =
        serde_json::from_str::<serde_json::Value>(server_config)
            .ok()
            .and_then(|v| {
                v.get("read_only")
                    .and_then(serde_json::Value::as_bool)
            });
    match server_kind {
        "nntp" => cfg_ro.unwrap_or(true),
        _ => cfg_ro.unwrap_or(false),
    }
}

/// Handle `view.open`.
pub(crate) async fn handle_view_open(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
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

    enum BuiltViewKind {
        Group {
            target: GroupViewMeta,
            snap: Box<ThreadSnapshot>,
            slab: Box<HeaderSlab>,
            last_sync: Option<i64>,
        },
        SavedSearch {
            target: GroupViewMeta,
            built: Box<BuiltSearchView>,
        },
    }

    let st = Arc::clone(state);
    let p_clone = params.clone();
    let built = tokio::task::spawn_blocking(move || {
        let target = resolve_view_target_group(&st, &p_clone)?;
        if target.group_kind == GroupKind::Search.as_i64() {
            let Some(spec) = parse_saved_search_params(
                target.group_params.as_deref(),
            ) else {
                return Err((
                    RpcErrorCode::InvalidParams,
                    format!(
                        "search group '{}' has no query parameters",
                        target.group_name
                    ),
                ));
            };
            let built_search =
                execute_and_build_search_view_blocking(
                    &st,
                    target.group_id,
                    &spec.q,
                    &spec.scope,
                    spec.limit,
                    mode,
                    sort,
                )?;
            return Ok(BuiltViewKind::SavedSearch {
                target,
                built: Box::new(built_search),
            });
        }
        st.store.with_reader(|reader| {
            let empty = HashSet::new();
            let (snap, slab) = ThreadSnapshot::build_with_headers(
                reader,
                &SnapshotSpec {
                    group_id: target.group_id,
                    snap: 1,
                    mode,
                    sort,
                    collapsed_roots: &empty,
                    filter,
                    extra_aids: &empty,
                },
            )
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("failed building snapshot: {e}"),
                )
            })?;
            let last_sync =
                st.last_group_sync(target.group_id).or_else(|| {
                    reader
                        .group_last_sync_fallback(
                            target.group_id,
                            target.server_id,
                            &target.server_kind,
                            target.group_kind,
                        )
                        .ok()
                        .flatten()
                });
            Ok(BuiltViewKind::Group {
                target,
                snap: Box::new(snap),
                slab: Box::new(slab),
                last_sync,
            })
        })
    })
    .await;

    match built {
        Ok(Ok(BuiltViewKind::SavedSearch { target, built })) => {
            let BuiltSearchView {
                snap,
                slab,
                meta,
                outcome,
            } = *built;
            let total = snap.len();
            let unread = snap.unread_count();
            let unseen = snap.unseen_count();
            let q = meta.query.clone();
            let sc = meta.scope.clone();
            let view_id = state.views.insert(ViewInsertSpec {
                session: session.to_owned(),
                group_id: target.group_id,
                server_kind: "search".to_owned(),
                group_kind: target.group_kind,
                read_only: false,
                mode,
                sort,
                filter: SnapshotFilter::all(),
                ephemeral: params.ephemeral,
                search: Some(meta),
                initial: snap,
                header_slab: Some(Arc::new(slab)),
            });
            let res = ViewOpenResult {
                view: view_id,
                snap: 1,
                group_id: target.group_id.get(),
                group: target.group_name,
                server: target.server_name,
                server_kind: "search".to_owned(),
                group_kind: target.group_kind,
                read_only: false,
                last_sync: None,
                total,
                unread,
                unseen,
                ephemeral: params.ephemeral,
                cols: SUMMARY_COLS
                    .iter()
                    .map(|&s| s.to_owned())
                    .collect(),
                job: None,
                search_query: Some(q),
                search_scope: Some(sc),
                partial: outcome.partial,
                unindexed: outcome.unindexed,
                truncated: outcome.truncated,
                like_fallback: outcome.used_like_fallback,
            };
            response_frame(id, &res, Vec::new())
        }
        Ok(Ok(BuiltViewKind::Group {
            target,
            snap,
            slab,
            last_sync,
        })) => {
            let total = snap.len();
            let unread = snap.unread_count();
            let unseen = snap.unseen_count();
            let read_only = compute_group_read_only(
                &target.server_kind,
                target.group_kind,
                &target.server_config,
            );
            let view_id = state.views.insert(ViewInsertSpec {
                session: session.to_owned(),
                group_id: target.group_id,
                server_kind: target.server_kind.clone(),
                group_kind: target.group_kind,
                read_only,
                mode,
                sort,
                filter,
                ephemeral: params.ephemeral,
                search: None,
                initial: *snap,
                header_slab: Some(Arc::new(*slab)),
            });

            // Zero-cache remote NNTP or local Maildir group (e.g.
            // Browse RET or G M): dispatch a non-blocking
            // singleflight sync so `view.grew` populates the view as
            // headers arrive.
            let job = if params.auto_sync
                && target.ov_high == 0
                && total == 0
                && matches!(
                    target.server_kind.as_str(),
                    "nntp" | "imap" | "maildir" | "feed"
                )
                && (target.server_kind == "feed"
                    || !state.is_server_blocked_for_kind(
                        target.server_id.get(),
                        &target.server_kind,
                        target.server_state,
                    )) {
                submit_single_group_sync(state, &target)
            } else {
                None
            };

            let res = ViewOpenResult {
                view: view_id,
                snap: 1,
                group_id: target.group_id.get(),
                group: target.group_name,
                server: target.server_name,
                server_kind: target.server_kind,
                group_kind: target.group_kind,
                read_only,
                last_sync,
                total,
                unread,
                unseen,
                ephemeral: params.ephemeral,
                cols: SUMMARY_COLS
                    .iter()
                    .map(|&s| s.to_owned())
                    .collect(),
                job,
                search_query: None,
                search_scope: None,
                partial: false,
                unindexed: 0,
                truncated: false,
                like_fallback: false,
            };
            response_frame(id, &res, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("view.open task failed: {err}"),
        ),
    }
}

/// Submit a singleflight background sync job when opening an empty
/// NNTP or Maildir group in `view.open` or requesting `/ N`.
pub(super) fn submit_single_group_sync(
    state: &Arc<DaemonState>,
    target: &GroupViewMeta,
) -> Option<u64> {
    if target.server_kind == "maildir" {
        return submit_single_maildir_sync(state, target);
    }
    if target.server_kind == "imap" {
        return crate::imap_idle::submit_imap_mailbox_sync(
            state,
            target.server_id.get(),
            target.server_name.clone(),
            target.server_config.clone(),
            target.group_id,
            target.group_name.clone(),
        );
    }
    if target.server_kind == "feed" {
        return crate::feeds::submit_single_feed_sync(state, target);
    }
    let resolved = state
        .nntp()
        .resolve_nntp_server(
            &target.server_name,
            Some(&target.server_config),
        )
        .ok()?;
    let pool = state.nntp().pool_for(&resolved);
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
            let writer = match st.shared_writer().await {
                Ok(w) => w,
                Err(err) => {
                    st.set_server_runtime_state(
                        sid,
                        "error",
                        Some(err.clone()),
                    );
                    return Err(err);
                }
            };
            match sync_nntp_overviews(
                &writer,
                st.store.reader_pool(),
                &cfg,
            )
            .await
            {
                Ok(rep) => {
                    st.set_server_runtime_state(sid, "opened", None);
                    st.record_group_sync(gid);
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
                    st.emit_counts_for_groups(&[gid.get()], true)
                        .await;
                    notify_group_updated(&st, gid).await;
                    st.notify_index_dirty();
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

fn submit_single_maildir_sync(
    state: &Arc<DaemonState>,
    target: &GroupViewMeta,
) -> Option<u64> {
    let resolved = nnus_sync::resolve_maildir_server(
        state.nntp(),
        &target.server_name,
        Some(&target.server_config),
    )
    .ok()?;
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
            let store = st.store.clone();
            let gname_scan = gname.clone();
            let res = tokio::task::spawn_blocking(move || {
                store
                    .with_writer_and_reader(|w, r| {
                        nnus_sync::sync_maildir_folder(
                            w,
                            r,
                            &resolved,
                            gid,
                            &gname_scan,
                            false,
                        )
                        .map_err(|e| {
                            (
                                crate::errors::map_sync_err_code(&e),
                                e.to_string(),
                            )
                        })
                    })
                    .map_err(|(_, msg)| msg)
            })
            .await
            .map_err(|e| e.to_string())?;
            match res {
                Ok(rep) => {
                    st.set_server_runtime_state(sid, "opened", None);
                    st.record_group_sync(gid);
                    st.events.emit_sync_progress(
                        nnus_proto::SyncProgressEvent {
                            server: sname,
                            group: gname,
                            phase: "maildir".to_owned(),
                            done: 1,
                            total: 1,
                        },
                        true,
                    );
                    st.emit_counts_for_groups(&[gid.get()], true)
                        .await;
                    notify_group_updated(&st, gid).await;
                    st.notify_index_dirty();
                    Ok(Some(rep.added as u64))
                }
                Err(err) => {
                    warn!(
                        job = job_id,
                        group = %gname,
                        error = %err,
                        "on-demand maildir view sync failed"
                    );
                    st.set_server_runtime_state(
                        sid,
                        "error",
                        Some(err.clone()),
                    );
                    Err(err)
                }
            }
        },
    );
    Some(job)
}

/// Handle `view.close`.
pub(crate) async fn handle_view_close(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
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
        let g = lock_entry(&entry_arc);
        if params.merge_seen && !g.ephemeral && g.search.is_none() {
            Some((
                g.group_id,
                g.uncollapsed_snap.seen_artnums_bitmap(),
            ))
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
                st.store.with_writer(|w| {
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
