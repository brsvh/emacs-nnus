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

//! Bulk group catch-up, thread marking, and same-subject marking.

use std::collections::{HashMap, HashSet};

use nnus_core::{Aid, GroupId};
use roaring::RoaringBitmap;
use rusqlite::{OptionalExtension, Transaction};

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::marks_global::{
    BulkGlobalUpdate, RunAccumulator, apply_marks_in_tx,
    persist_bitmap_global_marks_in_tx, recalc_global_marks_in_tx,
    write_group_mark_bitmap,
};
use super::oplog::{FlagOplogTarget, enqueue_flag_oplog_in_tx};
use super::types::MarkUpdateResult;
use crate::StoreError;
use crate::hash::{normalize_subject, subj_hash};
use crate::marks::{
    ArticleMark, GlobalMarkKind, GlobalMarks, MarkOp,
};
use crate::oplog::{OplogOp, server_is_oplog_writable};
use crate::recovery::{
    compute_aid_global_state, compute_group_unread,
    load_all_agg_group_marks, load_group_mark_bitmap,
};
use crate::state::MarksPropagation;

impl StoreWriter {
    /// Catch up active-epoch unread articles in `group` (`c` / `C`).
    ///
    /// When `all` is `false` (Gnus `c`), marks all unread articles
    /// read while preserving `Ticked` and `Dormant` articles.
    /// When `all` is `true` (Gnus `C`), marks all active-epoch
    /// articles read and clears `Ticked` and `Dormant`.  Propagates
    /// read state across sibling NNTP `Xref` groups and updates
    /// `global_marks` atomically.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` does not exist.
    pub fn catchup_group(
        &self,
        group: GroupId,
        all: bool,
    ) -> Result<MarkUpdateResult, StoreError> {
        self.call(|reply| WriteCmd::CatchupGroup {
            group,
            all,
            reply,
        })
    }

    /// Apply `op` to every active-epoch article in `group` belonging
    /// to the thread (or subthread) rooted at `root`, with NNTP
    /// `Xref` propagation and `global_marks` consistency.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` or `root` does
    /// not exist.
    pub fn mark_thread(
        &self,
        group: GroupId,
        root: Aid,
        op: MarkOp,
    ) -> Result<MarkUpdateResult, StoreError> {
        self.call(|reply| WriteCmd::MarkThread {
            group,
            root,
            op,
            reply,
        })
    }

    /// Apply `op` to every active-epoch article in `group` sharing
    /// the same normalized subject as `aid` (`subj_h` + normalized
    /// string equality), with NNTP `Xref` propagation and
    /// `global_marks` consistency.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` or `aid` does not
    /// exist.
    pub fn mark_same_subject(
        &self,
        group: GroupId,
        aid: Aid,
        op: MarkOp,
    ) -> Result<MarkUpdateResult, StoreError> {
        self.call(|reply| WriteCmd::MarkSameSubject {
            group,
            aid,
            op,
            reply,
        })
    }
}

impl WriterEngine {
    pub(super) fn catchup_group(
        &mut self,
        group: GroupId,
        all: bool,
    ) -> Result<MarkUpdateResult, StoreError> {
        let tx = self.conn.transaction()?;
        let (
            server_id,
            server_kind,
            server_cfg,
            epoch,
            highest_modseq,
        ): (i64, String, String, i64, Option<i64>) = tx
            .query_row(
                concat!(
                    "SELECT g.server, s.kind, s.config, g.epoch, ",
                    "g.highest_modseq ",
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
                    ))
                },
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let track_oplog =
            server_is_oplog_writable(&server_kind, &server_cfg);
        let scan =
            scan_catchup_group(&tx, group, epoch, all, track_oplog)?;
        let oplog_target = FlagOplogTarget {
            group,
            epoch,
            base_modseq: highest_modseq,
            server_kind: &server_kind,
            server_config: &server_cfg,
        };
        if !scan.newly_read_nums.is_empty() {
            enqueue_flag_oplog_in_tx(
                &tx,
                &oplog_target,
                OplogOp::AddFlags,
                "S",
                &scan.newly_read_nums,
            )?;
        }
        if !scan.unticked_nums.is_empty() {
            enqueue_flag_oplog_in_tx(
                &tx,
                &oplog_target,
                OplogOp::RemoveFlags,
                "F",
                &scan.unticked_nums,
            )?;
        }
        let any_changed = !scan.read_aid_bm.is_empty()
            || !scan.unticked_aids.is_empty()
            || !scan.undormant_aids.is_empty();

