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

//! `nnusctl maildir` lossless export and import subcommands.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use nnus_core::{GroupId, XdgPaths};
use nnus_pack::Pool;
use nnus_store::{BUILTIN_LOCAL_SERVER, StoreReader};
use nnus_sync::{
    MaildirImportOptions, export_group_to_maildir,
    import_maildir_to_pack,
};

use crate::args::{ArgCursor, next_opt, take_opt, usage_error};
use crate::lock::open_writer;
use crate::server::resolve_db_path;

/// Dispatch `nnusctl maildir <export|import> [OPTIONS]`.
pub(crate) fn run_maildir(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") | None => {
            print_maildir_help(out);
            ExitCode::SUCCESS
        }
        Some("export") => run_export(&args[1..], out, err),
        Some("import") => run_import(&args[1..], out, err),
        Some(other) => {
            let _ = writeln!(
                err,
                "maildir: unknown subcommand '{other}'"
            );
            ExitCode::from(2)
        }
    }
}

fn print_maildir_help(out: &mut impl Write) {
    let _ = writeln!(out, "Usage: nnusctl maildir COMMAND [OPTIONS]");
    let _ = writeln!(out);
    let _ = writeln!(out, "Commands:");
    let _ = writeln!(
        out,
        concat!(
            "  export   export a group to standard Maildir ",
            "(atomic tmp/ -> cur/)"
        )
    );
    let _ = writeln!(
        out,
        concat!(
            "  import   import a Maildir folder into local .nnpk ",
            "and meta.sqlite"
        )
    );
}

fn resolve_group_with_server(
    reader: &StoreReader,
    group_spec: &str,
    server_opt: Option<&str>,
) -> Result<(GroupId, String), String> {
    if let Some(srv) = server_opt {
        let groups = reader
            .group_list(nnus_store::LEVEL_KILLED, false)
            .map_err(|e| e.to_string())?;
        if let Some(found) = groups
            .into_iter()
            .find(|g| g.server_name == srv && g.name == group_spec)
        {
            return Ok((GroupId::new(found.id), found.name));
        }
        return Err(format!(
            "group '{group_spec}' not found on server '{srv}'"
        ));
    }
    let gid = reader
        .resolve_group(group_spec)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("group '{group_spec}' not found"))?;
    let name = reader
        .group_view_meta(gid)
        .map_err(|e| e.to_string())?
        .map_or_else(|| group_spec.to_owned(), |m| m.group_name);
    Ok((gid, name))
}

