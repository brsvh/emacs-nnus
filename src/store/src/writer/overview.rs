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

//! Batched overview import, group membership mutations, and
//! forgotten-header restoration.

use std::collections::{HashMap, HashSet};

use nnus_core::{Aid, Epoch, GroupId, ServerId, now_unix_secs};
use roaring::RoaringBitmap;
use rusqlite::OptionalExtension;

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::group::ensure_group_in_tx;
use super::marks_global::{
    alloc_seq, enqueue_group_reindex_in_tx, next_index_seq_in_tx,
    recalc_global_marks_in_tx, write_group_mark_bitmap,
    write_sync_range_bitmap,
};
use super::types::{ImportBatchResult, OverviewRow};
use crate::StoreError;
use crate::marks::{ArticleMark, GlobalMarkKind, SyncRange};
use crate::recovery::{
    compute_group_unread, load_group_mark_bitmap,
    load_sync_range_bitmap,
};
use crate::state::{
    ArticleState, XFLAG_FORGOTTEN, XFLAG_REMOTE_ABSENT,
};

impl StoreWriter {
    /// Import a batch of overview rows in a single SQLite tx.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn import_overviews(
        &self,
        server: ServerId,
        rows: Vec<OverviewRow>,
    ) -> Result<ImportBatchResult, StoreError> {
        self.call(|reply| WriteCmd::ImportOverviews {
            server,
            rows,
            reply,
        })
    }

    /// Insert a single `group_article` row for an existing `aid` and
    /// run `recalc_global_marks`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn add_group_article(
        &self,
        group: GroupId,
        epoch: Epoch,
        num: u32,
        aid: Aid,
        sflags: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::AddGroupArticle {
            group,
            epoch,
            num,
            aid,
            sflags,
            reply,
        })
    }

    /// Delete `group_article` rows in `(group, epoch, nums)` and run
    /// `recalc_global_marks` for all affected `aid`s.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn delete_group_articles(
        &self,
        group: GroupId,
        epoch: Epoch,
        nums: Vec<u32>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::DeleteGroupArticles {
            group,
            epoch,
            nums,
            reply,
        })
    }

    /// Insert a `article` row using an explicit `mid_h` while still
    /// enforcing the single-writer `(mid_h, mid)` deduplication rule.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn insert_message_with_hash(
        &self,
        mid_h: i64,
        mid: &str,
        subject: Option<&str>,
        author: Option<&str>,
        date: Option<i64>,
        state: i64,
    ) -> Result<Aid, StoreError> {
        self.call(|reply| WriteCmd::InsertMessageExplicitHash {
            mid_h,
            mid: mid.to_owned(),
            subject: subject.map(str::to_owned),
            author: author.map(str::to_owned),
            date,
            state,
            reply,
        })
    }

    /// Attach an IMAP/Gmail keyword to `(group, epoch, num)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn add_group_article_keyword(
        &self,
        server: ServerId,
        group: GroupId,
        epoch: Epoch,
        num: u32,
        keyword: &str,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::AddGroupArticleKeyword {
            server,
            group,
            epoch,
            num,
            keyword: keyword.to_owned(),
            reply,
        })
    }
}

