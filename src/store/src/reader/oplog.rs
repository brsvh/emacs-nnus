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

//! Read-only SQLite queries for `sync_oplog`, writable mail
//! `Expirable` candidates, and article transfer metadata.

use std::collections::HashMap;

use nnus_core::{Aid, Epoch, GroupId};
use rusqlite::{OptionalExtension, params_from_iter};

use super::StoreReader;
use super::types::MaildirEntryRow;
use crate::StoreError;
use crate::marks::ArticleMark;
use crate::oplog::{
    ArticleTransferMarks, MailExpiryCandidate, OplogOp, OplogRow,
    OplogState, OplogStats,
};
use crate::recovery::load_group_mark_bitmap;
use crate::state::ArticleState;

/// Row-level `sync_oplog` bit: pending or in-flight write-back.
pub const OPLOG_ROW_PENDING: u8 = 1 << 0;

/// Row-level `sync_oplog` bit: conflict or failed write-back.
pub const OPLOG_ROW_FAILED: u8 = 1 << 1;

/// Group-level and per-article `sync_oplog` summary for Summary
/// window projections on writable `imap`/`maildir` groups.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GroupOplogSummary {
    /// Total pending or in-flight `sync_oplog` rows for the group.
    pub pending: usize,
    /// Total conflict or failed `sync_oplog` rows for the group.
    pub failed: usize,
    /// Bitmask (`OPLOG_ROW_PENDING` / `OPLOG_ROW_FAILED`) keyed by
    /// active-epoch `artnum` for rows in the requested slice.
    pub by_artnum: HashMap<u32, u8>,
}

