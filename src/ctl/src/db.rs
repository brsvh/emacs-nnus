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

//! `nnusctl db` and `nnusctl mark` SQLite store subcommands.

use std::fs::File;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use nnus_core::{GroupId, XdgPaths};
use nnus_store::{
    MarkOp, StoreReader, StoreWriter, parse_num_ranges,
    parse_overview_tsv_line,
};
use nnus_thread::import_and_stitch_overviews;
use serde::Serialize;

const DEFAULT_BATCH_SIZE: usize = 5000;

#[derive(Debug, Serialize)]
struct ImportTsvSummary {
    db: PathBuf,
    server: String,
    rows: usize,
    messages_inserted: usize,
    group_articles_inserted: usize,
    elapsed_secs: f64,
    rows_per_sec: f64,
}

/// Dispatch `nnusctl db <subcommand>`.
pub(crate) fn run_db(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") | None => {
            print_db_help(out);
            ExitCode::SUCCESS
        }
        Some("import-tsv") => run_import_tsv(&args[1..], out, err),
        Some("stats") => run_stats(&args[1..], out, err),
        Some("verify") => run_verify(&args[1..], out, err),
        Some(other) => {
            let _ = writeln!(
                err,
                "nnusctl db: unknown subcommand '{other}'"
            );
            ExitCode::from(2)
        }
    }
}

fn print_db_help(out: &mut impl Write) {
    let _ = writeln!(out, "Usage: nnusctl db COMMAND [OPTIONS]");
    let _ = writeln!(out);
    let _ = writeln!(out, "Commands:");
    let _ = writeln!(
        out,
        "  import-tsv  batch-import overview TSV into meta.sqlite"
    );
    let _ = writeln!(
        out,
        "  stats       show dbstat sizes, epochs, and global_marks"
    );
    let _ = writeln!(
        out,
        "  verify      check integrity, STRICT tables, and bitmaps"
    );
}

fn resolve_db_path(
    explicit: Option<&Path>,
) -> Result<PathBuf, String> {
    if let Some(p) = explicit {
        return Ok(p.to_path_buf());
    }
    let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
    Ok(xdg.meta_db)
}

