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

//! Transactional `global_marks`, `mark`, `sync_range`, and
//! `index_queue` maintenance helpers shared across writer domains.

use std::collections::{HashMap, HashSet};

use nnus_core::GroupId;
use roaring::RoaringBitmap;
use rusqlite::{OptionalExtension, Transaction};

use super::oplog::{FlagOplogTarget, enqueue_flag_oplog_in_tx};
use super::types::MarkUpdateResult;
use crate::StoreError;
use crate::marks::{
    ArticleMark, GlobalMarkKind, GlobalMarks, JournalOp, MarkOp,
    SyncRange, encode_aids_blob, serialize_bitmap,
};
use crate::oplog::{
    OplogOp, mark_to_oplog_flag, server_is_oplog_writable,
};
use crate::recovery::{
    compute_aid_global_state, compute_group_unread,
    load_all_agg_group_marks, load_group_mark_bitmap,
    persist_global_marks_snapshot, read_marks_seq,
};
use crate::state::{ArticleState, MarksPropagation, XFLAG_FORGOTTEN};

pub(super) const JOURNAL_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;

pub(super) type PendingJournal =
    Vec<(i64, GlobalMarkKind, JournalOp, Vec<u32>)>;

/// Unified transaction tail hook (`recalc_global_marks`).
///
/// Computes changed `global_marks` bits for `affected_aids` in `tx`
/// and writes `global_marks_journal` + `meta.marks_seq` without
/// mutating `global_marks` until after `COMMIT`.
pub(super) fn next_index_seq_in_tx(
    tx: &rusqlite::Transaction<'_>,
    floor: i64,
) -> Result<i64, StoreError> {
    let db_max: i64 = tx.query_row(
        "SELECT COALESCE(MAX(seq), 0) FROM index_queue",
        [],
        |r| r.get(0),
    )?;
    Ok(floor.max(db_max.saturating_add(1)))
}

pub(super) const fn alloc_seq(next_seq: &mut i64) -> i64 {
    let cur = *next_seq;
    *next_seq = cur.saturating_add(1);
    cur
}

pub(super) fn enqueue_group_reindex_in_tx(
    tx: &rusqlite::Transaction<'_>,
    affected_aids: &HashSet<i64>,
    next_seq: &mut i64,
) -> Result<(), StoreError> {
    if affected_aids.is_empty() {
        return Ok(());
    }
    let mut sorted: Vec<i64> =
        affected_aids.iter().copied().collect();
    sorted.sort_unstable();
    let mut sel_state = tx.prepare_cached(
        "SELECT state, xflags FROM article WHERE id = ?1",
    )?;
    let mut ins_iq = tx.prepare_cached(concat!(
        "INSERT INTO index_queue(seq, aid, op) ",
        "VALUES (?1, ?2, ?3)"
    ))?;
    for aid in sorted {
        let Some((state, xflags)) = sel_state
            .query_row([aid], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })
            .optional()?
        else {
            continue;
        };
        // Forgotten rows (`ArticleState::Overview` with
        // `XFLAG_FORGOTTEN` set) have NULL headers and must never be
        // resurrected in full-text index until headers are restored.
        if state == ArticleState::Overview.as_i64()
            && (xflags & XFLAG_FORGOTTEN) != 0
        {
            continue;
        }
        if state >= ArticleState::Overview.as_i64() {
            let op: i64 = if state >= ArticleState::Fetched.as_i64() {
                2
            } else {
                1
            };
            ins_iq.execute((alloc_seq(next_seq), aid, op))?;
        }
    }
    Ok(())
}

