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

//! `agent.policy` RPC handler for declarative Agent configuration.

use std::sync::Arc;

use nnus_core::{
    AgentCategoryConfig, AgentFetchMode, DEFAULT_AGENT_CATEGORY,
    GroupId, MailExpiryAction, ServerId, validate_category_name,
};
use nnus_proto::{
    AgentCategoryWire, AgentPolicyOpWire, AgentPolicyParams,
    AgentPolicyResult, RawFrame, RpcErrorCode,
};
use nnus_store::{
    SERVER_STATE_OFFLINE, SERVER_STATE_OK, StoreReader,
};
use nnus_sync::write_config_atomic;
use serde_json::Value;

use crate::errors::{error_frame, map_sync_err_code, response_frame};
use crate::oplog::drain_oplog_for_daemon;
use crate::state::DaemonState;

fn category_to_wire(
    name: String,
    cat: AgentCategoryConfig,
) -> AgentCategoryWire {
    AgentCategoryWire {
        name,
        fetch_mode: cat.fetch_mode.as_str().to_owned(),
        recent_count: cat.recent_count,
        max_bytes: cat.max_bytes,
        max_lines: cat.max_lines,
        unread_only: cat.unread_only,
        expire_read_days: cat.expire_read_days,
        expire_unread_days: cat.expire_unread_days,
        expirable_wait_days: cat.expirable_wait_days,
        forget_after_days: cat.forget_after_days,
        mail_expiry_action: cat
            .mail_expiry_action
            .as_str()
            .to_owned(),
        mail_expiry_group: cat.mail_expiry_group,
        groups: cat.groups,
    }
}

fn build_policy_result(
    state: &DaemonState,
    cfg: &nnus_core::NnusConfig,
) -> AgentPolicyResult {
    let cats: Vec<AgentCategoryWire> = cfg
        .agent
        .all_categories_with_default()
        .into_iter()
        .map(|(n, c)| category_to_wire(n, c))
        .collect();
    AgentPolicyResult {
        plugged: state.is_plugged(),
        covered_servers: cfg.agent.covered_servers.clone(),
        categories: cats,
        server_state: None,
        server_id: None,
        synced_flags: 0,
        updated_groups: 0,
    }
}

fn parse_fetch_mode(
    raw: &str,
) -> Result<AgentFetchMode, (RpcErrorCode, String)> {
    match raw.trim() {
        "none" => Ok(AgentFetchMode::None),
        "recent" => Ok(AgentFetchMode::Recent),
        "all" => Ok(AgentFetchMode::All),
        other => Err((
            RpcErrorCode::InvalidParams,
            format!(
                concat!(
                    "invalid fetch_mode '{0}'; ",
                    "expected none, recent, or all"
                ),
                other
            ),
        )),
    }
}

/// Resolve a target server row by explicit ID, name, or owning group
/// for `agent.policy` offline/coverage mutations.
pub(super) fn resolve_server_for_policy(
    reader: &StoreReader,
    sid: Option<i64>,
    name: Option<&str>,
    groups: &[i64],
) -> Result<nnus_store::ServerRow, (RpcErrorCode, String)> {
    if let Some(id) = sid {
        let row = reader
            .server_by_id(ServerId::new(id))
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server lookup: {e}"),
                )
            })?
            .ok_or_else(|| {
                (
                    RpcErrorCode::NotFound,
                    format!("server {id} not found"),
                )
            })?;
        return Ok(row);
    }
    if let Some(sname) = name.map(str::trim).filter(|s| !s.is_empty())
    {
        let row = reader
            .server_by_name(sname)
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server lookup: {e}"),
                )
            })?
            .ok_or_else(|| {
                (
                    RpcErrorCode::NotFound,
                    format!("server '{sname}' not found"),
                )
            })?;
        return Ok(row);
    }
    if let Some(&gid) = groups.first() {
        let gmeta = reader
            .group_view_meta(GroupId::new(gid))
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("group lookup: {e}"),
                )
            })?
            .ok_or_else(|| {
                (
                    RpcErrorCode::NotFound,
                    format!("group {gid} not found"),
                )
            })?;
        let row = reader
            .server_by_id(gmeta.server_id)
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server lookup: {e}"),
                )
            })?
            .ok_or_else(|| {
                (
                    RpcErrorCode::NotFound,
                    format!("server {} not found", gmeta.server_id),
                )
            })?;
        return Ok(row);
    }
    Err((
        RpcErrorCode::InvalidParams,
        "server_id, server, or group_ids is required".to_owned(),
    ))
}

