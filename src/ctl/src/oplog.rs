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

//! `nnusctl oplog` subcommands (`status` and `flush`) for inspecting
//! and draining `sync_oplog` write-back queues.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use nnus_core::{GroupId, XdgPaths};
use nnus_store::{
    OplogRow, OplogState, OplogStats, StoreReader, StoreReaderPool,
    StoreWriter,
};
use nnus_sync::{NntpRuntime, drain_pending_oplog};
use serde::Serialize;

use crate::args::{ArgCursor, next_opt, take_opt, usage_error};
use crate::lock::ensure_no_active_daemon_for_default_db;
use crate::ping::execute_rpc;

#[derive(Debug, Serialize)]
struct OplogStatusOutput {
    stats: OplogStats,
    entries: Vec<OplogRow>,
}

/// Dispatch `nnusctl oplog <status|flush>`.
pub(crate) fn run(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let Some(sub) = args.first().map(String::as_str) else {
        return usage_error(
            err,
            "nnusctl oplog: missing subcommand (status|flush)",
        );
    };
    match sub {
        "-h" | "--help" => {
            print_help(out);
            ExitCode::SUCCESS
        }
        "status" => run_status(&args[1..], out, err),
        "flush" => run_flush(&args[1..], out, err),
        other => usage_error(
            err,
            format!("nnusctl oplog: unknown subcommand '{other}'"),
        ),
    }
}

fn print_help(out: &mut impl Write) {
    let _ =
        writeln!(out, "Usage: nnusctl oplog <status|flush> [OPTS]");
    let _ = writeln!(out);
    let _ = writeln!(out, "Subcommands:");
    let _ = writeln!(
        out,
        concat!(
            "  status [--db PATH] [--group GID] [--state STATE] ",
            "[--limit N] [--json]"
        )
    );
    let _ = writeln!(
        out,
        concat!(
            "  flush [--socket PATH] [--db PATH] [--config PATH] ",
            "[--group GID] [--force-offline] [--json]"
        )
    );
}

fn parse_state_filter(raw: &str) -> Result<OplogState, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "pending" => Ok(OplogState::Pending),
        "inflight" => Ok(OplogState::InFlight),
        "done" => Ok(OplogState::Done),
        "conflict" => Ok(OplogState::Conflict),
        "failed" => Ok(OplogState::Failed),
        other => Err(format!(
            concat!(
                "invalid --state '{0}'; expected pending, inflight, ",
                "done, conflict, or failed"
            ),
            other
        )),
    }
}

fn run_status(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut db: Option<PathBuf> = None;
    let mut group: Option<GroupId> = None;
    let mut state: Option<OplogState> = None;
    let mut limit: usize = 50;
    let mut json = false;
    let mut cur = ArgCursor::new("nnusctl oplog status", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                print_help(out);
                return ExitCode::SUCCESS;
            }
            "--db" => db = Some(take_opt!(cur.path("--db"), err)),
            "--group" => {
                let raw: i64 = take_opt!(cur.parse("--group"), err);
                group = Some(GroupId::new(raw));
            }
            "--state" => {
                let raw = take_opt!(cur.non_empty("--state"), err);
                match parse_state_filter(raw) {
                    Ok(st) => state = Some(st),
                    Err(msg) => return usage_error(err, msg),
                }
            }
            "--limit" => {
                limit = take_opt!(
                    cur.parse_positive_usize("--limit"),
                    err
                );
            }
            "--json" => json = true,
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let db_path = match db {
        Some(p) => p,
        None => match XdgPaths::from_env() {
            Ok(p) => p.meta_db,
            Err(e) => {
                let _ = writeln!(err, "nnusctl oplog status: {e}");
                return ExitCode::FAILURE;
            }
        },
    };
    let reader = match StoreReader::open(&db_path) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "nnusctl oplog status: {e}");
            return ExitCode::FAILURE;
        }
    };
    let stats = match reader.oplog_stats() {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "nnusctl oplog status: {e}");
            return ExitCode::FAILURE;
        }
    };
    let entries = match reader.oplog_entries(group, state, limit) {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(err, "nnusctl oplog status: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        let payload = OplogStatusOutput { stats, entries };
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &payload)
        {
            let _ = writeln!(err, "nnusctl oplog status: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "sync_oplog: pending={} inflight={} done={} ",
                "conflict={} failed={} groups={}"
            ),
            stats.pending,
            stats.inflight,
            stats.done,
            stats.conflict,
            stats.failed,
            stats.pending_groups
        );
        for row in &entries {
            let _ = writeln!(
                out,
                concat!(
                    "  #{:<6} grp={:<4} art={:<6} op={:<12} ",
                    "state={:<8} tries={} arg={}"
                ),
                row.seq,
                row.group_id.get(),
                row.artnum,
                row.op.as_str(),
                row.state.as_str(),
                row.tries,
                row.arg.as_deref().unwrap_or("-")
            );
        }
    }
    ExitCode::SUCCESS
}

