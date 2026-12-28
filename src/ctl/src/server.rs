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

//! `nnusctl server` subcommands and shared `config.toml` resolution.

mod config_auth;

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nnus_core::{RedactedServerConfig, ServerId, XdgPaths};
use nnus_store::{BrowseGroupPage, StoreReader};
use nnus_sync::{
    ActiveListSyncReport, NntpRuntime, ResolvedNntpServer,
    sync_nntp_active_list, test_nntp_server,
};
use serde::Serialize;

pub(crate) use self::config_auth::{run_auth, run_config};
use crate::args::{ArgCursor, next_opt, take_opt, usage_error};

const DEFAULT_NNTP_ENDPOINT: &str = "127.0.0.1:1119";
const DEFAULT_BROWSE_LIMIT: usize = 50;

/// Resolve the `config.toml` path from an explicit CLI override or
/// XDG defaults.
pub(crate) fn resolve_config_path(
    explicit: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
    Ok(xdg.config_file)
}

/// Resolve the `meta.sqlite` path from an explicit CLI override or
/// XDG defaults.
pub(crate) fn resolve_db_path(
    explicit: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
    Ok(xdg.meta_db)
}

/// Load `config.toml` into an [`NntpRuntime`] and report its path
/// and whether the file existed on disk.
pub(crate) fn load_runtime(
    explicit_config: Option<&Path>,
) -> Result<(PathBuf, bool, NntpRuntime), String> {
    let path = resolve_config_path(explicit_config)?;
    let exists = path.is_file();
    if explicit_config.is_some() && !exists {
        return Err(format!(
            "config file not found: {}",
            path.display()
        ));
    }
    let rt = NntpRuntime::load_from_path(&path)
        .map_err(|e| e.to_string())?;
    Ok((path, exists, rt))
}

/// Resolve an NNTP server target for CLI subcommands.
///
/// Precedence: explicit `--endpoint`, then `config.toml` server
/// entry, then SQLite `server.config` row, and finally the default
/// local endpoint when targeting `"local-nntp"`.
pub(crate) fn resolve_nntp_for_cli(
    explicit_config: Option<&Path>,
    db: &Path,
    server_name: &str,
    endpoint_opt: Option<&str>,
) -> Result<ResolvedNntpServer, String> {
    if let Some(ep) = endpoint_opt {
        return ResolvedNntpServer::from_plain_endpoint(
            server_name,
            ep,
        )
        .map_err(|e| e.to_string());
    }

    let (_, _, runtime) = load_runtime(explicit_config)?;
    if runtime.config().server(server_name).is_some() {
        return runtime
            .resolve_nntp_server(server_name, None)
            .map_err(|e| e.to_string());
    }

    if db.is_file()
        && let Ok(reader) = StoreReader::open(db)
        && let Ok(Some((_, db_cfg))) =
            reader.server_config(server_name)
    {
        return runtime
            .resolve_nntp_server(server_name, Some(&db_cfg))
            .map_err(|e| e.to_string());
    }

    if server_name == "local-nntp" {
        return ResolvedNntpServer::from_plain_endpoint(
            server_name,
            DEFAULT_NNTP_ENDPOINT,
        )
        .map_err(|e| e.to_string());
    }

    Err(format!(
        concat!(
            "server '{srv}' not found in config.toml or store; ",
            "configure it or pass --endpoint"
        ),
        srv = server_name
    ))
}

/// Build a single-threaded Tokio runtime for synchronous CLI
/// subcommands that issue read-only NNTP probes.
pub(super) fn build_runtime()
-> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start tokio runtime: {e}"))
}

/// Dispatch `nnusctl server list|test|browse [OPTIONS]`.
pub(crate) fn run_server(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") | None => {
            let _ = writeln!(
                out,
                concat!(
                    "Usage:\n",
                    "  nnusctl server list [--db FILE] ",
                    "[--config FILE] [--json]\n",
                    "  nnusctl server test (--server NAME | NAME) ",
                    "[--config FILE] [--db FILE] ",
                    "[--endpoint HOST:PORT] [--json]\n",
                    "  nnusctl server browse (--server NAME | NAME) ",
                    "[--pattern PAT] [--offset N] [--limit N] ",
                    "[--refresh] [--config FILE] [--db FILE] ",
                    "[--endpoint HOST:PORT] [--json]"
                )
            );
            ExitCode::SUCCESS
        }
        Some("list") => run_server_list(&args[1..], out, err),
        Some("test") => run_server_test(&args[1..], out, err),
        Some("browse") => run_server_browse(&args[1..], out, err),
        Some(other) => {
            let _ =
                writeln!(err, "server: unknown subcommand '{other}'");
            ExitCode::from(2)
        }
    }
}

