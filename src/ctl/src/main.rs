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

//! `nnusctl` -- command-line control and diagnostics utility for
//! `nnusd` and the local data store (L3 binary).
//!
//! Keeps `stdout` strictly machine-parseable (`--json` safe; all
//! logs and diagnostics go to `stderr`), enforces standardized exit
//! codes (`0` success, `1` runtime/RPC error, `2` usage/argument
//! error, `3` daemon not running), and probes the live `nnusd.lock`
//! file before offline write commands targeting the default XDG
//! database to prevent concurrent direct-write corruption unless
//! `--db` or `--force-offline` is supplied.

mod args;
mod bench;
mod db;
mod doctor;
mod feed;
mod fetch;
mod group;
mod lifecycle;
mod lock;
mod maildir;
mod oplog;
mod pack;
mod ping;
mod refer;
mod search;
mod server;
mod show;
mod sync;
mod thread;
mod topic;

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use nnus_proto::PingMode;

use crate::args::{ArgCursor, next_opt, take_opt, usage_error};
use nnus_core::XdgPaths;

fn print_help(out: &mut impl Write) {
    let _ = writeln!(out, "Usage: nnusctl [OPTION] | COMMAND [ARGS]");
    let _ = writeln!(out, "Command-line control utility for nnusd.");
    let _ = writeln!(out);
    let _ = writeln!(out, "Commands:");
    let _ = writeln!(
        out,
        "  doctor [--json]  inspect XDG paths, tmpfs, and tools"
    );
    let _ = writeln!(
        out,
        "  config check     validate config.toml without secrets"
    );
    let _ = writeln!(
        out,
        "  auth check       verify configured credential providers"
    );
    let _ = writeln!(
        out,
        "  server COMMAND   list, test, or browse NNTP servers"
    );
    let _ = writeln!(
        out,
        concat!(
            "  ping [--bytes N] [--stage|--inband] [--socket PATH] ",
            "[--json]"
        )
    );
    let _ = writeln!(
        out,
        "                   handshake with nnusd and echo payload"
    );
    let _ = writeln!(
        out,
        "  rpc METHOD [JSON] send an IPC request and print JSON"
    );
    let _ = writeln!(
        out,
        "  pack COMMAND     offline .nnpk packfile and dictionary ops"
    );
    let _ = writeln!(
        out,
        "  maildir COMMAND  export or import standard Maildir folders"
    );
    let _ = writeln!(
        out,
        "  oplog COMMAND    inspect or flush sync_oplog write-back"
    );
    let _ = writeln!(
        out,
        "  feed COMMAND     manage RSS/Atom/JSON feeds and OPML"
    );
    let _ = writeln!(
        out,
        "  db COMMAND       import, inspect, and verify meta.sqlite"
    );
    let _ = writeln!(
        out,
        "  group COMMAND    list groups and update group levels"
    );
    let _ = writeln!(
        out,
        "  topic COMMAND    manage group topic hierarchy"
    );
    let _ = writeln!(
        out,
        "  mark OPTIONS     update group marks and global_marks"
    );
    let _ = writeln!(
        out,
        "  thread COMMAND   render group thread trees and slices"
    );
    let _ = writeln!(
        out,
        "  fsck OPTIONS     verify invariants or rebuild threads"
    );
    let _ = writeln!(
        out,
        "  sync OPTIONS     synchronize NNTP overviews to meta.sqlite"
    );
    let _ = writeln!(
        out,
        "  backfill OPTIONS pull historical overviews or forgotten"
    );
    let _ = writeln!(
        out,
        "  fetch OPTIONS    checkout raw article bodies into .nnpk"
    );
    let _ = writeln!(
        out,
        "  expire OPTIONS   expire local cache bodies and headers"
    );
    let _ = writeln!(
        out,
        "  compact OPTIONS  compact cache or persistent .nnpk packs"
    );
    let _ = writeln!(
        out,
        "  refer AID        refer sparse ancestors via ARTICLE <mid>"
    );
    let _ = writeln!(
        out,
        "  show AID         decode and display article parts or raw"
    );
    let _ = writeln!(
        out,
        "  search QUERY     search full-text index across articles"
    );
    let _ = writeln!(
        out,
        "  index COMMAND    inspect, sync, or rebuild search index"
    );
    let _ = writeln!(
        out,
        "  stage stats      inspect nnusd tmpfs stage/ LRU occupancy"
    );
    let _ = writeln!(
        out,
        "  bench TARGET     run NNTP or MIME regression benchmarks"
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "Options:");
    let _ = writeln!(
        out,
        "  -h, --help       display this help and exit"
    );
    let _ = writeln!(
        out,
        "  -V, --version    output version information and exit"
    );
}

