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

//! Transactional IMAP incremental sync commits, keyword/label
//! persistence, `sflags` delta merging, `UIDVALIDITY` epoch reset
//! with zero-redownload body reuse, and 30-day orphan cleanup.
//!
//! # Invariants
//!
//! - **Delta-only flag sync**: when an existing UID's server flags
//!   update, only `old_sflags ^ new_sflags` transitions are applied
//!   to local `mark` bitmaps so local read state never regresses
//!   during read-only IMAP sync.
//! - **Group-local marks & single-writer tail**: IMAP mailboxes
//!   never propagate `\Seen` across sibling groups, and every commit
//!   updates `global_marks` atomically before `COMMIT`.
//! - **`UIDVALIDITY` body reuse**: resetting `group_info.epoch`
//!   preserves old-epoch `group_article` rows for 30 days, archives
//!   old `mark` bitmaps under `kind = 100 + kind`, and rematches
//!   re-discovered messages to their existing `article.loc` without
//!   re-downloading bodies.

mod apply;
mod marks;

use std::collections::{HashMap, HashSet};

use nnus_core::{Aid, Epoch, GroupId, ServerId};
use rusqlite::OptionalExtension;
use serde::Serialize;

use self::apply::{
    ImapApplyCtx, apply_imap_flag_updates, apply_imap_new_messages,
    apply_imap_vanished,
};
use self::marks::{
    ArchivedEpochMarks, ImapMarkBuffers, merge_json_params,
};
use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::marks_global::{
    enqueue_group_reindex_in_tx, next_index_seq_in_tx,
    recalc_global_marks_in_tx, write_sync_range_bitmap,
};
use crate::StoreError;
use crate::marks::{ArticleMark, SyncRange, serialize_bitmap};
use crate::recovery::{
    compute_group_unread, load_group_mark_bitmap,
    load_sync_range_bitmap,
};

/// Newly discovered IMAP message header ready for batched SQLite
/// commit.
#[derive(Debug, Clone)]
pub struct ImapNewMessage {
    /// Mailbox-scoped IMAP UID.
    pub uid: u32,
    /// Normalized `Message-ID` (or deterministic fallback).
    pub mid: String,
    /// `XXH3-64` hash of normalized `Message-ID`.
    pub mid_h: i64,
    /// Optional Gmail 64-bit unique message ID (`X-GM-MSGID`).
    pub gm_msgid: Option<u64>,
    /// Decoded UTF-8 subject line.
    pub subject: String,
    /// Decoded UTF-8 author (`From`) line.
    pub author: String,
    /// Message `Date` header timestamp (Unix seconds).
    pub date: Option<i64>,
    /// Server `INTERNALDATE` arrival timestamp (Unix seconds).
    pub arrived: Option<i64>,
    /// Raw RFC 5322 byte size (`RFC822.SIZE`).
    pub bytes: i64,
    /// Packed `References` hash BLOB.
    pub refs: Option<Vec<u8>>,
    /// Ordered normalized `References` + `In-Reply-To` IDs.
    pub ref_mids: Vec<String>,
    /// True if raw `References` contained malformed tokens.
    pub refs_malformed: bool,
    /// Normalized subject hash when `refs` is `None`.
    pub subj_h: Option<i64>,
    /// Optional JSON metadata (`to`, `cc`, `keywords`, `gm_msgid`).
    pub extra: Option<String>,
    /// Standard IMAP flag bitmask (`bit0 \Seen`, `bit1 \Answered`,
    /// `bit2 \Flagged`, `bit3 \Deleted`, `bit4 \Draft`).
    pub sflags: i64,
    /// Optional RFC 7162 `MODSEQ`.
    pub modseq: Option<u64>,
    /// Custom IMAP keywords and/or Gmail `X-GM-LABELS`.
    pub keywords: Vec<String>,
}

