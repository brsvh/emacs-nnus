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

//! Transactional Maildir scan commits, folder state updates, and
//! `ENOENT` relocation cache refreshes.
//!
//! # Invariants
//!
//! - **Delta-only flag sync**: on incremental rescan of an existing
//!   entry, only external changes between cached `old_disk_flags`
//!   and `new_disk_flags` are propagated into `mark`; unchanged disk
//!   flags never overwrite locally applied marks.
//! - **Group-local marks**: Maildir folders never trigger NNTP Xref
//!   cross-group mark propagation, while still updating
//!   `global_marks` (`ReadAll`, `TickedAny`, `DormantAny`,
//!   `Persistent`) via the unified transaction tail hook.
//! - **Never downgrade `Persistent`**: re-scanning a `Message-ID`
//!   already persisted in `.nnpk` (`state = 3`) preserves `state`
//!   and `loc`.

use std::collections::HashSet;

use nnus_core::{Aid, GroupId};
use roaring::RoaringBitmap;
use rusqlite::{OptionalExtension, Transaction};

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::marks_global::{
    alloc_seq, next_index_seq_in_tx, recalc_global_marks_in_tx,
    write_group_mark_bitmap,
};
use super::types::{
    MaildirEntryRefresh, MaildirNewEntry, MaildirRemovedEntry,
    MaildirScanCommit, MaildirScanResult, MaildirUpdatedEntry,
};
use crate::StoreError;
use crate::marks::ArticleMark;
use crate::recovery::{compute_group_unread, load_group_mark_bitmap};
use crate::state::{
    ArticleState, XFLAG_FORGOTTEN, XFLAG_REMOTE_ABSENT,
};

impl StoreWriter {
    /// Insert or update `maildir_folder_state` timestamps for a
    /// Maildir group.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn upsert_maildir_folder_state(
        &self,
        group: GroupId,
        rel_path: String,
        cur_mtime_ns: i64,
        new_mtime_ns: i64,
        last_scan: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpsertMaildirFolderState {
            group,
            rel_path,
            cur_mtime_ns,
            new_mtime_ns,
            last_scan,
            reply,
        })
    }

    /// Update a single `maildir_entry` row after an `ENOENT`
    /// relocation discovered a moved or renamed file on disk.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn refresh_maildir_entry_location(
        &self,
        refresh: MaildirEntryRefresh,
    ) -> Result<bool, StoreError> {
        self.call(|reply| WriteCmd::RefreshMaildirEntryLocation {
            refresh,
            reply,
        })
    }

    /// Commit one Maildir folder scan batch (added, renamed/flagged,
    /// and vanished messages) atomically in a single SQLite
    /// transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on missing group, SQLite error, or
    /// closed writer channel.
    pub fn commit_maildir_scan(
        &self,
        commit: MaildirScanCommit,
    ) -> Result<MaildirScanResult, StoreError> {
        self.call(|reply| WriteCmd::CommitMaildirScan {
            commit,
            reply,
        })
    }
}

struct GroupMarkBuffers {
    /// Indexed by `ArticleMark` discriminant (`0..10`).
    maps: [(i64, RoaringBitmap, bool); 10],
}

impl GroupMarkBuffers {
    fn load(
        tx: &Transaction<'_>,
        group_id: i64,
    ) -> Result<Self, StoreError> {
        let mut maps: [(i64, RoaringBitmap, bool); 10] =
            std::array::from_fn(|_| (0, RoaringBitmap::new(), false));
        for kind in ArticleMark::ALL {
            let (_, ver, bm) =
                load_group_mark_bitmap(tx, group_id, kind)?;
            maps[kind as usize] = (ver, bm, false);
        }
        Ok(Self { maps })
    }

    fn set(&mut self, kind: ArticleMark, artnum: u32) {
        let entry = &mut self.maps[kind as usize];
        if entry.1.insert(artnum) {
            entry.2 = true;
        }
    }

