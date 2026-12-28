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

//! Article pack migration, body expiry, and header forgetting.

use std::collections::HashSet;

use nnus_core::Aid;
use rusqlite::OptionalExtension;

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::marks_global::{
    alloc_seq, next_index_seq_in_tx, recalc_global_marks_in_tx,
};
use super::pack::upsert_pack_in_tx;
use super::types::{
    ArticleLocMigration, ExpireBodyItem, OverviewRow,
    TargetPackUpdate,
};
use crate::StoreError;
use crate::hash::{mid_hash, normalize_mid};
use crate::marks::GlobalMarkKind;
use crate::state::{
    ArticleState, XFLAG_FORGOTTEN, XFLAG_REMOTE_ABSENT,
};

impl StoreWriter {
    /// Atomically commit cross-pool migration (persist, unpersist, or
    /// pack compaction) after destination pack frames are durably
    /// flushed via `fdatasync`.
    ///
    /// Updates destination and source pack counters, `article.loc`
    /// and `article.state`, optional `index_queue`, and global marks
    /// in a single SQLite transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn migrate_article_locs(
        &self,
        updates: Vec<ArticleLocMigration>,
        target_pack: TargetPackUpdate,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::MigrateArticleLocs {
            updates,
            target_pack,
            reply,
        })
    }

    /// Expire cached article bodies (`Fetched -> Overview`) in one
    /// atomic transaction without modifying `mark` or `sync_range`
    /// bitmaps.
    ///
    /// Preserves `article.mime_class`, skips any article protected by
    /// `Persistent`/`Ticked`/`Dormant`, decrements source pack live
    /// counters, and enqueues `index_queue(op = 3)`.  When an article
    /// also has a live `maildir_entry` row (cross-protocol duplicate
    /// `Message-ID`), `article.loc` is cleared and cache pack
    /// counters are decremented while preserving `article.state =
    /// Fetched` and keeping the full-text body indexed.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn expire_article_bodies(
        &self,
        items: Vec<ExpireBodyItem>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::ExpireArticleBodies {
            items,
            reply,
        })
    }

    /// Release `Pool::Persistent` copies of articles backed by a live
    /// `maildir_entry` (`Persistent -> Fetched`, `article.loc =
    /// NULL`) without copying bytes into `Pool::Cache`, decrementing
    /// persistent pack live counters and updating
    /// `global_marks[Persistent]`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn release_persistent_to_maildir(
        &self,
        items: Vec<ExpireBodyItem>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::ReleasePersistentToMaildir {
            items,
            reply,
        })
    }

    /// Transition unprotected `Overview` articles to `Forgotten`
    /// (`subject/author/refs/extra = NULL`, `XFLAG_FORGOTTEN`)
    /// while preserving `mid_h`, `mid`, `parent`, `root`,
    /// `group_article`, `mark`, and `sync_range[ov_synced]`, and
    /// enqueuing `index_queue(op = 4)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn forget_article_headers(
        &self,
        aids: Vec<Aid>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::ForgetArticleHeaders {
            aids,
            reply,
        })
    }

    /// Restore `xflags.forgotten` headers from re-fetched overviews,
    /// clearing `bit 2` and enqueuing `index_queue(op = 1)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn restore_forgotten_overviews(
        &self,
        rows: Vec<OverviewRow>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::RestoreForgottenOverviews {
            rows,
            reply,
        })
    }

    /// Batch-ensure sparse (`ArticleState::Sparse`) rows exist for
    /// every normalized `Message-ID` in `mids` (setting `root = id`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn ensure_sparse(
        &self,
        mids: Vec<String>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::EnsureSparse { mids, reply })
    }
}

