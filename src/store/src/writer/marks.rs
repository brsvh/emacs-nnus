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

//! Group mark application, batch transitions, article selection,
//! seen-set merges, and persistence flags.

use std::collections::{HashMap, HashSet};

use nnus_core::{Aid, GroupId};
use roaring::RoaringBitmap;
use rusqlite::{OptionalExtension, Transaction};

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::marks_global::{
    BulkGlobalUpdate, apply_marks_in_tx, insert_runs,
    persist_bitmap_global_marks_in_tx, recalc_global_marks_in_tx,
    remove_runs, write_group_mark_bitmap,
};
use super::oplog::enqueue_flag_oplog_in_tx;
use super::types::{
    MarkBatchResult, MarkUpdateResult, SelectArticleResult,
};
use crate::StoreError;
use crate::marks::{
    ArticleMark, GlobalMarkKind, GlobalMarks, MarkAction, MarkOp,
};
use crate::oplog::{
    OplogOp, mark_to_oplog_flag, server_is_oplog_writable,
};
use crate::recovery::{
    load_all_agg_group_marks, load_group_mark_bitmap,
};
use crate::state::{ArticleState, MarksPropagation};

impl StoreWriter {
    /// Apply a mark operation (`read`/`unread`/`tick`/...) to `nums`
    /// inside `group_info`, updating `mark`, `group_info.unread`, and
    /// `global_marks` atomically.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `group_info` does not exist or write
    /// fails.
    pub fn apply_marks(
        &self,
        group: GroupId,
        nums: Vec<u32>,
        op: MarkOp,
    ) -> Result<MarkUpdateResult, StoreError> {
        self.call(|reply| WriteCmd::ApplyMarks {
            group,
            nums,
            op,
            reply,
        })
    }

    /// Apply a high-level [`MarkAction`] atomically across `aids` in
    /// `group`'s active epoch, propagating `Read`/`Unread` across
    /// sibling NNTP groups via Xref and updating `global_marks` in a
    /// single SQLite transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` does not exist or
    /// [`StoreError`] on SQLite write failure.
    pub fn apply_mark_batch(
        &self,
        group: GroupId,
        aids: Vec<u32>,
        action: MarkAction,
    ) -> Result<MarkBatchResult, StoreError> {
        self.call(|reply| WriteCmd::ApplyMarkBatch {
            group,
            aids,
            action,
            reply,
        })
    }

    /// Record selecting `aid` for reading in `group`.
    ///
    /// Always marks `ArticleMark::Seen`.  When the article does not
    /// carry a protected primary mark (`Ticked`, `Dormant`,
    /// `Expirable`, or `Killed`), also marks `ArticleMark::Read`,
    /// propagates `Read` to NNTP Xref sibling groups, and updates
    /// `global_marks[ReadAll]` in one SQLite transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` does not exist or
    /// [`StoreError`] on SQLite write failure.
    pub fn mark_article_selected(
        &self,
        group: GroupId,
        aid: u32,
    ) -> Result<SelectArticleResult, StoreError> {
        self.call(|reply| WriteCmd::MarkArticleSelected {
            group,
            aid,
            reply,
        })
    }

    /// Union `seen` article numbers into `mark[ArticleMark::Seen]`
    /// for `group`'s active epoch and return the count of newly
    /// added seen entries.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` does not exist,
    /// or [`StoreError`] if SQLite write fails.
    pub fn merge_seen_bitmap(
        &self,
        group: GroupId,
        seen: RoaringBitmap,
    ) -> Result<u64, StoreError> {
        self.call(|reply| WriteCmd::MergeSeenBitmap {
            group,
            seen,
            reply,
        })
    }

    /// Mark or unmark `aids` as persistent
    /// (`ArticleState::Persistent`) and update
    /// `global_marks[Persistent]`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn set_persistent(
        &self,
        aids: Vec<Aid>,
        persistent: bool,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::SetPersistent {
            aids,
            persistent,
            reply,
        })
    }
}

impl WriterEngine {
    pub(super) fn apply_marks(
        &mut self,
        group: GroupId,
        nums: &[u32],
        op: MarkOp,
    ) -> Result<MarkUpdateResult, StoreError> {
        let tx = self.conn.transaction()?;
        let (res, affected_aids) =
            apply_marks_in_tx(&tx, group, nums, op)?;
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected_aids,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(res)
    }