#[derive(Debug, Serialize)]
struct ServerListItem {
    name: String,
    kind: String,
    in_config: bool,
    in_db: bool,
    id: Option<i64>,
    endpoint: Option<String>,
    tls: Option<String>,
    compress: Option<String>,
    read_only: Option<bool>,
    auth_provider: Option<String>,
    group_count: i64,
    subscribed_count: i64,
}

fn run_server_list(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut db_opt: Option<PathBuf> = None;
    let mut config_opt: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("server list", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl server list [--db FILE] ",
                        "[--config FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--db" => {
                db_opt = Some(take_opt!(cur.path("--db"), err));
            }
            "--config" => {
                config_opt =
                    Some(take_opt!(cur.path("--config"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let (_, _, runtime) = match load_runtime(config_opt.as_deref()) {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(err, "server list: {e}");
            return ExitCode::FAILURE;
        }
    };
    let db = match resolve_db_path(db_opt.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "server list: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut merged: BTreeMap<String, ServerListItem> =
        BTreeMap::new();
    let cfg = runtime.config();
    for (name, srv) in &cfg.servers {
        let red = srv.redacted(&cfg.general);
        merged.insert(
            name.clone(),
            ServerListItem {
                name: name.clone(),
                kind: srv.kind.as_str().to_owned(),
                in_config: true,
                in_db: false,
                id: None,
                endpoint: Some(red.endpoint),
                tls: Some(red.tls.as_str().to_owned()),
                compress: Some(red.compress.as_str().to_owned()),
                read_only: Some(red.read_only),
                auth_provider: red.auth.map(|a| a.provider),
                group_count: 0,
                subscribed_count: 0,
            },
        );
    }

    if db.is_file() {
        let reader = match StoreReader::open(&db) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "server list: {e}");
                return ExitCode::FAILURE;
            }
        };
        let rows = match reader.server_list() {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "server list: {e}");
                return ExitCode::FAILURE;
            }
        };
        for row in rows {
            let entry =
                merged.entry(row.name.clone()).or_insert_with(|| {
                    let parsed = serde_json::from_str::<
                        RedactedServerConfig,
                    >(&row.config)
                    .ok();
                    let legacy_ep = serde_json::from_str::<
                        serde_json::Value,
                    >(&row.config)
                    .ok()
                    .and_then(|v| {
                        v.get("endpoint")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    });
                    ServerListItem {
                        name: row.name.clone(),
                        kind: row.kind.clone(),
                        in_config: false,
                        in_db: true,
                        id: Some(row.id),
                        endpoint: parsed
                            .as_ref()
                            .map(|p| p.endpoint.clone())
                            .or(legacy_ep),
                        tls: parsed
                            .as_ref()
                            .map(|p| p.tls.as_str().to_owned()),
                        compress: parsed
                            .as_ref()
                            .map(|p| p.compress.as_str().to_owned()),
                        read_only: parsed
                            .as_ref()
                            .map(|p| p.read_only),
                        auth_provider: parsed
                            .and_then(|p| p.auth.map(|a| a.provider)),
                        group_count: row.group_count,
                        subscribed_count: row.subscribed_count,
                    }
                });
            entry.in_db = true;
            entry.id = Some(row.id);
            entry.group_count = row.group_count;
            entry.subscribed_count = row.subscribed_count;
        }
    }

    let servers: Vec<ServerListItem> = merged.into_values().collect();
    if json {
        let payload = serde_json::json!({ "servers": servers });
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &payload)
        {
            let _ = writeln!(err, "server list: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        for s in &servers {
            let ep = s.endpoint.as_deref().unwrap_or("-");
            let tls = s.tls.as_deref().unwrap_or("-");
            let auth = s.auth_provider.as_deref().unwrap_or("none");
            let _ = writeln!(
                out,
                concat!(
                    "{}\tkind={}\tendpoint={}\ttls={}\tauth={}\t",
                    "groups={}\tsubscribed={}"
                ),
                s.name,
                s.kind,
                ep,
                tls,
                auth,
                s.group_count,
                s.subscribed_count
            );
        }
    }
    ExitCode::SUCCESS
}

