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

//! Random-access `.nnpk` reader with speculative single-`pread`.

use std::fmt;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use nnus_core::PackLoc;
use xxhash_rust::xxh3::xxh3_64;

use crate::dict::PackDict;
use crate::error::PackError;
use crate::format::{
    Codec, FILE_HEADER_LEN, FOOTER_ENTRY_LEN, FOOTER_TRAILER_LEN,
    FileHeader, FooterEntry, FooterTrailer, RECORD_HEADER_LEN,
    RecordHeader, speculative_window,
};

struct Decoders {
    plain: zstd::bulk::Decompressor<'static>,
    with_dict: Option<zstd::bulk::Decompressor<'static>>,
    read_buf: Vec<u8>,
}

/// Decoded record returned by [`PackReader::read_at`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadRecord {
    /// Decoded 32-byte record header.
    pub header: RecordHeader,
    /// Unmodified raw RFC 5322 bytes (verified against `raw_xxh3`).
    pub raw: Vec<u8>,
    /// `true` when the entire record fit inside the first speculative
    /// `pread` without needing a follow-up read.
    pub single_pread: bool,
}

/// Read-only random-access handle to a `.nnpk` packfile.
pub struct PackReader {
    path: PathBuf,
    file: File,
    file_len: u64,
    header: FileHeader,
    decoders: Mutex<Decoders>,
}

impl fmt::Debug for PackReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackReader")
            .field("path", &self.path)
            .field("file_len", &self.file_len)
            .field("header", &self.header)
            .finish()
    }
}

impl PackReader {
    /// Open a `.nnpk` file for random-access reads and verify its
    /// header and dictionary SHA-256 prefix (when `dict_id != 0`).
    ///
    /// # Errors
    ///
    /// Returns [`PackError::InvalidMagic`],
    /// [`PackError::MissingDict`], [`PackError::DictMismatch`], or
    /// [`PackError::Io`].
    pub fn open(
        path: &Path,
        dict: Option<&PackDict>,
    ) -> Result<Self, PackError> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        if file_len < FILE_HEADER_LEN as u64 {
            return Err(PackError::InvalidMagic);
        }

        let mut hdr_buf = [0u8; FILE_HEADER_LEN];
        pread_exact(&file, &mut hdr_buf, 0)?;
        let header = FileHeader::decode(&hdr_buf)?;

        let with_dict = if header.dict_id != 0 {
            let Some(d) = dict else {
                return Err(PackError::MissingDict {
                    dict_id: header.dict_id,
                });
            };
            d.verify_prefix(header.dict_sha256)?;
            let dec =
                zstd::bulk::Decompressor::with_dictionary(d.bytes())
                    .map_err(|e| PackError::Zstd(e.to_string()))?;
            Some(dec)
        } else {
            None
        };

        let plain = zstd::bulk::Decompressor::new()
            .map_err(|e| PackError::Zstd(e.to_string()))?;

