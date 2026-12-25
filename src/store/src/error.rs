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

//! Error taxonomy for `nnus-store`.

use std::io;

use thiserror::Error;

/// Errors returned by SQLite storage, bitmap codecs, and recovery.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum StoreError {
    /// Underlying SQLite error.
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// Filesystem I/O error (directory creation or bitmap decoding).
    #[error("store I/O error: {0}")]
    Io(#[from] io::Error),

    /// Unknown or invalid input argument (such as range syntax).
    #[error("invalid argument: {0}")]
    InvalidInput(String),

    /// Requested account or folder does not exist.
    #[error("entity not found: {0}")]
    NotFound(String),

    /// Dedicated writer thread exited or dropped its channel.
    #[error("store writer thread is closed")]
    WriterClosed,

    /// Bitmap serialization or journal blob decoding failed.
    #[error("corrupt bitmap or journal blob: {0}")]
    CorruptBitmap(String),

    /// Database verification detected schema or bitmap discrepancy.
    #[error("store verification failed: {0}")]
    VerificationFailed(String),
}
