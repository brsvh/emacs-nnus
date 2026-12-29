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

//! Transactional writable group lifecycle (`rename`, `delete`) and
//! article transfer, import, and removal operations.

use std::collections::HashSet;

use nnus_core::{Aid, Epoch, GroupId, PackLoc, now_unix_secs};
use rusqlite::{OptionalExtension, Transaction};

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::marks_global::{
    alloc_seq, enqueue_group_reindex_in_tx, next_index_seq_in_tx,
    recalc_global_marks_in_tx, write_group_mark_bitmap,
};
use super::oplog::insert_oplog_entry_in_tx;
use super::pack::upsert_pack_in_tx;
use super::types::TargetPackUpdate;
use crate::StoreError;
use crate::marks::ArticleMark;
use crate::oplog::{ArticleTransferMarks, NewOplogEntry, OplogOp};
use crate::recovery::{compute_group_unread, load_group_mark_bitmap};
use crate::state::{
    ArticleState, XFLAG_FORGOTTEN, XFLAG_REMOTE_ABSENT,
};

/// Result returned by [`StoreWriter::delete_group_cascade`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteGroupResult {
    /// Number of pending/inflight `sync_oplog` rows deleted.
    pub cleared_oplog: usize,
    /// Number of active-epoch `group_article` rows removed.
    pub removed_articles: usize,
}

/// Result returned by [`StoreWriter::remove_group_articles_local`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoveArticlesResult {
    /// Number of `group_article` rows removed.
    pub removed: usize,
    /// Updated cached `group_info.unread`.
    pub unread: i64,
    /// Global article IDs removed from the group.
    pub removed_aids: Vec<Aid>,
    /// Assigned `sync_oplog` sequence IDs when enqueued atomically.
    pub oplog_seqs: Vec<i64>,
}

/// Optional `.nnpk` location and state upgrade applied during
/// [`StoreWriter::attach_article_to_group`].
#[derive(Debug, Clone)]
pub struct AttachPackUpdate {
    /// Newly written `.nnpk` body frame location.
    pub loc: PackLoc,
    /// Target `article.state` (`Fetched` or `Persistent`).
    pub state: ArticleState,
    /// Optional 16-byte BLAKE3 body digest.
    pub body_h: Option<[u8; 16]>,
    /// Optional uncompressed byte length.
    pub bytes: Option<i64>,
    /// Optional MIME classification bitmask.
    pub mime_class: Option<i64>,
    /// Pack metadata update committed atomically in the same tx.
    pub target_pack: TargetPackUpdate,
}

/// Optional Maildir physical file metadata persisted during
/// [`StoreWriter::attach_article_to_group`].
#[derive(Debug, Clone)]
pub struct AttachMaildirEntry {
    /// Subdirectory (`"cur"` or `"new"`).
    pub subdir: String,
    /// Complete filename inside `subdir`.
    pub filename: String,
    /// Prefix before `:2,`.
    pub base_prefix: String,
    /// Optional `,U=<uid>` numeric token.
    pub uid: Option<i64>,
    /// Canonical `:2,<flags>` string.
    pub disk_flags: String,
    /// File size in bytes.
    pub size: i64,
    /// File modification time in nanoseconds.
    pub mtime_ns: i64,
    /// Relative folder path persisted in `maildir_folder_state`.
    pub rel_path: String,
    /// Folder `cur/` nanosecond mtime after delivery.
    pub cur_mtime_ns: i64,
    /// Folder `new/` nanosecond mtime after delivery.
    pub new_mtime_ns: i64,
    /// Unix timestamp recorded as `last_scan`.
    pub now: i64,
}