fn run_import_tsv(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut tsv_path: Option<PathBuf> = None;
    let mut server_name: Option<String> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut batch_size = DEFAULT_BATCH_SIZE;
    let mut stitch = true;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl db import-tsv FILE ",
                        "--server NAME [--db FILE] [--batch N] ",
                        "[--no-stitch] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--no-stitch" => stitch = false,
            "--server" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "db import-tsv: --server requires a name"
                    );
                    return ExitCode::from(2);
                };
                server_name = Some(v.clone());
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "db import-tsv: --db requires a path"
                    );
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            "--batch" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "db import-tsv: --batch requires an integer"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => batch_size = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "db import-tsv: invalid batch '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            other
                if !other.starts_with('-') && tsv_path.is_none() =>
            {
                if other.is_empty() {
                    let _ = writeln!(
                        err,
                        "db import-tsv: FILE path cannot be empty"
                    );
                    return ExitCode::from(2);
                }
                tsv_path = Some(PathBuf::from(other));
            }
            other => {
                let _ = writeln!(
                    err,
                    "db import-tsv: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let (Some(tsv), Some(server)) = (tsv_path, server_name) else {
        let _ = writeln!(
            err,
            "db import-tsv: FILE and --server are required"
        );
        return ExitCode::from(2);
    };

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "db import-tsv: {e}");
            return ExitCode::FAILURE;
        }
    };

    let file = match File::open(&tsv) {
        Ok(f) => f,
        Err(e) => {
            let _ = writeln!(err, "db import-tsv: {e}");
            return ExitCode::FAILURE;
        }
    };

    let writer = match StoreWriter::open(&db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "db import-tsv: {e}");
            return ExitCode::FAILURE;
        }
    };

    let acct_id = match writer.ensure_server("nntp", &server, "{}") {
        Ok(id) => id,
        Err(e) => {
            let _ = writeln!(err, "db import-tsv: {e}");
            return ExitCode::FAILURE;
        }
    };

    let started = Instant::now();
    let mut reader = BufReader::with_capacity(256 * 1024, file);
    let mut raw_line = Vec::with_capacity(1024);
    let mut batch = Vec::with_capacity(batch_size);
    let mut total_rows = 0usize;
    let mut total_msgs = 0usize;
    let mut total_mems = 0usize;

    loop {
        raw_line.clear();
        match reader.read_until(b'\n', &mut raw_line) {
            Ok(0) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&raw_line);
                let trimmed = text.trim_end_matches(['\r', '\n']);
                if let Some(row) = parse_overview_tsv_line(trimmed) {
                    batch.push(row);
                    if batch.len() >= batch_size {
                        let to_send = std::mem::replace(
                            &mut batch,
                            Vec::with_capacity(batch_size),
                        );
                        let step = if stitch {
                            import_and_stitch_overviews(
                                &writer, acct_id, to_send,
                            )
                            .map(|(imp, _)| imp)
                            .map_err(|e| e.to_string())
                        } else {
                            writer
                                .import_overviews(acct_id, to_send)
                                .map_err(|e| e.to_string())
                        };
                        match step {
                            Ok(res) => {
                                total_rows += res.rows_processed;
                                total_msgs += res.messages_inserted;
                                total_mems +=
                                    res.group_articles_inserted;
                            }
                            Err(e) => {
                                let _ = writeln!(
                                    err,
                                    "db import-tsv: {e}"
                                );
                                return ExitCode::FAILURE;
                            }
                        }
                    }
                }
            }
            Err(e) => {
                let _ = writeln!(err, "db import-tsv: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    if !batch.is_empty() {
        let step = if stitch {
            import_and_stitch_overviews(&writer, acct_id, batch)
                .map(|(imp, _)| imp)
                .map_err(|e| e.to_string())
        } else {
            writer
                .import_overviews(acct_id, batch)
                .map_err(|e| e.to_string())
        };
        match step {
            Ok(res) => {
                total_rows += res.rows_processed;
                total_msgs += res.messages_inserted;
                total_mems += res.group_articles_inserted;
            }
            Err(e) => {
                let _ = writeln!(err, "db import-tsv: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    if let Err(e) = writer.shutdown() {
        let _ = writeln!(err, "db import-tsv: {e}");
        return ExitCode::FAILURE;
    }

    let elapsed_secs = started.elapsed().as_secs_f64();
    let rows_per_sec = if elapsed_secs > 0.0 {
        (total_rows as f64) / elapsed_secs
    } else {
        0.0
    };

    let summary = ImportTsvSummary {
        db,
        server,
        rows: total_rows,
        messages_inserted: total_msgs,
        group_articles_inserted: total_mems,
        elapsed_secs,
        rows_per_sec,
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &summary)
        {
            let _ = writeln!(err, "db import-tsv: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "imported rows={} messages={} group_articles={} ",
                "elapsed={:.2}s rate={:.0} rows/s"
            ),
            summary.rows,
            summary.messages_inserted,
            summary.group_articles_inserted,
            summary.elapsed_secs,
            summary.rows_per_sec
        );
    }
    ExitCode::SUCCESS
}

fn run_stats(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    "Usage: nnusctl db stats [--db FILE] [--json]"
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ =
                        writeln!(err, "db stats: --db requires path");
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            other => {
                let _ = writeln!(
                    err,
                    "db stats: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "db stats: {e}");
            return ExitCode::FAILURE;
        }
    };

    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "db stats: {e}");
            return ExitCode::FAILURE;
        }
    };

    let stats = match reader.db_stats() {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "db stats: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &stats)
        {
            let _ = writeln!(err, "db stats: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ =
            writeln!(out, "db:           {}", stats.path.display());
        let _ = writeln!(
            out,
            "file_bytes:   {} ({:.1} B/row)",
            stats.file_bytes, stats.bytes_per_row
        );
        let _ = writeln!(
            out,
            "rows:         messages={} group_articles={}",
            stats.messages, stats.group_articles
        );
        let _ = writeln!(
            out,
            concat!(
                "global_marks: seq={} read_all={} ticked={} ",
                "dormant={} persistent={}"
            ),
            stats.global_marks.marks_seq,
            stats.global_marks.read_all,
            stats.global_marks.ticked_any,
            stats.global_marks.dormant_any,
            stats.global_marks.persistent
        );
    }
    ExitCode::SUCCESS
}

fn run_verify(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    "Usage: nnusctl db verify [--db FILE] [--json]"
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "db verify: --db requires path"
                    );
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            other => {
                let _ = writeln!(
                    err,
                    "db verify: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "db verify: {e}");
            return ExitCode::FAILURE;
        }
    };

    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "db verify: {e}");
            return ExitCode::FAILURE;
        }
    };

    let report = match reader.verify() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "db verify: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "db verify: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let status = if report.ok { "OK" } else { "FAILED" };
        let _ = writeln!(
            out,
            concat!(
                "{} integrity={} strict={}/20 ",
                "unread_mismatches={} global_marks_exact={}"
            ),
            status,
            report.integrity_check,
            report.strict_tables,
            report.unread_mismatches,
            report.global_marks_exact
        );
        for msg in &report.errors {
            let _ = writeln!(out, "  error: {msg}");
        }
    }

    if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Dispatch `nnusctl mark --group ID --nums RANGES --op OP`.
