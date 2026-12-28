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

//! Group epoch rotation, watermark updates, sync ranges, and data
//! clearing.

use std::collections::{HashMap, HashSet};

use nnus_core::{Epoch, GroupId};
use roaring::RoaringBitmap;
use rusqlite::OptionalExtension;

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::marks_global::{
    BulkGlobalUpdate, enqueue_group_reindex_in_tx,
    next_index_seq_in_tx, persist_bulk_global_marks_in_tx,
    recalc_global_marks_in_tx, write_group_mark_bitmap,
    write_sync_range_bitmap,
};
use super::types::{EpochRemapResult, MarkUpdateResult};
use crate::StoreError;
use crate::hash::{mid_hash, normalize_mid};
use crate::marks::{
    ArticleMark, GlobalMarkKind, SyncRange, serialize_bitmap,
};
use crate::recovery::{
    compute_aid_global_state, compute_group_unread,
    load_all_agg_group_marks, load_group_mark_bitmap,
    load_sync_range_bitmap,
};

impl StoreWriter {
    /// Clear all user marks and read ranges for `group`'s active
    /// epoch (`M-c`), restoring `unread` to the active article count
    /// and leaving `sync_range` untouched.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` does not exist.
    pub fn clear_group_data(
        &self,
        group: GroupId,
    ) -> Result<MarkUpdateResult, StoreError> {
        self.call(|reply| WriteCmd::ClearGroupData { group, reply })
    }

    /// Advance `group_info.epoch` to `new_epoch`, preserving
    /// older-epoch `group_article` rows without PK conflicts.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn rotate_group_epoch(
        &self,
        group: GroupId,
        new_epoch: Epoch,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::RotateGroupEpoch {
            group,
            new_epoch,
            reply,
        })
    }

    /// Execute NNTP numbering-reset epoch remap atomically:
    /// archive old mark bitmaps under `kind = 100 + old_kind`, insert
    /// new-epoch group_articles matched by `(mid_h, mid)`, migrate
    /// marks, advance `group_info.epoch`, and update `global_marks`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn remap_group_epoch(
        &self,
        group: GroupId,
        new_epoch: Epoch,
        num_mids: Vec<(u32, String)>,
    ) -> Result<EpochRemapResult, StoreError> {
        self.call(|reply| WriteCmd::RemapGroupEpoch {
            group,
            new_epoch,
            num_mids,
            reply,
        })
    }

    /// Update server and overview watermarks on `group_info`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn update_group_watermarks(
        &self,
        group: GroupId,
        active_low: Option<i64>,
        active_high: Option<i64>,
        active_count: Option<i64>,
        ov_low: Option<i64>,
        ov_high: Option<i64>,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpdateGroupWatermarks {
            group,
            active_low,
            active_high,
            active_count,
            ov_low,
            ov_high,
            reply,
        })
    }

    /// Insert inclusive ranges `[lo..=hi]` into
    /// `sync_range(grp, kind)` (`OvSynced` or `ServerGone`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn mark_group_ranges(
        &self,
        group: GroupId,
        kind: SyncRange,
        ranges: Vec<(u32, u32)>,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::MarkGroupRanges {
            group,
            kind,
            ranges,
            reply,
        })
    }
}

