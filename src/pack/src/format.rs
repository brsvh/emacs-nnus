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

//! Little-endian binary structures for `.nnpk` packfiles.

use nnus_core::{Aid, PackId};
use serde::{Deserialize, Serialize};
use xxhash_rust::xxh3::xxh3_64;

use crate::PackError;

/// Packfile format magic bytes (`NNUSPK01`).
pub const PACK_MAGIC: [u8; 8] = *b"NNUSPK01";

/// Current `.nnpk` binary format version.
pub const PACK_VERSION: u16 = 1;

/// Fixed byte size of [`FileHeader`].
pub const FILE_HEADER_LEN: usize = 64;

/// File header flag bit 0: `NNUSIDX1` footer is present (sealed).
pub const FLAG_SEALED: u16 = 0x0001;

/// Record magic (`0x4655_4E4E`, little-endian `"NNUF"`).
pub const RECORD_MAGIC: u32 = 0x4655_4E4E;

/// Fixed byte size of [`RecordHeader`].
pub const RECORD_HEADER_LEN: usize = 32;

/// Fixed byte size of one [`FooterEntry`].
pub const FOOTER_ENTRY_LEN: usize = 24;

/// Footer trailer magic bytes (`NNUSIDX1`).
pub const FOOTER_MAGIC: [u8; 8] = *b"NNUSIDX1";

/// Fixed byte size of [`FooterTrailer`].
pub const FOOTER_TRAILER_LEN: usize = 32;

/// Target persistent packfile size before sealing (256 MiB).
pub const PERSISTENT_TARGET_BYTES: u64 = 256 * 1024 * 1024;

/// Alias for [`PERSISTENT_TARGET_BYTES`].
pub const ARCHIVE_TARGET_BYTES: u64 = PERSISTENT_TARGET_BYTES;

/// Target generational cache packfile size before rotation (64 MiB).
pub const CACHE_TARGET_BYTES: u64 = 64 * 1024 * 1024;

const MIN_PREAD_WINDOW: usize = 4 * 1024;
const DEFAULT_PREAD_WINDOW: usize = 16 * 1024;
const MAX_PREAD_WINDOW: usize = 256 * 1024;

/// Storage pool tag recorded in [`FileHeader::pool`].
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Pool {
    /// Permanent persistent pool (`$XDG_DATA_HOME/nnus/persistent/`).
    Persistent = 0,
    /// Ephemeral generational cache (`$XDG_CACHE_HOME/nnus/cache/`).
    Cache = 1,
}

impl Pool {
    /// Decode a pool tag from its wire byte.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::InvalidPool`] for unknown byte values.
    pub const fn from_byte(byte: u8) -> Result<Self, PackError> {
        match byte {
            0 => Ok(Self::Persistent),
            1 => Ok(Self::Cache),
            other => Err(PackError::InvalidPool(other)),
        }
    }

    /// Return the lowercase string name of this pool.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Persistent => "persistent",
            Self::Cache => "cache",
        }
    }
}

/// Record category recorded in [`RecordHeader::kind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum RecordKind {
    /// Unmodified raw RFC 5322 article bytes.
    ArticleRaw = 1,
    /// Historical feed entry revision snapshot.
    Revision = 2,
    /// Append-only tombstone marker.
    Tombstone = 3,
    /// Outgoing message snapshot.
    Outgoing = 4,
}

impl RecordKind {
    /// Decode a record kind from its wire byte.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::InvalidRecordKind`] for unknown bytes.
    pub const fn from_byte(byte: u8) -> Result<Self, PackError> {
        match byte {
            1 => Ok(Self::ArticleRaw),
            2 => Ok(Self::Revision),
            3 => Ok(Self::Tombstone),
            4 => Ok(Self::Outgoing),
            other => Err(PackError::InvalidRecordKind(other)),
        }
    }
}

/// Compression codec recorded in [`RecordHeader::codec`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Codec {
    /// Uncompressed raw payload.
    Stored = 0,
    /// Standalone Zstd frame without dictionary.
    Zstd = 1,
    /// Standalone Zstd frame compressed with pack dictionary.
    ZstdDict = 2,
}

impl Codec {
    /// Decode a codec tag from its wire byte.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::InvalidCodec`] for unknown bytes.
    pub const fn from_byte(byte: u8) -> Result<Self, PackError> {
        match byte {
            0 => Ok(Self::Stored),
            1 => Ok(Self::Zstd),
            2 => Ok(Self::ZstdDict),
            other => Err(PackError::InvalidCodec(other)),
        }
    }
}