        let (xref, pending) = if any_changed {
            let (crossposted, xref) = propagate_catchup_xref(
                &tx,
                group,
                epoch,
                server_id,
                &server_kind,
                &scan.read_aid_bm,
            )?;
            let pending = compute_catchup_global_marks(
                &tx,
                &self.global_marks,
                scan.read_aid_bm,
                scan.unticked_aids,
                scan.undormant_aids,
                &crossposted,
            )?;
            (xref, pending)
        } else {
            (Vec::new(), BulkGlobalUpdate::Journal(Vec::new()))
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
            version: scan.read_ver,
            unread: scan.new_unread,
            affected_nums: scan.affected_nums,
            xref,
        })
    }

    pub(super) fn mark_thread(
        &mut self,
        group: GroupId,
        root: Aid,
        op: MarkOp,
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

        let node_info: Option<(Option<i64>, Option<i64>)> = tx
            .query_row(
                "SELECT parent, root FROM article WHERE id = ?1",
                [root.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((node_parent, node_root)) = node_info else {
            return Err(StoreError::NotFound(format!(
                "article {}",
                root.get()
            )));
        };

        let thread_root = node_root.unwrap_or(root.get());
        let nums: Vec<u32> = if node_parent.is_none()
            || thread_root == root.get()
        {
            let mut stmt = tx.prepare(concat!(
                "SELECT ga.artnum FROM group_article ga ",
                "JOIN article a ON a.id = ga.aid ",
                "WHERE ga.grp = ?1 AND ga.epoch = ?2 ",
                "AND (a.root = ?3 OR a.id = ?3) ",
                "ORDER BY ga.artnum"
            ))?;
            let rows = stmt.query_map(
                (group.get(), epoch, thread_root),
                |r| r.get::<_, i64>(0),
            )?;
            let mut out = Vec::new();
            for r in rows {
                if let Ok(n) = u32::try_from(r?) {
                    out.push(n);
                }
            }
            out
        } else {
            // Subthread rooted at an interior node: collect all
            // descendants within `thread_root` via parent links.
            let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
            {
                let mut stmt = tx.prepare(concat!(
                    "SELECT id, parent FROM article ",
                    "WHERE root = ?1 AND parent IS NOT NULL"
                ))?;
                let rows = stmt.query_map([thread_root], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })?;
                for r in rows {
                    let (id, par) = r?;
                    children.entry(par).or_default().push(id);
                }
            }
            let mut sub_aids = HashSet::new();
            let mut stack = vec![root.get()];
            while let Some(cur) = stack.pop() {
                if sub_aids.insert(cur)
                    && let Some(ch) = children.get(&cur)
                {
                    stack.extend(ch.iter().copied());
                }
            }
            let mut stmt = tx.prepare(concat!(
                "SELECT ga.artnum, ga.aid FROM group_article ga ",
                "JOIN article a ON a.id = ga.aid ",
                "WHERE ga.grp = ?1 AND ga.epoch = ?2 ",
                "AND a.root = ?3 ORDER BY ga.artnum"
            ))?;
            let rows = stmt.query_map(
                (group.get(), epoch, thread_root),
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )?;
            let mut out = Vec::new();
            for r in rows {
                let (num, aid) = r?;
                if sub_aids.contains(&aid)
                    && let Ok(n) = u32::try_from(num)
                {
                    out.push(n);
                }
            }
            out
        };

        let (res, affected_aids) =
            apply_marks_in_tx(&tx, group, &nums, op)?;
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected_aids,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(res)
    }

    pub(super) fn mark_same_subject(
        &mut self,
        group: GroupId,
        aid: Aid,
        op: MarkOp,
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

        let target: Option<(Option<i64>, Option<String>)> = tx
            .query_row(
                "SELECT subj_h, subject FROM article WHERE id = ?1",
                [aid.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((subj_h, subject)) = target else {
            return Err(StoreError::NotFound(format!(
                "article {}",
                aid.get()
            )));
        };

        let target_norm =
            normalize_subject(subject.as_deref().unwrap_or(""));
        let target_hash = subj_h.or_else(|| subj_hash(&target_norm));

        let mut nums = Vec::new();
        if let Some(th) = target_hash {
            let mut stmt = tx.prepare(concat!(
                "SELECT ga.artnum, a.subject FROM group_article ga ",
                "JOIN article a ON a.id = ga.aid ",
                "WHERE ga.grp = ?1 AND ga.epoch = ?2 ",
                "AND a.subj_h = ?3 ORDER BY ga.artnum"
            ))?;
            let rows =
                stmt.query_map((group.get(), epoch, th), |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?,
                    ))
                })?;
            for r in rows {
                let (num, subj) = r?;
                if normalize_subject(subj.as_deref().unwrap_or(""))
                    == target_norm
                    && let Ok(n) = u32::try_from(num)
                {
                    nums.push(n);
                }
            }
        }

        let (res, affected_aids) =
            apply_marks_in_tx(&tx, group, &nums, op)?;
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected_aids,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(res)
    }
}

