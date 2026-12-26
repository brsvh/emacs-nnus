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

//! Structured error types for `nnus-core`.

use thiserror::Error;

/// Domain and path resolution errors produced by `nnus-core`.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum CoreError {
    /// A pack identifier was zero or exceeded `2^31 - 1`.
    #[error("pack id {0} out of valid range 1..=2147483647")]
    InvalidPackId(u32),

    /// A pack record offset was not 8-byte aligned or exceeded
    /// addressable range.
    #[error("invalid pack record offset {0}")]
    InvalidPackOffset(u64),

    /// A packed 64-bit `PackLoc` value failed range or sign checks.
    #[error("invalid packed location {0}")]
    InvalidPackLoc(i64),

    /// Neither an XDG base variable nor `HOME` was set to an absolute
    /// directory.
    #[error("missing absolute HOME or XDG base directory for {0}")]
    MissingBaseDir(&'static str),

    /// Configuration TOML failed to parse or violated schema rules.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
}
