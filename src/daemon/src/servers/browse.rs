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

//! `server.open`, `server.close`, `server.browse`, and background
//! active-list refresh jobs.

use std::sync::Arc;

use nnus_core::{
    RefreshPolicy, ServerConfig, ServerId, ServerKind, now_unix_secs,
};
use nnus_proto::{
    BROWSE_COLS, BrowseRowWire, RawFrame, RpcErrorCode,
    ServerBrowseParams, ServerBrowseResult, ServerCloseParams,
    ServerCloseResult, ServerOpenParams, ServerOpenResult,
    SyncProgressEvent,
};
use nnus_store::{
    SERVER_STATE_DISABLED, SERVER_STATE_ERROR, SERVER_STATE_OK,
    ServerRow,
};
use nnus_sync::{
    BackendServerRef, ResolvedNntpServer, ServerBackend,
    sync_nntp_active_list,
};
use serde_json::{Value, json};
use tracing::warn;

use super::{
    MAX_BROWSE_LIMIT, parse_caps_value, parse_tls_mode,
    resolve_server_row, run_writer, sanitize_foreign_name,
};
use crate::errors::{
    error_frame, map_store_err, map_sync_err_code, response_frame,
};
use crate::jobs::ServerJobKind;
use crate::state::DaemonState;

fn submit_server_open_job(
    state: Arc<DaemonState>,
    row: ServerRow,
    backend: Arc<dyn ServerBackend>,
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
            let sref = BackendServerRef {
                server_name: &row.name,
                stored_config_json: Some(&row.config),
            };
            match backend.probe_server(sref).await {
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
                    if row.kind == "imap" {
                        state.notify_config_reload();
                    }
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
    let backend = state.backends.get_by_kind_str(&row.kind).cloned();
    if resolved_override.is_none() && row.kind == "nntp" {
        let _ = state
            .nntp()
            .resolve_nntp_server(&row.name, Some(&row.config))
            .map_err(|e| (map_sync_err_code(&e), e.to_string()))?;
    }
    let sid_i64 = row.id;
    let srv_name = row.name.clone();
    let srv_cfg = row.config.clone();
    let jobs = Arc::clone(&state.jobs);
    let events = Arc::clone(&state.events);
    let job = jobs.submit_singleflight(
        sid_i64,
        ServerJobKind::ServerActive,
        None,
        events,
        move |_job| async move {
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
            let fetch_res: Result<usize, String> =
                if let Some(resolved) = resolved_override {
                    let pool = state.nntp().pool_for(&resolved);
                    sync_nntp_active_list(
                        &writer,
                        &resolved,
                        Some(&pool),
                    )
                    .await
                    .map(|rep| rep.groups_discovered)
                    .map_err(|e| e.to_string())
                } else if row.kind == "imap" {
                    match nnus_sync::resolve_imap_server(
                        state.nntp(),
                        &srv_name,
                        Some(&srv_cfg),
                    ) {
                        Ok(resolved) => {
                            let pool = resolved.pool_in(state.nntp());
                            nnus_sync::sync_imap_active_list(
                                &writer,
                                ServerId::new(sid_i64),
                                &resolved,
                                Some(&pool),
                            )
                            .await
                            .map_err(|e| e.to_string())
                        }
                        Err(e) => Err(e.to_string()),
                    }
                } else if let Some(be) = backend {
                    let sref = BackendServerRef {
                        server_name: &srv_name,
                        stored_config_json: Some(&srv_cfg),
                    };
                    match be.fetch_active_entries(sref).await {
                        Ok(entries) => {
                            let count = entries.len();
                            let w = writer.clone();
                            let now = now_unix_secs();
                            tokio::task::spawn_blocking(move || {
                                w.upsert_active_groups(
                                    ServerId::new(sid_i64),
                                    entries,
                                    now,
                                )
                            })
                            .await
                            .map_err(|e| e.to_string())?
                            .map_err(|e| e.to_string())?;
                            Ok(count)
                        }
                        Err(e) => Err(e.to_string()),
                    }
                } else {
                    Err(format!("unsupported backend '{}'", row.kind))
                };
            match fetch_res {
                Ok(discovered) => {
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

/// Handle `server.open`: clear offline/denied flags and dispatch a
/// non-blocking singleflight capability probe job for one or all
/// permanent servers.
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
        let sid = params.server_id;
        let name = params.server;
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

    if !state.is_plugged()
        && targets
            .iter()
            .all(|s| !matches!(s.kind.as_str(), "local" | "maildir"))
    {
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
        if !state.is_plugged() && row.kind != "maildir" {
            out_rows.push((row.id, "offline".to_owned()));
            last_state = "offline".to_owned();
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
        let Some(backend) =
            state.backends.get_by_kind_str(&row.kind).cloned()
        else {
            state.set_server_runtime_state(row.id, "opened", None);
            out_rows.push((row.id, "opened".to_owned()));
            last_state = "opened".to_owned();
            continue;
        };
        if row.kind == "nntp"
            && let Err(err) = state
                .nntp()
                .resolve_nntp_server(&row.name, Some(&row.config))
        {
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
        state.set_server_runtime_state(row.id, "opening", None);
        let job = submit_server_open_job(
            Arc::clone(state),
            row.clone(),
            backend,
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

/// Handle `server.close`: close, deny, or clear denials on target
/// servers, evict idle pooled sockets, and broadcast `server.state`.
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
        let sid = params.server_id;
        let name = params.server;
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
        state.notify_config_reload();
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
    state.notify_config_reload();

    response_frame(
        id,
        &ServerCloseResult {
            state: next_state.to_owned(),
            rows: out_rows,
        },
        Vec::new(),
    )
}

/// Handle `server.browse`: return paginated cached active groups
/// immediately and dispatch a singleflight `LIST ACTIVE` refresh job
/// for permanent or ephemeral foreign servers when needed.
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
            path: None,
            layout: None,
            delete_mode: None,
            body_storage: None,
            port: params.foreign_port,
            tls,
            compress: None,
            read_only: Some(true),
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
            idle: None,
            idle_mailboxes: None,
            idle_renew_secs: None,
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
        let sid = params.server_id;
        let name = params.server.clone();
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

    if matches!(row.kind.as_str(), "nntp" | "imap" | "maildir") {
        if state
            .is_server_blocked_for_kind(row.id, &row.kind, row.state)
        {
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
                let auth_ok = row.kind == "maildir"
                    || state.nntp().allows_background_auth(
                        &row.name,
                        Some(&row.config),
                    );
                if auth_ok {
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
                server_id: row.id,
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
