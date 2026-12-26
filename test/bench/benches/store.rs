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

//! SQLite `STRICT` metadata store benchmark harness.
//!
//! Benchmarks 5,000-row batched overview import throughput, database
//! bytes/row, 70-row Summary window P99 latency, and `mid_h + mid`
//! lookup P99 latency.  Set `NNUS_BENCH_OVERVIEW_TSV` to run against
//! the real 1.54M-row overview corpus.

use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use nnus_core::GroupId;
use nnus_store::{
    OverviewRow, StoreReader, StoreWriter, parse_overview_tsv_line,
};

const BATCH_SIZE: usize = 5000;

fn synthetic_rows(count: usize) -> Vec<OverviewRow> {
    let mut rows = Vec::with_capacity(count);
    for i in 1..=count {
        let group = match i % 4 {
            0 => "gmane.emacs.devel",
            1 => "gmane.comp.lib.glibc.alpha",
            2 => "comp.lang.c",
            _ => "comp.os.linux.misc",
        };
        let parent = if i > 4 && i % 5 != 0 {
            format!("<syn-{}@example.org>", i - 4)
        } else {
            String::new()
        };
        let line = format!(
            concat!(
                "{group}\t{i}\tRe: [PATCH {i}] Storage engine test\t",
                "Alice Dev <alice@example.org>\t",
                "Fri, 25 Dec 2026 12:00:00 +0000\t",
                "<syn-{i}@example.org>\t{parent}\t4096\t64\t",
                "Xref: local {group}:{i}"
            ),
            group = group,
            i = i,
            parent = parent
        );
        if let Some(r) = parse_overview_tsv_line(&line) {
            rows.push(r);
        }
    }
    rows
}

fn p99_us(samples: &mut [f64]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    samples.sort_by(f64::total_cmp);
    let idx = ((samples.len() * 99) / 100).min(samples.len() - 1);
    samples[idx]
}

