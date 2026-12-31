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

//! `agent.fetch` RPC handler and policy-driven batch body downloader.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use nnus_core::{AgentCategoryConfig, AgentFetchMode, Aid, GroupId};
use nnus_proto::{
    AgentFetchParams, AgentFetchResult, RawFrame, RpcErrorCode,
    SyncProgressEvent,
};
use nnus_store::{
    FetchSelector, LEVEL_KILLED, LEVEL_SUBSCRIBED_MAX, MarkOp,
};
use nnus_sync::{
    FetchConfig, ImapBodyFetchRequest, fetch_imap_bodies,
    fetch_nntp_bodies, resolve_imap_server,
};
use serde_json::Value;

use crate::errors::{error_frame, response_frame};
use crate::jobs::ServerJobKind;
use crate::state::DaemonState;

#[derive(Debug, Clone)]
struct PlannedGroupFetch {
    server_id: i64,
    server_kind: String,
    server_name: String,
    server_config: String,
    group_id: GroupId,
    group_name: String,
    aids: Vec<Aid>,
    clear_process_view: Option<u64>,
}

fn select_policy_aids(
    cat: &AgentCategoryConfig,
    cands: &[nnus_store::AgentFetchCandidate],
) -> Vec<Aid> {
    let mut out = Vec::new();
    let mut policy_taken = 0u32;
    let mut seen = HashSet::new();

    // Always include explicitly `@` downloadable articles first.
    for c in cands {
        if c.is_downloadable && seen.insert(c.aid.get()) {
            out.push(c.aid);
        }
    }

    if cat.fetch_mode == AgentFetchMode::None {
        return out;
    }

    for c in cands {
        if cat.fetch_mode == AgentFetchMode::Recent
            && policy_taken >= cat.recent_count
        {
            break;
        }
        if cat.unread_only && !c.is_unread {
            continue;
        }
        if cat.max_bytes > 0 && c.bytes > cat.max_bytes {
            continue;
        }
        if cat.max_lines > 0 && c.lines > cat.max_lines {
            continue;
        }
        policy_taken += 1;
        if seen.insert(c.aid.get()) {
            out.push(c.aid);
        }
    }
    out
}

async fn execute_agent_fetch_plan(
    state: Arc<DaemonState>,
    plan: Vec<PlannedGroupFetch>,
) -> Result<usize, String> {
    let mut total_fetched = 0usize;
    let mut touched_groups = Vec::new();

    for item in plan {
        if item.aids.is_empty() {
            continue;
        }
        let store = state.store.clone();
        let default_cache = state.cache_pack_dir.clone();
        let eff_cache = tokio::task::spawn_blocking(move || {
            store.with_reader(|r| {
                Ok(r.cache_pack_dir_hint()
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| default_cache.clone()))
            })
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| state.cache_pack_dir.clone());

        let writer = state.shared_writer().await?;
        let rep = if item.server_kind == "imap" {
            let resolved = resolve_imap_server(
                state.nntp(),
                &item.server_name,
                Some(&item.server_config),
            )
            .map_err(|e| e.to_string())?;
            let pool = resolved.pool_in(state.nntp());
            fetch_imap_bodies(
                &writer,
                state.store.reader_pool(),
                &resolved,
                Some(&pool),
                &ImapBodyFetchRequest {
                    group_id: item.group_id,
                    mailbox: &item.group_name,
                    aids: &item.aids,
                    cache_dir: &eff_cache,
                },
            )
            .await
            .map_err(|e| {
                format!("agent fetch {}: {e}", item.group_name)
            })?
        } else {
            let resolved = state
                .nntp()
                .resolve_nntp_server(
                    &item.server_name,
                    Some(&item.server_config),
                )
                .map_err(|e| e.to_string())?;
            let pool = state.nntp().pool_for(&resolved);
            let fetch_cfg = FetchConfig {
                endpoint: resolved.endpoint(),
                group: item.group_name.clone(),
                selector: FetchSelector::Aids(item.aids.clone()),
                cache_dir: eff_cache,
                dict_path: None,
                max_conns: resolved.max_conns,
                batch_size: 400,
                connect: Some(resolved.connect),
                auth: resolved.auth,
                pool: Some(pool),
            };
            fetch_nntp_bodies(
                &writer,
                state.store.reader_pool(),
                &fetch_cfg,
            )
            .await
            .map_err(|e| {
                format!("agent fetch {}: {e}", item.group_name)
            })?
        };

        total_fetched += rep.fetched;
        touched_groups.push(item.group_id);

        // Clear Downloadable (`@`) mark on successfully fetched rows
        // and update live Summary views.
        let fetched_aids_u32: Vec<u32> = item
            .aids
            .iter()
            .filter_map(|a| u32::try_from(a.get()).ok())
            .collect();
        let store = state.store.clone();
        let gid = item.group_id;
        let check_aids = item.aids.clone();
        let actually_fetched: Vec<u32> =
            tokio::task::spawn_blocking(move || {
                let fetched_set: Vec<Aid> = store
                    .with_reader(|r| {
                        let locs = r
                            .article_locs(&check_aids)
                            .unwrap_or_default();
                        Ok(locs
                            .into_iter()
                            .filter(|l| l.loc.is_some())
                            .map(|l| l.aid)
                            .collect())
                    })
                    .unwrap_or_default();
                let mut artnums = Vec::new();
                if !fetched_set.is_empty() {
                    let _ = store.with_reader(|r| {
                        let cands = r
                            .group_expiry_candidates(gid)
                            .unwrap_or_default();
                        let fset: HashSet<i64> = fetched_set
                            .iter()
                            .map(|a| a.get())
                            .collect();
                        for c in cands {
                            if fset.contains(&c.aid.get()) {
                                artnums.push(c.artnum);
                            }
                        }
                        Ok(())
                    });
                }
                if !artnums.is_empty() {
                    let _ = store.with_writer(|w| {
                        let _ = w.apply_marks(
                            gid,
                            artnums,
                            MarkOp::Undownloadable,
                        )?;
                        Ok(())
                    });
                }
                fetched_set
                    .into_iter()
                    .filter_map(|a| u32::try_from(a.get()).ok())
                    .collect()
            })
            .await
            .unwrap_or(fetched_aids_u32);

        if !actually_fetched.is_empty() {
            state.views.mark_aids_fetched_and_clear_downloadable(
                &actually_fetched,
            );
            if let Some(vid) = item.clear_process_view {
                state.views.clear_process_marks_for_aids(
                    vid,
                    &actually_fetched,
                );
            }
        }

        state.events.emit_sync_progress(
            SyncProgressEvent {
                server: item.server_name,
                group: item.group_name,
                phase: "bodies".to_owned(),
                done: rep.fetched as u64,
                total: rep.planned as u64,
            },
            true,
        );
    }

    if !touched_groups.is_empty() {
        let gids: Vec<i64> =
            touched_groups.iter().map(|g| g.get()).collect();
        state.emit_counts_for_groups(&gids, true).await;
    }
    Ok(total_fetched)
}

