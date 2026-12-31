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

//! Transactional `sync_oplog` queue operations and post-writeback
//! state reconciliation for IMAP and Maildir backends.

use std::collections::HashSet;

use nnus_core::{Epoch, GroupId, now_unix_secs};
use rusqlite::{OptionalExtension, Transaction};

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::marks_global::{
    next_index_seq_in_tx, recalc_global_marks_in_tx,
    write_group_mark_bitmap,
};
use super::transfer::reconcile_removed_aids_in_tx;
use crate::StoreError;
use crate::marks::ArticleMark;
use crate::oplog::{
    NewOplogEntry, OplogCompletion, OplogOp, OplogRow, OplogState,
    server_is_oplog_writable,
};
use crate::reader::oplog::decode_oplog_row;
use crate::recovery::{compute_group_unread, load_group_mark_bitmap};

/// Post-rename Maildir metadata persisted after an async write-back
/// micro-batch finishes on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaildirWritebackRename {
    /// Group-scoped article number.
    pub artnum: u32,
    /// Updated subdirectory (`"cur"` or `"new"`).
    pub subdir: String,
    /// Updated full filename on disk.
    pub filename: String,
    /// Preserved prefix before `:2,`.
    pub base_prefix: String,
    /// Preserved optional `,U=<uid>` numeric value.
    pub uid: Option<i64>,
    /// Updated canonical `:2,<flags>` baseline string.
    pub disk_flags: String,
    /// Updated file nanosecond mtime.
    pub mtime_ns: i64,
}

/// Atomic Maildir post-writeback reconciliation payload passed to
/// [`StoreWriter::commit_maildir_writeback`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaildirWritebackCommit {
    /// Target Maildir folder group identifier.
    pub group: GroupId,
    /// Active group epoch.
    pub epoch: Epoch,
    /// Updated Maildir filenames and flag baselines after disk
    /// rename.
    pub renames: Vec<MaildirWritebackRename>,
    /// Article numbers removed from the folder during write-back.
    pub removed_artnums: Vec<u32>,
    /// Updated `cur/` nanosecond directory `mtime`.
    pub cur_mtime_ns: i64,
    /// Updated `new/` nanosecond directory `mtime`.
    pub new_mtime_ns: i64,
    /// Current Unix timestamp (seconds).
    pub now: i64,
}

/// Target group and server descriptors for enqueuing flag oplog rows.
pub(super) struct FlagOplogTarget<'a> {
    pub(super) group: GroupId,
    pub(super) epoch: i64,
    pub(super) base_modseq: Option<i64>,
    pub(super) server_kind: &'a str,
    pub(super) server_config: &'a str,
}

