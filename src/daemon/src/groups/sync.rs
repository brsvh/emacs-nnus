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

//! `sync.now`, `group.backfill`, and server overview sync workers.

use std::collections::BTreeMap;
use std::sync::Arc;

use nnus_core::GroupId;
use nnus_proto::{
    GroupBackfillParams, GroupBackfillResult, JobStateEvent,
    RawFrame, RpcErrorCode, SyncNowParams, SyncNowResult,
    SyncProgressEvent,
};
use nnus_store::{
    GroupSyncTarget, LEVEL_SUBSCRIBED_MAX, ServerRow,
    validate_group_level,
};
use nnus_sync::{
    BackfillConfig, SyncConfig, backfill_nntp_group,
    resolve_imap_server, resolve_maildir_server, sync_imap_mailbox,
    sync_maildir_folder, sync_nntp_overviews,
};
use tokio::task::JoinSet;
use tracing::warn;

use super::selector_ids;
use crate::errors::{
    error_frame, map_store_err, map_sync_err_code, response_frame,
};
use crate::jobs::ServerJobKind;
use crate::state::DaemonState;

/// Submit a singleflight overview sync job for subscribed groups on
/// a single server (used by the optional periodic scheduler).
pub(crate) fn submit_server_sync_job(
    state: Arc<DaemonState>,
    srv: ServerRow,
) -> u64 {
    let sid_i64 = srv.id;
    let jobs = Arc::clone(&state.jobs);
    let events = Arc::clone(&state.events);
    jobs.submit_singleflight(
        sid_i64,
        ServerJobKind::SyncOverview,
        None,
        events,
        move |job| async move {
            let store = state.store.clone();
            let targets = tokio::task::spawn_blocking(move || {
                store
                    .with_reader(|r| {
                        r.group_sync_targets(
                            None,
                            Some(LEVEL_SUBSCRIBED_MAX),
                        )
                        .map_err(map_store_err)
                    })
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|t| t.server_id.get() == sid_i64)
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            if targets.is_empty() {
                return Ok(Some(0));
            }
            let (done, err) = run_server_sync_targets(
                job, sid_i64, targets, &state,
            )
            .await;
            match err {
                Some(e) => Err(e),
                None => Ok(Some(done)),
            }
        },
    )
}

/// Handle `sync.now`: dispatch per-server singleflight background
/// overview sync jobs and immediately return `{job}` handles.
pub(crate) async fn handle_sync_now(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: SyncNowParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid sync.now params: {err}"),
                );
            }
        };

    let target_ids = match selector_ids(&params.groups) {
        Ok(ids) => ids.map(<[i64]>::to_vec),
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };
    if let Some(lv) = params.level_max
        && validate_group_level(lv).is_err()
    {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "level_max must be within 1..=9".to_owned(),
        );
    }

    let is_all = target_ids.is_none();
    let store = state.store.clone();
    let lv_max = params.level_max.or(Some(LEVEL_SUBSCRIBED_MAX));
    let targets_res = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            let targets = reader
                .group_sync_targets(target_ids.as_deref(), lv_max)
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("target query failed: {e}"),
                    )
                })?;
            let servers = reader.server_list().map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server.list failed: {e}"),
                )
            })?;
            Ok((targets, servers))
        })
    })
    .await;

    let (targets, servers) = match targets_res {
        Ok(Ok(pair)) => pair,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("sync.now lookup failed: {err}"),
            );
        }
    };

    let srv_by_id: BTreeMap<i64, ServerRow> =
        servers.into_iter().map(|s| (s.id, s)).collect();
    let filtered: Vec<GroupSyncTarget> = targets
        .into_iter()
        .filter(|t| {
            let sid_i64 = t.server_id.get();
            let Some(srv) = srv_by_id.get(&sid_i64) else {
                return false;
            };
            let blocked = if t.server_kind == "feed" {
                state.is_server_denied(sid_i64, srv.state)
                    || state.is_server_explicitly_offline(
                        sid_i64, srv.state,
                    )
            } else {
                state.is_server_blocked_for_kind(
                    sid_i64,
                    &t.server_kind,
                    srv.state,
                )
            };
            matches!(
                t.server_kind.as_str(),
                "nntp" | "imap" | "maildir" | "feed"
            ) && !blocked
                && (!is_all || !srv.ephemeral)
        })
        .collect();

    let st = Arc::clone(state);
    let job = if is_all {
        let events = Arc::clone(&state.events);
        state.jobs.submit_singleflight(
            0,
            ServerJobKind::SyncOverview,
            None,
            events,
            move |job| async move {
                run_parallel_sync_targets(job, filtered, st).await
            },
        )
    } else {
        let job = state.jobs.next_id();
        let single_sid = filtered
            .first()
            .filter(|first| {
                filtered
                    .iter()
                    .all(|t| t.server_id == first.server_id)
            })
            .map(|t| t.server_id.get());
        st.events.emit_job_state(JobStateEvent {
            job,
            kind: "sync".to_owned(),
            state: "queued".to_owned(),
            error: None,
            server_id: single_sid,
            count: None,
        });
        tokio::spawn(async move {
            st.events.emit_job_state(JobStateEvent {
                job,
                kind: "sync".to_owned(),
                state: "running".to_owned(),
                error: None,
                server_id: single_sid,
                count: None,
            });
            match run_parallel_sync_targets(
                job,
                filtered,
                Arc::clone(&st),
            )
            .await
            {
                Ok(count) => {
                    st.events.emit_job_state(JobStateEvent {
                        job,
                        kind: "sync".to_owned(),
                        state: "done".to_owned(),
                        error: None,
                        server_id: single_sid,
                        count,
                    });
                }
                Err(err) => {
                    st.events.emit_job_state(JobStateEvent {
                        job,
                        kind: "sync".to_owned(),
                        state: "failed".to_owned(),
                        error: Some(err),
                        server_id: single_sid,
                        count: None,
                    });
                }
            }
        });
        job
    };

    response_frame(id, &SyncNowResult { job }, Vec::new())
}