pub(super) fn recalc_global_marks_in_tx(
    tx: &Transaction<'_>,
    global_marks: &GlobalMarks,
    affected_aids: &HashSet<i64>,
) -> Result<PendingJournal, StoreError> {
    if affected_aids.is_empty() {
        return Ok(Vec::new());
    }

    let group_marks = load_all_agg_group_marks(tx)?;
    let mut sets: [Vec<u32>; 4] = Default::default();
    let mut clears: [Vec<u32>; 4] = Default::default();

    let mut sorted: Vec<i64> =
        affected_aids.iter().copied().collect();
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
            let cur = global_marks.bitmap(kind).contains(aid_u32);
            if desired[idx] != cur {
                if desired[idx] {
                    sets[idx].push(aid_u32);
                } else {
                    clears[idx].push(aid_u32);
                }
            }
        }
    }

    let mut seq = read_marks_seq(tx)?;
    let mut pending = Vec::new();
    let mut ins = tx.prepare_cached(concat!(
        "INSERT INTO global_marks_journal(seq, kind, op, aids) ",
        "VALUES (?1, ?2, ?3, ?4)"
    ))?;

    for kind in GlobalMarkKind::ALL {
        let idx = kind as usize;
        if !sets[idx].is_empty() {
            seq += 1;
            let blob = encode_aids_blob(&sets[idx]);
            ins.execute((
                seq,
                kind.as_i64(),
                JournalOp::Set as i64,
                &blob,
            ))?;
            pending.push((
                seq,
                kind,
                JournalOp::Set,
                std::mem::take(&mut sets[idx]),
            ));
        }
        if !clears[idx].is_empty() {
            seq += 1;
            let blob = encode_aids_blob(&clears[idx]);
            ins.execute((
                seq,
                kind.as_i64(),
                JournalOp::Clear as i64,
                &blob,
            ))?;
            pending.push((
                seq,
                kind,
                JournalOp::Clear,
                std::mem::take(&mut clears[idx]),
            ));
        }
    }

    if !pending.is_empty() {
        tx.execute(
            concat!(
                "INSERT INTO meta(key, value) ",
                "VALUES ('marks_seq', ?1) ",
                "ON CONFLICT(key) DO UPDATE SET ",
                "value = excluded.value",
            ),
            [seq],
        )?;
    }

    Ok(pending)
}

pub(super) struct RunAccumulator {
    bm: RoaringBitmap,
    run: Option<(u32, u32)>,
}

impl RunAccumulator {
    pub(super) fn new() -> Self {
        Self {
            bm: RoaringBitmap::new(),
            run: None,
        }
    }

    pub(super) fn push(
        &mut self,
        target: &mut RoaringBitmap,
        val: u32,
    ) {
        match self.run {
            Some((s, e)) if val == e.saturating_add(1) => {
                self.run = Some((s, val));
            }
            Some((s, e)) => {
                if s == e {
                    target.insert(s);
                } else {
                    target.insert_range(s..=e);
                }
                self.run = Some((val, val));
            }
            None => self.run = Some((val, val)),
        }
    }

    pub(super) fn finish(mut self, target: &mut RoaringBitmap) {
        if let Some((s, e)) = self.run.take() {
            if s == e {
                target.insert(s);
            } else {
                target.insert_range(s..=e);
            }
        }
    }

    pub(super) fn push_only(&mut self, val: u32) {
        match self.run {
            Some((s, e)) if val == e.saturating_add(1) => {
                self.run = Some((s, val));
            }
            Some((s, e)) => {
                if s == e {
                    self.bm.insert(s);
                } else {
                    self.bm.insert_range(s..=e);
                }
                self.run = Some((val, val));
            }
            None => self.run = Some((val, val)),
        }
    }

    pub(super) fn into_bitmap(mut self) -> RoaringBitmap {
        if let Some((s, e)) = self.run.take() {
            if s == e {
                self.bm.insert(s);
            } else {
                self.bm.insert_range(s..=e);
            }
        }
        self.bm
    }
}

