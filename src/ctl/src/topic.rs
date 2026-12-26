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

//! `nnusctl topic` subcommands (`list`, `create`, `rename`,
//! `indent`, `move`, `delete`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nnus_core::XdgPaths;
use nnus_store::{StoreReader, StoreWriter};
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

fn print_topic_help(out: &mut impl Write) {
    let _ = writeln!(out, "Usage: nnusctl topic COMMAND [ARGS]");
    let _ = writeln!(out);
    let _ = writeln!(out, "Commands:");
    let _ = writeln!(out, "  list [--db FILE] [--json]");
    let _ = writeln!(
        out,
        concat!(
            "  create NAME [--parent TOPIC] [--pos N] ",
            "[--db FILE] [--json]"
        )
    );
    let _ =
        writeln!(out, "  rename TOPIC NEW_NAME [--db FILE] [--json]");
    let _ = writeln!(
        out,
        concat!(
            "  indent TOPIC [--parent TOPIC|--root] [--pos N] ",
            "[--db FILE] [--json]"
        )
    );
    let _ = writeln!(
        out,
        concat!(
            "  move GROUP (--topic TOPIC|--none) [--pos N] ",
            "[--server NAME] [--db FILE] [--json]"
        )
    );
    let _ = writeln!(out, "  delete TOPIC [--db FILE] [--json]");
}

#[derive(Serialize)]
struct TopicActionResult {
    ok: bool,
    topic_id: Option<i64>,
    group_id: Option<i64>,
}

/// Dispatch `nnusctl topic COMMAND [ARGS]`.
pub(crate) fn run_topic(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        None | Some("-h" | "--help") => {
            print_topic_help(out);
            ExitCode::SUCCESS
        }
        Some("list") => run_topic_list(&args[1..], out, err),
        Some("create") => run_topic_create(&args[1..], out, err),
        Some("rename") => run_topic_rename(&args[1..], out, err),
        Some("indent") => run_topic_indent(&args[1..], out, err),
        Some("move") => run_topic_move(&args[1..], out, err),
        Some("delete") => run_topic_delete(&args[1..], out, err),
        Some(other) => {
            let _ = writeln!(
                err,
                "nnusctl topic: unknown subcommand '{other}'"
            );
            ExitCode::from(2)
        }
    }
}

fn emit_action(
    res: &TopicActionResult,
    human: &str,
    json: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    if json {
        if let Err(e) = serde_json::to_writer_pretty(&mut *out, res) {
            let _ = writeln!(err, "topic: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(out, "{human}");
    }
    ExitCode::SUCCESS
}

fn run_topic_list(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    "Usage: nnusctl topic list [--db FILE] [--json]"
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "topic list: --db requires path"
                    );
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            other => {
                let _ = writeln!(
                    err,
                    "topic list: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "topic list: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "topic list: {e}");
            return ExitCode::FAILURE;
        }
    };
    let topics = match reader.topic_list() {
        Ok(t) => t,
        Err(e) => {
            let _ = writeln!(err, "topic list: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &topics)
        {
            let _ = writeln!(err, "topic list: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        for t in &topics {
            let parent = t
                .parent
                .map_or_else(|| "-".to_owned(), |p| p.to_string());
            let _ = writeln!(
                out,
                "{:>4} parent={:<4} pos={:<4} groups={} {}",
                t.id,
                parent,
                t.pos,
                t.group_ids.len(),
                t.name
            );
        }
    }
    ExitCode::SUCCESS
}

fn run_topic_create(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut name: Option<String> = None;
    let mut parent_spec: Option<String> = None;
    let mut pos: i64 = 0;
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl topic create NAME ",
                        "[--parent TOPIC] [--pos N] ",
                        "[--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--parent" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "topic create: --parent requires topic"
                    );
                    return ExitCode::from(2);
                };
                parent_spec = Some(v.clone());
            }
            "--pos" => {
                i += 1;
                let Some(v) =
                    args.get(i).and_then(|s| s.parse::<i64>().ok())
                else {
                    let _ = writeln!(
                        err,
                        "topic create: --pos requires integer"
                    );
                    return ExitCode::from(2);
                };
                pos = v;
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "topic create: --db requires path"
                    );
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            arg if !arg.starts_with('-') && name.is_none() => {
                if arg.trim().is_empty() {
                    let _ = writeln!(
                        err,
                        "topic create: NAME must not be empty"
                    );
                    return ExitCode::from(2);
                }
                name = Some(arg.to_owned());
            }
            other => {
                let _ = writeln!(
                    err,
                    "topic create: unknown argument '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(name) = name else {
        let _ = writeln!(err, "topic create: NAME is required");
        return ExitCode::from(2);
    };
    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "topic create: {e}");
            return ExitCode::FAILURE;
        }
    };

    let parent_id = if let Some(ref pspec) = parent_spec {
        let r = match StoreReader::open(&db) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "topic create: {e}");
                return ExitCode::FAILURE;
            }
        };
        match r.resolve_topic(pspec) {
            Ok(Some(id)) => Some(id),
            Ok(None) => {
                let _ = writeln!(
                    err,
                    "topic create: parent topic '{pspec}' not found"
                );
                return ExitCode::FAILURE;
            }
            Err(e) => {
                let _ = writeln!(err, "topic create: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };

    let writer = match StoreWriter::open(&db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "topic create: {e}");
            return ExitCode::FAILURE;
        }
    };
    let id = match writer.topic_create(&name, parent_id, pos) {
        Ok(id) => id,
        Err(e) => {
            let _ = writeln!(err, "topic create: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = writer.shutdown() {
        let _ = writeln!(err, "topic create: {e}");
        return ExitCode::FAILURE;
    }

    emit_action(
        &TopicActionResult {
            ok: true,
            topic_id: Some(id),
            group_id: None,
        },
        &format!("topic={id} name={name}"),
        json,
        out,
        err,
    )
}

fn run_topic_rename(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut topic_spec: Option<String> = None;
    let mut new_name: Option<String> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl topic rename TOPIC NEW_NAME ",
                        "[--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "topic rename: --db requires path"
                    );
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            arg if !arg.starts_with('-') => {
                if topic_spec.is_none() {
                    topic_spec = Some(arg.to_owned());
                } else if new_name.is_none() {
                    new_name = Some(arg.to_owned());
                } else {
                    let _ = writeln!(
                        err,
                        "topic rename: unexpected argument '{arg}'"
                    );
                    return ExitCode::from(2);
                }
            }
            other => {
                let _ = writeln!(
                    err,
                    "topic rename: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let (Some(spec), Some(name)) = (topic_spec, new_name) else {
        let _ = writeln!(
            err,
            "topic rename: TOPIC and NEW_NAME are required"
        );
        return ExitCode::from(2);
    };
    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "topic rename: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "topic rename: {e}");
            return ExitCode::FAILURE;
        }
    };
    let tid = match reader.resolve_topic(&spec) {
        Ok(Some(id)) => id,
        Ok(None) => {
            let _ = writeln!(err, "topic rename: '{spec}' not found");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            let _ = writeln!(err, "topic rename: {e}");
            return ExitCode::FAILURE;
        }
    };
    drop(reader);

    let writer = match StoreWriter::open(&db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "topic rename: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = writer.topic_rename(tid, &name) {
        let _ = writeln!(err, "topic rename: {e}");
        return ExitCode::FAILURE;
    }
    if let Err(e) = writer.shutdown() {
        let _ = writeln!(err, "topic rename: {e}");
        return ExitCode::FAILURE;
    }

    emit_action(
        &TopicActionResult {
            ok: true,
            topic_id: Some(tid),
            group_id: None,
        },
        &format!("topic={tid} name={name}"),
        json,
        out,
        err,
    )
}

