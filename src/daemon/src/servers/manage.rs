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

//! `server.upsert`, `server.copy`, `server.remove`, and `server.yank`
//! handlers editing `config.toml` and server rows.

use std::sync::Arc;

use nnus_core::{
    AuthConfig, ServerConfig, ServerId, ServerKind,
    validate_server_name,
};
use nnus_proto::{
    RawFrame, RpcErrorCode, ServerCopyParams, ServerRemoveParams,
    ServerRemoveResult, ServerUpsertParams, ServerUpsertResult,
    ServerYankParams,
};
use nnus_store::SERVER_STATE_OK;
use nnus_sync::{ResolvedNntpServer, write_config_atomic};
use serde_json::Value;

use super::{
    parse_auth_mode, parse_compress_mode, parse_server_kind,
    parse_tls_mode, resolve_server_row, run_writer,
};
use crate::errors::{error_frame, map_sync_err_code, response_frame};
use crate::state::DaemonState;

/// Handle `server.upsert`: validate non-secret server parameters,
/// atomically rewrite `config.toml`, reload runtime config, and
/// synchronize the server row in `meta.sqlite`.
pub(crate) async fn handle_server_upsert(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: ServerUpsertParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid server.upsert params: {err}"),
                );
            }
        };

    let name = params.name.trim().to_owned();
    if let Err(err) = validate_server_name(&name) {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            err.to_string(),
        );
    }
    let kind = match parse_server_kind(params.kind.as_deref()) {
        Ok(k) => k,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };
    let tls = match parse_tls_mode(params.tls.as_deref()) {
        Ok(t) => t,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };
    let compress =
        match parse_compress_mode(params.compress.as_deref()) {
            Ok(c) => c,
            Err((code, msg)) => {
                return error_frame(Some(id), code, msg);
            }
        };
    let auth = match params
        .auth_provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "none")
    {
        None => None,
        Some("pass") => {
            let mode =
                match parse_auth_mode(params.auth_mode.as_deref()) {
                    Ok(m) => m,
                    Err((code, msg)) => {
                        return error_frame(Some(id), code, msg);
                    }
                };
            Some(AuthConfig::Pass {
                entry: params
                    .auth_entry
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
                username: params
                    .auth_username
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
                mode,
                timeout_secs: None,
            })
        }
        Some("authinfo") => {
            let mode =
                match parse_auth_mode(params.auth_mode.as_deref()) {
                    Ok(m) => m,
                    Err((code, msg)) => {
                        return error_frame(Some(id), code, msg);
                    }
                };
            Some(AuthConfig::Authinfo {
                file: None,
                username: params
                    .auth_username
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty()),
                port: None,
                mode,
                timeout_secs: None,
            })
        }
        Some(other) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InvalidParams,
                format!(
                    concat!(
                        "unsupported auth_provider '{}'; ",
                        "edit config.toml directly for command/file"
                    ),
                    other
                ),
            );
        }
    };

    let srv_cfg = ServerConfig {
        kind,
        host: params.host.trim().to_owned(),
        path: None,
        layout: None,
        delete_mode: None,
        body_storage: None,
        port: params.port,
        tls,
        compress,
        read_only: Some(params.read_only),
        allow_insecure_auth: false,
        max_conns: params.max_conns,
        overview_depth: params.overview_depth,
        idle_timeout_secs: None,
        io_timeout_secs: None,
        active_refresh: None,
        active_ttl_secs: None,
        description_refresh: None,
        description_ttl_secs: None,
        background_auth: None,
        auto_sync_interval_secs: None,
        auto_active_interval_secs: None,
        idle: None,
        idle_mailboxes: None,
        idle_renew_secs: None,
        auth,
    };

    let state_c = Arc::clone(state);
    let res = tokio::task::spawn_blocking(move || {
        let mut cfg = state_c.nntp().config();
        srv_cfg.validate(&name, &cfg.general).map_err(|e| {
            (RpcErrorCode::InvalidParams, e.to_string())
        })?;
        let redacted =
            srv_cfg.to_redacted_json(&cfg.general).map_err(|e| {
                (RpcErrorCode::InvalidParams, e.to_string())
            })?;
        cfg.servers.insert(name.clone(), srv_cfg);
        write_config_atomic(&state_c.config_file, &cfg).map_err(
            |e| {
                (
                    RpcErrorCode::InternalError,
                    format!("writing config.toml failed: {e}"),
                )
            },
        )?;
        state_c.nntp().replace_config(cfg);
        let sid = run_writer(&state_c, |w| {
            let sid = w.upsert_server_config(
                kind.as_str(),
                &name,
                &redacted,
            )?;
            w.update_server_state(sid, SERVER_STATE_OK)?;
            Ok(sid)
        })?;
        state_c.set_server_runtime_state(sid.get(), "closed", None);
        state_c.notify_config_reload();
        Ok::<_, (RpcErrorCode, String)>(ServerUpsertResult {
            server_id: sid.get(),
            name,
            config_file: state_c.config_file.display().to_string(),
        })
    })
    .await;

    match res {
        Ok(Ok(payload)) => response_frame(id, &payload, Vec::new()),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("server.upsert task failed: {err}"),
        ),
    }
}

