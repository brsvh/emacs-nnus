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

//! `.nnpk` packfile compression, random decompression, and read
//! benchmark harness.
//!
//! Uses a deterministic synthetic RFC 5322 corpus by default so
//! `make bench` works offline anywhere.  When `NNUS_BENCH_CORPUS`
//! points to a directory containing `corpus.bin` and `corpus.idx`,
//! benchmarks the full real corpus against pack throughput targets.

use std::env;
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::process::ExitCode;
use std::time::Instant;

use nnus_core::{Aid, PackId};
use nnus_pack::{
    DICT_SIZE_BYTES, PackDict, PackReader, PackWriter, Pool,
    RecordKind,
};

struct CorpusEntry {
    offset: u64,
    len: usize,
}

fn load_real_index(dir: &Path) -> Result<Vec<CorpusEntry>, String> {
    let idx_file = File::open(dir.join("corpus.idx"))
        .map_err(|e| e.to_string())?;
    let reader = BufReader::new(idx_file);
    let mut entries = Vec::new();
    for line in reader.lines() {
        let line = line.map_err(|e| e.to_string())?;
        let mut parts = line.split_whitespace();
        let _group = parts.next();
        let _num = parts.next();
        let (Some(off_s), Some(len_s)) = (parts.next(), parts.next())
        else {
            continue;
        };
        if let (Ok(offset), Ok(len)) =
            (off_s.parse::<u64>(), len_s.parse::<usize>())
        {
            entries.push(CorpusEntry { offset, len });
        }
    }
    Ok(entries)
}

fn synthetic_corpus(count: usize) -> Vec<Vec<u8>> {
    let mut out = Vec::with_capacity(count);
    for idx in 0..count {
        let mut msg = format!(
            concat!(
                "Path: news.gmane.io!not-for-mail\r\n",
                "From: Contributor {} <dev{}@gnu.org>\r\n",
                "Newsgroups: gmane.emacs.devel\r\n",
                "Subject: Re: [PATCH {}/100] Packfile benchmark\r\n",
                "Date: Fri, 25 Dec 2026 12:{:02}:{:02} +0000\r\n",
                "Message-ID: <bench-{}@lists.gnu.org>\r\n",
                "References: <root-{}@lists.gnu.org>\r\n",
                "MIME-Version: 1.0\r\n",
                "Content-Type: text/plain; charset=utf-8\r\n",
                "\r\n"
            ),
            idx,
            idx % 50,
            idx % 100,
            idx % 60,
            (idx * 13) % 60,
            idx,
            idx / 8
        )
        .into_bytes();
        let lines = 15 + (idx % 45);
        for l in 0..lines {
            let h = idx.wrapping_mul(2_654_435_761);
            let line =
                format!("Line {l} of msg {idx}, Emacs {h}\r\n");
            msg.extend_from_slice(line.as_bytes());
        }
        out.push(msg);
    }
    out
}