struct CatchupScan {
    read_ver: i64,
    new_unread: i64,
    affected_nums: usize,
    read_aid_bm: RoaringBitmap,
    unticked_aids: Vec<u32>,
    undormant_aids: Vec<u32>,
    newly_read_nums: Vec<u32>,
    unticked_nums: Vec<u32>,
}

fn scan_catchup_group(
    tx: &Transaction<'_>,
    group: GroupId,
    epoch: i64,
    all: bool,
    track_oplog: bool,
) -> Result<CatchupScan, StoreError> {
    let (_, mut read_ver, mut read_bm) =
        load_group_mark_bitmap(tx, group.get(), ArticleMark::Read)?;
    let (_, mut tick_ver, mut tick_bm) =
        load_group_mark_bitmap(tx, group.get(), ArticleMark::Ticked)?;
    let (_, mut dorm_ver, mut dorm_bm) = load_group_mark_bitmap(
        tx,
        group.get(),
        ArticleMark::Dormant,
    )?;

    let mut read_acc = RunAccumulator::new();
    let mut read_aid_acc = RunAccumulator::new();
    let mut unticked_aids = Vec::new();
    let mut undormant_aids = Vec::new();
    let mut newly_read_nums = Vec::new();
    let mut unticked_nums = Vec::new();
    let mut new_unread = 0i64;
    let mut affected_nums = 0usize;
    let read_empty = read_bm.is_empty();
    let tick_empty = tick_bm.is_empty();
    let dorm_empty = dorm_bm.is_empty();

    {
        let mut stmt = tx.prepare_cached(concat!(
            "SELECT artnum, aid FROM group_article ",
            "WHERE grp = ?1 AND epoch = ?2"
        ))?;
        let mut rows = stmt.query((group.get(), epoch))?;
        while let Some(row) = rows.next()? {
            let num_i64: i64 = row.get(0)?;
            let aid_i64: i64 = row.get(1)?;
            let Ok(n) = u32::try_from(num_i64) else {
                continue;
            };
            let aid_u32 = u32::try_from(aid_i64).ok();
            let already_read = !read_empty && read_bm.contains(n);
            if all {
                if !already_read {
                    read_acc.push(&mut read_bm, n);
                    affected_nums += 1;
                    if track_oplog {
                        newly_read_nums.push(n);
                    }
                    if let Some(a) = aid_u32 {
                        read_aid_acc.push_only(a);
                    }
                }
                if !tick_empty && tick_bm.remove(n) {
                    if track_oplog {
                        unticked_nums.push(n);
                    }
                    if let Some(a) = aid_u32 {
                        unticked_aids.push(a);
                    }
                }
                if !dorm_empty
                    && dorm_bm.remove(n)
                    && let Some(a) = aid_u32
                {
                    undormant_aids.push(a);
                }
            } else {
                let keep_unread = (!tick_empty
                    && tick_bm.contains(n))
                    || (!dorm_empty && dorm_bm.contains(n));
                if keep_unread {
                    if !already_read {
                        new_unread += 1;
                    }
                } else if !already_read {
                    read_acc.push(&mut read_bm, n);
                    affected_nums += 1;
                    if track_oplog {
                        newly_read_nums.push(n);
                    }
                    if let Some(a) = aid_u32 {
                        read_aid_acc.push_only(a);
                    }
                }
            }
        }
    }
    read_acc.finish(&mut read_bm);
    let read_aid_bm = read_aid_acc.into_bitmap();

    if !unticked_aids.is_empty() {
        tick_ver += 1;
        write_group_mark_bitmap(
            tx,
            group.get(),
            ArticleMark::Ticked,
            epoch,
            tick_ver,
            &tick_bm,
        )?;
    }
    if !undormant_aids.is_empty() {
        dorm_ver += 1;
        write_group_mark_bitmap(
            tx,
            group.get(),
            ArticleMark::Dormant,
            epoch,
            dorm_ver,
            &dorm_bm,
        )?;
    }
    read_ver += 1;
    write_group_mark_bitmap(
        tx,
        group.get(),
        ArticleMark::Read,
        epoch,
        read_ver,
        &read_bm,
    )?;
    tx.execute(
        "UPDATE group_info SET unread = ?1 WHERE id = ?2",
        (new_unread, group.get()),
    )?;

    Ok(CatchupScan {
        read_ver,
        new_unread,
        affected_nums,
        read_aid_bm,
        unticked_aids,
        undormant_aids,
        newly_read_nums,
        unticked_nums,
    })
}

