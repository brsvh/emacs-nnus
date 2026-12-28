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

//! CLI handlers for `nnusctl expire` and `nnusctl compact`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nnus_core::{GroupId, XdgPaths};
use nnus_pack::Pool;
use nnus_store::{LEVEL_KILLED, StoreReader};
use nnus_sync::{
    CompactConfig, ExpireConfig, compact_pool, load_config_file,
    run_local_expiry,
};

use crate::args::{ArgCursor, next_opt, take_opt, usage_error};

fn resolve_db_and_dirs(
    explicit_db: Option<PathBuf>,
    explicit_cache: Option<PathBuf>,
    explicit_persistent: Option<PathBuf>,
    explicit_config: Option<PathBuf>,
) -> Result<(PathBuf, PathBuf, PathBuf, PathBuf), String> {
    let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
    let db =
        explicit_db.clone().unwrap_or_else(|| xdg.meta_db.clone());
    let base = explicit_db
        .as_deref()
        .and_then(Path::parent)
        .filter(|p| !p.as_os_str().is_empty());
    let cache_dir = explicit_cache.unwrap_or_else(|| {
        base.map_or_else(
            || xdg.cache_pack_dir.clone(),
            |b| b.join("cache"),
        )
    });
    let persistent_dir = explicit_persistent.unwrap_or_else(|| {
        base.map_or_else(
            || xdg.persistent_dir.clone(),
            |b| b.join("persistent"),
        )
    });
    let config_file = explicit_config.unwrap_or(xdg.config_file);
    Ok((db, cache_dir, persistent_dir, config_file))
}

/// Run `nnusctl expire`.
pub(crate) fn run_expire(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut db_opt: Option<PathBuf> = None;
    let mut cache_opt: Option<PathBuf> = None;
    let mut cfg_opt: Option<PathBuf> = None;
    let mut groups: Vec<String> = Vec::new();
    let mut now = false;
    let mut compact = true;
    let mut forget_headers = false;
    let mut json_out = false;

    let mut cur = ArgCursor::new("expire", args);
    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl expire [--group NAME]... ",
                        "[--all] [--now] [--no-compact] ",
                        "[--forget-headers] [--db FILE] ",
                        "[--cache-dir DIR] [--config FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--db" => db_opt = Some(take_opt!(cur.path("--db"), err)),
            "--cache-dir" => {
                cache_opt =
                    Some(take_opt!(cur.path("--cache-dir"), err));
            }
            "--config" => {
                cfg_opt = Some(take_opt!(cur.path("--config"), err));
            }
            "--group" => {
                groups.push(
                    take_opt!(cur.non_empty("--group"), err)
                        .to_owned(),
                );
            }
            "--all" => groups.clear(),
            "--now" => now = true,
            "--no-compact" => compact = false,
            "--forget-headers" => forget_headers = true,
            "--json" => json_out = true,
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let explicit_db = db_opt.clone();
    let (db_path, cache_dir, _, cfg_path) =
        match resolve_db_and_dirs(db_opt, cache_opt, None, cfg_opt) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(err, "expire: {e}");
                return ExitCode::from(1);
            }
        };

    let cfg = match load_config_file(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            let _ = writeln!(err, "expire: config error: {e}");
            return ExitCode::from(1);
        }
    };

    let writer = match crate::lock::open_writer_with_pack_repair(
        explicit_db.as_deref(),
        &db_path,
    ) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "expire: store open failed: {e}");
            return ExitCode::from(1);
        }
    };
    let reader = match StoreReader::open(&db_path) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "expire: reader open failed: {e}");
            let _ = writer.shutdown();
            return ExitCode::from(1);
        }
    };

    let mut target_gids = Vec::new();
    if !groups.is_empty() {
        let all = match reader.group_list(LEVEL_KILLED, false) {
            Ok(v) => v,
            Err(e) => {
                let _ =
                    writeln!(err, "expire: group list failed: {e}");
                let _ = writer.shutdown();
                return ExitCode::from(1);
            }
        };
        for name in &groups {
            let Some(found) = all.iter().find(|g| g.name == *name)
            else {
                let _ =
                    writeln!(err, "expire: group '{name}' not found");
                let _ = writer.shutdown();
                return ExitCode::from(1);
            };
            target_gids.push(GroupId::new(found.id));
        }
    }

    let eff_cache = reader
        .cache_pack_dir_hint()
        .ok()
        .flatten()
        .unwrap_or(cache_dir);

    let report = match run_local_expiry(
        &writer,
        &reader,
        &ExpireConfig {
            groups: target_gids,
            now,
            compact,
            forget_headers,
            cache_dir: eff_cache,
            agent: cfg.agent,
            now_secs: None,
            cancel: None,
        },
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "expire: {e}");
            let _ = writer.shutdown();
            return ExitCode::from(1);
        }
    };
    let _ = writer.shutdown();

    if json_out {
        if let Ok(s) = serde_json::to_string_pretty(&report) {
            let _ = writeln!(out, "{s}");
        }
    } else {
        let _ = writeln!(
            out,
            concat!(
                "expired {} bodies, forgot {} headers across {} ",
                "groups (compacted {}, deleted {}, reclaimed {} B)"
            ),
            report.bodies_expired,
            report.headers_forgotten,
            report.groups,
            report.compaction.packs_compacted,
            report.compaction.packs_deleted,
            report.compaction.bytes_reclaimed
        );
    }
    ExitCode::SUCCESS
}

