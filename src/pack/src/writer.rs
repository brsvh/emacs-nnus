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

//! Append-only `.nnpk` packfile writer and zero-recompress sealer.

use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use nnus_core::{Aid, PackId, PackLoc};
use serde::Serialize;
use xxhash_rust::xxh3::xxh3_64;

use crate::dict::PackDict;
use crate::error::PackError;
use crate::format::{
    Codec, FILE_HEADER_LEN, FLAG_SEALED, FileHeader, FooterEntry,
    FooterTrailer, PACK_VERSION, Pool, RECORD_HEADER_LEN,
    RecordHeader, RecordKind, align_up_8, encode_footer_entries,
};
use crate::platform::init_pack_dir;

/// Default Zstd compression level for normal append writes.
pub const DEFAULT_ZSTD_LEVEL: i32 = 3;

const ZERO_PAD: [u8; 8] = [0u8; 8];

/// Receipt returned for each record appended to a [`PackWriter`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct AppendReceipt {
    /// Encoded `pack_id << 32 | offset >> 3` location.
    pub loc: PackLoc,
    /// 8-byte-aligned byte offset in the `.nnpk` file.
    pub offset: u64,
    /// Original uncompressed byte length.
    pub raw_len: u32,
    /// Stored payload byte length.
    pub comp_len: u32,
    /// `XXH3-64` checksum of the raw uncompressed bytes.
    pub raw_xxh3: u64,
    /// Codec tag used to store this record.
    pub codec_id: u8,
}

/// Summary returned after sealing a `.nnpk` file with `NNUSIDX1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SealReport {
    /// Sealed pack identifier.
    pub pack_id: PackId,
    /// Number of indexed records in the footer.
    pub entries: u64,
    /// Byte offset where the `NNUSIDX1` entry array begins.
    pub index_offset: u64,
    /// Final `.nnpk` file size in bytes.
    pub file_size: u64,
}

/// Append-only writer for a single `.nnpk` packfile.
pub struct PackWriter {
    path: PathBuf,
    header: FileHeader,
    writer: BufWriter<File>,
    offset: u64,
    entries: Vec<FooterEntry>,
    compressor: zstd::bulk::Compressor<'static>,
    scratch: Vec<u8>,
    has_dict: bool,
    sealed: bool,
}

impl fmt::Debug for PackWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackWriter")
            .field("path", &self.path)
            .field("header", &self.header)
            .field("offset", &self.offset)
            .field("entries", &self.entries.len())
            .field("sealed", &self.sealed)
            .finish()
    }
}

impl PackWriter {
    /// Create a new `.nnpk` packfile at `path` at Zstd level 3.
    ///
    /// Automatically initializes the parent directory with
    /// `FS_NOCOMP_FL` on Linux btrfs (gracefully ignoring
    /// unsupported filesystems).
    ///
    /// # Errors
    ///
    /// Returns [`PackError`] if directory initialization, file
    /// creation, or Zstd compressor setup fails.
    pub fn create(
        path: &Path,
        pool: Pool,
        pack_id: PackId,
        dict: Option<&PackDict>,
    ) -> Result<Self, PackError> {
        Self::create_with_level(
            path,
            pool,
            pack_id,
            dict,
            DEFAULT_ZSTD_LEVEL,
        )
    }