/// Parsed headers for importing a fresh RFC 5322 message (`B i` /
/// `B I`) into a writable group.
#[derive(Debug, Clone)]
pub struct AttachNewMessage {
    /// Normalized `Message-ID`.
    pub mid: String,
    /// `XXH3-64` hash of normalized `Message-ID`.
    pub mid_h: i64,
    /// Decoded UTF-8 subject line.
    pub subject: String,
    /// Decoded UTF-8 author line.
    pub author: String,
    /// Message `Date` header timestamp (Unix seconds).
    pub date: Option<i64>,
    /// Arrival timestamp (Unix seconds).
    pub arrived: i64,
    /// Raw message byte size.
    pub bytes: i64,
    /// Body line count.
    pub lines: i64,
    /// MIME classification bitmask.
    pub mime_class: i64,
    /// Optional 16-byte BLAKE3 body digest.
    pub body_h: Option<[u8; 16]>,
    /// Optional normalized subject hash (when `refs` is empty).
    pub subj_h: Option<i64>,
    /// Optional packed `References` hash BLOB.
    pub refs: Option<Vec<u8>>,
    /// True if raw `References` contained malformed tokens.
    pub refs_malformed: bool,
    /// Optional extra JSON metadata (`to`, `cc`).
    pub extra: Option<String>,
    /// Initial `article.state` (`Fetched` or `Persistent`).
    pub state: ArticleState,
}

/// Request payload for [`StoreWriter::attach_article_to_group`].
#[derive(Debug, Clone)]
pub struct AttachArticleRequest {
    /// Destination group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Existing global article identifier (`None` when importing a
    /// brand-new message via `new_message`).
    pub existing_aid: Option<Aid>,
    /// Parsed message headers when importing a new RFC 5322 message.
    pub new_message: Option<AttachNewMessage>,
    /// Explicit article number / IMAP UID when already assigned
    /// upstream (`None` allocates `group_info.next_num`).
    pub explicit_artnum: Option<u32>,
    /// When `true`, skip inserting a duplicate `group_article` if
    /// `aid` already belongs to `group_id`'s active epoch.
    pub dedup_in_group: bool,
    /// Standard IMAP/Maildir `sflags` bitmask for `group_article`.
    pub sflags: i64,
    /// User marks applied in the destination group.
    pub marks: ArticleTransferMarks,
    /// Optional `.nnpk` location upgrade committed in the same tx.
    pub pack_update: Option<AttachPackUpdate>,
    /// Optional Maildir entry + folder state committed in the same
    /// tx.
    pub maildir: Option<AttachMaildirEntry>,
    /// Optional `sync_oplog` entry enqueued atomically (`artnum == 0`
    /// is filled with the allocated destination `artnum`).
    pub enqueue_oplog: Option<NewOplogEntry>,
}

/// Result returned by [`StoreWriter::attach_article_to_group`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachArticleResult {
    /// Global article identifier attached to the destination group.
    pub aid: Aid,
    /// Destination group identifier.
    pub group_id: GroupId,
    /// Active epoch of the destination group.
    pub epoch: Epoch,
    /// Allocated or reused article number in the destination group.
    pub artnum: u32,
    /// Updated cached `group_info.unread` in the destination group.
    pub unread: i64,
    /// True when an existing `(grp, epoch, aid)` row was reused.
    pub deduplicated: bool,
    /// Optional `sync_oplog.seq` assigned when `enqueue_oplog` was
    /// provided.
    pub oplog_seq: Option<i64>,
}