/// 64-byte `.nnpk` file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileHeader {
    /// Format version (`PACK_VERSION == 1`).
    pub version: u16,
    /// Bitflags (`FLAG_SEALED` indicates `NNUSIDX1` footer exists).
    pub flags: u16,
    /// Storage pool (`Persistent` or `Cache`).
    pub pool: Pool,
    /// Positive 31-bit pack identifier.
    pub pack_id: PackId,
    /// Dictionary identifier (`0` when no dictionary is bound).
    pub dict_id: u32,
    /// First 8 bytes of SHA-256 of the bound dictionary (zeros if
    /// `dict_id == 0`).
    pub dict_sha256: [u8; 8],
    /// Creation timestamp in Unix seconds.
    pub created: i64,
}

impl FileHeader {
    /// Return `true` if `FLAG_SEALED` is set.
    #[must_use]
    pub const fn is_sealed(&self) -> bool {
        (self.flags & FLAG_SEALED) != 0
    }

    /// Encode this header into its 64-byte little-endian layout.
    #[must_use]
    pub fn encode(&self) -> [u8; FILE_HEADER_LEN] {
        let mut buf = [0u8; FILE_HEADER_LEN];
        buf[0..8].copy_from_slice(&PACK_MAGIC);
        buf[8..10].copy_from_slice(&self.version.to_le_bytes());
        buf[10..12].copy_from_slice(&self.flags.to_le_bytes());
        buf[12] = self.pool as u8;
        buf[16..24].copy_from_slice(
            &u64::from(self.pack_id.get()).to_le_bytes(),
        );
        buf[24..28].copy_from_slice(&self.dict_id.to_le_bytes());
        buf[28..36].copy_from_slice(&self.dict_sha256);
        buf[36..44].copy_from_slice(&self.created.to_le_bytes());
        buf
    }

    /// Decode and validate a 64-byte `.nnpk` file header.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::InvalidMagic`],
    /// [`PackError::UnsupportedVersion`],
    /// [`PackError::InvalidPool`], or [`PackError::Core`].
    pub fn decode(
        buf: &[u8; FILE_HEADER_LEN],
    ) -> Result<Self, PackError> {
        if buf[0..8] != PACK_MAGIC {
            return Err(PackError::InvalidMagic);
        }
        let version = u16::from_le_bytes([buf[8], buf[9]]);
        if version != PACK_VERSION {
            return Err(PackError::UnsupportedVersion(version));
        }
        let flags = u16::from_le_bytes([buf[10], buf[11]]);
        let pool = Pool::from_byte(buf[12])?;
        let raw_id = u64::from_le_bytes([
            buf[16], buf[17], buf[18], buf[19], buf[20], buf[21],
            buf[22], buf[23],
        ]);
        let id_u32 = u32::try_from(raw_id).map_err(|_| {
            nnus_core::CoreError::InvalidPackId(u32::MAX)
        })?;
        let pack_id = PackId::new(id_u32)?;
        let dict_id =
            u32::from_le_bytes([buf[24], buf[25], buf[26], buf[27]]);
        let mut dict_sha256 = [0u8; 8];
        dict_sha256.copy_from_slice(&buf[28..36]);
        let created = i64::from_le_bytes([
            buf[36], buf[37], buf[38], buf[39], buf[40], buf[41],
            buf[42], buf[43],
        ]);

        Ok(Self {
            version,
            flags,
            pool,
            pack_id,
            dict_id,
            dict_sha256,
            created,
        })
    }
}

/// 32-byte `.nnpk` record header (8-byte aligned in file).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecordHeader {
    /// Record payload category.
    pub kind: RecordKind,
    /// Compression codec.
    pub codec: Codec,
    /// Record flags (`0`: raw unmodified RFC 5322 bytes).
    pub rflags: u16,
    /// Article identifier.
    pub aid: Aid,
    /// Original uncompressed byte length.
    pub raw_len: u32,
    /// Stored payload byte length.
    pub comp_len: u32,
    /// `XXH3-64` checksum of the uncompressed raw bytes.
    pub raw_xxh3: u64,
}

