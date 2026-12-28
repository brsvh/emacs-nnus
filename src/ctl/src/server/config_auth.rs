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

//! `nnusctl config` and `nnusctl auth` diagnostic subcommands.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use nnus_core::{GeneralConfig, RedactedServerConfig};
use nnus_sync::AuthCheckReport;
use serde::Serialize;

use super::{build_runtime, load_runtime};
use crate::args::{ArgCursor, next_opt, take_opt, usage_error};

#[derive(Debug, Serialize)]
struct GeneralReport {
    default_overview_depth: u64,
    idle_timeout_secs: u64,
    io_timeout_secs: u64,
}

impl From<&GeneralConfig> for GeneralReport {
    fn from(g: &GeneralConfig) -> Self {
        Self {
            default_overview_depth: g.default_overview_depth,
            idle_timeout_secs: g.idle_timeout_secs,
            io_timeout_secs: g.io_timeout_secs,
        }
    }
}

#[derive(Debug, Serialize)]
struct ConfigServerEntry {
    name: String,
    kind: String,
    #[serde(flatten)]
    redacted: RedactedServerConfig,
}

#[derive(Debug, Serialize)]
struct ConfigCheckOutput {
    ok: bool,
    path: String,
    exists: bool,
    general: GeneralReport,
    servers: Vec<ConfigServerEntry>,
    warnings: Vec<String>,
}

/// Dispatch `nnusctl config check [--config FILE] [--json]`.
pub(crate) fn run_config(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") | None => {
            let _ = writeln!(
                out,
                concat!(
                    "Usage: nnusctl config check ",
                    "[--config FILE] [--json]"
                )
            );
            ExitCode::SUCCESS
        }
        Some("check") => run_config_check(&args[1..], out, err),
        Some(other) => {
            let _ =
                writeln!(err, "config: unknown subcommand '{other}'");
            ExitCode::from(2)
        }
    }
}

fn run_config_check(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut config_opt: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("config check", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl config check ",
                        "[--config FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--config" => {
                config_opt =
                    Some(take_opt!(cur.path("--config"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let (path, exists, runtime) =
        match load_runtime(config_opt.as_deref()) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(err, "config check: {e}");
                return ExitCode::FAILURE;
            }
        };

    let cfg = runtime.config();
    let servers: Vec<ConfigServerEntry> = cfg
        .servers
        .iter()
        .map(|(name, srv)| ConfigServerEntry {
            name: name.clone(),
            kind: srv.kind.as_str().to_owned(),
            redacted: srv.redacted(&cfg.general),
        })
        .collect();

    let report = ConfigCheckOutput {
        ok: true,
        path: path.display().to_string(),
        exists,
        general: GeneralReport::from(&cfg.general),
        servers,
        warnings: cfg.warnings(),
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "config check: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            "config={} exists={} servers={} warnings={}",
            report.path,
            report.exists,
            report.servers.len(),
            report.warnings.len(),
        );
        for s in &report.servers {
            if s.kind == "maildir" {
                let path_str =
                    s.redacted.path.as_deref().unwrap_or("");
                let layout_str =
                    s.redacted.layout.map_or("auto", |l| l.as_str());
                let _ = writeln!(
                    out,
                    "  {}\tkind=maildir\tpath={}\tlayout={}",
                    s.name, path_str, layout_str,
                );
            } else {
                let auth_desc = s
                    .redacted
                    .auth
                    .as_ref()
                    .map_or("none", |a| a.provider.as_str());
                let _ = writeln!(
                    out,
                    concat!(
                        "  {}\tkind={}\tendpoint={}\ttls={}\t",
                        "compress={}\tread_only={}\tauth={}"
                    ),
                    s.name,
                    s.kind,
                    s.redacted.endpoint,
                    s.redacted.tls.as_str(),
                    s.redacted.compress.as_str(),
                    s.redacted.read_only,
                    auth_desc,
                );
            }
        }
        for w in &report.warnings {
            let _ = writeln!(out, "warning: {w}");
        }
    }
    ExitCode::SUCCESS
}

#[derive(Debug, Serialize)]
struct AuthCheckOutput {
    ok: bool,
    checks: Vec<AuthCheckReport>,
}

/// Dispatch `nnusctl auth check [--server NAME] [--config FILE]`.
pub(crate) fn run_auth(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") | None => {
            let _ = writeln!(
                out,
                concat!(
                    "Usage: nnusctl auth check [--server NAME] ",
                    "[--config FILE] [--json]"
                )
            );
            ExitCode::SUCCESS
        }
        Some("check") => run_auth_check(&args[1..], out, err),
        Some(other) => {
            let _ =
                writeln!(err, "auth: unknown subcommand '{other}'");
            ExitCode::from(2)
        }
    }
}

fn run_auth_check(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut server_opt: Option<String> = None;
    let mut config_opt: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("auth check", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl auth check [--server NAME] ",
                        "[--config FILE] [--json]"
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
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let (_, _, runtime) = match load_runtime(config_opt.as_deref()) {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(err, "auth check: {e}");
            return ExitCode::FAILURE;
        }
    };

    let targets: Vec<String> = if let Some(name) = server_opt {
        vec![name]
    } else {
        runtime
            .config()
            .servers
            .iter()
            .filter(|(_, srv)| srv.auth.is_some())
            .map(|(name, _)| name.clone())
            .collect()
    };

    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "auth check: {e}");
            return ExitCode::FAILURE;
        }
    };
    let creds = runtime.credentials();
    let checks: Vec<AuthCheckReport> = rt.block_on(async {
        let mut results = Vec::with_capacity(targets.len());
        for name in &targets {
            results.push(creds.check_server(name).await);
        }
        results
    });

    let all_ok = checks.iter().all(|c| c.ok);
    let output = AuthCheckOutput { ok: all_ok, checks };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &output)
        {
            let _ = writeln!(err, "auth check: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else if output.checks.is_empty() {
        let _ = writeln!(
            out,
            "no authenticated servers configured in config.toml"
        );
    } else {
        for c in &output.checks {
            let prov = c.provider.as_deref().unwrap_or("none");
            let mode =
                c.mode.map_or("none", nnus_core::AuthMode::as_str);
            let user_str = c.username_mask.as_deref().unwrap_or("-");
            if let Some(ref e) = c.error {
                let _ = writeln!(
                    out,
                    concat!(
                        "{}\tprovider={}\tmode={}\tok=false\t",
                        "user={}\terror={}"
                    ),
                    c.server, prov, mode, user_str, e
                );
            } else {
                let _ = writeln!(
                    out,
                    concat!(
                        "{}\tprovider={}\tmode={}\tok=true\t",
                        "user={}"
                    ),
                    c.server, prov, mode, user_str
                );
            }
        }
    }

    if all_ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