/// Handle `server.copy`: clone an existing server definition under a
/// new name in `config.toml` and `meta.sqlite` without copying
/// secrets.
pub(crate) async fn handle_server_copy(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: ServerCopyParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid server.copy params: {err}"),
                );
            }
        };

    let dest = params.to.trim().to_owned();
    if let Err(err) = validate_server_name(&dest) {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            err.to_string(),
        );
    }

    let state_c = Arc::clone(state);
    let sid_opt = params.server_id;
    let from_opt = params.from;
    let res = tokio::task::spawn_blocking(move || {
        let src_row = resolve_server_row(
            &state_c.store,
            sid_opt,
            from_opt.as_deref(),
        )?;
        if src_row.kind == "local" {
            return Err((
                RpcErrorCode::InvalidParams,
                "cannot copy built-in local server".to_owned(),
            ));
        }
        let mut cfg = state_c.nntp().config();
        if cfg.servers.contains_key(&dest) {
            return Err((
                RpcErrorCode::Conflict,
                format!("server '{dest}' already exists"),
            ));
        }
        let cloned = if let Some(existing) = cfg.server(&src_row.name)
        {
            existing.clone()
        } else {
            let resolved = ResolvedNntpServer::from_db_config(
                &src_row.name,
                &src_row.config,
            )
            .map_err(|e| (map_sync_err_code(&e), e.to_string()))?;
            ServerConfig {
                kind: ServerKind::Nntp,
                host: resolved.connect.host,
                path: None,
                layout: None,
                delete_mode: None,
                body_storage: None,
                port: Some(resolved.connect.port),
                tls: Some(resolved.connect.tls),
                compress: Some(resolved.connect.compress),
                read_only: Some(true),
                allow_insecure_auth: false,
                max_conns: Some(resolved.max_conns),
                overview_depth: Some(resolved.overview_depth),
                idle_timeout_secs: None,
                io_timeout_secs: None,
                active_refresh: None,
                active_ttl_secs: None,
                description_refresh: None,
                description_ttl_secs: None,
                background_auth: None,
                auto_sync_interval_secs: None,
                auto_active_interval_secs: None,
                idle: None,
                idle_mailboxes: None,
                idle_renew_secs: None,
                auth: None,
            }
        };
        let kind_str = cloned.kind.as_str().to_owned();
        let redacted =
            cloned.to_redacted_json(&cfg.general).map_err(|e| {
                (RpcErrorCode::InvalidParams, e.to_string())
            })?;
        cfg.servers.insert(dest.clone(), cloned);
        write_config_atomic(&state_c.config_file, &cfg).map_err(
            |e| {
                (
                    RpcErrorCode::InternalError,
                    format!("writing config.toml failed: {e}"),
                )
            },
        )?;
        state_c.nntp().replace_config(cfg);
        let sid = run_writer(&state_c, |w| {
            let sid =
                w.upsert_server_config(&kind_str, &dest, &redacted)?;
            w.update_server_state(sid, SERVER_STATE_OK)?;
            Ok(sid)
        })?;
        state_c.set_server_runtime_state(sid.get(), "closed", None);
        state_c.notify_config_reload();
        Ok::<_, (RpcErrorCode, String)>(ServerUpsertResult {
            server_id: sid.get(),
            name: dest,
            config_file: state_c.config_file.display().to_string(),
        })
    })
    .await;

    match res {
        Ok(Ok(payload)) => response_frame(id, &payload, Vec::new()),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("server.copy task failed: {err}"),
        ),
    }
}