impl RecordHeader {
    /// Encode this header into its 32-byte little-endian layout.
    #[must_use]
    pub fn encode(&self) -> [u8; RECORD_HEADER_LEN] {
        let mut buf = [0u8; RECORD_HEADER_LEN];
        buf[0..4].copy_from_slice(&RECORD_MAGIC.to_le_bytes());
        buf[4] = self.kind as u8;
        buf[5] = self.codec as u8;
        buf[6..8].copy_from_slice(&self.rflags.to_le_bytes());
        buf[8..16].copy_from_slice(&self.aid.get().to_le_bytes());
        buf[16..20].copy_from_slice(&self.raw_len.to_le_bytes());
        buf[20..24].copy_from_slice(&self.comp_len.to_le_bytes());
        buf[24..32].copy_from_slice(&self.raw_xxh3.to_le_bytes());
        buf
    }

    /// Decode and validate a 32-byte record header at `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::InvalidRecordMagic`],
    /// [`PackError::InvalidRecordKind`], or
    /// [`PackError::InvalidCodec`].
    pub fn decode(
        buf: &[u8; RECORD_HEADER_LEN],
        offset: u64,
    ) -> Result<Self, PackError> {
        let magic =
            u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if magic != RECORD_MAGIC {
            return Err(PackError::InvalidRecordMagic { offset });
        }
        let kind = RecordKind::from_byte(buf[4])?;
        let codec = Codec::from_byte(buf[5])?;
        let rflags = u16::from_le_bytes([buf[6], buf[7]]);
        let aid_raw = i64::from_le_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13],
            buf[14], buf[15],
        ]);
        let raw_len =
            u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
        let comp_len =
            u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
        let raw_xxh3 = u64::from_le_bytes([
            buf[24], buf[25], buf[26], buf[27], buf[28], buf[29],
            buf[30], buf[31],
        ]);

        Ok(Self {
            kind,
            codec,
            rflags,
            aid: Aid::new(aid_raw),
            raw_len,
            comp_len,
            raw_xxh3,
        })
    }

    /// Compute the 8-byte-aligned total byte span of this record.
    #[must_use]
    pub const fn aligned_span(&self) -> u64 {
        let unaligned =
            (RECORD_HEADER_LEN as u64) + (self.comp_len as u64);
        align_up_8(unaligned)
    }
}

/// 24-byte entry inside the sealed `NNUSIDX1` footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FooterEntry {
    /// Article identifier.
    pub aid: Aid,
    /// 8-byte-aligned start offset of the record.
    pub offset: u64,
    /// Compressed payload length in bytes.
    pub comp_len: u32,
    /// Uncompressed raw length in bytes.
    pub raw_len: u32,
}

impl FooterEntry {
    /// Encode this entry into 24 little-endian bytes.
    #[must_use]
    pub fn encode(&self) -> [u8; FOOTER_ENTRY_LEN] {
        let mut buf = [0u8; FOOTER_ENTRY_LEN];
        buf[0..8].copy_from_slice(&self.aid.get().to_le_bytes());
        buf[8..16].copy_from_slice(&self.offset.to_le_bytes());
        buf[16..20].copy_from_slice(&self.comp_len.to_le_bytes());
        buf[20..24].copy_from_slice(&self.raw_len.to_le_bytes());
        buf
    }

    /// Decode a 24-byte footer entry.
    #[must_use]
    pub fn decode(buf: &[u8; FOOTER_ENTRY_LEN]) -> Self {
        let aid = Aid::new(i64::from_le_bytes([
            buf[0], buf[1], buf[2], buf[3], buf[4], buf[5], buf[6],
            buf[7],
        ]));
        let offset = u64::from_le_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13],
            buf[14], buf[15],
        ]);
        let comp_len =
            u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]);
        let raw_len =
            u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]);
        Self {
            aid,
            offset,
            comp_len,
            raw_len,
        }
    }
}

/// 32-byte `NNUSIDX1` trailer at the end of a sealed `.nnpk` file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FooterTrailer {
    /// Number of [`FooterEntry`] records preceding this trailer.
    pub count: u64,
    /// Byte offset where the footer entries array begins.
    pub index_offset: u64,
    /// `XXH3-64` checksum over the raw bytes of all footer entries.
    pub entries_xxh3: u64,
}

impl FooterTrailer {
    /// Encode this trailer into 32 little-endian bytes.
    #[must_use]
    pub fn encode(&self) -> [u8; FOOTER_TRAILER_LEN] {
        let mut buf = [0u8; FOOTER_TRAILER_LEN];
        buf[0..8].copy_from_slice(&FOOTER_MAGIC);
        buf[8..16].copy_from_slice(&self.count.to_le_bytes());
        buf[16..24].copy_from_slice(&self.index_offset.to_le_bytes());
        buf[24..32].copy_from_slice(&self.entries_xxh3.to_le_bytes());
        buf
    }

