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

//! `nnusctl group` subcommands (`list`, `level`, `describe`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use nnus_nntp::VerbAudit;
use nnus_store::{
    GroupDescription, LEVEL_SUBSCRIBED_MAX, StoreReader,
    is_group_subscribed, validate_group_level,
};
use serde::Serialize;

use crate::args::{ArgCursor, next_opt, take_opt, usage_error};
use crate::server::resolve_db_path;

fn print_group_help(out: &mut impl Write) {
    let _ = writeln!(out, "Usage: nnusctl group COMMAND [ARGS]");
    let _ = writeln!(out);
    let _ = writeln!(out, "Commands:");
    let _ = writeln!(
        out,
        concat!(
            "  list [--max-level N] [--no-counts] [--db FILE] ",
            "[--json]"
        )
    );
    let _ = writeln!(
        out,
        concat!(
            "  level GROUP LEVEL [--server NAME] [--db FILE] ",
            "[--json]"
        )
    );
    let _ = writeln!(
        out,
        concat!(
            "  describe [--server NAME] [--group GROUP] ",
            "[--endpoint HOST:PORT] [--refresh] [--db FILE] [--json]"
        )
    );
}

#[derive(Serialize)]
struct GroupLevelResult {
    group_id: i64,
    previous_level: i64,
    level: i64,
    subscribed: bool,
}

#[derive(Serialize)]
struct GroupDescribeOutput {
    from_cache: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fetched_rows: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated: Option<usize>,
    elapsed_ms: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    strictly_readonly: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    audit: Option<VerbAudit>,
    groups: Vec<GroupDescription>,
}

/// Dispatch `nnusctl group COMMAND [ARGS]`.
pub(crate) fn run_group(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        None | Some("-h" | "--help") => {
            print_group_help(out);
            ExitCode::SUCCESS
        }
        Some("list") => run_group_list(&args[1..], out, err),
        Some("level") => run_group_level(&args[1..], out, err),
        Some("describe") => run_group_describe(&args[1..], out, err),
        Some(other) => {
            let _ = writeln!(
                err,
                "nnusctl group: unknown subcommand '{other}'"
            );
            ExitCode::from(2)
        }
    }
}

