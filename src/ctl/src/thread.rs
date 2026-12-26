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

//! `nnusctl thread dump` and `nnusctl fsck --rethread` subcommands.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nnus_core::{Aid, GroupId, XdgPaths};
use nnus_store::{StoreReader, StoreWriter};
use nnus_thread::{
    SortOrder, ThreadSnapshot, ViewMode, WindowAnchorPos,
    render_ascii_tree, rethread, verify_thread_invariants,
};

fn resolve_db_path(
    explicit: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
    Ok(xdg.meta_db)
}

/// Dispatch `nnusctl thread <subcommand>`.
pub(crate) fn run_thread(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") | None => {
            let _ = writeln!(out, "Usage: nnusctl thread dump ...");
            let _ = writeln!(out);
            let _ = writeln!(out, "Commands:");
            let _ = writeln!(
                out,
                "  dump  render a threaded DFS slice for a folder"
            );
            ExitCode::SUCCESS
        }
        Some("dump") => run_thread_dump(&args[1..], out, err),
        Some(other) => {
            let _ = writeln!(
                err,
                "nnusctl thread: unknown subcommand '{other}'"
            );
            ExitCode::from(2)
        }
    }
}

fn run_thread_dump(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut folder_spec: Option<String> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut anchor: Option<Aid> = None;
    let mut at = WindowAnchorPos::UnreadFirst;
    let mut before = 10usize;
    let mut after = 60usize;
    let mut sort = SortOrder::Activity;
    let mut mode = ViewMode::Threaded;
    let mut json = false;
    let mut i = 0usize;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl thread dump FOLDER ",
                        "[--db FILE] [--anchor AID] ",
                        "[--at first|last|unread-first] ",
                        "[--before N] [--after M] ",
                        "[--sort activity|date|num] ",
                        "[--mode threaded|flat] [--json]"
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
                        "thread dump: --db requires a path"
                    );
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            "--anchor" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "thread dump: --anchor requires an aid"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<i64>() {
                    Ok(n) if n > 0 => anchor = Some(Aid::new(n)),
                    _ => {
                        let _ = writeln!(
                            err,
                            "thread dump: invalid anchor '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--at" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "thread dump: --at requires a position"
                    );
                    return ExitCode::from(2);
                };
                at = match v.as_str() {
                    "first" => WindowAnchorPos::First,
                    "last" => WindowAnchorPos::Last,
                    "unread-first" | "first-unread" => {
                        WindowAnchorPos::UnreadFirst
                    }
                    other => {
                        let _ = writeln!(
                            err,
                            "thread dump: invalid --at '{other}'"
                        );
                        return ExitCode::from(2);
                    }
                };
            }
            "--before" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "thread dump: --before requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<usize>() {
                    Ok(n) => before = n,
                    Err(_) => {
                        let _ = writeln!(
                            err,
                            "thread dump: invalid --before '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--after" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "thread dump: --after requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<usize>() {
                    Ok(n) => after = n,
                    Err(_) => {
                        let _ = writeln!(
                            err,
                            "thread dump: invalid --after '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--sort" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "thread dump: --sort requires a mode"
                    );
                    return ExitCode::from(2);
                };
                sort = match v.as_str() {
                    "activity" => SortOrder::Activity,
                    "date" => SortOrder::Date,
                    "artnum" | "num" => SortOrder::Artnum,
                    other => {
                        let _ = writeln!(
                            err,
                            "thread dump: invalid --sort '{other}'"
                        );
                        return ExitCode::from(2);
                    }
                };
            }
            "--mode" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "thread dump: --mode requires threaded|flat"
                    );
                    return ExitCode::from(2);
                };
                mode = match v.as_str() {
                    "threaded" => ViewMode::Threaded,
                    "flat" => ViewMode::Flat,
                    other => {
                        let _ = writeln!(
                            err,
                            "thread dump: invalid --mode '{other}'"
                        );
                        return ExitCode::from(2);
                    }
                };
            }
            other
                if !other.starts_with('-')
                    && folder_spec.is_none() =>
            {
                folder_spec = Some(other.to_owned());
            }
            other => {
                let _ = writeln!(
                    err,
                    "thread dump: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(spec) = folder_spec else {
        let _ = writeln!(err, "thread dump: FOLDER is required");
        return ExitCode::from(2);
    };

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "thread dump: {e}");
            return ExitCode::FAILURE;
        }
    };

    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "thread dump: {e}");
            return ExitCode::FAILURE;
        }
    };

    let folder_id = match reader.resolve_group(&spec) {
        Ok(Some(gid)) => gid,
        Ok(None) => {
            let _ = writeln!(
                err,
                "thread dump: folder '{spec}' not found"
            );
            return ExitCode::FAILURE;
        }
        Err(e) => {
            let _ = writeln!(err, "thread dump: {e}");
            return ExitCode::FAILURE;
        }
    };

    let empty = HashSet::new();
    let snap = match ThreadSnapshot::build(
        &reader, folder_id, 1, mode, sort, &empty,
    ) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "thread dump: {e}");
            return ExitCode::FAILURE;
        }
    };

    let slice = match snap
        .slice_window(&reader, anchor, at, None, before, after)
    {
        Ok(sl) => sl,
        Err(e) => {
            let _ = writeln!(err, "thread dump: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        let wire = slice.to_wire_json();
        if let Err(e) = serde_json::to_writer_pretty(&mut *out, &wire)
        {
            let _ = writeln!(err, "thread dump: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let rendered = render_ascii_tree(&slice);
        let _ = write!(out, "{rendered}");
    }
    ExitCode::SUCCESS
}

/// Dispatch `nnusctl fsck [--rethread] [--group ID|NAME] [--db FILE]
/// [--json]`.
pub(crate) fn run_fsck(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut do_rethread = false;
    let mut folder_spec: Option<String> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0usize;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl fsck [--rethread] ",
                        "[--group ID|NAME] [--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--rethread" => do_rethread = true,
            "--json" => json = true,
            "--group" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "fsck: --group requires an id or name"
                    );
                    return ExitCode::from(2);
                };
                folder_spec = Some(v.clone());
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ =
                        writeln!(err, "fsck: --db requires a path");
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            other => {
                let _ =
                    writeln!(err, "fsck: unknown option '{other}'");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "fsck: {e}");
            return ExitCode::FAILURE;
        }
    };

    if do_rethread {
        let folder_id: Option<GroupId> =
            if let Some(ref spec) = folder_spec {
                let reader = match StoreReader::open(&db) {
                    Ok(r) => r,
                    Err(e) => {
                        let _ = writeln!(err, "fsck: {e}");
                        return ExitCode::FAILURE;
                    }
                };
                match reader.resolve_group(spec) {
                    Ok(Some(gid)) => Some(gid),
                    Ok(None) => {
                        let _ = writeln!(
                            err,
                            "fsck: folder '{spec}' not found"
                        );
                        return ExitCode::FAILURE;
                    }
                    Err(e) => {
                        let _ = writeln!(err, "fsck: {e}");
                        return ExitCode::FAILURE;
                    }
                }
            } else {
                None
            };

        let writer = match StoreWriter::open(&db) {
            Ok(w) => w,
            Err(e) => {
                let _ = writeln!(err, "fsck: {e}");
                return ExitCode::FAILURE;
            }
        };
        let report = match rethread(&writer, folder_id) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "fsck --rethread: {e}");
                return ExitCode::FAILURE;
            }
        };
        if let Err(e) = writer.shutdown() {
            let _ = writeln!(err, "fsck --rethread: {e}");
            return ExitCode::FAILURE;
        }

        if json {
            if let Err(e) =
                serde_json::to_writer_pretty(&mut *out, &report)
            {
                let _ = writeln!(err, "fsck: {e}");
                return ExitCode::FAILURE;
            }
            let _ = writeln!(out);
        } else {
            let inv = &report.invariants;
            let _ = writeln!(
                out,
                concat!(
                    "rethread ok={} replayed={} updated={} ",
                    "phantoms={} (endpoints={}) orphans_deleted={} ",
                    "cycles_broken={} subject_fallbacks={} ",
                    "i1={} i2={} i3={}"
                ),
                inv.ok,
                report.replayed_messages,
                report.rows_updated,
                inv.phantoms,
                report.endpoint_phantoms,
                report.orphans_deleted,
                inv.cycles_broken,
                inv.subject_fallbacks,
                inv.i1_violations,
                inv.i2_violations,
                inv.i3_violations,
            );
        }
        return if report.invariants.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    // Without --rethread, run read-only invariant check.
    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "fsck: {e}");
            return ExitCode::FAILURE;
        }
    };
    let inv = match reader.with_conn(|conn| {
        verify_thread_invariants(conn).map_err(|e| {
            nnus_store::StoreError::InvalidInput(e.to_string())
        })
    }) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "fsck: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) = serde_json::to_writer_pretty(&mut *out, &inv)
        {
            let _ = writeln!(err, "fsck: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "fsck ok={} real={} phantoms={} cycles_broken={} ",
                "subject_fallbacks={} i1={} i2={} i3={}"
            ),
            inv.ok,
            inv.real_messages,
            inv.phantoms,
            inv.cycles_broken,
            inv.subject_fallbacks,
            inv.i1_violations,
            inv.i2_violations,
            inv.i3_violations,
        );
    }
    if inv.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