type CatchupXrefOut = (HashSet<i64>, Vec<(i64, i64)>);

fn propagate_catchup_xref(
    tx: &Transaction<'_>,
    group: GroupId,
    epoch: i64,
    server_id: i64,
    server_kind: &str,
    read_aid_bm: &RoaringBitmap,
) -> Result<CatchupXrefOut, StoreError> {
    let mut crossposted = HashSet::new();
    let mut xref = Vec::new();
    let has_other_groups: bool = tx.query_row(
        concat!(
            "SELECT EXISTS(SELECT 1 FROM group_article ",
            "WHERE grp <> ?1 LIMIT 1)"
        ),
        [group.get()],
        |r| r.get(0),
    )?;
    if !has_other_groups {
        return Ok((crossposted, xref));
    }

    let propagates_read =
        MarksPropagation::for_server_kind(server_kind)
            .propagates_read_across_groups();
    let mut sib_nums: HashMap<i64, (i64, Vec<u32>)> = HashMap::new();
    {
        let mut sib_stmt = tx.prepare(concat!(
            "SELECT m1.aid, m2.grp, f2.epoch, f2.server, m2.artnum ",
            "FROM group_article m1 ",
            "JOIN group_article m2 ",
            "  ON m2.aid = m1.aid AND m2.grp <> m1.grp ",
            "JOIN group_info f2 ON f2.id = m2.grp ",
            "  AND f2.epoch = m2.epoch ",
            "WHERE m1.grp = ?1 AND m1.epoch = ?2"
        ))?;
        let rows = sib_stmt.query_map((group.get(), epoch), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;
        for row in rows {
            let (aid, sgrp, sepoch, ssrv, snum) = row?;
            crossposted.insert(aid);
            if propagates_read
                && ssrv == server_id
                && let (Ok(aid_u32), Ok(sn)) =
                    (u32::try_from(aid), u32::try_from(snum))
                && read_aid_bm.contains(aid_u32)
            {
                sib_nums
                    .entry(sgrp)
                    .or_insert_with(|| (sepoch, Vec::new()))
                    .1
                    .push(sn);
            }
        }
    }
    for (sgrp, (sepoch, snums)) in sib_nums {
        let (_, mut sver, mut sbm) =
            load_group_mark_bitmap(tx, sgrp, ArticleMark::Read)?;
        for sn in snums {
            sbm.insert(sn);
        }
        sver += 1;
        write_group_mark_bitmap(
            tx,
            sgrp,
            ArticleMark::Read,
            sepoch,
            sver,
            &sbm,
        )?;
        let sib_unread =
            compute_group_unread(tx, sgrp, sepoch, &sbm)?;
        tx.execute(
            "UPDATE group_info SET unread = ?1 WHERE id = ?2",
            (sib_unread, sgrp),
        )?;
        xref.push((sgrp, sib_unread));
    }
    Ok((crossposted, xref))
}

fn compute_catchup_global_marks(
    tx: &Transaction<'_>,
    current: &GlobalMarks,
    read_aid_bm: RoaringBitmap,
    unticked_aids: Vec<u32>,
    undormant_aids: Vec<u32>,
    crossposted: &HashSet<i64>,
) -> Result<BulkGlobalUpdate, StoreError> {
    let mut set_bms: [RoaringBitmap; 4] = Default::default();
    let mut clear_bms: [RoaringBitmap; 4] = Default::default();
    let mut cross_recalc: HashSet<i64> = HashSet::new();

    if crossposted.is_empty() {
        set_bms[GlobalMarkKind::ReadAll as usize] =
            &read_aid_bm - current.bitmap(GlobalMarkKind::ReadAll);
    } else {
        let mut non_cross = read_aid_bm;
        for &aid in crossposted {
            if let Ok(aid_u32) = u32::try_from(aid)
                && non_cross.remove(aid_u32)
            {
                cross_recalc.insert(aid);
            }
        }
        set_bms[GlobalMarkKind::ReadAll as usize] =
            &non_cross - current.bitmap(GlobalMarkKind::ReadAll);
    }

    for aid in unticked_aids {
        if crossposted.contains(&i64::from(aid)) {
            cross_recalc.insert(i64::from(aid));
        } else if current
            .bitmap(GlobalMarkKind::TickedAny)
            .contains(aid)
        {
            clear_bms[GlobalMarkKind::TickedAny as usize].insert(aid);
        }
    }
    for aid in undormant_aids {
        if crossposted.contains(&i64::from(aid)) {
            cross_recalc.insert(i64::from(aid));
        } else if current
            .bitmap(GlobalMarkKind::DormantAny)
            .contains(aid)
        {
            clear_bms[GlobalMarkKind::DormantAny as usize]
                .insert(aid);
        }
    }

    if !cross_recalc.is_empty() {
        let group_marks = load_all_agg_group_marks(tx)?;
        let mut sorted: Vec<i64> = cross_recalc.into_iter().collect();
        sorted.sort_unstable();
        for aid in sorted {
            let Ok(aid_u32) = u32::try_from(aid) else {
                continue;
            };
            let (r, t, d, p) =
                compute_aid_global_state(tx, aid, &group_marks)?;
            let desired = [r, t, d, p];
            for kind in GlobalMarkKind::ALL {
                let idx = kind as usize;
                let cur = current.bitmap(kind).contains(aid_u32);
                if desired[idx] != cur {
                    if desired[idx] {
                        set_bms[idx].insert(aid_u32);
                    } else {
                        clear_bms[idx].insert(aid_u32);
                    }
                }
            }
        }
    }

    persist_bitmap_global_marks_in_tx(tx, current, set_bms, clear_bms)
}