async fn run_parallel_sync_targets(
    job: u64,
    targets: Vec<GroupSyncTarget>,
    state: Arc<DaemonState>,
) -> Result<Option<u64>, String> {
    let mut by_server: BTreeMap<i64, Vec<GroupSyncTarget>> =
        BTreeMap::new();
    for t in targets {
        by_server.entry(t.server_id.get()).or_default().push(t);
    }

    let mut set = JoinSet::new();
    for (sid_i64, grp_targets) in by_server {
        let st = Arc::clone(&state);
        set.spawn(async move {
            run_server_sync_targets(job, sid_i64, grp_targets, &st)
                .await
        });
    }

    let mut total_done = 0u64;
    let mut last_err: Option<String> = None;
    while let Some(res) = set.join_next().await {
        match res {
            Ok((done, err)) => {
                total_done += done;
                if err.is_some() {
                    last_err = err;
                }
            }
            Err(err) => {
                last_err = Some(err.to_string());
            }
        }
    }

    match last_err {
        Some(err) => Err(err),
        None => Ok(Some(total_done)),
    }
}

async fn run_server_sync_targets(
    job: u64,
    sid_i64: i64,
    targets: Vec<GroupSyncTarget>,
    state: &Arc<DaemonState>,
) -> (u64, Option<String>) {
    let lock = state.jobs.server_sync_lock(sid_i64);
    let _guard = lock.lock().await;

    if targets.first().is_some_and(|t| t.server_kind == "feed") {
        return crate::feeds::poll_feed_server_targets(
            job, sid_i64, targets, state,
        )
        .await;
    }

    let total = targets.len() as u64;
    let mut done = 0u64;
    let mut last_err: Option<String> = None;

    for t in targets {
        let sync_res: Result<&'static str, String> =
            if t.server_kind == "maildir" {
                sync_single_maildir_target(job, sid_i64, &t, state)
                    .await
                    .map(|()| "maildir")
            } else if t.server_kind == "imap" {
                sync_single_imap_target(job, sid_i64, &t, state)
                    .await
                    .map(|()| "imap")
            } else {
                sync_single_nntp_target(job, sid_i64, &t, state)
                    .await
                    .map(|()| "overview")
            };

        match sync_res {
            Ok(phase) => {
                state.set_server_runtime_state(
                    sid_i64, "opened", None,
                );
                state.record_group_sync(t.group_id);
                done += 1;
                state.events.emit_sync_progress(
                    SyncProgressEvent {
                        server: t.server_name.clone(),
                        group: t.group_name.clone(),
                        phase: phase.to_owned(),
                        done,
                        total,
                    },
                    done == total,
                );
                state
                    .emit_counts_for_groups(&[t.group_id.get()], true)
                    .await;
                crate::views::notify_group_updated(state, t.group_id)
                    .await;
                state.notify_index_dirty();
            }
            Err(err) => {
                warn!(
                    job,
                    group = %t.group_name,
                    error = %err,
                    "sync.now group failed"
                );
                state.set_server_runtime_state(
                    sid_i64,
                    "error",
                    Some(err.clone()),
                );
                last_err = Some(err);
            }
        }
    }

    (done, last_err)
}

