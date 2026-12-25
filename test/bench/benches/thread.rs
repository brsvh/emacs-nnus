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

//! M4 thread stitching, deterministic `--rethread`, and versioned
//! DFS snapshot benchmark harness.
//!
//! Set `NNUS_BENCH_OVERVIEW_TSV` to run against the full 1.54M-row
//! overview corpus and benchmark the 347,361-article
//! `gmane.emacs.devel` DFS snapshot and anchored slicing budgets.

use std::collections::HashSet;
use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use nnus_core::Aid;
use nnus_store::{
    OverviewRow, StoreReader, StoreWriter, parse_overview_tsv_line,
};
use nnus_thread::{
    SortOrder, ThreadSnapshot, ViewMode, WindowAnchorPos, rethread,
};

const BATCH_SIZE: usize = 5000;

fn synthetic_rows(count: usize) -> Vec<OverviewRow> {
    let mut rows = Vec::with_capacity(count);
    for i in 1..=count {
        let group = if i % 4 == 0 {
            "net.unix-wizards"
        } else {
            "gmane.emacs.devel"
        };
        let parent = if i > 8 && i % 7 != 0 {
            format!("<t-{}@example.org>", i - 4)
        } else {
            String::new()
        };
        let subj = if parent.is_empty() && i % 4 == 0 && i > 4 {
            format!("Re: Synthetic thread {}", (i / 4) % 100)
        } else {
            format!("Synthetic thread {}", (i / 4) % 100)
        };
        let day = 1 + ((i / 1000) % 25);
        let hour = (i / 60) % 24;
        let min = i % 60;
        let line = format!(
            concat!(
                "{group}\t{i}\t{subj}\tAlice <a@ex.org>\t",
                "Thu, {day:02} Jan 2026 ",
                "{hour:02}:{min:02}:00 +0000\t",
                "<t-{i}@example.org>\t{parent}\t2048\t32\t",
                "Xref: local {group}:{i}"
            ),
            group = group,
            i = i,
            subj = subj,
            day = day,
            hour = hour,
            min = min,
            parent = parent,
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
        .join(format!("nnus-thread-bench-{}", std::process::id()));
    fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let db_path = work_dir.join("meta.sqlite");

    let writer =
        StoreWriter::open(&db_path).map_err(|e| e.to_string())?;
    let acct = writer
        .ensure_account("nntp", "local", "{}")
        .map_err(|e| e.to_string())?;

    let corpus_label: &str;
    let target_group = "gmane.emacs.devel";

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
                batch.push(row);
                if batch.len() >= BATCH_SIZE {
                    let send = std::mem::replace(
                        &mut batch,
                        Vec::with_capacity(BATCH_SIZE),
                    );
                    writer
                        .import_overviews(acct, send)
                        .map_err(|e| e.to_string())?;
                }
            }
        }
        if !batch.is_empty() {
            writer
                .import_overviews(acct, batch)
                .map_err(|e| e.to_string())?;
        }
    } else {
        corpus_label = "synthetic_10000";
        let all = synthetic_rows(10_000);
        for chunk in all.chunks(BATCH_SIZE) {
            writer
                .import_overviews(acct, chunk.to_vec())
                .map_err(|e| e.to_string())?;
        }
    }

    let t_reth = Instant::now();
    let reth = rethread(&writer, None).map_err(|e| e.to_string())?;
    let rethread_secs = t_reth.elapsed().as_secs_f64();
    writer.shutdown().map_err(|e| e.to_string())?;

    let reader =
        StoreReader::open(&db_path).map_err(|e| e.to_string())?;
    let target_fid = reader
        .resolve_folder(target_group)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("missing folder {target_group}"))?;

    let empty = HashSet::new();
    let t_snap = Instant::now();
    let snap = ThreadSnapshot::build(
        &reader,
        target_fid,
        1,
        ViewMode::Threaded,
        SortOrder::Activity,
        &empty,
    )
    .map_err(|e| e.to_string())?;
    let snap_ms = t_snap.elapsed().as_secs_f64() * 1e3;
    let snap_heap_mib =
        (snap.estimated_heap_bytes() as f64) / (1024.0 * 1024.0);

    // Warm up and measure 1,000 anchored 70-row slices (including
    // periodic anchor_fallback misses).
    let total = snap.len();
    let _ = snap.slice_window(
        &reader,
        None,
        WindowAnchorPos::First,
        None,
        10,
        59,
    );
    let mut slice_us = Vec::with_capacity(1000);
    for i in 0..1000usize {
        let anchor = if i % 10 == 9 {
            // Trigger anchor_fallback with non-existent aid.
            Some(Aid::new(999_999_999))
        } else if total > 0 {
            let pick = (i * 347) % total;
            Some(Aid::new(i64::from(snap.entries()[pick].aid)))
        } else {
            None
        };
        let t0 = Instant::now();
        let sl = snap
            .slice_window(
                &reader,
                anchor,
                WindowAnchorPos::First,
                Some(i % total.max(1)),
                10,
                59,
            )
            .map_err(|e| e.to_string())?;
        std::hint::black_box(sl.rows.len());
        slice_us.push(t0.elapsed().as_secs_f64() * 1e6);
    }
    let slice_p99 = p99_us(&mut slice_us);

    let inv = &reth.invariants;
    let _ = fs::remove_dir_all(&work_dir);

    Ok(format!(
        concat!(
            "{{\"suite\":\"rust_thread\",\"corpus\":\"{corpus}\",",
            "\"replayed\":{replayed},\"rethread_secs\":{rsecs:.3},",
            "\"invariants_ok\":{inv_ok},",
            "\"i1\":{i1},\"i2\":{i2},\"i3\":{i3},",
            "\"phantoms\":{ph},\"endpoint_phantoms\":{eph},",
            "\"cycles_broken\":{cyc},",
            "\"subject_fallbacks\":{sfb},",
            "\"snapshot_folder\":\"{folder}\",",
            "\"snapshot_rows\":{srows},",
            "\"snapshot_ms\":{sms:.2},",
            "\"snapshot_heap_mib\":{smib:.2},",
            "\"slice_70_p99_us\":{sp99:.2}}}\n"
        ),
        corpus = corpus_label,
        replayed = reth.replayed_messages,
        rsecs = rethread_secs,
        inv_ok = inv.ok,
        i1 = inv.i1_violations,
        i2 = inv.i2_violations,
        i3 = inv.i3_violations,
        ph = inv.phantoms,
        eph = reth.endpoint_phantoms,
        cyc = inv.cycles_broken,
        sfb = inv.subject_fallbacks,
        folder = target_group,
        srows = snap.len(),
        sms = snap_ms,
        smib = snap_heap_mib,
        sp99 = slice_p99,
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
            eprintln!("nnus-bench(thread): {err}");
            ExitCode::FAILURE
        }
    }
}
