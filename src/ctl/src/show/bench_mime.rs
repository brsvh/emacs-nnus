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

//! `nnusctl bench mime` synthetic and corpus MIME decode benchmark.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use nnus_mime::{DecodeOptions, MimeClass, decode_article};
use serde::Serialize;

use crate::args::{ArgCursor, next_opt, take_opt, usage_error};

/// Summary report emitted by `nnusctl bench mime <dir> --json`.
#[derive(Debug, Clone, Serialize)]
struct MimeBenchReport {
    corpus_dir: String,
    articles: usize,
    raw_bytes: u64,
    parts_total: usize,
    utf8_lf_valid: bool,
    single_thread_secs: f64,
    single_thread_articles_per_sec: f64,
    single_thread_mib_per_sec: f64,
    patch_64k_samples: usize,
    patch_64k_p50_ms: f64,
    patch_64k_p95_ms: f64,
    patch_64k_p99_ms: f64,
    class_counts: ClassCounts,
}

#[derive(Debug, Clone, Default, Serialize)]
struct ClassCounts {
    multipart: usize,
    html: usize,
    attachment: usize,
    signed: usize,
    encrypted: usize,
    patch: usize,
    non_utf8: usize,
    binary: usize,
}

/// Dispatch `nnusctl bench mime DIR [--json]`.
pub(crate) fn run_bench_mime(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut dir: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("bench mime", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    "Usage: nnusctl bench mime DIR [--json]"
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            other if !other.starts_with('-') && dir.is_none() => {
                if other.is_empty() {
                    return usage_error(
                        err,
                        "bench mime: DIR path cannot be empty",
                    );
                }
                dir = Some(PathBuf::from(other));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let Some(corpus_dir) = dir else {
        let _ = writeln!(err, "bench mime: DIR is required");
        return ExitCode::from(2);
    };

    let mut paths: Vec<PathBuf> = match fs::read_dir(&corpus_dir) {
        Ok(rd) => rd
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.is_file())
            .collect(),
        Err(e) => {
            let _ = writeln!(
                err,
                "bench mime: failed reading {}: {e}",
                corpus_dir.display()
            );
            return ExitCode::FAILURE;
        }
    };
    paths.sort();

    let mut raws: Vec<Vec<u8>> = Vec::with_capacity(paths.len());
    let mut total_bytes = 0u64;
    for p in &paths {
        match fs::read(p) {
            Ok(b) => {
                total_bytes += b.len() as u64;
                raws.push(b);
            }
            Err(e) => {
                let _ = writeln!(
                    err,
                    "bench mime: failed reading {}: {e}",
                    p.display()
                );
                return ExitCode::FAILURE;
            }
        }
    }

    let opts = DecodeOptions::default();
    let started = Instant::now();
    let mut parts_total = 0usize;
    let mut utf8_lf_valid = true;
    let mut counts = ClassCounts::default();

    for raw in &raws {
        let dec = decode_article(raw, &opts);
        parts_total += dec.parts.len();
        let mc = dec.mime_class;
        if mc.contains(MimeClass::MULTIPART) {
            counts.multipart += 1;
        }
        if mc.contains(MimeClass::HTML) {
            counts.html += 1;
        }
        if mc.contains(MimeClass::ATTACHMENT) {
            counts.attachment += 1;
        }
        if mc.contains(MimeClass::SIGNED) {
            counts.signed += 1;
        }
        if mc.contains(MimeClass::ENCRYPTED) {
            counts.encrypted += 1;
        }
        if mc.contains(MimeClass::PATCH) {
            counts.patch += 1;
        }
        if mc.contains(MimeClass::NON_UTF8) {
            counts.non_utf8 += 1;
        }
        if mc.contains(MimeClass::BINARY) {
            counts.binary += 1;
        }
        for p in &dec.parts {
            if let Some(txt) = p.payload.as_text()
                && txt.as_bytes().contains(&b'\r')
            {
                utf8_lf_valid = false;
            }
        }
    }
    let secs = started.elapsed().as_secs_f64().max(1e-9);
    let art_per_sec = (raws.len() as f64) / secs;
    let mib_per_sec = (total_bytes as f64) / (1024.0 * 1024.0) / secs;

    // Synthesize a 64 KiB git patch email and measure P50/P95/P99.
    let patch_64k = make_64k_patch_email();
    let samples = 200usize;
    let mut lats = Vec::with_capacity(samples);
    for _ in 0..samples {
        let t0 = Instant::now();
        let dec = decode_article(&patch_64k, &opts);
        std::hint::black_box(&dec);
        lats.push(t0.elapsed().as_secs_f64() * 1e3);
    }
    lats.sort_by(f64::total_cmp);
    let pct = |p: usize| -> f64 {
        let idx = ((lats.len() * p) / 100).min(lats.len() - 1);
        lats[idx]
    };

    let report = MimeBenchReport {
        corpus_dir: corpus_dir.display().to_string(),
        articles: raws.len(),
        raw_bytes: total_bytes,
        parts_total,
        utf8_lf_valid,
        single_thread_secs: secs,
        single_thread_articles_per_sec: art_per_sec,
        single_thread_mib_per_sec: mib_per_sec,
        patch_64k_samples: samples,
        patch_64k_p50_ms: pct(50),
        patch_64k_p95_ms: pct(95),
        patch_64k_p99_ms: pct(99),
        class_counts: counts,
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "bench mime: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "mime bench articles={} secs={:.3} ",
                "rate={:.0} art/s throughput={:.1} MiB/s ",
                "patch64k_p95={:.3}ms utf8_lf={}"
            ),
            report.articles,
            report.single_thread_secs,
            report.single_thread_articles_per_sec,
            report.single_thread_mib_per_sec,
            report.patch_64k_p95_ms,
            report.utf8_lf_valid,
        );
    }
    if report.utf8_lf_valid {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn make_64k_patch_email() -> Vec<u8> {
    let mut s = String::with_capacity(68 * 1024);
    s.push_str("From: Dev <dev@gnu.org>\r\n");
    s.push_str("Subject: [PATCH] Optimize MIME parser\r\n");
    s.push_str("Date: Fri, 26 Dec 2026 07:00:00 +0000\r\n");
    s.push_str("Message-ID: <patch64k@gnu.org>\r\n");
    s.push_str("Content-Type: text/plain; charset=utf-8\r\n\r\n");
    s.push_str("Here is a 64 KiB patch for testing.\r\n\r\n");
    s.push_str("diff --git a/src/foo.c b/src/foo.c\r\n");
    s.push_str("--- a/src/foo.c\r\n");
    s.push_str("+++ b/src/foo.c\r\n");
    s.push_str("@@ -1,600 +1,600 @@\r\n");
    let mut idx = 0usize;
    while s.len() < 65_536 {
        s.push_str(&format!(
            "-    old_function_call_{idx:04}(ctx, buffer, len);\r\n"
        ));
        s.push_str(&format!(
            "+    new_function_call_{idx:04}(ctx, buffer, len);\r\n"
        ));
        idx += 1;
    }
    s.push_str("-- \r\nDev\r\n");
    s.into_bytes()
}
