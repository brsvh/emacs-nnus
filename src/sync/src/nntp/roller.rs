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

//! Rolling cache-pool `.nnpk` writer and MIME classification helpers.

use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use nnus_core::{Aid, PackId, now_unix_secs};
use nnus_pack::{
    AppendReceipt, CACHE_TARGET_BYTES, DEFAULT_ZSTD_LEVEL, PackDict,
    PackWriter, Pool, RecordKind, init_pack_dir,
};
use nnus_store::{
    PackMetaUpdate, ReferredArticleUpdate, StoreWriter,
};
use sha2::{Digest, Sha256};

use crate::SyncError;
use crate::lifecycle::target::{
    register_active_roller_pack, unregister_active_roller_pack,
};

/// Rolling cache-pool `.nnpk` writer flushing data before DB commit.
#[derive(Debug)]
pub struct CachePackRoller {
    gen_dir: PathBuf,
    generation: i64,
    target_bytes: u64,
    dict: Option<PackDict>,
    dict_id: i64,
    active: Option<(PackWriter, PathBuf, i64, i64)>,
    packs_created: usize,
}

impl CachePackRoller {
    /// Open a cache-pool roller with [`CACHE_TARGET_BYTES`] rotation.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError`] on directory creation, dictionary load,
    /// or SQLite registration failure.
    pub fn open(
        writer: &StoreWriter,
        cache_dir: &Path,
        dict_path: Option<&Path>,
    ) -> Result<Self, SyncError> {
        Self::open_with_target(
            writer,
            cache_dir,
            dict_path,
            CACHE_TARGET_BYTES,
        )
    }

    /// Open a cache-pool roller with an explicit `target_bytes` roll
    /// threshold.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError`] on directory creation, dictionary load,
    /// or SQLite registration failure.
    pub fn open_with_target(
        writer: &StoreWriter,
        cache_dir: &Path,
        dict_path: Option<&Path>,
        target_bytes: u64,
    ) -> Result<Self, SyncError> {
        let generation = 1i64;
        let gen_dir = cache_dir.join(format!("g{generation}"));
        let _ = init_pack_dir(&gen_dir)?;

        let (dict, dict_id) = if let Some(dp) = dict_path {
            let raw_dict = fs::read(dp)?;
            let digest = Sha256::digest(&raw_dict);
            let mut full_sha = [0u8; 32];
            full_sha.copy_from_slice(digest.as_slice());
            let id_u32 = writer.register_zdict(
                "cache",
                full_sha,
                &dp.display().to_string(),
                0,
            )?;
            let loaded = PackDict::load(id_u32, "cache", dp)?;
            (Some(loaded), i64::from(id_u32))
        } else {
            let zero_sha = [0u8; 32];
            writer.ensure_zdict_row(0, "none", &zero_sha, "", 0)?;
            (None, 0)
        };

        Ok(Self {
            gen_dir,
            generation,
            target_bytes: target_bytes.max(1),
            dict,
            dict_id,
            active: None,
            packs_created: 0,
        })
    }

    /// Return the number of `.nnpk` packfiles created by this roller.
    #[must_use]
    pub const fn packs_created(&self) -> usize {
        self.packs_created
    }

    /// Return `true` when the active pack reached its target size.
    #[must_use]
    pub fn needs_roll(&self) -> bool {
        self.active.as_ref().is_some_and(|(pw, _, _, _)| {
            pw.current_offset() >= self.target_bytes
        })
    }

    /// Seal and release the active packfile, returning its metadata.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError`] on pack sealing I/O failure.
    pub fn seal_active(
        &mut self,
    ) -> Result<Option<PackMetaUpdate>, SyncError> {
        let Some((old_pw, old_path, frames, bytes)) =
            self.active.take()
        else {
            return Ok(None);
        };
        let pack_id = old_pw.header().pack_id;
        let rep = old_pw.seal();
        unregister_active_roller_pack(pack_id);
        let rep = rep?;
        Ok(Some(PackMetaUpdate {
            pack_id: rep.pack_id,
            pool: Pool::Cache as i64,
            generation: self.generation,
            path: old_path.display().to_string(),
            dict_id: self.dict_id,
            level: i64::from(DEFAULT_ZSTD_LEVEL),
            state: 1,
            frames,
            bytes: rep.file_size as i64,
            live_frames: frames,
            live_bytes: bytes,
            sealed: Some(now_unix_secs()),
        }))
    }

