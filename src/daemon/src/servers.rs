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

//! Server lifecycle, paginated active-list browsing, declarative
//! `config.toml` server management, and bogus-group RPC handlers for
//! `nnusd`.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use nnus_core::{
    AuthConfig, AuthMode, CompressMode, GroupId, ServerConfig,
    ServerId, ServerKind, TlsMode, validate_server_name,
};
use nnus_proto::{
    BROWSE_COLS, BrowseRowWire, GroupBogusParams, GroupBogusResult,
    RawFrame, RpcErrorCode, SERVER_COLS, ServerBrowseParams,
    ServerBrowseResult, ServerCloseParams, ServerCloseResult,
    ServerCompactParams, ServerCompactResult, ServerCopyParams,
    ServerListResult, ServerOpenParams, ServerOpenResult,
    ServerReloadResult, ServerRemoveParams, ServerRemoveResult,
    ServerRowWire, ServerStatusParams, ServerStatusResult,
    ServerUpsertParams, ServerUpsertResult, ServerYankParams,
    SyncProgressEvent,
};
use nnus_store::{
    LEVEL_KILLED, LEVEL_SUBSCRIBED_MAX, SERVER_STATE_DISABLED,
    SERVER_STATE_ERROR, SERVER_STATE_OK, ServerRow,
};
use nnus_sync::{
    ResolvedNntpServer, fetch_nntp_active_entries,
    sync_nntp_active_list, test_nntp_server, write_config_atomic,
};
use serde_json::{Value, json};
use tracing::warn;

use crate::groups::{
    map_sync_err_code, open_or_init_reader, with_writer_sync,
};
use crate::server::{ServerState, error_frame, response_frame};

const MAX_BROWSE_LIMIT: usize = 2_000;

fn run_writer<F, T>(
    state: &ServerState,
    f: F,
) -> Result<T, (RpcErrorCode, String)>
where
    F: FnOnce(
        &nnus_store::StoreWriter,
    ) -> Result<T, nnus_store::StoreError>,
{
    with_writer_sync(&state.writer, &state.meta_db_file, f)
}

fn parse_caps_value(raw: Option<&str>) -> Option<Value> {
    raw.and_then(|s| serde_json::from_str::<Value>(s).ok())
}

fn parse_config_value(raw: &str) -> Value {
    serde_json::from_str::<Value>(raw)
        .unwrap_or_else(|_| Value::Object(serde_json::Map::new()))
}

fn resolve_server_row(
    db: &std::path::Path,
    sid: Option<i64>,
    name: Option<&str>,
) -> Result<ServerRow, (RpcErrorCode, String)> {
    let reader = open_or_init_reader(db)?;
    let row = if let Some(id) = sid {
        if id <= 0 {
            return Err((
                RpcErrorCode::InvalidParams,
                "sid must be a positive integer".to_owned(),
            ));
        }
        reader.server_by_id(ServerId::new(id))
    } else if let Some(n) =
        name.map(str::trim).filter(|s| !s.is_empty())
    {
        reader.server_by_name(n)
    } else {
        return Err((
            RpcErrorCode::InvalidParams,
            "either sid or name is required".to_owned(),
        ));
    }
    .map_err(|e| {
        (
            RpcErrorCode::StoreError,
            format!("server lookup failed: {e}"),
        )
    })?;

    row.ok_or_else(|| {
        (RpcErrorCode::NotFound, "server not found".to_owned())
    })
}

fn parse_server_kind(
    raw: Option<&str>,
) -> Result<ServerKind, (RpcErrorCode, String)> {
    match raw.map(str::trim).unwrap_or("nntp") {
        "" | "nntp" => Ok(ServerKind::Nntp),
        "imap" => Ok(ServerKind::Imap),
        "rss" => Ok(ServerKind::Rss),
        "smtp" => Ok(ServerKind::Smtp),
        other => Err((
            RpcErrorCode::InvalidParams,
            format!("unsupported server kind '{other}'"),
        )),
    }
}

fn parse_tls_mode(
    raw: Option<&str>,
) -> Result<Option<TlsMode>, (RpcErrorCode, String)> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some("implicit") => Ok(Some(TlsMode::Implicit)),
        Some("starttls") => Ok(Some(TlsMode::Starttls)),
        Some("none") => Ok(Some(TlsMode::None)),
        Some(other) => Err((
            RpcErrorCode::InvalidParams,
            format!("invalid tls mode '{other}'"),
        )),
    }
}