impl StoreWriter {
    /// Rename `group` in `group_info` (and update
    /// `maildir_folder_state.rel_path` when provided), returning the
    /// previous group name.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` is missing,
    /// [`StoreError::InvalidInput`] if `new_name` is empty or
    /// collides with another group on the same server, or
    /// [`StoreError`] on SQLite failure.
    pub fn rename_group(
        &self,
        group: GroupId,
        new_name: String,
        new_maildir_rel_path: Option<String>,
    ) -> Result<String, StoreError> {
        let trimmed = new_name.trim().to_owned();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidInput(
                "new group name cannot be empty".to_owned(),
            ));
        }
        self.call(|reply| WriteCmd::RenameGroup {
            group,
            new_name: trimmed,
            new_maildir_rel_path,
            reply,
        })
    }

    /// Delete `group` and all group-scoped rows (`group_article`,
    /// `group_article_kw`, `mark`, `sync_range`, `maildir_entry`,
    /// `maildir_folder_state`, `feed_item`, `feed_state`,
    /// `group_topic`, `sync_oplog`, `group_info`), reconciling
    /// `global_marks` and `index_queue` in one atomic transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` is missing or
    /// [`StoreError`] on SQLite failure.
    pub fn delete_group_cascade(
        &self,
        group: GroupId,
    ) -> Result<DeleteGroupResult, StoreError> {
        self.call(|reply| WriteCmd::DeleteGroupCascade {
            group,
            reply,
        })
    }

    /// Remove `artnums` from `(group, epoch)` across
    /// `group_article`, `group_article_kw`, `maildir_entry`, and
    /// `mark`, recompute `group_info.unread` and `global_marks`,
    /// update `article.state`/`index_queue` when the last body or
    /// membership disappears, and optionally enqueue matching
    /// `sync_oplog` rows inside the same SQLite transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` is missing or
    /// [`StoreError`] on SQLite failure.
    pub fn remove_group_articles_local(
        &self,
        group: GroupId,
        epoch: Epoch,
        artnums: Vec<u32>,
        oplog_ops: Vec<(u32, OplogOp, Option<String>)>,
    ) -> Result<RemoveArticlesResult, StoreError> {
        self.call(|reply| WriteCmd::RemoveGroupArticlesLocal {
            group,
            epoch,
            artnums,
            oplog_ops,
            reply,
        })
    }

    /// Atomically attach an existing or newly imported article to a
    /// destination group, optionally persisting `.nnpk` pack updates,
    /// `maildir_entry` metadata, marks, `index_queue`,
    /// `global_marks`, and a `sync_oplog` entry in a single SQLite
    /// transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on missing group/article, invalid
    /// request, or SQLite failure.
    pub fn attach_article_to_group(
        &self,
        req: AttachArticleRequest,
    ) -> Result<AttachArticleResult, StoreError> {
        self.call(|reply| WriteCmd::AttachArticleToGroup {
            req: Box::new(req),
            reply,
        })
    }
}