/// Server flag / modseq / keyword delta for an existing IMAP UID.
#[derive(Debug, Clone)]
pub struct ImapFlagChange {
    /// Mailbox-scoped IMAP UID.
    pub uid: u32,
    /// Updated standard IMAP flag bitmask.
    pub sflags: i64,
    /// Optional updated RFC 7162 `MODSEQ`.
    pub modseq: Option<u64>,
    /// Optional replacement keyword/label list (`Some` overwrites
    /// `group_article_kw` for this UID).
    pub keywords: Option<Vec<String>>,
}

/// One transactional IMAP mailbox sync batch.
#[derive(Debug, Clone)]
pub struct ImapSyncBatch {
    /// Target mailbox group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Owning IMAP server identifier (`server.id`).
    pub server_id: ServerId,
    /// Mailbox `UIDVALIDITY` epoch.
    pub uidvalidity: u32,
    /// Optional updated `HIGHESTMODSEQ`.
    pub highest_modseq: Option<u64>,
    /// Optional `EXISTS` count.
    pub exists: Option<u32>,
    /// Optional `UIDNEXT` high watermark.
    pub uidnext: Option<u32>,
    /// Optional `ov_low` watermark update.
    pub ov_low: Option<u32>,
    /// Optional `ov_high` watermark update.
    pub ov_high: Option<u32>,
    /// Newly fetched header rows.
    pub new_messages: Vec<ImapNewMessage>,
    /// Flag/keyword updates on existing UIDs.
    pub flag_updates: Vec<ImapFlagChange>,
    /// Expunged/vanished UIDs to remove from the active epoch.
    pub vanished_uids: Vec<u32>,
    /// Current Unix timestamp (seconds).
    pub now: i64,
}

/// Summary returned after committing one [`ImapSyncBatch`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ImapSyncBatchResult {
    /// Active mailbox epoch after commit.
    pub epoch: i64,
    /// Newly inserted `group_article` rows.
    pub added: usize,
    /// Re-matched existing `article` rows (e.g. Gmail cross-folder or
    /// `UIDVALIDITY` rematch).
    pub rematched_articles: usize,
    /// Existing `article` rows whose cached `.nnpk` body was reused
    /// without re-downloading.
    pub bodies_reused: usize,
    /// Existing UIDs whose `sflags` / keywords were updated.
    pub flags_updated: usize,
    /// Vanished/expunged UIDs removed from the active epoch.
    pub vanished: usize,
    /// Updated cached `group_info.unread` count.
    pub unread: i64,
    /// `Aid`s newly inserted or upgraded (for JWZ stitching).
    #[serde(skip)]
    pub added_aids: Vec<Aid>,
}

impl StoreWriter {
    /// Update `group_info.params` JSON (e.g. `SPECIAL-USE` role and
    /// hierarchy delimiter) for named mailboxes under `server`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn update_imap_mailbox_params(
        &self,
        server: ServerId,
        params: Vec<(String, String)>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::UpdateImapMailboxParams {
            server,
            params,
            reply,
        })
    }

    /// Begin an IMAP `UIDVALIDITY` epoch reset on `group`: archive
    /// active mark bitmaps to `kind = 100 + kind`, advance
    /// `group_info.epoch = new_uidvalidity`, reset `highest_modseq`
    /// and overview watermarks, and retain old-epoch `group_article`
    /// rows for 30 days as rematch orphans.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on missing group or SQLite failure.
    pub fn begin_imap_uidvalidity_reset(
        &self,
        group: GroupId,
        new_uidvalidity: u32,
        now: i64,
    ) -> Result<Epoch, StoreError> {
        self.call(|reply| WriteCmd::BeginImapUidvalidityReset {
            group,
            new_uidvalidity,
            now,
            reply,
        })
    }

    /// Commit one IMAP incremental sync batch atomically.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on missing group, SQLite error, or
    /// closed writer channel.
    pub fn commit_imap_sync_batch(
        &self,
        batch: ImapSyncBatch,
    ) -> Result<ImapSyncBatchResult, StoreError> {
        self.call(|reply| WriteCmd::CommitImapSyncBatch {
            batch: Box::new(batch),
            reply,
        })
    }

    /// Delete retained older-epoch orphan `group_article` and
    /// `group_article_kw` rows for `group` when `orphan_since <=
    /// cutoff_unix`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn prune_imap_orphan_epochs(
        &self,
        group: GroupId,
        cutoff_unix: i64,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::PruneImapOrphanEpochs {
            group,
            cutoff_unix,
            reply,
        })
    }
}