    pub(super) fn apply_mark_batch(
        &mut self,
        group: GroupId,
        aids: &[u32],
        action: MarkAction,
    ) -> Result<MarkBatchResult, StoreError> {
        let tx = self.conn.transaction()?;
        let (
            server_id,
            server_kind,
            server_cfg,
            epoch,
            old_unread,
            highest_modseq,
        ): (i64, String, String, i64, i64, Option<i64>) = tx
            .query_row(
                concat!(
                    "SELECT g.server, s.kind, s.config, g.epoch, ",
                    "g.unread, g.highest_modseq ",
                    "FROM group_info g JOIN server s ",
                    "ON s.id = g.server WHERE g.id = ?1"
                ),
                [group.get()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        if aids.is_empty() {
            return Ok(empty_mark_batch(group, old_unread));
        }

        let (set_kinds, clear_kinds) = action.transitions();
        let read_effect = action.read_effect();
        let propagates_read =
            MarksPropagation::for_server_kind(&server_kind)
                .propagates_read_across_groups();
        let needs_all_memberships = action.affects_global_marks()
            || (propagates_read && read_effect.is_some());

        let loaded = load_batch_memberships(
            &tx,
            group,
            server_id,
            epoch,
            aids,
            needs_all_memberships,
            propagates_read && read_effect.is_some(),
        )?;
        if loaded.primary_aid_to_num.is_empty() {
            return Ok(empty_mark_batch(group, old_unread));
        }

        let (affected_aids, primary_nums) =
            collect_primary_targets(aids, &loaded.primary_aid_to_num);
        let track_oplog =
            server_is_oplog_writable(&server_kind, &server_cfg);
        let (new_unread, last_ver, oplog_deltas) =
            apply_primary_mark_transitions(
                &tx,
                group,
                epoch,
                old_unread,
                &primary_nums,
                set_kinds,
                clear_kinds,
                track_oplog,
            )?;
        for (op, flag_ch, nums) in oplog_deltas {
            let mut buf = [0u8; 4];
            let flag_str = flag_ch.encode_utf8(&mut buf);
            enqueue_flag_oplog_in_tx(
                &tx,
                group,
                epoch,
                highest_modseq,
                &server_kind,
                &server_cfg,
                op,
                flag_str,
                &nums,
            )?;
        }
        let (xref, xref_aids) = match read_effect {
            Some(set_read) if propagates_read => {
                propagate_batch_xref_read(
                    &tx,
                    set_read,
                    &loaded.primary_aid_to_num,
                    loaded.sib_groups,
                )?
            }
            _ => (Vec::new(), Vec::new()),
        };

        let pending = if action.affects_global_marks() {
            recompute_batch_global_marks(
                &tx,
                &self.global_marks,
                &loaded.primary_aid_to_num,
                &loaded.memberships_by_aid,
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

        Ok(MarkBatchResult {
            group_id: group.get(),
            unread: new_unread,
            version: last_ver,
            affected_aids,
            xref,
            xref_aids,
        })
    }

    pub(super) fn mark_article_selected(
        &mut self,
        group: GroupId,
        aid: u32,
    ) -> Result<SelectArticleResult, StoreError> {
        let tx = self.conn.transaction()?;
        let (
            server_id,
            server_kind,
            server_cfg,
            epoch,
            old_unread,
            highest_modseq,
        ): (i64, String, String, i64, i64, Option<i64>) = tx
            .query_row(
                concat!(
                    "SELECT g.server, s.kind, s.config, g.epoch, ",
                    "g.unread, g.highest_modseq ",
                    "FROM group_info g JOIN server s ",
                    "ON s.id = g.server WHERE g.id = ?1"
                ),
                [group.get()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let artnum_opt: Option<i64> = tx
            .query_row(
                concat!(
                    "SELECT artnum FROM group_article ",
                    "WHERE grp = ?1 AND epoch = ?2 AND aid = ?3"
                ),
                (group.get(), epoch, i64::from(aid)),
                |r| r.get(0),
            )
            .optional()?;
        let Some(num_u32) =
            artnum_opt.and_then(|n| u32::try_from(n).ok())
        else {
            return Ok(SelectArticleResult {
                group_id: group.get(),
                unread: old_unread,
                marked_read: false,
                unread_changed: false,
                xref: Vec::new(),
                xref_aids: Vec::new(),
            });
        };

        // Always record `Seen` when an article is displayed.
        let (_, mut seen_ver, mut seen_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Seen,
        )?;
        if seen_bm.insert(num_u32) {
            seen_ver += 1;
            write_group_mark_bitmap(
                &tx,
                group.get(),
                ArticleMark::Seen,
                epoch,
                seen_ver,
                &seen_bm,
            )?;
        }

        // Preserve protected primary marks (ticked, dormant,
        // expirable, killed) matching classic newsreader selection.
        let mut protected = false;
        for kind in [
            ArticleMark::Ticked,
            ArticleMark::Dormant,
            ArticleMark::Expirable,
            ArticleMark::Killed,
        ] {
            let (_, _, bm) =
                load_group_mark_bitmap(&tx, group.get(), kind)?;
            if bm.contains(num_u32) {
                protected = true;
                break;
            }
        }
        if protected {
            tx.commit()?;
            return Ok(SelectArticleResult {
                group_id: group.get(),
                unread: old_unread,
                marked_read: false,
                unread_changed: false,
                xref: Vec::new(),
                xref_aids: Vec::new(),
            });
        }

        let (_, mut read_ver, mut read_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Read,
        )?;
        let newly_read = read_bm.insert(num_u32);
        let new_unread = if newly_read {
            read_ver += 1;
            write_group_mark_bitmap(
                &tx,
                group.get(),
                ArticleMark::Read,
                epoch,
                read_ver,
                &read_bm,
            )?;
            let nu = old_unread.saturating_sub(1);
            tx.execute(
                "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                (nu, group.get()),
            )?;
            enqueue_flag_oplog_in_tx(
                &tx,
                group,
                epoch,
                highest_modseq,
                &server_kind,
                &server_cfg,
                OplogOp::AddFlags,
                "S",
                &[num_u32],
            )?;
            nu
        } else {
            old_unread
        };

        // Collect all active memberships of `aid` for NNTP Xref
        // propagation and `global_marks[ReadAll]` recomputation.
        let mut memberships: Vec<(i64, u32)> = Vec::new();
        let mut sibs: Vec<(i64, i64, i64, u32)> = Vec::new();
        {
            let mut stmt = tx.prepare_cached(concat!(
                "SELECT m.grp, f.epoch, m.artnum, f.server, ",
                "f.unread FROM group_article m ",
                "JOIN group_info f ",
                "ON f.id = m.grp AND f.epoch = m.epoch ",
                "WHERE m.aid = ?1 ORDER BY m.grp ASC"
            ))?;
            let rows = stmt.query_map([i64::from(aid)], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?;
            for row in rows {
                let (grp_i, ep_i, num_i, srv_i, unr_i) = row?;
                let Ok(sn) = u32::try_from(num_i) else {
                    continue;
                };
                memberships.push((grp_i, sn));
                if grp_i != group.get()
                    && MarksPropagation::for_server_kind(&server_kind)
                        .propagates_read_across_groups()
                    && srv_i == server_id
                {
                    sibs.push((grp_i, ep_i, unr_i, sn));
                }
            }
        }

        let mut xref: Vec<(i64, i64)> = Vec::new();
        let mut xref_aids: Vec<(i64, Vec<u32>)> = Vec::new();
        for (sgrp, sepoch, sold_unread, sn) in sibs {
            let (_, mut sver, mut sbm) =
                load_group_mark_bitmap(&tx, sgrp, ArticleMark::Read)?;
            let mut snew_unread = sold_unread;
            if sbm.insert(sn) {
                sver += 1;
                snew_unread = sold_unread.saturating_sub(1);
                write_group_mark_bitmap(
                    &tx,
                    sgrp,
                    ArticleMark::Read,
                    sepoch,
                    sver,
                    &sbm,
                )?;
                tx.execute(
                    "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                    (snew_unread, sgrp),
                )?;
            }
            xref.push((sgrp, snew_unread));
            xref_aids.push((sgrp, vec![aid]));
        }

        let mut all_read = !memberships.is_empty();
        for &(grp_i, sn) in &memberships {
            let (_, _, bm) = load_group_mark_bitmap(
                &tx,
                grp_i,
                ArticleMark::Read,
            )?;
            if !bm.contains(sn) {
                all_read = false;
                break;
            }
        }
        let mut set_bms: [RoaringBitmap; 4] = Default::default();
        let mut clear_bms: [RoaringBitmap; 4] = Default::default();
        let cur_all = self
            .global_marks
            .bitmap(GlobalMarkKind::ReadAll)
            .contains(aid);
        let pending = if all_read != cur_all {
            if all_read {
                set_bms[GlobalMarkKind::ReadAll as usize].insert(aid);
            } else {
                clear_bms[GlobalMarkKind::ReadAll as usize]
                    .insert(aid);
            }
            persist_bitmap_global_marks_in_tx(
                &tx,
                &self.global_marks,
                set_bms,
                clear_bms,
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

        let unread_changed =
            new_unread != old_unread || !xref.is_empty();
        Ok(SelectArticleResult {
            group_id: group.get(),
            unread: new_unread,
            marked_read: true,
            unread_changed,
            xref,
            xref_aids,
        })
    }

    pub(super) fn merge_seen_bitmap(
        &mut self,
        group: GroupId,
        seen: &RoaringBitmap,
    ) -> Result<u64, StoreError> {
        if seen.is_empty() {
            return Ok(0);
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
        let (_, version, mut bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Seen,
        )?;
        let before = bm.len();
        bm |= seen;
        let added = bm.len().saturating_sub(before);
        if added > 0 {
            write_group_mark_bitmap(
                &tx,
                group.get(),
                ArticleMark::Seen,
                epoch,
                version + 1,
                &bm,
            )?;
            tx.commit()?;
        }
        Ok(added)
    }

    pub(super) fn set_persistent(
        &mut self,
        aids: &[Aid],
        persistent: bool,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let mut affected = HashSet::new();
        let persist_st = ArticleState::Persistent.as_i64();
        let fetched_st = ArticleState::Fetched.as_i64();
        let overview_st = ArticleState::Overview.as_i64();
        {
            if persistent {
                let mut stmt = tx.prepare_cached(
                    "UPDATE article SET state = ?1 WHERE id = ?2",
                )?;
                for &aid in aids {
                    if stmt.execute((persist_st, aid.get()))? > 0 {
                        affected.insert(aid.get());
                    }
                }
            } else {
                let mut stmt = tx.prepare_cached(concat!(
                    "UPDATE article SET ",
                    "state = CASE WHEN loc IS NOT NULL ",
                    "THEN ?1 ELSE ?2 END ",
                    "WHERE id = ?3 AND state = ?4"
                ))?;
                for &aid in aids {
                    if stmt.execute((
                        fetched_st,
                        overview_st,
                        aid.get(),
                        persist_st,
                    ))? > 0
                    {
                        affected.insert(aid.get());
                    }
                }
            }
        }
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(())
    }
}

struct SiblingXrefGroup {
    epoch: i64,
    old_unread: i64,
    pairs: Vec<(u32, u32)>,
}

struct BatchMemberships {
    primary_aid_to_num: HashMap<u32, u32>,
    memberships_by_aid: HashMap<u32, Vec<(i64, u32)>>,
    sib_groups: HashMap<i64, SiblingXrefGroup>,
}

fn empty_mark_batch(group: GroupId, unread: i64) -> MarkBatchResult {
    MarkBatchResult {
        group_id: group.get(),
        unread,
        version: 0,
        affected_aids: Vec::new(),
        xref: Vec::new(),
        xref_aids: Vec::new(),
    }
}

fn load_batch_memberships(
    tx: &Transaction<'_>,
    group: GroupId,
    server_id: i64,
    epoch: i64,
    aids: &[u32],
    needs_all_memberships: bool,
    collect_xref: bool,
) -> Result<BatchMemberships, StoreError> {
    let mut unique_sorted: Vec<u32> = aids.to_vec();
    unique_sorted.sort_unstable();
    unique_sorted.dedup();

    let mut primary_aid_to_num =
        HashMap::with_capacity(unique_sorted.len());
    let mut memberships_by_aid: HashMap<u32, Vec<(i64, u32)>> =
        if needs_all_memberships {
            HashMap::with_capacity(unique_sorted.len())
        } else {
            HashMap::new()
        };
    let mut sib_groups: HashMap<i64, SiblingXrefGroup> =
        HashMap::new();

    const CHUNK_SIZE: usize = 500;
    for chunk in unique_sorted.chunks(CHUNK_SIZE) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        if needs_all_memberships {
            let sql = format!(
                concat!(
                    "SELECT m.aid, m.grp, f.epoch, m.artnum, ",
                    "f.server, f.unread ",
                    "FROM group_article m ",
                    "JOIN group_info f ",
                    "ON f.id = m.grp AND f.epoch = m.epoch ",
                    "WHERE m.aid IN ({})"
                ),
                placeholders
            );
            let mut stmt = tx.prepare(&sql)?;
            let params: Vec<rusqlite::types::Value> = chunk
                .iter()
                .map(|&a| {
                    rusqlite::types::Value::Integer(i64::from(a))
                })
                .collect();
            let rows = stmt.query_map(
                rusqlite::params_from_iter(params),
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                },
            )?;
            for row in rows {
                let (aid_i, grp_i, ep_i, num_i, srv_i, unr_i) = row?;
                let (Ok(aid_u32), Ok(num_u32)) =
                    (u32::try_from(aid_i), u32::try_from(num_i))
                else {
                    continue;
                };
                memberships_by_aid
                    .entry(aid_u32)
                    .or_default()
                    .push((grp_i, num_u32));
                if grp_i == group.get() && ep_i == epoch {
                    primary_aid_to_num.insert(aid_u32, num_u32);
                } else if collect_xref && srv_i == server_id {
                    sib_groups
                        .entry(grp_i)
                        .or_insert_with(|| SiblingXrefGroup {
                            epoch: ep_i,
                            old_unread: unr_i,
                            pairs: Vec::new(),
                        })
                        .pairs
                        .push((num_u32, aid_u32));
                }
            }
        } else {
            let sql = format!(
                concat!(
                    "SELECT aid, artnum FROM group_article ",
                    "WHERE grp = ?1 AND epoch = ?2 ",
                    "AND aid IN ({})"
                ),
                placeholders
            );
            let mut stmt = tx.prepare(&sql)?;
            let mut params = Vec::with_capacity(chunk.len() + 2);
            params.push(rusqlite::types::Value::Integer(group.get()));
            params.push(rusqlite::types::Value::Integer(epoch));
            for &a in chunk {
                params.push(rusqlite::types::Value::Integer(
                    i64::from(a),
                ));
            }
            let rows = stmt.query_map(
                rusqlite::params_from_iter(params),
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )?;
            for row in rows {
                let (aid_i, num_i) = row?;
                if let (Ok(aid_u32), Ok(num_u32)) =
                    (u32::try_from(aid_i), u32::try_from(num_i))
                {
                    primary_aid_to_num.insert(aid_u32, num_u32);
                }
            }
        }
    }

    Ok(BatchMemberships {
        primary_aid_to_num,
        memberships_by_aid,
        sib_groups,
    })
}

fn collect_primary_targets(
    aids: &[u32],
    primary_aid_to_num: &HashMap<u32, u32>,
) -> (Vec<u32>, Vec<u32>) {
    let mut seen = HashSet::with_capacity(primary_aid_to_num.len());
    let mut affected_aids =
        Vec::with_capacity(primary_aid_to_num.len());
    let mut primary_nums =
        Vec::with_capacity(primary_aid_to_num.len());
    for &aid in aids {
        if seen.insert(aid)
            && let Some(&num) = primary_aid_to_num.get(&aid)
        {
            affected_aids.push(aid);
            primary_nums.push(num);
        }
    }
    primary_nums.sort_unstable();
    primary_nums.dedup();
    (affected_aids, primary_nums)
}

type PrimaryMarkDelta = (OplogOp, char, Vec<u32>);

#[allow(clippy::too_many_arguments)]
fn apply_primary_mark_transitions(
    tx: &Transaction<'_>,
    group: GroupId,
    epoch: i64,
    old_unread: i64,
    primary_nums: &[u32],
    set_kinds: &[ArticleMark],
    clear_kinds: &[ArticleMark],
    track_oplog: bool,
) -> Result<(i64, i64, Vec<PrimaryMarkDelta>), StoreError> {
    let mut last_ver = 0i64;
    let mut new_unread = old_unread;
    let mut deltas: Vec<PrimaryMarkDelta> = Vec::new();
    for &kind in set_kinds {
        let (_, mut ver, mut bm) =
            load_group_mark_bitmap(tx, group.get(), kind)?;
        let flag_ch = if track_oplog {
            mark_to_oplog_flag(kind)
        } else {
            None
        };
        if kind == ArticleMark::Read {
            let mut newly_read = 0i64;
            let mut changed = if flag_ch.is_some() {
                Vec::with_capacity(primary_nums.len())
            } else {
                Vec::new()
            };
            for &n in primary_nums {
                if bm.insert(n) {
                    newly_read += 1;
                    if flag_ch.is_some() {
                        changed.push(n);
                    }
                }
            }
            new_unread = old_unread.saturating_sub(newly_read);
            if newly_read > 0 {
                ver += 1;
                write_group_mark_bitmap(
                    tx,
                    group.get(),
                    kind,
                    epoch,
                    ver,
                    &bm,
                )?;
            }
            if let Some(ch) = flag_ch
                && !changed.is_empty()
            {
                deltas.push((OplogOp::AddFlags, ch, changed));
            }
        } else if let Some(ch) = flag_ch {
            let mut changed = Vec::new();
            for &n in primary_nums {
                if bm.insert(n) {
                    changed.push(n);
                }
            }
            if !changed.is_empty() {
                ver += 1;
                write_group_mark_bitmap(
                    tx,
                    group.get(),
                    kind,
                    epoch,
                    ver,
                    &bm,
                )?;
                deltas.push((OplogOp::AddFlags, ch, changed));
            }
        } else {
            let before = bm.len();
            insert_runs(&mut bm, primary_nums);
            if bm.len() != before {
                ver += 1;
                write_group_mark_bitmap(
                    tx,
                    group.get(),
                    kind,
                    epoch,
                    ver,
                    &bm,
                )?;
            }
        }
        last_ver = last_ver.max(ver);
    }
    for &kind in clear_kinds {
        let (_, mut ver, mut bm) =
            load_group_mark_bitmap(tx, group.get(), kind)?;
        if bm.is_empty() {
            continue;
        }
        let flag_ch = if track_oplog {
            mark_to_oplog_flag(kind)
        } else {
            None
        };
        if kind == ArticleMark::Read {
            let mut newly_unread = 0i64;
            let mut changed = if flag_ch.is_some() {
                Vec::with_capacity(primary_nums.len())
            } else {
                Vec::new()
            };
            for &n in primary_nums {
                if bm.remove(n) {
                    newly_unread += 1;
                    if flag_ch.is_some() {
                        changed.push(n);
                    }
                }
            }
            new_unread = old_unread.saturating_add(newly_unread);
            if newly_unread > 0 {
                ver += 1;
                write_group_mark_bitmap(
                    tx,
                    group.get(),
                    kind,
                    epoch,
                    ver,
                    &bm,
                )?;
            }
            if let Some(ch) = flag_ch
                && !changed.is_empty()
            {
                deltas.push((OplogOp::RemoveFlags, ch, changed));
            }
        } else if let Some(ch) = flag_ch {
            let mut changed = Vec::new();
            for &n in primary_nums {
                if bm.remove(n) {
                    changed.push(n);
                }
            }
            if !changed.is_empty() {
                ver += 1;
                write_group_mark_bitmap(
                    tx,
                    group.get(),
                    kind,
                    epoch,
                    ver,
                    &bm,
                )?;
                deltas.push((OplogOp::RemoveFlags, ch, changed));
            }
        } else {
            let before = bm.len();
            remove_runs(&mut bm, primary_nums);
            if bm.len() != before {
                ver += 1;
                write_group_mark_bitmap(
                    tx,
                    group.get(),
                    kind,
                    epoch,
                    ver,
                    &bm,
                )?;
            }
        }
        last_ver = last_ver.max(ver);
    }
    if new_unread != old_unread {
        tx.execute(
            "UPDATE group_info SET unread = ?1 WHERE id = ?2",
            (new_unread, group.get()),
        )?;
    }
    Ok((new_unread, last_ver, deltas))
}

type BatchXrefOut = (Vec<(i64, i64)>, Vec<(i64, Vec<u32>)>);

fn propagate_batch_xref_read(
    tx: &Transaction<'_>,
    set_read: bool,
    primary_aid_to_num: &HashMap<u32, u32>,
    mut sib_groups: HashMap<i64, SiblingXrefGroup>,
) -> Result<BatchXrefOut, StoreError> {
    let mut xref = Vec::new();
    let mut xref_aids = Vec::new();
    let mut sib_ids: Vec<i64> = sib_groups.keys().copied().collect();
    sib_ids.sort_unstable();
    for sgrp in sib_ids {
        let Some(SiblingXrefGroup {
            epoch: sepoch,
            old_unread: sold_unread,
            pairs,
        }) = sib_groups.remove(&sgrp)
        else {
            continue;
        };
        let mut snums = Vec::new();
        let mut saids = Vec::new();
        for (sn, sa) in pairs {
            if primary_aid_to_num.contains_key(&sa) {
                snums.push(sn);
                saids.push(sa);
            }
        }
        if snums.is_empty() {
            continue;
        }
        snums.sort_unstable();
        snums.dedup();
        saids.sort_unstable();
        saids.dedup();
        let (_, mut sver, mut sbm) =
            load_group_mark_bitmap(tx, sgrp, ArticleMark::Read)?;
        let mut delta = 0i64;
        for &sn in &snums {
            if set_read {
                if sbm.insert(sn) {
                    delta -= 1;
                }
            } else if sbm.remove(sn) {
                delta += 1;
            }
        }
        let snew_unread = sold_unread.saturating_add(delta);
        if delta != 0 {
            sver += 1;
            write_group_mark_bitmap(
                tx,
                sgrp,
                ArticleMark::Read,
                sepoch,
                sver,
                &sbm,
            )?;
            tx.execute(
                "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                (snew_unread, sgrp),
            )?;
        }
        xref.push((sgrp, snew_unread));
        xref_aids.push((sgrp, saids));
    }
    Ok((xref, xref_aids))
}

fn recompute_batch_global_marks(
    tx: &Transaction<'_>,
    current: &GlobalMarks,
    primary_aid_to_num: &HashMap<u32, u32>,
    memberships_by_aid: &HashMap<u32, Vec<(i64, u32)>>,
) -> Result<BulkGlobalUpdate, StoreError> {
    let group_marks = load_all_agg_group_marks(tx)?;
    let mut set_bms: [RoaringBitmap; 4] = Default::default();
    let mut clear_bms: [RoaringBitmap; 4] = Default::default();

    let mut sorted_aids: Vec<u32> =
        primary_aid_to_num.keys().copied().collect();
    sorted_aids.sort_unstable();

    for aid_u32 in sorted_aids {
        let Some(mems) = memberships_by_aid.get(&aid_u32) else {
            continue;
        };
        let mut all_read = true;
        let mut ticked_any = false;
        let mut dormant_any = false;
        for &(grp_i, num_u32) in mems {
            if all_read
                && !group_marks
                    .get(&(grp_i, ArticleMark::Read))
                    .is_some_and(|bm| bm.contains(num_u32))
            {
                all_read = false;
            }
            if !ticked_any
                && group_marks
                    .get(&(grp_i, ArticleMark::Ticked))
                    .is_some_and(|bm| bm.contains(num_u32))
            {
                ticked_any = true;
            }
            if !dormant_any
                && group_marks
                    .get(&(grp_i, ArticleMark::Dormant))
                    .is_some_and(|bm| bm.contains(num_u32))
            {
                dormant_any = true;
            }
        }
        let desired = [
            (GlobalMarkKind::ReadAll, all_read),
            (GlobalMarkKind::TickedAny, ticked_any),
            (GlobalMarkKind::DormantAny, dormant_any),
        ];
        for (kind, want) in desired {
            let cur = current.bitmap(kind).contains(aid_u32);
            if want != cur {
                if want {
                    set_bms[kind as usize].insert(aid_u32);
                } else {
                    clear_bms[kind as usize].insert(aid_u32);
                }
            }
        }
    }

    persist_bitmap_global_marks_in_tx(tx, current, set_bms, clear_bms)
}
