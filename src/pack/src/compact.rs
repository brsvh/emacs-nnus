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

//! Zero-recompress cache compaction and L19 persistent compaction
//! helpers for `.nnpk` packfiles.

use nnus_core::{Aid, PackLoc};
use serde::Serialize;

use crate::error::PackError;
use crate::format::{Codec, FileHeader};
use crate::reader::PackReader;
use crate::writer::{AppendReceipt, PackWriter};

/// Survival ratio threshold (`live_bytes / bytes`) below which
/// sealed cache packs compact (`write amp <= 1 / 0.75 = 1.33`).
pub const CACHE_COMPACT_SURVIVAL_RATIO: f64 = 0.25;

/// Survival ratio threshold (`live_bytes / bytes`) below which sealed
/// persistent packs are eligible for L19 compaction.
pub const PERSISTENT_COMPACT_SURVIVAL_RATIO: f64 = 0.50;

/// Default Zstd compression level used when compacting persistent
/// packs.
pub const PERSISTENT_COMPACT_ZSTD_LEVEL: i32 = 19;

/// Single live record scheduled for compaction or cross-pool
/// migration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactInputRecord {
    /// Article identifier.
    pub aid: Aid,
    /// Existing record location in the source packfile.
    pub old_loc: PackLoc,
}

/// Outcome for one record copied into a destination packfile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CompactedRecord {
    /// Article identifier.
    pub aid: Aid,
    /// Previous pack location.
    pub old_loc: PackLoc,
    /// Compressed byte size occupied in the source packfile.
    pub old_comp_bytes: u32,
    /// New append receipt in the destination packfile.
    pub receipt: AppendReceipt,
    /// `true` when the frame was decompressed and recompressed.
    pub recompressed: bool,
}

/// Summary returned by [`copy_live_records`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackCopyReport {
    /// Per-record destination receipts in input order.
    pub records: Vec<CompactedRecord>,
    /// Compressed bytes read from the source packfile.
    pub bytes_read: u64,
    /// Compressed bytes written to the destination packfile.
    pub bytes_written: u64,
    /// Number of records copied raw without decompression.
    pub raw_copied: usize,
    /// Number of records decompressed and recompressed.
    pub recompressed: usize,
}

/// Return whether a record with `rec_codec` stored in `src_header`
/// can be copied verbatim into `dst_header` without decompression.
///
/// Cold-start `Codec::Zstd` frames are deliberately upgraded to
/// `Codec::ZstdDict` whenever the destination pack uses a dictionary.
#[must_use]
pub fn can_raw_copy(
    src_header: FileHeader,
    dst_header: FileHeader,
    rec_codec: Codec,
    force_recompress: bool,
) -> bool {
    if force_recompress {
        return false;
    }
    let dst_has_dict = dst_header.dict_id != 0;
    match rec_codec {
        Codec::Stored => true,
        Codec::Zstd => !dst_has_dict,
        Codec::ZstdDict => {
            dst_has_dict
                && src_header.dict_id == dst_header.dict_id
                && src_header.dict_sha256 == dst_header.dict_sha256
        }
    }
}

