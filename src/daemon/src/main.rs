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

//! `nnusd` -- background mail and news daemon for `nnus` (L3 binary).
//!
//! Serves the 18-byte framed Unix domain socket IPC protocol on a
//! mode-`0600` socket guarded by an exclusive `flock` instance lock.
//! After the `hello` handshake, each connection dispatches up to 16
//! concurrent requests without head-of-line blocking, coordinates
//! background network/maintenance tasks via per-server singleflight
//! jobs ([`jobs::JobCoordinator`]), streams rate-limited unsolicited
//! events ([`events::EventHub`]), maintains session-scoped Summary
//! snapshot rings ([`views::ViewManager`]), manages `tmpfs` staging
//! quotas ([`stage::StageManager`], never falling back to `/tmp`),
//! and runs a dedicated background Tantivy indexing worker
//! ([`search::spawn_index_worker`]).

mod article;
mod errors;
mod events;
mod feeds;
mod groups;
mod imap_idle;
mod jobs;
mod lifecycle;
mod oplog;
mod refer;
mod rpc;
mod runtime;
mod search;
mod server;
mod servers;
mod stage;
mod state;
mod topics;
mod views;

use std::env;
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::watch;

use crate::runtime::DaemonPaths;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    Help,
    Version,
    Serve {
        foreground: bool,
        socket: Option<PathBuf>,
        db: Option<PathBuf>,
        config: Option<PathBuf>,
        index_dir: Option<PathBuf>,
        stage_session_quota: Option<u64>,
    },
}

fn parse_args(args: &[String]) -> Result<Command, String> {
    if args.is_empty() {
        return Ok(Command::Help);
    }

    let mut foreground = false;
    let mut socket: Option<PathBuf> = None;
    let mut db: Option<PathBuf> = None;
    let mut config: Option<PathBuf> = None;
    let mut index_dir: Option<PathBuf> = None;
    let mut stage_session_quota: Option<u64> = None;
    let mut idx = 0usize;

    while idx < args.len() {
        let arg = args[idx].as_str();
        match arg {
            "-h" | "--help" => return Ok(Command::Help),
            "-V" | "--version" => return Ok(Command::Version),
            "-f" | "--foreground" => foreground = true,
            "--socket" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return Err("option '--socket' requires a path"
                        .to_owned());
                };
                if val.is_empty() {
                    return Err("option '--socket' requires a path"
                        .to_owned());
                }
                socket = Some(PathBuf::from(val));
            }
            _ if arg.starts_with("--socket=") => {
                let val = &arg["--socket=".len()..];
                if val.is_empty() {
                    return Err("option '--socket' requires a path"
                        .to_owned());
                }
                socket = Some(PathBuf::from(val));
            }
            "--db" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return Err(
                        "option '--db' requires a path".to_owned()
                    );
                };
                if val.is_empty() {
                    return Err(
                        "option '--db' requires a path".to_owned()
                    );
                }
                db = Some(PathBuf::from(val));
            }
            _ if arg.starts_with("--db=") => {
                let val = &arg["--db=".len()..];
                if val.is_empty() {
                    return Err(
                        "option '--db' requires a path".to_owned()
                    );
                }
                db = Some(PathBuf::from(val));
            }
            "--config" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return Err("option '--config' requires a path"
                        .to_owned());
                };
                if val.is_empty() {
                    return Err("option '--config' requires a path"
                        .to_owned());
                }
                config = Some(PathBuf::from(val));
            }
            _ if arg.starts_with("--config=") => {
                let val = &arg["--config=".len()..];
                if val.is_empty() {
                    return Err("option '--config' requires a path"
                        .to_owned());
                }
                config = Some(PathBuf::from(val));
            }
            "--index-dir" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return Err(
                        "option '--index-dir' requires a path"
                            .to_owned(),
                    );
                };
                if val.is_empty() {
                    return Err(
                        "option '--index-dir' requires a path"
                            .to_owned(),
                    );
                }
                index_dir = Some(PathBuf::from(val));
            }
            _ if arg.starts_with("--index-dir=") => {
                let val = &arg["--index-dir=".len()..];
                if val.is_empty() {
                    return Err(
                        "option '--index-dir' requires a path"
                            .to_owned(),
                    );
                }
                index_dir = Some(PathBuf::from(val));
            }
            "--stage-session-quota" => {
                idx += 1;
                let Some(val) = args.get(idx) else {
                    return Err(concat!(
                        "option '--stage-session-quota' ",
                        "requires bytes"
                    )
                    .to_owned());
                };
                let n = val.parse::<u64>().map_err(|_| {
                    format!("invalid stage quota '{val}'")
                })?;
                if n == 0 {
                    return Err(
                        "stage quota must be positive".to_owned()
                    );
                }
                stage_session_quota = Some(n);
            }
            _ if arg.starts_with("--stage-session-quota=") => {
                let val = &arg["--stage-session-quota=".len()..];
                let n = val.parse::<u64>().map_err(|_| {
                    format!("invalid stage quota '{val}'")
                })?;
                if n == 0 {
                    return Err(
                        "stage quota must be positive".to_owned()
                    );
                }
                stage_session_quota = Some(n);
            }
            other => {
                return Err(format!("unrecognized option '{other}'"));
            }
        }
        idx += 1;
    }

    Ok(Command::Serve {
        foreground,
        socket,
        db,
        config,
        index_dir,
        stage_session_quota,
    })
}