pub(crate) fn run_mark(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut group_id: Option<i64> = None;
    let mut nums_spec: Option<String> = None;
    let mut op: Option<MarkOp> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl mark --group ID ",
                        "--nums RANGES --op OP [--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--group" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ =
                        writeln!(err, "mark: --group requires id");
                    return ExitCode::from(2);
                };
                match v.parse::<i64>() {
                    Ok(n) if n > 0 => group_id = Some(n),
                    _ => {
                        let _ = writeln!(
                            err,
                            "mark: invalid group id '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--nums" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ =
                        writeln!(err, "mark: --nums requires ranges");
                    return ExitCode::from(2);
                };
                nums_spec = Some(v.clone());
            }
            "--op" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(err, "mark: --op requires name");
                    return ExitCode::from(2);
                };
                match MarkOp::parse(v) {
                    Some(parsed) => op = Some(parsed),
                    None => {
                        let _ =
                            writeln!(err, "mark: unknown op '{v}'");
                        return ExitCode::from(2);
                    }
                }
            }
            "--db" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(err, "mark: --db requires path");
                    return ExitCode::from(2);
                };
                db_path = Some(PathBuf::from(v));
            }
            other => {
                let _ =
                    writeln!(err, "mark: unknown option '{other}'");
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

    let (Some(gid), Some(spec), Some(mark_op)) =
        (group_id, nums_spec, op)
    else {
        let _ = writeln!(
            err,
            "mark: --group, --nums, and --op are required"
        );
        return ExitCode::from(2);
    };

    let nums = match parse_num_ranges(&spec) {
        Ok(n) => n,
        Err(e) => {
            let _ = writeln!(err, "mark: {e}");
            return ExitCode::from(2);
        }
    };

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "mark: {e}");
            return ExitCode::FAILURE;
        }
    };

    let writer = match StoreWriter::open(&db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "mark: {e}");
            return ExitCode::FAILURE;
        }
    };

    let res =
        match writer.apply_marks(GroupId::new(gid), nums, mark_op) {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "mark: {e}");
                return ExitCode::FAILURE;
            }
        };

    if let Err(e) = writer.shutdown() {
        let _ = writeln!(err, "mark: {e}");
        return ExitCode::FAILURE;
    }

    if json {
        if let Err(e) = serde_json::to_writer_pretty(&mut *out, &res)
        {
            let _ = writeln!(err, "mark: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            "group={} unread={} version={} affected={}",
            res.group_id, res.unread, res.version, res.affected_nums
        );
    }
    ExitCode::SUCCESS
}
