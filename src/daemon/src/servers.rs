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

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nnus_core::{
    AuthConfig, AuthMode, CompressMode, GroupId, RefreshPolicy,
    ServerConfig, ServerId, ServerKind, TlsMode, now_unix_secs,
    validate_server_name,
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
    ResolvedNntpServer, probe_nntp_server, sync_nntp_active_list,
    write_config_atomic,
};
use serde_json::{Value, json};
use tracing::warn;

use crate::errors::{
    error_frame, map_store_err, map_sync_err_code, response_frame,
};
use crate::jobs::ServerJobKind;
use crate::state::{DaemonState, StoreHandles};

const MAX_BROWSE_LIMIT: usize = 2_000;

fn run_writer<F, T>(
    state: &DaemonState,
    f: F,
) -> Result<T, (RpcErrorCode, String)>
where
    F: FnOnce(
        &nnus_store::StoreWriter,
    ) -> Result<T, nnus_store::StoreError>,
{
    state.store.with_writer(f)
}

fn parse_caps_value(raw: Option<&str>) -> Option<Value> {
    raw.and_then(|s| serde_json::from_str::<Value>(s).ok())
}

fn parse_config_value(raw: &str) -> Value {
    serde_json::from_str::<Value>(raw)
        .unwrap_or_else(|_| Value::Object(serde_json::Map::new()))
}