impl WriterEngine {
    pub(super) fn clear_group_data(
        &mut self,
        group: GroupId,
    ) -> Result<MarkUpdateResult, StoreError> {
        let tx = self.conn.transaction()?;
        let epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let (_, read_ver, read_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Read,
        )?;
        let (_, _, tick_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Ticked,
        )?;
        let (_, _, dorm_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Dormant,
        )?;

        let mut unread_aids: Vec<u32> = Vec::new();
        let mut untick_aids: Vec<u32> = Vec::new();
        let mut undorm_aids: Vec<u32> = Vec::new();
        let mut total_count: i64 = 0;

        {
            let mut stmt = tx.prepare(concat!(
                "SELECT artnum, aid FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2 ORDER BY artnum"
            ))?;
            let rows = stmt.query_map((group.get(), epoch), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (num_i64, aid_i64) = row?;
                total_count += 1;
                let (Ok(n), Ok(aid_u32)) =
                    (u32::try_from(num_i64), u32::try_from(aid_i64))
                else {
                    continue;
                };
                if read_bm.contains(n) {
                    unread_aids.push(aid_u32);
                }
                if tick_bm.contains(n) {
                    untick_aids.push(aid_u32);
                }
                if dorm_bm.contains(n) {
                    undorm_aids.push(aid_u32);
                }
            }
        }

        // Clear all user marks (ArticleMark 0..=9) for this group's
        // active epoch while leaving `sync_range` untouched.
        tx.execute(
            "DELETE FROM mark WHERE grp = ?1 AND epoch = ?2",
            (group.get(), epoch),
        )?;
        tx.execute(
            "UPDATE group_info SET unread = ?1 WHERE id = ?2",
            (total_count, group.get()),
        )?;

        let affected_nums = unread_aids
            .len()
            .max(untick_aids.len())
            .max(undorm_aids.len());
        let any_changed = !unread_aids.is_empty()
            || !untick_aids.is_empty()
            || !undorm_aids.is_empty();

        let pending = if any_changed {
            let mut crossposted: HashSet<i64> = HashSet::new();
            let has_other_groups: bool = tx.query_row(
                concat!(
                    "SELECT EXISTS(SELECT 1 FROM group_article ",
                    "WHERE grp <> ?1 LIMIT 1)"
                ),
                [group.get()],
                |r| r.get(0),
            )?;
            if has_other_groups {
                let mut sib_stmt = tx.prepare(concat!(
                    "SELECT DISTINCT m1.aid ",
                    "FROM group_article m1 ",
                    "JOIN group_article m2 ",
                    "  ON m2.aid = m1.aid AND m2.grp <> m1.grp ",
                    "JOIN group_info f2 ",
                    "  ON f2.id = m2.grp AND f2.epoch = m2.epoch ",
                    "WHERE m1.grp = ?1 AND m1.epoch = ?2"
                ))?;
                let rows = sib_stmt
                    .query_map((group.get(), epoch), |r| {
                        r.get::<_, i64>(0)
                    })?;
                for row in rows {
                    crossposted.insert(row?);
                }
            }

            let mut sets: [Vec<u32>; 4] = Default::default();
            let mut clears: [Vec<u32>; 4] = Default::default();
            let mut cross_recalc: HashSet<i64> = HashSet::new();

            for aid in unread_aids {
                if crossposted.contains(&i64::from(aid)) {
                    cross_recalc.insert(i64::from(aid));
                } else if self
                    .global_marks
                    .bitmap(GlobalMarkKind::ReadAll)
                    .contains(aid)
                {
                    clears[GlobalMarkKind::ReadAll as usize]
                        .push(aid);
                }
            }
            for aid in untick_aids {
                if crossposted.contains(&i64::from(aid)) {
                    cross_recalc.insert(i64::from(aid));
                } else if self
                    .global_marks
                    .bitmap(GlobalMarkKind::TickedAny)
                    .contains(aid)
                {
                    clears[GlobalMarkKind::TickedAny as usize]
                        .push(aid);
                }
            }
            for aid in undorm_aids {
                if crossposted.contains(&i64::from(aid)) {
                    cross_recalc.insert(i64::from(aid));
                } else if self
                    .global_marks
                    .bitmap(GlobalMarkKind::DormantAny)
                    .contains(aid)
                {
                    clears[GlobalMarkKind::DormantAny as usize]
                        .push(aid);
                }
            }

            if !cross_recalc.is_empty() {
                let group_marks = load_all_agg_group_marks(&tx)?;
                let mut sorted: Vec<i64> =
                    cross_recalc.into_iter().collect();
                sorted.sort_unstable();
                for aid in sorted {
                    let Ok(aid_u32) = u32::try_from(aid) else {
                        continue;
                    };
                    let (r, t, d, p) = compute_aid_global_state(
                        &tx,
                        aid,
                        &group_marks,
                    )?;
                    let desired = [r, t, d, p];
                    for kind in GlobalMarkKind::ALL {
                        let idx = kind as usize;
                        let cur = self
                            .global_marks
                            .bitmap(kind)
                            .contains(aid_u32);
                        if desired[idx] != cur {
                            if desired[idx] {
                                sets[idx].push(aid_u32);
                            } else {
                                clears[idx].push(aid_u32);
                            }
                        }
                    }
                }
            }

            persist_bulk_global_marks_in_tx(
                &tx,
                &self.global_marks,
                sets,
                clears,
            )?
        } else {
            BulkGlobalUpdate::Journal(Vec::new())
        };

        tx.commit()?;
        match pending {
            BulkGlobalUpdate::Journal(j) => {
                self.apply_pending_global_marks(j);
            }
            BulkGlobalUpdate::Snapshot(gm) => {
                self.global_marks = gm;
                self.journal_bytes = 0;
            }
        }
        Ok(MarkUpdateResult {
            group_id: group.get(),
            version: read_ver + 1,
            unread: total_count,
            affected_nums,
            xref: Vec::new(),
        })
    }