/// Persist updated Agent category assignments into `group_info`
/// metadata for the affected `group_ids`.
pub(super) fn sync_group_agent_params(
    state: &DaemonState,
    cfg: &nnus_core::NnusConfig,
    group_ids: &[GroupId],
) {
    if group_ids.is_empty() {
        return;
    }
    let Ok(updates) = state.store.with_reader(|reader| {
        let mut updates: Vec<(GroupId, String)> = Vec::new();
        for &gid in group_ids {
            let Ok(Some(meta)) = reader.group_view_meta(gid) else {
                continue;
            };
            let (cat_name, _) = cfg
                .agent
                .effective_category_for_group(&meta.group_name);
            let existing = reader.group_params(gid).ok().flatten();
            let mut obj = existing
                .as_deref()
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            if cat_name == DEFAULT_AGENT_CATEGORY {
                obj.remove("agent_category");
            } else {
                obj.insert(
                    "agent_category".to_owned(),
                    Value::String(cat_name),
                );
            }
            if let Ok(raw) =
                serde_json::to_string(&Value::Object(obj))
            {
                updates.push((gid, raw));
            }
        }
        Ok(updates)
    }) else {
        return;
    };
    let _ = state.store.with_writer(|w| {
        for (gid, raw) in updates {
            w.set_group_params(gid, Some(&raw))?;
        }
        Ok(())
    });
}