fn run_topic_indent(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut topic_spec: Option<String> = None;
    let mut parent_spec: Option<String> = None;
    let mut make_root = false;
    let mut pos: Option<i64> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl topic indent TOPIC ",
                        "[--parent TOPIC|--root] [--pos N] ",
                        "[--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--root" => make_root = true,
            "--parent" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "topic indent: --parent requires topic"
                    );
                    return ExitCode::from(2);
                };
                parent_spec = Some(v.clone());
            }
            "--pos" => {
                i += 1;
                let Some(v) =
                    args.get(i).and_then(|s| s.parse::<i64>().ok())
                else {
                    let _ = writeln!(
                        err,
                        "topic indent: --pos requires integer"
                    );
                    return ExitCode::from(2);
                };
                pos = Some(v);
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "topic indent: --db requires path"
                    );
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            arg if !arg.starts_with('-') && topic_spec.is_none() => {
                topic_spec = Some(arg.to_owned());
            }
            other => {
                let _ = writeln!(
                    err,
                    "topic indent: unknown argument '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(spec) = topic_spec else {
        let _ = writeln!(err, "topic indent: TOPIC is required");
        return ExitCode::from(2);
    };
    if make_root && parent_spec.is_some() {
        let _ = writeln!(
            err,
            "topic indent: --root and --parent are mutually exclusive"
        );
        return ExitCode::from(2);
    }

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "topic indent: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "topic indent: {e}");
            return ExitCode::FAILURE;
        }
    };
    let tid = match reader.resolve_topic(&spec) {
        Ok(Some(id)) => id,
        Ok(None) => {
            let _ = writeln!(err, "topic indent: '{spec}' not found");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            let _ = writeln!(err, "topic indent: {e}");
            return ExitCode::FAILURE;
        }
    };
    let parent_id = if let Some(ref pspec) = parent_spec {
        match reader.resolve_topic(pspec) {
            Ok(Some(id)) => Some(id),
            Ok(None) => {
                let _ = writeln!(
                    err,
                    "topic indent: parent '{pspec}' not found"
                );
                return ExitCode::FAILURE;
            }
            Err(e) => {
                let _ = writeln!(err, "topic indent: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    drop(reader);

    let writer = match StoreWriter::open(&db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "topic indent: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = writer.topic_indent(tid, parent_id, pos) {
        let _ = writeln!(err, "topic indent: {e}");
        return ExitCode::FAILURE;
    }
    if let Err(e) = writer.shutdown() {
        let _ = writeln!(err, "topic indent: {e}");
        return ExitCode::FAILURE;
    }

    emit_action(
        &TopicActionResult {
            ok: true,
            topic_id: Some(tid),
            group_id: None,
        },
        &format!("topic={tid} parent={parent_id:?}"),
        json,
        out,
        err,
    )
}

fn run_topic_move(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut group_spec: Option<String> = None;
    let mut topic_spec: Option<String> = None;
    let mut clear_topic = false;
    let mut server_name: Option<String> = None;
    let mut pos: i64 = 0;
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl topic move GROUP ",
                        "(--topic TOPIC|--none) [--pos N] ",
                        "[--server NAME] [--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--none" => clear_topic = true,
            "--topic" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "topic move: --topic requires topic"
                    );
                    return ExitCode::from(2);
                };
                topic_spec = Some(v.clone());
            }
            "--server" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "topic move: --server requires name"
                    );
                    return ExitCode::from(2);
                };
                server_name = Some(v.clone());
            }
            "--pos" => {
                i += 1;
                let Some(v) =
                    args.get(i).and_then(|s| s.parse::<i64>().ok())
                else {
                    let _ = writeln!(
                        err,
                        "topic move: --pos requires integer"
                    );
                    return ExitCode::from(2);
                };
                pos = v;
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "topic move: --db requires path"
                    );
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            arg if !arg.starts_with('-') && group_spec.is_none() => {
                group_spec = Some(arg.to_owned());
            }
            other => {
                let _ = writeln!(
                    err,
                    "topic move: unknown argument '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(gspec) = group_spec else {
        let _ = writeln!(err, "topic move: GROUP is required");
        return ExitCode::from(2);
    };
    if clear_topic == topic_spec.is_some() {
        let _ = writeln!(
            err,
            "topic move: specify exactly one of --topic or --none"
        );
        return ExitCode::from(2);
    }

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "topic move: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "topic move: {e}");
            return ExitCode::FAILURE;
        }
    };
    let gid = match reader
        .resolve_group_on_server(&gspec, server_name.as_deref())
    {
        Ok(Some(id)) => id,
        Ok(None) => {
            let _ = writeln!(
                err,
                "topic move: group '{gspec}' not found"
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            let _ = writeln!(err, "topic move: {e}");
            return ExitCode::FAILURE;
        }
    };
    let tid = if let Some(ref tspec) = topic_spec {
        match reader.resolve_topic(tspec) {
            Ok(Some(id)) => Some(id),
            Ok(None) => {
                let _ = writeln!(
                    err,
                    "topic move: topic '{tspec}' not found"
                );
                return ExitCode::FAILURE;
            }
            Err(e) => {
                let _ = writeln!(err, "topic move: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    drop(reader);

    let writer = match StoreWriter::open(&db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "topic move: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = writer.topic_move_group(gid, tid, pos) {
        let _ = writeln!(err, "topic move: {e}");
        return ExitCode::FAILURE;
    }
    if let Err(e) = writer.shutdown() {
        let _ = writeln!(err, "topic move: {e}");
        return ExitCode::FAILURE;
    }

    emit_action(
        &TopicActionResult {
            ok: true,
            topic_id: tid,
            group_id: Some(gid.get()),
        },
        &format!("group={} topic={tid:?}", gid.get()),
        json,
        out,
        err,
    )
}

fn run_topic_delete(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut topic_spec: Option<String> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl topic delete TOPIC ",
                        "[--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "topic delete: --db requires path"
                    );
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            arg if !arg.starts_with('-') && topic_spec.is_none() => {
                topic_spec = Some(arg.to_owned());
            }
            other => {
                let _ = writeln!(
                    err,
                    "topic delete: unknown argument '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(spec) = topic_spec else {
        let _ = writeln!(err, "topic delete: TOPIC is required");
        return ExitCode::from(2);
    };
    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "topic delete: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "topic delete: {e}");
            return ExitCode::FAILURE;
        }
    };
    let tid = match reader.resolve_topic(&spec) {
        Ok(Some(id)) => id,
        Ok(None) => {
            let _ = writeln!(err, "topic delete: '{spec}' not found");
            return ExitCode::FAILURE;
        }
        Err(e) => {
            let _ = writeln!(err, "topic delete: {e}");
            return ExitCode::FAILURE;
        }
    };
    drop(reader);

    let writer = match StoreWriter::open(&db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "topic delete: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = writer.topic_delete(tid) {
        let _ = writeln!(err, "topic delete: {e}");
        return ExitCode::FAILURE;
    }
    if let Err(e) = writer.shutdown() {
        let _ = writeln!(err, "topic delete: {e}");
        return ExitCode::FAILURE;
    }

    emit_action(
        &TopicActionResult {
            ok: true,
            topic_id: Some(tid),
            group_id: None,
        },
        &format!("deleted topic={tid}"),
        json,
        out,
        err,
    )
}