fn run_flush(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut socket: Option<PathBuf> = None;
    let mut db: Option<PathBuf> = None;
    let mut config: Option<PathBuf> = None;
    let mut group: Option<GroupId> = None;
    let mut force_offline = false;
    let mut json = false;
    let mut cur = ArgCursor::new("nnusctl oplog flush", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                print_help(out);
                return ExitCode::SUCCESS;
            }
            "--socket" => {
                socket = Some(take_opt!(cur.path("--socket"), err));
            }
            "--db" => db = Some(take_opt!(cur.path("--db"), err)),
            "--config" => {
                config = Some(take_opt!(cur.path("--config"), err));
            }
            "--group" => {
                let raw: i64 = take_opt!(cur.parse("--group"), err);
                group = Some(GroupId::new(raw));
            }
            "--force-offline" => force_offline = true,
            "--json" => json = true,
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    // If `--socket` was explicitly requested (or default without
    // `--db`/`--force-offline` and daemon is reachable), flush via
    // live IPC `agent.policy {"op":"sync-flags"}`.
    if socket.is_some() || (db.is_none() && !force_offline) {
        let sock_path = match socket.clone() {
            Some(p) => Some(p),
            None => XdgPaths::from_env()
                .ok()
                .and_then(|p| p.runtime.map(|r| r.socket_file))
                .filter(|p| p.exists()),
        };
        if let Some(sp) = sock_path {
            let params = serde_json::json!({ "op": "sync-flags" });
            match execute_rpc(Some(&sp), "agent.policy", &params) {
                Ok(val) => {
                    if json {
                        let _ = serde_json::to_writer_pretty(
                            &mut *out, &val,
                        );
                        let _ = writeln!(out);
                    } else {
                        let synced = val
                            .get("synced_flags")
                            .and_then(serde_json::Value::as_u64)
                            .unwrap_or(0);
                        let _ = writeln!(
                            out,
                            concat!(
                                "flushed {} sync_oplog entries ",
                                "via nnusd"
                            ),
                            synced
                        );
                    }
                    return ExitCode::SUCCESS;
                }
                Err(ipc_err) if socket.is_some() => {
                    let _ = writeln!(
                        err,
                        "nnusctl oplog flush: {}",
                        ipc_err.message()
                    );
                    return ipc_err.exit_code();
                }
                Err(_) => {}
            }
        }
    }

    let paths = match XdgPaths::from_env() {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "nnusctl oplog flush: {e}");
            return ExitCode::FAILURE;
        }
    };
    let explicit_db = db.as_deref();
    if !force_offline
        && let Err(msg) =
            ensure_no_active_daemon_for_default_db(explicit_db)
    {
        let _ = writeln!(err, "nnusctl oplog flush: {msg}");
        return ExitCode::FAILURE;
    }
    let db_path = db.unwrap_or(paths.meta_db);
    let cfg_path = config.unwrap_or(paths.config_file);

    let runtime = match NntpRuntime::load_from_path(&cfg_path) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "nnusctl oplog flush: {e}");
            return ExitCode::FAILURE;
        }
    };
    let writer = match StoreWriter::open(&db_path) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "nnusctl oplog flush: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reader_pool = StoreReaderPool::new(&db_path, 4);
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "nnusctl oplog flush: {e}");
            return ExitCode::FAILURE;
        }
    };
    let rep = match rt.block_on(drain_pending_oplog(
        &runtime,
        &writer,
        &reader_pool,
        group,
    )) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "nnusctl oplog flush: {e}");
            return ExitCode::FAILURE;
        }
    };
    let _ = writer.shutdown();

    if json {
        if let Err(e) = serde_json::to_writer_pretty(&mut *out, &rep)
        {
            let _ = writeln!(err, "nnusctl oplog flush: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "flushed oplog: groups={} done={} conflict={} ",
                "failed={} deferred={}"
            ),
            rep.groups_processed,
            rep.rows_completed,
            rep.rows_conflict,
            rep.rows_failed,
            rep.rows_deferred
        );
    }
    ExitCode::SUCCESS
}