fn parse_compress_mode(
    raw: Option<&str>,
) -> Result<Option<CompressMode>, (RpcErrorCode, String)> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some("auto") => Ok(Some(CompressMode::Auto)),
        Some("on") => Ok(Some(CompressMode::On)),
        Some("off") => Ok(Some(CompressMode::Off)),
        Some(other) => Err((
            RpcErrorCode::InvalidParams,
            format!("invalid compress mode '{other}'"),
        )),
    }
}

fn parse_auth_mode(
    raw: Option<&str>,
) -> Result<AuthMode, (RpcErrorCode, String)> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None | Some("proactive") => Ok(AuthMode::Proactive),
        Some("on-demand") => Ok(AuthMode::OnDemand),
        Some(other) => Err((
            RpcErrorCode::InvalidParams,
            format!("invalid auth_mode '{other}'"),
        )),
    }
}

fn sanitize_foreign_name(host: &str, port: u16) -> String {
    let mut out = String::from("foreign-");
    for ch in host.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.')
        {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('-');
        }
    }
    let suffix = format!("-{port}");
    let max_prefix = 64usize.saturating_sub(suffix.len());
    out.truncate(max_prefix);
    out.push_str(&suffix);
    out
}

pub(crate) async fn handle_server_list(
    id: u64,
    _params_val: Value,
    state: &ServerState,
) -> RawFrame {
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        let reader = open_or_init_reader(&db)?;
        reader.server_list().map_err(|e| {
            (
                RpcErrorCode::StoreError,
                format!("server.list failed: {e}"),
            )
        })
    })
    .await;

    match res {
        Ok(Ok(servers)) => {
            let rows: Vec<ServerRowWire> = servers
                .into_iter()
                .map(|s| {
                    let (st, _) = state.effective_server_state(
                        s.id, &s.kind, s.state,
                    );
                    (
                        s.id,
                        s.kind,
                        s.name,
                        st,
                        s.group_count,
                        parse_caps_value(s.caps.as_deref()),
                    )
                })
                .collect();
            let payload = ServerListResult {
                cols: SERVER_COLS
                    .iter()
                    .map(|c| (*c).to_owned())
                    .collect(),
                rows,
            };
            response_frame(id, &payload, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("server.list task failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_server_status(
    id: u64,
    params_val: Value,
    state: &ServerState,
) -> RawFrame {
    let params: ServerStatusParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid server.status params: {err}"),
                );
            }
        };

    let db = state.meta_db_file.clone();
    let sid = params.sid;
    let name = params.name;
    let res = tokio::task::spawn_blocking(move || {
        resolve_server_row(&db, sid, name.as_deref())
    })
    .await;

    match res {
        Ok(Ok(row)) => {
            let (st, last_error) = state
                .effective_server_state(row.id, &row.kind, row.state);
            let conns = state.nntp.active_conns(&row.name);
            let payload = ServerStatusResult {
                sid: row.id,
                kind: row.kind,
                name: row.name,
                state: st,
                groups: row.group_count,
                subscribed: row.subscribed_count,
                caps: parse_caps_value(row.caps.as_deref()),
                last_error,
                conns,
                config: parse_config_value(&row.config),
                config_file: Some(
                    state.config_file.display().to_string(),
                ),
            };
            response_frame(id, &payload, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("server.status task failed: {err}"),
        ),
    }
}

async fn open_single_server(
    row: &ServerRow,
    state: &Arc<ServerState>,
) -> Result<String, (RpcErrorCode, String)> {
    let sid = ServerId::new(row.id);
    if row.kind == "local" {
        state.set_server_runtime_state(row.id, "opened", None);
        return Ok("opened".to_owned());
    }

    // Clear persisted disabled/error state before probing.
    let state_w = Arc::clone(state);
    tokio::task::spawn_blocking(move || {
        run_writer(&state_w, |w| {
            w.update_server_state(sid, SERVER_STATE_OK)
        })
    })
    .await
    .map_err(|e| {
        (
            RpcErrorCode::InternalError,
            format!("server.open state task failed: {e}"),
        )
    })??;

    if row.kind != "nntp" {
        state.set_server_runtime_state(row.id, "opened", None);
        return Ok("opened".to_owned());
    }

    let resolved = state
        .nntp
        .resolve_nntp_server(&row.name, Some(&row.config))
        .map_err(|e| (map_sync_err_code(&e), e.to_string()))?;

    match test_nntp_server(&resolved).await {
        Ok(rep) => {
            let caps_json = json!({
                "implementation": rep.implementation,
                "tls_mode": rep.tls_mode,
                "tls_version": rep.tls_version,
                "authenticated": rep.authenticated,
                "compression_active": rep.compression_active,
                "has_over": rep.has_over,
                "has_hdr": rep.has_hdr,
                "has_xref": rep.has_xref,
                "has_starttls": rep.has_starttls,
                "has_compress_deflate": rep.has_compress_deflate,
            })
            .to_string();
            let state_c = Arc::clone(state);
            let _ = tokio::task::spawn_blocking(move || {
                run_writer(&state_c, |w| {
                    w.update_server_caps(sid, &caps_json)
                })
            })
            .await;
            state.set_server_runtime_state(row.id, "opened", None);
            Ok("opened".to_owned())
        }
        Err(err) => {
            let code = map_sync_err_code(&err);
            let msg = err.to_string();
            let state_e = Arc::clone(state);
            let _ = tokio::task::spawn_blocking(move || {
                run_writer(&state_e, |w| {
                    w.update_server_state(sid, SERVER_STATE_ERROR)
                })
            })
            .await;
            state.set_server_runtime_state(
                row.id,
                "error",
                Some(msg.clone()),
            );
            Err((code, msg))
        }
    }
}

pub(crate) async fn handle_server_open(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
) -> RawFrame {
    let params: ServerOpenParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid server.open params: {err}"),
                );
            }
        };

    let db = state.meta_db_file.clone();
    let targets_res = if params.all {
        tokio::task::spawn_blocking(move || {
            let reader = open_or_init_reader(&db)?;
            let all = reader.server_list().map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server.list failed: {e}"),
                )
            })?;
            Ok::<_, (RpcErrorCode, String)>(
                all.into_iter()
                    .filter(|s| s.kind != "local")
                    .collect::<Vec<_>>(),
            )
        })
        .await
    } else {
        let sid = params.sid;
        let name = params.name;
        tokio::task::spawn_blocking(move || {
            Ok(vec![resolve_server_row(&db, sid, name.as_deref())?])
        })
        .await
    };

    let targets = match targets_res {
        Ok(Ok(rows)) => rows,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("server.open lookup failed: {err}"),
            );
        }
    };

    let mut out_rows = Vec::with_capacity(targets.len());
    let mut last_state = "opened".to_owned();
    for row in &targets {
        match open_single_server(row, state).await {
            Ok(st) => {
                last_state.clone_from(&st);
                out_rows.push((row.id, st));
            }
            Err((code, msg)) => {
                if !params.all {
                    return error_frame(Some(id), code, msg);
                }
                warn!(
                    server = %row.name,
                    error = %msg,
                    "server.open(all) failed for server"
                );
                last_state = "error".to_owned();
                out_rows.push((row.id, "error".to_owned()));
            }
        }
    }

    response_frame(
        id,
        &ServerOpenResult {
            state: last_state,
            rows: out_rows,
        },
        Vec::new(),
    )
}