fn run_bench() -> Result<String, String> {
    let work_dir = env::temp_dir()
        .join(format!("nnus-store-bench-{}", std::process::id()));
    fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let db_path = work_dir.join("meta.sqlite");

    let writer =
        StoreWriter::open(&db_path).map_err(|e| e.to_string())?;
    let acct = writer
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;

    let mut total_rows = 0usize;
    let mut total_msgs = 0usize;
    let mut sample_mids = Vec::with_capacity(2000);
    let mut corpus_label = "synthetic_25000";
    let import_secs: f64;

    if let Ok(tsv_path) = env::var("NNUS_BENCH_OVERVIEW_TSV")
        && !tsv_path.is_empty()
        && Path::new(&tsv_path).is_file()
    {
        corpus_label = "real_overview_tsv";
        let file =
            File::open(&tsv_path).map_err(|e| e.to_string())?;
        let mut reader = BufReader::with_capacity(512 * 1024, file);
        let mut raw_line = Vec::with_capacity(1024);
        let mut batch = Vec::with_capacity(BATCH_SIZE);
        let mut write_elapsed = 0.0f64;

        loop {
            raw_line.clear();
            let n = reader
                .read_until(b'\n', &mut raw_line)
                .map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            let text = String::from_utf8_lossy(&raw_line);
            let trimmed = text.trim_end_matches(['\r', '\n']);
            if let Some(row) = parse_overview_tsv_line(trimmed) {
                if total_rows.is_multiple_of(700)
                    && sample_mids.len() < 2000
                {
                    sample_mids.push(row.mid.clone());
                }
                batch.push(row);
                total_rows += 1;
                if batch.len() >= BATCH_SIZE {
                    let send = std::mem::replace(
                        &mut batch,
                        Vec::with_capacity(BATCH_SIZE),
                    );
                    let t0 = Instant::now();
                    let res = writer
                        .import_overviews(acct, send)
                        .map_err(|e| e.to_string())?;
                    write_elapsed += t0.elapsed().as_secs_f64();
                    total_msgs += res.messages_inserted;
                }
            }
        }
        if !batch.is_empty() {
            let t0 = Instant::now();
            let res = writer
                .import_overviews(acct, batch)
                .map_err(|e| e.to_string())?;
            write_elapsed += t0.elapsed().as_secs_f64();
            total_msgs += res.messages_inserted;
        }
        import_secs = write_elapsed;
    } else {
        let all = synthetic_rows(25_000);
        for (i, r) in all.iter().enumerate() {
            if i % 12 == 0 && sample_mids.len() < 2000 {
                sample_mids.push(r.mid.clone());
            }
        }
        total_rows = all.len();
        let t0 = Instant::now();
        for chunk in all.chunks(BATCH_SIZE) {
            let res = writer
                .import_overviews(acct, chunk.to_vec())
                .map_err(|e| e.to_string())?;
            total_msgs += res.messages_inserted;
        }
        import_secs = t0.elapsed().as_secs_f64();
    }

    writer.shutdown().map_err(|e| e.to_string())?;

    let reader =
        StoreReader::open(&db_path).map_err(|e| e.to_string())?;
    let stats = reader.db_stats().map_err(|e| e.to_string())?;
    let target_fid = stats
        .groups
        .first()
        .map_or(GroupId::new(1), |f| GroupId::new(f.id));

    // Warm up and measure 70-row Summary window P99.
    let _ = reader.summary_window(target_fid, 0, 70);
    let mut win_us = Vec::with_capacity(1000);
    for i in 0..1000i64 {
        let after = (i * 37) % 10_000;
        let t0 = Instant::now();
        let rows = reader
            .summary_window(target_fid, after, 70)
            .map_err(|e| e.to_string())?;
        std::hint::black_box(rows.len());
        win_us.push(t0.elapsed().as_secs_f64() * 1e6);
    }
    let summary_p99 = p99_us(&mut win_us);

    // Measure mid_h + mid lookup P99.
    let mut mid_us = Vec::with_capacity(sample_mids.len());
    for mid in &sample_mids {
        let t0 = Instant::now();
        let got =
            reader.lookup_by_mid(mid).map_err(|e| e.to_string())?;
        std::hint::black_box(got.is_some());
        mid_us.push(t0.elapsed().as_secs_f64() * 1e6);
    }
    let mid_p99 = p99_us(&mut mid_us);

    let verify = reader.verify().map_err(|e| e.to_string())?;
    let rows_per_sec = (total_rows as f64) / import_secs.max(1e-9);

    let _ = fs::remove_dir_all(&work_dir);

    Ok(format!(
        concat!(
            "{{\"suite\":\"rust_store\",\"corpus\":\"{corpus}\",",
            "\"rows\":{rows},\"messages\":{msgs},",
            "\"file_bytes\":{file_bytes},",
            "\"bytes_per_row\":{bpr:.2},",
            "\"import_secs\":{import_secs:.3},",
            "\"import_rows_per_sec\":{rps:.1},",
            "\"summary_70_p99_us\":{summary_p99:.2},",
            "\"mid_lookup_p99_us\":{mid_p99:.2},",
            "\"verify_ok\":{verify_ok}}}\n"
        ),
        corpus = corpus_label,
        rows = total_rows,
        msgs = total_msgs,
        file_bytes = stats.file_bytes,
        bpr = stats.bytes_per_row,
        import_secs = import_secs,
        rps = rows_per_sec,
        summary_p99 = summary_p99,
        mid_p99 = mid_p99,
        verify_ok = verify.ok,
    ))
}

fn main() -> ExitCode {
    match run_bench() {
        Ok(payload) => {
            if let Ok(path) = env::var("NNUS_BENCH_OUT")
                && !path.is_empty()
            {
                if let Err(err) = fs::write(&path, &payload) {
                    eprintln!(
                        "nnus-bench: failed to write {path}: {err}"
                    );
                    return ExitCode::FAILURE;
                }
            } else {
                print!("{payload}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("nnus-bench(store): {err}");
            ExitCode::FAILURE
        }
    }
}