    /// Create a new `.nnpk` packfile using an explicit Zstd level.
    ///
    /// # Errors
    ///
    /// Returns [`PackError`] if creation or Zstd setup fails.
    pub fn create_with_level(
        path: &Path,
        pool: Pool,
        pack_id: PackId,
        dict: Option<&PackDict>,
        level: i32,
    ) -> Result<Self, PackError> {
        if path.as_os_str().is_empty() {
            return Err(PackError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "pack path cannot be empty",
            )));
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = init_pack_dir(parent)?;
        }

        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or(0);

        let (dict_id, dict_sha256, mut compressor, has_dict) =
            match dict {
                Some(d) => {
                    if d.id() == 0 {
                        return Err(PackError::InvalidDictId);
                    }
                    let comp =
                        zstd::bulk::Compressor::with_dictionary(
                            level,
                            d.bytes(),
                        )
                        .map_err(|e| {
                            PackError::Zstd(e.to_string())
                        })?;
                    (d.id(), d.sha256_prefix(), comp, true)
                }
                None => {
                    let comp = zstd::bulk::Compressor::new(level)
                        .map_err(|e| {
                            PackError::Zstd(e.to_string())
                        })?;
                    (0, [0u8; 8], comp, false)
                }
            };

        compressor
            .include_checksum(false)
            .map_err(|e| PackError::Zstd(e.to_string()))?;
        compressor
            .include_dictid(has_dict)
            .map_err(|e| PackError::Zstd(e.to_string()))?;
        compressor
            .include_contentsize(true)
            .map_err(|e| PackError::Zstd(e.to_string()))?;

        let header = FileHeader {
            version: PACK_VERSION,
            flags: 0,
            pool,
            pack_id,
            dict_id,
            dict_sha256,
            created,
        };

        let file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(path)?;
        let mut writer = BufWriter::with_capacity(256 * 1024, file);
        writer.write_all(&header.encode())?;
        // Flush and sync the 64-byte header immediately so an early
        // crash after registering `pack(state=0)` never leaves a
        // 0-byte file on disk for startup recovery.
        writer.flush()?;
        writer.get_ref().sync_data()?;

        Ok(Self {
            path: path.to_path_buf(),
            header,
            writer,
            offset: FILE_HEADER_LEN as u64,
            entries: Vec::new(),
            compressor,
            scratch: Vec::with_capacity(64 * 1024),
            has_dict,
            sealed: false,
        })
    }

    /// Open an existing unsealed `.nnpk` packfile for appending new
    /// frames.
    ///
    /// Scans all existing records from byte 64 to rebuild the
    /// in-memory footer index and positions the file cursor at the
    /// end of the last complete 8-byte-aligned record.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::AlreadySealed`] if the pack is sealed,
    /// [`PackError::MissingDict`] / [`PackError::DictMismatch`] on
    /// dictionary mismatch, or any framing/I/O error.
    pub fn open_append(
        path: &Path,
        dict: Option<&PackDict>,
        level: i32,
    ) -> Result<Self, PackError> {
        if path.as_os_str().is_empty() {
            return Err(PackError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "pack path cannot be empty",
            )));
        }
        let mut file =
            OpenOptions::new().read(true).write(true).open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < FILE_HEADER_LEN as u64 {
            return Err(PackError::InvalidMagic);
        }

        let mut hdr_buf = [0u8; FILE_HEADER_LEN];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut hdr_buf)?;
        let header = FileHeader::decode(&hdr_buf)?;
        if header.is_sealed() {
            return Err(PackError::AlreadySealed);
        }

        let (mut compressor, has_dict) = if header.dict_id != 0 {
            let Some(d) = dict else {
                return Err(PackError::MissingDict {
                    dict_id: header.dict_id,
                });
            };
            d.verify_prefix(header.dict_sha256)?;
            let comp = zstd::bulk::Compressor::with_dictionary(
                level,
                d.bytes(),
            )
            .map_err(|e| PackError::Zstd(e.to_string()))?;
            (comp, true)
        } else {
            let comp = zstd::bulk::Compressor::new(level)
                .map_err(|e| PackError::Zstd(e.to_string()))?;
            (comp, false)
        };

        compressor
            .include_checksum(false)
            .map_err(|e| PackError::Zstd(e.to_string()))?;
        compressor
            .include_dictid(has_dict)
            .map_err(|e| PackError::Zstd(e.to_string()))?;
        compressor
            .include_contentsize(true)
            .map_err(|e| PackError::Zstd(e.to_string()))?;

        let mut offset = FILE_HEADER_LEN as u64;
        let mut entries = Vec::new();
        let mut rec_buf = [0u8; RECORD_HEADER_LEN];
        while offset < file_len {
            if file_len - offset < RECORD_HEADER_LEN as u64 {
                return Err(PackError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated record header in open pack",
                )));
            }
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut rec_buf)?;
            let rec_hdr = RecordHeader::decode(&rec_buf, offset)?;
            let unaligned_end = offset
                .checked_add(RECORD_HEADER_LEN as u64)
                .and_then(|v| {
                    v.checked_add(u64::from(rec_hdr.comp_len))
                })
                .ok_or(PackError::InvalidOffset(offset))?;
            let aligned_end = align_up_8(unaligned_end);
            if aligned_end > file_len {
                return Err(PackError::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated record payload in open pack",
                )));
            }
            entries.push(FooterEntry {
                aid: rec_hdr.aid,
                offset,
                comp_len: rec_hdr.comp_len,
                raw_len: rec_hdr.raw_len,
            });
            offset = aligned_end;
        }
        file.seek(SeekFrom::Start(offset))?;
        let writer = BufWriter::with_capacity(256 * 1024, file);

        Ok(Self {
            path: path.to_path_buf(),
            header,
            writer,
            offset,
            entries,
            compressor,
            scratch: Vec::with_capacity(64 * 1024),
            has_dict,
            sealed: false,
        })
    }

    /// Return the `.nnpk` file header.
    #[must_use]
    pub const fn header(&self) -> FileHeader {
        self.header
    }

    /// Return whether this writer compresses with a Zstd dictionary.
    #[must_use]
    pub const fn has_dict(&self) -> bool {
        self.has_dict
    }

    /// Return the current 8-byte-aligned write offset in bytes.
    #[must_use]
    pub const fn current_offset(&self) -> u64 {
        self.offset
    }

    /// Return the number of records appended so far.
    #[must_use]
    pub fn record_count(&self) -> usize {
        self.entries.len()
    }

    /// Append a single unmodified RFC 5322 record using the writer's
    /// configured Zstd codec (with or without dictionary).
    ///
    /// # Errors
    ///
    /// Returns [`PackError::AlreadySealed`],
    /// [`PackError::PayloadTooLarge`], [`PackError::Zstd`], or
    /// [`PackError::Io`].
    pub fn append(
        &mut self,
        aid: Aid,
        kind: RecordKind,
        raw: &[u8],
    ) -> Result<AppendReceipt, PackError> {
        let codec = if self.has_dict {
            Codec::ZstdDict
        } else {
            Codec::Zstd
        };
        self.append_with_codec(aid, kind, codec, raw)
    }

    /// Append a record with an explicit [`Codec`] (for example
    /// `Codec::Stored` for pre-compressed or empty payloads).
    ///
    /// # Errors
    ///
    /// Returns [`PackError`] on sealed pack, oversized input, codec
    /// mismatch, or I/O failure.
    pub fn append_with_codec(
        &mut self,
        aid: Aid,
        kind: RecordKind,
        codec: Codec,
        raw: &[u8],
    ) -> Result<AppendReceipt, PackError> {
        if self.sealed {
            return Err(PackError::AlreadySealed);
        }
        match codec {
            Codec::ZstdDict if !self.has_dict => {
                return Err(PackError::MissingDict {
                    dict_id: self.header.dict_id,
                });
            }
            Codec::Zstd if self.has_dict => {
                return Err(PackError::Zstd(
                    "cannot write plain Zstd frame in dictionary pack"
                        .to_owned(),
                ));
            }
            _ => {}
        }
        if raw.len() > crate::reader::MAX_RECORD_RAW_BYTES {
            return Err(PackError::PayloadTooLarge(raw.len()));
        }
        let raw_len = u32::try_from(raw.len())
            .map_err(|_| PackError::PayloadTooLarge(raw.len()))?;
        let raw_xxh3 = xxh3_64(raw);

        let payload_len = match codec {
            Codec::Stored => {
                self.scratch.clear();
                self.scratch.extend_from_slice(raw);
                raw.len()
            }
            Codec::Zstd | Codec::ZstdDict => {
                let bound = raw
                    .len()
                    .saturating_add(raw.len() / 128)
                    .saturating_add(512);
                if self.scratch.len() < bound {
                    self.scratch.resize(bound, 0);
                }
                match self
                    .compressor
                    .compress_to_buffer(raw, &mut self.scratch)
                {
                    Ok(n) => n,
                    Err(_) => {
                        let fallback =
                            self.compressor.compress(raw).map_err(
                                |e| PackError::Zstd(e.to_string()),
                            )?;
                        let n = fallback.len();
                        self.scratch = fallback;
                        n
                    }
                }
            }
        };

        let comp_len = u32::try_from(payload_len)
            .map_err(|_| PackError::PayloadTooLarge(payload_len))?;

        let rec_offset = self.offset;
        let loc = PackLoc::new(self.header.pack_id, rec_offset)?;
        let rec_hdr = RecordHeader {
            kind,
            codec,
            rflags: 0,
            aid,
            raw_len,
            comp_len,
            raw_xxh3,
        };

        self.writer.write_all(&rec_hdr.encode())?;
        self.writer.write_all(&self.scratch[..payload_len])?;

        let unaligned_end = rec_offset
            + (RECORD_HEADER_LEN as u64)
            + u64::from(comp_len);
        let aligned_end = align_up_8(unaligned_end);
        let pad_len =
            usize::try_from(aligned_end - unaligned_end).unwrap_or(0);
        if pad_len > 0 {
            self.writer.write_all(&ZERO_PAD[..pad_len])?;
        }

        self.offset = aligned_end;
        self.entries.push(FooterEntry {
            aid,
            offset: rec_offset,
            comp_len,
            raw_len,
        });

        Ok(AppendReceipt {
            loc,
            offset: rec_offset,
            raw_len,
            comp_len,
            raw_xxh3,
            codec_id: codec as u8,
        })
    }

    /// Append a pre-compressed raw frame without decompressing or
    /// recompressing the payload.
    ///
    /// Callers must ensure `comp_payload` was produced with a
    /// dictionary matching [`Self::header`] when `codec` is
    /// [`Codec::ZstdDict`].
    ///
    /// # Errors
    ///
    /// Returns [`PackError::AlreadySealed`],
    /// [`PackError::MissingDict`], [`PackError::PayloadTooLarge`],
    /// [`PackError::Zstd`], or [`PackError::Io`].
    pub fn append_raw_frame(
        &mut self,
        aid: Aid,
        kind: RecordKind,
        codec: Codec,
        raw_len: u32,
        raw_xxh3: u64,
        comp_payload: &[u8],
    ) -> Result<AppendReceipt, PackError> {
        if self.sealed {
            return Err(PackError::AlreadySealed);
        }
        match codec {
            Codec::ZstdDict if !self.has_dict => {
                return Err(PackError::MissingDict {
                    dict_id: self.header.dict_id,
                });
            }
            Codec::Zstd if self.has_dict => {
                return Err(PackError::Zstd(
                    "cannot write plain Zstd frame in dictionary pack"
                        .to_owned(),
                ));
            }
            _ => {}
        }
        if usize::try_from(raw_len).unwrap_or(usize::MAX)
            > crate::reader::MAX_RECORD_RAW_BYTES
        {
            return Err(PackError::PayloadTooLarge(
                usize::try_from(raw_len).unwrap_or(usize::MAX),
            ));
        }
        let comp_len =
            u32::try_from(comp_payload.len()).map_err(|_| {
                PackError::PayloadTooLarge(comp_payload.len())
            })?;

        let rec_offset = self.offset;
        let loc = PackLoc::new(self.header.pack_id, rec_offset)?;
        let rec_hdr = RecordHeader {
            kind,
            codec,
            rflags: 0,
            aid,
            raw_len,
            comp_len,
            raw_xxh3,
        };

        self.writer.write_all(&rec_hdr.encode())?;
        self.writer.write_all(comp_payload)?;

        let unaligned_end = rec_offset
            + (RECORD_HEADER_LEN as u64)
            + u64::from(comp_len);
        let aligned_end = align_up_8(unaligned_end);
        let pad_len =
            usize::try_from(aligned_end - unaligned_end).unwrap_or(0);
        if pad_len > 0 {
            self.writer.write_all(&ZERO_PAD[..pad_len])?;
        }

        self.offset = aligned_end;
        self.entries.push(FooterEntry {
            aid,
            offset: rec_offset,
            comp_len,
            raw_len,
        });

        Ok(AppendReceipt {
            loc,
            offset: rec_offset,
            raw_len,
            comp_len,
            raw_xxh3,
            codec_id: codec as u8,
        })
    }

    /// Flush userspace buffers and `fdatasync` the packfile.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::Io`] on flush or sync failure.
    pub fn sync(&mut self) -> Result<(), PackError> {
        self.writer.flush()?;
        self.writer.get_ref().sync_data()?;
        Ok(())
    }

    /// Seal the packfile by appending the `NNUSIDX1` footer and
    /// setting `FLAG_SEALED` in the file header without recompressing
    /// or moving any existing record offsets.
    ///
    /// # Errors
    ///
    /// Returns [`PackError`] if writing the footer or updating the
    /// header fails.
    pub fn seal(mut self) -> Result<SealReport, PackError> {
        if self.sealed {
            return Err(PackError::AlreadySealed);
        }

        let index_offset = self.offset;
        let (entries_raw, entries_xxh3) =
            encode_footer_entries(&self.entries);
        let trailer = FooterTrailer {
            count: self.entries.len() as u64,
            index_offset,
            entries_xxh3,
        };

        self.writer.write_all(&entries_raw)?;
        self.writer.write_all(&trailer.encode())?;
        self.writer.flush()?;
        // Sync footer data before flipping `FLAG_SEALED` at offset 0
        // so writeback reordering cannot persist a sealed header
        // pointing at a missing/unflushed footer.
        self.writer.get_ref().sync_data()?;

        self.header.flags |= FLAG_SEALED;
        let file = self.writer.get_mut();
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&self.header.encode())?;
        file.sync_data()?;
        self.sealed = true;

        let file_size = index_offset
            + (entries_raw.len() as u64)
            + (crate::format::FOOTER_TRAILER_LEN as u64);

        Ok(SealReport {
            pack_id: self.header.pack_id,
            entries: trailer.count,
            index_offset,
            file_size,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        FsckOptions, PackReader, fsck_pack, init_pack_dir,
        try_enable_dir_nocomp,
    };

    #[test]
    fn pack_entrypoints_reject_empty_paths() -> Result<(), String> {
        let pid = PackId::new(1).map_err(|e| e.to_string())?;
        assert!(
            PackWriter::create(Path::new(""), Pool::Cache, pid, None)
                .is_err()
        );
        assert!(PackReader::open(Path::new(""), None).is_err());
        assert!(
            fsck_pack(Path::new(""), None, FsckOptions::default())
                .is_err()
        );
        assert!(PackDict::load(1, "global", Path::new("")).is_err());
        let dict = PackDict::from_bytes(1, "global", vec![1, 2, 3]);
        assert!(dict.save(Path::new("")).is_err());
        assert!(init_pack_dir(Path::new("")).is_err());
        assert!(try_enable_dir_nocomp(Path::new("")).is_err());
        Ok(())
    }

    #[test]
    fn pack_writer_create_refuses_to_overwrite_existing_file()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-pack-noclobber-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let p = dir.join("pk-000001.nnpk");
        let pid = PackId::new(1).map_err(|e| e.to_string())?;
        let mut pw = PackWriter::create(&p, Pool::Cache, pid, None)
            .map_err(|e| e.to_string())?;
        let _ = pw
            .append(Aid::new(1), RecordKind::ArticleRaw, b"hello")
            .map_err(|e| e.to_string())?;
        pw.sync().map_err(|e| e.to_string())?;
        drop(pw);

        let err = PackWriter::create(&p, Pool::Cache, pid, None);
        assert!(matches!(
            err,
            Err(PackError::Io(ref io_e))
                if io_e.kind() == std::io::ErrorKind::AlreadyExists
        ));

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
