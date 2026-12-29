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

//! `nnusctl sync` and `nnusctl backfill` overview subcommands.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nnus_core::{GroupId, ServerKind, XdgPaths};
use nnus_store::{
    BUILTIN_FEEDS_SERVER, StoreReader, StoreReaderPool,
};
use nnus_sync::{
    BackfillConfig, DEFAULT_FEED_POLL_CONCURRENCY, FeedHttpClient,
    SyncConfig, backfill_nntp_group, poll_feeds_concurrent,
    resolve_imap_server, resolve_maildir_server, sync_imap_server,
    sync_maildir_server, sync_nntp_overviews,
};

use crate::args::{ArgCursor, next_opt, take_opt, usage_error};
use crate::server::{
    load_runtime, resolve_db_path, resolve_nntp_for_cli,
};

/// Build a multi-threaded Tokio runtime for high-throughput CLI
/// NNTP synchronization and fetch subcommands.
pub(crate) fn build_runtime()
-> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to start tokio runtime: {e}"))
}

/// Resolve the `.nnpk` cache pack directory from an explicit CLI
/// override or XDG defaults.
pub(crate) fn resolve_cache_dir(
    explicit: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
    Ok(xdg.cache_pack_dir)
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
    let mut cache_dir_opt: Option<PathBuf> = None;
    let mut conns_opt: Option<usize> = None;
    let mut depth_opt: Option<u64> = None;
    let mut batch = 1_000u32;
    let mut json = false;
    let mut cur = ArgCursor::new("sync", args);

    loop {
        match next_opt!(cur, err) {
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
                server_name =
                    take_opt!(cur.non_empty("--server"), err)
                        .to_owned();
            }
            "--group" => {
                group = Some(
                    take_opt!(cur.non_empty("--group"), err)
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
            "--overview-depth" => {
                depth_opt = Some(take_opt!(
                    cur.parse("--overview-depth"),
                    err
                ));
            }
            "--db" => {
                db_path = Some(take_opt!(cur.path("--db"), err));
            }
            "--cache-dir" => {
                cache_dir_opt =
                    Some(take_opt!(cur.path("--cache-dir"), err));
            }
            "--conns" => {
                conns_opt = Some(take_opt!(
                    cur.parse_positive_usize("--conns"),
                    err
                ));
            }
            "--batch" => {
                let n: u32 = take_opt!(cur.parse("--batch"), err);
                if n == 0 {
                    return usage_error(
                        err,
                        "sync: --batch must be positive",
                    );
                }
                batch = n;
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return ExitCode::FAILURE;
        }
    };

    if endpoint_opt.is_none()
        && let Some(code) = try_run_maildir_sync(
            config_opt.as_deref(),
            db_path.as_deref(),
            &db,
            &server_name,
            group.as_deref(),
            json,
            out,
            err,
        )
    {
        return code;
    }

    if endpoint_opt.is_none()
        && let Some(code) = try_run_feed_sync(
            db_path.as_deref(),
            &db,
            cache_dir_opt.as_deref(),
            &server_name,
            group.as_deref(),
            json,
            out,
            err,
        )
    {
        return code;
    }

    if endpoint_opt.is_none()
        && let Some(code) = try_run_imap_sync(
            config_opt.as_deref(),
            db_path.as_deref(),
            &db,
            &server_name,
            group.as_deref(),
            depth_opt,
            json,
            out,
            err,
        )
    {
        return code;
    }

    if !overview {
        let _ = writeln!(err, "sync: --overview is required");
        return ExitCode::from(2);
    }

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

    let writer =
        match crate::lock::open_writer(db_path.as_deref(), &db) {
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

#[expect(
    clippy::too_many_arguments,
    reason = "CLI dispatch context for Maildir sync"
)]
fn try_run_maildir_sync(
    config_opt: Option<&Path>,
    explicit_db: Option<&Path>,
    db: &Path,
    server_name: &str,
    group: Option<&str>,
    json: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Option<ExitCode> {
    let runtime = match load_runtime(config_opt) {
        Ok((_, _, rt)) => rt,
        Err(_) => return None,
    };
    let in_cfg = runtime
        .config()
        .servers
        .get(server_name)
        .is_some_and(|s| s.kind == ServerKind::Maildir);
    let db_cfg = if !in_cfg && db.exists() {
        StoreReader::open(db)
            .ok()
            .and_then(|r| {
                r.server_by_name(server_name).ok().flatten()
            })
            .filter(|s| s.kind == "maildir")
            .map(|s| s.config)
    } else {
        None
    };
    if !in_cfg && db_cfg.is_none() {
        return None;
    }

    let resolved = match resolve_maildir_server(
        &runtime,
        server_name,
        db_cfg.as_deref(),
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    let writer = match crate::lock::open_writer(explicit_db, db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    let reader = match StoreReader::open(db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writer.shutdown();
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    let res = sync_maildir_server(
        &writer, &reader, &resolved, group, false,
    );
    let _ = writer.shutdown();

    let report = match res {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "synced maildir server={} scanned={} skipped={} ",
                "added={} updated={} removed={}"
            ),
            report.server,
            report.groups_scanned,
            report.groups_skipped,
            report.added,
            report.updated,
            report.removed
        );
    }
    Some(ExitCode::SUCCESS)
}

#[derive(Debug, serde::Serialize)]
struct FeedSyncCliReport {
    server: String,
    polled: usize,
    not_modified: usize,
    added: usize,
    updated: usize,
    failed: usize,
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI dispatch context for RSS/Atom/JSON Feed sync"
)]
fn try_run_feed_sync(
    explicit_db: Option<&Path>,
    db: &Path,
    cache_dir_opt: Option<&Path>,
    server_name: &str,
    group: Option<&str>,
    json: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Option<ExitCode> {
    let is_feeds = server_name == BUILTIN_FEEDS_SERVER
        || (db.exists()
            && StoreReader::open(db)
                .ok()
                .and_then(|r| {
                    r.server_by_name(server_name).ok().flatten()
                })
                .is_some_and(|s| s.kind == "feed"));
    if !is_feeds {
        return None;
    }

    let cache_dir = match resolve_cache_dir(cache_dir_opt) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    let writer = match crate::lock::open_writer(explicit_db, db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    let reader = match StoreReader::open(db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writer.shutdown();
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    let rows = match reader.list_feed_groups() {
        Ok(r) => r,
        Err(e) => {
            drop(reader);
            let _ = writer.shutdown();
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    drop(reader);

    let gids: Vec<GroupId> = rows
        .into_iter()
        .filter(|r| group.is_none_or(|want| r.name == want))
        .map(|r| r.group_id)
        .collect();
    let pool = StoreReaderPool::new(db.to_path_buf(), 4);
    let client = FeedHttpClient::new();
    let outcomes = rt.block_on(poll_feeds_concurrent(
        &writer,
        &pool,
        &client,
        &cache_dir,
        &gids,
        true,
        DEFAULT_FEED_POLL_CONCURRENCY,
    ));
    let _ = writer.shutdown();

    let mut report = FeedSyncCliReport {
        server: server_name.to_owned(),
        polled: outcomes.len(),
        not_modified: 0,
        added: 0,
        updated: 0,
        failed: 0,
    };
    for res in outcomes {
        match res {
            Ok(rep) => {
                if rep.not_modified {
                    report.not_modified += 1;
                }
                report.added += rep.added;
                report.updated += rep.updated;
            }
            Err((gid, e)) => {
                report.failed += 1;
                let _ = writeln!(
                    err,
                    "sync: feed {} failed: {e}",
                    gid.get()
                );
            }
        }
    }

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "synced feeds server={} polled={} ",
                "not_modified={} added={} updated={} failed={}"
            ),
            report.server,
            report.polled,
            report.not_modified,
            report.added,
            report.updated,
            report.failed
        );
    }
    if report.failed == 0 {
        Some(ExitCode::SUCCESS)
    } else {
        Some(ExitCode::FAILURE)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "CLI dispatch context for IMAP sync"
)]
fn try_run_imap_sync(
    config_opt: Option<&Path>,
    explicit_db: Option<&Path>,
    db: &Path,
    server_name: &str,
    group: Option<&str>,
    depth_opt: Option<u64>,
    json: bool,
    out: &mut impl Write,
    err: &mut impl Write,
) -> Option<ExitCode> {
    let runtime = match load_runtime(config_opt) {
        Ok((_, _, rt)) => rt,
        Err(_) => return None,
    };
    let in_cfg = runtime
        .config()
        .servers
        .get(server_name)
        .is_some_and(|s| s.kind == ServerKind::Imap);
    let db_cfg = if !in_cfg && db.exists() {
        StoreReader::open(db)
            .ok()
            .and_then(|r| {
                r.server_by_name(server_name).ok().flatten()
            })
            .filter(|s| s.kind == "imap")
            .map(|s| s.config)
    } else {
        None
    };
    if !in_cfg && db_cfg.is_none() {
        return None;
    }

    let resolved = match resolve_imap_server(
        &runtime,
        server_name,
        db_cfg.as_deref(),
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    let writer = match crate::lock::open_writer(explicit_db, db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    let readers = StoreReaderPool::new(db.to_path_buf(), 4);
    let res = rt.block_on(sync_imap_server(
        &writer, &readers, &resolved, None, group, depth_opt,
    ));
    let _ = writer.shutdown();
    let report = match res {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
    };
    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "sync: {e}");
            return Some(ExitCode::FAILURE);
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "synced imap server={} mailboxes={} added={} ",
                "reused={} flags_updated={} vanished={}"
            ),
            report.server,
            report.mailboxes_synced,
            report.added,
            report.bodies_reused,
            report.flags_updated,
            report.vanished,
        );
    }
    Some(ExitCode::SUCCESS)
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
    let mut cur = ArgCursor::new("backfill", args);

    loop {
        match next_opt!(cur, err) {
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
                group = Some(
                    take_opt!(cur.non_empty("--group"), err)
                        .to_owned(),
                );
            }
            "--count" => {
                count = Some(take_opt!(cur.parse("--count"), err));
            }
            "--server" => {
                server_name =
                    take_opt!(cur.non_empty("--server"), err)
                        .to_owned();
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
            "--batch" => {
                let n: u32 = take_opt!(cur.parse("--batch"), err);
                if n == 0 {
                    return usage_error(
                        err,
                        "backfill: --batch must be positive",
                    );
                }
                batch = n;
            }
            "--db" => {
                db_path = Some(take_opt!(cur.path("--db"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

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
    let writer =
        match crate::lock::open_writer(db_path.as_deref(), &db) {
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
