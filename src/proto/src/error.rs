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

//! Wire-protocol error taxonomy for `nnus-proto`.

use std::io;

use thiserror::Error;

use crate::{MAX_BLOB_BYTES, MAX_JSON_BYTES};

/// Errors produced while encoding, decoding, or validating IPC
/// frames.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ProtoError {
    /// Header bytes are not 16 lowercase hex digits, a valid kind
    /// byte, and a trailing newline.
    #[error("malformed 18-byte IPC frame header")]
    InvalidHeader,

    /// JSON payload length exceeds the 4 MiB hard wire limit.
    #[error(
        "JSON length {0} exceeds wire limit ({MAX_JSON_BYTES} bytes)"
    )]
    JsonTooLarge(usize),

    /// Binary blob length exceeds the 64 MiB hard wire limit.
    #[error(
        "blob length {0} exceeds wire limit ({MAX_BLOB_BYTES} bytes)"
    )]
    BlobTooLarge(usize),

    /// Stream ended in the middle of a frame header or payload.
    #[error("unexpected EOF while reading IPC frame")]
    UnexpectedEof,

    /// JSON serialization or deserialization failed.
    #[error("invalid JSON envelope: {0}")]
    Json(#[from] serde_json::Error),

    /// Underlying synchronous reader or writer failed.
    #[error("IPC stream I/O error: {0}")]
    Io(#[from] io::Error),
}