fn run_server_test(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut server_opt: Option<String> = None;
    let mut config_opt: Option<PathBuf> = None;
    let mut db_opt: Option<PathBuf> = None;
    let mut endpoint_opt: Option<String> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("server test", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl server test ",
                        "(--server NAME | NAME) [--config FILE] ",
                        "[--db FILE] [--endpoint HOST:PORT] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--server" => {
                server_opt = Some(
                    take_opt!(cur.non_empty("--server"), err)
                        .to_owned(),
                );
            }
            "--config" => {
                config_opt =
                    Some(take_opt!(cur.path("--config"), err));
            }
            "--db" => {
                db_opt = Some(take_opt!(cur.path("--db"), err));
            }
            "--endpoint" => {
                endpoint_opt = Some(
                    take_opt!(cur.non_empty("--endpoint"), err)
                        .to_owned(),
                );
            }
            other
                if !other.starts_with('-')
                    && server_opt.is_none() =>
            {
                server_opt = Some(other.to_owned());
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let Some(server_name) = server_opt else {
        let _ = writeln!(err, "server test: --server NAME required");
        return ExitCode::from(2);
    };
    let db = match resolve_db_path(db_opt.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "server test: {e}");
            return ExitCode::FAILURE;
        }
    };
    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "server test: {e}");
            return ExitCode::FAILURE;
        }
    };

    let is_imap = endpoint_opt.is_none()
        && load_runtime(config_opt.as_deref()).ok().is_some_and(
            |(_, _, r)| {
                r.config().servers.get(&server_name).is_some_and(
                    |s| s.kind == nnus_core::ServerKind::Imap,
                )
            },
        );

    let report = if is_imap {
        let (_, _, runtime) =
            match load_runtime(config_opt.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    let _ = writeln!(err, "server test: {e}");
                    return ExitCode::FAILURE;
                }
            };
        let resolved_imap = match nnus_sync::resolve_imap_server(
            &runtime,
            &server_name,
            None,
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "server test: {e}");
                return ExitCode::FAILURE;
            }
        };
        match rt.block_on(nnus_sync::probe_imap_server(
            &resolved_imap,
            None,
        )) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "server test: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        let resolved = match resolve_nntp_for_cli(
            config_opt.as_deref(),
            &db,
            &server_name,
            endpoint_opt.as_deref(),
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "server test: {e}");
                return ExitCode::FAILURE;
            }
        };
        match rt.block_on(test_nntp_server(&resolved)) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "server test: {e}");
                return ExitCode::FAILURE;
            }
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "server test: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "server={} endpoint={}:{} tls={}({}) auth={} ",
                "compress={} over={} hdr={} xref={} ",
                "readonly={} elapsed={:.3}s"
            ),
            report.server,
            report.host,
            report.port,
            report.tls_mode,
            report.tls_version.as_deref().unwrap_or("plain"),
            report.authenticated,
            report.compression_active,
            report.has_over,
            report.has_hdr,
            report.has_xref,
            report.strictly_readonly,
            report.elapsed_secs,
        );
    }

    if report.strictly_readonly {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[derive(Debug, Serialize)]
struct ServerBrowseOutput {
    server: String,
    refreshed: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    discover: Option<ActiveListSyncReport>,
    page: BrowseGroupPage,
}

fn run_server_browse(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut server_opt: Option<String> = None;
    let mut config_opt: Option<PathBuf> = None;
    let mut db_opt: Option<PathBuf> = None;
    let mut endpoint_opt: Option<String> = None;
    let mut pattern: Option<String> = None;
    let mut offset = 0usize;
    let mut limit = DEFAULT_BROWSE_LIMIT;
    let mut refresh = false;
    let mut json = false;
    let mut cur = ArgCursor::new("server browse", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl server browse ",
                        "(--server NAME | NAME) [--pattern PAT] ",
                        "[--offset N] [--limit N] [--refresh] ",
                        "[--config FILE] [--db FILE] ",
                        "[--endpoint HOST:PORT] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--refresh" => refresh = true,
            "--server" => {
                server_opt = Some(
                    take_opt!(cur.non_empty("--server"), err)
                        .to_owned(),
                );
            }
            "--config" => {
                config_opt =
                    Some(take_opt!(cur.path("--config"), err));
            }
            "--db" => {
                db_opt = Some(take_opt!(cur.path("--db"), err));
            }
            "--endpoint" => {
                endpoint_opt = Some(
                    take_opt!(cur.non_empty("--endpoint"), err)
                        .to_owned(),
                );
            }
            "--pattern" => {
                pattern = Some(
                    take_opt!(cur.value("--pattern"), err).to_owned(),
                );
            }
            "--offset" => {
                offset = take_opt!(cur.parse("--offset"), err);
            }
            "--limit" => {
                limit = take_opt!(
                    cur.parse_positive_usize("--limit"),
                    err
                );
            }
            other
                if !other.starts_with('-')
                    && server_opt.is_none() =>
            {
                server_opt = Some(other.to_owned());
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let Some(server_name) = server_opt else {
        let _ =
            writeln!(err, "server browse: --server NAME is required");
        return ExitCode::from(2);
    };
    let db = match resolve_db_path(db_opt.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "server browse: {e}");
            return ExitCode::FAILURE;
        }
    };

    let cached_sid_and_count: Option<(ServerId, i64)> =
        if db.is_file() {
            StoreReader::open(&db).ok().and_then(|r| {
                r.server_list().ok().and_then(|rows| {
                    rows.into_iter()
                        .find(|s| s.name == server_name)
                        .map(|s| (ServerId::new(s.id), s.group_count))
                })
            })
        } else {
            None
        };

    let need_refresh = refresh
        || cached_sid_and_count.is_none_or(|(_, cnt)| cnt == 0);

    let is_imap_browse = endpoint_opt.is_none()
        && load_runtime(config_opt.as_deref()).ok().is_some_and(
            |(_, _, r)| {
                r.config().servers.get(&server_name).is_some_and(
                    |s| s.kind == nnus_core::ServerKind::Imap,
                )
            },
        );

    let mut refreshed_imap = false;
    let discover = if need_refresh && is_imap_browse {
        let (_, _, runtime) =
            match load_runtime(config_opt.as_deref()) {
                Ok(v) => v,
                Err(e) => {
                    let _ = writeln!(err, "server browse: {e}");
                    return ExitCode::FAILURE;
                }
            };
        let resolved_imap = match nnus_sync::resolve_imap_server(
            &runtime,
            &server_name,
            None,
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "server browse: {e}");
                return ExitCode::FAILURE;
            }
        };
        let rt = match build_runtime() {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "server browse: {e}");
                return ExitCode::FAILURE;
            }
        };
        let writer =
            match crate::lock::open_writer(db_opt.as_deref(), &db) {
                Ok(w) => w,
                Err(e) => {
                    let _ = writeln!(err, "server browse: {e}");
                    return ExitCode::FAILURE;
                }
            };
        let sid = match writer.upsert_server_config(
            "imap",
            &server_name,
            &resolved_imap.redacted_config_json,
        ) {
            Ok(s) => s,
            Err(e) => {
                let _ = writer.shutdown();
                let _ = writeln!(err, "server browse: {e}");
                return ExitCode::FAILURE;
            }
        };
        let res = rt.block_on(nnus_sync::sync_imap_active_list(
            &writer,
            sid,
            &resolved_imap,
            None,
        ));
        let _ = writer.shutdown();
        match res {
            Ok(_) => {
                refreshed_imap = true;
                None
            }
            Err(e) => {
                let _ = writeln!(err, "server browse: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else if need_refresh {
        let resolved = match resolve_nntp_for_cli(
            config_opt.as_deref(),
            &db,
            &server_name,
            endpoint_opt.as_deref(),
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "server browse: {e}");
                return ExitCode::FAILURE;
            }
        };
        let rt = match build_runtime() {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "server browse: {e}");
                return ExitCode::FAILURE;
            }
        };
        let writer =
            match crate::lock::open_writer(db_opt.as_deref(), &db) {
                Ok(w) => w,
                Err(e) => {
                    let _ = writeln!(err, "server browse: {e}");
                    return ExitCode::FAILURE;
                }
            };
        let res = rt.block_on(sync_nntp_active_list(
            &writer, &resolved, None,
        ));
        let _ = writer.shutdown();
        match res {
            Ok(rep) => Some(rep),
            Err(e) => {
                let _ = writeln!(err, "server browse: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "server browse: {e}");
            return ExitCode::FAILURE;
        }
    };
    let sid = match reader.server_config(&server_name) {
        Ok(Some((id, _))) => id,
        Ok(None) => {
            let _ = writeln!(
                err,
                "server browse: server '{server_name}' not in store"
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            let _ = writeln!(err, "server browse: {e}");
            return ExitCode::FAILURE;
        }
    };
    let page = match reader.group_browse_page(
        sid,
        pattern.as_deref(),
        offset,
        limit,
    ) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "server browse: {e}");
            return ExitCode::FAILURE;
        }
    };

    let output = ServerBrowseOutput {
        server: server_name,
        refreshed: discover.is_some() || refreshed_imap,
        discover,
        page,
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &output)
        {
            let _ = writeln!(err, "server browse: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            "server={} total={} offset={} showing={}",
            output.server,
            output.page.total,
            output.page.offset,
            output.page.rows.len()
        );
        for row in &output.page.rows {
            let st = row.active_status.as_deref().unwrap_or("?");
            let desc = row.description.as_deref().unwrap_or("");
            let _ = writeln!(
                out,
                "{}\tL{}\t{}\t{}\t{}",
                row.name, row.level, st, row.estimated_count, desc
            );
        }
    }

    if output.discover.as_ref().is_none_or(|d| d.strictly_readonly) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