fn run_export(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut group_spec: Option<String> = None;
    let mut dest: Option<PathBuf> = None;
    let mut server_opt: Option<String> = None;
    let mut db_opt: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("maildir export", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl maildir export ",
                        "--group GROUP --dest DIR [--server NAME] ",
                        "[--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--group" => {
                group_spec = Some(
                    take_opt!(cur.non_empty("--group"), err)
                        .to_owned(),
                );
            }
            "--dest" => {
                dest = Some(take_opt!(cur.path("--dest"), err));
            }
            "--server" => {
                server_opt = Some(
                    take_opt!(cur.non_empty("--server"), err)
                        .to_owned(),
                );
            }
            "--db" => {
                db_opt = Some(take_opt!(cur.path("--db"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let Some(group) = group_spec else {
        return usage_error(
            err,
            "maildir export: --group is required",
        );
    };
    let Some(dest_dir) = dest else {
        return usage_error(
            err,
            "maildir export: --dest is required",
        );
    };

    let db = match resolve_db_path(db_opt.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "maildir export: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "maildir export: {e}");
            return ExitCode::FAILURE;
        }
    };
    let (gid, gname) = match resolve_group_with_server(
        &reader,
        &group,
        server_opt.as_deref(),
    ) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = writeln!(err, "maildir export: {e}");
            return ExitCode::FAILURE;
        }
    };

    let report = match export_group_to_maildir(
        &reader, gid, &gname, &dest_dir,
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "maildir export: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "maildir export: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            "exported={} skipped_no_body={} bytes={} dest={}",
            report.exported,
            report.skipped_no_body,
            report.total_bytes,
            report.dest.display()
        );
    }
    ExitCode::SUCCESS
}

fn run_import(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut src_opt: Option<PathBuf> = None;
    let mut group_opt: Option<String> = None;
    let mut server_name = BUILTIN_LOCAL_SERVER.to_owned();
    let mut pool = Pool::Persistent;
    let mut consume = false;
    let mut db_opt: Option<PathBuf> = None;
    let mut cache_dir_opt: Option<PathBuf> = None;
    let mut persistent_dir_opt: Option<PathBuf> = None;
    let mut dict_opt: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("maildir import", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl maildir import ",
                        "--src DIR --group GROUP [--server NAME] ",
                        "[--pool persistent|cache] [--consume] ",
                        "[--db FILE] [--persistent-dir DIR] ",
                        "[--cache-dir DIR] [--dict FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--consume" => consume = true,
            "--src" => {
                src_opt = Some(take_opt!(cur.path("--src"), err));
            }
            "--group" => {
                group_opt = Some(
                    take_opt!(cur.non_empty("--group"), err)
                        .to_owned(),
                );
            }
            "--server" => {
                server_name =
                    take_opt!(cur.non_empty("--server"), err)
                        .to_owned();
            }
            "--pool" => {
                let raw = take_opt!(cur.non_empty("--pool"), err);
                match raw {
                    "persistent" => pool = Pool::Persistent,
                    "cache" => pool = Pool::Cache,
                    other => {
                        return usage_error(
                            err,
                            format!(
                                concat!(
                                    "maildir import: invalid --pool ",
                                    "'{}' (expected 'persistent' or ",
                                    "'cache')"
                                ),
                                other
                            ),
                        );
                    }
                }
            }
            "--db" => {
                db_opt = Some(take_opt!(cur.path("--db"), err));
            }
            "--persistent-dir" => {
                persistent_dir_opt = Some(take_opt!(
                    cur.path("--persistent-dir"),
                    err
                ));
            }
            "--cache-dir" => {
                cache_dir_opt =
                    Some(take_opt!(cur.path("--cache-dir"), err));
            }
            "--dict" => {
                dict_opt = Some(take_opt!(cur.path("--dict"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let Some(src_dir) = src_opt else {
        return usage_error(err, "maildir import: --src is required");
    };
    let Some(group_name) = group_opt else {
        return usage_error(
            err,
            "maildir import: --group is required",
        );
    };

    let db = match resolve_db_path(db_opt.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "maildir import: {e}");
            return ExitCode::FAILURE;
        }
    };
    let (persistent_dir, cache_dir) = match resolve_pack_dirs(
        db_opt.as_deref(),
        persistent_dir_opt,
        cache_dir_opt,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = writeln!(err, "maildir import: {e}");
            return ExitCode::FAILURE;
        }
    };

    let writer = match open_writer(db_opt.as_deref(), &db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "maildir import: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writer.shutdown();
            let _ = writeln!(err, "maildir import: {e}");
            return ExitCode::FAILURE;
        }
    };

    let opts = MaildirImportOptions {
        src_dir,
        server_name,
        group_name,
        pool,
        persistent_dir,
        cache_dir,
        dict_path: dict_opt,
        consume,
    };
    let res = import_maildir_to_pack(&writer, &reader, &opts);
    let _ = writer.shutdown();

    let report = match res {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "maildir import: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "maildir import: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "imported={} consumed={} bytes={} pool={} ",
                "group={}"
            ),
            report.imported,
            report.consumed_files,
            report.total_bytes,
            report.pool,
            report.group
        );
    }
    ExitCode::SUCCESS
}

fn resolve_pack_dirs(
    explicit_db: Option<&std::path::Path>,
    pers_opt: Option<PathBuf>,
    cache_opt: Option<PathBuf>,
) -> Result<(PathBuf, PathBuf), String> {
    if let (Some(p), Some(c)) = (&pers_opt, &cache_opt) {
        return Ok((p.clone(), c.clone()));
    }
    if let Some(db) = explicit_db {
        let parent = db
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        return Ok((
            pers_opt.unwrap_or_else(|| parent.join("persistent")),
            cache_opt.unwrap_or_else(|| parent.join("cache")),
        ));
    }
    let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
    Ok((
        pers_opt.unwrap_or(xdg.persistent_dir),
        cache_opt.unwrap_or(xdg.cache_pack_dir),
    ))
}