impl StoreWriter {
    /// Append `entries` to `sync_oplog` in a single transaction,
    /// returning their assigned `seq` primary keys.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn enqueue_oplog(
        &self,
        entries: Vec<NewOplogEntry>,
    ) -> Result<Vec<i64>, StoreError> {
        self.call(|reply| WriteCmd::EnqueueOplog { entries, reply })
    }

    /// Atomically claim up to `limit` `Pending` (`state = 0`) rows
    /// for `group` in ascending `seq` order, transitioning them to
    /// `InFlight` (`state = 1`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn claim_pending_oplog(
        &self,
        group: GroupId,
        limit: usize,
    ) -> Result<Vec<OplogRow>, StoreError> {
        self.call(|reply| WriteCmd::ClaimPendingOplog {
            group,
            limit,
            reply,
        })
    }

    /// Commit completion/retry/conflict/failure transitions for
    /// claimed `sync_oplog` rows in one transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn complete_oplog_batch(
        &self,
        completions: Vec<OplogCompletion>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::CompleteOplogBatch {
            completions,
            reply,
        })
    }

    /// Reset all `InFlight` (`state = 1`) `sync_oplog` rows back to
    /// `Pending` (`state = 0`) for crash recovery.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn reset_inflight_oplog(&self) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::ResetInflightOplog { reply })
    }

    /// Delete `Done` (`state = 2`) `sync_oplog` rows older than
    /// `older_than_unix`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn prune_done_oplog(
        &self,
        older_than_unix: i64,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::PruneDoneOplog {
            older_than_unix,
            reply,
        })
    }

    /// Delete all `Pending` and `InFlight` `sync_oplog` rows for
    /// `group`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn clear_group_oplog(
        &self,
        group: GroupId,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::ClearGroupOplog { group, reply })
    }

    /// Persist updated server `sflags`, per-UID `modseq`, and
    /// mailbox `highest_modseq` after successful IMAP write-back so
    /// subsequent incremental syncs do not echo local mutations.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn update_imap_writeback_state(
        &self,
        group: GroupId,
        epoch: Epoch,
        sflag_updates: Vec<(u32, i64, Option<u64>)>,
        highest_modseq: Option<u64>,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpdateImapWritebackState {
            group,
            epoch,
            sflag_updates,
            highest_modseq,
            reply,
        })
    }

    /// Persist post-writeback Maildir filename/flag baselines and
    /// folder directory `mtime`s in one atomic transaction so the
    /// next Maildir scan fast-skips without echo loops.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn commit_maildir_writeback(
        &self,
        commit: MaildirWritebackCommit,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::CommitMaildirWriteback {
            commit: Box::new(commit),
            reply,
        })
    }
}

/// Enqueue flag write-back rows inside an already-open mark
/// transaction when the group belongs to a writable `imap` or
/// `maildir` server.
pub(super) fn enqueue_flag_oplog_in_tx(
    tx: &Transaction<'_>,
    target: &FlagOplogTarget<'_>,
    op: OplogOp,
    flag_arg: &str,
    nums: &[u32],
) -> Result<usize, StoreError> {
    if nums.is_empty()
        || flag_arg.is_empty()
        || !server_is_oplog_writable(
            target.server_kind,
            target.server_config,
        )
    {
        return Ok(0);
    }
    let now = now_unix_secs();
    let bm = if target.server_kind == "imap" {
        target.base_modseq
    } else {
        None
    };
    let mut stmt = tx.prepare_cached(concat!(
        "INSERT INTO sync_oplog(",
        "grp, epoch, artnum, op, arg, base_modseq, ",
        "state, tries, created",
        ") VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, ?7)"
    ))?;
    let mut inserted = 0usize;
    for &num in nums {
        stmt.execute((
            target.group.get(),
            target.epoch,
            i64::from(num),
            op.as_i64(),
            flag_arg,
            bm,
            now,
        ))?;
        inserted += 1;
    }
    Ok(inserted)
}

pub(super) fn insert_oplog_entry_in_tx(
    tx: &Transaction<'_>,
    entry: &NewOplogEntry,
    now: i64,
) -> Result<i64, StoreError> {
    let mut stmt = tx.prepare_cached(concat!(
        "INSERT INTO sync_oplog(",
        "grp, epoch, artnum, op, arg, base_modseq, ",
        "state, tries, created",
        ") VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, 0, ?7)"
    ))?;
    stmt.execute((
        entry.group_id.get(),
        entry.epoch.get(),
        i64::from(entry.artnum),
        entry.op.as_i64(),
        entry.arg.as_deref(),
        entry.base_modseq,
        now,
    ))?;
    Ok(tx.last_insert_rowid())
}