fn run_doctor(
    rest: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut json = false;
    for arg in rest {
        match arg.as_str() {
            "--json" => json = true,
            "-h" | "--help" => {
                let _ =
                    writeln!(out, "Usage: nnusctl doctor [--json]");
                return ExitCode::SUCCESS;
            }
            other => {
                let _ = writeln!(
                    err,
                    "nnusctl doctor: unrecognized option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
    }

    let paths = match XdgPaths::from_env() {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "nnusctl doctor: {e}");
            return ExitCode::FAILURE;
        }
    };

    let report = doctor::collect(paths);
    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "nnusctl doctor: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        doctor::write_human(&report, out);
    }
    ExitCode::SUCCESS
}

fn run_ping(
    rest: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut socket: Option<PathBuf> = None;
    let mut bytes: usize = 0;
    let mut mode = PingMode::Auto;
    let mut json = false;
    let mut cur = ArgCursor::new("nnusctl ping", rest);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl ping [--socket PATH] ",
                        "[--bytes N] [--stage|--inband] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--stage" => mode = PingMode::Stage,
            "--inband" => mode = PingMode::Inband,
            "--bytes" => bytes = take_opt!(cur.parse("--bytes"), err),
            "--socket" => {
                socket = Some(take_opt!(cur.path("--socket"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let opts = ping::PingOptions {
        socket,
        bytes,
        mode,
        json,
    };

    match ping::execute(&opts) {
        Ok(report) => {
            if opts.json {
                if let Err(e) =
                    serde_json::to_writer_pretty(&mut *out, &report)
                {
                    let _ = writeln!(err, "nnusctl ping: {e}");
                    return ExitCode::FAILURE;
                }
                let _ = writeln!(out);
            } else {
                ping::write_human(&report, out);
            }
            ExitCode::SUCCESS
        }
        Err(err_ipc) => {
            let _ =
                writeln!(err, "nnusctl ping: {}", err_ipc.message());
            err_ipc.exit_code()
        }
    }
}

fn run_rpc(
    rest: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut socket: Option<PathBuf> = None;
    let mut positionals: Vec<String> = Vec::new();
    let mut cur = ArgCursor::new("nnusctl rpc", rest);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl rpc [--socket PATH] ",
                        "<METHOD> [<JSON_PARAMS>]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--socket" => {
                socket = Some(take_opt!(cur.path("--socket"), err));
            }
            arg if arg.starts_with('-') => {
                return usage_error(err, cur.unknown(arg));
            }
            arg => positionals.push(arg.to_owned()),
        }
    }
    take_opt!(cur.finish(), err);

    let Some(method) = positionals.first().filter(|m| !m.is_empty())
    else {
        let _ = writeln!(err, "nnusctl rpc: missing RPC method name");
        return ExitCode::from(2);
    };
    if positionals.len() > 2 {
        let _ = writeln!(
            err,
            "nnusctl rpc: unexpected extra argument '{}'",
            positionals[2]
        );
        return ExitCode::from(2);
    }

    let params: serde_json::Value = match positionals.get(1) {
        Some(raw) => match serde_json::from_str(raw) {
            Ok(v @ serde_json::Value::Object(_)) => v,
            Ok(_) => {
                let _ = writeln!(
                    err,
                    "nnusctl rpc: JSON parameters must be an object"
                );
                return ExitCode::from(2);
            }
            Err(e) => {
                let _ = writeln!(
                    err,
                    "nnusctl rpc: invalid JSON parameters: {e}"
                );
                return ExitCode::from(2);
            }
        },
        None => serde_json::json!({}),
    };

    match ping::execute_rpc(socket.as_deref(), method, &params) {
        Ok(val) => {
            if let Err(e) =
                serde_json::to_writer_pretty(&mut *out, &val)
            {
                let _ = writeln!(err, "nnusctl rpc: {e}");
                return ExitCode::FAILURE;
            }
            let _ = writeln!(out);
            ExitCode::SUCCESS
        }
        Err(err_ipc) => {
            let _ =
                writeln!(err, "nnusctl rpc: {}", err_ipc.message());
            err_ipc.exit_code()
        }
    }
}

fn run(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            let _ = writeln!(
                out,
                "nnusctl ({}) {}",
                nnus_core::PACKAGE_NAME,
                nnus_core::PACKAGE_VERSION
            );
            ExitCode::SUCCESS
        }
        Some("--help" | "-h") | None => {
            print_help(out);
            ExitCode::SUCCESS
        }
        Some("doctor") => run_doctor(&args[1..], out, err),
        Some("config") => server::run_config(&args[1..], out, err),
        Some("auth") => server::run_auth(&args[1..], out, err),
        Some("server") => server::run_server(&args[1..], out, err),
        Some("ping") => run_ping(&args[1..], out, err),
        Some("rpc") => run_rpc(&args[1..], out, err),
        Some("pack") => pack::run(&args[1..], out, err),
        Some("maildir") => maildir::run_maildir(&args[1..], out, err),
        Some("oplog") => oplog::run(&args[1..], out, err),
        Some("feed") => feed::run_feed(&args[1..], out, err),
        Some("db") => db::run_db(&args[1..], out, err),
        Some("group") => group::run_group(&args[1..], out, err),
        Some("topic") => topic::run_topic(&args[1..], out, err),
        Some("mark") => db::run_mark(&args[1..], out, err),
        Some("thread") => thread::run_thread(&args[1..], out, err),
        Some("fsck") => thread::run_fsck(&args[1..], out, err),
        Some("sync") => sync::run_sync(&args[1..], out, err),
        Some("backfill") => sync::run_backfill(&args[1..], out, err),
        Some("fetch") => fetch::run_fetch(&args[1..], out, err),
        Some("expire") => lifecycle::run_expire(&args[1..], out, err),
        Some("compact") => {
            lifecycle::run_compact(&args[1..], out, err)
        }
        Some("refer") => refer::run_refer(&args[1..], out, err),
        Some("show") => show::run_show(&args[1..], out, err),
        Some("search") => search::run_search(&args[1..], out, err),
        Some("index") => search::run_index(&args[1..], out, err),
        Some("stage") => show::run_stage(&args[1..], out, err),
        Some("bench") => bench::run_bench(&args[1..], out, err),
        Some(other) => {
            let _ = writeln!(
                err,
                "nnusctl: unrecognized option '{other}'"
            );
            let _ = writeln!(
                err,
                "Try 'nnusctl --help' for more information."
            );
            ExitCode::from(2)
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut stdout = io::stdout().lock();
    let mut stderr = io::stderr().lock();
    run(&args, &mut stdout, &mut stderr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_prints_to_stdout_only() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(&["--version".to_owned()], &mut out, &mut err);
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.is_empty());
        assert!(
            String::from_utf8_lossy(&out)
                .contains(nnus_core::PACKAGE_VERSION)
        );
    }

    #[test]
    fn unknown_option_exits_2_on_stderr() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(&["--bogus".to_owned()], &mut out, &mut err);
        assert_eq!(code, ExitCode::from(2));
        assert!(out.is_empty());
        assert!(
            String::from_utf8_lossy(&err)
                .contains("unrecognized option")
        );
    }

    #[test]
    fn doctor_json_emits_valid_json_to_stdout() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            &["doctor".to_owned(), "--json".to_owned()],
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.is_empty());
        let parsed: Result<serde_json::Value, _> =
            serde_json::from_slice(&out);
        assert!(parsed.is_ok());
    }

    #[test]
    fn empty_path_options_exit_2_across_subcommands() {
        let cases: &[&[&str]] = &[
            &["ping", "--socket", ""],
            &["ping", "--socket="],
            &["config", "check", "--config", ""],
            &["config", "check", "--config="],
            &["auth", "check", "--server", ""],
            &["auth", "check", "--config", ""],
            &["auth", "check", "--config="],
            &["server", "list", "--db", ""],
            &["server", "list", "--config", ""],
            &["server", "test"],
            &["server", "test", "--server", ""],
            &["server", "test", "--config", ""],
            &["server", "browse"],
            &["server", "browse", "--server", ""],
            &["server", "browse", "--config", ""],
            &["server", "browse", "--db", ""],
            &["server", "browse", "s", "--limit", "0"],
            &["rpc"],
            &["rpc", ""],
            &["rpc", "--socket", "", "ping"],
            &["rpc", "--socket=", "ping"],
            &["rpc", "ping", "not-json"],
            &["rpc", "ping", "[1,2,3]"],
            &["rpc", "ping", "{}", "extra"],
            &["show", "1", "--socket", ""],
            &["show", "1", "--db", ""],
            &["stage", "stats", "--socket", ""],
            &["bench", "mime", ""],
            &["db", "import-tsv", "", "--server", "local"],
            &[
                "db",
                "import-tsv",
                "x.tsv",
                "--server",
                "a",
                "--db",
                "",
            ],
            &["db", "stats", "--db", ""],
            &["db", "verify", "--db", ""],
            &["group", "list", "--db", ""],
            &["group", "level", "g", "3", "--db", ""],
            &["group", "level", "g", "3", "--server", ""],
            &["group", "describe", "--db", ""],
            &["group", "describe", "--config", ""],
            &["group", "describe", "--server", ""],
            &["group", "describe", "--group", ""],
            &["group", "describe", "--endpoint", ""],
            &["topic", "list", "--db", ""],
            &["topic", "create", "t", "--db", ""],
            &["topic", "rename", "t", "u", "--db", ""],
            &["topic", "indent", "t", "--db", ""],
            &["topic", "move", "g", "--none", "--db", ""],
            &["topic", "delete", "t", "--db", ""],
            &[
                "mark", "--group", "1", "--nums", "1", "--op",
                "read", "--db", "",
            ],
            &["thread", "dump", "g", "--db", ""],
            &["fsck", "--rethread", "--db", ""],
            &["sync", "--overview", "--db", ""],
            &["sync", "--overview", "--config", ""],
            &["backfill", "--group", "g", "--db", ""],
            &["backfill", "--group", "g", "--config", ""],
            &["fetch", "--group", "g", "--cache-dir", ""],
            &["fetch", "--group", "g", "--dict", ""],
            &["fetch", "--group", "g", "--db", ""],
            &["fetch", "--group", "g", "--config", ""],
            &["refer", "1", "--cache-dir", ""],
            &["refer", "1", "--dict", ""],
            &["refer", "1", "--db", ""],
            &["refer", "1", "--config", ""],
            &["refer", "--mid", ""],
            &["refer", "--thread", "1", "--root"],
            &["refer", "--mid", "<a@b>", "1"],
            &["unknown-cmd", "1"],
            &["bench", "nntp", "127.0.0.1:1", "--dict", ""],
            &["pack", "dict-train", "--input", ""],
            &["pack", "dict-train", "--out", ""],
            &["pack", "import", "--input", ""],
            &["pack", "import", "--dir", ""],
            &["pack", "import", "--dict", ""],
            &["pack", "cat", "0", "--dir", ""],
            &["pack", "cat", "0", "--dict", ""],
            &["pack", "fsck", "--dir", ""],
            &["pack", "fsck", "--dict", ""],
            &["search"],
            &["search", ""],
            &["search", "emacs", "--db", ""],
            &["search", "emacs", "--index-dir", ""],
            &["search", "emacs", "--group", ""],
            &["search", "emacs", "--server", ""],
            &["search", "emacs", "--limit", "0"],
            &["index", "status", "--db", ""],
            &["index", "status", "--index-dir", ""],
            &["index", "sync", "--db", ""],
            &["index", "rebuild", "--index-dir", ""],
            &["maildir", "export", "--group", ""],
            &["maildir", "export", "--group", "g", "--dest", ""],
            &["maildir", "import", "--src", ""],
            &["maildir", "import", "--src", "d", "--group", ""],
            &[
                "maildir", "import", "--src", "d", "--group", "g",
                "--pool", "bad",
            ],
            &["feed", "add"],
            &["feed", "add", "https://example.org", "--db", ""],
            &[
                "feed",
                "add",
                "https://example.org",
                "--interval",
                "0",
            ],
            &["feed", "add", "https://example.org", "--level", "10"],
            &["feed", "list", "--db", ""],
            &["feed", "opml-import"],
            &["feed", "opml-import", "f.opml", "--db", ""],
            &["feed", "opml-export", "--out", ""],
            &["feed", "opml-export", "--db", ""],
            &["oplog"],
            &["oplog", "status", "--db", ""],
            &["oplog", "status", "--state", "bogus"],
            &["oplog", "status", "--limit", "0"],
            &["oplog", "flush", "--socket", ""],
            &["oplog", "flush", "--db", ""],
            &["oplog", "flush", "--config", ""],
        ];
        for argv in cases {
            let args: Vec<String> =
                argv.iter().map(|s| (*s).to_owned()).collect();
            let mut out = Vec::new();
            let mut err = Vec::new();
            let code = run(&args, &mut out, &mut err);
            assert_eq!(
                code,
                ExitCode::from(2),
                "expected exit 2 for {argv:?}, stdout={}, stderr={}",
                String::from_utf8_lossy(&out),
                String::from_utf8_lossy(&err)
            );
            assert!(out.is_empty(), "non-empty stdout for {argv:?}");
            assert!(!err.is_empty(), "empty stderr for {argv:?}");
        }
    }
}
