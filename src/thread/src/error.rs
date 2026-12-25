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

//! Non-exhaustive error types for `nnus-thread`.

use nnus_store::StoreError;
use thiserror::Error;

/// Errors returned by thread stitching, rethreading, and snapshot
/// operations.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ThreadError {
    /// Underlying store engine error.
    #[error("store error: {0}")]
    Store(#[from] StoreError),

    /// Direct SQLite query error.
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    /// Requested snapshot version has been evicted from the 2-version
    /// view ring.
    #[error(
        "snapshot {requested} expired (current version is {current})"
    )]
    SnapExpired {
        /// Snapshot version requested by caller.
        requested: u64,
        /// Latest active snapshot version.
        current: u64,
    },

    /// Target folder identifier or name was not found.
    #[error("folder not found: {0}")]
    FolderNotFound(String),

    /// Caller supplied an invalid CLI or API argument.
    #[error("invalid argument: {0}")]
    InvalidArg(String),
}
