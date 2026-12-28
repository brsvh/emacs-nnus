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

//! Integrity verification and open-pack crash truncation repair.

use std::fs::OpenOptions;
use std::path::{Path, PathBuf};

use nnus_core::{
    OpenPackRepairOutcome, OpenPackRepairRequest, PackRepairer,
};
use serde::Serialize;

use crate::dict::PackDict;
use crate::error::PackError;
use crate::format::{
    FILE_HEADER_LEN, FOOTER_ENTRY_LEN, FOOTER_TRAILER_LEN,
};
use crate::reader::PackReader;

/// Options controlling [`fsck_pack`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FsckOptions {
    /// Truncate trailing corrupted/incomplete bytes on unsealed
    /// (`state = open`) packfiles to the last valid record boundary.
    pub repair_open: bool,
}

/// Verification and optional repair summary for one `.nnpk` file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FsckReport {
    /// Checked packfile path.
    pub path: PathBuf,
    /// Pack identifier decoded from the header.
    pub pack_id: u32,
    /// Pool name (`"persistent"` or `"cache"`).
    pub pool: String,
    /// Whether the file header has `FLAG_SEALED`.
    pub sealed: bool,
    /// Whether the packfile is clean after verification/repair.
    pub ok: bool,
    /// Number of valid records verified.
    pub valid_records: u64,
    /// Byte offset of the first corrupt trailing record, if any.
    pub first_corrupt_offset: Option<u64>,
    /// Whether an open packfile was truncated in place.
    pub repaired: bool,
    /// Number of trailing bytes truncated (or corrupt if unrepaired).
    pub truncated_bytes: u64,
    /// Diagnostic detail when `ok == false` or `repaired == true`.
    pub detail: Option<String>,
}

/// Concrete [`PackRepairer`] implementation delegating to
/// [`fsck_pack`] with `repair_open = true`.
#[derive(Debug, Clone, Copy, Default)]
pub struct PackFsckRepairer;

impl PackRepairer for PackFsckRepairer {
    fn repair_open_pack(
        &self,
        req: &OpenPackRepairRequest<'_>,
    ) -> Result<OpenPackRepairOutcome, String> {
        let dict = if req.dict_id > 0
            && !req.dict_path.as_os_str().is_empty()
        {
            Some(
                PackDict::load(
                    req.dict_id,
                    req.dict_scope,
                    req.dict_path,
                )
                .map_err(|e| {
                    format!(
                        "recovery dict load for {}: {e}",
                        req.path.display()
                    )
                })?,
            )
        } else {
            None
        };
        let rep = fsck_pack(
            req.path,
            dict.as_ref(),
            FsckOptions { repair_open: true },
        )
        .map_err(|e| {
            format!(
                "recovery fsck failed for {}: {e}",
                req.path.display()
            )
        })?;
        Ok(OpenPackRepairOutcome {
            ok: rep.ok,
            valid_records: rep.valid_records,
            sealed: rep.sealed,
            repaired: rep.repaired,
            first_corrupt_offset: rep.first_corrupt_offset,
        })
    }
}

/// Verify every record (`NNUF` magic, Zstd decode, `raw_xxh3`) and
/// optional `NNUSIDX1` footer of a `.nnpk` packfile.
///
/// For unsealed packfiles with trailing torn writes, passing
/// `FsckOptions { repair_open: true }` truncates the file cleanly to
/// the end of the last valid 8-byte-aligned record and calls
/// `fdatasync`.
///
/// # Errors
///
/// Returns [`PackError`] if the file header itself cannot be opened
/// or validated, or if dictionary validation fails.
pub fn fsck_pack(
    path: &Path,
    dict: Option<&PackDict>,
    opts: FsckOptions,
) -> Result<FsckReport, PackError> {
    let reader = PackReader::open(path, dict)?;
    let hdr = reader.header();
    let file_len = reader.file_len();

    if hdr.is_sealed() {
        return fsck_sealed(path, &reader, file_len);
    }

    let mut offset = FILE_HEADER_LEN as u64;
    let mut valid_records = 0u64;
    let mut corrupt_detail: Option<String> = None;

    while offset < file_len {
        match reader.read_at(offset, None) {
            Ok(rec) => {
                let next =
                    offset.saturating_add(rec.header.aligned_span());
                if next > file_len {
                    corrupt_detail = Some(format!(
                        "record padding at {offset} extends past EOF"
                    ));
                    break;
                }
                valid_records += 1;
                offset = next;
            }
            Err(err) => {
                corrupt_detail = Some(err.to_string());
                break;
            }
        }
    }

    if offset == file_len && corrupt_detail.is_none() {
        return Ok(FsckReport {
            path: path.to_path_buf(),
            pack_id: hdr.pack_id.get(),
            pool: hdr.pool.as_str().to_owned(),
            sealed: false,
            ok: true,
            valid_records,
            first_corrupt_offset: None,
            repaired: false,
            truncated_bytes: 0,
            detail: None,
        });
    }

    let trailing = file_len.saturating_sub(offset);
    if opts.repair_open {
        drop(reader);
        let file = OpenOptions::new().write(true).open(path)?;
        file.set_len(offset)?;
        file.sync_data()?;
        return Ok(FsckReport {
            path: path.to_path_buf(),
            pack_id: hdr.pack_id.get(),
            pool: hdr.pool.as_str().to_owned(),
            sealed: false,
            ok: true,
            valid_records,
            first_corrupt_offset: Some(offset),
            repaired: true,
            truncated_bytes: trailing,
            detail: Some(format!(
                "truncated {trailing} corrupt bytes at {offset}"
            )),
        });
    }

    Ok(FsckReport {
        path: path.to_path_buf(),
        pack_id: hdr.pack_id.get(),
        pool: hdr.pool.as_str().to_owned(),
        sealed: false,
        ok: false,
        valid_records,
        first_corrupt_offset: Some(offset),
        repaired: false,
        truncated_bytes: trailing,
        detail: corrupt_detail,
    })
}