pub(super) fn persist_bitmap_global_marks_in_tx(
    tx: &Transaction<'_>,
    current: &GlobalMarks,
    set_bms: [RoaringBitmap; 4],
    clear_bms: [RoaringBitmap; 4],
) -> Result<BulkGlobalUpdate, StoreError> {
    let total_edits: u64 =
        set_bms.iter().map(RoaringBitmap::len).sum::<u64>()
            + clear_bms.iter().map(RoaringBitmap::len).sum::<u64>();
    if total_edits == 0 {
        return Ok(BulkGlobalUpdate::Journal(Vec::new()));
    }
    if total_edits <= 4096 {
        let sets: [Vec<u32>; 4] =
            std::array::from_fn(|i| set_bms[i].iter().collect());
        let clears: [Vec<u32>; 4] =
            std::array::from_fn(|i| clear_bms[i].iter().collect());
        return Ok(BulkGlobalUpdate::Journal(
            write_global_marks_journal_in_tx(tx, sets, clears)?,
        ));
    }
    let seq = read_marks_seq(tx)? + 1;
    let mut next_gm = current.clone();
    for kind in GlobalMarkKind::ALL {
        let idx = kind as usize;
        if !set_bms[idx].is_empty() {
            *next_gm.bitmap_mut(kind) |= &set_bms[idx];
        }
        if !clear_bms[idx].is_empty() {
            *next_gm.bitmap_mut(kind) -= &clear_bms[idx];
        }
    }
    next_gm.set_seq(seq);
    persist_global_marks_snapshot(tx, &next_gm)?;
    tx.execute(
        concat!(
            "INSERT INTO meta(key, value) ",
            "VALUES ('marks_seq', ?1) ",
            "ON CONFLICT(key) DO UPDATE SET ",
            "value = excluded.value",
        ),
        [seq],
    )?;
    Ok(BulkGlobalUpdate::Snapshot(next_gm))
}

pub(super) enum BulkGlobalUpdate {
    Journal(PendingJournal),
    Snapshot(GlobalMarks),
}

pub(super) fn insert_runs(bm: &mut RoaringBitmap, vals: &[u32]) {
    let mut i = 0;
    while i < vals.len() {
        let start = vals[i];
        let mut end = start;
        i += 1;
        while i < vals.len() && vals[i] == end.saturating_add(1) {
            end = vals[i];
            i += 1;
        }
        if start == end {
            bm.insert(start);
        } else {
            bm.insert_range(start..=end);
        }
    }
}

pub(super) fn remove_runs(bm: &mut RoaringBitmap, vals: &[u32]) {
    let mut i = 0;
    while i < vals.len() {
        let start = vals[i];
        let mut end = start;
        i += 1;
        while i < vals.len() && vals[i] == end.saturating_add(1) {
            end = vals[i];
            i += 1;
        }
        if start == end {
            bm.remove(start);
        } else {
            bm.remove_range(start..=end);
        }
    }
}

pub(super) fn persist_bulk_global_marks_in_tx(
    tx: &Transaction<'_>,
    current: &GlobalMarks,
    sets: [Vec<u32>; 4],
    clears: [Vec<u32>; 4],
) -> Result<BulkGlobalUpdate, StoreError> {
    let total_edits: usize = sets.iter().map(Vec::len).sum::<usize>()
        + clears.iter().map(Vec::len).sum::<usize>();
    if total_edits == 0 {
        return Ok(BulkGlobalUpdate::Journal(Vec::new()));
    }
    if total_edits <= 4096 {
        return Ok(BulkGlobalUpdate::Journal(
            write_global_marks_journal_in_tx(tx, sets, clears)?,
        ));
    }
    let seq = read_marks_seq(tx)? + 1;
    let mut next_gm = current.clone();
    for kind in GlobalMarkKind::ALL {
        let idx = kind as usize;
        if !sets[idx].is_empty() {
            insert_runs(next_gm.bitmap_mut(kind), &sets[idx]);
        }
        if !clears[idx].is_empty() {
            remove_runs(next_gm.bitmap_mut(kind), &clears[idx]);
        }
    }
    next_gm.set_seq(seq);
    persist_global_marks_snapshot(tx, &next_gm)?;
    tx.execute(
        concat!(
            "INSERT INTO meta(key, value) ",
            "VALUES ('marks_seq', ?1) ",
            "ON CONFLICT(key) DO UPDATE SET ",
            "value = excluded.value",
        ),
        [seq],
    )?;
    Ok(BulkGlobalUpdate::Snapshot(next_gm))
}

