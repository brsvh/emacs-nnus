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

//! Shared helpers for `nnus` Rust benchmarks.

use std::time::Duration;

/// Convert a [`Duration`] to microseconds as an `f64`.
#[must_use]
pub fn duration_us(elapsed: Duration) -> f64 {
    elapsed.as_secs_f64() * 1_000_000.0
}
