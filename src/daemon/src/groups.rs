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

//! Group listing, description refresh, sync, and backfill RPC
//! handlers for `nnusd`.

use std::collections::BTreeMap;
use std::sync::Arc;

use nnus_core::{GroupId, RefreshPolicy, now_unix_secs};
use nnus_proto::{
    GROUP_COLS, GroupBackfillParams, GroupBackfillResult,
    GroupCatchupParams, GroupCatchupResult, GroupDescribeParams,
    GroupDescribeResult, GroupDescriptionsEvent, GroupKillParams,
    GroupKillResult, GroupLevelParams, GroupLevelResult,
    GroupListParams, GroupListResult, GroupMoveParams,
    GroupMoveResult, GroupRowWire, GroupSelector, GroupSortKeyWire,
    GroupSortParams, GroupSortResult, GroupSubscribeParams,
    GroupSubscribeResult, GroupYankParams, GroupYankResult,
    JobStateEvent, RawFrame, RpcErrorCode, SyncNowParams,
    SyncNowResult, SyncProgressEvent,
};
use nnus_store::{
    GroupSortKey, GroupSyncTarget, LEVEL_SUBSCRIBED_MAX, ServerRow,
    validate_group_level,
};
use nnus_sync::{
    BackfillConfig, SyncConfig, backfill_nntp_group,
    fetch_nntp_descriptions_configured, sync_nntp_overviews,
};
use tokio::task::JoinSet;
use tracing::warn;

use crate::errors::{
    error_frame, map_store_err, map_sync_err_code, pattern_matches,
    response_frame,
};
use crate::jobs::ServerJobKind;
use crate::state::DaemonState;

const MAX_DESC_EVENT_ROWS: usize = 500;

fn selector_ids(
    sel: &GroupSelector,
) -> Result<Option<&[i64]>, (RpcErrorCode, String)> {
    match sel {
        GroupSelector::All(s) if s == "all" => Ok(None),
        GroupSelector::All(other) => Err((
            RpcErrorCode::InvalidParams,
            format!(
                "groups must be \"all\" or [gid, ...], got '{other}'"
            ),
        )),
        GroupSelector::Ids(ids) => Ok(Some(ids.as_slice())),
    }
}

pub(crate) async fn handle_group_list(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupListParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.list params: {err}"),
                );
            }
        };

    if validate_group_level(params.min_level).is_err()
        || validate_group_level(params.max_level).is_err()
    {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "min_level and max_level must be within 1..=9".to_owned(),
        );
    }

    let store = state.store.clone();
    let persistent_only = params.persistent_only;
    let res = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            let raw_rows = reader
                .group_list_wire(params.min_level, params.max_level)
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("group.list failed: {e}"),
                    )
                })?;
            let pers_gids = if persistent_only {
                Some(reader.persistent_group_ids().map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("persistent groups query: {e}"),
                    )
                })?)
            } else {
                None
            };
            Ok((raw_rows, pers_gids))
        })
    })
    .await;

    let (raw_rows, pers_gids) = match res {
        Ok(Ok(r)) => r,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("group.list task failed: {err}"),
            );
        }
    };

    let mut rows: Vec<GroupRowWire> =
        Vec::with_capacity(raw_rows.len());
    for g in raw_rows {
        if let Some(ref srv) = params.server
            && g.server_name != *srv
        {
            continue;
        }
        if let Some(tid) = params.topic
            && g.topic != Some(tid)
        {
            continue;
        }
        if let Some(ref kinds) = params.kinds
            && !kinds.contains(&g.kind)
        {
            continue;
        }
        if let Some(ref pat) = params.pattern
            && !pat.is_empty()
            && !pattern_matches(pat, &g.name)
        {
            continue;
        }
        if params.unread_only
            && g.unread <= 0
            && g.kind != nnus_store::GroupKind::Search.as_i64()
        {
            continue;
        }
        if params.ticked_only && g.ticked == 0 {
            continue;
        }
        if params.dormant_only && g.dormant == 0 {
            continue;
        }
        if let Some(ref pset) = pers_gids
            && !pset.contains(&g.gid)
        {
            continue;
        }
        let desc = if params.with_desc {
            g.description
        } else {
            None
        };
        rows.push((
            g.gid,
            g.level,
            g.unread,
            g.ticked,
            g.total,
            g.name,
            g.active_status,
            g.kind,
            g.topic,
            g.pos,
            desc,
        ));
    }

    let cols = GROUP_COLS.iter().map(|s| (*s).to_owned()).collect();
    response_frame(id, &GroupListResult { cols, rows }, Vec::new())
}

