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

//! Error types for the `nnus-index` full-text search crate.

use std::io;

use nnus_pack::PackError;
use nnus_store::StoreError;
use thiserror::Error;

/// Errors produced by Tantivy indexing and query evaluation.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum IndexError {
    /// Filesystem I/O failure.
    #[error("index I/O error: {0}")]
    Io(#[from] io::Error),

    /// Tantivy index, writer, or query error.
    #[error("search index error: {0}")]
    Tantivy(#[from] tantivy::TantivyError),

    /// Underlying SQLite metadata store failure.
    #[error("metadata store error: {0}")]
    Store(#[from] StoreError),

    /// Packfile read or decompression failure.
    #[error("packfile error: {0}")]
    Pack(#[from] PackError),

    /// JSON serialization or payload parse failure.
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Malformed user search query syntax.
    #[error("invalid search query: {0}")]
    InvalidQuery(String),

    /// Invalid caller input (such as an empty path).
    #[error("invalid index input: {0}")]
    InvalidInput(String),
}