fn print_help(out: &mut impl Write) {
    let _ = writeln!(out, "Usage: nnusd [OPTION]...");
    let _ = writeln!(
        out,
        "Background mail and news daemon for {}.",
        nnus_core::PACKAGE_NAME
    );
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "  -f, --foreground       run in the foreground"
    );
    let _ = writeln!(
        out,
        "      --socket=PATH      listen on Unix socket PATH"
    );
    let _ = writeln!(
        out,
        "      --db=FILE          SQLite metadata database path"
    );
    let _ = writeln!(
        out,
        "      --config=FILE      TOML configuration file path"
    );
    let _ = writeln!(
        out,
        "      --index-dir=DIR    Tantivy full-text index directory"
    );
    let _ = writeln!(
        out,
        concat!(
            "      --stage-session-quota=BYTES\n",
            "                         per-session stage/ LRU quota"
        )
    );
    let _ = writeln!(
        out,
        "  -h, --help             display this help and exit"
    );
    let _ = writeln!(
        out,
        "  -V, --version          output version information and exit"
    );
}

fn init_tracing() {
    let filter =
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| {
                tracing_subscriber::EnvFilter::new("nnusd=info")
            });
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .with_ansi(false)
        .try_init();
}

fn run_server(
    socket: Option<PathBuf>,
    db: Option<PathBuf>,
    config: Option<PathBuf>,
    index_dir: Option<PathBuf>,
    stage_session_quota: Option<u64>,
    err: &mut impl Write,
) -> ExitCode {
    init_tracing();

    let paths = match DaemonPaths::resolve(
        socket.as_deref(),
        db.as_deref(),
        config.as_deref(),
        index_dir.as_deref(),
        stage_session_quota,
    ) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "nnusd: {e}");
            return ExitCode::FAILURE;
        }
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            let _ =
                writeln!(err, "nnusd: failed starting runtime: {e}");
            return ExitCode::FAILURE;
        }
    };

    let res = rt.block_on(async move {
        let (tx, rx) = watch::channel(false);
        let mut sigint = signal(SignalKind::interrupt())?;
        let mut sigterm = signal(SignalKind::terminate())?;
        tokio::spawn(async move {
            tokio::select! {
                _ = sigint.recv() => {}
                _ = sigterm.recv() => {}
            }
            let _ = tx.send(true);
        });
        server::serve(paths, rx).await
    });

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            let _ = writeln!(err, "nnusd: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match parse_args(args) {
        Ok(Command::Version) => {
            let _ = writeln!(
                out,
                "nnusd ({}) {}",
                nnus_core::PACKAGE_NAME,
                nnus_core::PACKAGE_VERSION
            );
            ExitCode::SUCCESS
        }
        Ok(Command::Help) => {
            print_help(out);
            ExitCode::SUCCESS
        }
        Ok(Command::Serve {
            foreground: false, ..
        }) => {
            let _ = writeln!(
                err,
                "nnusd: pass --foreground to run the daemon"
            );
            ExitCode::from(2)
        }
        Ok(Command::Serve {
            foreground: true,
            socket,
            db,
            config,
            index_dir,
            stage_session_quota,
        }) => run_server(
            socket,
            db,
            config,
            index_dir,
            stage_session_quota,
            err,
        ),
        Err(msg) => {
            let _ = writeln!(err, "nnusd: {msg}");
            let _ = writeln!(
                err,
                "Try 'nnusd --help' for more information."
            );
            ExitCode::from(2)
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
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
    fn parses_foreground_and_socket() {
        let cmd = parse_args(&[
            "--foreground".to_owned(),
            "--socket".to_owned(),
            "/run/user/1000/nnus/test.sock".to_owned(),
        ]);
        assert_eq!(
            cmd,
            Ok(Command::Serve {
                foreground: true,
                socket: Some(PathBuf::from(
                    "/run/user/1000/nnus/test.sock"
                )),
                db: None,
                config: None,
                index_dir: None,
                stage_session_quota: None,
            })
        );
        assert!(
            parse_args(&["--socket".to_owned(), String::new()])
                .is_err()
        );
        assert!(
            parse_args(&["--db".to_owned(), String::new()]).is_err()
        );
        assert!(
            parse_args(&["--config".to_owned(), String::new()])
                .is_err()
        );
        assert!(
            parse_args(&["--index-dir".to_owned(), String::new()])
                .is_err()
        );
    }
}
