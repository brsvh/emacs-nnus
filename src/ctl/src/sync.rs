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

use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nnus_core::{Aid, XdgPaths};
use nnus_store::{FetchSelector, StoreReaderPool, StoreWriter};
use nnus_sync::{
    BackfillConfig, DEFAULT_REFER_THREAD_LIMIT, FetchConfig,
    ReferArticleConfig, ReferConfig, ReferDepth, ReferThreadConfig,
    SyncConfig, backfill_nntp_group, bench_nntp_bodies_readonly,
    bench_nntp_overview_readonly, bench_nntp_refer_readonly,
    fetch_nntp_bodies, refer_ancestors, refer_article, refer_thread,
    sync_nntp_overviews,
};

use crate::server::{resolve_db_path, resolve_nntp_for_cli};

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
    let mut server_name = "local-nntp".to_owned();
    let mut group: Option<String> = None;
    let mut endpoint_opt: Option<String> = None;
    let mut config_opt: Option<PathBuf> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut conns_opt: Option<usize> = None;
    let mut depth_opt: Option<u64> = None;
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
                        "[--server NAME] [--group GROUP] ",
                        "[--endpoint HOST:PORT] [--config FILE] ",
                        "[--overview-depth N] [--conns N] ",
                        "[--batch N] [--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--overview" => overview = true,
            "--json" => json = true,
            "--server" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "sync: --server requires a name"
                    );
                    return ExitCode::from(2);
                };
                server_name = v.clone();
            }
            "--group" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "sync: --group requires a group name"
                    );
                    return ExitCode::from(2);
                };
                group = Some(v.clone());
            }
            "--endpoint" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "sync: --endpoint requires HOST:PORT"
                    );
                    return ExitCode::from(2);
                };
                endpoint_opt = Some(v.clone());
            }
            "--config" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "sync: --config requires a path"
                    );
                    return ExitCode::from(2);
                };
                config_opt = Some(PathBuf::from(v));
            }
            "--overview-depth" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "sync: --overview-depth requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<u64>() {
                    Ok(n) => depth_opt = Some(n),
                    Err(_) => {
                        let _ = writeln!(
                            err,
                            "sync: invalid --overview-depth '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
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
                    Ok(n) if n > 0 => conns_opt = Some(n),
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
        let _ = writeln!(err, "sync: --overview is required");
        return ExitCode::from(2);
    }

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return ExitCode::FAILURE;
        }
    };
    let resolved = match resolve_nntp_for_cli(
        config_opt.as_deref(),
        &db,
        &server_name,
        endpoint_opt.as_deref(),
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut cfg = SyncConfig::from_resolved(&resolved, None);
    cfg.group = group;
    if let Some(c) = conns_opt {
        cfg.max_conns = c;
    }
    if let Some(d) = depth_opt {
        cfg.overview_depth = d;
    }
    cfg.over_batch_size = batch;

    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return ExitCode::FAILURE;
        }
    };

    let writer = match StoreWriter::open(&db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return ExitCode::FAILURE;
        }
    };
    let readers = StoreReaderPool::new(db.clone(), 4);
    let res =
        rt.block_on(sync_nntp_overviews(&writer, &readers, &cfg));
    let _ = writer.shutdown();
    let report = match res {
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
                "group_articles={} remaps={} hdr_fallback={} ",
                "net={:.2}s total={:.2}s invariants_ok={}"
            ),
            report.groups_synced,
            report.rows_downloaded,
            report.messages_inserted,
            report.group_articles_inserted,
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