    /// Decode and validate a 32-byte footer trailer.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::CorruptFooter`] if magic bytes differ.
    pub fn decode(
        buf: &[u8; FOOTER_TRAILER_LEN],
    ) -> Result<Self, PackError> {
        if buf[0..8] != FOOTER_MAGIC {
            return Err(PackError::CorruptFooter(
                "invalid NNUSIDX1 trailer magic",
            ));
        }
        let count = u64::from_le_bytes([
            buf[8], buf[9], buf[10], buf[11], buf[12], buf[13],
            buf[14], buf[15],
        ]);
        let index_offset = u64::from_le_bytes([
            buf[16], buf[17], buf[18], buf[19], buf[20], buf[21],
            buf[22], buf[23],
        ]);
        let entries_xxh3 = u64::from_le_bytes([
            buf[24], buf[25], buf[26], buf[27], buf[28], buf[29],
            buf[30], buf[31],
        ]);
        Ok(Self {
            count,
            index_offset,
            entries_xxh3,
        })
    }
}

/// Round `val` up to the next multiple of 8.
#[must_use]
pub const fn align_up_8(val: u64) -> u64 {
    (val + 7) & !7
}

/// Compute the speculative single-`pread` buffer size.
///
/// Uses `clamp(round_up_4K(32 + raw/2 + 512), 4 KiB, 256 KiB)` when
/// an article's raw byte count hint is known, or `16 KiB` otherwise.
#[must_use]
pub fn speculative_window(hint_raw_bytes: Option<u64>) -> usize {
    match hint_raw_bytes {
        Some(raw) => {
            let est =
                32u64.saturating_add(raw / 2).saturating_add(512);
            let rounded = (est.saturating_add(4095)) & !4095;
            let clamped = rounded.clamp(
                MIN_PREAD_WINDOW as u64,
                MAX_PREAD_WINDOW as u64,
            );
            usize::try_from(clamped).unwrap_or(MAX_PREAD_WINDOW)
        }
        None => DEFAULT_PREAD_WINDOW,
    }
}

/// Serialize `entries` into raw bytes and compute their `XXH3-64`.
#[must_use]
pub(crate) fn encode_footer_entries(
    entries: &[FooterEntry],
) -> (Vec<u8>, u64) {
    let mut raw =
        Vec::with_capacity(entries.len() * FOOTER_ENTRY_LEN);
    for entry in entries {
        raw.extend_from_slice(&entry.encode());
    }
    let hash = xxh3_64(&raw);
    (raw, hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_header_round_trips_exact_64_bytes()
    -> Result<(), PackError> {
        let hdr = FileHeader {
            version: PACK_VERSION,
            flags: FLAG_SEALED,
            pool: Pool::Persistent,
            pack_id: PackId::new(42)?,
            dict_id: 7,
            dict_sha256: [1, 2, 3, 4, 5, 6, 7, 8],
            created: 1_766_649_600,
        };
        let encoded = hdr.encode();
        assert_eq!(encoded.len(), 64);
        assert_eq!(&encoded[0..8], b"NNUSPK01");
        assert_eq!(FileHeader::decode(&encoded)?, hdr);
        Ok(())
    }

    #[test]
    fn record_header_round_trips_exact_32_bytes()
    -> Result<(), PackError> {
        let hdr = RecordHeader {
            kind: RecordKind::ArticleRaw,
            codec: Codec::ZstdDict,
            rflags: 0,
            aid: Aid::new(99_999),
            raw_len: 4_096,
            comp_len: 1_235,
            raw_xxh3: 0xdead_beef_cafe_babe,
        };
        let encoded = hdr.encode();
        assert_eq!(encoded.len(), 32);
        assert_eq!(&encoded[0..4], b"NNUF");
        assert_eq!(RecordHeader::decode(&encoded, 64)?, hdr);
        assert_eq!(hdr.aligned_span(), align_up_8(32 + 1_235));
        Ok(())
    }

    #[test]
    fn speculative_window_matches_spec_formula() {
        assert_eq!(speculative_window(None), 16 * 1024);
        assert_eq!(speculative_window(Some(100)), 4 * 1024);
        assert_eq!(speculative_window(Some(8_000)), 8 * 1024);
        assert_eq!(speculative_window(Some(1_000_000)), 256 * 1024);
    }
}