    fn ensure_open(
        &mut self,
        writer: &StoreWriter,
    ) -> Result<(), SyncError> {
        if self.active.is_some() {
            return Ok(());
        }
        let pid: PackId = writer.allocate_next_pack_id()?;
        let path =
            self.gen_dir.join(format!("pk-{:06}.nnpk", pid.get()));
        let pw = PackWriter::create(
            &path,
            Pool::Cache,
            pid,
            self.dict.as_ref(),
        )?;
        // Register the new open pack row immediately so subsequent
        // rolls never reuse `pid` and startup recovery tracks
        // every open packfile even on early SIGKILL.
        writer.upsert_pack_meta(PackMetaUpdate {
            pack_id: pid,
            pool: Pool::Cache as i64,
            generation: self.generation,
            path: path.display().to_string(),
            dict_id: self.dict_id,
            level: i64::from(DEFAULT_ZSTD_LEVEL),
            state: 0,
            frames: 0,
            bytes: pw.current_offset() as i64,
            live_frames: 0,
            live_bytes: 0,
            sealed: None,
        })?;
        self.packs_created += 1;
        register_active_roller_pack(pid);
        self.active = Some((pw, path, 0, 0));
        Ok(())
    }

    /// Append one raw RFC 5322 article frame to the active packfile.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError`] on pack creation, compression, or I/O.
    pub fn append(
        &mut self,
        writer: &StoreWriter,
        aid: Aid,
        raw: &[u8],
    ) -> Result<AppendReceipt, SyncError> {
        self.ensure_open(writer)?;
        let Some((ref mut pw, _, ref mut frames, ref mut bytes)) =
            self.active
        else {
            return Err(SyncError::Task(
                "pack roller has no active writer".to_owned(),
            ));
        };
        let rec = pw.append(aid, RecordKind::ArticleRaw, raw)?;
        *frames += 1;
        *bytes += i64::from(rec.comp_len);
        Ok(rec)
    }

    /// Flush and `fdatasync` the active open packfile.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError`] on pack flush I/O failure.
    pub fn sync_current(
        &mut self,
    ) -> Result<Option<PackMetaUpdate>, SyncError> {
        let Some((ref mut pw, ref path, frames, bytes)) = self.active
        else {
            return Ok(None);
        };
        pw.sync()?;
        Ok(Some(PackMetaUpdate {
            pack_id: pw.header().pack_id,
            pool: Pool::Cache as i64,
            generation: self.generation,
            path: path.display().to_string(),
            dict_id: self.dict_id,
            level: i64::from(DEFAULT_ZSTD_LEVEL),
            state: 0,
            frames,
            bytes: pw.current_offset() as i64,
            live_frames: frames,
            live_bytes: bytes,
            sealed: None,
        }))
    }
}

impl Drop for CachePackRoller {
    fn drop(&mut self) {
        if let Some((pw, _, _, _)) = self.active.take() {
            unregister_active_roller_pack(pw.header().pack_id);
        }
    }
}

pub(super) fn flush_referred_pack(
    writer: &StoreWriter,
    updates: &mut Vec<ReferredArticleUpdate>,
    pack_meta: PackMetaUpdate,
) -> Result<usize, SyncError> {
    if updates.is_empty() {
        writer.upsert_pack_meta(pack_meta)?;
        Ok(0)
    } else {
        let batch = std::mem::take(updates);
        Ok(writer
            .upgrade_referred_articles(batch, Some(pack_meta))?)
    }
}

pub(crate) fn classify_extra(
    raw: &[u8],
) -> (Option<i64>, Option<String>) {
    let (cls, extra_hdrs) =
        nnus_mime::classify_and_extract_extra(raw);
    let extra =
        extra_hdrs.and_then(|e| serde_json::to_string(&e).ok());
    (Some(cls.as_i64()), extra)
}