/// Run `nnusctl compact`.
pub(crate) fn run_compact(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut db_opt: Option<PathBuf> = None;
    let mut cache_opt: Option<PathBuf> = None;
    let mut pers_opt: Option<PathBuf> = None;
    let mut pool = Pool::Cache;
    let mut level: Option<i32> = None;
    let mut force = false;
    let mut json_out = false;

    let mut cur = ArgCursor::new("compact", args);
    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl compact ",
                        "[--cache | --persistent] [--level N] ",
                        "[--force] [--db FILE] [--cache-dir DIR] ",
                        "[--persistent-dir DIR] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--cache" => pool = Pool::Cache,
            "--persistent" => pool = Pool::Persistent,
            "--force" => force = true,
            "--json" => json_out = true,
            "--level" => {
                let lv: i32 = take_opt!(cur.parse("--level"), err);
                if !(1..=22).contains(&lv) {
                    return usage_error(
                        err,
                        "compact: --level must be in 1..=22",
                    );
                }
                level = Some(lv);
            }
            "--db" => db_opt = Some(take_opt!(cur.path("--db"), err)),
            "--cache-dir" => {
                cache_opt =
                    Some(take_opt!(cur.path("--cache-dir"), err));
            }
            "--persistent-dir" => {
                pers_opt = Some(take_opt!(
                    cur.path("--persistent-dir"),
                    err
                ));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let explicit_db = db_opt.clone();
    let (db_path, cache_dir, pers_dir, _) = match resolve_db_and_dirs(
        db_opt, cache_opt, pers_opt, None,
    ) {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(err, "compact: {e}");
            return ExitCode::from(1);
        }
    };

    let writer = match crate::lock::open_writer_with_pack_repair(
        explicit_db.as_deref(),
        &db_path,
    ) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "compact: store open failed: {e}");
            return ExitCode::from(1);
        }
    };
    let reader = match StoreReader::open(&db_path) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "compact: reader open failed: {e}");
            let _ = writer.shutdown();
            return ExitCode::from(1);
        }
    };

    let pool_dir = match pool {
        Pool::Cache => reader
            .cache_pack_dir_hint()
            .ok()
            .flatten()
            .unwrap_or(cache_dir),
        Pool::Persistent => pers_dir,
    };

    let report = match compact_pool(
        &writer,
        &reader,
        &CompactConfig {
            pool,
            pool_dir,
            level,
            force,
            now_secs: None,
            cancel: None,
        },
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "compact: {e}");
            let _ = writer.shutdown();
            return ExitCode::from(1);
        }
    };
    let _ = writer.shutdown();

    if json_out {
        if let Ok(s) = serde_json::to_string_pretty(&report) {
            let _ = writeln!(out, "{s}");
        }
    } else {
        let _ = writeln!(
            out,
            concat!(
                "compacted {} packs, deleted {}, moved {} records ",
                "(reclaimed {} B, copied {} B, wa={:.2})"
            ),
            report.packs_compacted,
            report.packs_deleted,
            report.records_moved,
            report.bytes_reclaimed,
            report.bytes_copied,
            report.write_amplification
        );
    }
    ExitCode::SUCCESS
}