/// Dispatch `nnusctl backfill --group GROUP --count N [OPTIONS]`.
pub(crate) fn run_backfill(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut group: Option<String> = None;
    let mut count: Option<u32> = None;
    let mut refetch_forgotten = false;
    let mut server_name = "local-nntp".to_owned();
    let mut endpoint_opt: Option<String> = None;
    let mut config_opt: Option<PathBuf> = None;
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
                        "Usage: nnusctl backfill --group GROUP ",
                        "[--count N] [--refetch-forgotten] ",
                        "[--server NAME] [--endpoint HOST:PORT] ",
                        "[--config FILE] [--batch N] [--db FILE] ",
                        "[--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--refetch-forgotten" => refetch_forgotten = true,
            "--json" => json = true,
            "--group" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "backfill: --group requires a group name"
                    );
                    return ExitCode::from(2);
                };
                group = Some(v.clone());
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
            "--server" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "backfill: --server requires a name"
                    );
                    return ExitCode::from(2);
                };
                server_name = v.clone();
            }
            "--endpoint" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "backfill: --endpoint requires HOST:PORT"
                    );
                    return ExitCode::from(2);
                };
                endpoint_opt = Some(v.clone());
            }
            "--config" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "backfill: --config requires a path"
                    );
                    return ExitCode::from(2);
                };
                config_opt = Some(PathBuf::from(v));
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
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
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

    let Some(group_name) = group else {
        let _ = writeln!(err, "backfill: --group is required");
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
    let resolved = match resolve_nntp_for_cli(
        config_opt.as_deref(),
        &db,
        &server_name,
        endpoint_opt.as_deref(),
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "backfill: {e}");
            return ExitCode::FAILURE;
        }
    };

    let cfg = BackfillConfig {
        endpoint: resolved.endpoint(),
        server_name: resolved.server_name,
        group: group_name,
        count: count.unwrap_or(0),
        refetch_forgotten,
        over_batch_size: batch,
        max_in_flight: nnus_nntp::MAX_IN_FLIGHT_DEFAULT,
        connect: Some(resolved.connect),
        auth: resolved.auth,
        pool: None,
    };

    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "backfill: {e}");
            return ExitCode::FAILURE;
        }
    };
    let writer = match StoreWriter::open(&db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "backfill: {e}");
            return ExitCode::FAILURE;
        }
    };
    let readers = StoreReaderPool::new(db.clone(), 4);
    let res =
        rt.block_on(backfill_nntp_group(&writer, &readers, &cfg));
    let _ = writer.shutdown();
    let report = match res {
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
                "backfill group={} rows={} restored_forgotten={} ",
                "server_gone={} new_ov_low={:?} reached_srv_low={}"
            ),
            report.group,
            report.rows_fetched,
            report.restored_forgotten,
            report.server_gone_marked,
            report.new_ov_low,
            report.reached_srv_low,
        );
    }
    ExitCode::SUCCESS
}