async fn sync_single_maildir_target(
    _job: u64,
    _sid_i64: i64,
    t: &GroupSyncTarget,
    state: &Arc<DaemonState>,
) -> Result<(), String> {
    let resolved = resolve_maildir_server(
        state.nntp(),
        &t.server_name,
        Some(&t.server_config),
    )
    .map_err(|e| e.to_string())?;
    let store = state.store.clone();
    let gid = t.group_id;
    let gname = t.group_name.clone();
    tokio::task::spawn_blocking(move || {
        store
            .with_writer_and_reader(|w, r| {
                sync_maildir_folder(
                    w, r, &resolved, gid, &gname, false,
                )
                .map(|_| ())
                .map_err(|e| (map_sync_err_code(&e), e.to_string()))
            })
            .map_err(|(_, msg)| msg)
    })
    .await
    .map_err(|e| e.to_string())?
}

async fn sync_single_imap_target(
    job: u64,
    sid_i64: i64,
    t: &GroupSyncTarget,
    state: &Arc<DaemonState>,
) -> Result<(), String> {
    let resolved = resolve_imap_server(
        state.nntp(),
        &t.server_name,
        Some(&t.server_config),
    )
    .map_err(|err| {
        warn!(
            job,
            server = %t.server_name,
            group = %t.group_name,
            error = %err,
            "sync.now IMAP server resolution failed"
        );
        state.set_server_runtime_state(
            sid_i64,
            "error",
            Some(err.to_string()),
        );
        err.to_string()
    })?;
    let pool = resolved.pool_in(state.nntp());
    let writer = state.shared_writer().await?;
    sync_imap_mailbox(
        &writer,
        state.store.reader_pool(),
        &resolved,
        Some(&pool),
        t.group_id,
        &t.group_name,
        None,
    )
    .await
    .map(|_| ())
    .map_err(|e| e.to_string())
}