pub(super) fn write_global_marks_journal_in_tx(
    tx: &Transaction<'_>,
    mut sets: [Vec<u32>; 4],
    mut clears: [Vec<u32>; 4],
) -> Result<PendingJournal, StoreError> {
    let mut seq = read_marks_seq(tx)?;
    let mut pending = Vec::new();
    let mut ins = tx.prepare_cached(concat!(
        "INSERT INTO global_marks_journal(seq, kind, op, aids) ",
        "VALUES (?1, ?2, ?3, ?4)"
    ))?;

    for kind in GlobalMarkKind::ALL {
        let idx = kind as usize;
        if !sets[idx].is_empty() {
            seq += 1;
            let blob = encode_aids_blob(&sets[idx]);
            ins.execute((
                seq,
                kind.as_i64(),
                JournalOp::Set as i64,
                &blob,
            ))?;
            pending.push((
                seq,
                kind,
                JournalOp::Set,
                std::mem::take(&mut sets[idx]),
            ));
        }
        if !clears[idx].is_empty() {
            seq += 1;
            let blob = encode_aids_blob(&clears[idx]);
            ins.execute((
                seq,
                kind.as_i64(),
                JournalOp::Clear as i64,
                &blob,
            ))?;
            pending.push((
                seq,
                kind,
                JournalOp::Clear,
                std::mem::take(&mut clears[idx]),
            ));
        }
    }

    if !pending.is_empty() {
        tx.execute(
            concat!(
                "INSERT INTO meta(key, value) ",
                "VALUES ('marks_seq', ?1) ",
                "ON CONFLICT(key) DO UPDATE SET ",
                "value = excluded.value",
            ),
            [seq],
        )?;
    }

    Ok(pending)
}