impl WriterEngine {
    pub(super) fn rename_group(
        &mut self,
        group: GroupId,
        new_name: &str,
        new_maildir_rel_path: Option<&str>,
    ) -> Result<String, StoreError> {
        let tx = self.conn.transaction()?;
        let row: Option<(i64, String)> = tx
            .query_row(
                "SELECT server, name FROM group_info WHERE id = ?1",
                [group.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((server_id, old_name)) = row else {
            return Err(StoreError::NotFound(format!(
                "group {}",
                group.get()
            )));
        };
        if old_name != new_name {
            let clash: Option<i64> = tx
                .query_row(
                    concat!(
                        "SELECT id FROM group_info ",
                        "WHERE server = ?1 AND name = ?2 AND id <> ?3"
                    ),
                    (server_id, new_name, group.get()),
                    |r| r.get(0),
                )
                .optional()?;
            if clash.is_some() {
                return Err(StoreError::InvalidInput(format!(
                    "group already exists: {new_name}"
                )));
            }
            tx.execute(
                "UPDATE group_info SET name = ?1 WHERE id = ?2",
                (new_name, group.get()),
            )?;
        }
        if let Some(rel) = new_maildir_rel_path {
            tx.execute(
                concat!(
                    "UPDATE maildir_folder_state ",
                    "SET rel_path = ?1 WHERE grp = ?2"
                ),
                (rel, group.get()),
            )?;
        }
        tx.commit()?;
        Ok(old_name)
    }

    pub(super) fn delete_group_cascade(
        &mut self,
        group: GroupId,
    ) -> Result<DeleteGroupResult, StoreError> {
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

        let mut affected = HashSet::new();
        let removed_articles;
        {
            let mut sel = tx.prepare(concat!(
                "SELECT DISTINCT aid FROM group_article ",
                "WHERE grp = ?1"
            ))?;
            let mut rows = sel.query([group.get()])?;
            while let Some(r) = rows.next()? {
                affected.insert(r.get::<_, i64>(0)?);
            }
            let cnt: i64 = tx.query_row(
                concat!(
                    "SELECT COUNT(*) FROM group_article ",
                    "WHERE grp = ?1 AND epoch = ?2"
                ),
                (group.get(), epoch),
                |r| r.get(0),
            )?;
            removed_articles = usize::try_from(cnt).unwrap_or(0);
        }

        let cleared_oplog = tx.execute(
            "DELETE FROM sync_oplog WHERE grp = ?1",
            [group.get()],
        )?;
        tx.execute(
            "DELETE FROM group_article_kw WHERE grp = ?1",
            [group.get()],
        )?;
        tx.execute(
            "DELETE FROM maildir_entry WHERE grp = ?1",
            [group.get()],
        )?;
        tx.execute(
            "DELETE FROM maildir_folder_state WHERE grp = ?1",
            [group.get()],
        )?;
        tx.execute(
            "DELETE FROM group_article WHERE grp = ?1",
            [group.get()],
        )?;
        tx.execute("DELETE FROM mark WHERE grp = ?1", [group.get()])?;
        tx.execute(
            "DELETE FROM sync_range WHERE grp = ?1",
            [group.get()],
        )?;
        tx.execute(
            "DELETE FROM feed_item WHERE grp = ?1",
            [group.get()],
        )?;
        tx.execute(
            "DELETE FROM feed_state WHERE grp = ?1",
            [group.get()],
        )?;
        tx.execute(
            "DELETE FROM group_topic WHERE grp = ?1",
            [group.get()],
        )?;
        tx.execute(
            "DELETE FROM group_info WHERE id = ?1",
            [group.get()],
        )?;

        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;
        reconcile_removed_aids_in_tx(&tx, &affected, &mut next_iq)?;
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.next_index_seq = next_iq;
        self.apply_pending_global_marks(pending);
        Ok(DeleteGroupResult {
            cleared_oplog,
            removed_articles,
        })
    }

    pub(super) fn remove_group_articles_local(
        &mut self,
        group: GroupId,
        epoch: Epoch,
        artnums: &[u32],
        oplog_ops: &[(u32, OplogOp, Option<String>)],
    ) -> Result<RemoveArticlesResult, StoreError> {
        let tx = self.conn.transaction()?;
        let (active_epoch, highest_modseq, server_kind): (
            i64,
            Option<i64>,
            String,
        ) = tx
            .query_row(
                concat!(
                    "SELECT g.epoch, g.highest_modseq, s.kind ",
                    "FROM group_info g JOIN server s ",
                    "ON s.id = g.server WHERE g.id = ?1"
                ),
                [group.get()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let mut affected = HashSet::new();
        let mut removed_aids = Vec::new();
        let mut removed = 0usize;
        {
            let mut sel = tx.prepare_cached(concat!(
                "SELECT aid FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
            ))?;
            let mut del_kw = tx.prepare_cached(concat!(
                "DELETE FROM group_article_kw ",
                "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
            ))?;
            let mut del_md = tx.prepare_cached(concat!(
                "DELETE FROM maildir_entry ",
                "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
            ))?;
            let mut del_ga = tx.prepare_cached(concat!(
                "DELETE FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
            ))?;
            for &num in artnums {
                if let Some(aid) = sel
                    .query_row(
                        (group.get(), epoch.get(), i64::from(num)),
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
                    && affected.insert(aid)
                {
                    removed_aids.push(Aid::new(aid));
                }
                let _ = del_kw.execute((
                    group.get(),
                    epoch.get(),
                    i64::from(num),
                ))?;
                let _ = del_md.execute((
                    group.get(),
                    epoch.get(),
                    i64::from(num),
                ))?;
                removed += del_ga.execute((
                    group.get(),
                    epoch.get(),
                    i64::from(num),
                ))?;
            }
        }

        let unread = if epoch.get() == active_epoch {
            for kind in ArticleMark::ALL {
                let (_, mut ver, mut bm) =
                    load_group_mark_bitmap(&tx, group.get(), kind)?;
                let mut changed = false;
                for &num in artnums {
                    if bm.remove(num) {
                        changed = true;
                    }
                }
                if changed {
                    ver += 1;
                    write_group_mark_bitmap(
                        &tx,
                        group.get(),
                        kind,
                        active_epoch,
                        ver,
                        &bm,
                    )?;
                }
            }
            let (_, _, read_bm) = load_group_mark_bitmap(
                &tx,
                group.get(),
                ArticleMark::Read,
            )?;
            let new_unread = compute_group_unread(
                &tx,
                group.get(),
                active_epoch,
                &read_bm,
            )?;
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

        let now = now_unix_secs();
        let base_modseq = if server_kind == "imap" {
            highest_modseq
        } else {
            None
        };
        let mut oplog_seqs = Vec::with_capacity(oplog_ops.len());
        for (artnum, op, arg) in oplog_ops {
            let entry = NewOplogEntry {
                group_id: group,
                epoch,
                artnum: *artnum,
                op: *op,
                arg: arg.clone(),
                base_modseq,
            };
            oplog_seqs
                .push(insert_oplog_entry_in_tx(&tx, &entry, now)?);
        }

        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;
        reconcile_removed_aids_in_tx(&tx, &affected, &mut next_iq)?;
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.next_index_seq = next_iq;
        self.apply_pending_global_marks(pending);
        Ok(RemoveArticlesResult {
            removed,
            unread,
            removed_aids,
            oplog_seqs,
        })
    }

    pub(super) fn attach_article_to_group(
        &mut self,
        req: &AttachArticleRequest,
    ) -> Result<AttachArticleResult, StoreError> {
        let tx = self.conn.transaction()?;
        let row: Option<(i64, i64, i64)> = tx
            .query_row(
                concat!(
                    "SELECT epoch, next_num, ov_high ",
                    "FROM group_info WHERE id = ?1"
                ),
                [req.group_id.get()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((epoch, next_num, ov_high)) = row else {
            return Err(StoreError::NotFound(format!(
                "group {}",
                req.group_id.get()
            )));
        };

        let aid = resolve_or_insert_attach_aid(&tx, req)?;
        if let Some(pu) = &req.pack_update {
            apply_attach_pack_update(&tx, aid, pu)?;
        }

        if req.dedup_in_group
            && let Some(existing_num) = tx
                .query_row(
                    concat!(
                        "SELECT artnum FROM group_article ",
                        "WHERE grp = ?1 AND epoch = ?2 AND aid = ?3 ",
                        "ORDER BY artnum ASC LIMIT 1"
                    ),
                    (req.group_id.get(), epoch, aid.get()),
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            && let Ok(artnum) = u32::try_from(existing_num)
        {
            let unread: i64 = tx.query_row(
                "SELECT unread FROM group_info WHERE id = ?1",
                [req.group_id.get()],
                |r| r.get(0),
            )?;
            let mut affected = HashSet::new();
            affected.insert(aid.get());
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            enqueue_group_reindex_in_tx(
                &tx,
                &affected,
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
            return Ok(AttachArticleResult {
                aid,
                group_id: req.group_id,
                epoch: Epoch::new(epoch),
                artnum,
                unread,
                deduplicated: true,
                oplog_seq: None,
            });
        }

        let artnum = match req.explicit_artnum {
            Some(n) if n > 0 => n,
            _ => {
                let max_existing: i64 = tx.query_row(
                    concat!(
                        "SELECT COALESCE(MAX(artnum), 0) ",
                        "FROM group_article ",
                        "WHERE grp = ?1 AND epoch = ?2"
                    ),
                    (req.group_id.get(), epoch),
                    |r| r.get(0),
                )?;
                let alloc = next_num
                    .max(ov_high.saturating_add(1))
                    .max(max_existing.saturating_add(1))
                    .max(1);
                u32::try_from(alloc).map_err(|_| {
                    StoreError::InvalidInput(format!(
                        "group {} artnum exceeds u32::MAX",
                        req.group_id.get()
                    ))
                })?
            }
        };
        let artnum_i64 = i64::from(artnum);
        tx.execute(
            concat!(
                "INSERT INTO group_article(",
                "grp, epoch, artnum, aid, sflags",
                ") VALUES (?1, ?2, ?3, ?4, ?5) ",
                "ON CONFLICT(grp, epoch, artnum) DO UPDATE SET ",
                "aid = excluded.aid, sflags = excluded.sflags"
            ),
            (
                req.group_id.get(),
                epoch,
                artnum_i64,
                aid.get(),
                req.sflags,
            ),
        )?;

        if let Some(md) = &req.maildir {
            tx.execute(
                concat!(
                    "INSERT INTO maildir_entry(",
                    "grp, epoch, artnum, aid, subdir, filename, ",
                    "base_prefix, uid, disk_flags, size, mtime_ns",
                    ") VALUES (",
                    "?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11",
                    ") ON CONFLICT(grp, epoch, artnum) ",
                    "DO UPDATE SET ",
                    "aid = excluded.aid, subdir = excluded.subdir, ",
                    "filename = excluded.filename, ",
                    "base_prefix = excluded.base_prefix, ",
                    "uid = excluded.uid, ",
                    "disk_flags = excluded.disk_flags, ",
                    "size = excluded.size, ",
                    "mtime_ns = excluded.mtime_ns"
                ),
                (
                    req.group_id.get(),
                    epoch,
                    artnum_i64,
                    aid.get(),
                    &md.subdir,
                    &md.filename,
                    &md.base_prefix,
                    md.uid,
                    &md.disk_flags,
                    md.size,
                    md.mtime_ns,
                ),
            )?;
            tx.execute(
                concat!(
                    "INSERT INTO maildir_folder_state(",
                    "grp, rel_path, cur_mtime_ns, new_mtime_ns, ",
                    "last_scan",
                    ") VALUES (?1, ?2, ?3, ?4, ?5) ",
                    "ON CONFLICT(grp) DO UPDATE SET ",
                    "rel_path = excluded.rel_path, ",
                    "cur_mtime_ns = excluded.cur_mtime_ns, ",
                    "new_mtime_ns = excluded.new_mtime_ns, ",
                    "last_scan = excluded.last_scan"
                ),
                (
                    req.group_id.get(),
                    &md.rel_path,
                    md.cur_mtime_ns,
                    md.new_mtime_ns,
                    md.now,
                ),
            )?;
        }

        apply_transfer_marks_in_tx(
            &tx,
            req.group_id,
            epoch,
            artnum,
            req.marks,
        )?;

        let (_, _, read_bm) = load_group_mark_bitmap(
            &tx,
            req.group_id.get(),
            ArticleMark::Read,
        )?;
        let unread = compute_group_unread(
            &tx,
            req.group_id.get(),
            epoch,
            &read_bm,
        )?;
        let new_next = next_num.max(artnum_i64.saturating_add(1));
        let new_ov_high = ov_high.max(artnum_i64);
        tx.execute(
            concat!(
                "UPDATE group_info SET ",
                "next_num = ?1, ",
                "ov_low = CASE WHEN ov_low IS NULL ",
                "  OR ?2 < ov_low THEN ?2 ELSE ov_low END, ",
                "ov_high = ?3, ",
                "unread = ?4 ",
                "WHERE id = ?5"
            ),
            (
                new_next,
                artnum_i64,
                new_ov_high,
                unread,
                req.group_id.get(),
            ),
        )?;

        let oplog_seq =
            if let Some(mut entry) = req.enqueue_oplog.clone() {
                if entry.artnum == 0 {
                    entry.artnum = artnum;
                }
                Some(insert_oplog_entry_in_tx(
                    &tx,
                    &entry,
                    now_unix_secs(),
                )?)
            } else {
                None
            };

        let mut affected = HashSet::new();
        affected.insert(aid.get());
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
        Ok(AttachArticleResult {
            aid,
            group_id: req.group_id,
            epoch: Epoch::new(epoch),
            artnum,
            unread,
            deduplicated: false,
            oplog_seq,
        })
    }
}

fn resolve_or_insert_attach_aid(
    tx: &Transaction<'_>,
    req: &AttachArticleRequest,
) -> Result<Aid, StoreError> {
    if let Some(aid) = req.existing_aid {
        let exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM article WHERE id = ?1",
                [aid.get()],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(StoreError::NotFound(format!(
                "article {}",
                aid.get()
            )));
        }
        return Ok(aid);
    }
    let Some(msg) = &req.new_message else {
        return Err(StoreError::InvalidInput(
            concat!(
                "attach_article_to_group requires ",
                "existing_aid or new_message"
            )
            .to_owned(),
        ));
    };
    let existing: Option<(i64, i64)> = tx
        .query_row(
            concat!(
                "SELECT id, state FROM article ",
                "WHERE mid_h = ?1 AND mid = ?2"
            ),
            (msg.mid_h, &msg.mid),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let clr_flags = !(XFLAG_FORGOTTEN | XFLAG_REMOTE_ABSENT);
    let malformed_bit: i64 =
        if msg.refs_malformed { 1 << 3 } else { 0 };
    if let Some((id, cur_st)) = existing {
        let next_st = cur_st.max(msg.state.as_i64());
        tx.execute(
            concat!(
                "UPDATE article SET ",
                "state = ?1, xflags = xflags & ?2, ",
                "thread_flags = thread_flags | ?3, ",
                "date = COALESCE(?4, date), ",
                "arrived = COALESCE(arrived, ?5), ",
                "bytes = COALESCE(?6, bytes), ",
                "lines = COALESCE(?7, lines), ",
                "mime_class = COALESCE(?8, mime_class), ",
                "body_h = COALESCE(?9, body_h), ",
                "subj_h = COALESCE(?10, subj_h), ",
                "subject = COALESCE(?11, subject), ",
                "author = COALESCE(?12, author), ",
                "refs = COALESCE(?13, refs), ",
                "extra = COALESCE(?14, extra) ",
                "WHERE id = ?15"
            ),
            (
                next_st,
                clr_flags,
                malformed_bit,
                msg.date,
                msg.arrived,
                msg.bytes,
                msg.lines,
                msg.mime_class,
                msg.body_h.as_ref().map(|b| b.as_slice()),
                msg.subj_h,
                &msg.subject,
                &msg.author,
                msg.refs.as_deref(),
                msg.extra.as_deref(),
                id,
            ),
        )?;
        return Ok(Aid::new(id));
    }
    let next_aid: i64 = tx.query_row(
        "SELECT COALESCE(MAX(id), 0) + 1 FROM article",
        [],
        |r| r.get(0),
    )?;
    if u32::try_from(next_aid).is_err() {
        return Err(StoreError::InvalidInput(format!(
            "aid {next_aid} exceeds u32::MAX"
        )));
    }
    tx.execute(
        concat!(
            "INSERT INTO article(",
            "id, mid_h, state, xflags, thread_flags, date, arrived, ",
            "root, bytes, lines, mime_class, loc, body_h, subj_h, ",
            "mid, subject, author, refs, extra",
            ") VALUES (",
            "?1, ?2, ?3, 0, ?4, ?5, ?6, ?1, ?7, ?8, ?9, NULL, ?10, ",
            "?11, ?12, ?13, ?14, ?15, ?16",
            ")"
        ),
        (
            next_aid,
            msg.mid_h,
            msg.state.as_i64(),
            malformed_bit,
            msg.date,
            msg.arrived,
            msg.bytes,
            msg.lines,
            msg.mime_class,
            msg.body_h.as_ref().map(|b| b.as_slice()),
            msg.subj_h,
            &msg.mid,
            &msg.subject,
            &msg.author,
            msg.refs.as_deref(),
            msg.extra.as_deref(),
        ),
    )?;
    Ok(Aid::new(next_aid))
}

fn apply_attach_pack_update(
    tx: &Transaction<'_>,
    aid: Aid,
    pu: &AttachPackUpdate,
) -> Result<(), StoreError> {
    match &pu.target_pack {
        TargetPackUpdate::Upsert(meta) => {
            upsert_pack_in_tx(tx, meta)?;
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
    let clr = !(XFLAG_REMOTE_ABSENT | XFLAG_FORGOTTEN);
    tx.execute(
        concat!(
            "UPDATE article SET ",
            "loc = ?1, ",
            "state = MAX(state, ?2), ",
            "body_h = COALESCE(?3, body_h), ",
            "bytes = COALESCE(?4, bytes), ",
            "mime_class = COALESCE(?5, mime_class), ",
            "xflags = xflags & ?6 ",
            "WHERE id = ?7"
        ),
        (
            pu.loc.as_raw(),
            pu.state.as_i64(),
            pu.body_h.as_ref().map(|b| b.as_slice()),
            pu.bytes,
            pu.mime_class,
            clr,
            aid.get(),
        ),
    )?;
    Ok(())
}

fn apply_transfer_marks_in_tx(
    tx: &Transaction<'_>,
    group: GroupId,
    epoch: i64,
    artnum: u32,
    marks: ArticleTransferMarks,
) -> Result<(), StoreError> {
    let pairs = [
        (ArticleMark::Read, marks.read),
        (ArticleMark::Ticked, marks.ticked),
        (ArticleMark::Replied, marks.replied),
        (ArticleMark::Forwarded, marks.forwarded),
        (ArticleMark::Expirable, marks.expirable),
    ];
    for (kind, set_bit) in pairs {
        if !set_bit {
            continue;
        }
        let (_, mut ver, mut bm) =
            load_group_mark_bitmap(tx, group.get(), kind)?;
        if bm.insert(artnum) {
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
    Ok(())
}

/// Reconcile `article.state`, `XFLAG_FORGOTTEN`, and `index_queue`
/// after removing one or more group memberships (`group_article` /
/// `maildir_entry`).
pub(super) fn reconcile_removed_aids_in_tx(
    tx: &Transaction<'_>,
    affected_aids: &HashSet<i64>,
    next_iq: &mut i64,
) -> Result<(), StoreError> {
    if affected_aids.is_empty() {
        return Ok(());
    }
    let mut sorted: Vec<i64> =
        affected_aids.iter().copied().collect();
    sorted.sort_unstable();

    let mut sel_art = tx.prepare_cached(
        "SELECT state, loc FROM article WHERE id = ?1",
    )?;
    let mut has_ga = tx.prepare_cached(concat!(
        "SELECT 1 FROM group_article ga ",
        "JOIN group_info g ",
        "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
        "WHERE ga.aid = ?1 LIMIT 1"
    ))?;
    let mut has_md = tx.prepare_cached(
        "SELECT 1 FROM maildir_entry WHERE aid = ?1 LIMIT 1",
    )?;
    let mut upd_ov = tx.prepare_cached(
        "UPDATE article SET state = ?1 WHERE id = ?2",
    )?;
    let mut upd_forgotten = tx.prepare_cached(concat!(
        "UPDATE article SET xflags = xflags | ?1 ",
        "WHERE id = ?2"
    ))?;
    let mut ins_iq = tx.prepare_cached(concat!(
        "INSERT INTO index_queue(seq, aid, op) ",
        "VALUES (?1, ?2, ?3)"
    ))?;

    let ov_st = ArticleState::Overview.as_i64();
    let fetched_st = ArticleState::Fetched.as_i64();

    for aid in sorted {
        let Some((state, loc)) = sel_art
            .query_row([aid], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?))
            })
            .optional()?
        else {
            continue;
        };
        let still_in_group = has_ga
            .query_row([aid], |_| Ok(true))
            .optional()?
            .unwrap_or(false);
        let still_has_md = has_md
            .query_row([aid], |_| Ok(true))
            .optional()?
            .unwrap_or(false);

        if !still_in_group {
            if loc.is_none() && !still_has_md && state >= fetched_st {
                upd_ov.execute((ov_st, aid))?;
            }
            upd_forgotten.execute((XFLAG_FORGOTTEN, aid))?;
            ins_iq.execute((alloc_seq(next_iq), aid, 4))?;
            continue;
        }
        if loc.is_none() && !still_has_md && state >= fetched_st {
            upd_ov.execute((ov_st, aid))?;
            ins_iq.execute((alloc_seq(next_iq), aid, 3))?;
        } else if state >= fetched_st {
            ins_iq.execute((alloc_seq(next_iq), aid, 2))?;
        } else if state >= ov_st {
            ins_iq.execute((alloc_seq(next_iq), aid, 1))?;
        }
    }
    Ok(())
}