    fn clear(&mut self, kind: ArticleMark, artnum: u32) {
        let entry = &mut self.maps[kind as usize];
        if entry.1.remove(artnum) {
            entry.2 = true;
        }
    }

    fn clear_all(&mut self, artnum: u32) {
        for kind in ArticleMark::ALL {
            self.clear(kind, artnum);
        }
    }

    fn flush(
        &mut self,
        tx: &Transaction<'_>,
        group_id: i64,
        epoch: i64,
    ) -> Result<(), StoreError> {
        for kind in ArticleMark::ALL {
            let (ver, bm, dirty) = &mut self.maps[kind as usize];
            if *dirty {
                *ver += 1;
                write_group_mark_bitmap(
                    tx, group_id, kind, epoch, *ver, bm,
                )?;
                *dirty = false;
            }
        }
        Ok(())
    }
}

const FLAG_MARK_MAP: [(char, ArticleMark); 4] = [
    ('S', ArticleMark::Read),
    ('F', ArticleMark::Ticked),
    ('R', ArticleMark::Replied),
    ('P', ArticleMark::Forwarded),
];

fn disk_flags_to_sflags(flags: &str) -> i64 {
    let mut bits = 0i64;
    if flags.contains('S') {
        bits |= 1;
    }
    if flags.contains('F') {
        bits |= 4;
    }
    bits
}

fn apply_initial_flags(
    marks: &mut GroupMarkBuffers,
    artnum: u32,
    disk_flags: &str,
) {
    for (ch, kind) in FLAG_MARK_MAP {
        if disk_flags.contains(ch) {
            marks.set(kind, artnum);
        }
    }
}

fn apply_flag_delta(
    marks: &mut GroupMarkBuffers,
    artnum: u32,
    old_flags: &str,
    new_flags: &str,
) -> bool {
    let mut affects_global = false;
    for (ch, kind) in FLAG_MARK_MAP {
        let had = old_flags.contains(ch);
        let has = new_flags.contains(ch);
        if had == has {
            continue;
        }
        if has {
            marks.set(kind, artnum);
        } else {
            marks.clear(kind, artnum);
        }
        if matches!(kind, ArticleMark::Read | ArticleMark::Ticked) {
            affects_global = true;
        }
    }
    affects_global
}

fn upsert_folder_state_in_tx(
    tx: &Transaction<'_>,
    group: GroupId,
    rel_path: &str,
    cur_mtime_ns: i64,
    new_mtime_ns: i64,
    last_scan: i64,
) -> Result<(), StoreError> {
    tx.execute(
        concat!(
            "INSERT INTO maildir_folder_state(",
            "grp, rel_path, cur_mtime_ns, new_mtime_ns, last_scan",
            ") VALUES (?1, ?2, ?3, ?4, ?5) ",
            "ON CONFLICT(grp) DO UPDATE SET ",
            "rel_path = excluded.rel_path, ",
            "cur_mtime_ns = excluded.cur_mtime_ns, ",
            "new_mtime_ns = excluded.new_mtime_ns, ",
            "last_scan = excluded.last_scan"
        ),
        (
            group.get(),
            rel_path,
            cur_mtime_ns,
            new_mtime_ns,
            last_scan,
        ),
    )?;
    Ok(())
}

struct AddScanCtx<'a> {
    group_id: i64,
    epoch: i64,
    scanned_at: i64,
    next_num: &'a mut i64,
    next_aid: &'a mut i64,
    next_iq: &'a mut i64,
    marks: &'a mut GroupMarkBuffers,
    affected_aids: &'a mut HashSet<i64>,
    added_aids: &'a mut Vec<Aid>,
}