impl StoreReader {
    /// Return aggregate row counts across `sync_oplog` states.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn oplog_stats(&self) -> Result<OplogStats, StoreError> {
        let mut stats = OplogStats::default();
        {
            let mut stmt = self.conn.prepare_cached(concat!(
                "SELECT state, COUNT(*) FROM sync_oplog ",
                "GROUP BY state"
            ))?;
            let mut rows = stmt.query([])?;
            while let Some(r) = rows.next()? {
                let st: i64 = r.get(0)?;
                let cnt =
                    usize::try_from(r.get::<_, i64>(1)?).unwrap_or(0);
                match OplogState::from_i64(st) {
                    Some(OplogState::Pending) => stats.pending = cnt,
                    Some(OplogState::InFlight) => {
                        stats.inflight = cnt;
                    }
                    Some(OplogState::Done) => stats.done = cnt,
                    Some(OplogState::Conflict) => {
                        stats.conflict = cnt;
                    }
                    Some(OplogState::Failed) => stats.failed = cnt,
                    None => {}
                }
            }
        }
        let pending_groups: i64 = self.conn.query_row(
            concat!(
                "SELECT COUNT(DISTINCT grp) FROM sync_oplog ",
                "WHERE state IN (0, 1)"
            ),
            [],
            |r| r.get(0),
        )?;
        stats.pending_groups =
            usize::try_from(pending_groups).unwrap_or(0);
        Ok(stats)
    }

    /// Return per-group `(pending_or_inflight, conflict_or_failed)`
    /// counts from `sync_oplog` in a single grouped query, omitting
    /// completed (`state = 2`) rows.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn oplog_group_counts(
        &self,
    ) -> Result<HashMap<i64, (u32, u32)>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT grp, ",
            "  SUM(CASE WHEN state IN (0, 1) THEN 1 ELSE 0 END), ",
            "  SUM(CASE WHEN state IN (3, 4) THEN 1 ELSE 0 END) ",
            "FROM sync_oplog ",
            "WHERE state != 2 ",
            "GROUP BY grp"
        ))?;
        let mut rows = stmt.query([])?;
        let mut out = HashMap::new();
        while let Some(r) = rows.next()? {
            let grp: i64 = r.get(0)?;
            let pend =
                u32::try_from(r.get::<_, i64>(1)?).unwrap_or(0);
            let fail =
                u32::try_from(r.get::<_, i64>(2)?).unwrap_or(0);
            if pend > 0 || fail > 0 {
                out.insert(grp, (pend, fail));
            }
        }
        Ok(out)
    }

    /// Return distinct group IDs that currently have at least one
    /// `Pending` (`state = 0`) row in `sync_oplog`, ordered by oldest
    /// queued sequence first.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn oplog_pending_groups(
        &self,
    ) -> Result<Vec<GroupId>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT grp FROM sync_oplog ",
            "WHERE state = 0 AND state IN (0, 1) ",
            "GROUP BY grp ORDER BY MIN(seq) ASC"
        ))?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(GroupId::new(r.get(0)?));
        }
        Ok(out)
    }

    /// Return up to `limit` rows from `sync_oplog`, optionally
    /// filtered by `group_id` and `state`, ordered by ascending
    /// `seq`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn oplog_entries(
        &self,
        group_id: Option<GroupId>,
        state: Option<OplogState>,
        limit: usize,
    ) -> Result<Vec<OplogRow>, StoreError> {
        let lim = i64::try_from(limit.max(1)).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT seq, grp, epoch, artnum, op, arg, base_modseq, ",
            "state, tries, created, error ",
            "FROM sync_oplog ",
            "WHERE (?1 IS NULL OR grp = ?1) ",
            "  AND (?2 IS NULL OR state = ?2) ",
            "ORDER BY seq ASC LIMIT ?3"
        ))?;
        let grp_param = group_id.map(GroupId::get);
        let st_param = state.map(OplogState::as_i64);
        let mut rows = stmt.query((grp_param, st_param, lim))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            if let Some(item) = decode_oplog_row(r)? {
                out.push(item);
            }
        }
        Ok(out)
    }

    /// Return the active-epoch article count inside `group_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group_id` does not exist
    /// or [`StoreError::Sqlite`] on query failure.
    pub fn group_article_count(
        &self,
        group_id: GroupId,
    ) -> Result<usize, StoreError> {
        let epoch: i64 = self
            .conn
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group_id.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!(
                    "group {}",
                    group_id.get()
                ))
            })?;
        let cnt: i64 = self.conn.query_row(
            concat!(
                "SELECT COUNT(*) FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2"
            ),
            (group_id.get(), epoch),
            |r| r.get(0),
        )?;
        Ok(usize::try_from(cnt).unwrap_or(0))
    }

    /// Resolve active-epoch `(aid, artnum)` mappings in `group_id`
    /// for each requested `aid` in input order (omitting absent IDs).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group_id` does not exist
    /// or [`StoreError::Sqlite`] on query failure.
    pub fn group_article_artnums_for_aids(
        &self,
        group_id: GroupId,
        aids: &[Aid],
    ) -> Result<Vec<(Aid, u32)>, StoreError> {
        let epoch: i64 = self
            .conn
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group_id.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!(
                    "group {}",
                    group_id.get()
                ))
            })?;
        if aids.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT artnum FROM group_article ",
            "WHERE grp = ?1 AND epoch = ?2 AND aid = ?3 ",
            "ORDER BY artnum ASC LIMIT 1"
        ))?;
        let mut out = Vec::with_capacity(aids.len());
        for &aid in aids {
            if let Some(raw) = stmt
                .query_row((group_id.get(), epoch, aid.get()), |r| {
                    r.get::<_, i64>(0)
                })
                .optional()?
                && let Ok(num) = u32::try_from(raw)
            {
                out.push((aid, num));
            }
        }
        Ok(out)
    }

    /// Return the current user mark snapshot (`Read`, `Ticked`,
    /// `Replied`, `Forwarded`, `Expirable`) for `(group_id, artnum)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_article_transfer_marks(
        &self,
        group_id: GroupId,
        artnum: u32,
    ) -> Result<ArticleTransferMarks, StoreError> {
        let (_, _, read_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Read,
        )?;
        let (_, _, tick_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Ticked,
        )?;
        let (_, _, rep_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Replied,
        )?;
        let (_, _, fwd_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Forwarded,
        )?;
        let (_, _, exp_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Expirable,
        )?;
        Ok(ArticleTransferMarks {
            read: read_bm.contains(artnum),
            ticked: tick_bm.contains(artnum),
            replied: rep_bm.contains(artnum),
            forwarded: fwd_bm.contains(artnum),
            expirable: exp_bm.contains(artnum),
        })
    }

    /// Return group-level `sync_oplog` counts (`pending`, `failed`)
    /// and per-`artnum` row status flags for `slice_artnums` in one
    /// batch query (omitting the row query when counts are zero).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_oplog_summary(
        &self,
        group_id: GroupId,
        epoch: Epoch,
        slice_artnums: &[u32],
    ) -> Result<GroupOplogSummary, StoreError> {
        let mut summary = GroupOplogSummary::default();
        {
            let mut stmt = self.conn.prepare_cached(concat!(
                "SELECT state, COUNT(*) FROM sync_oplog ",
                "WHERE grp = ?1 AND state IN (0, 1, 3, 4) ",
                "GROUP BY state"
            ))?;
            let mut rows = stmt.query([group_id.get()])?;
            while let Some(r) = rows.next()? {
                let st: i64 = r.get(0)?;
                let cnt =
                    usize::try_from(r.get::<_, i64>(1)?).unwrap_or(0);
                match OplogState::from_i64(st) {
                    Some(
                        OplogState::Pending | OplogState::InFlight,
                    ) => {
                        summary.pending =
                            summary.pending.saturating_add(cnt);
                    }
                    Some(
                        OplogState::Conflict | OplogState::Failed,
                    ) => {
                        summary.failed =
                            summary.failed.saturating_add(cnt);
                    }
                    _ => {}
                }
            }
        }
        if (summary.pending == 0 && summary.failed == 0)
            || slice_artnums.is_empty()
        {
            return Ok(summary);
        }
        for chunk in slice_artnums.chunks(500) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                concat!(
                    "SELECT artnum, state FROM sync_oplog ",
                    "WHERE grp = ? AND epoch = ? ",
                    "  AND state IN (0, 1, 3, 4) ",
                    "  AND artnum IN ({})"
                ),
                placeholders
            );
            let mut params: Vec<i64> =
                Vec::with_capacity(2 + chunk.len());
            params.push(group_id.get());
            params.push(epoch.get());
            for &n in chunk {
                params.push(i64::from(n));
            }
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(params_from_iter(params))?;
            while let Some(r) = rows.next()? {
                let raw_num: i64 = r.get(0)?;
                let st: i64 = r.get(1)?;
                let Ok(artnum) = u32::try_from(raw_num) else {
                    continue;
                };
                let bit = match OplogState::from_i64(st) {
                    Some(
                        OplogState::Pending | OplogState::InFlight,
                    ) => OPLOG_ROW_PENDING,
                    Some(
                        OplogState::Conflict | OplogState::Failed,
                    ) => OPLOG_ROW_FAILED,
                    _ => 0,
                };
                if bit != 0 {
                    *summary.by_artnum.entry(artnum).or_insert(0) |=
                        bit;
                }
            }
        }
        Ok(summary)
    }

    /// Batch-fetch `maildir_entry.size` for active-epoch `artnums`
    /// lacking `article.bytes`, hitting
    /// `PRIMARY KEY (grp, epoch, artnum)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn maildir_entry_sizes_batch(
        &self,
        group_id: GroupId,
        epoch: Epoch,
        artnums: &[u32],
    ) -> Result<HashMap<u32, i64>, StoreError> {
        let mut out = HashMap::new();
        if artnums.is_empty() {
            return Ok(out);
        }
        for chunk in artnums.chunks(500) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                concat!(
                    "SELECT artnum, size FROM maildir_entry ",
                    "WHERE grp = ? AND epoch = ? ",
                    "  AND artnum IN ({})"
                ),
                placeholders
            );
            let mut params: Vec<i64> =
                Vec::with_capacity(2 + chunk.len());
            params.push(group_id.get());
            params.push(epoch.get());
            for &n in chunk {
                params.push(i64::from(n));
            }
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(params_from_iter(params))?;
            while let Some(r) = rows.next()? {
                let raw_num: i64 = r.get(0)?;
                let size: i64 = r.get(1)?;
                if let Ok(artnum) = u32::try_from(raw_num)
                    && size > 0
                {
                    out.insert(artnum, size);
                }
            }
        }
        Ok(out)
    }

    /// Look up one `maildir_entry` row by primary key `(group_id,
    /// epoch, artnum)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn maildir_entry_for_artnum(
        &self,
        group_id: GroupId,
        epoch: Epoch,
        artnum: u32,
    ) -> Result<Option<MaildirEntryRow>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT grp, epoch, artnum, aid, subdir, filename, ",
            "base_prefix, uid, disk_flags, size, mtime_ns ",
            "FROM maildir_entry ",
            "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
        ))?;
        let row = stmt
            .query_row(
                (group_id.get(), epoch.get(), i64::from(artnum)),
                |r| {
                    Ok(MaildirEntryRow {
                        group_id: GroupId::new(r.get(0)?),
                        epoch: Epoch::new(r.get(1)?),
                        artnum,
                        aid: Aid::new(r.get(3)?),
                        subdir: r.get(4)?,
                        filename: r.get(5)?,
                        base_prefix: r.get(6)?,
                        uid: r.get(7)?,
                        disk_flags: r.get(8)?,
                        size: r.get(9)?,
                        mtime_ns: r.get(10)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Return active-epoch `Expirable` (`E`) articles in `group_id`
    /// eligible for writable-mail expiry (`delete` or archive move).
    ///
    /// Skips articles protected by `Ticked`, `Dormant`, or
    /// `ArticleState::Persistent`.  When `cutoff_unix` is `Some(ts)`,
    /// requires `COALESCE(article.arrived, article.date, 0) <= ts`;
    /// when `None` (immediate expiry), all unprotected `Expirable`
    /// articles qualify.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group_id` does not exist
    /// or [`StoreError::Sqlite`] on query failure.
    pub fn mail_expiry_candidates(
        &self,
        group_id: GroupId,
        cutoff_unix: Option<i64>,
    ) -> Result<Vec<MailExpiryCandidate>, StoreError> {
        let epoch: i64 = self
            .conn
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group_id.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!(
                    "group {}",
                    group_id.get()
                ))
            })?;
        let (_, _, exp_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Expirable,
        )?;
        if exp_bm.is_empty() {
            return Ok(Vec::new());
        }
        let (_, _, tick_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Ticked,
        )?;
        let (_, _, dorm_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Dormant,
        )?;

        let persist_st = ArticleState::Persistent.as_i64();
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.aid, a.state, ",
            "  COALESCE(a.arrived, a.date, 0) ",
            "FROM group_article ga ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND ga.epoch = ?2 AND ga.artnum = ?3"
        ))?;

        let mut out = Vec::new();
        for artnum in exp_bm.iter() {
            if tick_bm.contains(artnum) || dorm_bm.contains(artnum) {
                continue;
            }
            let row: Option<(i64, i64, i64)> = stmt
                .query_row(
                    (group_id.get(), epoch, i64::from(artnum)),
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((aid, state, ts)) = row else {
                continue;
            };
            if state == persist_st {
                continue;
            }
            if let Some(cut) = cutoff_unix
                && ts > cut
            {
                continue;
            }
            out.push(MailExpiryCandidate {
                aid: Aid::new(aid),
                artnum,
                epoch: Epoch::new(epoch),
                timestamp: ts,
            });
        }
        Ok(out)
    }
}

pub(crate) fn decode_oplog_row(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<Option<OplogRow>> {
    let artnum_i64: i64 = r.get(3)?;
    let op_i64: i64 = r.get(4)?;
    let state_i64: i64 = r.get(7)?;
    let (Ok(artnum), Some(op), Some(state)) = (
        u32::try_from(artnum_i64),
        OplogOp::from_i64(op_i64),
        OplogState::from_i64(state_i64),
    ) else {
        return Ok(None);
    };
    Ok(Some(OplogRow {
        seq: r.get(0)?,
        group_id: GroupId::new(r.get(1)?),
        epoch: Epoch::new(r.get(2)?),
        artnum,
        op,
        arg: r.get(5)?,
        base_modseq: r.get(6)?,
        state,
        tries: r.get(8)?,
        created: r.get(9)?,
        error: r.get(10)?,
    }))
}