fn resolve_cache_dir(
    explicit: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
    Ok(xdg.cache_pack_dir)
}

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
    let mut i = 0usize;

    while i < args.len() {
        match args[i].as_str() {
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
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "fetch: --group requires a group name"
                    );
                    return ExitCode::from(2);
                };
                group = Some(v.clone());
            }
            "--recent" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "fetch: --recent requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => {
                        selector = Some(FetchSelector::Recent(n));
                    }
                    _ => {
                        let _ = writeln!(
                            err,
                            "fetch: invalid --recent '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--aids" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "fetch: --aids requires comma-separated IDs"
                    );
                    return ExitCode::from(2);
                };
                let mut aids = Vec::new();
                for part in v.split(',') {
                    match part.trim().parse::<i64>() {
                        Ok(id) if id > 0 => aids.push(Aid::new(id)),
                        _ => {
                            let _ = writeln!(
                                err,
                                "fetch: invalid aid '{part}'"
                            );
                            return ExitCode::from(2);
                        }
                    }
                }
                selector = Some(FetchSelector::Aids(aids));
            }
            "--server" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "fetch: --server requires a name"
                    );
                    return ExitCode::from(2);
                };
                server_opt = Some(v.clone());
            }
            "--endpoint" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "fetch: --endpoint requires HOST:PORT"
                    );
                    return ExitCode::from(2);
                };
                endpoint_opt = Some(v.clone());
            }
            "--config" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "fetch: --config requires a path"
                    );
                    return ExitCode::from(2);
                };
                config_opt = Some(PathBuf::from(v));
            }
            "--cache-dir" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "fetch: --cache-dir requires a path"
                    );
                    return ExitCode::from(2);
                };
                cache_dir = Some(PathBuf::from(v));
            }
            "--dict" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "fetch: --dict requires a path"
                    );
                    return ExitCode::from(2);
                };
                dict_path = Some(PathBuf::from(v));
            }
            "--conns" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "fetch: --conns requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => conns_opt = Some(n),
                    _ => {
                        let _ = writeln!(
                            err,
                            "fetch: invalid --conns '{v}'"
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
                        "fetch: --batch requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => batch = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "fetch: invalid --batch '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ =
                        writeln!(err, "fetch: --db requires a path");
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            other => {
                let _ =
                    writeln!(err, "fetch: unknown option '{other}'");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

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
    let writer = match StoreWriter::open(&db) {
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

/// Dispatch `nnusctl refer` (`AID`, `--thread AID`, or `--mid MID`).
pub(crate) fn run_refer(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut aid: Option<Aid> = None;
    let mut depth: Option<ReferDepth> = None;
    let mut thread_mode = false;
    let mut mid_spec: Option<String> = None;
    let mut group_scope: Option<String> = None;
    let mut limit = DEFAULT_REFER_THREAD_LIMIT;
    let mut server_opt: Option<String> = None;
    let mut endpoint_opt: Option<String> = None;
    let mut config_opt: Option<PathBuf> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut cache_dir: Option<PathBuf> = None;
    let mut dict_path: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0usize;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl refer ",
                        "(AID [--parent [N] | --root] | ",
                        "--thread AID [--group GROUP] [--limit N] | ",
                        "--mid MID) ",
                        "[--server NAME] [--endpoint HOST:PORT] ",
                        "[--config FILE] [--cache-dir DIR] ",
                        "[--dict FILE] [--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--root" => depth = Some(ReferDepth::Root),
            "--thread" => {
                thread_mode = true;
                if let Some(next) = args.get(i + 1)
                    && !next.starts_with('-')
                    && aid.is_none()
                {
                    match next.parse::<i64>() {
                        Ok(n) if n > 0 => {
                            i += 1;
                            aid = Some(Aid::new(n));
                        }
                        _ => {
                            let _ = writeln!(
                                err,
                                "refer: invalid --thread aid '{next}'"
                            );
                            return ExitCode::from(2);
                        }
                    }
                }
            }
            "--mid" => {
                i += 1;
                let Some(v) =
                    args.get(i).filter(|v| !v.trim().is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "refer: --mid requires a Message-ID"
                    );
                    return ExitCode::from(2);
                };
                mid_spec = Some(v.clone());
            }
            "--group" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "refer: --group requires a group name"
                    );
                    return ExitCode::from(2);
                };
                group_scope = Some(v.clone());
            }
            "--limit" => {
                i += 1;
                let Some(v) = args
                    .get(i)
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|&n| n > 0)
                else {
                    let _ = writeln!(
                        err,
                        "refer: --limit requires a positive integer"
                    );
                    return ExitCode::from(2);
                };
                limit = v;
            }
            "--parent" => {
                if let Some(next) = args.get(i + 1)
                    && !next.starts_with('-')
                {
                    match next.parse::<usize>() {
                        Ok(n) if n > 0 => {
                            i += 1;
                            depth = Some(ReferDepth::Parent(n));
                        }
                        _ => {
                            let _ = writeln!(
                                err,
                                "refer: invalid --parent '{next}'"
                            );
                            return ExitCode::from(2);
                        }
                    }
                } else {
                    depth = Some(ReferDepth::Parent(1));
                }
            }
            "--server" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "refer: --server requires a name"
                    );
                    return ExitCode::from(2);
                };
                server_opt = Some(v.clone());
            }
            "--endpoint" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "refer: --endpoint requires HOST:PORT"
                    );
                    return ExitCode::from(2);
                };
                endpoint_opt = Some(v.clone());
            }
            "--config" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "refer: --config requires a path"
                    );
                    return ExitCode::from(2);
                };
                config_opt = Some(PathBuf::from(v));
            }
            "--cache-dir" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "refer: --cache-dir requires a path"
                    );
                    return ExitCode::from(2);
                };
                cache_dir = Some(PathBuf::from(v));
            }
            "--dict" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "refer: --dict requires a path"
                    );
                    return ExitCode::from(2);
                };
                dict_path = Some(PathBuf::from(v));
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ =
                        writeln!(err, "refer: --db requires a path");
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            other if !other.starts_with('-') && aid.is_none() => {
                match other.parse::<i64>() {
                    Ok(n) if n > 0 => aid = Some(Aid::new(n)),
                    _ => {
                        let _ = writeln!(
                            err,
                            "refer: invalid aid '{other}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            other => {
                let _ =
                    writeln!(err, "refer: unknown option '{other}'");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    if mid_spec.is_some()
        && (thread_mode || depth.is_some() || aid.is_some())
    {
        let _ = writeln!(
            err,
            "refer: --mid cannot be combined with AID or --thread"
        );
        return ExitCode::from(2);
    }
    if thread_mode && depth.is_some() {
        let _ = writeln!(
            err,
            "refer: --thread cannot be combined with --parent/--root"
        );
        return ExitCode::from(2);
    }

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "refer: {e}");
            return ExitCode::FAILURE;
        }
    };
    let cdir = match resolve_cache_dir(cache_dir.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "refer: {e}");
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
            let _ = writeln!(err, "refer: {e}");
            return ExitCode::FAILURE;
        }
    };
    let endpoint = resolved.endpoint();
    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "refer: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(mid) = mid_spec {
        let cfg = ReferArticleConfig {
            endpoint,
            mid,
            cache_dir: cdir,
            dict_path,
            now_secs: None,
            connect: Some(resolved.connect),
            auth: resolved.auth,
            pool: None,
        };
        let writer = match StoreWriter::open(&db) {
            Ok(w) => w,
            Err(e) => {
                let _ = writeln!(err, "refer: {e}");
                return ExitCode::FAILURE;
            }
        };
        let readers = StoreReaderPool::new(db.clone(), 4);
        let res = rt.block_on(refer_article(&writer, &readers, &cfg));
        let _ = writer.shutdown();
        let report = match res {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "refer: {e}");
                return ExitCode::FAILURE;
            }
        };
        if json {
            if let Err(e) =
                serde_json::to_writer_pretty(&mut *out, &report)
            {
                let _ = writeln!(err, "refer: {e}");
                return ExitCode::FAILURE;
            }
            let _ = writeln!(out);
        } else {
            let _ = writeln!(
                out,
                concat!(
                    "refer mid={} aid={:?} found={} ",
                    "already_local={} fetched={} absent={} ",
                    "invariants_ok={}"
                ),
                report.mid,
                report.aid,
                report.found,
                report.already_local,
                report.fetched,
                report.remote_absent,
                report.invariants_ok,
            );
        }
        return if report.invariants_ok
            && report.audit.is_strictly_readonly()
        {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    let Some(target_aid) = aid else {
        let _ = writeln!(err, "refer: AID or --mid is required");
        return ExitCode::from(2);
    };

    if thread_mode {
        let cfg = ReferThreadConfig {
            endpoint,
            aid: target_aid,
            group: group_scope,
            limit,
            cache_dir: cdir,
            dict_path,
            now_secs: None,
            connect: Some(resolved.connect),
            auth: resolved.auth,
            pool: None,
        };
        let writer = match StoreWriter::open(&db) {
            Ok(w) => w,
            Err(e) => {
                let _ = writeln!(err, "refer: {e}");
                return ExitCode::FAILURE;
            }
        };
        let readers = StoreReaderPool::new(db.clone(), 4);
        let res = rt.block_on(refer_thread(&writer, &readers, &cfg));
        let _ = writer.shutdown();
        let report = match res {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "refer: {e}");
                return ExitCode::FAILURE;
            }
        };
        if json {
            if let Err(e) =
                serde_json::to_writer_pretty(&mut *out, &report)
            {
                let _ = writeln!(err, "refer: {e}");
                return ExitCode::FAILURE;
            }
            let _ = writeln!(out);
        } else {
            let _ = writeln!(
                out,
                concat!(
                    "refer thread start={} root={} total={} ",
                    "referred={} absent={} truncated={} ",
                    "invariants_ok={}"
                ),
                report.start_aid,
                report.root_aid,
                report.thread_articles,
                report.referred,
                report.marked_absent,
                report.truncated,
                report.invariants_ok,
            );
        }
        return if report.invariants_ok
            && report.audit.is_strictly_readonly()
        {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    let cfg = ReferConfig {
        endpoint,
        aid: target_aid,
        depth: depth.unwrap_or(ReferDepth::Root),
        cache_dir: cdir,
        dict_path,
        now_secs: None,
        connect: Some(resolved.connect),
        auth: resolved.auth,
        pool: None,
    };

    let writer = match StoreWriter::open(&db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "refer: {e}");
            return ExitCode::FAILURE;
        }
    };
    let readers = StoreReaderPool::new(db.clone(), 4);
    let res = rt.block_on(refer_ancestors(&writer, &readers, &cfg));
    let _ = writer.shutdown();
    let report = match res {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "refer: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "refer: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "refer aid={} referred={} absent={} ",
                "cooldown_skip={} overrides={} rounds={} ",
                "invariants_ok={}"
            ),
            report.start_aid,
            report.referred,
            report.marked_absent,
            report.skipped_cooldown,
            report.provisional_overrides,
            report.rounds,
            report.invariants_ok,
        );
    }
    if report.invariants_ok && report.audit.is_strictly_readonly() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Dispatch `nnusctl bench nntp|mime ...`.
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
                    "Usage:\n",
                    "  nnusctl bench nntp HOST:PORT --read-only ",
                    "--suite overview|bodies|refer [--group GROUP] ",
                    "[--limit N] [--dict FILE] [--conns N] ",
                    "[--batch N] [--json]\n",
                    "  nnusctl bench mime DIR [--json]"
                )
            );
            ExitCode::SUCCESS
        }
        Some("nntp") => run_bench_nntp(&args[1..], out, err),
        Some("mime") => {
            crate::show::run_bench_mime(&args[1..], out, err)
        }
        Some(other) => {
            let _ = writeln!(
                err,
                concat!(
                    "bench: unknown target '{}' ",
                    "(expected 'nntp' or 'mime')"
                ),
                other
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
    let mut group: Option<String> = None;
    let mut limit: Option<usize> = None;
    let mut dict_path: Option<PathBuf> = None;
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
                        "--read-only --suite overview|bodies|refer ",
                        "[--group GROUP] [--limit N] [--dict FILE] ",
                        "[--conns N] [--batch N] [--json]"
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
            "--group" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --group requires a group name"
                    );
                    return ExitCode::from(2);
                };
                group = Some(v.clone());
            }
            "--limit" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --limit requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => limit = Some(n),
                    _ => {
                        let _ = writeln!(
                            err,
                            "bench nntp: invalid --limit '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--dict" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "bench nntp: --dict requires a path"
                    );
                    return ExitCode::from(2);
                };
                dict_path = Some(PathBuf::from(v));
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

    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "bench nntp: {e}");
            return ExitCode::FAILURE;
        }
    };

    match suite.as_deref() {
        Some("overview") => {
            let report =
                match rt.block_on(bench_nntp_overview_readonly(
                    &ep,
                    group.as_deref(),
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
                        "nntp overview bench endpoint={} groups={} ",
                        "rows={} secs={:.3} rate={:.0} rows/s ",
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
        Some("bodies") => {
            let work = env::temp_dir().join(format!(
                "nnus-body-bench-{}",
                std::process::id()
            ));
            let _ = fs::create_dir_all(&work);
            let db_path = work.join("meta.sqlite");
            let cache_dir = work.join("cache");
            let writer = match StoreWriter::open(&db_path) {
                Ok(w) => w,
                Err(e) => {
                    let _ = fs::remove_dir_all(&work);
                    let _ = writeln!(err, "bench nntp: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let res = rt.block_on(bench_nntp_bodies_readonly(
                &writer,
                &ep,
                group.as_deref(),
                limit,
                &cache_dir,
                dict_path.as_deref(),
                conns,
            ));
            let _ = writer.shutdown();
            let _ = fs::remove_dir_all(&work);
            let report = match res {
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
                        "nntp bodies bench endpoint={} groups={} ",
                        "articles={} secs={:.2} rate={:.0} art/s ",
                        "throughput={:.1} MiB/s readonly={}"
                    ),
                    report.endpoint,
                    report.groups,
                    report.articles,
                    report.secs,
                    report.articles_per_sec,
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
        Some("refer") => {
            let samples = limit.unwrap_or(200);
            let report = match rt.block_on(bench_nntp_refer_readonly(
                &ep,
                group.as_deref(),
                samples,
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
                        "nntp refer bench endpoint={} samples={} ",
                        "found={} p50={:.3}ms p95={:.3}ms ",
                        "p99={:.3}ms readonly={}"
                    ),
                    report.endpoint,
                    report.samples,
                    report.found,
                    report.p50_ms,
                    report.p95_ms,
                    report.p99_ms,
                    report.strictly_readonly,
                );
            }
            if report.strictly_readonly {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        _ => {
            let _ = writeln!(
                err,
                concat!(
                    "bench nntp: --suite must be one of ",
                    "'overview', 'bodies', or 'refer'"
                )
            );
            ExitCode::from(2)
        }
    }
}