/// Handle `agent.policy` (declarative `[agent]` config CRUD,
/// plugged/offline toggles, and offline flag sync).
pub(crate) async fn handle_agent_policy(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: AgentPolicyParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid agent.policy params: {err}"),
                );
            }
        };

    match params.op {
        AgentPolicyOpWire::List => {
            let cfg = state.nntp().config();
            let res = build_policy_result(state, &cfg);
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::SetPlugged => {
            let next = params.plugged.unwrap_or(!state.is_plugged());
            state.set_plugged(next);
            let mut cfg = state.nntp().config();
            cfg.agent.plugged = next;
            if !next {
                for name in cfg.servers.keys() {
                    state.nntp().evict_server(name);
                }
                state.nntp().evict_all_idle();
            }
            let cfg_file = state.config_file.clone();
            let cfg_w = cfg.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                write_config_atomic(&cfg_file, &cfg_w)
            })
            .await
            .unwrap_or_else(|e| {
                Err(nnus_sync::SyncError::Task(e.to_string()))
            }) {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("failed saving config.toml: {err}"),
                );
            }
            state.nntp().replace_config(cfg.clone());
            state.notify_config_reload();
            if next {
                state.notify_oplog_dirty();
            }
            let res = build_policy_result(state, &cfg);
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::SetServerOffline => {
            let store = state.store.clone();
            let sid_p = params.server_id;
            let srv_p = params.server.clone();
            let grps_p = params.group_ids.clone();
            let srv_res = tokio::task::spawn_blocking(move || {
                store.with_reader(|r| {
                    resolve_server_for_policy(
                        r,
                        sid_p,
                        srv_p.as_deref(),
                        &grps_p,
                    )
                })
            })
            .await;
            let srv = match srv_res {
                Ok(Ok(s)) => s,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("server lookup task failed: {err}"),
                    );
                }
            };
            if srv.kind == "local" {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "cannot set built-in local server offline"
                        .to_owned(),
                );
            }
            let currently_offline =
                state.is_server_explicitly_offline(srv.id, srv.state);
            let next_offline =
                params.offline.unwrap_or(!currently_offline);
            let next_db_state = if next_offline {
                SERVER_STATE_OFFLINE
            } else {
                SERVER_STATE_OK
            };
            let next_rt_state =
                if next_offline { "offline" } else { "closed" };
            if next_offline {
                state.nntp().evict_server(&srv.name);
            }
            let store = state.store.clone();
            let sid = ServerId::new(srv.id);
            let upd = tokio::task::spawn_blocking(move || {
                store.with_writer(|w| {
                    w.update_server_state(sid, next_db_state)
                })
            })
            .await;
            match upd {
                Ok(Ok(())) => {}
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!(
                            "server offline update failed: {err}"
                        ),
                    );
                }
            }
            state.set_server_runtime_state(
                srv.id,
                next_rt_state,
                None,
            );
            if !next_offline {
                state.notify_oplog_dirty();
            }
            let cfg = state.nntp().config();
            let mut res = build_policy_result(state, &cfg);
            res.server_id = Some(srv.id);
            res.server_state = Some(next_rt_state.to_owned());
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::ServerEnroll
        | AgentPolicyOpWire::ServerRemove => {
            let enroll = params.op == AgentPolicyOpWire::ServerEnroll;
            let store = state.store.clone();
            let sid_p = params.server_id;
            let srv_p = params.server.clone();
            let srv_res = tokio::task::spawn_blocking(move || {
                store.with_reader(|r| {
                    resolve_server_for_policy(
                        r,
                        sid_p,
                        srv_p.as_deref(),
                        &[],
                    )
                })
            })
            .await;
            let srv = match srv_res {
                Ok(Ok(s)) => s,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("server lookup task failed: {err}"),
                    );
                }
            };
            if srv.kind == "local" {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "built-in local server does not use Agent"
                        .to_owned(),
                );
            }
            let mut cfg = state.nntp().config();
            if enroll {
                cfg.agent.enroll_server(&srv.name);
            } else {
                cfg.agent.remove_server(&srv.name);
            }
            if let Err(err) = cfg.validate() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    err.to_string(),
                );
            }
            let cfg_file = state.config_file.clone();
            let cfg_w = cfg.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                write_config_atomic(&cfg_file, &cfg_w)
            })
            .await
            .unwrap_or_else(|e| {
                Err(nnus_sync::SyncError::Task(e.to_string()))
            }) {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("failed saving config.toml: {err}"),
                );
            }
            state.nntp().replace_config(cfg.clone());
            state.notify_config_reload();
            let mut res = build_policy_result(state, &cfg);
            res.server_id = Some(srv.id);
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::CategoryUpsert => {
            let Some(cat_name) = params
                .category
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "category name is required".to_owned(),
                );
            };
            if let Err(err) = validate_category_name(cat_name) {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    err.to_string(),
                );
            }
            let mut cfg = state.nntp().config();
            let mut entry = cfg
                .agent
                .categories
                .get(cat_name)
                .cloned()
                .unwrap_or_default();
            if let Some(ref fm) = params.fetch_mode {
                match parse_fetch_mode(fm) {
                    Ok(m) => entry.fetch_mode = m,
                    Err((code, msg)) => {
                        return error_frame(Some(id), code, msg);
                    }
                }
            }
            if let Some(v) = params.recent_count {
                entry.recent_count = v;
            }
            if let Some(v) = params.max_bytes {
                entry.max_bytes = v;
            }
            if let Some(v) = params.max_lines {
                entry.max_lines = v;
            }
            if let Some(v) = params.unread_only {
                entry.unread_only = v;
            }
            if let Some(v) = params.expire_read_days {
                entry.expire_read_days = v;
            }
            if let Some(v) = params.expire_unread_days {
                entry.expire_unread_days = v;
            }
            if let Some(v) = params.expirable_wait_days {
                entry.expirable_wait_days = v;
            }
            if let Some(v) = params.forget_after_days {
                entry.forget_after_days = v;
            }
            if let Some(ref action) = params.mail_expiry_action {
                entry.mail_expiry_action = match action.trim() {
                    "keep" => MailExpiryAction::Keep,
                    "delete" => MailExpiryAction::Delete,
                    "move" => MailExpiryAction::Move,
                    other => {
                        return error_frame(
                            Some(id),
                            RpcErrorCode::InvalidParams,
                            format!(
                                concat!(
                                    "invalid mail_expiry_action ",
                                    "'{0}'; expected keep, delete, ",
                                    "or move"
                                ),
                                other
                            ),
                        );
                    }
                };
                if entry.mail_expiry_action != MailExpiryAction::Move
                    && params.mail_expiry_group.is_none()
                {
                    entry.mail_expiry_group = None;
                }
            }
            if let Some(ref grp) = params.mail_expiry_group {
                let g = grp.trim();
                entry.mail_expiry_group = if g.is_empty() {
                    None
                } else {
                    Some(g.to_owned())
                };
            }
            if let Some(mut gnames) = params.groups {
                gnames.retain(|g| !g.trim().is_empty());
                gnames.sort();
                gnames.dedup();
                if cat_name != DEFAULT_AGENT_CATEGORY {
                    for (other_name, other_cat) in
                        &mut cfg.agent.categories
                    {
                        if other_name != cat_name {
                            other_cat
                                .groups
                                .retain(|g| !gnames.contains(g));
                        }
                    }
                    entry.groups = gnames;
                } else {
                    entry.groups.clear();
                }
            }
            cfg.agent.categories.insert(cat_name.to_owned(), entry);
            if let Err(err) = cfg.validate() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    err.to_string(),
                );
            }
            let cfg_file = state.config_file.clone();
            let cfg_w = cfg.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                write_config_atomic(&cfg_file, &cfg_w)
            })
            .await
            .unwrap_or_else(|e| {
                Err(nnus_sync::SyncError::Task(e.to_string()))
            }) {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("failed saving config.toml: {err}"),
                );
            }
            state.nntp().replace_config(cfg.clone());
            state.notify_config_reload();
            let res = build_policy_result(state, &cfg);
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::CategoryCopy => {
            let Some(src_name) = params
                .category
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "source category name is required".to_owned(),
                );
            };
            let Some(dst_name) = params
                .to
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "destination category name 'to' is required"
                        .to_owned(),
                );
            };
            if let Err(err) = validate_category_name(dst_name) {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    err.to_string(),
                );
            }
            let mut cfg = state.nntp().config();
            let all = cfg.agent.all_categories_with_default();
            let Some(mut copied) = all.get(src_name).cloned() else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::NotFound,
                    format!("category '{src_name}' not found"),
                );
            };
            copied.groups.clear();
            cfg.agent.categories.insert(dst_name.to_owned(), copied);
            let cfg_file = state.config_file.clone();
            let cfg_w = cfg.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                write_config_atomic(&cfg_file, &cfg_w)
            })
            .await
            .unwrap_or_else(|e| {
                Err(nnus_sync::SyncError::Task(e.to_string()))
            }) {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("failed saving config.toml: {err}"),
                );
            }
            state.nntp().replace_config(cfg.clone());
            state.notify_config_reload();
            let res = build_policy_result(state, &cfg);
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::CategoryDelete => {
            let Some(cat_name) = params
                .category
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "category name is required".to_owned(),
                );
            };
            if cat_name == DEFAULT_AGENT_CATEGORY {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "cannot delete the built-in 'default' category"
                        .to_owned(),
                );
            }
            let mut cfg = state.nntp().config();
            if cfg.agent.categories.remove(cat_name).is_none() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::NotFound,
                    format!("category '{cat_name}' not found"),
                );
            }
            let cfg_file = state.config_file.clone();
            let cfg_w = cfg.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                write_config_atomic(&cfg_file, &cfg_w)
            })
            .await
            .unwrap_or_else(|e| {
                Err(nnus_sync::SyncError::Task(e.to_string()))
            }) {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("failed saving config.toml: {err}"),
                );
            }
            state.nntp().replace_config(cfg.clone());
            state.notify_config_reload();
            let res = build_policy_result(state, &cfg);
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::GroupAssign
        | AgentPolicyOpWire::GroupUnassign => {
            let assign = params.op == AgentPolicyOpWire::GroupAssign;
            let cat_name = if assign {
                let Some(c) = params
                    .category
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InvalidParams,
                        "category is required for group-assign"
                            .to_owned(),
                    );
                };
                if let Err(err) = validate_category_name(c) {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InvalidParams,
                        err.to_string(),
                    );
                }
                c.to_owned()
            } else {
                DEFAULT_AGENT_CATEGORY.to_owned()
            };
            if params.group_ids.is_empty() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "group_ids must not be empty".to_owned(),
                );
            }
            let store = state.store.clone();
            let gids: Vec<GroupId> = params
                .group_ids
                .iter()
                .map(|&g| GroupId::new(g))
                .collect();
            let gids_q = gids.clone();
            let names_res = tokio::task::spawn_blocking(move || {
                store.with_reader(|r| {
                    let mut out = Vec::with_capacity(gids_q.len());
                    for gid in gids_q {
                        if let Some(meta) =
                            r.group_view_meta(gid).map_err(|e| {
                                (
                                    RpcErrorCode::StoreError,
                                    format!("group lookup: {e}"),
                                )
                            })?
                        {
                            out.push((gid, meta.group_name));
                        }
                    }
                    Ok(out)
                })
            })
            .await;
            let resolved_groups = match names_res {
                Ok(Ok(v)) => v,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("group lookup failed: {err}"),
                    );
                }
            };
            let mut cfg = state.nntp().config();
            for (_, gname) in &resolved_groups {
                if assign {
                    cfg.agent.assign_group(&cat_name, gname);
                } else {
                    cfg.agent.unassign_group(gname);
                }
            }
            let cfg_file = state.config_file.clone();
            let cfg_w = cfg.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                write_config_atomic(&cfg_file, &cfg_w)
            })
            .await
            .unwrap_or_else(|e| {
                Err(nnus_sync::SyncError::Task(e.to_string()))
            }) {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("failed saving config.toml: {err}"),
                );
            }
            state.nntp().replace_config(cfg.clone());
            state.notify_config_reload();
            let state_p = Arc::clone(state);
            let cfg_p = cfg.clone();
            let updated_gids: Vec<GroupId> =
                resolved_groups.iter().map(|(g, _)| *g).collect();
            let _ = tokio::task::spawn_blocking(move || {
                sync_group_agent_params(
                    &state_p,
                    &cfg_p,
                    &updated_gids,
                );
            })
            .await;
            let mut res = build_policy_result(state, &cfg);
            res.updated_groups = resolved_groups.len();
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::SyncFlags => {
            if !state.is_plugged() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::SyncError,
                    "cannot synchronize flags while unplugged"
                        .to_owned(),
                );
            }
            let rep = match drain_oplog_for_daemon(state, None).await
            {
                Ok(r) => r,
                Err(msg) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::SyncError,
                        format!("sync-flags failed: {msg}"),
                    );
                }
            };
            let cfg = state.nntp().config();
            let mut res = build_policy_result(state, &cfg);
            res.synced_flags = rep.rows_completed + rep.rows_conflict;
            response_frame(id, &res, Vec::new())
        }
    }
}