pub(super) fn pop_chunk<T>(queue: &Mutex<VecDeque<T>>) -> Option<T> {
    let mut guard = queue.lock().ok()?;
    guard.pop_front()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nnus_pack::PackReader;
    use nnus_store::StoreReader;

    #[test]
    fn roller_rolls_before_db_flush_without_overwriting_pack_id()
    -> std::result::Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-roller-roll-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let cache = dir.join("cache");

        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let mut roller = CachePackRoller::open_with_target(
            &writer, &cache, None, 100,
        )
        .map_err(|e| e.to_string())?;

        let body1 = b"From: A\r\nSubject: 1\r\n\r\n".repeat(40);
        let body2 = b"From: B\r\nSubject: 2\r\n\r\n".repeat(40);

        let r1 = roller
            .append(&writer, Aid::new(1), &body1)
            .map_err(|e| e.to_string())?;
        assert!(roller.needs_roll());
        let sm = roller
            .seal_active()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing sealed meta".to_owned())?;
        writer.upsert_pack_meta(sm).map_err(|e| e.to_string())?;

        let r2 = roller
            .append(&writer, Aid::new(2), &body2)
            .map_err(|e| e.to_string())?;
        let m2 = roller
            .sync_current()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing open meta".to_owned())?;
        writer.upsert_pack_meta(m2).map_err(|e| e.to_string())?;
        writer.shutdown().map_err(|e| e.to_string())?;

        assert_ne!(r1.loc.pack_id(), r2.loc.pack_id());

        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let p1 = reader
            .pack_location(r1.loc.pack_id())
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing p1".to_owned())?;
        let p2 = reader
            .pack_location(r2.loc.pack_id())
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing p2".to_owned())?;
        let pr1 = PackReader::open(&p1.path, None)
            .map_err(|e| e.to_string())?;
        let pr2 = PackReader::open(&p2.path, None)
            .map_err(|e| e.to_string())?;
        let got1 = pr1
            .read_at(r1.loc.offset(), None)
            .map_err(|e| e.to_string())?;
        let got2 = pr2
            .read_at(r2.loc.offset(), None)
            .map_err(|e| e.to_string())?;
        assert_eq!(got1.raw, body1);
        assert_eq!(got2.raw, body2);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn roller_assigns_distinct_zdict_ids_for_two_dictionaries()
    -> std::result::Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-roller-dicts-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let cache = dir.join("cache");

        let samples_a: Vec<Vec<u8>> = (0..40)
            .map(|i| {
                format!(
                    concat!(
                        "From: a{0}@a.org\r\n",
                        "Subject: A {0}\r\n\r\n",
                        "body a {0}\r\n"
                    ),
                    i
                )
                .into_bytes()
            })
            .collect();
        let samples_b: Vec<Vec<u8>> = (0..40)
            .map(|i| {
                format!(
                    concat!(
                        "From: b{0}@b.org\r\n",
                        "Subject: B {0}\r\n\r\n",
                        "body b {0}\r\n"
                    ),
                    i
                )
                .into_bytes()
            })
            .collect();
        let da = dir.join("dict-a.zdict");
        let db_dict = dir.join("dict-b.zdict");
        let d_a = PackDict::train(1, "a", &samples_a, 16_384)
            .map_err(|e| e.to_string())?;
        fs::write(&da, d_a.bytes()).map_err(|e| e.to_string())?;
        let d_b = PackDict::train(2, "b", &samples_b, 16_384)
            .map_err(|e| e.to_string())?;
        fs::write(&db_dict, d_b.bytes())
            .map_err(|e| e.to_string())?;

        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let mut r_a =
            CachePackRoller::open(&writer, &cache, Some(&da))
                .map_err(|e| e.to_string())?;
        let rec_a = r_a
            .append(&writer, Aid::new(1), &samples_a[0])
            .map_err(|e| e.to_string())?;
        let ma = r_a
            .sync_current()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing ma".to_owned())?;
        writer.upsert_pack_meta(ma).map_err(|e| e.to_string())?;

        let mut r_b =
            CachePackRoller::open(&writer, &cache, Some(&db_dict))
                .map_err(|e| e.to_string())?;
        let rec_b = r_b
            .append(&writer, Aid::new(2), &samples_b[0])
            .map_err(|e| e.to_string())?;
        let mb = r_b
            .sync_current()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing mb".to_owned())?;
        writer.upsert_pack_meta(mb).map_err(|e| e.to_string())?;
        writer.shutdown().map_err(|e| e.to_string())?;

        assert_ne!(r_a.dict_id, r_b.dict_id);

        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        for (rec, want) in
            [(rec_a, &samples_a[0]), (rec_b, &samples_b[0])]
        {
            let pl = reader
                .pack_location(rec.loc.pack_id())
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "missing pack loc".to_owned())?;
            let dp = pl
                .dict_path
                .as_ref()
                .ok_or_else(|| "missing dict path".to_owned())?;
            let d = PackDict::load(pl.dict_id, &pl.dict_scope, dp)
                .map_err(|e| e.to_string())?;
            let pr = PackReader::open(&pl.path, Some(&d))
                .map_err(|e| e.to_string())?;
            let got = pr
                .read_at(rec.loc.offset(), None)
                .map_err(|e| e.to_string())?;
            assert_eq!(got.raw, *want);
        }
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
