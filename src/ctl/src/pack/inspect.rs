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

//! `nnusctl pack cat` and `nnusctl pack fsck` inspection commands.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use nnus_core::PackLoc;
use nnus_pack::{
    FsckOptions, FsckReport, PackDict, PackReader, fsck_pack,
};
use serde::Serialize;

use super::{collect_pack_files, find_pack_file, parse_i64};
use crate::args::{ArgCursor, next_opt, take_opt, usage_error};

#[derive(Debug, Serialize)]
struct FsckSummary {
    ok: bool,
    checked: usize,
    repaired: usize,
    files: Vec<FsckReport>,
}

/// Execute `nnusctl pack cat` to decompress one `.nnpk` record to
/// stdout with byte-exact fidelity.
pub(super) fn run_cat(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut loc_raw: Option<i64> = None;
    let mut dir: Option<PathBuf> = None;
    let mut dict_path: Option<PathBuf> = None;
    let mut dict_id: u32 = 1;
    let mut hint_bytes: Option<u64> = None;
    let mut cur = ArgCursor::new("nnusctl pack cat", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl pack cat LOC ",
                        "[--dir DIR] [--dict FILE] [--dict-id N] ",
                        "[--hint-bytes N]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--dir" => dir = Some(take_opt!(cur.path("--dir"), err)),
            "--dict" => {
                dict_path = Some(take_opt!(cur.path("--dict"), err));
            }
            "--dict-id" => {
                let n: u32 = take_opt!(cur.parse("--dict-id"), err);
                if n == 0 {
                    return usage_error(
                        err,
                        concat!(
                            "nnusctl pack cat: ",
                            "--dict-id must be positive"
                        ),
                    );
                }
                dict_id = n;
            }
            "--hint-bytes" => {
                hint_bytes =
                    Some(take_opt!(cur.parse("--hint-bytes"), err));
            }
            other if !other.starts_with('-') && loc_raw.is_none() => {
                match parse_i64(other) {
                    Ok(v) => loc_raw = Some(v),
                    Err(_) => {
                        return usage_error(
                            err,
                            format!(
                                concat!(
                                    "nnusctl pack cat: ",
                                    "invalid loc '{other}'"
                                ),
                                other = other
                            ),
                        );
                    }
                }
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let Some(raw) = loc_raw else {
        let _ = writeln!(err, "nnusctl pack cat: LOC is required");
        return ExitCode::from(2);
    };

    let loc = match PackLoc::from_raw(raw) {
        Ok(l) => l,
        Err(e) => {
            let _ = writeln!(err, "nnusctl pack cat: {e}");
            return ExitCode::FAILURE;
        }
    };

    let pack_file =
        match find_pack_file(dir.as_deref(), loc.pack_id()) {
            Ok(p) => p,
            Err(e) => {
                let _ = writeln!(err, "nnusctl pack cat: {e}");
                return ExitCode::FAILURE;
            }
        };

    let dict = match dict_path {
        Some(p) => match PackDict::load(dict_id, "cli", &p) {
            Ok(d) => Some(d),
            Err(e) => {
                let _ = writeln!(err, "nnusctl pack cat: {e}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    let reader = match PackReader::open(&pack_file, dict.as_ref()) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "nnusctl pack cat: {e}");
            return ExitCode::FAILURE;
        }
    };

    let rec = match reader.read_loc(loc, hint_bytes) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "nnusctl pack cat: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Err(e) = out.write_all(&rec.raw) {
        let _ = writeln!(err, "nnusctl pack cat: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Execute `nnusctl pack fsck` to verify packfile headers, `XXH3`
/// checksums, and footers, optionally repairing torn open tails.
pub(super) fn run_fsck(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut target: Option<PathBuf> = None;
    let mut dict_path: Option<PathBuf> = None;
    let mut dict_id: u32 = 1;
    let mut repair_open = false;
    let mut json = false;
    let mut cur = ArgCursor::new("nnusctl pack fsck", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl pack fsck [--dir PATH] ",
                        "[--dict FILE] [--dict-id N] ",
                        "[--repair-open] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--repair-open" => repair_open = true,
            "--json" => json = true,
            "--dir" => {
                target = Some(take_opt!(cur.path("--dir"), err));
            }
            "--dict" => {
                dict_path = Some(take_opt!(cur.path("--dict"), err));
            }
            "--dict-id" => {
                let n: u32 = take_opt!(cur.parse("--dict-id"), err);
                if n == 0 {
                    return usage_error(
                        err,
                        concat!(
                            "nnusctl pack fsck: ",
                            "--dict-id must be positive"
                        ),
                    );
                }
                dict_id = n;
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let dict = match dict_path {
        Some(p) => match PackDict::load(dict_id, "cli", &p) {
            Ok(d) => Some(d),
            Err(e) => {
                let _ = writeln!(err, "nnusctl pack fsck: {e}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    let files = match collect_pack_files(target.as_deref()) {
        Ok(f) => f,
        Err(e) => {
            let _ = writeln!(err, "nnusctl pack fsck: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut reports = Vec::with_capacity(files.len());
    let mut all_ok = true;
    let mut repaired_count = 0usize;

    for file in files {
        match fsck_pack(
            &file,
            dict.as_ref(),
            FsckOptions { repair_open },
        ) {
            Ok(rep) => {
                if !rep.ok {
                    all_ok = false;
                }
                if rep.repaired {
                    repaired_count += 1;
                }
                reports.push(rep);
            }
            Err(e) => {
                all_ok = false;
                reports.push(FsckReport {
                    path: file,
                    pack_id: 0,
                    pool: "unknown".to_owned(),
                    sealed: false,
                    ok: false,
                    valid_records: 0,
                    first_corrupt_offset: Some(0),
                    repaired: false,
                    truncated_bytes: 0,
                    detail: Some(e.to_string()),
                });
            }
        }
    }

    let summary = FsckSummary {
        ok: all_ok,
        checked: reports.len(),
        repaired: repaired_count,
        files: reports,
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &summary)
        {
            let _ = writeln!(err, "nnusctl pack fsck: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        for rep in &summary.files {
            let status = if rep.repaired {
                "REPAIRED"
            } else if rep.ok {
                "OK"
            } else {
                "CORRUPT"
            };
            let _ = writeln!(
                out,
                "{status} {} id={} records={} sealed={}",
                rep.path.display(),
                rep.pack_id,
                rep.valid_records,
                rep.sealed
            );
        }
    }

    if summary.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