fn fsck_sealed(
    path: &Path,
    reader: &PackReader,
    file_len: u64,
) -> Result<FsckReport, PackError> {
    let hdr = reader.header();
    let entries = match reader.read_footer() {
        Ok(Some(e)) => e,
        Ok(None) => {
            return Ok(FsckReport {
                path: path.to_path_buf(),
                pack_id: hdr.pack_id.get(),
                pool: hdr.pool.as_str().to_owned(),
                sealed: true,
                ok: false,
                valid_records: 0,
                first_corrupt_offset: Some(0),
                repaired: false,
                truncated_bytes: 0,
                detail: Some(
                    "missing footer on sealed pack".to_owned(),
                ),
            });
        }
        Err(err) => {
            return Ok(FsckReport {
                path: path.to_path_buf(),
                pack_id: hdr.pack_id.get(),
                pool: hdr.pool.as_str().to_owned(),
                sealed: true,
                ok: false,
                valid_records: 0,
                first_corrupt_offset: None,
                repaired: false,
                truncated_bytes: 0,
                detail: Some(err.to_string()),
            });
        }
    };

    let footer_bytes = (entries.len() as u64)
        * (FOOTER_ENTRY_LEN as u64)
        + (FOOTER_TRAILER_LEN as u64);
    let data_end = file_len.saturating_sub(footer_bytes);

    let mut offset = FILE_HEADER_LEN as u64;
    let mut valid_records = 0u64;

    for entry in &entries {
        if entry.offset != offset {
            return Ok(FsckReport {
                path: path.to_path_buf(),
                pack_id: hdr.pack_id.get(),
                pool: hdr.pool.as_str().to_owned(),
                sealed: true,
                ok: false,
                valid_records,
                first_corrupt_offset: Some(offset),
                repaired: false,
                truncated_bytes: 0,
                detail: Some(format!(
                    "footer offset {} != expected {}",
                    entry.offset, offset
                )),
            });
        }
        match reader.read_at(offset, Some(u64::from(entry.raw_len))) {
            Ok(rec) => {
                if rec.header.aid != entry.aid
                    || rec.header.comp_len != entry.comp_len
                    || rec.header.raw_len != entry.raw_len
                {
                    return Ok(FsckReport {
                        path: path.to_path_buf(),
                        pack_id: hdr.pack_id.get(),
                        pool: hdr.pool.as_str().to_owned(),
                        sealed: true,
                        ok: false,
                        valid_records,
                        first_corrupt_offset: Some(offset),
                        repaired: false,
                        truncated_bytes: 0,
                        detail: Some(format!(
                            "footer metadata mismatch at {offset}"
                        )),
                    });
                }
                offset =
                    offset.saturating_add(rec.header.aligned_span());
                valid_records += 1;
            }
            Err(err) => {
                return Ok(FsckReport {
                    path: path.to_path_buf(),
                    pack_id: hdr.pack_id.get(),
                    pool: hdr.pool.as_str().to_owned(),
                    sealed: true,
                    ok: false,
                    valid_records,
                    first_corrupt_offset: Some(offset),
                    repaired: false,
                    truncated_bytes: 0,
                    detail: Some(err.to_string()),
                });
            }
        }
    }

    if offset != data_end {
        return Ok(FsckReport {
            path: path.to_path_buf(),
            pack_id: hdr.pack_id.get(),
            pool: hdr.pool.as_str().to_owned(),
            sealed: true,
            ok: false,
            valid_records,
            first_corrupt_offset: Some(offset),
            repaired: false,
            truncated_bytes: 0,
            detail: Some(format!(
                "data ended at {offset}, footer starts at {data_end}"
            )),
        });
    }

    Ok(FsckReport {
        path: path.to_path_buf(),
        pack_id: hdr.pack_id.get(),
        pool: hdr.pool.as_str().to_owned(),
        sealed: true,
        ok: true,
        valid_records,
        first_corrupt_offset: None,
        repaired: false,
        truncated_bytes: 0,
        detail: None,
    })
}