impl WriterEngine {
    pub(super) fn import_overviews(
        &mut self,
        server: ServerId,
        rows: &[OverviewRow],
    ) -> Result<ImportBatchResult, StoreError> {
        if rows.is_empty() {
            return Ok(ImportBatchResult::default());
        }

        let now = now_unix_secs();
        let tx = self.conn.transaction()?;
        let mut group_cache: HashMap<String, (i64, i64)> =
            HashMap::new();
        let mut group_added_nums: HashMap<i64, (i64, Vec<u32>)> =
            HashMap::new();
        let mut group_new_unread: HashMap<i64, i64> = HashMap::new();
        let mut group_sflags: HashMap<
            (i64, ArticleMark),
            (i64, Vec<u32>),
        > = HashMap::new();
        let mut affected_aids: HashSet<i64> = HashSet::new();
        let read_all_bm =
            self.global_marks.bitmap(GlobalMarkKind::ReadAll);

        let mut messages_inserted = 0usize;
        let mut group_articles_inserted = 0usize;
        let mut next_aid: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), 0) + 1 FROM article",
            [],
            |r| r.get(0),
        )?;
        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;

        {
            let mut group_existing_marks: HashMap<
                i64,
                (RoaringBitmap, RoaringBitmap, RoaringBitmap),
            > = HashMap::new();
            let mut sel_msg = tx.prepare_cached(concat!(
                "SELECT id, state, xflags FROM article ",
                "WHERE mid_h = ?1 AND mid = ?2"
            ))?;
            let mut upg_sparse = tx.prepare_cached(concat!(
                "UPDATE article SET ",
                "state = ?1, ",
                "xflags = xflags & ?2, ",
                "thread_flags = thread_flags | ?3, ",
                "date = ?4, arrived = ?5, bytes = ?6, ",
                "lines = ?7, subj_h = ?8, subject = ?9, ",
                "author = ?10, refs = ?11 ",
                "WHERE id = ?12 AND state = ?13"
            ))?;
            let mut restore_forgotten =
                tx.prepare_cached(concat!(
                    "UPDATE article SET ",
                    "xflags = xflags & ?1, ",
                    "thread_flags = thread_flags | ?2, ",
                    "date = COALESCE(?3, date), ",
                    "bytes = COALESCE(?4, bytes), ",
                    "lines = COALESCE(?5, lines), ",
                    "subj_h = ?6, subject = ?7, ",
                    "author = ?8, refs = ?9 ",
                    "WHERE id = ?10 AND state = ?11 ",
                    "AND (xflags & ?12) <> 0"
                ))?;
            let mut ins_msg = tx.prepare_cached(concat!(
                "INSERT INTO article(",
                "id, mid_h, state, xflags, thread_flags, date, ",
                "arrived, root, bytes, lines, subj_h, mid, subject, ",
                "author, refs",
                ") VALUES (",
                "?1, ?2, 1, 0, ?3, ?4, ?5, ?1, ?6, ?7, ?8, ?9, ",
                "?10, ?11, ?12",
                ")"
            ))?;
            let mut ins_iq = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, ?3)"
            ))?;
            let mut ins_mem = tx.prepare_cached(concat!(
                "INSERT OR IGNORE INTO group_article(",
                "grp, epoch, artnum, aid, sflags",
                ") VALUES (?1, ?2, ?3, ?4, ?5)"
            ))?;

            for row in rows {
                let (group_id, epoch) = if let Some(&pair) =
                    group_cache.get(&row.group_name)
                {
                    pair
                } else {
                    let gid = ensure_group_in_tx(
                        &tx,
                        server.get(),
                        &row.group_name,
                        0,
                    )?;
                    let ep: i64 = tx.query_row(
                        "SELECT epoch FROM group_info WHERE id = ?1",
                        [gid],
                        |r| r.get(0),
                    )?;
                    group_cache
                        .insert(row.group_name.clone(), (gid, ep));
                    (gid, ep)
                };

                let existing: Option<(i64, i64, i64)> = sel_msg
                    .query_row((row.mid_h, &row.mid), |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .optional()?;

                let malformed_bit: i64 =
                    if row.refs_malformed { 1 << 3 } else { 0 };
                let clr_remote_absent = !XFLAG_REMOTE_ABSENT;
                let clr_forgotten = !XFLAG_FORGOTTEN;
                let sparse_st = ArticleState::Sparse.as_i64();
                let overview_st = ArticleState::Overview.as_i64();
                let existed = existing.is_some();
                let (aid, post_mem_iq_state) = match existing {
                    Some((id, st, _)) if st == sparse_st => {
                        upg_sparse.execute((
                            overview_st,
                            clr_remote_absent,
                            malformed_bit,
                            row.date,
                            now,
                            row.bytes,
                            row.lines,
                            row.subj_h,
                            &row.subject,
                            &row.author,
                            row.refs.as_deref(),
                            id,
                            sparse_st,
                        ))?;
                        ins_iq.execute((
                            alloc_seq(&mut next_iq),
                            id,
                            1i64,
                        ))?;
                        messages_inserted += 1;
                        (id, None)
                    }
                    Some((id, st, xflags))
                        if st == overview_st
                            && (xflags & XFLAG_FORGOTTEN) != 0 =>
                    {
                        restore_forgotten.execute((
                            clr_forgotten,
                            malformed_bit,
                            row.date,
                            row.bytes,
                            row.lines,
                            row.subj_h,
                            &row.subject,
                            &row.author,
                            row.refs.as_deref(),
                            id,
                            overview_st,
                            XFLAG_FORGOTTEN,
                        ))?;
                        ins_iq.execute((
                            alloc_seq(&mut next_iq),
                            id,
                            1i64,
                        ))?;
                        (id, None)
                    }
                    Some((id, st, _)) => (id, Some(st)),
                    None => {
                        let assigned = next_aid;
                        if u32::try_from(assigned).is_err() {
                            return Err(StoreError::InvalidInput(
                                format!(
                                    "aid {assigned} exceeds u32::MAX"
                                ),
                            ));
                        }
                        next_aid += 1;
                        ins_msg.execute((
                            assigned,
                            row.mid_h,
                            malformed_bit,
                            row.date,
                            now,
                            row.bytes,
                            row.lines,
                            row.subj_h,
                            &row.mid,
                            &row.subject,
                            &row.author,
                            row.refs.as_deref(),
                        ))?;
                        ins_iq.execute((
                            alloc_seq(&mut next_iq),
                            assigned,
                            1i64,
                        ))?;
                        messages_inserted += 1;
                        (assigned, None)
                    }
                };

                let inserted = ins_mem.execute((
                    group_id,
                    epoch,
                    i64::from(row.artnum),
                    aid,
                    row.sflags,
                ))?;
                if inserted > 0 {
                    if let Some(st) = post_mem_iq_state
                        && st >= 1
                    {
                        let op: i64 = if st >= 2 { 2 } else { 1 };
                        ins_iq.execute((
                            alloc_seq(&mut next_iq),
                            aid,
                            op,
                        ))?;
                    }
                    group_articles_inserted += 1;
                    group_added_nums
                        .entry(group_id)
                        .or_insert_with(|| (epoch, Vec::new()))
                        .1
                        .push(row.artnum);
                    if let std::collections::hash_map::Entry::Vacant(
                        entry,
                    ) = group_existing_marks.entry(group_id)
                    {
                        let (_, _, rbm) = load_group_mark_bitmap(
                            &tx,
                            group_id,
                            ArticleMark::Read,
                        )?;
                        let (_, _, tbm) = load_group_mark_bitmap(
                            &tx,
                            group_id,
                            ArticleMark::Ticked,
                        )?;
                        let (_, _, dbm) = load_group_mark_bitmap(
                            &tx,
                            group_id,
                            ArticleMark::Dormant,
                        )?;
                        entry.insert((rbm, tbm, dbm));
                    }
                    let (pre_read, pre_tick, pre_dorm) =
                        group_existing_marks.get(&group_id).map_or(
                            (false, false, false),
                            |(r, t, d)| {
                                (
                                    r.contains(row.artnum),
                                    t.contains(row.artnum),
                                    d.contains(row.artnum),
                                )
                            },
                        );
                    let seen = (row.sflags & 1) != 0;
                    let flagged = (row.sflags & 4) != 0;
                    if seen {
                        group_sflags
                            .entry((group_id, ArticleMark::Read))
                            .or_insert_with(|| (epoch, Vec::new()))
                            .1
                            .push(row.artnum);
                    } else if !pre_read {
                        *group_new_unread
                            .entry(group_id)
                            .or_insert(0) += 1;
                    }
                    if flagged {
                        group_sflags
                            .entry((group_id, ArticleMark::Ticked))
                            .or_insert_with(|| (epoch, Vec::new()))
                            .1
                            .push(row.artnum);
                    }
                    let may_clear_read_all = existed
                        && (u32::try_from(aid).is_ok_and(|id| {
                            read_all_bm.contains(id)
                        }) || affected_aids.contains(&aid));
                    if may_clear_read_all
                        || seen
                        || flagged
                        || pre_read
                        || pre_tick
                        || pre_dorm
                    {
                        affected_aids.insert(aid);
                    }
                }
            }
        }

        // Update sync ranges (OvSynced), user marks (sflags), and
        // group metadata.
        for (&group_id, (epoch, nums)) in &group_added_nums {
            let mut min_n = u32::MAX;
            let mut max_n = 0u32;
            let (_, mut ver, mut ov_bm) = load_sync_range_bitmap(
                &tx,
                group_id,
                SyncRange::OvSynced,
            )?;
            for &n in nums {
                min_n = min_n.min(n);
                max_n = max_n.max(n);
                ov_bm.insert(n);
            }
            ver += 1;
            write_sync_range_bitmap(
                &tx,
                group_id,
                SyncRange::OvSynced,
                *epoch,
                ver,
                &ov_bm,
            )?;

            let add_unread =
                group_new_unread.get(&group_id).copied().unwrap_or(0);
            tx.execute(
                concat!(
                    "UPDATE group_info SET ",
                    "ov_low = CASE WHEN ov_low IS NULL ",
                    "OR ?1 < ov_low THEN ?1 ELSE ov_low END, ",
                    "ov_high = CASE WHEN ?2 > ov_high ",
                    "THEN ?2 ELSE ov_high END, ",
                    "unread = unread + ?3 WHERE id = ?4",
                ),
                (
                    i64::from(min_n),
                    i64::from(max_n),
                    add_unread,
                    group_id,
                ),
            )?;
        }

        for ((group_id, kind), (epoch, nums)) in group_sflags {
            let (_, mut ver, mut bm) =
                load_group_mark_bitmap(&tx, group_id, kind)?;
            for n in nums {
                bm.insert(n);
            }
            ver += 1;
            write_group_mark_bitmap(
                &tx, group_id, kind, epoch, ver, &bm,
            )?;
        }

        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected_aids,
        )?;
        tx.commit()?;
        self.next_index_seq = next_iq;
        self.apply_pending_global_marks(pending);

        Ok(ImportBatchResult {
            rows_processed: rows.len(),
            messages_inserted,
            group_articles_inserted,
        })
    }

    pub(super) fn add_group_article(
        &mut self,
        group: GroupId,
        epoch: Epoch,
        num: u32,
        aid: Aid,
        sflags: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let active_epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let displaced_aid: Option<i64> = tx
            .query_row(
                concat!(
                    "SELECT aid FROM group_article ",
                    "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
                ),
                (group.get(), epoch.get(), i64::from(num)),
                |r| r.get(0),
            )
            .optional()?;

        tx.execute(
            concat!(
                "INSERT INTO group_article(",
                "grp, epoch, artnum, aid, sflags",
                ") VALUES (?1, ?2, ?3, ?4, ?5) ",
                "ON CONFLICT(grp, epoch, artnum) DO UPDATE SET ",
                "aid = excluded.aid, sflags = excluded.sflags",
            ),
            (
                group.get(),
                epoch.get(),
                i64::from(num),
                aid.get(),
                sflags,
            ),
        )?;

        let displaced =
            displaced_aid.is_some_and(|prev| prev != aid.get());
        if displaced {
            tx.execute(
                concat!(
                    "DELETE FROM group_article_kw ",
                    "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
                ),
                (group.get(), epoch.get(), i64::from(num)),
            )?;
        }

        if epoch.get() == active_epoch {
            if displaced {
                for mk in ArticleMark::ALL {
                    let (_, mut ver, mut bm) =
                        load_group_mark_bitmap(&tx, group.get(), mk)?;
                    if bm.remove(num) {
                        ver += 1;
                        write_group_mark_bitmap(
                            &tx,
                            group.get(),
                            mk,
                            active_epoch,
                            ver,
                            &bm,
                        )?;
                    }
                }
            }
            if (sflags & 1) != 0 {
                let (_, mut ver, mut bm) = load_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Read,
                )?;
                bm.insert(num);
                ver += 1;
                write_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Read,
                    active_epoch,
                    ver,
                    &bm,
                )?;
            }
            if (sflags & 4) != 0 {
                let (_, mut ver, mut bm) = load_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Ticked,
                )?;
                bm.insert(num);
                ver += 1;
                write_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Ticked,
                    active_epoch,
                    ver,
                    &bm,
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
                active_epoch,
                &read_bm,
            )?;
            tx.execute(
                "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                (unread, group.get()),
            )?;
        }

        let mut affected = HashSet::new();
        affected.insert(aid.get());
        if let Some(prev) = displaced_aid {
            affected.insert(prev);
        }
        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;
        enqueue_group_reindex_in_tx(&tx, &affected, &mut next_iq)?;
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.next_index_seq = next_iq;
        self.apply_pending_global_marks(pending);
        Ok(())
    }

    pub(super) fn delete_group_articles(
        &mut self,
        group: GroupId,
        epoch: Epoch,
        nums: &[u32],
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        let active_epoch: i64 = tx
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
        let mut deleted = 0usize;
        {
            let mut sel = tx.prepare_cached(concat!(
                "SELECT aid FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
            ))?;
            let mut del = tx.prepare_cached(concat!(
                "DELETE FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
            ))?;
            let mut del_kw = tx.prepare_cached(concat!(
                "DELETE FROM group_article_kw ",
                "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
            ))?;
            for &n in nums {
                if let Some(aid) = sel
                    .query_row(
                        (group.get(), epoch.get(), i64::from(n)),
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
                {
                    affected.insert(aid);
                }
                let _ = del_kw.execute((
                    group.get(),
                    epoch.get(),
                    i64::from(n),
                ))?;
                deleted += del.execute((
                    group.get(),
                    epoch.get(),
                    i64::from(n),
                ))?;
            }
        }

        if epoch.get() == active_epoch {
            let (_, _, read_bm) = load_group_mark_bitmap(
                &tx,
                group.get(),
                ArticleMark::Read,
            )?;
            let unread = compute_group_unread(
                &tx,
                group.get(),
                active_epoch,
                &read_bm,
            )?;
            tx.execute(
                "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                (unread, group.get()),
            )?;
        }

        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;
        enqueue_group_reindex_in_tx(&tx, &affected, &mut next_iq)?;
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.next_index_seq = next_iq;
        self.apply_pending_global_marks(pending);
        Ok(deleted)
    }

    pub(super) fn insert_message_with_hash(
        &mut self,
        mid_h: i64,
        mid: &str,
        subject: Option<&str>,
        author: Option<&str>,
        date: Option<i64>,
        state: i64,
    ) -> Result<Aid, StoreError> {
        let tx = self.conn.transaction()?;
        let existing: Option<i64> = tx
            .query_row(
                concat!(
                    "SELECT id FROM article ",
                    "WHERE mid_h = ?1 AND mid = ?2",
                ),
                (mid_h, mid),
                |r| r.get(0),
            )
            .optional()?;
        let aid = if let Some(id) = existing {
            id
        } else {
            tx.execute(
                concat!(
                    "INSERT INTO article(",
                    "mid_h, state, date, arrived, mid, subject, ",
                    "author) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                ),
                (
                    mid_h,
                    state,
                    date,
                    now_unix_secs(),
                    mid,
                    subject,
                    author,
                ),
            )?;
            let new_id = tx.last_insert_rowid();
            if u32::try_from(new_id).is_err() {
                return Err(StoreError::InvalidInput(format!(
                    "aid {new_id} exceeds u32::MAX"
                )));
            }
            tx.execute(
                "UPDATE article SET root = ?1 WHERE id = ?1",
                [new_id],
            )?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            if state >= 1 {
                tx.execute(
                    concat!(
                        "INSERT INTO index_queue(seq, aid, op) ",
                        "VALUES (?1, ?2, 1)"
                    ),
                    (alloc_seq(&mut next_iq), new_id),
                )?;
                self.next_index_seq = next_iq;
            }
            new_id
        };

        let mut affected = HashSet::new();
        if state == ArticleState::Persistent.as_i64() {
            affected.insert(aid);
        }
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(Aid::new(aid))
    }

    pub(super) fn add_group_article_keyword(
        &mut self,
        server: ServerId,
        group: GroupId,
        epoch: Epoch,
        num: u32,
        keyword: &str,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            concat!(
                "INSERT OR IGNORE INTO keyword(server, name) ",
                "VALUES (?1, ?2)"
            ),
            (server.get(), keyword),
        )?;
        let kw_id: i64 = tx.query_row(
            "SELECT id FROM keyword WHERE server = ?1 AND name = ?2",
            (server.get(), keyword),
            |r| r.get(0),
        )?;
        tx.execute(
            concat!(
                "INSERT OR IGNORE INTO group_article_kw(",
                "grp, epoch, artnum, kw",
                ") VALUES (?1, ?2, ?3, ?4)"
            ),
            (group.get(), epoch.get(), i64::from(num), kw_id),
        )?;
        tx.commit()?;
        Ok(())
    }
}
