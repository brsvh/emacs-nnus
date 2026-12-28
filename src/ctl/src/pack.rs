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

//! `nnusctl pack` offline `.nnpk` packfile and dict subcommands.

mod inspect;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nnus_core::{Aid, PackId, XdgPaths};
use nnus_pack::{
    DICT_SIZE_BYTES, PackDict, PackWriter, Pool, RecordKind,
};
use serde::Serialize;

use self::inspect::{run_cat, run_fsck};
use crate::args::{ArgCursor, next_opt, take_opt, usage_error};

#[derive(Debug, Serialize)]
struct DictTrainReport {
    dict_id: u32,
    scope: String,
    path: PathBuf,
    samples: usize,
    bytes: usize,
    sha256_prefix: String,
}

#[derive(Debug, Serialize)]
struct ImportedItem {
    aid: i64,
    loc: i64,
    offset: u64,
    raw_len: u32,
    comp_len: u32,
}

#[derive(Debug, Serialize)]
struct ImportReport {
    pack_id: u32,
    pool: String,
    path: PathBuf,
    sealed: bool,
    records: usize,
    raw_bytes: u64,
    comp_bytes: u64,
    ratio: f64,
    items: Vec<ImportedItem>,
}

/// Dispatch `nnusctl pack <subcommand>`.
pub(crate) fn run(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") | None => {
            print_help(out);
            ExitCode::SUCCESS
        }
        Some("dict-train") => run_dict_train(&args[1..], out, err),
        Some("import") => run_import(&args[1..], out, err),
        Some("cat") => run_cat(&args[1..], out, err),
        Some("fsck") => run_fsck(&args[1..], out, err),
        Some(other) => {
            let _ = writeln!(
                err,
                "nnusctl pack: unknown subcommand '{other}'"
            );
            ExitCode::from(2)
        }
    }
}

fn print_help(out: &mut impl Write) {
    let _ = writeln!(out, "Usage: nnusctl pack COMMAND [OPTIONS]");
    let _ = writeln!(out);
    let _ = writeln!(out, "Commands:");
    let _ = writeln!(
        out,
        "  dict-train  train a 64 KiB Zstd dictionary from samples"
    );
    let _ = writeln!(
        out,
        "  import      append raw RFC 5322 messages into a .nnpk file"
    );
    let _ = writeln!(
        out,
        "  cat         decompress and output raw bytes for a PackLoc"
    );
    let _ = writeln!(
        out,
        "  fsck        verify .nnpk integrity and optionally repair"
    );
}

fn run_dict_train(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut scope: Option<String> = None;
    let mut input: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut dict_id: u32 = 1;
    let mut size: usize = DICT_SIZE_BYTES;
    let mut json = false;
    let mut cur = ArgCursor::new("nnusctl pack dict-train", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl pack dict-train ",
                        "--scope SCOPE --input PATH [--dict-id N] ",
                        "[--size N] [--out FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--scope" => {
                scope = Some(
                    take_opt!(cur.value("--scope"), err).to_owned(),
                );
            }
            "--input" => {
                input = Some(take_opt!(cur.path("--input"), err));
            }
            "--out" => {
                out_path = Some(take_opt!(cur.path("--out"), err));
            }
            "--dict-id" => {
                let n: u32 = take_opt!(cur.parse("--dict-id"), err);
                if n == 0 {
                    return usage_error(
                        err,
                        "dict-train: --dict-id must be positive",
                    );
                }
                dict_id = n;
            }
            "--size" => {
                size = take_opt!(
                    cur.parse_positive_usize("--size"),
                    err
                );
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let (Some(scope), Some(input)) = (scope, input) else {
        let _ = writeln!(
            err,
            "dict-train: --scope and --input are required"
        );
        return ExitCode::from(2);
    };

    let samples = match load_messages(&input) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "nnusctl pack dict-train: {e}");
            return ExitCode::FAILURE;
        }
    };

    let dict = match PackDict::train(dict_id, &scope, &samples, size)
    {
        Ok(d) => d,
        Err(e) => {
            let _ = writeln!(err, "nnusctl pack dict-train: {e}");
            return ExitCode::FAILURE;
        }
    };

    let dest = match out_path {
        Some(p) => p,
        None => match XdgPaths::from_env() {
            Ok(xdg) => {
                xdg.dict_dir.join(format!("{scope}-{dict_id}.zdict"))
            }
            Err(e) => {
                let _ = writeln!(err, "nnusctl pack dict-train: {e}");
                return ExitCode::FAILURE;
            }
        },
    };

    if let Err(e) = dict.save(&dest) {
        let _ = writeln!(err, "nnusctl pack dict-train: {e}");
        return ExitCode::FAILURE;
    }

    let report = DictTrainReport {
        dict_id: dict.id(),
        scope: dict.scope().to_owned(),
        path: dest,
        samples: samples.len(),
        bytes: dict.bytes().len(),
        sha256_prefix: dict.sha256_prefix_hex(),
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "nnusctl pack dict-train: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "dict id={} scope={} samples={} bytes={} ",
                "sha256={} path={}"
            ),
            report.dict_id,
            report.scope,
            report.samples,
            report.bytes,
            report.sha256_prefix,
            report.path.display()
        );
    }
    ExitCode::SUCCESS
}