/// Handle `agent.fetch` (`J s`, `J u`, `J S`).
pub(crate) async fn handle_agent_fetch(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: AgentFetchParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid agent.fetch params: {err}"),
                );
            }
        };

    if !state.is_plugged() {
        return error_frame(
            Some(id),
            RpcErrorCode::SyncError,
            concat!(
                "nnus is unplugged; toggle plugged mode (J j) ",
                "before fetching"
            )
            .to_owned(),
        );
    }

    let cfg = state.nntp().config();
    let mut plan: Vec<PlannedGroupFetch> = Vec::new();
    let mut skipped_offline = 0usize;

    if let Some(vid) = params
        .view
        .or_else(|| params.targets.as_ref().and_then(|t| t.view))
    {
        let (gid, aids_u32, clear_proc) = if let Some(ref targets) =
            params.targets
        {
            match state.views.resolve_targets_for_view(
                vid, session, targets, false,
            ) {
                Ok((g, a)) => (g, a, Some(vid)),
                Err((code, msg)) => {
                    return error_frame(Some(id), code, msg);
                }
            }
        } else if params.downloadable_only || params.all {
            match state.views.view_unfetched_aids(
                vid,
                session,
                params.downloadable_only && !params.all,
            ) {
                Ok((g, a)) => (g, a, None),
                Err((code, msg)) => {
                    return error_frame(Some(id), code, msg);
                }
            }
        } else {
            let Some((g, _)) =
                state.views.view_group_and_ephemeral(vid, session)
            else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StaleView,
                    format!("view {vid} is closed or invalid"),
                );
            };
            (g.get(), Vec::new(), None)
        };

        let store = state.store.clone();
        let use_policy = params.targets.is_none()
            && !params.downloadable_only
            && !params.all;
        let agent_cfg = cfg.agent.clone();
        let resolved = tokio::task::spawn_blocking(move || {
            store.with_reader(|r| {
                let Some(meta) =
                    r.group_view_meta(GroupId::new(gid)).map_err(
                        |e| (RpcErrorCode::StoreError, e.to_string()),
                    )?
                else {
                    return Err((
                        RpcErrorCode::NotFound,
                        format!("group {gid} not found"),
                    ));
                };
                let Some(srv) =
                    r.server_by_id(meta.server_id).map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?
                else {
                    return Err((
                        RpcErrorCode::NotFound,
                        "server not found".to_owned(),
                    ));
                };
                let aids = if use_policy {
                    let (_, cat) = agent_cfg
                        .effective_category_for_group(
                            &meta.group_name,
                        );
                    let cands = r
                        .group_agent_fetch_candidates(GroupId::new(
                            gid,
                        ))
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?;
                    select_policy_aids(&cat, &cands)
                } else {
                    aids_u32
                        .into_iter()
                        .map(|a| Aid::new(i64::from(a)))
                        .collect()
                };
                Ok((meta, srv, aids))
            })
        })
        .await;

        match resolved {
            Ok(Ok((meta, srv, aids))) => {
                if !matches!(srv.kind.as_str(), "nntp" | "imap") {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::Unsupported,
                        format!(
                            concat!(
                                "server '{}' does not support ",
                                "agent fetch"
                            ),
                            srv.name
                        ),
                    );
                }
                if state.is_server_network_blocked(srv.id, srv.state)
                {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::SyncError,
                        format!(
                            "server '{}' is offline or denied",
                            srv.name
                        ),
                    );
                }
                if !aids.is_empty() {
                    plan.push(PlannedGroupFetch {
                        server_id: srv.id,
                        server_kind: srv.kind,
                        server_name: srv.name,
                        server_config: srv.config,
                        group_id: meta.group_id,
                        group_name: meta.group_name,
                        aids,
                        clear_process_view: clear_proc,
                    });
                }
            }
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("agent.fetch plan failed: {err}"),
                );
            }
        }
    } else {
        let store = state.store.clone();
        let explicit_gids = params.group_ids.clone();
        let session_mode = params.session;
        let agent_cfg = cfg.agent.clone();
        let state_check = Arc::clone(state);

        let planned = tokio::task::spawn_blocking(move || {
            store.with_reader(|r| {
                let servers: HashMap<i64, nnus_store::ServerRow> = r
                    .server_list()
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?
                    .into_iter()
                    .map(|s| (s.id, s))
                    .collect();

                let groups = if !explicit_gids.is_empty() {
                    let gset: HashSet<i64> =
                        explicit_gids.into_iter().collect();
                    r.group_list(LEVEL_KILLED, false)
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?
                        .into_iter()
                        .filter(|g| gset.contains(&g.id))
                        .collect::<Vec<_>>()
                } else if session_mode {
                    r.group_list(LEVEL_SUBSCRIBED_MAX, false)
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?
                } else {
                    Vec::new()
                };

                let mut items = Vec::new();
                let mut offline_cnt = 0usize;
                for g in groups {
                    let Some(srv) = servers.get(&g.server_id) else {
                        continue;
                    };
                    if !matches!(srv.kind.as_str(), "nntp" | "imap") {
                        continue;
                    }
                    if session_mode
                        && !agent_cfg.covered_servers.is_empty()
                        && !agent_cfg.is_server_covered(&srv.name)
                    {
                        continue;
                    }
                    if state_check
                        .is_server_network_blocked(srv.id, srv.state)
                    {
                        offline_cnt += 1;
                        continue;
                    }
                    let (_, cat) = agent_cfg
                        .effective_category_for_group(&g.name);
                    let cands = r
                        .group_agent_fetch_candidates(GroupId::new(
                            g.id,
                        ))
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?;
                    let aids = select_policy_aids(&cat, &cands);
                    if !aids.is_empty() {
                        items.push(PlannedGroupFetch {
                            server_id: srv.id,
                            server_kind: srv.kind.clone(),
                            server_name: srv.name.clone(),
                            server_config: srv.config.clone(),
                            group_id: GroupId::new(g.id),
                            group_name: g.name,
                            aids,
                            clear_process_view: None,
                        });
                    }
                }
                Ok((items, offline_cnt))
            })
        })
        .await;

        match planned {
            Ok(Ok((items, off))) => {
                plan = items;
                skipped_offline = off;
            }
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("agent.fetch plan task failed: {err}"),
                );
            }
        }
    }

    let planned_count: usize =
        plan.iter().map(|p| p.aids.len()).sum();

    if plan.is_empty() {
        return response_frame(
            id,
            &AgentFetchResult {
                job: None,
                jobs: Vec::new(),
                planned: 0,
                fetched: 0,
                skipped_offline,
            },
            Vec::new(),
        );
    }

    if params.sync {
        match execute_agent_fetch_plan(Arc::clone(state), plan).await
        {
            Ok(fetched) => {
                return response_frame(
                    id,
                    &AgentFetchResult {
                        job: None,
                        jobs: Vec::new(),
                        planned: planned_count,
                        fetched,
                        skipped_offline,
                    },
                    Vec::new(),
                );
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::SyncError,
                    err,
                );
            }
        }
    }

    // Group plans per server so independent servers fetch in parallel
    // under per-server singleflight `ServerJobKind::AgentFetch`.
    let mut by_server: BTreeMap<i64, Vec<PlannedGroupFetch>> =
        BTreeMap::new();
    for item in plan {
        by_server.entry(item.server_id).or_default().push(item);
    }
    let mut jobs = Vec::with_capacity(by_server.len());
    for (sid, srv_plan) in by_server {
        let st = Arc::clone(state);
        let ev = Arc::clone(&state.events);
        let jid = state.jobs.submit_singleflight(
            sid,
            ServerJobKind::AgentFetch,
            None,
            ev,
            move |_job| async move {
                let lock = st.jobs.server_sync_lock(sid);
                let _guard = lock.lock().await;
                let fetched =
                    execute_agent_fetch_plan(st, srv_plan).await?;
                Ok(Some(fetched as u64))
            },
        );
        jobs.push(jid);
    }

    response_frame(
        id,
        &AgentFetchResult {
            job: jobs.first().copied(),
            jobs,
            planned: planned_count,
            fetched: 0,
            skipped_offline,
        },
        Vec::new(),
    )
}