        Ok(Self {
            path: path.to_path_buf(),
            file,
            file_len,
            header,
            decoders: Mutex::new(Decoders {
                plain,
                with_dict,
                read_buf: Vec::with_capacity(16 * 1024),
            }),
        })
    }

    /// Return the decoded 64-byte file header.
    #[must_use]
    pub const fn header(&self) -> FileHeader {
        self.header
    }

    /// Return the file length observed when opened.
    #[must_use]
    pub const fn file_len(&self) -> u64 {
        self.file_len
    }

    /// Read and verify the record identified by `loc`.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::PackIdMismatch`] if `loc` targets a
    /// different packfile, or any decoding/checksum/I/O error.
    pub fn read_loc(
        &self,
        loc: PackLoc,
        hint_raw_bytes: Option<u64>,
    ) -> Result<ReadRecord, PackError> {
        if loc.pack_id() != self.header.pack_id {
            return Err(PackError::PackIdMismatch {
                expected: self.header.pack_id,
                actual: loc.pack_id(),
            });
        }
        self.read_at(loc.offset(), hint_raw_bytes)
    }

    /// Read and verify a single record at `offset` using the
    /// speculative single-`pread` window (§3.4).
    ///
    /// # Errors
    ///
    /// Returns [`PackError::InvalidOffset`],
    /// [`PackError::InvalidRecordMagic`],
    /// [`PackError::ChecksumMismatch`], [`PackError::Zstd`], or
    /// [`PackError::Io`].
    pub fn read_at(
        &self,
        offset: u64,
        hint_raw_bytes: Option<u64>,
    ) -> Result<ReadRecord, PackError> {
        if offset < FILE_HEADER_LEN as u64
            || !offset.is_multiple_of(8)
        {
            return Err(PackError::InvalidOffset(offset));
        }

        let window = speculative_window(hint_raw_bytes);
        let mut guard = self
            .decoders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Decoders {
            plain,
            with_dict,
            read_buf,
        } = &mut *guard;
        if read_buf.len() < window {
            read_buf.resize(window, 0);
        }

        let first_read =
            pread_up_to(&self.file, &mut read_buf[..window], offset)?;
        if first_read < RECORD_HEADER_LEN {
            return Err(PackError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated record header",
            )));
        }

        let mut hdr_arr = [0u8; RECORD_HEADER_LEN];
        hdr_arr.copy_from_slice(&read_buf[..RECORD_HEADER_LEN]);
        let rec_hdr = RecordHeader::decode(&hdr_arr, offset)?;

        let comp_len = usize::try_from(rec_hdr.comp_len)
            .map_err(|_| PackError::PayloadTooLarge(usize::MAX))?;
        let raw_len = usize::try_from(rec_hdr.raw_len)
            .map_err(|_| PackError::PayloadTooLarge(usize::MAX))?;
        let needed = RECORD_HEADER_LEN.saturating_add(comp_len);

        let (single_pread, raw) = if needed <= first_read {
            let payload_slice = &read_buf[RECORD_HEADER_LEN..needed];
            let raw = decompress_payload(
                plain,
                with_dict.as_mut(),
                rec_hdr.codec,
                payload_slice,
                raw_len,
                self.header.dict_id,
            )?;
            (true, raw)
        } else {
            let already = first_read - RECORD_HEADER_LEN;
            let mut payload = vec![0u8; comp_len];
            payload[..already].copy_from_slice(
                &read_buf[RECORD_HEADER_LEN..first_read],
            );
            pread_exact(
                &self.file,
                &mut payload[already..],
                offset + (first_read as u64),
            )?;
            let raw = decompress_payload(
                plain,
                with_dict.as_mut(),
                rec_hdr.codec,
                &payload,
                raw_len,
                self.header.dict_id,
            )?;
            (false, raw)
        };

        let actual_xxh3 = xxh3_64(&raw);
        if actual_xxh3 != rec_hdr.raw_xxh3 {
            return Err(PackError::ChecksumMismatch {
                offset,
                expected: rec_hdr.raw_xxh3,
                actual: actual_xxh3,
            });
        }

        Ok(ReadRecord {
            header: rec_hdr,
            raw,
            single_pread,
        })
    }

    /// Read and validate the `NNUSIDX1` footer if this packfile is
    /// sealed.
    ///
    /// # Errors
    ///
    /// Returns [`PackError::CorruptFooter`] or [`PackError::Io`].
    pub fn read_footer(
        &self,
    ) -> Result<Option<Vec<FooterEntry>>, PackError> {
        if !self.header.is_sealed() {
            return Ok(None);
        }
        let min_len = (FILE_HEADER_LEN + FOOTER_TRAILER_LEN) as u64;
        if self.file_len < min_len {
            return Err(PackError::CorruptFooter(
                "sealed file shorter than header + trailer",
            ));
        }

        let trailer_off = self.file_len - (FOOTER_TRAILER_LEN as u64);
        let mut trailer_buf = [0u8; FOOTER_TRAILER_LEN];
        pread_exact(&self.file, &mut trailer_buf, trailer_off)?;
        let trailer = FooterTrailer::decode(&trailer_buf)?;

        let entries_bytes_len = trailer
            .count
            .checked_mul(FOOTER_ENTRY_LEN as u64)
            .ok_or(PackError::CorruptFooter(
                "footer count overflow",
            ))?;
        let expected_trailer_off = trailer
            .index_offset
            .checked_add(entries_bytes_len)
            .ok_or(PackError::CorruptFooter(
                "index_offset overflow",
            ))?;

        if trailer.index_offset < FILE_HEADER_LEN as u64
            || !trailer.index_offset.is_multiple_of(8)
            || expected_trailer_off != trailer_off
        {
            return Err(PackError::CorruptFooter(
                "footer index_offset or length mismatch",
            ));
        }

        let bytes_usize = usize::try_from(entries_bytes_len)
            .map_err(|_| {
                PackError::CorruptFooter("footer too big")
            })?;
        let mut raw_entries = vec![0u8; bytes_usize];
        pread_exact(
            &self.file,
            &mut raw_entries,
            trailer.index_offset,
        )?;

        let actual_hash = xxh3_64(&raw_entries);
        if actual_hash != trailer.entries_xxh3 {
            return Err(PackError::CorruptFooter(
                "footer entries xxh3 mismatch",
            ));
        }

        let count = usize::try_from(trailer.count).map_err(|_| {
            PackError::CorruptFooter("count overflow")
        })?;
        let (chunks, _) = raw_entries.as_chunks::<FOOTER_ENTRY_LEN>();
        let mut entries = Vec::with_capacity(count);
        for chunk in chunks {
            entries.push(FooterEntry::decode(chunk));
        }
        Ok(Some(entries))
    }
}

fn decompress_payload(
    plain: &mut zstd::bulk::Decompressor<'static>,
    with_dict: Option<&mut zstd::bulk::Decompressor<'static>>,
    codec: Codec,
    payload: &[u8],
    raw_len: usize,
    dict_id: u32,
) -> Result<Vec<u8>, PackError> {
    match codec {
        Codec::Stored => Ok(payload.to_vec()),
        Codec::Zstd => {
            let out = plain
                .decompress(payload, raw_len)
                .map_err(|e| PackError::Zstd(e.to_string()))?;
            Ok(out)
        }
        Codec::ZstdDict => {
            let Some(dec) = with_dict else {
                return Err(PackError::MissingDict { dict_id });
            };
            let out = dec
                .decompress(payload, raw_len)
                .map_err(|e| PackError::Zstd(e.to_string()))?;
            Ok(out)
        }
    }
}

pub(crate) fn pread_up_to(
    file: &File,
    buf: &mut [u8],
    offset: u64,
) -> io::Result<usize> {
    let mut done = 0usize;
    while done < buf.len() {
        match file.read_at(&mut buf[done..], offset + (done as u64)) {
            Ok(0) => break,
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(done)
}

pub(crate) fn pread_exact(
    file: &File,
    buf: &mut [u8],
    offset: u64,
) -> io::Result<()> {
    let got = pread_up_to(file, buf, offset)?;
    if got < buf.len() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "unexpected EOF in packfile pread",
        ));
    }
    Ok(())
}