fn run_import(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut pool: Option<Pool> = None;
    let mut input: Option<PathBuf> = None;
    let mut dir: Option<PathBuf> = None;
    let mut dict_path: Option<PathBuf> = None;
    let mut dict_id: u32 = 1;
    let mut pack_id_arg: Option<u32> = None;
    let mut seal = false;
    let mut json = false;
    let mut cur = ArgCursor::new("nnusctl pack import", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl pack import ",
                        "--pool persistent|cache --input PATH ",
                        "[--dir DIR] [--pack-id N] [--dict FILE] ",
                        "[--dict-id N] [--seal] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--seal" => seal = true,
            "--json" => json = true,
            "--pool" => {
                let v = take_opt!(cur.value("--pool"), err);
                match v {
                    "persistent" => pool = Some(Pool::Persistent),
                    "cache" => pool = Some(Pool::Cache),
                    other => {
                        return usage_error(
                            err,
                            format!(
                                concat!(
                                    "nnusctl pack import: ",
                                    "invalid pool '{other}'"
                                ),
                                other = other
                            ),
                        );
                    }
                }
            }
            "--input" => {
                input = Some(take_opt!(cur.path("--input"), err));
            }
            "--dir" => {
                dir = Some(take_opt!(cur.path("--dir"), err));
            }
            "--dict" => {
                dict_path = Some(take_opt!(cur.path("--dict"), err));
            }
            "--dict-id" => {
                let n: u32 = take_opt!(cur.parse("--dict-id"), err);
                if n == 0 {
                    return usage_error(
                        err,
                        "import: --dict-id must be positive",
                    );
                }
                dict_id = n;
            }
            "--pack-id" => {
                pack_id_arg =
                    Some(take_opt!(cur.parse("--pack-id"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let (Some(pool), Some(input)) = (pool, input) else {
        let _ = writeln!(
            err,
            "nnusctl pack import: --pool and --input are required"
        );
        return ExitCode::from(2);
    };

    let target_dir = match dir {
        Some(d) => d,
        None => match XdgPaths::from_env() {
            Ok(xdg) => match pool {
                Pool::Persistent => xdg.persistent_dir,
                Pool::Cache => xdg.cache_pack_dir,
            },
            Err(e) => {
                let _ = writeln!(err, "nnusctl pack import: {e}");
                return ExitCode::FAILURE;
            }
        },
    };

    let pack_id = match pack_id_arg {
        Some(raw) => match PackId::new(raw) {
            Ok(id) => id,
            Err(e) => {
                let _ = writeln!(err, "nnusctl pack import: {e}");
                return ExitCode::FAILURE;
            }
        },
        None => match next_pack_id(&target_dir) {
            Ok(id) => id,
            Err(e) => {
                let _ = writeln!(err, "nnusctl pack import: {e}");
                return ExitCode::FAILURE;
            }
        },
    };

    let dict = match dict_path {
        Some(p) => match PackDict::load(dict_id, "cli", &p) {
            Ok(d) => Some(d),
            Err(e) => {
                let _ = writeln!(err, "nnusctl pack import: {e}");
                return ExitCode::FAILURE;
            }
        },
        None => None,
    };

    let messages = match load_messages(&input) {
        Ok(m) => m,
        Err(e) => {
            let _ = writeln!(err, "nnusctl pack import: {e}");
            return ExitCode::FAILURE;
        }
    };

    let pack_path =
        target_dir.join(format!("pk-{:06}.nnpk", pack_id.get()));
    let mut writer = match PackWriter::create(
        &pack_path,
        pool,
        pack_id,
        dict.as_ref(),
    ) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "nnusctl pack import: {e}");
            return ExitCode::FAILURE;
        }
    };

    let mut raw_total = 0u64;
    let mut comp_total = 0u64;
    let mut items = Vec::with_capacity(messages.len());

    for (idx, msg) in messages.iter().enumerate() {
        let aid = Aid::new((idx as i64) + 1);
        match writer.append(aid, RecordKind::ArticleRaw, msg) {
            Ok(rec) => {
                raw_total += u64::from(rec.raw_len);
                comp_total += u64::from(rec.comp_len);
                items.push(ImportedItem {
                    aid: aid.get(),
                    loc: rec.loc.as_raw(),
                    offset: rec.offset,
                    raw_len: rec.raw_len,
                    comp_len: rec.comp_len,
                });
            }
            Err(e) => {
                let _ = writeln!(err, "nnusctl pack import: {e}");
                return ExitCode::FAILURE;
            }
        }
    }

    let sync_res = if seal {
        writer.seal().map(|_| ())
    } else {
        writer.sync()
    };
    if let Err(e) = sync_res {
        let _ = writeln!(err, "nnusctl pack import: {e}");
        return ExitCode::FAILURE;
    }

    let ratio = if comp_total > 0 {
        (raw_total as f64) / (comp_total as f64)
    } else {
        1.0
    };

    let report = ImportReport {
        pack_id: pack_id.get(),
        pool: pool.as_str().to_owned(),
        path: pack_path,
        sealed: seal,
        records: items.len(),
        raw_bytes: raw_total,
        comp_bytes: comp_total,
        ratio,
        items,
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "nnusctl pack import: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "pack id={} pool={} records={} raw={} ",
                "comp={} ratio={:.2}x"
            ),
            report.pack_id,
            report.pool,
            report.records,
            report.raw_bytes,
            report.comp_bytes,
            report.ratio
        );
        for item in &report.items {
            let _ = writeln!(out, "{} {}", item.aid, item.loc);
        }
    }
    ExitCode::SUCCESS
}

