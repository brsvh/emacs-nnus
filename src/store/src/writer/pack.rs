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

//! Zstd dictionary registry, pack metadata, fetched body recording,
//! referred upgrades, and index queue pruning.

use nnus_core::{Aid, PackId, now_unix_secs};
use rusqlite::{OptionalExtension, Transaction};

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::marks_global::{alloc_seq, next_index_seq_in_tx};
use super::types::{
    FetchedBodyUpdate, PackMetaUpdate, ReferredArticleUpdate,
};
use crate::StoreError;
use crate::state::{
    ArticleState, XFLAG_FORGOTTEN, XFLAG_REMOTE_ABSENT,
};

impl StoreWriter {
    /// Ensure a `zdict` row exists (including `dict_id = 0` sentinel
    /// for cold-start packs without a trained dictionary).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn ensure_zdict_row(
        &self,
        dict_id: i64,
        scope: &str,
        sha256: &[u8],
        path: &str,
        samples: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::EnsureZdictRow {
            dict_id,
            scope: scope.to_owned(),
            sha256: sha256.to_vec(),
            path: path.to_owned(),
            samples,
            reply,
        })
    }

    /// Look up or register a Zstd dictionary by full 32-byte SHA-256,
    /// returning its unique positive `zdict.id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or ID-overflow failure.
    pub fn register_zdict(
        &self,
        scope: &str,
        sha256: [u8; 32],
        path: &str,
        samples: i64,
    ) -> Result<u32, StoreError> {
        self.call(|reply| WriteCmd::RegisterZdict {
            scope: scope.to_owned(),
            sha256,
            path: path.to_owned(),
            samples,
            reply,
        })
    }

    /// Allocate the next positive `PackId` (`1 ..= 2^31 - 1`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on overflow or SQLite failure.
    pub fn allocate_next_pack_id(
        &self,
    ) -> Result<PackId, StoreError> {
        self.call(|reply| WriteCmd::AllocateNextPackId { reply })
    }

    /// Insert or update a `pack` metadata row.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn upsert_pack_meta(
        &self,
        meta: PackMetaUpdate,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpsertPackMeta { meta, reply })
    }

    /// Commit fetched body locations strictly after packfile
    /// `fdatasync`), updating `article`, `pack`, and
    /// `index_queue(op = 2)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn record_fetched_bodies(
        &self,
        updates: Vec<FetchedBodyUpdate>,
        pack_meta: Option<PackMetaUpdate>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::RecordFetchedBodies {
            updates,
            pack_meta,
            reply,
        })
    }

    /// Insert synthetic benchmark article body rows and optional pack
    /// metadata in a single write transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn record_bench_bodies(
        &self,
        rows: Vec<(i64, i64, [u8; 16], i64)>,
        pack_meta: Option<PackMetaUpdate>,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::RecordBenchBodies {
            rows,
            pack_meta,
            reply,
        })
    }

    /// Upgrade referred sparse/overview rows in-place to
    /// [`ArticleState::Fetched`]
    /// Upgrade referred articles, updating headers, `loc`, `body_h`,
    /// `remote_absent`/`forgotten`, and writing `index_queue` op 2.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn upgrade_referred_articles(
        &self,
        updates: Vec<ReferredArticleUpdate>,
        pack_meta: Option<PackMetaUpdate>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::UpgradeReferredArticles {
            updates,
            pack_meta,
            reply,
        })
    }

    /// Set `xflags.remote_absent` (`bit 0`) on `aids` after `430` and
    /// record `checked_at` on sparse rows for the 30-day
    /// cooldown window.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn mark_remote_absent(
        &self,
        aids: Vec<Aid>,
        checked_at: i64,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::MarkRemoteAbsent {
            aids,
            checked_at,
            reply,
        })
    }

    /// Mark `pack_id` as `PACK_STATE_DEAD (3)` with zero live rows
    /// so callers may safely unlink the file after `COMMIT`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn mark_pack_dead(
        &self,
        pack_id: PackId,
    ) -> Result<bool, StoreError> {
        self.call(|reply| WriteCmd::MarkPackDead { pack_id, reply })
    }

    /// Mark an open pack as `PACK_STATE_SEALED (1)` with final file
    /// byte length and seal timestamp.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn set_pack_sealed(
        &self,
        pack_id: PackId,
        bytes: i64,
        sealed_at: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::SetPackSealed {
            pack_id,
            bytes,
            sealed_at,
            reply,
        })
    }

    /// Delete applied `index_queue` rows with `seq <= max_seq`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn prune_index_queue(
        &self,
        max_seq: i64,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::PruneIndexQueue {
            max_seq,
            reply,
        })
    }
}