pub(super) fn apply_marks_in_tx(
    tx: &Transaction<'_>,
    group: GroupId,
    nums: &[u32],
    op: MarkOp,
) -> Result<(MarkUpdateResult, HashSet<i64>), StoreError> {
    let (server_id, server_kind, server_cfg, epoch, highest_modseq): (
        i64,
        String,
        String,
        i64,
        Option<i64>,
    ) = tx
        .query_row(
            concat!(
                "SELECT f.server, a.kind, a.config, f.epoch, ",
                "f.highest_modseq ",
                "FROM group_info f JOIN server a ",
                "ON a.id = f.server WHERE f.id = ?1"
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

    let (kind, set_bit) = op.target();
    let (_, mut version, mut bm) =
        load_group_mark_bitmap(tx, group.get(), kind)?;

    let writable =
        server_is_oplog_writable(&server_kind, &server_cfg);
    let flag_ch = mark_to_oplog_flag(kind);
    let mut changed_nums = if writable && flag_ch.is_some() {
        Vec::with_capacity(nums.len())
    } else {
        Vec::new()
    };
    for &n in nums {
        let flipped =
            if set_bit { bm.insert(n) } else { bm.remove(n) };
        if flipped && writable && flag_ch.is_some() {
            changed_nums.push(n);
        }
    }
    version += 1;
    write_group_mark_bitmap(
        tx,
        group.get(),
        kind,
        epoch,
        version,
        &bm,
    )?;

    if let Some(ch) = flag_ch
        && !changed_nums.is_empty()
    {
        let oplog_op = if set_bit {
            OplogOp::AddFlags
        } else {
            OplogOp::RemoveFlags
        };
        let mut buf = [0u8; 4];
        let flag_str = ch.encode_utf8(&mut buf);
        enqueue_flag_oplog_in_tx(
            tx,
            &FlagOplogTarget {
                group,
                epoch,
                base_modseq: highest_modseq,
                server_kind: &server_kind,
                server_config: &server_cfg,
            },
            oplog_op,
            flag_str,
            &changed_nums,
        )?;
    }

    let unread = if kind == ArticleMark::Read {
        let new_unread =
            compute_group_unread(tx, group.get(), epoch, &bm)?;
        tx.execute(
            "UPDATE group_info SET unread = ?1 WHERE id = ?2",
            (new_unread, group.get()),
        )?;
        new_unread
    } else {
        tx.query_row(
            "SELECT unread FROM group_info WHERE id = ?1",
            [group.get()],
            |r| r.get(0),
        )?
    };

    let mut affected_aids = HashSet::new();
    if matches!(
        kind,
        ArticleMark::Read
            | ArticleMark::Ticked
            | ArticleMark::Dormant
    ) {
        let mut stmt = tx.prepare_cached(concat!(
            "SELECT aid FROM group_article ",
            "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
        ))?;
        for &n in nums {
            if let Some(aid) = stmt
                .query_row((group.get(), epoch, i64::from(n)), |r| {
                    r.get::<_, i64>(0)
                })
                .optional()?
            {
                affected_aids.insert(aid);
            }
        }
    }

    // Propagate Read/Unread marks across sibling NNTP groups sharing
    // an `aid` (crossposted via Xref), while keeping
    // IMAP and other servers strictly group-local.
    let mut xref: Vec<(i64, i64)> = Vec::new();
    if MarksPropagation::for_server_kind(&server_kind)
        .propagates_read_across_groups()
        && kind == ArticleMark::Read
        && !affected_aids.is_empty()
    {
        let mut sib_nums: HashMap<i64, (i64, Vec<u32>)> =
            HashMap::new();
        {
            let mut sib_stmt = tx.prepare_cached(concat!(
                "SELECT m.grp, f.epoch, m.artnum ",
                "FROM group_article m ",
                "JOIN group_info f ON f.id = m.grp ",
                "AND f.epoch = m.epoch ",
                "WHERE m.aid = ?1 AND f.server = ?2 ",
                "AND m.grp <> ?3"
            ))?;
            for &aid in &affected_aids {
                let rows = sib_stmt.query_map(
                    (aid, server_id, group.get()),
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    },
                )?;
                for row in rows {
                    let (sfid, sepoch, snum_i64) = row?;
                    if let Ok(snum) = u32::try_from(snum_i64) {
                        sib_nums
                            .entry(sfid)
                            .or_insert_with(|| (sepoch, Vec::new()))
                            .1
                            .push(snum);
                    }
                }
            }
        }

        for (sfid, (sepoch, snums)) in sib_nums {
            let (_, mut sver, mut sbm) =
                load_group_mark_bitmap(tx, sfid, ArticleMark::Read)?;
            for snum in snums {
                if set_bit {
                    sbm.insert(snum);
                } else {
                    sbm.remove(snum);
                }
            }
            sver += 1;
            write_group_mark_bitmap(
                tx,
                sfid,
                ArticleMark::Read,
                sepoch,
                sver,
                &sbm,
            )?;
            let sib_unread =
                compute_group_unread(tx, sfid, sepoch, &sbm)?;
            tx.execute(
                "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                (sib_unread, sfid),
            )?;
            xref.push((sfid, sib_unread));
        }
    }

    Ok((
        MarkUpdateResult {
            group_id: group.get(),
            unread,
            version,
            affected_nums: nums.len(),
            xref,
        },
        affected_aids,
    ))
}

pub(super) fn write_group_mark_bitmap(
    tx: &Transaction<'_>,
    group_id: i64,
    kind: ArticleMark,
    epoch: i64,
    version: i64,
    bm: &RoaringBitmap,
) -> Result<(), StoreError> {
    let blob = serialize_bitmap(bm)?;
    tx.execute(
        concat!(
            "INSERT INTO mark(",
            "grp, kind, epoch, bitmap, version",
            ") VALUES (?1, ?2, ?3, ?4, ?5) ",
            "ON CONFLICT(grp, kind) DO UPDATE SET ",
            "epoch = excluded.epoch, ",
            "bitmap = excluded.bitmap, ",
            "version = excluded.version",
        ),
        (group_id, kind as i64, epoch, blob, version),
    )?;
    Ok(())
}

pub(super) fn write_sync_range_bitmap(
    tx: &Transaction<'_>,
    group_id: i64,
    kind: SyncRange,
    epoch: i64,
    version: i64,
    bm: &RoaringBitmap,
) -> Result<(), StoreError> {
    let blob = serialize_bitmap(bm)?;
    tx.execute(
        concat!(
            "INSERT INTO sync_range(",
            "grp, kind, epoch, bitmap, version",
            ") VALUES (?1, ?2, ?3, ?4, ?5) ",
            "ON CONFLICT(grp, kind) DO UPDATE SET ",
            "epoch = excluded.epoch, ",
            "bitmap = excluded.bitmap, ",
            "version = excluded.version",
        ),
        (group_id, kind as i64, epoch, blob, version),
    )?;
    Ok(())
}