/// Parse a decimal or `0x`-prefixed hexadecimal 64-bit pack
/// location integer.
pub(super) fn parse_i64(
    raw: &str,
) -> Result<i64, std::num::ParseIntError> {
    if let Some(hex) =
        raw.strip_prefix("0x").or_else(|| raw.strip_prefix("0X"))
    {
        i64::from_str_radix(hex, 16)
    } else {
        raw.parse::<i64>()
    }
}

fn next_pack_id(dir: &Path) -> Result<PackId, String> {
    let mut max_id = 0u32;
    if dir.is_dir() {
        let mut files = Vec::new();
        walk_nnpk(dir, &mut files);
        for path in files {
            let Some(name) = path.file_name() else {
                continue;
            };
            let s = name.to_string_lossy();
            let num_str = s
                .strip_prefix("pk-")
                .or_else(|| s.strip_prefix("pack-"))
                .and_then(|x| x.strip_suffix(".nnpk"));
            if let Some(rest) = num_str
                && let Ok(n) = rest.parse::<u32>()
            {
                max_id = max_id.max(n);
            }
        }
    }
    let next = max_id
        .checked_add(1)
        .ok_or_else(|| "pack_id space exhausted".to_owned())?;
    PackId::new(next).map_err(|e| e.to_string())
}