impl WriterEngine {
    pub(super) fn ensure_zdict_row(
        &mut self,
        dict_id: i64,
        scope: &str,
        sha256: &[u8],
        path: &str,
        samples: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            concat!(
                "INSERT OR IGNORE INTO zdict(",
                "id, scope, sha256, path, samples, created",
                ") VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
            ),
            (dict_id, scope, sha256, path, samples, now_unix_secs()),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn register_zdict(
        &mut self,
        scope: &str,
        sha256: &[u8; 32],
        path: &str,
        samples: i64,
    ) -> Result<u32, StoreError> {
        if sha256 == &[0u8; 32] {
            return Err(StoreError::InvalidInput(
                "zero sha256 is reserved for sentinel zdict 0"
                    .to_owned(),
            ));
        }
        let tx = self.conn.transaction()?;
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM zdict WHERE id > 0 AND sha256 = ?1",
                [sha256.as_slice()],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            tx.execute(
                "UPDATE zdict SET path = ?1 WHERE id = ?2",
                (path, id),
            )?;
            tx.commit()?;
            return u32::try_from(id).map_err(|_| {
                StoreError::InvalidInput(
                    "zdict id overflow".to_owned(),
                )
            });
        }
        let max_id: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM zdict",
            [],
            |r| r.get(0),
        )?;
        let next = max_id.saturating_add(1).max(1);
        let id_u32 = u32::try_from(next).map_err(|_| {
            StoreError::InvalidInput("zdict id overflow".to_owned())
        })?;
        tx.execute(
            concat!(
                "INSERT INTO zdict(",
                "id, scope, sha256, path, samples, created",
                ") VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
            ),
            (
                next,
                scope,
                sha256.as_slice(),
                path,
                samples,
                now_unix_secs(),
            ),
        )?;
        tx.commit()?;
        Ok(id_u32)
    }

    pub(super) fn allocate_next_pack_id(
        &mut self,
    ) -> Result<PackId, StoreError> {
        let max_id: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM pack",
            [],
            |r| r.get(0),
        )?;
        let next = u32::try_from(max_id.saturating_add(1)).map_err(
            |_| {
                StoreError::InvalidInput(
                    "pack_id overflow".to_owned(),
                )
            },
        )?;
        PackId::new(next)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))
    }

    pub(super) fn upsert_pack_meta(
        &mut self,
        meta: &PackMetaUpdate,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        upsert_pack_in_tx(&tx, meta)?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn record_fetched_bodies(
        &mut self,
        updates: &[FetchedBodyUpdate],
        pack_meta: Option<&PackMetaUpdate>,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        if let Some(meta) = pack_meta {
            upsert_pack_in_tx(&tx, meta)?;
        }
        let mut changed = 0usize;
        if !updates.is_empty() {
            let clr_mask = !XFLAG_REMOTE_ABSENT;
            let persist_st = ArticleState::Persistent.as_i64();
            let fetched_st = ArticleState::Fetched.as_i64();
            let sparse_st = ArticleState::Sparse.as_i64();
            let mut upd = tx.prepare_cached(concat!(
                "UPDATE article SET ",
                "state = CASE WHEN state = ?1 THEN ?1 ELSE ?2 END, ",
                "loc = ?3, body_h = ?4, bytes = ?5, ",
                "mime_class = COALESCE(?6, mime_class), ",
                "extra = COALESCE(?7, extra), ",
                "xflags = xflags & ?8 ",
                "WHERE id = ?9 AND state > ?10 ",
                "AND (xflags & ?11) = 0"
            ))?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            let mut iq = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, 2)"
            ))?;
            for u in updates {
                let n = upd.execute((
                    persist_st,
                    fetched_st,
                    u.loc.as_raw(),
                    u.body_h.as_slice(),
                    u.bytes,
                    u.mime_class,
                    u.extra.as_deref(),
                    clr_mask,
                    u.aid.get(),
                    sparse_st,
                    XFLAG_FORGOTTEN,
                ))?;
                if n > 0 {
                    iq.execute((
                        alloc_seq(&mut next_iq),
                        u.aid.get(),
                    ))?;
                    changed += n;
                }
            }
            self.next_index_seq = next_iq;
        }
        tx.commit()?;
        Ok(changed)
    }

    pub(super) fn upgrade_referred_articles(
        &mut self,
        updates: &[ReferredArticleUpdate],
        pack_meta: Option<&PackMetaUpdate>,
    ) -> Result<usize, StoreError> {
        let now = now_unix_secs();
        let tx = self.conn.transaction()?;
        if let Some(meta) = pack_meta {
            upsert_pack_in_tx(&tx, meta)?;
        }
        let mut upgraded = 0usize;
        if !updates.is_empty() {
            let clr_mask = !(XFLAG_REMOTE_ABSENT | XFLAG_FORGOTTEN);
            let persist_st = ArticleState::Persistent.as_i64();
            let fetched_st = ArticleState::Fetched.as_i64();
            let mut upd = tx.prepare_cached(concat!(
                "UPDATE article SET ",
                "state = CASE WHEN state = ?1 THEN ?1 ELSE ?2 END, ",
                "loc = ?3, body_h = ?4, bytes = ?5, lines = ?6, ",
                "mime_class = COALESCE(?7, mime_class), ",
                "extra = COALESCE(?8, extra), ",
                "date = COALESCE(?9, date), arrived = ?10, ",
                "subject = ?11, author = ?12, refs = ?13, ",
                "subj_h = ?14, xflags = xflags & ?15 WHERE id = ?16"
            ))?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            let mut iq = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, 2)"
            ))?;
            for u in updates {
                let n = upd.execute((
                    persist_st,
                    fetched_st,
                    u.loc.as_raw(),
                    u.body_h.as_slice(),
                    u.bytes,
                    u.lines,
                    u.mime_class,
                    u.extra.as_deref(),
                    u.date,
                    now,
                    &u.subject,
                    &u.author,
                    u.refs.as_deref(),
                    u.subj_h,
                    clr_mask,
                    u.aid.get(),
                ))?;
                if n > 0 {
                    iq.execute((
                        alloc_seq(&mut next_iq),
                        u.aid.get(),
                    ))?;
                    upgraded += n;
                }
            }
            self.next_index_seq = next_iq;
        }
        tx.commit()?;
        Ok(upgraded)
    }

    pub(super) fn mark_remote_absent(
        &mut self,
        aids: &[Aid],
        checked_at: i64,
    ) -> Result<usize, StoreError> {
        if aids.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut marked = 0usize;
        let sparse_st = ArticleState::Sparse.as_i64();
        let overview_st = ArticleState::Overview.as_i64();
        {
            let mut upd = tx.prepare_cached(concat!(
                "UPDATE article SET xflags = xflags | ?1, ",
                "arrived = CASE WHEN state = ?2 ",
                "OR (state = ?3 AND (xflags & ?4) != 0) ",
                "THEN ?5 ELSE arrived END WHERE id = ?6"
            ))?;
            for &aid in aids {
                marked += upd.execute((
                    XFLAG_REMOTE_ABSENT,
                    sparse_st,
                    overview_st,
                    XFLAG_FORGOTTEN,
                    checked_at,
                    aid.get(),
                ))?;
            }
        }
        tx.commit()?;
        Ok(marked)
    }

    pub(super) fn mark_pack_dead(
        &mut self,
        pack_id: PackId,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            concat!(
                "UPDATE pack SET state = ?1, ",
                "live_frames = 0, live_bytes = 0 ",
                "WHERE id = ?2"
            ),
            (crate::state::PACK_STATE_DEAD, i64::from(pack_id.get())),
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub(super) fn set_pack_sealed(
        &mut self,
        pack_id: PackId,
        bytes: i64,
        sealed_at: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            concat!(
                "UPDATE pack SET state = ?1, bytes = ?2, ",
                "sealed = COALESCE(?3, sealed) ",
                "WHERE id = ?4"
            ),
            (
                crate::state::PACK_STATE_SEALED,
                bytes,
                sealed_at,
                i64::from(pack_id.get()),
            ),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn prune_index_queue(
        &mut self,
        max_seq: i64,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        let prev_max: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM index_queue",
            [],
            |r| r.get(0),
        )?;
        let watermark =
            max_seq.max(prev_max).max(self.next_index_seq - 1);
        tx.execute(
            concat!(
                "INSERT INTO meta(key, value) ",
                "VALUES ('index_queue_seq', ?1) ",
                "ON CONFLICT(key) DO UPDATE SET value = CAST(",
                "MAX(CAST(value AS INTEGER), ",
                "CAST(excluded.value AS INTEGER)) AS TEXT)"
            ),
            [watermark.to_string()],
        )?;
        let deleted = tx.execute(
            "DELETE FROM index_queue WHERE seq <= ?1",
            [max_seq],
        )?;
        tx.commit()?;
        self.next_index_seq =
            self.next_index_seq.max(watermark.saturating_add(1));
        Ok(deleted)
    }

    pub(super) fn record_bench_bodies(
        &mut self,
        rows: &[(i64, i64, [u8; 16], i64)],
        pack_meta: Option<&PackMetaUpdate>,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        if let Some(meta) = pack_meta {
            upsert_pack_in_tx(&tx, meta)?;
        }
        {
            let mut ins = tx.prepare_cached(concat!(
                "INSERT INTO article(",
                "id, mid_h, state, xflags, thread_flags, root, ",
                "loc, body_h, bytes, mid",
                ") VALUES (?1, ?1, 2, 0, 0, ?1, ?2, ?3, ?4, ?5)"
            ))?;
            for &(aid, loc, ref bh, bytes) in rows {
                let mid = format!("bench-{aid}@nnus.local");
                ins.execute((aid, loc, bh.as_slice(), bytes, mid))?;
            }
        }
        tx.commit()?;
        Ok(())
    }
}

pub(super) fn upsert_pack_in_tx(
    tx: &Transaction<'_>,
    meta: &PackMetaUpdate,
) -> Result<(), StoreError> {
    tx.execute(
        concat!(
            "INSERT INTO pack(",
            "id, pool, generation, path, dict, level, state, ",
            "frames, bytes, live_frames, live_bytes, created, sealed",
            ") VALUES (",
            "?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13",
            ") ON CONFLICT(id) DO UPDATE SET ",
            "state = excluded.state, ",
            "frames = excluded.frames, ",
            "bytes = excluded.bytes, ",
            "live_frames = excluded.live_frames, ",
            "live_bytes = excluded.live_bytes, ",
            "sealed = COALESCE(excluded.sealed, pack.sealed)"
        ),
        (
            i64::from(meta.pack_id.get()),
            meta.pool,
            meta.generation,
            &meta.path,
            meta.dict_id,
            meta.level,
            meta.state,
            meta.frames,
            meta.bytes,
            meta.live_frames,
            meta.live_bytes,
            now_unix_secs(),
            meta.sealed,
        ),
    )?;
    Ok(())
}