pub(crate) async fn handle_server_close(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
) -> RawFrame {
    let params: ServerCloseParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid server.close params: {err}"),
                );
            }
        };

    let db = state.meta_db_file.clone();
    let targets_res = if params.remove_denials || params.all {
        tokio::task::spawn_blocking(move || {
            let reader = open_or_init_reader(&db)?;
            let all = reader.server_list().map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server.list failed: {e}"),
                )
            })?;
            Ok::<_, (RpcErrorCode, String)>(
                all.into_iter()
                    .filter(|s| s.kind != "local")
                    .collect::<Vec<_>>(),
            )
        })
        .await
    } else {
        let sid = params.sid;
        let name = params.name;
        tokio::task::spawn_blocking(move || {
            Ok(vec![resolve_server_row(&db, sid, name.as_deref())?])
        })
        .await
    };

    let targets = match targets_res {
        Ok(Ok(rows)) => rows,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("server.close lookup failed: {err}"),
            );
        }
    };

    if params.remove_denials {
        let denied_rows: Vec<ServerRow> = targets
            .into_iter()
            .filter(|s| state.is_server_denied(s.id, s.state))
            .collect();
        let mut out_rows = Vec::with_capacity(denied_rows.len());
        let state_w = Arc::clone(state);
        let ids: Vec<ServerId> =
            denied_rows.iter().map(|s| ServerId::new(s.id)).collect();
        let db_res = tokio::task::spawn_blocking(move || {
            run_writer(&state_w, |w| {
                for sid in ids {
                    w.update_server_state(sid, SERVER_STATE_OK)?;
                }
                Ok(())
            })
        })
        .await;
        match db_res {
            Ok(Ok(())) => {}
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!(
                        "server.close remove_denials failed: {err}"
                    ),
                );
            }
        }
        for s in denied_rows {
            state.set_server_runtime_state(s.id, "closed", None);
            out_rows.push((s.id, "closed".to_owned()));
        }
        return response_frame(
            id,
            &ServerCloseResult {
                state: "closed".to_owned(),
                rows: out_rows,
            },
            Vec::new(),
        );
    }

    for row in &targets {
        if row.kind == "local" {
            return error_frame(
                Some(id),
                RpcErrorCode::InvalidParams,
                "cannot close or deny built-in local server"
                    .to_owned(),
            );
        }
    }

    let next_state = if params.deny { "denied" } else { "closed" };
    let db_state = if params.deny {
        SERVER_STATE_DISABLED
    } else {
        SERVER_STATE_OK
    };

    for row in &targets {
        state.nntp.evict_server(&row.name);
    }

    let ids: Vec<ServerId> =
        targets.iter().map(|s| ServerId::new(s.id)).collect();
    let state_w = Arc::clone(state);
    let db_res = tokio::task::spawn_blocking(move || {
        run_writer(&state_w, |w| {
            for sid in ids {
                w.update_server_state(sid, db_state)?;
            }
            Ok(())
        })
    })
    .await;
    match db_res {
        Ok(Ok(())) => {}
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("server.close write failed: {err}"),
            );
        }
    }

    let mut out_rows = Vec::with_capacity(targets.len());
    for row in targets {
        state.set_server_runtime_state(row.id, next_state, None);
        out_rows.push((row.id, next_state.to_owned()));
    }

    response_frame(
        id,
        &ServerCloseResult {
            state: next_state.to_owned(),
            rows: out_rows,
        },
        Vec::new(),
    )
}

