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

//! Structured error types for `nnus-maildir`.

use std::io;
use std::path::PathBuf;

use thiserror::Error;

/// Errors produced by Maildir discovery, parsing, scanning, and I/O.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MaildirError {
    /// Underlying filesystem I/O error.
    #[error("maildir I/O error: {0}")]
    Io(#[from] io::Error),

    /// Core configuration or path error.
    #[error("maildir core error: {0}")]
    Core(#[from] nnus_core::CoreError),

    /// Provided root or folder path is invalid or not a directory.
    #[error("invalid maildir path '{path}': {reason}")]
    InvalidPath {
        /// Offending filesystem path.
        path: PathBuf,
        /// Human-readable diagnostic reason.
        reason: String,
    },

    /// Malformed Maildir entry filename (empty, slash, or control
    /// bytes).
    #[error("invalid maildir filename '{0}'")]
    InvalidFilename(String),

    /// Entry could not be located even after `base_prefix`
    /// relocation across `cur/` and `new/`.
    #[error(
        "maildir entry '{filename}' (prefix '{base_prefix}') \
        not found in '{folder}'"
    )]
    EntryNotFound {
        /// Folder path searched.
        folder: PathBuf,
        /// Cached filename originally requested.
        filename: String,
        /// Prefix before `:2,` used for relocation.
        base_prefix: String,
    },

    /// Attempted to create or rename onto an existing folder.
    #[error("maildir folder already exists: '{0}'")]
    FolderExists(PathBuf),

    /// Attempted to delete a non-empty Maildir folder without
    /// `force: true`.
    #[error(
        "maildir folder '{path}' is not empty ({count} messages); \
        pass force to delete"
    )]
    FolderNotEmpty {
        /// Folder path that still contains messages.
        path: PathBuf,
        /// Count of remaining messages in `cur/` and `new/`.
        count: usize,
    },
}
