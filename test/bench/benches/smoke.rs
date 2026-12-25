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

//! Minimal smoke benchmark harness for `nnus`.

use std::env;
use std::fs;
use std::process::ExitCode;
use std::time::Instant;

fn main() -> ExitCode {
    let start = Instant::now();
    let version = std::hint::black_box(nnus_core::PACKAGE_VERSION);
    let elapsed_us = nnus_bench::duration_us(start.elapsed());

    let payload = format!(
        concat!(
            "{{\"suite\":\"rust\",\"version\":\"{version}\",",
            "\"smoke_us\":{elapsed_us:.3}}}\n"
        ),
        version = version,
        elapsed_us = elapsed_us,
    );

    if let Ok(path) = env::var("NNUS_BENCH_OUT")
        && !path.is_empty()
    {
        if let Err(err) = fs::write(&path, &payload) {
            eprintln!("nnus-bench: failed to write {path}: {err}");
            return ExitCode::FAILURE;
        }
    } else {
        print!("{payload}");
    }

    ExitCode::SUCCESS
}
