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

//! `nnusctl group` subcommands (`list`, `level`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nnus_core::XdgPaths;
use nnus_store::{
    LEVEL_SUBSCRIBED_MAX, StoreReader, StoreWriter,
    is_group_subscribed, validate_group_level,
};
use serde::Serialize;

fn resolve_db_path(
    explicit: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let paths = XdgPaths::from_env().map_err(|e| e.to_string())?;
    Ok(paths.meta_db)
}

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
}

#[derive(Serialize)]
struct GroupLevelResult {
    group_id: i64,
    previous_level: i64,
    level: i64,
    subscribed: bool,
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
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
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
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "group list: --max-level requires 1..=9"
                    );
                    return ExitCode::from(2);
                };
                match v
                    .parse::<i64>()
                    .ok()
                    .and_then(|n| validate_group_level(n).ok())
                {
                    Some(lv) => max_level = lv,
                    None => {
                        let _ = writeln!(
                            err,
                            "group list: invalid level '{v}' (1..=9)"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "group list: --db requires path"
                    );
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            other => {
                let _ = writeln!(
                    err,
                    "group list: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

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
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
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
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "group level: --server requires name"
                    );
                    return ExitCode::from(2);
                };
                server_name = Some(v.clone());
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "group level: --db requires path"
                    );
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            arg if !arg.starts_with('-') => {
                if group_spec.is_none() {
                    if arg.is_empty() {
                        let _ = writeln!(
                            err,
                            "group level: GROUP must not be empty"
                        );
                        return ExitCode::from(2);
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
                            let _ = writeln!(
                                err,
                                concat!(
                                    "group level: invalid level ",
                                    "'{}' (1..=9)"
                                ),
                                arg
                            );
                            return ExitCode::from(2);
                        }
                    }
                } else {
                    let _ = writeln!(
                        err,
                        "group level: unexpected argument '{arg}'"
                    );
                    return ExitCode::from(2);
                }
            }
            other => {
                let _ = writeln!(
                    err,
                    "group level: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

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

    let writer = match StoreWriter::open(&db) {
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
