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

mod batch;
mod select;

use std::collections::HashSet;

use nnus_core::{Aid, GroupId};
use roaring::RoaringBitmap;
use rusqlite::OptionalExtension;

use self::batch::apply_mark_batch_engine;
use self::select::mark_article_selected_engine;
use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::marks_global::{
    apply_marks_in_tx, recalc_global_marks_in_tx,
    write_group_mark_bitmap,
};
use super::types::{
    MarkBatchResult, MarkUpdateResult, SelectArticleResult,
};
use crate::StoreError;
use crate::marks::{ArticleMark, MarkAction, MarkOp};
use crate::recovery::load_group_mark_bitmap;
use crate::state::ArticleState;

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
        apply_mark_batch_engine(self, group, aids, action)
    }

    pub(super) fn mark_article_selected(
        &mut self,
        group: GroupId,
        aid: u32,
    ) -> Result<SelectArticleResult, StoreError> {
        mark_article_selected_engine(self, group, aid)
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
