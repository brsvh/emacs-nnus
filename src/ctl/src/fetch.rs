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

//! `nnusctl fetch` batch article body subcommand.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use nnus_core::Aid;
use nnus_store::{FetchSelector, StoreReaderPool};
use nnus_sync::{FetchConfig, fetch_nntp_bodies};

use crate::args::{ArgCursor, next_opt, take_opt, usage_error};
use crate::server::{resolve_db_path, resolve_nntp_for_cli};
use crate::sync::{build_runtime, resolve_cache_dir};

/// Dispatch `nnusctl fetch --group GROUP [OPTIONS]`.
pub(crate) fn run_fetch(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut group: Option<String> = None;
    let mut selector: Option<FetchSelector> = None;
    let mut server_opt: Option<String> = None;
    let mut endpoint_opt: Option<String> = None;
    let mut config_opt: Option<PathBuf> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut cache_dir: Option<PathBuf> = None;
    let mut dict_path: Option<PathBuf> = None;
    let mut conns_opt: Option<usize> = None;
    let mut batch = 400usize;
    let mut json = false;
    let mut cur = ArgCursor::new("fetch", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl fetch --group GROUP ",
                        "[--recent N | --all | --aids ID,...] ",
                        "[--server NAME] [--endpoint HOST:PORT] ",
                        "[--config FILE] [--cache-dir DIR] ",
                        "[--dict FILE] [--conns N] [--batch N] ",
                        "[--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--all" => selector = Some(FetchSelector::All),
            "--json" => json = true,
            "--group" => {
                group = Some(
                    take_opt!(cur.non_empty("--group"), err)
                        .to_owned(),
                );
            }
            "--recent" => {
                let n = take_opt!(
                    cur.parse_positive_usize("--recent"),
                    err
                );
                selector = Some(FetchSelector::Recent(n));
            }
            "--aids" => {
                let v = take_opt!(cur.value("--aids"), err);
                let mut aids = Vec::new();
                for part in v.split(',') {
                    match part.trim().parse::<i64>() {
                        Ok(id) if id > 0 => aids.push(Aid::new(id)),
                        _ => {
                            return usage_error(
                                err,
                                format!(
                                    "fetch: invalid aid '{part}'"
                                ),
                            );
                        }
                    }
                }
                selector = Some(FetchSelector::Aids(aids));
            }
            "--server" => {
                server_opt = Some(
                    take_opt!(cur.non_empty("--server"), err)
                        .to_owned(),
                );
            }
            "--endpoint" => {
                endpoint_opt = Some(
                    take_opt!(cur.non_empty("--endpoint"), err)
                        .to_owned(),
                );
            }
            "--config" => {
                config_opt =
                    Some(take_opt!(cur.path("--config"), err));
            }
            "--cache-dir" => {
                cache_dir =
                    Some(take_opt!(cur.path("--cache-dir"), err));
            }
            "--dict" => {
                dict_path = Some(take_opt!(cur.path("--dict"), err));
            }
            "--conns" => {
                conns_opt = Some(take_opt!(
                    cur.parse_positive_usize("--conns"),
                    err
                ));
            }
            "--batch" => {
                batch = take_opt!(
                    cur.parse_positive_usize("--batch"),
                    err
                );
            }
            "--db" => {
                db_path = Some(take_opt!(cur.path("--db"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let Some(group_name) = group else {
        let _ = writeln!(err, "fetch: --group is required");
        return ExitCode::from(2);
    };
    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "fetch: {e}");
            return ExitCode::FAILURE;
        }
    };
    let cdir = match resolve_cache_dir(cache_dir.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "fetch: {e}");
            return ExitCode::FAILURE;
        }
    };
    let server_name = match (&server_opt, &endpoint_opt) {
        (Some(s), _) => s.as_str(),
        (None, Some(_)) => "",
        (None, None) => "local-nntp",
    };
    let resolved = match resolve_nntp_for_cli(
        config_opt.as_deref(),
        &db,
        server_name,
        endpoint_opt.as_deref(),
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "fetch: {e}");
            return ExitCode::FAILURE;
        }
    };

    let cfg = FetchConfig {
        endpoint: resolved.endpoint(),
        group: group_name,
        selector: selector.unwrap_or(FetchSelector::Recent(500)),
        cache_dir: cdir,
        dict_path,
        max_conns: conns_opt.unwrap_or(resolved.max_conns),
        batch_size: batch,
        connect: Some(resolved.connect),
        auth: resolved.auth,
        pool: None,
    };

    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "fetch: {e}");
            return ExitCode::FAILURE;
        }
    };
    let writer =
        match crate::lock::open_writer(db_path.as_deref(), &db) {
            Ok(w) => w,
            Err(e) => {
                let _ = writeln!(err, "fetch: {e}");
                return ExitCode::FAILURE;
            }
        };
    let readers = StoreReaderPool::new(db.clone(), 4);
    let res = rt.block_on(fetch_nntp_bodies(&writer, &readers, &cfg));
    let _ = writer.shutdown();
    let report = match res {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "fetch: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "fetch: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "fetched group={} planned={} fetched={} ",
                "missing={} raw_bytes={} comp_bytes={} ",
                "packs={} rate={:.0} art/s"
            ),
            report.group,
            report.planned,
            report.fetched,
            report.missing,
            report.raw_bytes,
            report.comp_bytes,
            report.packs_written,
            report.articles_per_sec,
        );
    }
    if report.audit.is_strictly_readonly() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