fn apply_maildir_added(
    tx: &Transaction<'_>,
    entries: &[MaildirNewEntry],
    ctx: &mut AddScanCtx<'_>,
) -> Result<usize, StoreError> {
    if entries.is_empty() {
        return Ok(0);
    }
    let mut sel_art = tx.prepare_cached(concat!(
        "SELECT id, state FROM article ",
        "WHERE mid_h = ?1 AND mid = ?2"
    ))?;
    let mut ins_art = tx.prepare_cached(concat!(
        "INSERT INTO article(",
        "id, mid_h, state, xflags, thread_flags, date, arrived, ",
        "root, bytes, lines, mime_class, loc, body_h, subj_h, ",
        "mid, subject, author, refs, extra",
        ") VALUES (",
        "?1, ?2, ?3, 0, ?4, ?5, ?6, ?1, ?7, ?8, ?9, NULL, ?10, ",
        "?11, ?12, ?13, ?14, ?15, ?16",
        ")"
    ))?;
    let mut upg_art = tx.prepare_cached(concat!(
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
    ))?;
    let mut ins_ga = tx.prepare_cached(concat!(
        "INSERT INTO group_article(",
        "grp, epoch, artnum, aid, sflags",
        ") VALUES (?1, ?2, ?3, ?4, ?5)"
    ))?;
    let mut ins_md = tx.prepare_cached(concat!(
        "INSERT INTO maildir_entry(",
        "grp, epoch, artnum, aid, subdir, filename, base_prefix, ",
        "uid, disk_flags, size, mtime_ns",
        ") VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
    ))?;
    let mut ins_iq = tx.prepare_cached(concat!(
        "INSERT INTO index_queue(seq, aid, op) ",
        "VALUES (?1, ?2, 2)"
    ))?;

    let fetched_st = ArticleState::Fetched.as_i64();
    let clr_flags = !(XFLAG_FORGOTTEN | XFLAG_REMOTE_ABSENT);
    let mut count = 0usize;

    for item in entries {
        let artnum = u32::try_from(*ctx.next_num).map_err(|_| {
            StoreError::InvalidInput(format!(
                "group {} artnum exceeds u32::MAX",
                ctx.group_id
            ))
        })?;
        *ctx.next_num += 1;

        let malformed_bit: i64 =
            if item.refs_malformed { 1 << 3 } else { 0 };
        let body_h = item.body_h.as_ref().map(|b| b.as_slice());
        let existing: Option<(i64, i64)> = sel_art
            .query_row((item.mid_h, &item.mid), |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;

        let aid = match existing {
            Some((id, st)) => {
                if st < fetched_st {
                    upg_art.execute((
                        fetched_st,
                        clr_flags,
                        malformed_bit,
                        item.date,
                        ctx.scanned_at,
                        item.size,
                        item.lines,
                        item.mime_class,
                        body_h,
                        item.subj_h,
                        &item.subject,
                        &item.author,
                        item.refs.as_deref(),
                        item.extra.as_deref(),
                        id,
                    ))?;
                }
                id
            }
            None => {
                let id = *ctx.next_aid;
                if u32::try_from(id).is_err() {
                    return Err(StoreError::InvalidInput(format!(
                        "aid {id} exceeds u32::MAX"
                    )));
                }
                *ctx.next_aid += 1;
                ins_art.execute((
                    id,
                    item.mid_h,
                    fetched_st,
                    malformed_bit,
                    item.date,
                    ctx.scanned_at,
                    item.size,
                    item.lines,
                    item.mime_class,
                    body_h,
                    item.subj_h,
                    &item.mid,
                    &item.subject,
                    &item.author,
                    item.refs.as_deref(),
                    item.extra.as_deref(),
                ))?;
                id
            }
        };

        let sflags = disk_flags_to_sflags(&item.disk_flags);
        ins_ga.execute((
            ctx.group_id,
            ctx.epoch,
            i64::from(artnum),
            aid,
            sflags,
        ))?;
        ins_md.execute((
            ctx.group_id,
            ctx.epoch,
            i64::from(artnum),
            aid,
            &item.subdir,
            &item.filename,
            &item.base_prefix,
            item.uid,
            &item.disk_flags,
            item.size,
            item.mtime_ns,
        ))?;
        ins_iq.execute((alloc_seq(ctx.next_iq), aid))?;
        apply_initial_flags(ctx.marks, artnum, &item.disk_flags);
        ctx.affected_aids.insert(aid);
        ctx.added_aids.push(Aid::new(aid));
        count += 1;
    }

    Ok(count)
}

fn apply_maildir_updated(
    tx: &Transaction<'_>,
    group_id: i64,
    epoch: i64,
    entries: &[MaildirUpdatedEntry],
    marks: &mut GroupMarkBuffers,
    affected_aids: &mut HashSet<i64>,
) -> Result<usize, StoreError> {
    if entries.is_empty() {
        return Ok(0);
    }
    let mut upd_md = tx.prepare_cached(concat!(
        "UPDATE maildir_entry SET ",
        "subdir = ?1, filename = ?2, uid = ?3, ",
        "disk_flags = ?4, size = ?5, mtime_ns = ?6 ",
        "WHERE grp = ?7 AND epoch = ?8 AND artnum = ?9"
    ))?;
    let mut upd_ga = tx.prepare_cached(concat!(
        "UPDATE group_article SET sflags = ?1 ",
        "WHERE grp = ?2 AND epoch = ?3 AND artnum = ?4"
    ))?;

    let mut count = 0usize;
    for item in entries {
        let changed = upd_md.execute((
            &item.subdir,
            &item.filename,
            item.uid,
            &item.new_disk_flags,
            item.size,
            item.mtime_ns,
            group_id,
            epoch,
            i64::from(item.artnum),
        ))?;
        if changed == 0 {
            continue;
        }
        let sflags = disk_flags_to_sflags(&item.new_disk_flags);
        upd_ga.execute((
            sflags,
            group_id,
            epoch,
            i64::from(item.artnum),
        ))?;
        if apply_flag_delta(
            marks,
            item.artnum,
            &item.old_disk_flags,
            &item.new_disk_flags,
        ) {
            affected_aids.insert(item.aid.get());
        }
        count += 1;
    }
    Ok(count)
}

fn apply_maildir_removed(
    tx: &Transaction<'_>,
    group_id: i64,
    epoch: i64,
    entries: &[MaildirRemovedEntry],
    marks: &mut GroupMarkBuffers,
    next_iq: &mut i64,
    affected_aids: &mut HashSet<i64>,
) -> Result<usize, StoreError> {
    if entries.is_empty() {
        return Ok(0);
    }
    let mut del_md = tx.prepare_cached(concat!(
        "DELETE FROM maildir_entry ",
        "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
    ))?;
    let mut del_ga = tx.prepare_cached(concat!(
        "DELETE FROM group_article ",
        "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
    ))?;

    let mut removed_aids = HashSet::new();
    let mut count = 0usize;

    for item in entries {
        let d_md = del_md.execute((
            group_id,
            epoch,
            i64::from(item.artnum),
        ))?;
        let d_ga = del_ga.execute((
            group_id,
            epoch,
            i64::from(item.artnum),
        ))?;
        if d_md == 0 && d_ga == 0 {
            continue;
        }
        marks.clear_all(item.artnum);
        let aid = item.aid.get();
        affected_aids.insert(aid);
        removed_aids.insert(aid);
        count += 1;
    }

    super::transfer::reconcile_removed_aids_in_tx(
        tx,
        &removed_aids,
        next_iq,
    )?;
    Ok(count)
}

impl WriterEngine {
    pub(super) fn upsert_maildir_folder_state(
        &mut self,
        group: GroupId,
        rel_path: &str,
        cur_mtime_ns: i64,
        new_mtime_ns: i64,
        last_scan: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        upsert_folder_state_in_tx(
            &tx,
            group,
            rel_path,
            cur_mtime_ns,
            new_mtime_ns,
            last_scan,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn refresh_maildir_entry_location(
        &mut self,
        r: &MaildirEntryRefresh,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            concat!(
                "UPDATE maildir_entry SET ",
                "subdir = ?1, filename = ?2, uid = ?3, ",
                "disk_flags = ?4, size = ?5, mtime_ns = ?6 ",
                "WHERE grp = ?7 AND epoch = ?8 AND artnum = ?9"
            ),
            (
                &r.subdir,
                &r.filename,
                r.uid,
                &r.disk_flags,
                r.size,
                r.mtime_ns,
                r.group_id.get(),
                r.epoch.get(),
                i64::from(r.artnum),
            ),
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    pub(super) fn commit_maildir_scan(
        &mut self,
        commit: &MaildirScanCommit,
    ) -> Result<MaildirScanResult, StoreError> {
        let tx = self.conn.transaction()?;
        let (epoch, mut next_num): (i64, i64) = tx
            .query_row(
                concat!(
                    "SELECT epoch, next_num FROM group_info ",
                    "WHERE id = ?1"
                ),
                [commit.group_id.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!(
                    "group {}",
                    commit.group_id.get()
                ))
            })?;

        let mut marks =
            GroupMarkBuffers::load(&tx, commit.group_id.get())?;
        let mut next_aid: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), 0) + 1 FROM article",
            [],
            |r| r.get(0),
        )?;
        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;
        let mut affected_aids = HashSet::new();
        let mut added_aids = Vec::with_capacity(commit.added.len());

        let added = {
            let mut ctx = AddScanCtx {
                group_id: commit.group_id.get(),
                epoch,
                scanned_at: commit.scanned_at,
                next_num: &mut next_num,
                next_aid: &mut next_aid,
                next_iq: &mut next_iq,
                marks: &mut marks,
                affected_aids: &mut affected_aids,
                added_aids: &mut added_aids,
            };
            apply_maildir_added(&tx, &commit.added, &mut ctx)?
        };
        let updated = apply_maildir_updated(
            &tx,
            commit.group_id.get(),
            epoch,
            &commit.updated,
            &mut marks,
            &mut affected_aids,
        )?;
        let removed = apply_maildir_removed(
            &tx,
            commit.group_id.get(),
            epoch,
            &commit.removed,
            &mut marks,
            &mut next_iq,
            &mut affected_aids,
        )?;

        marks.flush(&tx, commit.group_id.get(), epoch)?;
        self.next_index_seq = next_iq;

        let unread = compute_group_unread(
            &tx,
            commit.group_id.get(),
            epoch,
            &marks.maps[ArticleMark::Read as usize].1,
        )?;
        let (min_num, max_num, total_cnt): (
            Option<i64>,
            Option<i64>,
            i64,
        ) = tx.query_row(
            concat!(
                "SELECT MIN(artnum), MAX(artnum), COUNT(*) ",
                "FROM group_article WHERE grp = ?1 AND epoch = ?2"
            ),
            (commit.group_id.get(), epoch),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let high = max_num.unwrap_or(0);
        tx.execute(
            concat!(
                "UPDATE group_info SET ",
                "next_num = ?1, unread = ?2, active_low = ?3, ",
                "active_high = ?4, active_count = ?5, ",
                "ov_low = ?3, ov_high = ?4, ",
                "active_seen = ?6 ",
                "WHERE id = ?7"
            ),
            (
                next_num,
                unread,
                min_num,
                high,
                total_cnt,
                commit.scanned_at,
                commit.group_id.get(),
            ),
        )?;

        upsert_folder_state_in_tx(
            &tx,
            commit.group_id,
            &commit.rel_path,
            commit.cur_mtime_ns,
            commit.new_mtime_ns,
            commit.scanned_at,
        )?;

        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected_aids,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);

        Ok(MaildirScanResult {
            added,
            updated,
            removed,
            unread,
            added_aids,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use nnus_core::{Epoch, PackId, PackLoc};

    use super::*;
    use crate::hash::mid_hash;
    use crate::marks::{GlobalMarkKind, MarkAction};
    use crate::reader::{BodyLocator, StoreReader};
    use crate::writer::{
        ExpireBodyItem, FetchedBodyUpdate, OverviewFields,
        OverviewRow, PackMetaUpdate,
    };

    fn tmp_db(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "nnus-md-store-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let db = dir.join("meta.sqlite");
        (dir, db)
    }

    fn sample_new_entry(
        base: &str,
        subdir: &str,
        filename: &str,
        flags: &str,
        mid: &str,
    ) -> MaildirNewEntry {
        MaildirNewEntry {
            subdir: subdir.to_owned(),
            filename: filename.to_owned(),
            base_prefix: base.to_owned(),
            uid: Some(7),
            disk_flags: flags.to_owned(),
            size: 128,
            mtime_ns: 1_000,
            mid: mid.to_owned(),
            mid_h: mid_hash(mid),
            subject: "Maildir test".to_owned(),
            author: "Alice <a@example.org>".to_owned(),
            date: Some(1_700_000_000),
            refs: None,
            ref_mids: Vec::new(),
            refs_malformed: false,
            subj_h: None,
            lines: Some(5),
            mime_class: Some(0),
            extra: None,
            body_h: Some([9u8; 16]),
        }
    }

    #[test]
    fn maildir_scan_delta_flags_and_group_local_isolation()
    -> Result<(), StoreError> {
        let (dir, db) = tmp_db("delta");
        let w = StoreWriter::open(&db)?;
        let sid = w.ensure_server(
            "maildir",
            "local-mail",
            "{\"path\":\"/var/mail\"}",
        )?;
        let inbox = w.ensure_group(sid, "INBOX", 1)?;
        let archive = w.ensure_group(sid, "Archive", 1)?;

        let r1 = w.commit_maildir_scan(MaildirScanCommit {
            group_id: inbox,
            rel_path: "INBOX".to_owned(),
            cur_mtime_ns: 100,
            new_mtime_ns: 200,
            scanned_at: 1000,
            added: vec![sample_new_entry(
                "1700.M1,U=7",
                "new",
                "1700.M1,U=7",
                "",
                "same@example.org",
            )],
            updated: Vec::new(),
            removed: Vec::new(),
        })?;
        assert_eq!(r1.added, 1);
        assert_eq!(r1.unread, 1);
        let aid = r1.added_aids[0];

        // Same Message-ID in a second Maildir folder stays unread.
        let r2 = w.commit_maildir_scan(MaildirScanCommit {
            group_id: archive,
            rel_path: "Archive".to_owned(),
            cur_mtime_ns: 100,
            new_mtime_ns: 200,
            scanned_at: 1001,
            added: vec![sample_new_entry(
                "1701.M2,U=9",
                "cur",
                "1701.M2,U=9:2,",
                "",
                "same@example.org",
            )],
            updated: Vec::new(),
            removed: Vec::new(),
        })?;
        assert_eq!(r2.added_aids[0], aid);
        assert_eq!(r2.unread, 1);

        // Mark read locally in INBOX: GroupLocal must NOT propagate
        // read to Archive.
        let aid_u32 = u32::try_from(aid.get()).unwrap_or(0);
        let mb = w.apply_mark_batch(
            inbox,
            vec![aid_u32],
            MarkAction::Read,
        )?;
        assert_eq!(mb.unread, 0);
        assert!(mb.xref.is_empty());

        let reader = StoreReader::open(&db)?;
        let arch_unread: i64 = reader.with_conn(|c| {
            Ok(c.query_row(
                "SELECT unread FROM group_info WHERE id = ?1",
                [archive.get()],
                |r| r.get(0),
            )?)
        })?;
        assert_eq!(arch_unread, 1);
        assert!(matches!(
            reader.body_locator_for_aid(aid)?,
            Some(BodyLocator::Maildir(_))
        ));

        // Incremental rescan where disk_flags stayed "" (only moved
        // new->cur) MUST NOT revert INBOX's local Read mark!
        let r3 = w.commit_maildir_scan(MaildirScanCommit {
            group_id: inbox,
            rel_path: "INBOX".to_owned(),
            cur_mtime_ns: 150,
            new_mtime_ns: 250,
            scanned_at: 1002,
            added: Vec::new(),
            updated: vec![MaildirUpdatedEntry {
                artnum: 1,
                aid,
                subdir: "cur".to_owned(),
                filename: "1700.M1,U=7:2,F".to_owned(),
                uid: Some(7),
                old_disk_flags: String::new(),
                new_disk_flags: "F".to_owned(),
                size: 128,
                mtime_ns: 1_500,
            }],
            removed: Vec::new(),
        })?;
        assert_eq!(r3.updated, 1);
        assert_eq!(r3.unread, 0, "local Read mark must not revert");
        let gm = w.global_marks()?;
        assert!(
            gm.bitmap(GlobalMarkKind::TickedAny).contains(aid_u32)
        );
        assert!(
            !gm.bitmap(GlobalMarkKind::ReadAll).contains(aid_u32)
        );

        let ver = reader.verify()?;
        assert!(ver.ok, "verify errors: {:?}", ver.errors);
        assert_eq!(ver.strict_tables, 25);

        w.shutdown()?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn expiry_exempts_maildir_and_protects_cross_protocol_mid()
    -> Result<(), StoreError> {
        let (dir, db) = tmp_db("expiry");
        let w = StoreWriter::open(&db)?;
        let nntp_sid = w.ensure_server("nntp", "news", "{}")?;
        let md_sid = w.ensure_server(
            "maildir",
            "mail",
            "{\"path\":\"/var/mail\"}",
        )?;
        let nntp_gid = w.ensure_group(nntp_sid, "g.test", 0)?;
        let md_gid = w.ensure_group(md_sid, "INBOX", 1)?;

        // Seed NNTP overview + cache pack body.
        let ov = OverviewRow::from_fields(OverviewFields {
            group_name: "g.test",
            num: 1,
            subject: "Cross".to_owned(),
            author: "Bob <b@example.org>".to_owned(),
            date_raw: "Mon, 01 Jan 2024 00:00:00 +0000",
            mid_raw: "<cross@example.org>",
            refs_raw: "",
            bytes: Some(200),
            lines: Some(4),
        })
        .ok_or_else(|| StoreError::InvalidInput("bad ov".into()))?;
        w.import_overviews(nntp_sid, vec![ov])?;

        let reader = StoreReader::open(&db)?;
        let aid = Aid::new(
            reader
                .lookup_by_mid("<cross@example.org>")?
                .ok_or_else(|| StoreError::NotFound("mid".into()))?
                .aid,
        );

        w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)?;
        let pid = PackId::new(1)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        let loc = PackLoc::new(pid, 64)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        let pack_meta = PackMetaUpdate {
            pack_id: pid,
            pool: 1,
            generation: 1,
            path: dir.join("pk-1.nnpk").display().to_string(),
            dict_id: 0,
            level: 3,
            state: 0,
            frames: 1,
            bytes: 256,
            live_frames: 1,
            live_bytes: 120,
            sealed: None,
        };
        w.record_fetched_bodies(
            vec![FetchedBodyUpdate {
                aid,
                loc,
                body_h: [1u8; 16],
                bytes: 200,
                mime_class: Some(0),
                extra: None,
            }],
            Some(pack_meta),
        )?;

        // Same Message-ID also arrives in external Maildir.
        let md_res = w.commit_maildir_scan(MaildirScanCommit {
            group_id: md_gid,
            rel_path: "INBOX".to_owned(),
            cur_mtime_ns: 10,
            new_mtime_ns: 10,
            scanned_at: 2000,
            added: vec![sample_new_entry(
                "1700.M9",
                "cur",
                "1700.M9:2,",
                "",
                "cross@example.org",
            )],
            updated: Vec::new(),
            removed: Vec::new(),
        })?;
        assert_eq!(md_res.added_aids[0], aid);

        // SQL expiry candidates must exclude maildir groups.
        assert!(reader.group_expiry_candidates(md_gid)?.is_empty());
        assert_eq!(
            reader.group_expiry_candidates(nntp_gid)?.len(),
            1
        );

        // Expiring the NNTP cache frame clears article.loc and
        // decrements pack counters, but MUST keep state=Fetched and
        // MUST NOT enqueue index_queue(op=3).
        let iq_before = reader.index_queue_stats()?.pending;
        let expired =
            w.expire_article_bodies(vec![ExpireBodyItem {
                aid,
                old_loc: loc,
                comp_bytes: 120,
            }])?;
        assert_eq!(expired, 1);

        let art = reader
            .article_locs(&[aid])?
            .pop()
            .ok_or_else(|| StoreError::NotFound("art".into()))?;
        assert_eq!(art.state, ArticleState::Fetched.as_i64());
        assert!(art.loc.is_none());
        assert_eq!(
            reader.index_queue_stats()?.pending,
            iq_before,
            "op=3 must not be enqueued while maildir_entry is live"
        );
        assert!(matches!(
            reader.body_locator_for_aid(aid)?,
            Some(BodyLocator::Maildir(_))
        ));

        // forget_article_headers must skip maildir-backed aid.
        assert_eq!(w.forget_article_headers(vec![aid])?, 0);

        // Refresh location after ENOENT relocation works.
        let ok =
            w.refresh_maildir_entry_location(MaildirEntryRefresh {
                group_id: md_gid,
                epoch: Epoch::new(0),
                artnum: 1,
                subdir: "cur".to_owned(),
                filename: "1700.M9:2,S".to_owned(),
                uid: None,
                disk_flags: "S".to_owned(),
                size: 200,
                mtime_ns: 3000,
            })?;
        assert!(ok);

        // Removing the sole active membership via Maildir scan must
        // set XFLAG_FORGOTTEN and enqueue index_queue op=4 so SQLite
        // live counts and Tantivy stay strictly aligned.
        let md_only_mid = "<maildir-only-del@example.org>";
        let md_only_res =
            w.commit_maildir_scan(MaildirScanCommit {
                group_id: md_gid,
                rel_path: "INBOX".to_owned(),
                cur_mtime_ns: 4000,
                new_mtime_ns: 4000,
                scanned_at: 4000,
                added: vec![MaildirNewEntry {
                    mid: md_only_mid.to_owned(),
                    mid_h: crate::mid_hash(md_only_mid),
                    subject: "Temp".to_owned(),
                    author: "Bob <b@example.org>".to_owned(),
                    date: Some(4000),
                    lines: Some(2),
                    mime_class: Some(0),
                    body_h: Some([2u8; 16]),
                    subj_h: None,
                    refs: None,
                    ref_mids: Vec::new(),
                    refs_malformed: false,
                    extra: None,
                    subdir: "cur".to_owned(),
                    filename: "1701.M2:2,".to_owned(),
                    base_prefix: "1701.M2".to_owned(),
                    uid: None,
                    disk_flags: String::new(),
                    size: 40,
                    mtime_ns: 4000,
                }],
                updated: Vec::new(),
                removed: Vec::new(),
            })?;
        assert_eq!(md_only_res.added, 1);
        let del_aid = md_only_res.added_aids[0];
        let del_num = reader
            .group_article_artnums_for_aids(md_gid, &[del_aid])?[0]
            .1;
        let rem_res = w.commit_maildir_scan(MaildirScanCommit {
            group_id: md_gid,
            rel_path: "INBOX".to_owned(),
            cur_mtime_ns: 5000,
            new_mtime_ns: 5000,
            scanned_at: 5000,
            added: Vec::new(),
            updated: Vec::new(),
            removed: vec![MaildirRemovedEntry {
                artnum: del_num,
                aid: del_aid,
            }],
        })?;
        assert_eq!(rem_res.removed, 1);
        let xflags: i64 = reader.with_conn(|c| {
            Ok(c.query_row(
                "SELECT xflags FROM article WHERE id = ?1",
                [del_aid.get()],
                |r| r.get(0),
            )?)
        })?;
        assert_ne!(xflags & XFLAG_FORGOTTEN, 0);

        let ver = reader.verify()?;
        assert!(ver.ok, "verify errors: {:?}", ver.errors);

        w.shutdown()?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