    pub(super) fn rotate_group_epoch(
        &mut self,
        group: GroupId,
        new_epoch: Epoch,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let old_epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let mut affected = HashSet::new();
        {
            let mut stmt = tx.prepare(concat!(
                "SELECT aid FROM group_article ",
                "WHERE grp = ?1 AND epoch IN (?2, ?3)"
            ))?;
            let rows = stmt.query_map(
                (group.get(), old_epoch, new_epoch.get()),
                |r| r.get::<_, i64>(0),
            )?;
            for r in rows {
                affected.insert(r?);
            }
        }

        // Clear old-epoch active mark bitmaps and server/overview
        // watermarks so numbering resets never leak stale state into
        // the new epoch.
        if new_epoch.get() != old_epoch {
            tx.execute(
                concat!(
                    "UPDATE group_info SET epoch = ?1, ",
                    "active_low = NULL, active_high = NULL, ",
                    "active_count = NULL, ov_low = NULL, ",
                    "ov_high = 0, highest_modseq = NULL ",
                    "WHERE id = ?2"
                ),
                (new_epoch.get(), group.get()),
            )?;
            tx.execute(
                concat!(
                    "DELETE FROM mark ",
                    "WHERE grp = ?1 AND kind < 100 ",
                    "AND epoch != ?2"
                ),
                (group.get(), new_epoch.get()),
            )?;
            tx.execute(
                concat!(
                    "DELETE FROM sync_range ",
                    "WHERE grp = ?1 AND epoch != ?2"
                ),
                (group.get(), new_epoch.get()),
            )?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            enqueue_group_reindex_in_tx(
                &tx,
                &affected,
                &mut next_iq,
            )?;
            self.next_index_seq = next_iq;
        } else {
            tx.execute(
                "UPDATE group_info SET epoch = ?1 WHERE id = ?2",
                (new_epoch.get(), group.get()),
            )?;
        }

        let (_, _, read_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Read,
        )?;
        let unread = compute_group_unread(
            &tx,
            group.get(),
            new_epoch.get(),
            &read_bm,
        )?;
        tx.execute(
            "UPDATE group_info SET unread = ?1 WHERE id = ?2",
            (unread, group.get()),
        )?;

        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(())
    }

    pub(super) fn remap_group_epoch(
        &mut self,
        group: GroupId,
        new_epoch: Epoch,
        num_mids: &[(u32, String)],
    ) -> Result<EpochRemapResult, StoreError> {
        let tx = self.conn.transaction()?;
        let old_epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;
        if new_epoch.get() == old_epoch {
            return Err(StoreError::InvalidInput(
                "new_epoch must differ from current group epoch"
                    .to_owned(),
            ));
        }

        // 1. Load old_num -> aid from old_epoch group_articles.
        let mut old_num_to_aid: HashMap<u32, i64> = HashMap::new();
        let mut affected: HashSet<i64> = HashSet::new();
        {
            let mut stmt = tx.prepare(concat!(
                "SELECT artnum, aid FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2"
            ))?;
            let rows = stmt
                .query_map((group.get(), old_epoch), |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })?;
            for row in rows {
                let (num, aid) = row?;
                if let Ok(n32) = u32::try_from(num) {
                    old_num_to_aid.insert(n32, aid);
                }
                affected.insert(aid);
            }
        }

        // 2. Match new_epoch (num, mid) against existing messages.
        let mut aid_to_new_num: HashMap<i64, u32> = HashMap::new();
        let mut remapped_articles = 0usize;
        {
            let mut sel_msg = tx.prepare_cached(concat!(
                "SELECT id FROM article ",
                "WHERE mid_h = ?1 AND mid = ?2 AND state > 0"
            ))?;
            let mut ins_mem = tx.prepare_cached(concat!(
                "INSERT OR IGNORE INTO group_article(",
                "grp, epoch, artnum, aid, sflags",
                ") VALUES (?1, ?2, ?3, ?4, 0)"
            ))?;
            for (new_num, raw_mid) in num_mids {
                let norm = normalize_mid(raw_mid);
                if norm.is_empty() {
                    continue;
                }
                let mh = mid_hash(norm);
                if let Some(aid) = sel_msg
                    .query_row((mh, norm), |r| r.get::<_, i64>(0))
                    .optional()?
                {
                    let inserted = ins_mem.execute((
                        group.get(),
                        new_epoch.get(),
                        i64::from(*new_num),
                        aid,
                    ))?;
                    if inserted > 0 {
                        remapped_articles += 1;
                    }
                    aid_to_new_num.insert(aid, *new_num);
                    affected.insert(aid);
                }
            }
        }

        // 3. Archive old mark bitmaps at kind = 100 + old_kind and
        //    translate active marks via old_num -> aid -> new_num.
        let mut marks_migrated = 0usize;
        let mut marks_dropped = 0usize;
        let mut new_read_bm = RoaringBitmap::new();

