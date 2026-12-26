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

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nnus_core::{Aid, PackId, PackLoc, XdgPaths};
use nnus_pack::{
    DICT_SIZE_BYTES, FsckOptions, FsckReport, PackDict, PackReader,
    PackWriter, Pool, RecordKind, fsck_pack,
};
use serde::Serialize;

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

#[derive(Debug, Serialize)]
struct FsckSummary {
    ok: bool,
    checked: usize,
    repaired: usize,
    files: Vec<FsckReport>,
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
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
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
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack dict-train: --scope needs value"
                    );
                    return ExitCode::from(2);
                };
                scope = Some(v.clone());
            }
            "--input" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack dict-train: --input needs path"
                    );
                    return ExitCode::from(2);
                };
                input = Some(PathBuf::from(v));
            }
            "--out" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack dict-train: --out needs path"
                    );
                    return ExitCode::from(2);
                };
                out_path = Some(PathBuf::from(v));
            }
            "--dict-id" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack dict-train: --dict-id needs u32"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<u32>() {
                    Ok(n) if n > 0 => dict_id = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "dict-train: invalid id '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--size" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack dict-train: --size needs bytes"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<usize>() {
                    Ok(n) if n > 0 => size = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "dict-train: invalid size '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            other => {
                let _ = writeln!(
                    err,
                    "dict-train: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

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
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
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
                i += 1;
                match args.get(i).map(String::as_str) {
                    Some("persistent") => {
                        pool = Some(Pool::Persistent);
                    }
                    Some("cache") => pool = Some(Pool::Cache),
                    other => {
                        let _ = writeln!(
                            err,
                            "nnusctl pack import: invalid pool {:?}",
                            other
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--input" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack import: --input needs path"
                    );
                    return ExitCode::from(2);
                };
                input = Some(PathBuf::from(v));
            }
            "--dir" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack import: --dir needs path"
                    );
                    return ExitCode::from(2);
                };
                dir = Some(PathBuf::from(v));
            }
            "--dict" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack import: --dict needs path"
                    );
                    return ExitCode::from(2);
                };
                dict_path = Some(PathBuf::from(v));
            }
            "--dict-id" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack import: --dict-id needs u32"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<u32>() {
                    Ok(n) if n > 0 => dict_id = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "import: invalid dict id '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--pack-id" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack import: --pack-id needs u32"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<u32>() {
                    Ok(n) => pack_id_arg = Some(n),
                    Err(_) => {
                        let _ = writeln!(
                            err,
                            "import: invalid pack id '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            other => {
                let _ = writeln!(
                    err,
                    "nnusctl pack import: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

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

fn run_cat(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut loc_raw: Option<i64> = None;
    let mut dir: Option<PathBuf> = None;
    let mut dict_path: Option<PathBuf> = None;
    let mut dict_id: u32 = 1;
    let mut hint_bytes: Option<u64> = None;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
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
            "--dir" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack cat: --dir needs path"
                    );
                    return ExitCode::from(2);
                };
                dir = Some(PathBuf::from(v));
            }
            "--dict" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack cat: --dict needs path"
                    );
                    return ExitCode::from(2);
                };
                dict_path = Some(PathBuf::from(v));
            }
            "--dict-id" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack cat: --dict-id needs u32"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<u32>() {
                    Ok(n) if n > 0 => dict_id = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "nnusctl pack cat: invalid dict id '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            "--hint-bytes" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack cat: --hint-bytes needs u64"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<u64>() {
                    Ok(n) => hint_bytes = Some(n),
                    Err(_) => {
                        let _ = writeln!(
                            err,
                            "nnusctl pack cat: invalid hint '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            other if !other.starts_with('-') && loc_raw.is_none() => {
                match parse_i64(other) {
                    Ok(v) => loc_raw = Some(v),
                    Err(_) => {
                        let _ = writeln!(
                            err,
                            "nnusctl pack cat: invalid loc '{other}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            other => {
                let _ = writeln!(
                    err,
                    "nnusctl pack cat: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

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

fn run_fsck(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut target: Option<PathBuf> = None;
    let mut dict_path: Option<PathBuf> = None;
    let mut dict_id: u32 = 1;
    let mut repair_open = false;
    let mut json = false;
    let mut i = 0;

    while i < args.len() {
        match args[i].as_str() {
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
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack fsck: --dir needs path"
                    );
                    return ExitCode::from(2);
                };
                target = Some(PathBuf::from(v));
            }
            "--dict" => {
                i += 1;
                let Some(v) = args.get(i).filter(|v| !v.is_empty())
                else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack fsck: --dict needs path"
                    );
                    return ExitCode::from(2);
                };
                dict_path = Some(PathBuf::from(v));
            }
            "--dict-id" => {
                i += 1;
                let Some(v) = args.get(i) else {
                    let _ = writeln!(
                        err,
                        "nnusctl pack fsck: --dict-id needs u32"
                    );
                    return ExitCode::from(2);
                };
                match v.parse::<u32>() {
                    Ok(n) if n > 0 => dict_id = n,
                    _ => {
                        let _ = writeln!(
                            err,
                            "nnusctl pack fsck: invalid dict id '{v}'"
                        );
                        return ExitCode::from(2);
                    }
                }
            }
            other => {
                let _ = writeln!(
                    err,
                    "nnusctl pack fsck: unknown option '{other}'"
                );
                return ExitCode::from(2);
            }
        }
        i += 1;
    }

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

fn parse_i64(raw: &str) -> Result<i64, std::num::ParseIntError> {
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

fn find_pack_file(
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

fn collect_pack_files(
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