impl WriterEngine {
    pub(super) fn update_imap_mailbox_params(
        &mut self,
        server: ServerId,
        params: &[(String, String)],
    ) -> Result<usize, StoreError> {
        if params.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut sel = tx.prepare_cached(concat!(
            "SELECT id, params FROM group_info ",
            "WHERE server = ?1 AND name = ?2"
        ))?;
        let mut upd = tx.prepare_cached(
            "UPDATE group_info SET params = ?1 WHERE id = ?2",
        )?;
        let mut updated = 0usize;
        for (name, new_json) in params {
            let row: Option<(i64, Option<String>)> = sel
                .query_row((server.get(), name.as_str()), |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .optional()?;
            let Some((gid, existing)) = row else {
                continue;
            };
            let mut merged = existing
                .as_deref()
                .and_then(|s| {
                    serde_json::from_str::<serde_json::Value>(s).ok()
                })
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            if let Ok(serde_json::Value::Object(inc)) =
                serde_json::from_str::<serde_json::Value>(new_json)
            {
                for (k, v) in inc {
                    merged.insert(k, v);
                }
            }
            let out = serde_json::Value::Object(merged).to_string();
            upd.execute((&out, gid))?;
            updated += 1;
        }
        drop(sel);
        drop(upd);
        tx.commit()?;
        Ok(updated)
    }

    pub(super) fn begin_imap_uidvalidity_reset(
        &mut self,
        group: GroupId,
        new_uidvalidity: u32,
        now: i64,
    ) -> Result<Epoch, StoreError> {
        let tx = self.conn.transaction()?;
        let row: Option<(i64, Option<String>)> = tx
            .query_row(
                "SELECT epoch, params FROM group_info WHERE id = ?1",
                [group.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((old_epoch, params)) = row else {
            return Err(StoreError::NotFound(format!(
                "group {}",
                group.get()
            )));
        };
        let new_ep = i64::from(new_uidvalidity);
        if new_ep == old_epoch {
            return Ok(Epoch::new(old_epoch));
        }

        let mut affected = HashSet::new();
        {
            let mut stmt = tx.prepare_cached(concat!(
                "SELECT aid FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2"
            ))?;
            let mut rows = stmt.query((group.get(), old_epoch))?;
            while let Some(r) = rows.next()? {
                affected.insert(r.get::<_, i64>(0)?);
            }
        }

        if old_epoch != 0 {
            for kind in ArticleMark::ALL {
                let (ep, ver, bm) =
                    load_group_mark_bitmap(&tx, group.get(), kind)?;
                if !bm.is_empty() && ep == old_epoch {
                    let blob = serialize_bitmap(&bm)?;
                    tx.execute(
                        concat!(
                            "INSERT INTO mark(",
                            "grp, kind, epoch, bitmap, version",
                            ") VALUES (?1, ?2, ?3, ?4, ?5) ",
                            "ON CONFLICT(grp, kind) DO UPDATE SET ",
                            "epoch = excluded.epoch, ",
                            "bitmap = excluded.bitmap, ",
                            "version = excluded.version"
                        ),
                        (
                            group.get(),
                            100 + kind as i64,
                            old_epoch,
                            blob,
                            ver + 1,
                        ),
                    )?;
                }
            }
        }

        tx.execute(
            "DELETE FROM mark WHERE grp = ?1 AND kind < 100",
            [group.get()],
        )?;
        tx.execute(
            "DELETE FROM sync_range WHERE grp = ?1",
            [group.get()],
        )?;

        let updated_params = if old_epoch != 0 {
            Some(merge_json_params(
                params.as_deref(),
                "orphan_since",
                serde_json::json!(now),
            ))
        } else {
            params
        };
        tx.execute(
            concat!(
                "UPDATE group_info SET ",
                "epoch = ?1, highest_modseq = NULL, ",
                "ov_low = NULL, ov_high = 0, unread = 0, ",
                "params = ?2 ",
                "WHERE id = ?3"
            ),
            (new_ep, updated_params, group.get()),
        )?;

        if !affected.is_empty() {
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            enqueue_group_reindex_in_tx(
                &tx,
                &affected,
                &mut next_iq,
            )?;
            self.next_index_seq = next_iq;
        }
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(Epoch::new(new_ep))
    }

    pub(super) fn commit_imap_sync_batch(
        &mut self,
        batch: &ImapSyncBatch,
    ) -> Result<ImapSyncBatchResult, StoreError> {
        let tx = self.conn.transaction()?;
        let row: Option<(i64, i64, Option<i64>, i64)> = tx
            .query_row(
                concat!(
                    "SELECT server, epoch, ov_low, ov_high ",
                    "FROM group_info WHERE id = ?1"
                ),
                [batch.group_id.get()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((srv_id, stored_epoch, mut ov_low, mut ov_high)) =
            row
        else {
            return Err(StoreError::NotFound(format!(
                "group {}",
                batch.group_id.get()
            )));
        };
        let active_epoch = if stored_epoch == 0 {
            let ep = i64::from(batch.uidvalidity);
            tx.execute(
                "UPDATE group_info SET epoch = ?1 WHERE id = ?2",
                (ep, batch.group_id.get()),
            )?;
            ep
        } else {
            stored_epoch
        };

        let mut marks =
            ImapMarkBuffers::load(&tx, batch.group_id.get())?;
        let (_, mut ov_ver, mut ov_bm) = load_sync_range_bitmap(
            &tx,
            batch.group_id.get(),
            SyncRange::OvSynced,
        )?;
        let mut ov_dirty = false;

        let archived = ArchivedEpochMarks::load_if_present(
            &tx,
            batch.group_id.get(),
            active_epoch,
        )?;
        let mut next_aid: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), 0) + 1 FROM article",
            [],
            |r| r.get(0),
        )?;
        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;
        let mut kw_cache: HashMap<String, i64> = HashMap::new();
        let mut affected_aids: HashSet<i64> = HashSet::new();
        let mut res = ImapSyncBatchResult {
            epoch: active_epoch,
            ..ImapSyncBatchResult::default()
        };

        {
            let mut ctx = ImapApplyCtx {
                server_id: srv_id,
                group_id: batch.group_id.get(),
                epoch: active_epoch,
                now: batch.now,
                next_aid: &mut next_aid,
                next_iq: &mut next_iq,
                marks: &mut marks,
                ov_bm: &mut ov_bm,
                ov_dirty: &mut ov_dirty,
                archived: archived.as_ref(),
                kw_cache: &mut kw_cache,
                affected_aids: &mut affected_aids,
                res: &mut res,
            };
            apply_imap_new_messages(
                &tx,
                &mut ctx,
                &batch.new_messages,
            )?;
            apply_imap_flag_updates(
                &tx,
                &mut ctx,
                &batch.flag_updates,
            )?;
            apply_imap_vanished(&tx, &mut ctx, &batch.vanished_uids)?;
        }

        marks.flush(&tx, batch.group_id.get(), active_epoch)?;
        if ov_dirty {
            ov_ver += 1;
            write_sync_range_bitmap(
                &tx,
                batch.group_id.get(),
                SyncRange::OvSynced,
                active_epoch,
                ov_ver,
                &ov_bm,
            )?;
        }

        if let Some(lo) = batch.ov_low {
            let lo_i = i64::from(lo);
            ov_low = Some(ov_low.map_or(lo_i, |cur| cur.min(lo_i)));
        }
        if let Some(hi) = batch.ov_high {
            ov_high = ov_high.max(i64::from(hi));
        }
        let unread = compute_group_unread(
            &tx,
            batch.group_id.get(),
            active_epoch,
            &marks.maps[ArticleMark::Read as usize].1,
        )?;
        res.unread = unread;

        let hms_i64 =
            batch.highest_modseq.and_then(|v| i64::try_from(v).ok());
        let exists_i64 = batch.exists.map(i64::from);
        let high_i64 = batch
            .uidnext
            .map(|u| i64::from(u.saturating_sub(1)))
            .or_else(|| (ov_high > 0).then_some(ov_high));

        tx.execute(
            concat!(
                "UPDATE group_info SET ",
                "highest_modseq = COALESCE(?1, highest_modseq), ",
                "active_count = COALESCE(?2, active_count), ",
                "active_high = COALESCE(?3, active_high), ",
                "ov_low = ?4, ov_high = ?5, unread = ?6 ",
                "WHERE id = ?7"
            ),
            (
                hms_i64,
                exists_i64,
                high_i64,
                ov_low,
                ov_high,
                unread,
                batch.group_id.get(),
            ),
        )?;

        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected_aids,
        )?;
        tx.commit()?;
        self.next_index_seq = next_iq;
        self.apply_pending_global_marks(pending);
        Ok(res)
    }

    pub(super) fn prune_imap_orphan_epochs(
        &mut self,
        group: GroupId,
        cutoff_unix: i64,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        let row: Option<(i64, Option<String>)> = tx
            .query_row(
                "SELECT epoch, params FROM group_info WHERE id = ?1",
                [group.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((active_epoch, params)) = row else {
            return Ok(0);
        };
        let orphan_since = params
            .as_deref()
            .and_then(|s| {
                serde_json::from_str::<serde_json::Value>(s).ok()
            })
            .and_then(|v| v.get("orphan_since")?.as_i64());
        if orphan_since.is_some_and(|ts| ts > cutoff_unix) {
            return Ok(0);
        }
        tx.execute(
            concat!(
                "DELETE FROM group_article_kw ",
                "WHERE grp = ?1 AND epoch <> ?2"
            ),
            (group.get(), active_epoch),
        )?;
        let deleted = tx.execute(
            concat!(
                "DELETE FROM group_article ",
                "WHERE grp = ?1 AND epoch <> ?2"
            ),
            (group.get(), active_epoch),
        )?;
        tx.commit()?;
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use nnus_core::{PackId, PackLoc};

    use self::marks::{IMAP_BIT_FLAGGED, IMAP_BIT_SEEN};
    use super::*;
    use crate::hash::mid_hash;
    use crate::marks::MarkAction;
    use crate::reader::StoreReader;
    use crate::writer::types::{FetchedBodyUpdate, PackMetaUpdate};

    fn test_db() -> Result<
        (std::path::PathBuf, StoreWriter, StoreReader),
        StoreError,
    > {
        let dir = std::env::temp_dir().join(format!(
            "nnus-imap-store-test-{}-{}",
            std::process::id(),
            nnus_core::now_unix_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db)?;
        let r = StoreReader::open(&db)?;
        Ok((dir, w, r))
    }

    fn sample_msg(
        uid: u32,
        mid: &str,
        sflags: i64,
        keywords: Vec<String>,
        gm_msgid: Option<u64>,
    ) -> ImapNewMessage {
        let extra = gm_msgid.map(|id| {
            serde_json::json!({"gm_msgid": id}).to_string()
        });
        ImapNewMessage {
            uid,
            mid: mid.to_owned(),
            mid_h: mid_hash(mid),
            gm_msgid,
            subject: format!("Subject {uid}"),
            author: "Alice <alice@example.org>".to_owned(),
            date: Some(1_700_000_000 + i64::from(uid)),
            arrived: Some(1_700_000_000 + i64::from(uid)),
            bytes: 1024,
            refs: None,
            ref_mids: Vec::new(),
            refs_malformed: false,
            subj_h: None,
            extra,
            sflags,
            modseq: Some(10),
            keywords,
        }
    }

    #[test]
    fn imap_sync_sflags_delta_and_uidvalidity_reuses_bodies()
    -> Result<(), StoreError> {
        let (dir, w, r) = test_db()?;
        let sid = w.ensure_server("imap", "mail", "{}")?;
        let gid = w.ensure_group(sid, "INBOX", 1)?;

        let r1 = w.commit_imap_sync_batch(ImapSyncBatch {
            group_id: gid,
            server_id: sid,
            uidvalidity: 100,
            highest_modseq: Some(10),
            exists: Some(2),
            uidnext: Some(3),
            ov_low: Some(1),
            ov_high: Some(2),
            new_messages: vec![
                sample_msg(1, "m1@example.org", 0, vec![], None),
                sample_msg(
                    2,
                    "m2@example.org",
                    IMAP_BIT_SEEN | IMAP_BIT_FLAGGED,
                    vec!["$Important".to_owned()],
                    None,
                ),
            ],
            flag_updates: Vec::new(),
            vanished_uids: Vec::new(),
            now: 1_700_000_100,
        })?;
        assert_eq!(r1.added, 2);
        assert_eq!(r1.unread, 1);
        assert_eq!(
            r.group_article_keywords(gid, Epoch::new(100), 2)?,
            vec!["$Important"]
        );

        let aid1 = r1.added_aids[0];
        let aid1_u32 = u32::try_from(aid1.get()).unwrap_or(0);
        let mb = w.apply_mark_batch(
            gid,
            vec![aid1_u32],
            MarkAction::Read,
        )?;
        assert_eq!(mb.unread, 0);

        let pid = PackId::new(1)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        let loc = PackLoc::new(pid, 64)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))?;
        w.ensure_zdict_row(1, "imap:mail", &[1u8; 32], "d", 1)?;
        w.record_fetched_bodies(
            vec![FetchedBodyUpdate {
                aid: aid1,
                loc,
                body_h: [7u8; 16],
                bytes: 512,
                mime_class: Some(1),
                extra: None,
            }],
            Some(PackMetaUpdate {
                pack_id: pid,
                pool: 1,
                generation: 1,
                path: "cache/p1.nnpk".to_owned(),
                dict_id: 1,
                level: 3,
                state: 0,
                frames: 1,
                bytes: 512,
                live_frames: 1,
                live_bytes: 512,
                sealed: None,
            }),
        )?;

        let r2 = w.commit_imap_sync_batch(ImapSyncBatch {
            group_id: gid,
            server_id: sid,
            uidvalidity: 100,
            highest_modseq: Some(11),
            exists: Some(2),
            uidnext: Some(3),
            ov_low: None,
            ov_high: None,
            new_messages: Vec::new(),
            flag_updates: vec![ImapFlagChange {
                uid: 1,
                sflags: 0,
                modseq: Some(11),
                keywords: None,
            }],
            vanished_uids: Vec::new(),
            now: 1_700_000_200,
        })?;
        assert_eq!(r2.unread, 0);

        let ep =
            w.begin_imap_uidvalidity_reset(gid, 200, 1_700_000_300)?;
        assert_eq!(ep, Epoch::new(200));
        assert_eq!(r.imap_orphan_group_article_count(gid)?, 2);

        let r3 = w.commit_imap_sync_batch(ImapSyncBatch {
            group_id: gid,
            server_id: sid,
            uidvalidity: 200,
            highest_modseq: Some(1),
            exists: Some(1),
            uidnext: Some(51),
            ov_low: Some(50),
            ov_high: Some(50),
            new_messages: vec![sample_msg(
                50,
                "m1@example.org",
                0,
                vec![],
                None,
            )],
            flag_updates: Vec::new(),
            vanished_uids: Vec::new(),
            now: 1_700_000_305,
        })?;
        assert_eq!(r3.bodies_reused, 1);
        assert_eq!(r3.unread, 0);

        assert_eq!(
            w.prune_imap_orphan_epochs(gid, 1_700_000_299)?,
            0
        );
        assert_eq!(
            w.prune_imap_orphan_epochs(gid, 1_700_000_300 + 100)?,
            2
        );
        assert_eq!(r.imap_orphan_group_article_count(gid)?, 0);

        let _ = w.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