impl WriterEngine {
    pub(super) fn enqueue_oplog(
        &mut self,
        entries: &[NewOplogEntry],
    ) -> Result<Vec<i64>, StoreError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_unix_secs();
        let tx = self.conn.transaction()?;
        let mut seqs = Vec::with_capacity(entries.len());
        for entry in entries {
            seqs.push(insert_oplog_entry_in_tx(&tx, entry, now)?);
        }
        tx.commit()?;
        Ok(seqs)
    }

    pub(super) fn claim_pending_oplog(
        &mut self,
        group: GroupId,
        limit: usize,
    ) -> Result<Vec<OplogRow>, StoreError> {
        let lim = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        let tx = self.conn.transaction()?;
        let mut rows_out = Vec::new();
        {
            let mut sel = tx.prepare_cached(concat!(
                "SELECT seq, grp, epoch, artnum, op, arg, ",
                "base_modseq, state, tries, created, error ",
                "FROM sync_oplog ",
                "WHERE grp = ?1 AND state = 0 AND state IN (0, 1) ",
                "ORDER BY seq ASC LIMIT ?2"
            ))?;
            let mut rows = sel.query((group.get(), lim))?;
            while let Some(r) = rows.next()? {
                if let Some(mut item) = decode_oplog_row(r)? {
                    item.state = OplogState::InFlight;
                    rows_out.push(item);
                }
            }
        }
        if !rows_out.is_empty() {
            let mut upd = tx.prepare_cached(
                "UPDATE sync_oplog SET state = 1 WHERE seq = ?1",
            )?;
            for row in &rows_out {
                upd.execute([row.seq])?;
            }
        }
        tx.commit()?;
        Ok(rows_out)
    }

    pub(super) fn complete_oplog_batch(
        &mut self,
        completions: &[OplogCompletion],
    ) -> Result<usize, StoreError> {
        if completions.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut updated = 0usize;
        {
            let mut upd = tx.prepare_cached(concat!(
                "UPDATE sync_oplog SET ",
                "state = ?1, ",
                "tries = tries + ?2, ",
                "error = ?3 ",
                "WHERE seq = ?4"
            ))?;
            for item in completions {
                let inc: i64 = i64::from(item.increment_tries);
                updated += upd.execute((
                    item.state.as_i64(),
                    inc,
                    item.error.as_deref(),
                    item.seq,
                ))?;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    pub(super) fn reset_inflight_oplog(
        &mut self,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            concat!(
                "UPDATE sync_oplog SET state = 0 ",
                "WHERE state = 1 AND state IN (0, 1)"
            ),
            [],
        )?;
        tx.commit()?;
        Ok(n)
    }

    pub(super) fn prune_done_oplog(
        &mut self,
        older_than_unix: i64,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            concat!(
                "DELETE FROM sync_oplog ",
                "WHERE state = 2 AND created <= ?1"
            ),
            [older_than_unix],
        )?;
        tx.commit()?;
        Ok(n)
    }

    pub(super) fn clear_group_oplog(
        &mut self,
        group: GroupId,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        let n = tx.execute(
            concat!(
                "DELETE FROM sync_oplog ",
                "WHERE grp = ?1 AND state IN (0, 1)"
            ),
            [group.get()],
        )?;
        tx.commit()?;
        Ok(n)
    }

    pub(super) fn update_imap_writeback_state(
        &mut self,
        group: GroupId,
        epoch: Epoch,
        sflag_updates: &[(u32, i64, Option<u64>)],
        highest_modseq: Option<u64>,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let mut affected_aids = HashSet::new();
        let mut global_dirty = false;
        if !sflag_updates.is_empty() {
            let mut upd = tx.prepare_cached(concat!(
                "UPDATE group_article SET ",
                "sflags = ?1, ",
                "modseq = COALESCE(?2, modseq) ",
                "WHERE grp = ?3 AND epoch = ?4 AND artnum = ?5"
            ))?;
            let mut sel_aid = tx.prepare_cached(concat!(
                "SELECT aid FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
            ))?;
            let (_, mut read_ver, mut read_bm) =
                load_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Read,
                )?;
            let (_, mut rep_ver, mut rep_bm) =
                load_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Replied,
                )?;
            let (_, mut tick_ver, mut tick_bm) =
                load_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Ticked,
                )?;
            let mut read_dirty = false;
            let mut rep_dirty = false;
            let mut tick_dirty = false;

            for &(uid, sflags, modseq) in sflag_updates {
                let ms_i64 =
                    modseq.and_then(|v| i64::try_from(v).ok());
                upd.execute((
                    sflags,
                    ms_i64,
                    group.get(),
                    epoch.get(),
                    i64::from(uid),
                ))?;
                if let Some(aid) = sel_aid
                    .query_row(
                        (group.get(), epoch.get(), i64::from(uid)),
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
                {
                    affected_aids.insert(aid);
                }
                let want_read = (sflags & 1) != 0;
                if want_read {
                    read_dirty |= read_bm.insert(uid);
                } else {
                    read_dirty |= read_bm.remove(uid);
                }
                let want_rep = (sflags & 2) != 0;
                if want_rep {
                    rep_dirty |= rep_bm.insert(uid);
                } else {
                    rep_dirty |= rep_bm.remove(uid);
                }
                let want_tick = (sflags & 4) != 0;
                if want_tick {
                    tick_dirty |= tick_bm.insert(uid);
                } else {
                    tick_dirty |= tick_bm.remove(uid);
                }
            }
            if read_dirty {
                read_ver += 1;
                write_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Read,
                    epoch.get(),
                    read_ver,
                    &read_bm,
                )?;
                let unread = compute_group_unread(
                    &tx,
                    group.get(),
                    epoch.get(),
                    &read_bm,
                )?;
                tx.execute(
                    "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                    (unread, group.get()),
                )?;
                global_dirty = true;
            }
            if rep_dirty {
                rep_ver += 1;
                write_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Replied,
                    epoch.get(),
                    rep_ver,
                    &rep_bm,
                )?;
            }
            if tick_dirty {
                tick_ver += 1;
                write_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Ticked,
                    epoch.get(),
                    tick_ver,
                    &tick_bm,
                )?;
                global_dirty = true;
            }
        }
        if let Some(hms) =
            highest_modseq.and_then(|v| i64::try_from(v).ok())
        {
            tx.execute(
                concat!(
                    "UPDATE group_info SET ",
                    "highest_modseq = CASE ",
                    "  WHEN highest_modseq IS NULL ",
                    "    OR ?1 > highest_modseq THEN ?1 ",
                    "  ELSE highest_modseq END ",
                    "WHERE id = ?2 AND epoch = ?3"
                ),
                (hms, group.get(), epoch.get()),
            )?;
        }
        let pending = if global_dirty && !affected_aids.is_empty() {
            Some(recalc_global_marks_in_tx(
                &tx,
                &self.global_marks,
                &affected_aids,
            )?)
        } else {
            None
        };
        tx.commit()?;
        if let Some(p) = pending {
            self.apply_pending_global_marks(p);
        }
        Ok(())
    }

    pub(super) fn commit_maildir_writeback(
        &mut self,
        commit: &MaildirWritebackCommit,
    ) -> Result<(), StoreError> {
        let group = commit.group;
        let epoch = commit.epoch;
        let renames = commit.renames.as_slice();
        let removed_artnums = commit.removed_artnums.as_slice();
        let cur_mtime_ns = commit.cur_mtime_ns;
        let new_mtime_ns = commit.new_mtime_ns;
        let now = commit.now;
        let tx = self.conn.transaction()?;
        if !renames.is_empty() {
            let mut upd_md = tx.prepare_cached(concat!(
                "UPDATE maildir_entry SET ",
                "subdir = ?1, filename = ?2, base_prefix = ?3, ",
                "uid = ?4, disk_flags = ?5, mtime_ns = ?6 ",
                "WHERE grp = ?7 AND epoch = ?8 AND artnum = ?9"
            ))?;
            let mut upd_ga = tx.prepare_cached(concat!(
                "UPDATE group_article SET sflags = ?1 ",
                "WHERE grp = ?2 AND epoch = ?3 AND artnum = ?4"
            ))?;
            for r in renames {
                upd_md.execute((
                    &r.subdir,
                    &r.filename,
                    &r.base_prefix,
                    r.uid,
                    &r.disk_flags,
                    r.mtime_ns,
                    group.get(),
                    epoch.get(),
                    i64::from(r.artnum),
                ))?;
                let mut sflags = 0i64;
                if r.disk_flags.contains('S') {
                    sflags |= 1;
                }
                if r.disk_flags.contains('R') {
                    sflags |= 2;
                }
                if r.disk_flags.contains('F') {
                    sflags |= 4;
                }
                upd_ga.execute((
                    sflags,
                    group.get(),
                    epoch.get(),
                    i64::from(r.artnum),
                ))?;
            }
        }

        let mut affected = HashSet::new();
        if !removed_artnums.is_empty() {
            let mut sel_aid = tx.prepare_cached(concat!(
                "SELECT aid FROM group_article ",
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
            for &num in removed_artnums {
                if let Some(aid) = sel_aid
                    .query_row(
                        (group.get(), epoch.get(), i64::from(num)),
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
                {
                    affected.insert(aid);
                }
                let _ = del_md.execute((
                    group.get(),
                    epoch.get(),
                    i64::from(num),
                ))?;
                let _ = del_ga.execute((
                    group.get(),
                    epoch.get(),
                    i64::from(num),
                ))?;
            }
            for kind in ArticleMark::ALL {
                let (_, mut ver, mut bm) =
                    load_group_mark_bitmap(&tx, group.get(), kind)?;
                let mut changed = false;
                for &num in removed_artnums {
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
                        epoch.get(),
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
            let unread = compute_group_unread(
                &tx,
                group.get(),
                epoch.get(),
                &read_bm,
            )?;
            tx.execute(
                "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                (unread, group.get()),
            )?;
        }

        if cur_mtime_ns > 0 || new_mtime_ns > 0 {
            tx.execute(
                concat!(
                    "UPDATE maildir_folder_state SET ",
                    "cur_mtime_ns = ?1, new_mtime_ns = ?2, ",
                    "last_scan = ?3 WHERE grp = ?4"
                ),
                (cur_mtime_ns, new_mtime_ns, now, group.get()),
            )?;
        }

        let mut next_iq = if !affected.is_empty() {
            let mut seq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            reconcile_removed_aids_in_tx(&tx, &affected, &mut seq)?;
            Some(seq)
        } else {
            None
        };
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        if let Some(seq) = next_iq.take() {
            self.next_index_seq = seq;
        }
        self.apply_pending_global_marks(pending);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::time::Instant;

    use nnus_core::Epoch;

    use super::*;
    use crate::hash::mid_hash;
    use crate::marks::{MarkAction, MarkOp};
    use crate::oplog::{ArticleTransferMarks, OplogOp};
    use crate::reader::StoreReader;
    use crate::state::{ArticleState, GroupKind};
    use crate::writer::{
        AttachArticleRequest, AttachMaildirEntry, AttachNewMessage,
        OverviewRow, StoreWriter,
    };

    fn tmp_db(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nnus-store-oplog-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir.join("meta.sqlite")
    }

    fn make_ov(
        group_name: &str,
        artnum: u32,
        mid: &str,
    ) -> OverviewRow {
        OverviewRow {
            group_name: group_name.to_owned(),
            artnum,
            subject: format!("Msg {artnum}"),
            author: "a@b.test".to_owned(),
            date: Some(1_700_000_000 + i64::from(artnum)),
            mid: mid.to_owned(),
            mid_h: mid_hash(mid),
            refs: None,
            ref_mids: Vec::new(),
            refs_malformed: false,
            subj_h: None,
            bytes: Some(256),
            lines: Some(4),
            sflags: 0,
        }
    }

    #[test]
    fn writable_mail_marks_enqueue_oplog_and_recover_inflight()
    -> Result<(), StoreError> {
        let db = tmp_db("recover");
        let w = StoreWriter::open(&db)?;
        let srv = w.ensure_server(
            "imap",
            "dovecot",
            r#"{"read_only":false}"#,
        )?;
        let nntp =
            w.ensure_server("nntp", "news", r#"{"read_only":true}"#)?;
        let ro_md = w.ensure_server(
            "maildir",
            "ro-md",
            r#"{"read_only":true}"#,
        )?;

        let g_imap = w.ensure_group(srv, "INBOX", 1)?;
        let g_nntp = w.ensure_group(nntp, "comp.test", 0)?;
        let g_ro = w.ensure_group(ro_md, "INBOX", 1)?;

        w.import_overviews(
            srv,
            vec![make_ov("INBOX", 10, "m10@test")],
        )?;
        w.import_overviews(
            nntp,
            vec![make_ov("comp.test", 1, "n1@test")],
        )?;
        w.import_overviews(
            ro_md,
            vec![make_ov("INBOX", 2, "r2@test")],
        )?;

        // NNTP and read-only Maildir never enqueue oplog rows.
        w.apply_marks(g_nntp, vec![1], MarkOp::Read)?;
        w.apply_marks(g_ro, vec![2], MarkOp::Read)?;
        let r = StoreReader::open(&db)?;
        assert_eq!(r.oplog_stats()?.pending, 0);

        // Writable IMAP enqueues +S on mark_article_selected and
        // +F/-S on apply_mark_batch(Tick).
        let aid = r
            .lookup_by_mid("m10@test")?
            .map(|m| m.aid)
            .ok_or_else(|| StoreError::NotFound("m10".to_owned()))?;
        let aid_u32 = u32::try_from(aid).unwrap_or(0);
        w.mark_article_selected(g_imap, aid_u32)?;
        w.apply_mark_batch(g_imap, vec![aid_u32], MarkAction::Tick)?;

        let claimed = w.claim_pending_oplog(g_imap, 10)?;
        assert_eq!(claimed.len(), 3);
        assert_eq!(claimed[0].op, OplogOp::AddFlags);
        assert_eq!(claimed[0].arg.as_deref(), Some("S"));
        assert_eq!(r.oplog_stats()?.inflight, 3);

        // Simulated crash recovery on reopen resets InFlight to
        // Pending.
        drop(r);
        w.shutdown()?;
        let w2 = StoreWriter::open(&db)?;
        assert_eq!(w2.recovery_report().oplog_inflight_reset, 3);
        let r2 = StoreReader::open(&db)?;
        assert_eq!(r2.oplog_stats()?.pending, 3);
        assert_eq!(r2.oplog_stats()?.inflight, 0);
        w2.shutdown()?;
        let _ = fs::remove_dir_all(
            db.parent().unwrap_or_else(|| std::path::Path::new("")),
        );
        Ok(())
    }

    #[test]
    fn group_lifecycle_transfer_and_mail_expiry_preserve_invariants()
    -> Result<(), StoreError> {
        let db = tmp_db("transfer");
        let w = StoreWriter::open(&db)?;
        let srv = w.ensure_server(
            "maildir",
            "home-mail",
            r#"{"read_only":false}"#,
        )?;
        let g_src = w.ensure_group(srv, "INBOX", 1)?;
        let g_dst = w.ensure_group(
            srv,
            "Archive",
            GroupKind::Archive.as_i64(),
        )?;

        let attached =
            w.attach_article_to_group(AttachArticleRequest {
                group_id: g_src,
                existing_aid: None,
                new_message: Some(AttachNewMessage {
                    mid: "xfer-1@test".to_owned(),
                    mid_h: mid_hash("xfer-1@test"),
                    subject: "Hello".to_owned(),
                    author: "alice@test".to_owned(),
                    date: Some(1_000),
                    arrived: 1_000,
                    bytes: 64,
                    lines: 2,
                    mime_class: 0,
                    body_h: None,
                    subj_h: None,
                    refs: None,
                    refs_malformed: false,
                    extra: None,
                    state: ArticleState::Fetched,
                }),
                explicit_artnum: None,
                dedup_in_group: false,
                sflags: 0,
                marks: ArticleTransferMarks::default(),
                pack_update: None,
                maildir: Some(AttachMaildirEntry {
                    subdir: "cur".to_owned(),
                    filename: "1700.M1.host:2,".to_owned(),
                    base_prefix: "1700.M1.host".to_owned(),
                    uid: None,
                    disk_flags: String::new(),
                    size: 64,
                    mtime_ns: 100,
                    rel_path: ".".to_owned(),
                    cur_mtime_ns: 100,
                    new_mtime_ns: 100,
                    now: 1_000,
                }),
                enqueue_oplog: None,
            })?;
        assert_eq!(attached.unread, 1);

        // Mark expirable and verify mail_expiry_candidates cutoff.
        w.apply_marks(
            g_src,
            vec![attached.artnum],
            MarkOp::Expirable,
        )?;
        let r = StoreReader::open(&db)?;
        assert_eq!(
            r.mail_expiry_candidates(g_src, Some(500))?.len(),
            0
        );
        assert_eq!(
            r.mail_expiry_candidates(g_src, Some(2_000))?.len(),
            1
        );

        // Copy to destination and remove from source with oplog.
        let copied =
            w.attach_article_to_group(AttachArticleRequest {
                group_id: g_dst,
                existing_aid: Some(attached.aid),
                new_message: None,
                explicit_artnum: None,
                dedup_in_group: true,
                sflags: 1,
                marks: ArticleTransferMarks {
                    read: true,
                    ..Default::default()
                },
                pack_update: None,
                maildir: None,
                enqueue_oplog: None,
            })?;
        assert_eq!(copied.aid, attached.aid);
        assert_eq!(copied.unread, 0);

        let rem = w.remove_group_articles_local(
            g_src,
            Epoch::new(0),
            vec![attached.artnum],
            vec![(
                attached.artnum,
                OplogOp::Expunge,
                Some(r#"{"mode":"trash"}"#.to_owned()),
            )],
        )?;
        assert_eq!(rem.removed, 1);
        assert_eq!(rem.oplog_seqs.len(), 1);

        let old =
            w.rename_group(g_dst, "Archive/2026".to_owned(), None)?;
        assert_eq!(old, "Archive");

        let del = w.delete_group_cascade(g_src)?;
        assert!(del.cleared_oplog >= 1);
        assert!(r.verify()?.ok);

        w.shutdown()?;
        let _ = fs::remove_dir_all(
            db.parent().unwrap_or_else(|| std::path::Path::new("")),
        );
        Ok(())
    }

    #[test]
    fn catchup_ten_thousand_maildir_messages_enqueues_quickly()
    -> Result<(), StoreError> {
        let db = tmp_db("bench10k");
        let w = StoreWriter::open(&db)?;
        let srv = w.ensure_server(
            "maildir",
            "fast-md",
            r#"{"read_only":false}"#,
        )?;
        let grp = w.ensure_group(srv, "INBOX", 1)?;
        let rows: Vec<OverviewRow> = (1..=10_000u32)
            .map(|n| make_ov("INBOX", n, &format!("md10k-{n}@test")))
            .collect();
        w.import_overviews(srv, rows)?;

        let t0 = Instant::now();
        let res = w.catchup_group(grp, false)?;
        let elapsed = t0.elapsed();
        assert_eq!(res.affected_nums, 10_000);
        assert_eq!(res.unread, 0);

        let r = StoreReader::open(&db)?;
        assert_eq!(r.oplog_stats()?.pending, 10_000);
        assert!(r.verify()?.ok);
        // Debug build generous ceiling; release gate is <= 50 ms.
        assert!(
            elapsed.as_millis() < 2_000,
            "10k catchup took {} ms",
            elapsed.as_millis()
        );

        w.shutdown()?;
        let _ = fs::remove_dir_all(
            db.parent().unwrap_or_else(|| std::path::Path::new("")),
        );
        Ok(())
    }
}