fn resolve_server_row(
    store: &StoreHandles,
    sid: Option<i64>,
    name: Option<&str>,
) -> Result<ServerRow, (RpcErrorCode, String)> {
    store.with_reader(|reader| {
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
    state: &DaemonState,
) -> RawFrame {
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            reader.server_list().map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server.list failed: {e}"),
                )
            })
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
                        s.active_fetched,
                        s.ephemeral,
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
    state: &DaemonState,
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

    let store = state.store.clone();
    let sid = params.sid;
    let name = params.name;
    let res = tokio::task::spawn_blocking(move || {
        resolve_server_row(&store, sid, name.as_deref())
    })
    .await;

    match res {
        Ok(Ok(row)) => {
            let (st, last_error) = state
                .effective_server_state(row.id, &row.kind, row.state);
            let conns = state.nntp().active_conns(&row.name);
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
                active_fetched: row.active_fetched,
                ephemeral: row.ephemeral,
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

fn submit_server_open_job(
    state: Arc<DaemonState>,
    row: ServerRow,
    resolved: ResolvedNntpServer,
) -> u64 {
    let sid_i64 = row.id;
    let jobs = Arc::clone(&state.jobs);
    let events = Arc::clone(&state.events);
    jobs.submit_singleflight(
        sid_i64,
        ServerJobKind::ServerOpen,
        None,
        events,
        move |_job| async move {
            let sid = ServerId::new(sid_i64);
            let pool = state.nntp().pool_for(&resolved);
            match probe_nntp_server(&resolved, Some(&pool)).await {
                Ok(rep) => {
                    let caps_val = json!({
                        "implementation": rep.implementation,
                        "tls_mode": rep.tls_mode,
                        "tls_version": rep.tls_version,
                        "authenticated": rep.authenticated,
                        "compression_active": rep.compression_active,
                        "has_over": rep.has_over,
                        "has_hdr": rep.has_hdr,
                        "has_xref": rep.has_xref,
                        "has_starttls": rep.has_starttls,
                        "has_compress_deflate":
                            rep.has_compress_deflate,
                    });
                    let caps_json = caps_val.to_string();
                    let state_c = Arc::clone(&state);
                    let fresh =
                        tokio::task::spawn_blocking(move || {
                            let _ = run_writer(&state_c, |w| {
                                w.update_server_state(
                                    sid,
                                    SERVER_STATE_OK,
                                )?;
                                w.update_server_caps(sid, &caps_json)
                            });
                            state_c
                                .store
                                .with_reader(|r| {
                                    r.server_by_id(sid)
                                        .map_err(map_store_err)
                                })
                                .ok()
                                .flatten()
                        })
                        .await
                        .ok()
                        .flatten();
                    let groups = fresh
                        .as_ref()
                        .map_or(row.group_count, |r| r.group_count);
                    let active_fetched = fresh
                        .as_ref()
                        .map_or(row.active_fetched, |r| {
                            r.active_fetched
                        });
                    state.set_server_runtime_state_with_meta(
                        sid_i64,
                        "opened",
                        None,
                        Some(groups),
                        Some(caps_val),
                        active_fetched,
                    );
                    Ok(Some(groups as u64))
                }
                Err(err) => {
                    let msg = err.to_string();
                    let state_e = Arc::clone(&state);
                    let _ = tokio::task::spawn_blocking(move || {
                        run_writer(&state_e, |w| {
                            w.update_server_state(
                                sid,
                                SERVER_STATE_ERROR,
                            )
                        })
                    })
                    .await;
                    state.set_server_runtime_state(
                        sid_i64,
                        "error",
                        Some(msg.clone()),
                    );
                    Err(msg)
                }
            }
        },
    )
}

/// Submit a singleflight `LIST ACTIVE` refresh job for `row`.
pub(crate) fn submit_server_active_job(
    state: Arc<DaemonState>,
    row: ServerRow,
    resolved_override: Option<ResolvedNntpServer>,
) -> Result<u64, (RpcErrorCode, String)> {
    let resolved = match resolved_override {
        Some(r) => r,
        None => state
            .nntp()
            .resolve_nntp_server(&row.name, Some(&row.config))
            .map_err(|e| (map_sync_err_code(&e), e.to_string()))?,
    };
    let sid_i64 = row.id;
    let srv_name = row.name.clone();
    let jobs = Arc::clone(&state.jobs);
    let events = Arc::clone(&state.events);
    let job = jobs.submit_singleflight(
        sid_i64,
        ServerJobKind::ServerActive,
        None,
        events,
        move |_job| async move {
            let pool = state.nntp().pool_for(&resolved);
            state.events.emit_sync_progress(
                SyncProgressEvent {
                    server: srv_name.clone(),
                    group: "*".to_owned(),
                    phase: "active".to_owned(),
                    done: 0,
                    total: 0,
                },
                true,
            );
            let writer = state.shared_writer().await?;
            match sync_nntp_active_list(
                &writer,
                &resolved,
                Some(&pool),
            )
            .await
            {
                Ok(rep) => {
                    let discovered = rep.groups_discovered;
                    let store = state.store.clone();
                    let fresh =
                        tokio::task::spawn_blocking(move || {
                            store
                                .with_reader(|r| {
                                    r.server_by_id(ServerId::new(
                                        sid_i64,
                                    ))
                                    .map_err(map_store_err)
                                })
                                .ok()
                                .flatten()
                        })
                        .await
                        .ok()
                        .flatten();
                    let groups = fresh.as_ref().map_or(
                        i64::try_from(discovered).unwrap_or(0),
                        |r| r.group_count,
                    );
                    let caps = fresh.as_ref().and_then(|r| {
                        parse_caps_value(r.caps.as_deref())
                    });
                    let active_fetched =
                        fresh.as_ref().and_then(|r| r.active_fetched);
                    state.set_server_runtime_state_with_meta(
                        sid_i64,
                        "opened",
                        None,
                        Some(groups),
                        caps,
                        active_fetched,
                    );
                    state.events.emit_sync_progress(
                        SyncProgressEvent {
                            server: srv_name,
                            group: "*".to_owned(),
                            phase: "active".to_owned(),
                            done: discovered as u64,
                            total: discovered as u64,
                        },
                        true,
                    );
                    Ok(Some(discovered as u64))
                }
                Err(err) => {
                    let msg = err.to_string();
                    state.set_server_runtime_state(
                        sid_i64,
                        "error",
                        Some(msg.clone()),
                    );
                    Err(msg)
                }
            }
        },
    );
    Ok(job)
}

pub(crate) async fn handle_server_open(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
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

    let store = state.store.clone();
    let targets_res = if params.all {
        tokio::task::spawn_blocking(move || {
            store.with_reader(|reader| {
                let all = reader.server_list().map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("server.list failed: {e}"),
                    )
                })?;
                Ok(all
                    .into_iter()
                    .filter(|s| s.kind != "local" && !s.ephemeral)
                    .collect::<Vec<_>>())
            })
        })
        .await
    } else {
        let sid = params.sid;
        let name = params.name;
        tokio::task::spawn_blocking(move || {
            Ok(vec![resolve_server_row(
                &store,
                sid,
                name.as_deref(),
            )?])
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

    if !state.is_plugged() {
        return error_frame(
            Some(id),
            RpcErrorCode::SyncError,
            "nnus is unplugged; toggle plugged mode (J j) first"
                .to_owned(),
        );
    }

    let mut out_rows = Vec::with_capacity(targets.len());
    let mut jobs = Vec::new();
    let mut last_state = "opened".to_owned();

    for row in targets {
        if row.kind == "local" {
            state.set_server_runtime_state(row.id, "opened", None);
            out_rows.push((row.id, "opened".to_owned()));
            last_state = "opened".to_owned();
            continue;
        }
        if row.state != SERVER_STATE_OK {
            let sid = ServerId::new(row.id);
            let state_w = Arc::clone(state);
            let clear_res = tokio::task::spawn_blocking(move || {
                run_writer(&state_w, |w| {
                    w.update_server_state(sid, SERVER_STATE_OK)
                })
            })
            .await;
            if let Ok(Err((code, msg))) = clear_res
                && !params.all
            {
                return error_frame(Some(id), code, msg);
            }
        }
        if row.kind != "nntp" {
            state.set_server_runtime_state(row.id, "opened", None);
            out_rows.push((row.id, "opened".to_owned()));
            last_state = "opened".to_owned();
            continue;
        }
        let resolved = match state
            .nntp()
            .resolve_nntp_server(&row.name, Some(&row.config))
        {
            Ok(r) => r,
            Err(err) => {
                let code = map_sync_err_code(&err);
                let msg = err.to_string();
                state.set_server_runtime_state(
                    row.id,
                    "error",
                    Some(msg.clone()),
                );
                if !params.all {
                    return error_frame(Some(id), code, msg);
                }
                warn!(
                    server = %row.name,
                    error = %msg,
                    "server.open(all) failed resolving server"
                );
                last_state = "error".to_owned();
                out_rows.push((row.id, "error".to_owned()));
                continue;
            }
        };
        state.set_server_runtime_state(row.id, "opening", None);
        let job = submit_server_open_job(
            Arc::clone(state),
            row.clone(),
            resolved,
        );
        jobs.push(job);
        last_state = "opening".to_owned();
        out_rows.push((row.id, "opening".to_owned()));
    }

    response_frame(
        id,
        &ServerOpenResult {
            state: last_state,
            rows: out_rows,
            jobs,
        },
        Vec::new(),
    )
}

pub(crate) async fn handle_server_close(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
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

    let store = state.store.clone();
    let targets_res = if params.remove_denials || params.all {
        tokio::task::spawn_blocking(move || {
            store.with_reader(|reader| {
                let all = reader.server_list().map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("server.list failed: {e}"),
                    )
                })?;
                Ok(all
                    .into_iter()
                    .filter(|s| s.kind != "local")
                    .collect::<Vec<_>>())
            })
        })
        .await
    } else {
        let sid = params.sid;
        let name = params.name;
        tokio::task::spawn_blocking(move || {
            Ok(vec![resolve_server_row(
                &store,
                sid,
                name.as_deref(),
            )?])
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
        state.nntp().evict_server(&row.name);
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

    if !state.is_plugged() {
        return error_frame(
            Some(id),
            RpcErrorCode::SyncError,
            "nnus is unplugged; toggle plugged mode (J j) first"
                .to_owned(),
        );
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
    state: &Arc<DaemonState>,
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
    let mut explicit_refresh = params.refresh;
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
            active_refresh: None,
            active_ttl_secs: None,
            description_refresh: None,
            description_ttl_secs: None,
            background_auth: None,
            auto_sync_interval_secs: None,
            auto_active_interval_secs: None,
            auth: None,
        };
        let general = state.nntp().config().general;
        let fname =
            sanitize_foreign_name(host_raw, srv_cfg.effective_port());
        if let Err(err) = srv_cfg.validate(&fname, &general) {
            return error_frame(
                Some(id),
                RpcErrorCode::InvalidParams,
                err.to_string(),
            );
        }
        let mut resolved =
            match ResolvedNntpServer::from_server_config(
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
        resolved.from_config_file = false;
        let redacted = resolved.redacted_config_json.clone();
        let ephemeral_flag = params.ephemeral.unwrap_or(true);
        let state_w = Arc::clone(state);
        let fname_c = fname.clone();
        let created = tokio::task::spawn_blocking(move || {
            let sid = run_writer(&state_w, |w| {
                w.upsert_ephemeral_server(
                    "nntp",
                    &fname_c,
                    &redacted,
                    ephemeral_flag,
                )
            })?;
            state_w.store.with_reader(|reader| {
                reader
                    .server_by_id(sid)
                    .map_err(|e| {
                        (
                            RpcErrorCode::StoreError,
                            format!(
                                "foreign server load failed: {e}"
                            ),
                        )
                    })?
                    .ok_or_else(|| {
                        (
                            RpcErrorCode::StoreError,
                            "foreign server disappeared".to_owned(),
                        )
                    })
            })
        })
        .await;
        resolved_override = Some(resolved);
        match created {
            Ok(Ok(r)) => {
                if r.group_count == 0 {
                    explicit_refresh = true;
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
        let store = state.store.clone();
        let sid = params.sid;
        let name = params.name.clone();
        match tokio::task::spawn_blocking(move || {
            resolve_server_row(&store, sid, name.as_deref())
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

    let cold_empty = row.group_count == 0
        && params.offset == 0
        && params
            .pattern
            .as_deref()
            .map(str::trim)
            .is_none_or(str::is_empty);

    let mut job: Option<u64> = None;
    let mut refresh_skipped: Option<String> = None;

    if row.kind == "nntp" {
        if state.is_server_network_blocked(row.id, row.state) {
            if explicit_refresh {
                return error_frame(
                    Some(id),
                    RpcErrorCode::SyncError,
                    format!(
                        "server '{}' is offline or nnus is unplugged",
                        row.name
                    ),
                );
            }
            refresh_skipped = Some("offline".to_owned());
        } else if explicit_refresh || cold_empty {
            match submit_server_active_job(
                Arc::clone(state),
                row.clone(),
                resolved_override,
            ) {
                Ok(jid) => job = Some(jid),
                Err((code, msg)) => {
                    return error_frame(Some(id), code, msg);
                }
            }
        } else if !params.no_revalidate {
            let pol = state.nntp().effective_policies(&row.name);
            let now_secs = now_unix_secs();
            let should_revalidate = match pol.active_refresh {
                RefreshPolicy::Manual => false,
                RefreshPolicy::Always => true,
                RefreshPolicy::Ttl => match row.active_fetched {
                    None => true,
                    Some(ts) => {
                        let ttl = i64::try_from(pol.active_ttl_secs)
                            .unwrap_or(i64::MAX);
                        now_secs.saturating_sub(ts) >= ttl
                    }
                },
                _ => false,
            };
            if should_revalidate {
                if state.nntp().allows_background_auth(
                    &row.name,
                    Some(&row.config),
                ) {
                    if let Ok(jid) = submit_server_active_job(
                        Arc::clone(state),
                        row.clone(),
                        resolved_override,
                    ) {
                        job = Some(jid);
                    }
                } else {
                    refresh_skipped = Some("cold_auth".to_owned());
                }
            }
        }
    }

    let store = state.store.clone();
    let sid = ServerId::new(row.id);
    let pat = params.pattern;
    let offset = params.offset;
    let page_res = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            reader
                .group_browse_page(sid, pat.as_deref(), offset, limit)
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("server.browse query failed: {e}"),
                    )
                })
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
                discovered: 0,
                active_fetched: row.active_fetched,
                ephemeral: row.ephemeral,
                job,
                refresh_skipped,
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
    state: &Arc<DaemonState>,
) -> RawFrame {
    let cfg_path = state.config_file.clone();
    let state_c = Arc::clone(state);
    let res = tokio::task::spawn_blocking(move || {
        let _ = state_c.nntp().reload_from_path(&cfg_path).map_err(
            |e| {
                (
                    RpcErrorCode::InvalidParams,
                    format!("reload failed: {e}"),
                )
            },
        )?;
        state_c.set_plugged(state_c.nntp().config().agent.plugged);
        let synced = run_writer(&state_c, |w| {
            state_c.nntp().sync_servers_to_store(w).map_err(|e| {
                nnus_store::StoreError::InvalidInput(e.to_string())
            })
        })?;
        state_c.notify_config_reload();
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
        port: params.port,
        tls,
        compress,
        read_only: params.read_only,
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
    let sid_opt = params.sid;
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
                port: Some(resolved.connect.port),
                tls: Some(resolved.connect.tls),
                compress: Some(resolved.connect.compress),
                read_only: true,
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
    let sid_opt = params.sid;
    let name_opt = params.name;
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
                    sid: row.id,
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
                sid: row.id,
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
    state: &Arc<DaemonState>,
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
            &state_c.store,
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
    state: &Arc<DaemonState>,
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

    let store = state.store.clone();
    let sid_filter = params.sid;
    let loaded = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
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
                .filter(|g| {
                    sid_filter.is_none_or(|s| g.server_id == s)
                })
                .collect();
            let local_bogus = reader
                .bogus_subscribed_groups(
                    sid_filter.map(ServerId::new),
                )
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("bogus group query failed: {e}"),
                    )
                })?;
            Ok((servers, groups, local_bogus))
        })
    })
    .await;

    let (servers, groups, bogus) = match loaded {
        Ok(Ok(triple)) => triple,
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

    let mut jobs = Vec::new();
    let want_check =
        params.refresh || params.max_cache_age_secs.is_some();
    if want_check {
        let now_secs = now_unix_secs();
        let needed_sids: BTreeSet<i64> =
            groups.iter().map(|g| g.server_id).collect();
        for sid_i64 in needed_sids {
            let Some(srv) = srv_by_id.get(&sid_i64) else {
                continue;
            };
            if srv.kind != "nntp"
                || srv.ephemeral
                || state.is_server_network_blocked(srv.id, srv.state)
            {
                continue;
            }
            let stale = if params.refresh {
                true
            } else if let Some(max_age) = params.max_cache_age_secs {
                let limit =
                    i64::try_from(max_age).unwrap_or(i64::MAX);
                srv.active_fetched.is_none_or(|ts| {
                    now_secs.saturating_sub(ts) > limit
                })
            } else {
                false
            };
            if !stale {
                continue;
            }
            match submit_server_active_job(
                Arc::clone(state),
                srv.clone(),
                None,
            ) {
                Ok(jid) => {
                    if !jobs.contains(&jid) {
                        jobs.push(jid);
                    }
                }
                Err((code, msg)) => {
                    return error_frame(Some(id), code, msg);
                }
            }
        }
    }

    let mut killed = Vec::new();
    if jobs.is_empty() && params.kill && !bogus.is_empty() {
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
        &GroupBogusResult {
            bogus,
            killed,
            jobs,
            refresh_skipped: None,
        },
        Vec::new(),
    )
}
