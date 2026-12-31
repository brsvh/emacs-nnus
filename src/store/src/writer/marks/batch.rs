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

//! Atomic multi-article mark batch transitions, Xref propagation,
//! and global mark recomputation.

use std::collections::{HashMap, HashSet};

use nnus_core::GroupId;
use roaring::RoaringBitmap;
use rusqlite::{OptionalExtension, Transaction};

use crate::StoreError;
use crate::marks::{
    ArticleMark, GlobalMarkKind, GlobalMarks, MarkAction,
};
use crate::oplog::{
    OplogOp, mark_to_oplog_flag, server_is_oplog_writable,
};
use crate::recovery::{
    load_all_agg_group_marks, load_group_mark_bitmap,
};
use crate::state::MarksPropagation;
use crate::writer::engine::WriterEngine;
use crate::writer::marks_global::{
    BulkGlobalUpdate, insert_runs, persist_bitmap_global_marks_in_tx,
    remove_runs, write_group_mark_bitmap,
};
use crate::writer::oplog::{
    FlagOplogTarget, enqueue_flag_oplog_in_tx,
};
use crate::writer::types::MarkBatchResult;

pub(super) struct GroupMarkHeader {
    pub(super) server_id: i64,
    pub(super) server_kind: String,
    pub(super) server_cfg: String,
    pub(super) epoch: i64,
    pub(super) old_unread: i64,
    pub(super) highest_modseq: Option<i64>,
}