async fn sync_single_nntp_target(
    job: u64,
    sid_i64: i64,
    t: &GroupSyncTarget,
    state: &Arc<DaemonState>,
) -> Result<(), String> {
    let resolved = state
        .nntp()
        .resolve_nntp_server(&t.server_name, Some(&t.server_config))
        .map_err(|err| {
            warn!(
                job,
                server = %t.server_name,
                group = %t.group_name,
                error = %err,
                "sync.now server resolution failed"
            );
            state.set_server_runtime_state(
                sid_i64,
                "error",
                Some(err.to_string()),
            );
            err.to_string()
        })?;
    let pool = state.nntp().pool_for(&resolved);
    let mut cfg = SyncConfig::from_resolved(&resolved, Some(pool));
    cfg.group = Some(t.group_name.clone());
    cfg.max_conns = cfg.max_conns.min(2);
    let writer = state.shared_writer().await?;
    sync_nntp_overviews(&writer, state.store.reader_pool(), &cfg)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Handle `group.backfill`: submit a singleflight background job to
/// pull older overview headers or restore forgotten headers.
pub(crate) async fn handle_group_backfill(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: GroupBackfillParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.backfill params: {err}"),
                );
            }
        };

    let gid = GroupId::new(params.group_id);
    let store = state.store.clone();
    let target_res = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            let mut list = reader
                .group_sync_targets(Some(&[gid.get()]), Some(9))
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("group lookup failed: {e}"),
                    )
                })?;
            let Some(target) = list.pop() else {
                return Err((
                    RpcErrorCode::NotFound,
                    format!("group {} not found", gid.get()),
                ));
            };
            Ok(target)
        })
    })
    .await;

    let target = match target_res {
        Ok(Ok(t)) => t,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("group.backfill lookup failed: {err}"),
            );
        }
    };

    if target.server_kind != "nntp" {
        return error_frame(
            Some(id),
            RpcErrorCode::Unsupported,
            format!(
                "backfill unsupported for server kind '{}'",
                target.server_kind
            ),
        );
    }
    if !state.is_plugged() {
        return error_frame(
            Some(id),
            RpcErrorCode::SyncError,
            "nnus is unplugged (offline)".to_owned(),
        );
    }
    let resolved = match state.nntp().resolve_nntp_server(
        &target.server_name,
        Some(&target.server_config),
    ) {
        Ok(r) => r,
        Err(err) => {
            return error_frame(
                Some(id),
                map_sync_err_code(&err),
                format!(
                    "server '{}' configuration error: {err}",
                    target.server_name
                ),
            );
        }
    };
    let pool = state.nntp().pool_for(&resolved);

    let (from, to) = if params.refetch_forgotten {
        (None, None)
    } else if let Some(ov_low) = target.ov_low
        && ov_low > 1
    {
        let hi = ov_low - 1;
        let span = i64::from(params.count.max(1));
        let lo = hi.saturating_sub(span - 1).max(1);
        (Some(lo), Some(hi))
    } else {
        (None, None)
    };

    let target_sid = target.server_id.get();
    let target_gid = target.group_id.get();
    let cfg = BackfillConfig {
        endpoint: resolved.endpoint(),
        server_name: target.server_name.clone(),
        group: target.group_name.clone(),
        count: params.count,
        refetch_forgotten: params.refetch_forgotten,
        over_batch_size: 1_000,
        max_in_flight: 64,
        connect: Some(resolved.connect),
        auth: resolved.auth,
        pool: Some(pool),
    };
    let st = Arc::clone(state);
    let events = Arc::clone(&state.events);
    let job = state.jobs.submit_singleflight(
        target_sid,
        ServerJobKind::GroupBackfill,
        Some(target.group_name),
        events,
        move |_job| async move {
            let lock = st.jobs.server_sync_lock(target_sid);
            let _guard = lock.lock().await;
            let writer = st.shared_writer().await?;
            let rep = backfill_nntp_group(
                &writer,
                st.store.reader_pool(),
                &cfg,
            )
            .await
            .map_err(|e| e.to_string())?;
            st.events.emit_sync_progress(
                SyncProgressEvent {
                    server: cfg.server_name,
                    group: cfg.group,
                    phase: "backfill".to_owned(),
                    done: rep.rows_fetched as u64,
                    total: rep.rows_fetched as u64,
                },
                true,
            );
            st.emit_counts_for_groups(&[target_gid], true).await;
            crate::views::notify_group_updated(
                &st,
                GroupId::new(target_gid),
            )
            .await;
            st.notify_index_dirty();
            Ok(Some(rep.rows_fetched as u64))
        },
    );

    response_frame(
        id,
        &GroupBackfillResult { job, from, to },
        Vec::new(),
    )
}