pub(crate) async fn handle_server_browse(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
) -> RawFrame {
    let params: ServerBrowseParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid server.browse params: {err}"),
                );
            }
        };

    let limit = params.limit.clamp(1, MAX_BROWSE_LIMIT);
    let mut refresh = params.refresh;
    let mut resolved_override: Option<ResolvedNntpServer> = None;

    let row: ServerRow = if let Some(host_raw) = params
        .foreign_host
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let tls = match parse_tls_mode(params.foreign_tls.as_deref())
        {
            Ok(v) => v,
            Err((code, msg)) => {
                return error_frame(Some(id), code, msg);
            }
        };
        let srv_cfg = ServerConfig {
            kind: ServerKind::Nntp,
            host: host_raw.to_owned(),
            port: params.foreign_port,
            tls,
            compress: None,
            read_only: true,
            allow_insecure_auth: false,
            max_conns: Some(2),
            overview_depth: None,
            idle_timeout_secs: None,
            io_timeout_secs: None,
            auth: None,
        };
        let general = state.nntp.config().general;
        let fname =
            sanitize_foreign_name(host_raw, srv_cfg.effective_port());
        if let Err(err) = srv_cfg.validate(&fname, &general) {
            return error_frame(
                Some(id),
                RpcErrorCode::InvalidParams,
                err.to_string(),
            );
        }
        let resolved = match ResolvedNntpServer::from_server_config(
            &fname, &srv_cfg, &general, None,
        ) {
            Ok(r) => r,
            Err(err) => {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    err.to_string(),
                );
            }
        };
        let redacted = resolved.redacted_config_json.clone();
        let state_w = Arc::clone(state);
        let db_read = state.meta_db_file.clone();
        let fname_c = fname.clone();
        let created = tokio::task::spawn_blocking(move || {
            let sid = run_writer(&state_w, |w| {
                w.upsert_server_config("nntp", &fname_c, &redacted)
            })?;
            let reader = open_or_init_reader(&db_read)?;
            reader
                .server_by_id(sid)
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("foreign server load failed: {e}"),
                    )
                })?
                .ok_or_else(|| {
                    (
                        RpcErrorCode::StoreError,
                        "foreign server disappeared".to_owned(),
                    )
                })
        })
        .await;
        resolved_override = Some(resolved);
        match created {
            Ok(Ok(r)) => {
                if r.group_count == 0 {
                    refresh = true;
                }
                r
            }
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("foreign server task failed: {err}"),
                );
            }
        }
    } else {
        let db = state.meta_db_file.clone();
        let sid = params.sid;
        let name = params.name.clone();
        match tokio::task::spawn_blocking(move || {
            resolve_server_row(&db, sid, name.as_deref())
        })
        .await
        {
            Ok(Ok(r)) => r,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("server.browse lookup failed: {err}"),
                );
            }
        }
    };

    if state.is_server_denied(row.id, row.state) {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            format!("server '{}' is denied; open it first", row.name),
        );
    }

    let need_refresh = refresh
        || (row.kind == "nntp"
            && row.group_count == 0
            && params.offset == 0
            && params
                .pattern
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty));

    let mut discovered = 0usize;
    if need_refresh && row.kind == "nntp" {
        let resolved = match resolved_override {
            Some(r) => r,
            None => match state
                .nntp
                .resolve_nntp_server(&row.name, Some(&row.config))
            {
                Ok(r) => r,
                Err(err) => {
                    return error_frame(
                        Some(id),
                        map_sync_err_code(&err),
                        err.to_string(),
                    );
                }
            },
        };
        let pool = state.nntp.pool_for(&resolved);
        state.events.emit_sync_progress(
            SyncProgressEvent {
                server: row.name.clone(),
                group: "*".to_owned(),
                phase: "active".to_owned(),
                done: 0,
                total: 0,
            },
            true,
        );
        match sync_nntp_active_list(
            &state.meta_db_file,
            &resolved,
            Some(&pool),
        )
        .await
        {
            Ok(rep) => {
                discovered = rep.groups_discovered;
                state
                    .set_server_runtime_state(row.id, "opened", None);
                state.events.emit_sync_progress(
                    SyncProgressEvent {
                        server: row.name.clone(),
                        group: "*".to_owned(),
                        phase: "active".to_owned(),
                        done: discovered as u64,
                        total: discovered as u64,
                    },
                    true,
                );
            }
            Err(err) => {
                let code = map_sync_err_code(&err);
                let msg = err.to_string();
                state.set_server_runtime_state(
                    row.id,
                    "error",
                    Some(msg.clone()),
                );
                return error_frame(Some(id), code, msg);
            }
        }
    }

    let db = state.meta_db_file.clone();
    let sid = ServerId::new(row.id);
    let pat = params.pattern;
    let offset = params.offset;
    let page_res = tokio::task::spawn_blocking(move || {
        let reader = open_or_init_reader(&db)?;
        reader
            .group_browse_page(sid, pat.as_deref(), offset, limit)
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server.browse query failed: {e}"),
                )
            })
    })
    .await;

    match page_res {
        Ok(Ok(page)) => {
            let rows: Vec<BrowseRowWire> = page
                .rows
                .into_iter()
                .map(|g| {
                    (
                        g.name,
                        g.active_status,
                        g.active_low,
                        g.active_high,
                        g.estimated_count,
                        g.level,
                        g.description,
                    )
                })
                .collect();
            let payload = ServerBrowseResult {
                sid: row.id,
                server: row.name,
                cols: BROWSE_COLS
                    .iter()
                    .map(|c| (*c).to_owned())
                    .collect(),
                rows,
                total: page.total,
                offset: page.offset,
                discovered,
            };
            response_frame(id, &payload, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("server.browse task failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_server_reload(
    id: u64,
    _params_val: Value,
    state: &Arc<ServerState>,
) -> RawFrame {
    let cfg_path = state.config_file.clone();
    let state_c = Arc::clone(state);
    let res = tokio::task::spawn_blocking(move || {
        let _ = state_c.nntp.reload_from_path(&cfg_path).map_err(
            |e| {
                (
                    RpcErrorCode::InvalidParams,
                    format!("reload failed: {e}"),
                )
            },
        )?;
        let synced = run_writer(&state_c, |w| {
            state_c.nntp.sync_servers_to_store(w).map_err(|e| {
                nnus_store::StoreError::InvalidInput(e.to_string())
            })
        })?;
        Ok::<_, (RpcErrorCode, String)>(ServerReloadResult {
            config_file: cfg_path.display().to_string(),
            servers: synced,
        })
    })
    .await;

    match res {
        Ok(Ok(payload)) => response_frame(id, &payload, Vec::new()),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("server.reload task failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_server_upsert(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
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
        port: params.port,
        tls,
        compress,
        read_only: params.read_only,
        allow_insecure_auth: false,
        max_conns: params.max_conns,
        overview_depth: params.overview_depth,
        idle_timeout_secs: None,
        io_timeout_secs: None,
        auth,
    };

    let state_c = Arc::clone(state);
    let res = tokio::task::spawn_blocking(move || {
        let mut cfg = state_c.nntp.config();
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
        state_c.nntp.replace_config(cfg);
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
        Ok::<_, (RpcErrorCode, String)>(ServerUpsertResult {
            sid: sid.get(),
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

pub(crate) async fn handle_server_copy(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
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
    let sid_opt = params.sid;
    let from_opt = params.from;
    let res = tokio::task::spawn_blocking(move || {
        let src_row = resolve_server_row(
            &state_c.meta_db_file,
            sid_opt,
            from_opt.as_deref(),
        )?;
        if src_row.kind == "local" {
            return Err((
                RpcErrorCode::InvalidParams,
                "cannot copy built-in local server".to_owned(),
            ));
        }
        let mut cfg = state_c.nntp.config();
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
                port: Some(resolved.connect.port),
                tls: Some(resolved.connect.tls),
                compress: Some(resolved.connect.compress),
                read_only: true,
                allow_insecure_auth: false,
                max_conns: Some(resolved.max_conns),
                overview_depth: Some(resolved.overview_depth),
                idle_timeout_secs: None,
                io_timeout_secs: None,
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
        state_c.nntp.replace_config(cfg);
        let sid = run_writer(&state_c, |w| {
            let sid =
                w.upsert_server_config(&kind_str, &dest, &redacted)?;
            w.update_server_state(sid, SERVER_STATE_OK)?;
            Ok(sid)
        })?;
        state_c.set_server_runtime_state(sid.get(), "closed", None);
        Ok::<_, (RpcErrorCode, String)>(ServerUpsertResult {
            sid: sid.get(),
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

pub(crate) async fn handle_server_remove(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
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
    let sid_opt = params.sid;
    let name_opt = params.name;
    let res = tokio::task::spawn_blocking(move || {
        let row = resolve_server_row(
            &state_c.meta_db_file,
            sid_opt,
            name_opt.as_deref(),
        )?;
        if row.kind == "local" {
            return Err((
                RpcErrorCode::InvalidParams,
                "cannot kill built-in local server".to_owned(),
            ));
        }

        let mut cfg = state_c.nntp.config();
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
            state_c.nntp.replace_config(cfg);
            Some(removed.to_toml_snippet().map_err(|e| {
                (RpcErrorCode::InternalError, e.to_string())
            })?)
        } else {
            state_c.nntp.evict_server(&row.name);
            None
        };

        let sid = ServerId::new(row.id);
        let deleted_row =
            run_writer(&state_c, |w| w.delete_server_if_unused(sid))?;
        if deleted_row {
            state_c.clear_server_runtime_state(row.id);
        } else {
            state_c.set_server_runtime_state(row.id, "denied", None);
        }

        Ok::<_, (RpcErrorCode, String)>(ServerRemoveResult {
            sid: row.id,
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

pub(crate) async fn handle_server_yank(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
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
        let mut cfg = state_c.nntp.config();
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
        state_c.nntp.replace_config(cfg);
        let sid = run_writer(&state_c, |w| {
            let sid =
                w.upsert_server_config(&kind_str, &name, &redacted)?;
            w.update_server_state(sid, SERVER_STATE_OK)?;
            Ok(sid)
        })?;
        state_c.set_server_runtime_state(sid.get(), "closed", None);
        Ok::<_, (RpcErrorCode, String)>(ServerUpsertResult {
            sid: sid.get(),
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

pub(crate) async fn handle_server_compact(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
) -> RawFrame {
    let params: ServerCompactParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid server.compact params: {err}"),
                );
            }
        };

    let state_c = Arc::clone(state);
    let sid_opt = params.sid;
    let name_opt = params.name;
    let res = tokio::task::spawn_blocking(move || {
        let row = resolve_server_row(
            &state_c.meta_db_file,
            sid_opt,
            name_opt.as_deref(),
        )?;
        let pages = run_writer(&state_c, |w| w.compact_store())?;
        Ok::<_, (RpcErrorCode, String)>(ServerCompactResult {
            sid: row.id,
            pages_checkpointed: pages,
            ok: true,
        })
    })
    .await;

    match res {
        Ok(Ok(payload)) => response_frame(id, &payload, Vec::new()),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("server.compact task failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_group_bogus(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
) -> RawFrame {
    let params: GroupBogusParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.bogus params: {err}"),
                );
            }
        };

    let db = state.meta_db_file.clone();
    let sid_filter = params.sid;
    let loaded = tokio::task::spawn_blocking(move || {
        let reader = open_or_init_reader(&db)?;
        let servers = reader.server_list().map_err(|e| {
            (
                RpcErrorCode::StoreError,
                format!("server.list failed: {e}"),
            )
        })?;
        let groups: Vec<_> = reader
            .group_list_wire(1, LEVEL_SUBSCRIBED_MAX)
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("group list failed: {e}"),
                )
            })?
            .into_iter()
            .filter(|g| sid_filter.is_none_or(|s| g.server_id == s))
            .collect();
        Ok::<_, (RpcErrorCode, String)>((servers, groups))
    })
    .await;

    let (servers, groups) = match loaded {
        Ok(Ok(pair)) => pair,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("group.bogus query failed: {err}"),
            );
        }
    };

    let srv_by_id: BTreeMap<i64, ServerRow> =
        servers.into_iter().map(|s| (s.id, s)).collect();

    let mut active_sets: BTreeMap<i64, HashSet<String>> =
        BTreeMap::new();
    let mut x_sets: BTreeMap<i64, HashSet<String>> = BTreeMap::new();

    if params.refresh {
        let needed_sids: HashSet<i64> =
            groups.iter().map(|g| g.server_id).collect();
        for sid_i64 in needed_sids {
            let Some(srv) = srv_by_id.get(&sid_i64) else {
                continue;
            };
            if srv.kind != "nntp"
                || state.is_server_denied(srv.id, srv.state)
            {
                continue;
            }
            let resolved = match state
                .nntp
                .resolve_nntp_server(&srv.name, Some(&srv.config))
            {
                Ok(r) => r,
                Err(_) => continue,
            };
            let pool = state.nntp.pool_for(&resolved);
            match fetch_nntp_active_entries(&resolved, Some(&pool))
                .await
            {
                Ok(entries) => {
                    let mut present =
                        HashSet::with_capacity(entries.len());
                    let mut removed = HashSet::new();
                    for e in entries {
                        if e.status.trim() == "x" {
                            removed.insert(e.name.clone());
                        }
                        present.insert(e.name);
                    }
                    active_sets.insert(sid_i64, present);
                    x_sets.insert(sid_i64, removed);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        map_sync_err_code(&err),
                        format!(
                            "group.bogus active refresh failed: {err}"
                        ),
                    );
                }
            }
        }
    }

    let mut bogus: Vec<(i64, String, String)> = Vec::new();
    for g in groups {
        let srv_name = srv_by_id
            .get(&g.server_id)
            .map_or_else(String::new, |s| s.name.clone());
        let is_bogus =
            if let Some(present) = active_sets.get(&g.server_id) {
                !present.contains(&g.name)
                    || x_sets
                        .get(&g.server_id)
                        .is_some_and(|xs| xs.contains(&g.name))
            } else {
                g.active_status.as_deref().map(str::trim) == Some("x")
            };
        if is_bogus {
            bogus.push((g.gid, srv_name, g.name));
        }
    }

    let mut killed = Vec::new();
    if params.kill && !bogus.is_empty() {
        let gids: Vec<GroupId> = bogus
            .iter()
            .map(|(gid, _, _)| GroupId::new(*gid))
            .collect();
        let state_w = Arc::clone(state);
        let kill_res = tokio::task::spawn_blocking(move || {
            run_writer(&state_w, |w| {
                let mut out = Vec::with_capacity(gids.len());
                for gid in gids {
                    w.set_group_level(gid, LEVEL_KILLED)?;
                    out.push(gid.get());
                }
                Ok(out)
            })
        })
        .await;
        match kill_res {
            Ok(Ok(ids)) => killed = ids,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("group.bogus kill failed: {err}"),
                );
            }
        }
    }

    response_frame(
        id,
        &GroupBogusResult { bogus, killed },
        Vec::new(),
    )
}
