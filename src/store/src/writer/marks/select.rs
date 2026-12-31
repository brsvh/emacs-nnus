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

//! Single-article selection mark transitions (`Seen`, `Read`, Xref
//! propagation, and `global_marks[ReadAll]` recomputation).

use nnus_core::GroupId;
use roaring::RoaringBitmap;
use rusqlite::{OptionalExtension, Transaction};

use super::batch::{
    GroupMarkHeader, apply_bulk_global_update, load_group_mark_header,
};
use crate::StoreError;
use crate::marks::{ArticleMark, GlobalMarkKind, GlobalMarks};
use crate::oplog::OplogOp;
use crate::recovery::load_group_mark_bitmap;
use crate::state::MarksPropagation;
use crate::writer::engine::WriterEngine;
use crate::writer::marks_global::{
    BulkGlobalUpdate, persist_bitmap_global_marks_in_tx,
    write_group_mark_bitmap,
};
use crate::writer::oplog::{
    FlagOplogTarget, enqueue_flag_oplog_in_tx,
};
use crate::writer::types::SelectArticleResult;

pub(super) fn mark_article_selected_engine(
    engine: &mut WriterEngine,
    group: GroupId,
    aid: u32,
) -> Result<SelectArticleResult, StoreError> {
    let tx = engine.conn.transaction()?;
    let hdr = load_group_mark_header(&tx, group)?;

    let artnum_opt: Option<i64> = tx
        .query_row(
            concat!(
                "SELECT artnum FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2 AND aid = ?3"
            ),
            (group.get(), hdr.epoch, i64::from(aid)),
            |r| r.get(0),
        )
        .optional()?;
    let Some(num_u32) =
        artnum_opt.and_then(|n| u32::try_from(n).ok())
    else {
        return Ok(unchanged_select(group, hdr.old_unread));
    };

    record_seen_in_tx(&tx, group, hdr.epoch, num_u32)?;
    if has_protected_primary_mark(&tx, group, num_u32)? {
        tx.commit()?;
        return Ok(unchanged_select(group, hdr.old_unread));
    }

    let new_unread =
        mark_primary_read_in_tx(&tx, group, &hdr, num_u32)?;
    let (memberships, sibs) =
        load_selected_memberships(&tx, group, &hdr, aid)?;
    let (xref, xref_aids) = propagate_selected_xref(&tx, aid, sibs)?;
    let pending = update_selected_read_all(
        &tx,
        &engine.global_marks,
        aid,
        &memberships,
    )?;

    tx.commit()?;
    apply_bulk_global_update(engine, pending);

    let unread_changed =
        new_unread != hdr.old_unread || !xref.is_empty();
    Ok(SelectArticleResult {
        group_id: group.get(),
        unread: new_unread,
        marked_read: true,
        unread_changed,
        xref,
        xref_aids,
    })
}

fn unchanged_select(
    group: GroupId,
    unread: i64,
) -> SelectArticleResult {
    SelectArticleResult {
        group_id: group.get(),
        unread,
        marked_read: false,
        unread_changed: false,
        xref: Vec::new(),
        xref_aids: Vec::new(),
    }
}

fn record_seen_in_tx(
    tx: &Transaction<'_>,
    group: GroupId,
    epoch: i64,
    num_u32: u32,
) -> Result<(), StoreError> {
    let (_, mut seen_ver, mut seen_bm) =
        load_group_mark_bitmap(tx, group.get(), ArticleMark::Seen)?;
    if seen_bm.insert(num_u32) {
        seen_ver += 1;
        write_group_mark_bitmap(
            tx,
            group.get(),
            ArticleMark::Seen,
            epoch,
            seen_ver,
            &seen_bm,
        )?;
    }
    Ok(())
}

