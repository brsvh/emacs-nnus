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

//! Server lifecycle, foreign browse, config editing, and bogus group
//! RPC handlers for `nnusd`.

mod bogus;
mod browse;
mod manage;

use std::sync::Arc;

use nnus_core::{
    AuthMode, CompressMode, ServerId, ServerKind, TlsMode,
};
use nnus_proto::{
    RawFrame, RpcErrorCode, SERVER_COLS, ServerCompactParams,
    ServerCompactResult, ServerListResult, ServerReloadResult,
    ServerRowWire, ServerStatusParams, ServerStatusResult,
};
use nnus_store::ServerRow;
use serde_json::Value;

pub(crate) use self::bogus::handle_group_bogus;
pub(crate) use self::browse::{
    handle_server_browse, handle_server_close, handle_server_open,
    submit_server_active_job,
};
pub(crate) use self::manage::{
    handle_server_copy, handle_server_remove, handle_server_upsert,
    handle_server_yank,
};
use crate::errors::{error_frame, response_frame};
use crate::state::{DaemonState, StoreHandles};

/// Maximum number of groups returned by a single `server.browse`
/// page.
pub(super) const MAX_BROWSE_LIMIT: usize = 2_000;

/// Obtain the shared `StoreWriter` handle and run synchronous write
/// closure `f`, mapping store failures to IPC error tuples.
pub(super) fn run_writer<F, T>(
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

/// Parse an optional cached `server.caps` JSON string into a JSON
/// value, returning `None` if absent or malformed.
pub(super) fn parse_caps_value(raw: Option<&str>) -> Option<Value> {
    raw.and_then(|s| serde_json::from_str::<Value>(s).ok())
}

/// Parse a redacted `server.config` JSON string, falling back to an
/// empty JSON object on malformed input.
pub(super) fn parse_config_value(raw: &str) -> Value {
    serde_json::from_str::<Value>(raw)
        .unwrap_or_else(|_| Value::Object(serde_json::Map::new()))
}

/// Resolve a server row from SQLite by numeric `sid` or unique
/// `name`, returning `RpcErrorCode::NotFound` if absent.
pub(super) fn resolve_server_row(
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

/// Parse a server protocol kind string (defaulting to `"nntp"`).
pub(super) fn parse_server_kind(
    raw: Option<&str>,
) -> Result<ServerKind, (RpcErrorCode, String)> {
    match raw.map(str::trim).unwrap_or("nntp") {
        "" | "nntp" => Ok(ServerKind::Nntp),
        "imap" => Ok(ServerKind::Imap),
        "maildir" => Ok(ServerKind::Maildir),
        "feed" => Ok(ServerKind::Feed),
        "smtp" => Ok(ServerKind::Smtp),
        other => Err((
            RpcErrorCode::InvalidParams,
            format!("unsupported server kind '{other}'"),
        )),
    }
}

/// Parse an optional TLS mode string (`"implicit"`, `"starttls"`,
/// `"none"`).
pub(super) fn parse_tls_mode(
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

/// Parse an optional compression mode string (`"auto"`, `"off"`).
pub(super) fn parse_compress_mode(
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

/// Parse an authentication mode string (`"proactive"`,
/// `"on-demand"`).
pub(super) fn parse_auth_mode(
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

/// Sanitize an ad-hoc `host` and `port` into a valid temporary
/// foreign server name prefixed with `"foreign-"`.
pub(super) fn sanitize_foreign_name(host: &str, port: u16) -> String {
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

/// Handle `server.list`: return all persisted servers with redacted
/// transport settings, state, and group counts.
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

/// Handle `server.status`: return redacted transport config,
/// capabilities, pool counters, and refresh policy for one server.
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
    let sid = params.server_id;
    let name = params.server;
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
                server_id: row.id,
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

/// Handle `server.reload`: reload `config.toml`, synchronize server
/// rows into SQLite, reset periodic refresh timers, and emit
/// `server.state`.
pub(crate) async fn handle_server_reload(
    id: u64,
    _params_val: Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let cfg_path = state.config_file.clone();
    let state_c = Arc::clone(state);
    let res =
        tokio::task::spawn_blocking(move || {
            let _ = state_c
                .nntp()
                .reload_from_path(&cfg_path)
                .map_err(|e| {
                    (
                        RpcErrorCode::InvalidParams,
                        format!("reload failed: {e}"),
                    )
                })?;
            state_c
                .set_plugged(state_c.nntp().config().agent.plugged);
            let synced = state_c.store.with_writer_and_reader(|w, r| {
            let n = state_c.nntp().sync_servers_to_store(w).map_err(
                |e| (RpcErrorCode::InternalError, e.to_string()),
            )?;
            let feeds_cfg = state_c.nntp().config().feeds;
            if !feeds_cfg.is_empty() {
                let _ = nnus_sync::sync_declarative_feeds_to_store(
                    w, r, &feeds_cfg,
                )
                .map_err(|e| {
                    (RpcErrorCode::InternalError, e.to_string())
                })?;
            }
            Ok(n)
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

/// Handle `server.compact`: trigger a passive SQLite WAL checkpoint
/// for the daemon database on `spawn_blocking`.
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
    let sid_opt = params.server_id;
    let name_opt = params.server;
    let res = tokio::task::spawn_blocking(move || {
        let row = resolve_server_row(
            &state_c.store,
            sid_opt,
            name_opt.as_deref(),
        )?;
        let pages = run_writer(&state_c, |w| w.compact_store())?;
        Ok::<_, (RpcErrorCode, String)>(ServerCompactResult {
            server_id: row.id,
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
