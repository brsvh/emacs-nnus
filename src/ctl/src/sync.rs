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

//! `nnusctl sync`, `nnusctl backfill`, and `nnusctl bench nntp`
//! subcommands.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nnus_core::XdgPaths;
use nnus_store::StoreReader;
use nnus_sync::{
    BackfillConfig, SyncConfig, backfill_nntp_folder,
    bench_nntp_overview_readonly, sync_nntp_overviews,
};
use serde_json::Value;

const DEFAULT_NNTP_ENDPOINT: &str = "127.0.0.1:1119";

fn resolve_db_path(
    explicit: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
    Ok(xdg.meta_db)
}

fn resolve_endpoint(
    explicit: Option<&str>,
    db: &Path,
    account: &str,
) -> String {
    if let Some(ep) = explicit {
        return ep.to_owned();
    }
    if db.is_file()
        && let Ok(reader) = StoreReader::open(db)
        && let Ok(Some((_id, cfg_str))) =
            reader.account_config(account)
        && let Ok(Value::Object(map)) =
            serde_json::from_str::<Value>(&cfg_str)
        && let Some(ep) = map.get("endpoint").and_then(Value::as_str)
        && !ep.is_empty()
    {
        return ep.to_owned();
    }
    DEFAULT_NNTP_ENDPOINT.to_owned()
}

fn build_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start tokio runtime: {e}"))
}

/// Dispatch `nnusctl sync --overview [OPTIONS]`.
pub(crate) fn run_sync(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut overview = false;
    let mut account = "local".to_owned();
    let mut folder: Option<String> = None;
    let mut server: Option<String> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut conns = 4usize;
    let mut batch = 1_000u32;
    let mut json = false;
    let mut i = 0usize;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl sync --overview ",
                        "[--account NAME] [--folder GROUP] ",
                        "[--server HOST:PORT] [--conns N] ",
                        "[--batch N] [--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--overview" => overview = true,
            "--json" => json = true,
            "--account" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "sync: --account requires a name"
                    );
                    return ExitCode::from(2);
                };
                account = v.clone();
            }
            "--folder" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "sync: --folder requires a group name"
                    );
                    return ExitCode::from(2);
                };
                folder = Some(v.clone());
            }
            "--server" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "sync: --server requires HOST:PORT"
                    );
                    return ExitCode::from(2);
                };
                server = Some(v.clone());
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ =
                        writeln!(err, "sync: --db requires a path");
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            "--conns" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "sync: --conns requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => conns = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "sync: invalid --conns '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--batch" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "sync: --batch requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<u32>() {
                    Ok(n) if n > 0 => batch = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "sync: invalid --batch '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            other => {
                let _ =
                    writeln!(err, "sync: unknown option '{other}'");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    if !overview {
        let _ = writeln!(
            err,
            "sync: --overview is required in this milestone"
        );
        return ExitCode::from(2);
    }

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return ExitCode::FAILURE;
        }
    };
    let endpoint = resolve_endpoint(server.as_deref(), &db, &account);

    let mut cfg = SyncConfig::new(endpoint, account);
    cfg.folder = folder;
    cfg.max_conns = conns;
    cfg.over_batch_size = batch;

    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return ExitCode::FAILURE;
        }
    };

    let report = match rt.block_on(sync_nntp_overviews(&db, &cfg)) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "sync: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "synced groups={} rows={} messages={} ",
                "memberships={} remaps={} hdr_fallback={} ",
                "net={:.2}s total={:.2}s invariants_ok={}"
            ),
            report.groups_synced,
            report.rows_downloaded,
            report.messages_inserted,
            report.memberships_inserted,
            report.epoch_remaps.len(),
            report.used_hdr_fallback,
            report.network_secs,
            report.total_secs,
            report.invariants_ok,
        );
    }
    if report.invariants_ok && report.audit.is_strictly_readonly() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Dispatch `nnusctl backfill --folder GROUP --count N [OPTIONS]`.