pub(crate) async fn handle_group_describe(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: GroupDescribeParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.describe params: {err}"),
                );
            }
        };

    let target_ids = match selector_ids(&params.groups) {
        Ok(ids) => ids.map(<[i64]>::to_vec),
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };

    let store = state.store.clone();
    let ids_for_load = target_ids.clone();
    let initial = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            let targets = reader
                .group_sync_targets(ids_for_load.as_deref(), Some(9))
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("target query failed: {e}"),
                    )
                })?;
            let descs = reader
                .group_descriptions(None, None)
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("description query failed: {e}"),
                    )
                })?;
            let servers = reader.server_list().map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server.list failed: {e}"),
                )
            })?;
            Ok((targets, descs, servers))
        })
    })
    .await;

    let (targets, descs, servers) = match initial {
        Ok(Ok(triple)) => triple,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("group.describe task failed: {err}"),
            );
        }
    };

    let mut desc_map: BTreeMap<i64, (Option<String>, Option<i64>)> =
        descs
            .into_iter()
            .map(|d| (d.group_id, (d.description, d.desc_fetched)))
            .collect();
    let srv_by_id: BTreeMap<i64, ServerRow> =
        servers.into_iter().map(|s| (s.id, s)).collect();

    struct DescribeBatch {
        srv_name: String,
        srv_cfg: String,
        gnames: Vec<String>,
        gids: Vec<i64>,
    }

    let mut by_server: BTreeMap<i64, DescribeBatch> = BTreeMap::new();
    for t in &targets {
        if t.server_kind != "nntp" {
            continue;
        }
        let sid_i64 = t.server_id.get();
        let Some(srv) = srv_by_id.get(&sid_i64) else {
            continue;
        };
        if state.is_server_network_blocked(sid_i64, srv.state) {
            continue;
        }
        if target_ids.is_none() && srv.ephemeral {
            continue;
        }
        let entry = by_server.entry(sid_i64).or_insert_with(|| {
            DescribeBatch {
                srv_name: t.server_name.clone(),
                srv_cfg: t.server_config.clone(),
                gnames: Vec::new(),
                gids: Vec::new(),
            }
        });
        entry.gnames.push(t.group_name.clone());
        entry.gids.push(t.group_id.get());
    }

    let now_secs = now_unix_secs();
    let mut jobs: Vec<u64> = Vec::new();
    let mut refresh_skipped: Option<String> = None;

    for (sid_i64, batch) in by_server {
        let DescribeBatch {
            srv_name,
            srv_cfg,
            gnames,
            gids,
        } = batch;
        let cold_missing = gids.iter().any(|gid| {
            desc_map
                .get(gid)
                .is_none_or(|(_, fetched)| fetched.is_none())
        });
        let explicit_or_cold = params.refresh || cold_missing;

        let should_fetch = if explicit_or_cold {
            true
        } else {
            let pol = state.nntp().effective_policies(&srv_name);
            let revalidate = match pol.description_refresh {
                RefreshPolicy::Manual => false,
                RefreshPolicy::Always => true,
                RefreshPolicy::Ttl => {
                    let ttl = i64::try_from(pol.description_ttl_secs)
                        .unwrap_or(i64::MAX);
                    gids.iter().any(|gid| {
                        desc_map.get(gid).is_none_or(|(_, f)| {
                            f.is_none_or(|ts| {
                                now_secs.saturating_sub(ts) >= ttl
                            })
                        })
                    })
                }
                _ => false,
            };
            if revalidate {
                if state
                    .nntp()
                    .allows_background_auth(&srv_name, Some(&srv_cfg))
                {
                    true
                } else {
                    refresh_skipped = Some("cold_auth".to_owned());
                    false
                }
            } else {
                false
            }
        };

        if !should_fetch {
            continue;
        }

        let resolved = match state
            .nntp()
            .resolve_nntp_server(&srv_name, Some(&srv_cfg))
        {
            Ok(r) => r,
            Err(err) => {
                if explicit_or_cold {
                    return error_frame(
                        Some(id),
                        map_sync_err_code(&err),
                        format!(
                            "group.describe server config: {err}"
                        ),
                    );
                }
                continue;
            }
        };

        let wildmat = if target_ids.is_some() && gnames.len() == 1 {
            Some(gnames[0].clone())
        } else {
            None
        };
        let scope = wildmat.clone();
        let st = Arc::clone(state);
        let events = Arc::clone(&state.events);
        let target_gids = gids;
        let gcount = gnames.len() as u64;
        let jid = state.jobs.submit_singleflight(
            sid_i64,
            ServerJobKind::GroupDescribe,
            scope,
            events,
            move |_job| async move {
                let pool = st.nntp().pool_for(&resolved);
                let grp_label =
                    wildmat.as_deref().unwrap_or("*").to_owned();
                st.events.emit_sync_progress(
                    SyncProgressEvent {
                        server: srv_name.clone(),
                        group: grp_label.clone(),
                        phase: "describe".to_owned(),
                        done: 0,
                        total: gcount,
                    },
                    true,
                );
                let writer = st.shared_writer().await?;
                let rep = fetch_nntp_descriptions_configured(
                    &writer,
                    &resolved,
                    Some(&pool),
                    wildmat.as_deref(),
                )
                .await
                .map_err(|e| e.to_string())?;

                st.events.emit_sync_progress(
                    SyncProgressEvent {
                        server: srv_name.clone(),
                        group: grp_label,
                        phase: "describe".to_owned(),
                        done: rep.updated as u64,
                        total: gcount,
                    },
                    true,
                );

                let store_reload = st.store.clone();
                let filter_gids = target_gids;
                let single_scope = wildmat.is_some();
                let loaded = tokio::task::spawn_blocking(move || {
                    store_reload
                        .with_reader(|reader| {
                            let all = reader
                                .group_descriptions(
                                    Some(&srv_name),
                                    None,
                                )
                                .map_err(map_store_err)?;
                            let mut rows: Vec<(
                                i64,
                                Option<String>,
                                Option<i64>,
                            )> = all
                                .into_iter()
                                .filter(|d| {
                                    !single_scope
                                        || filter_gids
                                            .contains(&d.group_id)
                                })
                                .map(|d| {
                                    (
                                        d.group_id,
                                        d.description,
                                        d.desc_fetched,
                                    )
                                })
                                .collect();
                            let truncated =
                                rows.len() > MAX_DESC_EVENT_ROWS;
                            if truncated {
                                rows.truncate(MAX_DESC_EVENT_ROWS);
                            }
                            Ok((rows, truncated))
                        })
                        .ok()
                })
                .await
                .ok()
                .flatten();

                if let Some((ev_rows, truncated)) = loaded {
                    st.events.emit_group_descriptions(
                        GroupDescriptionsEvent {
                            sid: sid_i64,
                            rows: ev_rows,
                            truncated,
                        },
                    );
                }
                Ok(Some(rep.updated as u64))
            },
        );
        if !jobs.contains(&jid) {
            jobs.push(jid);
        }
    }

    let rows = targets
        .into_iter()
        .map(|t| {
            let gid = t.group_id.get();
            let (desc, fetched) =
                desc_map.remove(&gid).unwrap_or((None, None));
            (gid, desc, fetched)
        })
        .collect();

    response_frame(
        id,
        &GroupDescribeResult {
            rows,
            jobs,
            refresh_skipped,
        },
        Vec::new(),
    )
}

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
            t.server_kind == "nntp"
                && !state
                    .is_server_network_blocked(sid_i64, srv.state)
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
            sid: single_sid,
            count: None,
        });
        tokio::spawn(async move {
            st.events.emit_job_state(JobStateEvent {
                job,
                kind: "sync".to_owned(),
                state: "running".to_owned(),
                error: None,
                sid: single_sid,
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
                        sid: single_sid,
                        count,
                    });
                }
                Err(err) => {
                    st.events.emit_job_state(JobStateEvent {
                        job,
                        kind: "sync".to_owned(),
                        state: "failed".to_owned(),
                        error: Some(err),
                        sid: single_sid,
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

    let total = targets.len() as u64;
    let mut done = 0u64;
    let mut last_err: Option<String> = None;

    for t in targets {
        let resolved = match state.nntp().resolve_nntp_server(
            &t.server_name,
            Some(&t.server_config),
        ) {
            Ok(r) => r,
            Err(err) => {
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
                last_err = Some(err.to_string());
                continue;
            }
        };
        let pool = state.nntp().pool_for(&resolved);
        let mut cfg =
            SyncConfig::from_resolved(&resolved, Some(pool));
        cfg.group = Some(t.group_name.clone());
        cfg.max_conns = cfg.max_conns.min(2);

        let writer = match state.shared_writer().await {
            Ok(w) => w,
            Err(err) => {
                state.set_server_runtime_state(
                    sid_i64,
                    "error",
                    Some(err),
                );
                continue;
            }
        };
        match sync_nntp_overviews(
            &writer,
            state.store.reader_pool(),
            &cfg,
        )
        .await
        {
            Ok(_rep) => {
                state.set_server_runtime_state(
                    sid_i64, "opened", None,
                );
                done += 1;
                state.events.emit_sync_progress(
                    SyncProgressEvent {
                        server: t.server_name.clone(),
                        group: t.group_name.clone(),
                        phase: "overview".to_owned(),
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
                    Some(err.to_string()),
                );
                last_err = Some(err.to_string());
            }
        }
    }

    (done, last_err)
}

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

    let gid = GroupId::new(params.group);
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

const MAX_KILL_RING_ENTRIES: usize = 64;

pub(crate) async fn handle_group_level(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupLevelParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.level params: {err}"),
                );
            }
        };
    if params.targets.is_empty() {
        return response_frame(
            id,
            &GroupLevelResult { rows: Vec::new() },
            Vec::new(),
        );
    }
    if params.level.is_none() && !params.toggle {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "group.level requires `level` or `toggle: true`"
                .to_owned(),
        );
    }
    if let Some(lv) = params.level
        && validate_group_level(lv).is_err()
    {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "level must be within 1..=9".to_owned(),
        );
    }

    let gids: Vec<GroupId> =
        params.targets.into_iter().map(GroupId::new).collect();
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| {
            w.set_groups_level(&gids, params.level, params.toggle)
        })
    })
    .await;

    match res {
        Ok(Ok(pairs)) => {
            let rows: Vec<(i64, i64)> = pairs
                .into_iter()
                .map(|(g, lv)| (g.get(), lv))
                .collect();
            response_frame(id, &GroupLevelResult { rows }, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.level worker failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_group_subscribe(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupSubscribeParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.subscribe params: {err}"),
                );
            }
        };
    if params.server.trim().is_empty() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "server must not be empty".to_owned(),
        );
    }
    if validate_group_level(params.level).is_err() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "level must be within 1..=9".to_owned(),
        );
    }
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| {
            w.subscribe_groups(
                params.server.trim(),
                &params.names,
                params.level,
            )
        })
    })
    .await;

    match res {
        Ok(Ok(triples)) => {
            let rows = triples
                .into_iter()
                .map(|(g, n, lv)| (g.get(), n, lv))
                .collect();
            response_frame(
                id,
                &GroupSubscribeResult { rows },
                Vec::new(),
            )
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.subscribe worker failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_group_kill(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupKillParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.kill params: {err}"),
                );
            }
        };
    if params.targets.is_none()
        && params.level.is_none()
        && params.level_max.is_none()
    {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "group.kill requires targets, level, or level_max"
                .to_owned(),
        );
    }

    let targets = params.targets.map(|ids| {
        ids.into_iter().map(GroupId::new).collect::<Vec<_>>()
    });
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| {
            w.kill_groups(
                targets.as_deref(),
                params.level,
                params.level_max,
            )
        })
    })
    .await;

    match res {
        Ok(Ok(pairs)) => {
            let killed: Vec<i64> =
                pairs.iter().map(|(g, _)| g.get()).collect();
            if !pairs.is_empty()
                && let Ok(mut ring) = state.policy.kill_ring.lock()
            {
                let batch: Vec<(i64, i64)> = pairs
                    .into_iter()
                    .map(|(g, lv)| (g.get(), lv))
                    .collect();
                ring.push(batch);
                if ring.len() > MAX_KILL_RING_ENTRIES {
                    let drop_n = ring.len() - MAX_KILL_RING_ENTRIES;
                    ring.drain(0..drop_n);
                }
            }
            response_frame(
                id,
                &GroupKillResult { killed },
                Vec::new(),
            )
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.kill worker failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_group_yank(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupYankParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.yank params: {err}"),
                );
            }
        };
    let count = params.count.max(1);
    let popped: Vec<(GroupId, i64)> = {
        let Ok(mut ring) = state.policy.kill_ring.lock() else {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                "kill ring lock poisoned".to_owned(),
            );
        };
        let mut entries = Vec::new();
        for _ in 0..count {
            let Some(batch) = ring.pop() else {
                break;
            };
            for (gid, prev_lv) in batch {
                entries.push((GroupId::new(gid), prev_lv));
            }
        }
        entries
    };
    if popped.is_empty() {
        return response_frame(
            id,
            &GroupYankResult { rows: Vec::new() },
            Vec::new(),
        );
    }

    let before = params.before.map(GroupId::new);
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| w.yank_groups_before(&popped, before))
    })
    .await;

    match res {
        Ok(Ok(triples)) => {
            let rows = triples
                .into_iter()
                .map(|(g, lv, p)| (g.get(), lv, p))
                .collect();
            response_frame(id, &GroupYankResult { rows }, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.yank worker failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_group_move(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupMoveParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.move params: {err}"),
                );
            }
        };
    if params.delta.is_none() && params.before.is_none() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "group.move requires `delta` or `before`".to_owned(),
        );
    }

    let gid = GroupId::new(params.gid);
    let before = params.before.map(GroupId::new);
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| w.move_group(gid, params.delta, before))
    })
    .await;

    match res {
        Ok(Ok(pairs)) => {
            let rows = pairs
                .into_iter()
                .map(|(g, p)| (g.get(), p))
                .collect();
            response_frame(id, &GroupMoveResult { rows }, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.move worker failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_group_sort(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupSortParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.sort params: {err}"),
                );
            }
        };
    let key = match params.by {
        GroupSortKeyWire::Alphabet => GroupSortKey::Alphabet,
        GroupSortKeyWire::RealName => GroupSortKey::RealName,
        GroupSortKeyWire::Unread => GroupSortKey::Unread,
        GroupSortKeyWire::Level => GroupSortKey::Level,
        GroupSortKeyWire::Method => GroupSortKey::Method,
        GroupSortKeyWire::Rank => GroupSortKey::Rank,
        GroupSortKeyWire::Score => {
            return error_frame(
                Some(id),
                RpcErrorCode::Unsupported,
                "sorting groups by score is not yet supported"
                    .to_owned(),
            );
        }
    };
    let targets = params.targets.map(|ids| {
        ids.into_iter().map(GroupId::new).collect::<Vec<_>>()
    });
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| {
            w.sort_groups(key, params.reverse, targets.as_deref())
        })
    })
    .await;

    match res {
        Ok(Ok(pairs)) => {
            let rows = pairs
                .into_iter()
                .map(|(g, p)| (g.get(), p))
                .collect();
            response_frame(id, &GroupSortResult { rows }, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.sort worker failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_group_catchup(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupCatchupParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.catchup params: {err}"),
                );
            }
        };
    if params.targets.is_empty() {
        return response_frame(
            id,
            &GroupCatchupResult { rows: Vec::new() },
            Vec::new(),
        );
    }

    let gids: Vec<i64> = params.targets.clone();
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| {
            let mut out = Vec::with_capacity(gids.len());
            for gid in gids {
                let r = if params.clear {
                    w.clear_group_data(GroupId::new(gid))?
                } else {
                    w.catchup_group(GroupId::new(gid), params.all)?
                };
                out.push((gid, r.unread));
            }
            Ok(out)
        })
    })
    .await;

    match res {
        Ok(Ok(rows)) => {
            let updated_gids: Vec<i64> =
                rows.iter().map(|&(g, _)| g).collect();
            let store = state.store.clone();
            let events = Arc::clone(&state.events);
            tokio::spawn(async move {
                let loaded = tokio::task::spawn_blocking(move || {
                    store
                        .with_reader(|reader| {
                            let all = reader
                                .group_list_wire(1, 9)
                                .map_err(map_store_err)?;
                            let out: Vec<(i64, i64, u64, u64)> = all
                                .into_iter()
                                .filter(|g| {
                                    updated_gids.contains(&g.gid)
                                })
                                .map(|g| {
                                    (
                                        g.gid, g.unread, g.ticked,
                                        g.total,
                                    )
                                })
                                .collect();
                            Ok(out)
                        })
                        .ok()
                })
                .await;
                if let Ok(Some(ev_rows)) = loaded {
                    events.emit_group_counts(ev_rows, true);
                }
            });
            response_frame(
                id,
                &GroupCatchupResult { rows },
                Vec::new(),
            )
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.catchup worker failed: {err}"),
        ),
    }
}
