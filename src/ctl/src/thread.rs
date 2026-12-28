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
use std::path::PathBuf;
use std::process::ExitCode;

use nnus_core::{Aid, GroupId};
use nnus_store::StoreReader;
use nnus_thread::{
    SortOrder, ThreadSnapshot, ViewMode, WindowAnchorPos,
    render_ascii_tree, rethread, verify_thread_invariants,
};

use crate::args::{ArgCursor, next_opt, take_opt, usage_error};
use crate::server::resolve_db_path;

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
                "  dump  render a threaded DFS slice for a group"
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
    let mut group_spec: Option<String> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut anchor: Option<Aid> = None;
    let mut at = WindowAnchorPos::UnreadFirst;
    let mut before = 10usize;
    let mut after = 60usize;
    let mut sort = SortOrder::Activity;
    let mut mode = ViewMode::Threaded;
    let mut json = false;
    let mut cur = ArgCursor::new("thread dump", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl thread dump GROUP ",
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
                db_path = Some(take_opt!(cur.path("--db"), err));
            }
            "--anchor" => {
                let n: i64 = take_opt!(cur.parse("--anchor"), err);
                if n <= 0 {
                    return usage_error(
                        err,
                        format!("thread dump: invalid anchor '{n}'"),
                    );
                }
                anchor = Some(Aid::new(n));
            }
            "--at" => {
                let v = take_opt!(cur.value("--at"), err);
                at = match v {
                    "first" => WindowAnchorPos::First,
                    "last" => WindowAnchorPos::Last,
                    "unread-first" | "first-unread" => {
                        WindowAnchorPos::UnreadFirst
                    }
                    other => {
                        return usage_error(
                            err,
                            format!(
                                "thread dump: invalid --at '{other}'"
                            ),
                        );
                    }
                };
            }
            "--before" => {
                before = take_opt!(cur.parse("--before"), err);
            }
            "--after" => {
                after = take_opt!(cur.parse("--after"), err);
            }
            "--sort" => {
                let v = take_opt!(cur.value("--sort"), err);
                sort = match v {
                    "activity" => SortOrder::Activity,
                    "date" => SortOrder::Date,
                    "artnum" | "num" => SortOrder::Artnum,
                    other => {
                        return usage_error(
                            err,
                            format!(
                                "thread dump: bad --sort '{other}'"
                            ),
                        );
                    }
                };
            }
            "--mode" => {
                let v = take_opt!(cur.value("--mode"), err);
                mode = match v {
                    "threaded" => ViewMode::Threaded,
                    "flat" => ViewMode::Flat,
                    other => {
                        return usage_error(
                            err,
                            format!(
                                "thread dump: bad --mode '{other}'"
                            ),
                        );
                    }
                };
            }
            other
                if !other.starts_with('-')
                    && group_spec.is_none() =>
            {
                group_spec = Some(other.to_owned());
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let Some(spec) = group_spec else {
        let _ = writeln!(err, "thread dump: GROUP is required");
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

    let group_id = match reader.resolve_group(&spec) {
        Ok(Some(gid)) => gid,
        Ok(None) => {
            let _ = writeln!(
                err,
                "thread dump: group '{spec}' not found"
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
        &reader, group_id, 1, mode, sort, &empty,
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
    let mut group_spec: Option<String> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("fsck", args);

    loop {
        match next_opt!(cur, err) {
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
                group_spec = Some(
                    take_opt!(cur.value("--group"), err).to_owned(),
                );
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
            let _ = writeln!(err, "fsck: {e}");
            return ExitCode::FAILURE;
        }
    };

    if do_rethread {
        let group_id: Option<GroupId> =
            if let Some(ref spec) = group_spec {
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
                            "fsck: group '{spec}' not found"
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

        let writer =
            match crate::lock::open_writer(db_path.as_deref(), &db) {
                Ok(w) => w,
                Err(e) => {
                    let _ = writeln!(err, "fsck: {e}");
                    return ExitCode::FAILURE;
                }
            };
        let report = match rethread(&writer, group_id) {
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
                    "sparse={} (endpoints={}) orphans_deleted={} ",
                    "cycles_broken={} subject_fallbacks={} ",
                    "i1={} i2={} i3={}"
                ),
                inv.ok,
                report.replayed_messages,
                report.rows_updated,
                inv.sparse,
                report.endpoint_sparse,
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
    let inv = match verify_thread_invariants(&reader) {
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
                "fsck ok={} real={} sparse={} cycles_broken={} ",
                "subject_fallbacks={} i1={} i2={} i3={}"
            ),
            inv.ok,
            inv.real_messages,
            inv.sparse,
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