fn run_group_list(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut max_level = LEVEL_SUBSCRIBED_MAX;
    let mut with_counts = true;
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("group list", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl group list [--max-level N] ",
                        "[--with-counts|--no-counts] ",
                        "[--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--with-counts" => with_counts = true,
            "--no-counts" => with_counts = false,
            "--max-level" => {
                let n: i64 = take_opt!(cur.parse("--max-level"), err);
                match validate_group_level(n) {
                    Ok(lv) => max_level = lv,
                    Err(_) => {
                        return usage_error(
                            err,
                            format!(
                                "group list: bad level '{n}' (1..=9)"
                            ),
                        );
                    }
                }
            }
            "--db" => {
                db_path = Some(take_opt!(cur.path("--db"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "group list: {e}");
            return ExitCode::FAILURE;
        }
    };

    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "group list: {e}");
            return ExitCode::FAILURE;
        }
    };

    let groups = match reader.group_list(max_level, with_counts) {
        Ok(g) => g,
        Err(e) => {
            let _ = writeln!(err, "group list: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &groups)
        {
            let _ = writeln!(err, "group list: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        for g in &groups {
            let status = g.active_status.as_deref().unwrap_or("-");
            let _ = writeln!(
                out,
                "{:>4} L{} [{}] unread={:<6} ticked={:<5} {}:{}",
                g.id,
                g.level,
                status,
                g.unread,
                g.ticked,
                g.server_name,
                g.name
            );
        }
    }
    ExitCode::SUCCESS
}

fn run_group_level(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut group_spec: Option<String> = None;
    let mut level_spec: Option<i64> = None;
    let mut server_name: Option<String> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("group level", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl group level GROUP LEVEL ",
                        "[--server NAME] [--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--server" => {
                server_name = Some(
                    take_opt!(cur.non_empty("--server"), err)
                        .to_owned(),
                );
            }
            "--db" => {
                db_path = Some(take_opt!(cur.path("--db"), err));
            }
            arg if !arg.starts_with('-') => {
                if group_spec.is_none() {
                    if arg.is_empty() {
                        return usage_error(
                            err,
                            "group level: GROUP must not be empty",
                        );
                    }
                    group_spec = Some(arg.to_owned());
                } else if level_spec.is_none() {
                    match arg
                        .parse::<i64>()
                        .ok()
                        .and_then(|n| validate_group_level(n).ok())
                    {
                        Some(lv) => level_spec = Some(lv),
                        None => {
                            return usage_error(
                                err,
                                format!(
                                    concat!(
                                        "group level: invalid level ",
                                        "'{arg}' (1..=9)"
                                    ),
                                    arg = arg
                                ),
                            );
                        }
                    }
                } else {
                    return usage_error(
                        err,
                        format!(
                            "group level: unexpected argument '{arg}'"
                        ),
                    );
                }
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let (Some(spec), Some(level)) = (group_spec, level_spec) else {
        let _ = writeln!(
            err,
            "group level: GROUP and LEVEL (1..=9) are required"
        );
        return ExitCode::from(2);
    };

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "group level: {e}");
            return ExitCode::FAILURE;
        }
    };

    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "group level: {e}");
            return ExitCode::FAILURE;
        }
    };
    let gid = match reader
        .resolve_group_on_server(&spec, server_name.as_deref())
    {
        Ok(Some(id)) => id,
        Ok(None) => {
            let _ = writeln!(
                err,
                "group level: group '{spec}' not found"
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            let _ = writeln!(err, "group level: {e}");
            return ExitCode::FAILURE;
        }
    };
    drop(reader);

    let writer =
        match crate::lock::open_writer(db_path.as_deref(), &db) {
            Ok(w) => w,
            Err(e) => {
                let _ = writeln!(err, "group level: {e}");
                return ExitCode::FAILURE;
            }
        };
    let prev = match writer.set_group_level(gid, level) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "group level: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = writer.shutdown() {
        let _ = writeln!(err, "group level: {e}");
        return ExitCode::FAILURE;
    }

    let res = GroupLevelResult {
        group_id: gid.get(),
        previous_level: prev,
        level,
        subscribed: is_group_subscribed(level),
    };
    if json {
        if let Err(e) = serde_json::to_writer_pretty(&mut *out, &res)
        {
            let _ = writeln!(err, "group level: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            "group={} level={} (was {}) subscribed={}",
            res.group_id,
            res.level,
            res.previous_level,
            res.subscribed
        );
    }
    ExitCode::SUCCESS
}

fn resolve_describe_target(
    reader: &StoreReader,
    config_opt: Option<&Path>,
    db: &Path,
    server_opt: Option<&str>,
    endpoint_opt: Option<&str>,
) -> Result<nnus_sync::ResolvedNntpServer, String> {
    if let Some(srv) = server_opt {
        return crate::server::resolve_nntp_for_cli(
            config_opt,
            db,
            srv,
            endpoint_opt,
        );
    }

    let servers =
        reader.servers_by_kind("nntp").map_err(|e| e.to_string())?;
    if let Some((_, name, _)) = servers.into_iter().next() {
        return crate::server::resolve_nntp_for_cli(
            config_opt,
            db,
            &name,
            endpoint_opt,
        );
    }

    if let Some(ep) = endpoint_opt {
        return nnus_sync::ResolvedNntpServer::from_plain_endpoint(
            "local-nntp",
            ep,
        )
        .map_err(|e| e.to_string());
    }
    Err(concat!(
        "no NNTP server found in store; ",
        "sync first or pass --server and --endpoint"
    )
    .to_owned())
}