impl WriterEngine {
    pub(super) fn migrate_article_locs(
        &mut self,
        updates: &[ArticleLocMigration],
        target_pack: &TargetPackUpdate,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        match target_pack {
            TargetPackUpdate::Upsert(meta) => {
                upsert_pack_in_tx(&tx, meta)?;
            }
            TargetPackUpdate::AppendDelta {
                pack_id,
                added_frames,
                added_live_bytes,
                total_bytes,
                state,
                sealed,
            } => {
                tx.execute(
                    concat!(
                        "UPDATE pack SET ",
                        "frames = frames + ?1, ",
                        "bytes = ?2, ",
                        "live_frames = live_frames + ?1, ",
                        "live_bytes = live_bytes + ?3, ",
                        "state = ?4, ",
                        "sealed = COALESCE(?5, sealed) ",
                        "WHERE id = ?6"
                    ),
                    (
                        *added_frames,
                        *total_bytes,
                        *added_live_bytes,
                        *state,
                        *sealed,
                        i64::from(pack_id.get()),
                    ),
                )?;
            }
            TargetPackUpdate::None => {}
        }

        let mut migrated = 0usize;
        let mut affected = HashSet::new();
        {
            let mut cur_stmt = tx.prepare_cached(
                "SELECT loc FROM article WHERE id = ?1",
            )?;
            let mut dec_pack = tx.prepare_cached(concat!(
                "UPDATE pack SET ",
                "live_frames = MAX(0, live_frames - 1), ",
                "live_bytes = MAX(0, live_bytes - ?1) ",
                "WHERE id = ?2"
            ))?;
            let mut upd_art = tx.prepare_cached(concat!(
                "UPDATE article SET ",
                "loc = ?1, state = ?2, ",
                "body_h = COALESCE(?3, body_h), ",
                "bytes = COALESCE(?4, bytes), ",
                "mime_class = COALESCE(?5, mime_class), ",
                "extra = COALESCE(?6, extra), ",
                "xflags = (xflags & ?7) ",
                "WHERE id = ?8"
            ))?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            let mut ins_idx = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, ?3)"
            ))?;

            for item in updates {
                let current_loc: Option<i64> = cur_stmt
                    .query_row([item.aid.get()], |r| r.get(0))
                    .optional()?
                    .flatten();

                if let Some(old_loc) = item.old_loc
                    && current_loc == Some(old_loc.as_raw())
                {
                    dec_pack.execute((
                        item.old_comp_bytes.max(0),
                        i64::from(old_loc.pack_id().get()),
                    ))?;
                }

                let mask = if item.clear_forgotten {
                    !(XFLAG_REMOTE_ABSENT | XFLAG_FORGOTTEN)
                } else {
                    !XFLAG_REMOTE_ABSENT
                };
                let body_h_slice =
                    item.new_body_h.as_ref().map(|b| b.as_slice());
                let changed = upd_art.execute((
                    item.new_loc.as_raw(),
                    item.new_state.as_i64(),
                    body_h_slice,
                    item.new_bytes,
                    item.new_mime_class,
                    item.new_extra.as_deref(),
                    mask,
                    item.aid.get(),
                ))?;
                if changed > 0 {
                    migrated += 1;
                    affected.insert(item.aid.get());
                    if let Some(op) = item.index_op {
                        ins_idx.execute((
                            alloc_seq(&mut next_iq),
                            item.aid.get(),
                            op,
                        ))?;
                    }
                }
            }
            self.next_index_seq = next_iq;
        }

        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(migrated)
    }

    pub(super) fn expire_article_bodies(
        &mut self,
        items: &[ExpireBodyItem],
    ) -> Result<usize, StoreError> {
        if items.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut expired = 0usize;
        let fetched_st = ArticleState::Fetched.as_i64();
        let overview_st = ArticleState::Overview.as_i64();
        {
            let mut has_md = tx.prepare_cached(
                "SELECT 1 FROM maildir_entry WHERE aid = ?1 LIMIT 1",
            )?;
            let mut upd_art = tx.prepare_cached(concat!(
                "UPDATE article SET loc = NULL, state = ?1 ",
                "WHERE id = ?2 AND state = ?3 AND loc = ?4"
            ))?;
            let mut clr_loc_only = tx.prepare_cached(concat!(
                "UPDATE article SET loc = NULL ",
                "WHERE id = ?1 AND state = ?2 AND loc = ?3"
            ))?;
            let mut dec_pack = tx.prepare_cached(concat!(
                "UPDATE pack SET ",
                "live_frames = MAX(0, live_frames - 1), ",
                "live_bytes = MAX(0, live_bytes - ?1) ",
                "WHERE id = ?2"
            ))?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            let mut ins_idx = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, 3)"
            ))?;

            for item in items {
                let Ok(aid_u32) = u32::try_from(item.aid.get())
                else {
                    continue;
                };
                if self
                    .global_marks
                    .bitmap(GlobalMarkKind::Persistent)
                    .contains(aid_u32)
                    || self
                        .global_marks
                        .bitmap(GlobalMarkKind::TickedAny)
                        .contains(aid_u32)
                    || self
                        .global_marks
                        .bitmap(GlobalMarkKind::DormantAny)
                        .contains(aid_u32)
                {
                    continue;
                }
                let backed_by_maildir = has_md
                    .query_row([item.aid.get()], |_| Ok(true))
                    .optional()?
                    .unwrap_or(false);
                if backed_by_maildir {
                    let changed = clr_loc_only.execute((
                        item.aid.get(),
                        fetched_st,
                        item.old_loc.as_raw(),
                    ))?;
                    if changed > 0 {
                        dec_pack.execute((
                            item.comp_bytes.max(0),
                            i64::from(item.old_loc.pack_id().get()),
                        ))?;
                        expired += 1;
                    }
                    continue;
                }
                let changed = upd_art.execute((
                    overview_st,
                    item.aid.get(),
                    fetched_st,
                    item.old_loc.as_raw(),
                ))?;
                if changed > 0 {
                    dec_pack.execute((
                        item.comp_bytes.max(0),
                        i64::from(item.old_loc.pack_id().get()),
                    ))?;
                    ins_idx.execute((
                        alloc_seq(&mut next_iq),
                        item.aid.get(),
                    ))?;
                    expired += 1;
                }
            }
            self.next_index_seq = next_iq;
        }
        tx.commit()?;
        Ok(expired)
    }

    pub(super) fn release_persistent_to_maildir(
        &mut self,
        items: &[ExpireBodyItem],
    ) -> Result<usize, StoreError> {
        if items.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut released = 0usize;
        let mut affected = HashSet::new();
        let fetched_st = ArticleState::Fetched.as_i64();
        let persistent_st = ArticleState::Persistent.as_i64();
        {
            let mut has_md = tx.prepare_cached(
                "SELECT 1 FROM maildir_entry WHERE aid = ?1 LIMIT 1",
            )?;
            let mut upd_art = tx.prepare_cached(concat!(
                "UPDATE article SET loc = NULL, state = ?1 ",
                "WHERE id = ?2 AND state = ?3 AND loc = ?4"
            ))?;
            let mut dec_pack = tx.prepare_cached(concat!(
                "UPDATE pack SET ",
                "live_frames = MAX(0, live_frames - 1), ",
                "live_bytes = MAX(0, live_bytes - ?1) ",
                "WHERE id = ?2"
            ))?;

            for item in items {
                let backed_by_maildir = has_md
                    .query_row([item.aid.get()], |_| Ok(true))
                    .optional()?
                    .unwrap_or(false);
                if !backed_by_maildir {
                    continue;
                }
                let changed = upd_art.execute((
                    fetched_st,
                    item.aid.get(),
                    persistent_st,
                    item.old_loc.as_raw(),
                ))?;
                if changed > 0 {
                    dec_pack.execute((
                        item.comp_bytes.max(0),
                        i64::from(item.old_loc.pack_id().get()),
                    ))?;
                    affected.insert(item.aid.get());
                    released += 1;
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
        Ok(released)
    }

    pub(super) fn forget_article_headers(
        &mut self,
        aids: &[Aid],
    ) -> Result<usize, StoreError> {
        if aids.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut forgotten = 0usize;
        let overview_st = ArticleState::Overview.as_i64();
        {
            let mut upd = tx.prepare_cached(concat!(
                "UPDATE article SET ",
                "subject = NULL, author = NULL, ",
                "refs = NULL, extra = NULL, ",
                "xflags = xflags | ?1 ",
                "WHERE id = ?2 AND state = ?3 ",
                "AND (xflags & ?1) = 0 ",
                "AND NOT EXISTS (",
                "  SELECT 1 FROM maildir_entry me ",
                "  WHERE me.aid = article.id",
                ")"
            ))?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            let mut ins_idx = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, 4)"
            ))?;
            for &aid in aids {
                let Ok(aid_u32) = u32::try_from(aid.get()) else {
                    continue;
                };
                if self
                    .global_marks
                    .bitmap(GlobalMarkKind::Persistent)
                    .contains(aid_u32)
                    || self
                        .global_marks
                        .bitmap(GlobalMarkKind::TickedAny)
                        .contains(aid_u32)
                    || self
                        .global_marks
                        .bitmap(GlobalMarkKind::DormantAny)
                        .contains(aid_u32)
                {
                    continue;
                }
                let changed = upd.execute((
                    XFLAG_FORGOTTEN,
                    aid.get(),
                    overview_st,
                ))?;
                if changed > 0 {
                    ins_idx.execute((
                        alloc_seq(&mut next_iq),
                        aid.get(),
                    ))?;
                    forgotten += 1;
                }
            }
            self.next_index_seq = next_iq;
        }
        tx.commit()?;
        Ok(forgotten)
    }

    pub(super) fn restore_forgotten_overviews(
        &mut self,
        rows: &[OverviewRow],
    ) -> Result<usize, StoreError> {
        if rows.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut restored = 0usize;
        {
            let mut sel = tx.prepare_cached(concat!(
                "SELECT id, state, xflags FROM article ",
                "WHERE mid_h = ?1 AND mid = ?2"
            ))?;
            let mut upd = tx.prepare_cached(concat!(
                "UPDATE article SET ",
                "xflags = xflags & ?1, ",
                "thread_flags = thread_flags | ?2, ",
                "date = COALESCE(?3, date), ",
                "bytes = COALESCE(?4, bytes), ",
                "lines = COALESCE(?5, lines), ",
                "subj_h = ?6, subject = ?7, author = ?8, refs = ?9 ",
                "WHERE id = ?10 AND state = ?11"
            ))?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            let mut ins_iq = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, 1)"
            ))?;
            let clr_forgotten = !XFLAG_FORGOTTEN;
            let overview_st = ArticleState::Overview.as_i64();
            for row in rows {
                let found: Option<(i64, i64, i64)> = sel
                    .query_row((row.mid_h, &row.mid), |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .optional()?;
                if let Some((aid, state, xflags)) = found
                    && state == overview_st
                    && (xflags & XFLAG_FORGOTTEN) != 0
                {
                    let malformed_bit: i64 =
                        if row.refs_malformed { 1 << 3 } else { 0 };
                    let n = upd.execute((
                        clr_forgotten,
                        malformed_bit,
                        row.date,
                        row.bytes,
                        row.lines,
                        row.subj_h,
                        &row.subject,
                        &row.author,
                        row.refs.as_deref(),
                        aid,
                        overview_st,
                    ))?;
                    if n > 0 {
                        ins_iq.execute((
                            alloc_seq(&mut next_iq),
                            aid,
                        ))?;
                        restored += 1;
                    }
                }
            }
            self.next_index_seq = next_iq;
        }
        tx.commit()?;
        Ok(restored)
    }

    pub(super) fn ensure_sparse(
        &mut self,
        mids: &[String],
    ) -> Result<usize, StoreError> {
        if mids.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut next_aid: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), 0) + 1 FROM article",
            [],
            |r| r.get(0),
        )?;
        let mut inserted = 0usize;
        {
            let mut sel = tx.prepare_cached(concat!(
                "SELECT id FROM article ",
                "WHERE mid_h = ?1 AND mid = ?2"
            ))?;
            let mut ins = tx.prepare_cached(concat!(
                "INSERT INTO article(",
                "id, mid_h, state, xflags, thread_flags, root, mid",
                ") VALUES (?1, ?2, 0, 0, 0, ?1, ?3)"
            ))?;
            for mid in mids {
                let norm = normalize_mid(mid);
                if norm.is_empty() {
                    continue;
                }
                let mh = mid_hash(norm);
                let exists = sel
                    .query_row((mh, norm), |r| r.get::<_, i64>(0))
                    .optional()?;
                if exists.is_none() {
                    let aid = next_aid;
                    next_aid += 1;
                    ins.execute((aid, mh, norm))?;
                    inserted += 1;
                }
            }
        }
        tx.commit()?;
        Ok(inserted)
    }
}