pub(crate) fn run_backfill(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut folder: Option<String> = None;
    let mut count: Option<u32> = None;
    let mut refetch_forgotten = false;
    let mut account = "local".to_owned();
    let mut server: Option<String> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut batch = 1_000u32;
    let mut json = false;
    let mut i = 0usize;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl backfill --folder GROUP ",
                        "[--count N] [--refetch-forgotten] ",
                        "[--account NAME] [--server HOST:PORT] ",
                        "[--batch N] [--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--refetch-forgotten" => refetch_forgotten = true,
            "--json" => json = true,
            "--folder" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "backfill: --folder requires a group name"
                    );
                    return ExitCode::from(2);
                };
                folder = Some(v.clone());
            }
            "--count" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "backfill: --count requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<u32>() {
                    Ok(n) => count = Some(n),
                    Err(_) => {
                        let _ = writeln!(
                            err,
                            "backfill: invalid --count '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--account" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "backfill: --account requires a name"
                    );
                    return ExitCode::from(2);
                };
                account = v.clone();
            }
            "--server" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "backfill: --server requires HOST:PORT"
                    );
                    return ExitCode::from(2);
                };
                server = Some(v.clone());
            }
            "--batch" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "backfill: --batch requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<u32>() {
                    Ok(n) if n > 0 => batch = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "backfill: invalid --batch '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "backfill: --db requires a path"
                    );
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            other => {
                let _ = writeln!(
                    err,
                    "backfill: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(folder_name) = folder else {
        let _ = writeln!(err, "backfill: --folder is required");
        return ExitCode::from(2);
    };
    if !refetch_forgotten && count.is_none() {
        let _ = writeln!(
            err,
            "backfill: --count N or --refetch-forgotten is required"
        );
        return ExitCode::from(2);
    }

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "backfill: {e}");
            return ExitCode::FAILURE;
        }
    };
    let endpoint = resolve_endpoint(server.as_deref(), &db, &account);

    let cfg = BackfillConfig {
        endpoint,
        account_name: account,
        folder: folder_name,
        count: count.unwrap_or(0),
        refetch_forgotten,
        over_batch_size: batch,
        max_in_flight: nnus_nntp::MAX_IN_FLIGHT_DEFAULT,
    };

    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "backfill: {e}");
            return ExitCode::FAILURE;
        }
    };
    let report = match rt.block_on(backfill_nntp_folder(&db, &cfg)) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "backfill: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "backfill: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "backfill folder={} rows={} restored_forgotten={} ",
                "server_gone={} new_ov_low={:?} reached_srv_low={}"
            ),
            report.folder,
            report.rows_fetched,
            report.restored_forgotten,
            report.server_gone_marked,
            report.new_ov_low,
            report.reached_srv_low,
        );
    }
    ExitCode::SUCCESS
}

/// Dispatch `nnusctl bench nntp HOST:PORT --read-only`.
pub(crate) fn run_bench(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") | None => {
            let _ = writeln!(
                out,
                concat!(
                    "Usage: nnusctl bench nntp HOST:PORT ",
                    "--read-only --suite overview ",
                    "[--folder GROUP] [--conns N] [--batch N] ",
                    "[--json]"
                )
            );
            ExitCode::SUCCESS
        }
        Some("nntp") => run_bench_nntp(&args[1..], out, err),
        Some(other) => {
            let _ = writeln!(
                err,
                "bench: unknown target '{other}' (expected 'nntp')"
            );
            ExitCode::from(2)
        }
    }
}

fn run_bench_nntp(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut endpoint: Option<String> = None;
    let mut read_only = false;
    let mut suite: Option<String> = None;
    let mut folder: Option<String> = None;
    let mut conns = 4usize;
    let mut batch = 1_000u32;
    let mut json = false;
    let mut i = 0usize;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl bench nntp HOST:PORT ",
                        "--read-only --suite overview ",
                        "[--folder GROUP] [--conns N] ",
                        "[--batch N] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--read-only" => read_only = true,
            "--json" => json = true,
            "--suite" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --suite requires a value"
                    );
                    return ExitCode::from(2);
                };
                suite = Some(v.clone());
            }
            "--folder" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --folder requires a group name"
                    );
                    return ExitCode::from(2);
                };
                folder = Some(v.clone());
            }
            "--conns" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --conns requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => conns = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "bench nntp: invalid --conns '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--batch" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --batch requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<u32>() {
                    Ok(n) if n > 0 => batch = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "bench nntp: invalid --batch '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            other
                if !other.starts_with('-') && endpoint.is_none() =>
            {
                endpoint = Some(other.to_owned());
            }
            other => {
                let _ = writeln!(
                    err,
                    "bench nntp: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let Some(ep) = endpoint else {
        let _ = writeln!(err, "bench nntp: HOST:PORT is required");
        return ExitCode::from(2);
    };
    if !read_only {
        let _ = writeln!(
            err,
            "bench nntp: --read-only flag is mandatory for safety"
        );
        return ExitCode::from(2);
    }
    if suite.as_deref() != Some("overview") {
        let _ = writeln!(
            err,
            "bench nntp: only '--suite overview' is supported"
        );
        return ExitCode::from(2);
    }

    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "bench nntp: {e}");
            return ExitCode::FAILURE;
        }
    };
    let report = match rt.block_on(bench_nntp_overview_readonly(
        &ep,
        folder.as_deref(),
        conns,
        batch,
        nnus_nntp::MAX_IN_FLIGHT_DEFAULT,
    )) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "bench nntp: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "bench nntp: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "nntp overview bench endpoint={} groups={} rows={} ",
                "secs={:.3} rate={:.0} rows/s ",
                "throughput={:.1} MiB/s readonly={}"
            ),
            report.endpoint,
            report.groups_scanned,
            report.rows,
            report.secs,
            report.rows_per_sec,
            report.mib_per_sec,
            report.strictly_readonly,
        );
    }
    if report.strictly_readonly {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