fn run_group_describe(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut server_name: Option<String> = None;
    let mut group_name: Option<String> = None;
    let mut endpoint: Option<String> = None;
    let mut config_opt: Option<PathBuf> = None;
    let mut refresh = false;
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("group describe", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl group describe ",
                        "[--server NAME] [--group GROUP] ",
                        "[--endpoint HOST:PORT] [--config FILE] ",
                        "[--refresh] [--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--refresh" => refresh = true,
            "--server" => {
                server_name = Some(
                    take_opt!(cur.non_empty("--server"), err)
                        .to_owned(),
                );
            }
            "--group" => {
                group_name = Some(
                    take_opt!(cur.non_empty("--group"), err)
                        .to_owned(),
                );
            }
            "--endpoint" => {
                endpoint = Some(
                    take_opt!(cur.non_empty("--endpoint"), err)
                        .to_owned(),
                );
            }
            "--config" => {
                config_opt =
                    Some(take_opt!(cur.path("--config"), err));
            }
            "--db" => {
                db_path = Some(take_opt!(cur.path("--db"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let started = Instant::now();
    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "group describe: {e}");
            return ExitCode::FAILURE;
        }
    };

    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "group describe: {e}");
            return ExitCode::FAILURE;
        }
    };

    let cached_rows = match reader.group_descriptions(
        server_name.as_deref(),
        group_name.as_deref(),
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "group describe: {e}");
            return ExitCode::FAILURE;
        }
    };

    let has_cached =
        cached_rows.iter().any(|r| r.desc_fetched.is_some());
    let need_refresh = refresh || !has_cached;

    let output = if need_refresh {
        let resolved = match resolve_describe_target(
            &reader,
            config_opt.as_deref(),
            &db,
            server_name.as_deref(),
            endpoint.as_deref(),
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "group describe: {e}");
                return ExitCode::FAILURE;
            }
        };
        let eff_server = resolved.server_name.clone();
        drop(reader);

        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "group describe: {e}");
                return ExitCode::FAILURE;
            }
        };
        let writer =
            match crate::lock::open_writer(db_path.as_deref(), &db) {
                Ok(w) => w,
                Err(e) => {
                    let _ = writeln!(err, "group describe: {e}");
                    return ExitCode::FAILURE;
                }
            };
        let res = rt.block_on(
            nnus_sync::fetch_nntp_descriptions_configured(
                &writer,
                &resolved,
                None,
                group_name.as_deref(),
            ),
        );
        let _ = writer.shutdown();
        let report = match res {
            Ok(rep) => rep,
            Err(e) => {
                let _ = writeln!(err, "group describe: {e}");
                return ExitCode::FAILURE;
            }
        };

        let reader2 = match StoreReader::open(&db) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "group describe: {e}");
                return ExitCode::FAILURE;
            }
        };
        let rows = match reader2.group_descriptions(
            Some(&eff_server),
            group_name.as_deref(),
        ) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "group describe: {e}");
                return ExitCode::FAILURE;
            }
        };
        GroupDescribeOutput {
            from_cache: false,
            endpoint: Some(report.endpoint),
            fetched_rows: Some(report.fetched_rows),
            updated: Some(report.updated),
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            strictly_readonly: Some(report.strictly_readonly),
            audit: Some(report.audit),
            groups: rows,
        }
    } else {
        GroupDescribeOutput {
            from_cache: true,
            endpoint: None,
            fetched_rows: None,
            updated: None,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            strictly_readonly: None,
            audit: None,
            groups: cached_rows,
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &output)
        {
            let _ = writeln!(err, "group describe: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        for g in &output.groups {
            let desc = g
                .description
                .as_deref()
                .unwrap_or("(no description)");
            let _ =
                writeln!(out, "{}:{}\t{desc}", g.server_name, g.name);
        }
    }
    ExitCode::SUCCESS
}
