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

//! Error taxonomy for `nnus-pack`.

use std::io;

use nnus_core::{CoreError, PackId};
use thiserror::Error;

/// Errors produced by `.nnpk` packfile and Zstd dictionary I/O.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PackError {
    /// Core domain validation error (such as invalid `PackId` or
    /// unaligned `PackLoc`).
    #[error(transparent)]
    Core(#[from] CoreError),

    /// File header does not start with `NNUSPK01`.
    #[error("invalid packfile magic header")]
    InvalidMagic,

    /// Unsupported `.nnpk` format version.
    #[error("unsupported packfile version {0}")]
    UnsupportedVersion(u16),

    /// Unknown pool tag byte in file header.
    #[error("invalid pack pool tag {0}")]
    InvalidPool(u8),

    /// Unknown record kind byte.
    #[error("invalid record kind {0}")]
    InvalidRecordKind(u8),

    /// Unknown record codec byte.
    #[error("invalid record codec {0}")]
    InvalidCodec(u8),

    /// Record header at `offset` lacks `NNUF` magic.
    #[error("invalid record magic at offset {offset}")]
    InvalidRecordMagic {
        /// Byte offset where corruption occurred.
        offset: u64,
    },

    /// Record offset is below 64 bytes or not 8-byte aligned.
    #[error("unaligned or invalid record offset {0}")]
    InvalidOffset(u64),

    /// Packfile requires a Zstd dictionary that was not provided.
    #[error("packfile requires dictionary id {dict_id}")]
    MissingDict {
        /// Missing dictionary identifier.
        dict_id: u32,
    },

    /// Dictionary identifier `0` is reserved for un-dictionaried
    /// packs.
    #[error("dictionary id must be non-zero")]
    InvalidDictId,

    /// Dictionary SHA-256 8-byte prefix does not match pack header.
    #[error("dictionary SHA-256 prefix mismatch")]
    DictMismatch {
        /// 8-byte prefix recorded in the pack header.
        expected: [u8; 8],
        /// 8-byte prefix computed from the supplied dictionary.
        actual: [u8; 8],
    },

    /// Decompressed bytes failed `raw_xxh3` integrity verification.
    #[error("record xxh3 mismatch at offset {offset}")]
    ChecksumMismatch {
        /// Byte offset of the corrupt record.
        offset: u64,
        /// Expected checksum from record header.
        expected: u64,
        /// Actual checksum of decompressed bytes.
        actual: u64,
    },

    /// Sealed footer (`NNUSIDX1`) is truncated or corrupted.
    #[error("corrupt packfile footer: {0}")]
    CorruptFooter(&'static str),

    /// Attempted to look up a `PackLoc` belonging to another pack.
    #[error("pack id mismatch: expected {expected}, got {actual}")]
    PackIdMismatch {
        /// Pack ID of the opened file.
        expected: PackId,
        /// Pack ID encoded in the requested `PackLoc`.
        actual: PackId,
    },

    /// Payload length cannot be represented in `u32`.
    #[error("record payload length {0} exceeds 4 GiB limit")]
    PayloadTooLarge(usize),

    /// Attempted to append to a packfile that is already sealed.
    #[error("cannot append to an already sealed packfile")]
    AlreadySealed,

    /// Dictionary training failed (for example insufficient samples).
    #[error("dictionary training failed: {0}")]
    DictTrain(String),

    /// Zstd compression or decompression error.
    #[error("zstd codec error: {0}")]
    Zstd(String),

    /// Underlying filesystem I/O error.
    #[error("packfile I/O error: {0}")]
    Io(#[from] io::Error),
}