pub(super) fn load_group_mark_header(
    tx: &Transaction<'_>,
    group: GroupId,
) -> Result<GroupMarkHeader, StoreError> {
    tx.query_row(
        concat!(
            "SELECT g.server, s.kind, s.config, g.epoch, ",
            "g.unread, g.highest_modseq ",
            "FROM group_info g JOIN server s ",
            "ON s.id = g.server WHERE g.id = ?1"
        ),
        [group.get()],
        |r| {
            Ok(GroupMarkHeader {
                server_id: r.get(0)?,
                server_kind: r.get(1)?,
                server_cfg: r.get(2)?,
                epoch: r.get(3)?,
                old_unread: r.get(4)?,
                highest_modseq: r.get(5)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| {
        StoreError::NotFound(format!("group {}", group.get()))
    })
}

pub(super) fn apply_mark_batch_engine(
    engine: &mut WriterEngine,
    group: GroupId,
    aids: &[u32],
    action: MarkAction,
) -> Result<MarkBatchResult, StoreError> {
    let tx = engine.conn.transaction()?;
    let hdr = load_group_mark_header(&tx, group)?;
    if aids.is_empty() {
        return Ok(empty_mark_batch(group, hdr.old_unread));
    }

    let (set_kinds, clear_kinds) = action.transitions();
    let read_effect = action.read_effect();
    let propagates_read =
        MarksPropagation::for_server_kind(&hdr.server_kind)
            .propagates_read_across_groups();
    let needs_all_memberships = action.affects_global_marks()
        || (propagates_read && read_effect.is_some());

    let loaded = load_batch_memberships(
        &tx,
        &BatchMembershipQuery {
            group,
            server_id: hdr.server_id,
            epoch: hdr.epoch,
            aids,
            needs_all_memberships,
            collect_xref: propagates_read && read_effect.is_some(),
        },
    )?;
    if loaded.primary_aid_to_num.is_empty() {
        return Ok(empty_mark_batch(group, hdr.old_unread));
    }

    let (affected_aids, primary_nums) =
        collect_primary_targets(aids, &loaded.primary_aid_to_num);
    let track_oplog =
        server_is_oplog_writable(&hdr.server_kind, &hdr.server_cfg);
    let (new_unread, last_ver, oplog_deltas) =
        apply_primary_mark_transitions(
            &tx,
            &PrimaryTransitionSpec {
                group,
                epoch: hdr.epoch,
                old_unread: hdr.old_unread,
                primary_nums: &primary_nums,
                set_kinds,
                clear_kinds,
                track_oplog,
            },
        )?;
    let oplog_target = FlagOplogTarget {
        group,
        epoch: hdr.epoch,
        base_modseq: hdr.highest_modseq,
        server_kind: &hdr.server_kind,
        server_config: &hdr.server_cfg,
    };
    for (op, flag_ch, nums) in oplog_deltas {
        let mut buf = [0u8; 4];
        let flag_str = flag_ch.encode_utf8(&mut buf);
        enqueue_flag_oplog_in_tx(
            &tx,
            &oplog_target,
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
            &engine.global_marks,
            &loaded.primary_aid_to_num,
            &loaded.memberships_by_aid,
        )?
    } else {
        BulkGlobalUpdate::Journal(Vec::new())
    };

    tx.commit()?;
    apply_bulk_global_update(engine, pending);

    Ok(MarkBatchResult {
        group_id: group.get(),
        unread: new_unread,
        version: last_ver,
        affected_aids,
        xref,
        xref_aids,
    })
}

pub(super) fn apply_bulk_global_update(
    engine: &mut WriterEngine,
    pending: BulkGlobalUpdate,
) {
    match pending {
        BulkGlobalUpdate::Journal(j) => {
            engine.apply_pending_global_marks(j);
        }
        BulkGlobalUpdate::Snapshot(gm) => {
            engine.global_marks = gm;
            engine.journal_bytes = 0;
        }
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

struct BatchMembershipQuery<'a> {
    group: GroupId,
    server_id: i64,
    epoch: i64,
    aids: &'a [u32],
    needs_all_memberships: bool,
    collect_xref: bool,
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
    q: &BatchMembershipQuery<'_>,
) -> Result<BatchMemberships, StoreError> {
    let mut unique_sorted: Vec<u32> = q.aids.to_vec();
    unique_sorted.sort_unstable();
    unique_sorted.dedup();

    let mut out = BatchMemberships {
        primary_aid_to_num: HashMap::with_capacity(
            unique_sorted.len(),
        ),
        memberships_by_aid: if q.needs_all_memberships {
            HashMap::with_capacity(unique_sorted.len())
        } else {
            HashMap::new()
        },
        sib_groups: HashMap::new(),
    };

    const CHUNK_SIZE: usize = 500;
    for chunk in unique_sorted.chunks(CHUNK_SIZE) {
        if q.needs_all_memberships {
            load_all_memberships_chunk(tx, q, chunk, &mut out)?;
        } else {
            load_primary_memberships_chunk(tx, q, chunk, &mut out)?;
        }
    }
    Ok(out)
}

fn load_all_memberships_chunk(
    tx: &Transaction<'_>,
    q: &BatchMembershipQuery<'_>,
    chunk: &[u32],
    out: &mut BatchMemberships,
) -> Result<(), StoreError> {
    let placeholders = std::iter::repeat_n("?", chunk.len())
        .collect::<Vec<_>>()
        .join(",");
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
        .map(|&a| rusqlite::types::Value::Integer(i64::from(a)))
        .collect();
    let rows =
        stmt.query_map(rusqlite::params_from_iter(params), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?;
    for row in rows {
        let (aid_i, grp_i, ep_i, num_i, srv_i, unr_i) = row?;
        let (Ok(aid_u32), Ok(num_u32)) =
            (u32::try_from(aid_i), u32::try_from(num_i))
        else {
            continue;
        };
        out.memberships_by_aid
            .entry(aid_u32)
            .or_default()
            .push((grp_i, num_u32));
        if grp_i == q.group.get() && ep_i == q.epoch {
            out.primary_aid_to_num.insert(aid_u32, num_u32);
        } else if q.collect_xref && srv_i == q.server_id {
            out.sib_groups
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
    Ok(())
}

fn load_primary_memberships_chunk(
    tx: &Transaction<'_>,
    q: &BatchMembershipQuery<'_>,
    chunk: &[u32],
    out: &mut BatchMemberships,
) -> Result<(), StoreError> {
    let placeholders = std::iter::repeat_n("?", chunk.len())
        .collect::<Vec<_>>()
        .join(",");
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
    params.push(rusqlite::types::Value::Integer(q.group.get()));
    params.push(rusqlite::types::Value::Integer(q.epoch));
    for &a in chunk {
        params.push(rusqlite::types::Value::Integer(i64::from(a)));
    }
    let rows = stmt
        .query_map(rusqlite::params_from_iter(params), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?;
    for row in rows {
        let (aid_i, num_i) = row?;
        if let (Ok(aid_u32), Ok(num_u32)) =
            (u32::try_from(aid_i), u32::try_from(num_i))
        {
            out.primary_aid_to_num.insert(aid_u32, num_u32);
        }
    }
    Ok(())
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

struct PrimaryTransitionSpec<'a> {
    group: GroupId,
    epoch: i64,
    old_unread: i64,
    primary_nums: &'a [u32],
    set_kinds: &'a [ArticleMark],
    clear_kinds: &'a [ArticleMark],
    track_oplog: bool,
}

fn apply_primary_mark_transitions(
    tx: &Transaction<'_>,
    spec: &PrimaryTransitionSpec<'_>,
) -> Result<(i64, i64, Vec<PrimaryMarkDelta>), StoreError> {
    let mut last_ver = 0i64;
    let mut new_unread = spec.old_unread;
    let mut deltas: Vec<PrimaryMarkDelta> = Vec::new();
    for &kind in spec.set_kinds {
        let (ver, unread_delta) = apply_single_kind_transition(
            tx,
            spec,
            kind,
            true,
            &mut deltas,
        )?;
        new_unread = new_unread.saturating_sub(unread_delta);
        last_ver = last_ver.max(ver);
    }
    for &kind in spec.clear_kinds {
        let (ver, unread_delta) = apply_single_kind_transition(
            tx,
            spec,
            kind,
            false,
            &mut deltas,
        )?;
        new_unread = new_unread.saturating_add(unread_delta);
        last_ver = last_ver.max(ver);
    }
    if new_unread != spec.old_unread {
        tx.execute(
            "UPDATE group_info SET unread = ?1 WHERE id = ?2",
            (new_unread, spec.group.get()),
        )?;
    }
    Ok((new_unread, last_ver, deltas))
}

fn apply_single_kind_transition(
    tx: &Transaction<'_>,
    spec: &PrimaryTransitionSpec<'_>,
    kind: ArticleMark,
    set_bit: bool,
    deltas: &mut Vec<PrimaryMarkDelta>,
) -> Result<(i64, i64), StoreError> {
    let (_, mut ver, mut bm) =
        load_group_mark_bitmap(tx, spec.group.get(), kind)?;
    if !set_bit && bm.is_empty() {
        return Ok((0, 0));
    }
    let flag_ch = if spec.track_oplog {
        mark_to_oplog_flag(kind)
    } else {
        None
    };
    let mut unread_delta = 0i64;
    let changed_bitmap =
        if kind == ArticleMark::Read || flag_ch.is_some() {
            let mut changed = Vec::new();
            for &n in spec.primary_nums {
                let hit =
                    if set_bit { bm.insert(n) } else { bm.remove(n) };
                if hit {
                    if kind == ArticleMark::Read {
                        unread_delta += 1;
                    }
                    if flag_ch.is_some() {
                        changed.push(n);
                    }
                }
            }
            let any_hit = !changed.is_empty() || unread_delta > 0;
            if let Some(ch) = flag_ch
                && !changed.is_empty()
            {
                let op = if set_bit {
                    OplogOp::AddFlags
                } else {
                    OplogOp::RemoveFlags
                };
                deltas.push((op, ch, changed));
            }
            any_hit
        } else {
            let before = bm.len();
            if set_bit {
                insert_runs(&mut bm, spec.primary_nums);
            } else {
                remove_runs(&mut bm, spec.primary_nums);
            }
            bm.len() != before
        };

    if changed_bitmap {
        ver += 1;
        write_group_mark_bitmap(
            tx,
            spec.group.get(),
            kind,
            spec.epoch,
            ver,
            &bm,
        )?;
    }
    Ok((ver, unread_delta))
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