fn has_protected_primary_mark(
    tx: &Transaction<'_>,
    group: GroupId,
    num_u32: u32,
) -> Result<bool, StoreError> {
    for kind in [
        ArticleMark::Ticked,
        ArticleMark::Dormant,
        ArticleMark::Expirable,
        ArticleMark::Killed,
    ] {
        let (_, _, bm) =
            load_group_mark_bitmap(tx, group.get(), kind)?;
        if bm.contains(num_u32) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn mark_primary_read_in_tx(
    tx: &Transaction<'_>,
    group: GroupId,
    hdr: &GroupMarkHeader,
    num_u32: u32,
) -> Result<i64, StoreError> {
    let (_, mut read_ver, mut read_bm) =
        load_group_mark_bitmap(tx, group.get(), ArticleMark::Read)?;
    if !read_bm.insert(num_u32) {
        return Ok(hdr.old_unread);
    }
    read_ver += 1;
    write_group_mark_bitmap(
        tx,
        group.get(),
        ArticleMark::Read,
        hdr.epoch,
        read_ver,
        &read_bm,
    )?;
    let nu = hdr.old_unread.saturating_sub(1);
    tx.execute(
        "UPDATE group_info SET unread = ?1 WHERE id = ?2",
        (nu, group.get()),
    )?;
    enqueue_flag_oplog_in_tx(
        tx,
        &FlagOplogTarget {
            group,
            epoch: hdr.epoch,
            base_modseq: hdr.highest_modseq,
            server_kind: &hdr.server_kind,
            server_config: &hdr.server_cfg,
        },
        OplogOp::AddFlags,
        "S",
        &[num_u32],
    )?;
    Ok(nu)
}

type SelectedMemberships =
    (Vec<(i64, u32)>, Vec<(i64, i64, i64, u32)>);

fn load_selected_memberships(
    tx: &Transaction<'_>,
    group: GroupId,
    hdr: &GroupMarkHeader,
    aid: u32,
) -> Result<SelectedMemberships, StoreError> {
    let mut memberships: Vec<(i64, u32)> = Vec::new();
    let mut sibs: Vec<(i64, i64, i64, u32)> = Vec::new();
    let propagates =
        MarksPropagation::for_server_kind(&hdr.server_kind)
            .propagates_read_across_groups();
    let mut stmt = tx.prepare_cached(concat!(
        "SELECT m.grp, f.epoch, m.artnum, f.server, f.unread ",
        "FROM group_article m ",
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
            && propagates
            && srv_i == hdr.server_id
        {
            sibs.push((grp_i, ep_i, unr_i, sn));
        }
    }
    Ok((memberships, sibs))
}

type SelectedXrefOut = (Vec<(i64, i64)>, Vec<(i64, Vec<u32>)>);

fn propagate_selected_xref(
    tx: &Transaction<'_>,
    aid: u32,
    sibs: Vec<(i64, i64, i64, u32)>,
) -> Result<SelectedXrefOut, StoreError> {
    let mut xref: Vec<(i64, i64)> = Vec::new();
    let mut xref_aids: Vec<(i64, Vec<u32>)> = Vec::new();
    for (sgrp, sepoch, sold_unread, sn) in sibs {
        let (_, mut sver, mut sbm) =
            load_group_mark_bitmap(tx, sgrp, ArticleMark::Read)?;
        let mut snew_unread = sold_unread;
        if sbm.insert(sn) {
            sver += 1;
            snew_unread = sold_unread.saturating_sub(1);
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
        xref_aids.push((sgrp, vec![aid]));
    }
    Ok((xref, xref_aids))
}

fn update_selected_read_all(
    tx: &Transaction<'_>,
    current: &GlobalMarks,
    aid: u32,
    memberships: &[(i64, u32)],
) -> Result<BulkGlobalUpdate, StoreError> {
    let mut all_read = !memberships.is_empty();
    for &(grp_i, sn) in memberships {
        let (_, _, bm) =
            load_group_mark_bitmap(tx, grp_i, ArticleMark::Read)?;
        if !bm.contains(sn) {
            all_read = false;
            break;
        }
    }
    let cur_all =
        current.bitmap(GlobalMarkKind::ReadAll).contains(aid);
    if all_read == cur_all {
        return Ok(BulkGlobalUpdate::Journal(Vec::new()));
    }
    let mut set_bms: [RoaringBitmap; 4] = Default::default();
    let mut clear_bms: [RoaringBitmap; 4] = Default::default();
    if all_read {
        set_bms[GlobalMarkKind::ReadAll as usize].insert(aid);
    } else {
        clear_bms[GlobalMarkKind::ReadAll as usize].insert(aid);
    }
    persist_bitmap_global_marks_in_tx(tx, current, set_bms, clear_bms)
}