/// Handle `server.remove`: remove a server from `config.toml`,
/// snapshot it onto the daemon kill ring for `server.yank`, and
/// evict its idle connections.
pub(crate) async fn handle_server_remove(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: ServerRemoveParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid server.remove params: {err}"),
                );
            }
        };

    let state_c = Arc::clone(state);
    let sid_opt = params.server_id;
    let name_opt = params.server;
    let if_ephemeral = params.if_ephemeral;
    let res = tokio::task::spawn_blocking(move || {
        let row = resolve_server_row(
            &state_c.store,
            sid_opt,
            name_opt.as_deref(),
        )?;
        if row.kind == "local" {
            return Err((
                RpcErrorCode::InvalidParams,
                "cannot kill built-in local server".to_owned(),
            ));
        }

        let sid = ServerId::new(row.id);
        if if_ephemeral {
            if !row.ephemeral {
                return Ok(ServerRemoveResult {
                    server_id: row.id,
                    name: row.name,
                    removed_toml: None,
                    deleted_row: false,
                });
            }
            let deleted_row = run_writer(&state_c, |w| {
                w.delete_ephemeral_server_if_unsubscribed(sid)
            })?;
            if deleted_row {
                state_c.nntp().evict_server(&row.name);
                state_c.clear_server_runtime_state(row.id);
                state_c.notify_config_reload();
            }
            return Ok(ServerRemoveResult {
                server_id: row.id,
                name: row.name,
                removed_toml: None,
                deleted_row,
            });
        }

        let mut cfg = state_c.nntp().config();
        let removed_toml = if let Some(removed) =
            cfg.servers.remove(&row.name)
        {
            write_config_atomic(&state_c.config_file, &cfg).map_err(
                |e| {
                    (
                        RpcErrorCode::InternalError,
                        format!("writing config.toml failed: {e}"),
                    )
                },
            )?;
            state_c.nntp().replace_config(cfg);
            Some(removed.to_toml_snippet().map_err(|e| {
                (RpcErrorCode::InternalError, e.to_string())
            })?)
        } else {
            state_c.nntp().evict_server(&row.name);
            None
        };

        let deleted_row =
            run_writer(&state_c, |w| w.delete_server_if_unused(sid))?;
        if deleted_row {
            state_c.clear_server_runtime_state(row.id);
        } else {
            state_c.set_server_runtime_state(row.id, "denied", None);
        }
        state_c.notify_config_reload();

        Ok::<_, (RpcErrorCode, String)>(ServerRemoveResult {
            server_id: row.id,
            name: row.name,
            removed_toml,
            deleted_row,
        })
    })
    .await;

    match res {
        Ok(Ok(payload)) => response_frame(id, &payload, Vec::new()),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("server.remove task failed: {err}"),
        ),
    }
}

/// Handle `server.yank`: restore the most recently removed server
/// entry from the daemon kill ring back into `config.toml` and
/// `meta.sqlite`.
pub(crate) async fn handle_server_yank(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: ServerYankParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid server.yank params: {err}"),
                );
            }
        };

    let name = params.name.trim().to_owned();
    let toml_raw = params.toml;
    let state_c = Arc::clone(state);
    let res = tokio::task::spawn_blocking(move || {
        let mut cfg = state_c.nntp().config();
        let restored = ServerConfig::parse_toml_snippet(
            &name,
            &toml_raw,
            &cfg.general,
        )
        .map_err(|e| (RpcErrorCode::InvalidParams, e.to_string()))?;
        if cfg.servers.contains_key(&name) {
            return Err((
                RpcErrorCode::Conflict,
                format!("server '{name}' already exists"),
            ));
        }
        let kind_str = restored.kind.as_str().to_owned();
        let redacted =
            restored.to_redacted_json(&cfg.general).map_err(|e| {
                (RpcErrorCode::InvalidParams, e.to_string())
            })?;
        cfg.servers.insert(name.clone(), restored);
        write_config_atomic(&state_c.config_file, &cfg).map_err(
            |e| {
                (
                    RpcErrorCode::InternalError,
                    format!("writing config.toml failed: {e}"),
                )
            },
        )?;
        state_c.nntp().replace_config(cfg);
        let sid = run_writer(&state_c, |w| {
            let sid =
                w.upsert_server_config(&kind_str, &name, &redacted)?;
            w.update_server_state(sid, SERVER_STATE_OK)?;
            Ok(sid)
        })?;
        state_c.set_server_runtime_state(sid.get(), "closed", None);
        state_c.notify_config_reload();
        Ok::<_, (RpcErrorCode, String)>(ServerUpsertResult {
            server_id: sid.get(),
            name,
            config_file: state_c.config_file.display().to_string(),
        })
    })
    .await;

    match res {
        Ok(Ok(payload)) => response_frame(id, &payload, Vec::new()),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("server.yank task failed: {err}"),
        ),
    }
}