        for kind in ArticleMark::ALL {
            let (bm_epoch, old_ver, old_bm) =
                load_group_mark_bitmap(&tx, group.get(), kind)?;
            if !old_bm.is_empty() {
                let archive_kind = 100 + kind as i64;
                let blob = serialize_bitmap(&old_bm)?;
                tx.execute(
                    concat!(
                        "INSERT INTO mark(",
                        "grp, kind, epoch, bitmap, version",
                        ") VALUES (?1, ?2, ?3, ?4, ?5) ",
                        "ON CONFLICT(grp, kind) DO UPDATE SET ",
                        "epoch = excluded.epoch, ",
                        "bitmap = excluded.bitmap, ",
                        "version = excluded.version"
                    ),
                    (
                        group.get(),
                        archive_kind,
                        bm_epoch,
                        blob,
                        old_ver,
                    ),
                )?;
            }

            let mut migrated_bm = RoaringBitmap::new();
            for old_num in old_bm.iter() {
                if let Some(&aid) = old_num_to_aid.get(&old_num)
                    && let Some(&new_num) = aid_to_new_num.get(&aid)
                {
                    migrated_bm.insert(new_num);
                    marks_migrated += 1;
                } else {
                    marks_dropped += 1;
                }
            }
            if kind == ArticleMark::Read {
                new_read_bm = migrated_bm.clone();
            }
            write_group_mark_bitmap(
                &tx,
                group.get(),
                kind,
                new_epoch.get(),
                old_ver + 1,
                &migrated_bm,
            )?;
        }

        // 4. Reset OvSynced and ServerGone for the new epoch.
        for reset_kind in SyncRange::ALL {
            let (_, ver, _) =
                load_sync_range_bitmap(&tx, group.get(), reset_kind)?;
            write_sync_range_bitmap(
                &tx,
                group.get(),
                reset_kind,
                new_epoch.get(),
                ver + 1,
                &RoaringBitmap::new(),
            )?;
        }

        // 5. Advance group.epoch, reset server/overview watermarks,
        //    recompute unread, enqueue group re-index for changed
        //    group_articles, and update global_marks atomically.
        let unread = compute_group_unread(
            &tx,
            group.get(),
            new_epoch.get(),
            &new_read_bm,
        )?;
        tx.execute(
            concat!(
                "UPDATE group_info SET epoch = ?1, ",
                "active_low = NULL, active_high = NULL, ",
                "active_count = NULL, ",
                "ov_low = NULL, ov_high = 0, highest_modseq = NULL, ",
                "unread = ?2 WHERE id = ?3"
            ),
            (new_epoch.get(), unread, group.get()),
        )?;

        let old_aids: HashSet<i64> =
            old_num_to_aid.values().copied().collect();
        let mut reindex_aids = HashSet::new();
        for &aid in &old_aids {
            if !aid_to_new_num.contains_key(&aid) {
                reindex_aids.insert(aid);
            }
        }
        for &aid in aid_to_new_num.keys() {
            if !old_aids.contains(&aid) {
                reindex_aids.insert(aid);
            }
        }
        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;
        enqueue_group_reindex_in_tx(
            &tx,
            &reindex_aids,
            &mut next_iq,
        )?;

        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.next_index_seq = next_iq;
        self.apply_pending_global_marks(pending);

        Ok(EpochRemapResult {
            old_epoch,
            new_epoch: new_epoch.get(),
            remapped_articles,
            marks_migrated,
            marks_dropped,
        })
    }

    pub(super) fn update_group_watermarks(
        &mut self,
        group: GroupId,
        active_low: Option<i64>,
        active_high: Option<i64>,
        active_count: Option<i64>,
        ov_low: Option<i64>,
        ov_high: Option<i64>,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            concat!(
                "UPDATE group_info SET ",
                "active_low = COALESCE(?1, active_low), ",
                "active_high = COALESCE(?2, active_high), ",
                "active_count = COALESCE(?3, active_count), ",
                "ov_low = COALESCE(?4, ov_low), ",
                "ov_high = COALESCE(?5, ov_high) ",
                "WHERE id = ?6"
            ),
            (
                active_low,
                active_high,
                active_count,
                ov_low,
                ov_high,
                group.get(),
            ),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn mark_group_ranges(
        &mut self,
        group: GroupId,
        kind: SyncRange,
        ranges: &[(u32, u32)],
    ) -> Result<(), StoreError> {
        if ranges.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        let epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;
        let (_, mut ver, mut bm) =
            load_sync_range_bitmap(&tx, group.get(), kind)?;
        for &(lo, hi) in ranges {
            if lo <= hi {
                bm.insert_range(lo..=hi);
            }
        }
        ver += 1;
        write_sync_range_bitmap(
            &tx,
            group.get(),
            kind,
            epoch,
            ver,
            &bm,
        )?;
        tx.commit()?;
        Ok(())
    }
}