/// Copy `records` from `reader` into `writer`.
///
/// Copies compressed frames verbatim whenever [`can_raw_copy`]
/// returns `true`, and falls back to verified decode + recompress
/// when `force_recompress` is set, dictionaries differ, or cold-start
/// non-dictionary frames are upgraded into a dictionary-backed pack.
///
/// # Errors
///
/// Returns [`PackError`] on read, checksum, compression, or write
/// failures.
pub fn copy_live_records(
    reader: &PackReader,
    writer: &mut PackWriter,
    records: &[CompactInputRecord],
    force_recompress: bool,
) -> Result<PackCopyReport, PackError> {
    let src_hdr = reader.header();
    let dst_hdr = writer.header();
    let mut out = Vec::with_capacity(records.len());
    let mut bytes_read = 0u64;
    let mut bytes_written = 0u64;
    let mut raw_copied = 0usize;
    let mut recompressed = 0usize;

    for item in records {
        let raw_frame = reader.read_raw_loc(item.old_loc)?;
        let old_comp = raw_frame.header.comp_len;
        bytes_read = bytes_read.saturating_add(u64::from(old_comp));

        let (receipt, was_recompressed) = if can_raw_copy(
            src_hdr,
            dst_hdr,
            raw_frame.header.codec,
            force_recompress,
        ) {
            let rec = writer.append_raw_frame(
                item.aid,
                raw_frame.header.kind,
                raw_frame.header.codec,
                raw_frame.header.raw_len,
                raw_frame.header.raw_xxh3,
                &raw_frame.payload,
            )?;
            raw_copied += 1;
            (rec, false)
        } else {
            let decoded = reader.read_loc(
                item.old_loc,
                Some(u64::from(raw_frame.header.raw_len)),
            )?;
            let rec = writer.append(
                item.aid,
                decoded.header.kind,
                &decoded.raw,
            )?;
            recompressed += 1;
            (rec, true)
        };

        bytes_written =
            bytes_written.saturating_add(u64::from(receipt.comp_len));
        out.push(CompactedRecord {
            aid: item.aid,
            old_loc: item.old_loc,
            old_comp_bytes: old_comp,
            receipt,
            recompressed: was_recompressed,
        });
    }

    Ok(PackCopyReport {
        records: out,
        bytes_read,
        bytes_written,
        raw_copied,
        recompressed,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FsckOptions, PackDict, Pool, RecordKind, fsck_pack};
    use nnus_core::PackId;

    fn sample_body(i: usize) -> Vec<u8> {
        format!(
            concat!(
                "From: Alice <alice@example.org>\r\n",
                "Subject: Compaction test article #{i}\r\n",
                "Message-ID: <compact-{i}@example.org>\r\n\r\n",
                "Body line one for compaction {i}.\r\n",
                "Body line two repeating RFC 5322 headers and ",
                "discussion text for dictionary compression {i}.\r\n"
            ),
            i = i
        )
        .into_bytes()
    }

    #[test]
    fn raw_copy_upgrade_l19_and_open_append_preserve_bytes()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-pack-compact-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

        // Train a tiny valid dictionary from repeated samples.
        let samples: Vec<Vec<u8>> =
            (0..64).map(sample_body).collect();
        let dict = PackDict::train(1, "test", &samples, 8 * 1024)
            .map_err(|e| e.to_string())?;

        // 1. Source dict-backed pack with 4 frames.
        let src_path = dir.join("pk-000001.nnpk");
        let p1 = PackId::new(1).map_err(|e| e.to_string())?;
        let mut pw1 = PackWriter::create(
            &src_path,
            Pool::Cache,
            p1,
            Some(&dict),
        )
        .map_err(|e| e.to_string())?;
        let mut locs = Vec::new();
        for i in 1..=4usize {
            let aid = Aid::new(i as i64);
            let rec = pw1
                .append(aid, RecordKind::ArticleRaw, &sample_body(i))
                .map_err(|e| e.to_string())?;
            locs.push(CompactInputRecord {
                aid,
                old_loc: rec.loc,
            });
        }
        pw1.seal().map_err(|e| e.to_string())?;

        // 2. Zero-recompress raw copy of surviving record #1 and #3.
        let dst_path = dir.join("pk-000002.nnpk");
        let p2 = PackId::new(2).map_err(|e| e.to_string())?;
        let mut pw2 = PackWriter::create(
            &dst_path,
            Pool::Persistent,
            p2,
            Some(&dict),
        )
        .map_err(|e| e.to_string())?;
        let rd1 = PackReader::open(&src_path, Some(&dict))
            .map_err(|e| e.to_string())?;
        let rep = copy_live_records(
            &rd1,
            &mut pw2,
            &[locs[0], locs[2]],
            false,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(rep.raw_copied, 2);
        assert_eq!(rep.recompressed, 0);
        pw2.sync().map_err(|e| e.to_string())?;
        drop(pw2);

        // 3. Reopen unsealed pack with open_append and add record #4.
        let mut pw2_more =
            PackWriter::open_append(&dst_path, Some(&dict), 3)
                .map_err(|e| e.to_string())?;
        assert_eq!(pw2_more.record_count(), 2);
        let rep2 =
            copy_live_records(&rd1, &mut pw2_more, &[locs[3]], false)
                .map_err(|e| e.to_string())?;
        assert_eq!(rep2.raw_copied, 1);
        pw2_more.seal().map_err(|e| e.to_string())?;

        // Verify fsck and byte-exact readback on reopened pack.
        let fsck =
            fsck_pack(&dst_path, Some(&dict), FsckOptions::default())
                .map_err(|e| e.to_string())?;
        assert_eq!(fsck.valid_records, 3);
        assert!(fsck.ok);

        let rd2 = PackReader::open(&dst_path, Some(&dict))
            .map_err(|e| e.to_string())?;
        let got1 = rd2
            .read_loc(rep.records[0].receipt.loc, None)
            .map_err(|e| e.to_string())?;
        assert_eq!(got1.raw, sample_body(1));
        let got4 = rd2
            .read_loc(rep2.records[0].receipt.loc, None)
            .map_err(|e| e.to_string())?;
        assert_eq!(got4.raw, sample_body(4));

        // 4. Cold-start non-dict source upgraded to dict-backed L19.
        let cold_path = dir.join("pk-000003.nnpk");
        let p3 = PackId::new(3).map_err(|e| e.to_string())?;
        let mut pw3 =
            PackWriter::create(&cold_path, Pool::Cache, p3, None)
                .map_err(|e| e.to_string())?;
        let cold_rec = pw3
            .append(
                Aid::new(9),
                RecordKind::ArticleRaw,
                &sample_body(9),
            )
            .map_err(|e| e.to_string())?;
        pw3.seal().map_err(|e| e.to_string())?;

        let l19_path = dir.join("pk-000004.nnpk");
        let p4 = PackId::new(4).map_err(|e| e.to_string())?;
        let mut pw4 = PackWriter::create_with_level(
            &l19_path,
            Pool::Persistent,
            p4,
            Some(&dict),
            PERSISTENT_COMPACT_ZSTD_LEVEL,
        )
        .map_err(|e| e.to_string())?;
        let rd3 = PackReader::open(&cold_path, None)
            .map_err(|e| e.to_string())?;
        let upg = copy_live_records(
            &rd3,
            &mut pw4,
            &[CompactInputRecord {
                aid: Aid::new(9),
                old_loc: cold_rec.loc,
            }],
            false,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(upg.raw_copied, 0);
        assert_eq!(upg.recompressed, 1);
        pw4.seal().map_err(|e| e.to_string())?;

        let rd4 = PackReader::open(&l19_path, Some(&dict))
            .map_err(|e| e.to_string())?;
        let got9 = rd4
            .read_loc(upg.records[0].receipt.loc, None)
            .map_err(|e| e.to_string())?;
        assert_eq!(got9.raw, sample_body(9));

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