/// Locate `pk-NNNNNN.nnpk` in `explicit_dir` or default XDG
/// persistent and cache pack directories.
pub(super) fn find_pack_file(
    explicit_dir: Option<&Path>,
    pack_id: PackId,
) -> Result<PathBuf, String> {
    let primary = format!("pk-{:06}.nnpk", pack_id.get());
    let legacy = format!("pack-{:08}.nnpk", pack_id.get());
    let roots = if let Some(d) = explicit_dir {
        if d.is_file() {
            return Ok(d.to_path_buf());
        }
        vec![d.to_path_buf()]
    } else {
        let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
        vec![xdg.persistent_dir, xdg.cache_pack_dir]
    };

    for expected in [&primary, &legacy] {
        for root in &roots {
            let direct = root.join(expected);
            if direct.is_file() {
                return Ok(direct);
            }
            if let Some(found) = find_named_recursive(root, expected)
            {
                return Ok(found);
            }
        }
    }
    Err(format!("packfile {primary} not found"))
}

fn find_named_recursive(root: &Path, name: &str) -> Option<PathBuf> {
    let rd = fs::read_dir(root).ok()?;
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_file()
            && entry.file_name().to_string_lossy() == name
        {
            return Some(path);
        }
        if path.is_dir()
            && let Some(found) = find_named_recursive(&path, name)
        {
            return Some(found);
        }
    }
    None
}

/// Enumerate `.nnpk` files under `explicit` or both XDG persistent
/// and cache pack directories in sorted order.
pub(super) fn collect_pack_files(
    explicit: Option<&Path>,
) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    let roots = if let Some(p) = explicit {
        if p.is_file() {
            return Ok(vec![p.to_path_buf()]);
        }
        vec![p.to_path_buf()]
    } else {
        let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
        vec![xdg.persistent_dir, xdg.cache_pack_dir]
    };

    for root in roots {
        if root.is_dir() {
            walk_nnpk(&root, &mut out);
        }
    }
    out.sort();
    Ok(out)
}

fn walk_nnpk(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        let path = entry.path();
        if path.is_dir() {
            walk_nnpk(&path, out);
        } else if path.extension().and_then(|s| s.to_str())
            == Some("nnpk")
        {
            out.push(path);
        }
    }
}

fn load_messages(input: &Path) -> Result<Vec<Vec<u8>>, String> {
    if input.is_dir() {
        let mut paths = Vec::new();
        let rd = fs::read_dir(input).map_err(|e| e.to_string())?;
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_file() {
                paths.push(path);
            }
        }
        paths.sort();
        let mut msgs = Vec::with_capacity(paths.len());
        for path in paths {
            msgs.push(fs::read(&path).map_err(|e| e.to_string())?);
        }
        if msgs.is_empty() {
            return Err(format!(
                "no message files found in {}",
                input.display()
            ));
        }
        return Ok(msgs);
    }

    let raw = fs::read(input).map_err(|e| e.to_string())?;
    if raw.is_empty() {
        return Err(format!(
            "input file {} is empty",
            input.display()
        ));
    }
    if raw.starts_with(b"From ") {
        Ok(split_mbox(&raw))
    } else {
        Ok(vec![raw])
    }
}

fn split_mbox(raw: &[u8]) -> Vec<Vec<u8>> {
    let mut msgs = Vec::new();
    let mut pos = 0usize;

    while pos < raw.len() {
        let line_end = raw[pos..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(raw.len(), |n| pos + n + 1);
        if raw[pos..].starts_with(b"From ") {
            let body_start = line_end;
            let mut scan = body_start;
            while scan < raw.len() {
                if raw[scan..].starts_with(b"From ") {
                    break;
                }
                let next = raw[scan..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(raw.len(), |n| scan + n + 1);
                scan = next;
            }
            if scan > body_start {
                msgs.push(raw[body_start..scan].to_vec());
            }
            pos = scan;
        } else {
            pos = line_end;
        }
    }
    msgs
}