fn run_bench() -> Result<String, String> {
    let work_dir = env::temp_dir()
        .join(format!("nnus-pack-bench-{}", std::process::id()));
    fs::create_dir_all(&work_dir).map_err(|e| e.to_string())?;
    let pack_path = work_dir.join("pk-000001.nnpk");

    let (corpus_label, articles): (&str, Vec<Vec<u8>>) =
        if let Ok(corpus_dir) = env::var("NNUS_BENCH_CORPUS")
            && !corpus_dir.is_empty()
            && Path::new(&corpus_dir).join("corpus.bin").is_file()
        {
            let dir = Path::new(&corpus_dir);
            let mut idx = load_real_index(dir)?;
            if let Ok(lim_s) = env::var("NNUS_BENCH_LIMIT")
                && let Ok(lim) = lim_s.parse::<usize>()
                && lim < idx.len()
            {
                idx.truncate(lim);
            }
            let bin = File::open(dir.join("corpus.bin"))
                .map_err(|e| e.to_string())?;
            let mut arts = Vec::with_capacity(idx.len());
            for e in idx {
                let mut buf = vec![0u8; e.len];
                bin.read_exact_at(&mut buf, e.offset)
                    .map_err(|err| err.to_string())?;
                arts.push(buf);
            }
            ("real_corpus", arts)
        } else {
            ("synthetic_2000", synthetic_corpus(2000))
        };

    let n = articles.len();
    let sample_step = (n / 2000).max(1);
    let samples: Vec<&[u8]> = articles
        .iter()
        .step_by(sample_step)
        .take(2000)
        .map(Vec::as_slice)
        .collect();

    let t_train = Instant::now();
    let dict =
        PackDict::train(1, "global", &samples, DICT_SIZE_BYTES)
            .map_err(|e| e.to_string())?;
    let train_secs = t_train.elapsed().as_secs_f64();

    let pid = PackId::new(1).map_err(|e| e.to_string())?;
    let mut writer = PackWriter::create(
        &pack_path,
        Pool::Persistent,
        pid,
        Some(&dict),
    )
    .map_err(|e| e.to_string())?;

    let mut raw_total = 0u64;
    let mut comp_total = 0u64;
    let mut locs = Vec::with_capacity(n);

    let t_comp = Instant::now();
    for (i, art) in articles.iter().enumerate() {
        let rec = writer
            .append(
                Aid::new((i as i64) + 1),
                RecordKind::ArticleRaw,
                art,
            )
            .map_err(|e| e.to_string())?;
        raw_total += u64::from(rec.raw_len);
        comp_total += u64::from(rec.comp_len);
        locs.push((rec.loc, u64::from(rec.raw_len)));
    }
    let comp_secs = t_comp.elapsed().as_secs_f64();

    let t_seal = Instant::now();
    let _seal = writer.seal().map_err(|e| e.to_string())?;
    let seal_ms = t_seal.elapsed().as_secs_f64() * 1e3;

    let ratio = (raw_total as f64) / (comp_total.max(1) as f64);
    let comp_mibs =
        (raw_total as f64) / (1024.0 * 1024.0) / comp_secs;

    let reader = PackReader::open(&pack_path, Some(&dict))
        .map_err(|e| e.to_string())?;

    // Measure single-pread hit rate (up to 20k random samples)
    // and random single-frame decompression latency.
    let probe_count = n.min(20_000);
    let mut hits = 0usize;
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    let t_read = Instant::now();
    for _ in 0..probe_count {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        let idx =
            usize::try_from((state >> 33) % (n as u64)).unwrap_or(0);
        let (loc, hint) = locs[idx];
        let rec = reader
            .read_loc(loc, Some(hint))
            .map_err(|e| e.to_string())?;
        std::hint::black_box(rec.raw.len());
        if rec.single_pread {
            hits += 1;
        }
    }
    let read_us =
        (t_read.elapsed().as_secs_f64() * 1e6) / (probe_count as f64);
    let hit_rate = (hits as f64) / (probe_count as f64);

    let _ = fs::remove_dir_all(&work_dir);

    Ok(format!(
        concat!(
            "{{\"suite\":\"rust_pack\",\"corpus\":\"{corpus}\",",
            "\"articles\":{n},\"raw_bytes\":{raw_total},",
            "\"comp_bytes\":{comp_total},\"ratio\":{ratio:.4},",
            "\"train_64k_secs\":{train_secs:.4},",
            "\"compress_mibs\":{comp_mibs:.2},",
            "\"seal_ms\":{seal_ms:.3},",
            "\"random_read_us\":{read_us:.3},",
            "\"single_pread_hit_rate\":{hit_rate:.5}}}\n"
        ),
        corpus = corpus_label,
        n = n,
        raw_total = raw_total,
        comp_total = comp_total,
        ratio = ratio,
        train_secs = train_secs,
        comp_mibs = comp_mibs,
        seal_ms = seal_ms,
        read_us = read_us,
        hit_rate = hit_rate,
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
            eprintln!("nnus-bench(pack): {err}");
            ExitCode::FAILURE
        }
    }
}
