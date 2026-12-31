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

//! Read-only SQLite queries for Maildir sidecar metadata, body
//! location resolution, and group export enumeration.

use std::collections::HashMap;

use nnus_core::{Aid, Epoch, GroupId, PackLoc};
use rusqlite::OptionalExtension;

use super::StoreReader;
use super::types::{
    ArticleLocHint, BodyLocator, GroupExportEntry,
    MaildirBodyLocation, MaildirEntryHit, MaildirEntryRow,
    MaildirFolderStateRow,
};
use crate::StoreError;
use crate::marks::ArticleMark;
use crate::recovery::load_group_mark_bitmap;

impl StoreReader {
    /// Return total active-epoch message bytes stored in
    /// `maildir_entry` per group in a single grouped query.
    ///
    /// Queries only `maildir_entry` joined to `group_info` on active
    /// epoch and never scans `article` or `group_article`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn maildir_group_bytes(
        &self,
    ) -> Result<HashMap<i64, u64>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT me.grp, COALESCE(SUM(me.size), 0) ",
            "FROM maildir_entry me ",
            "JOIN group_info g ",
            "  ON g.id = me.grp AND g.epoch = me.epoch ",
            "GROUP BY me.grp"
        ))?;
        let mut rows = stmt.query([])?;
        let mut out = HashMap::new();
        while let Some(r) = rows.next()? {
            let grp: i64 = r.get(0)?;
            let raw: i64 = r.get(1)?;
            if let Ok(bytes) = u64::try_from(raw)
                && bytes > 0
            {
                out.insert(grp, bytes);
            }
        }
        Ok(out)
    }

    /// Return persisted `maildir_folder_state` metadata for
    /// `group_id`, if present.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn maildir_folder_state(
        &self,
        group_id: GroupId,
    ) -> Result<Option<MaildirFolderStateRow>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT grp, rel_path, cur_mtime_ns, new_mtime_ns, ",
            "last_scan ",
            "FROM maildir_folder_state WHERE grp = ?1"
        ))?;
        let row = stmt
            .query_row([group_id.get()], |r| {
                Ok(MaildirFolderStateRow {
                    group_id: GroupId::new(r.get(0)?),
                    rel_path: r.get(1)?,
                    cur_mtime_ns: r.get(2)?,
                    new_mtime_ns: r.get(3)?,
                    last_scan: r.get(4)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Return all `maildir_entry` rows for `(group_id, epoch)` in
    /// ascending `artnum` order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn maildir_entries_for_group(
        &self,
        group_id: GroupId,
        epoch: Epoch,
    ) -> Result<Vec<MaildirEntryRow>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT grp, epoch, artnum, aid, subdir, filename, ",
            "base_prefix, uid, disk_flags, size, mtime_ns ",
            "FROM maildir_entry ",
            "WHERE grp = ?1 AND epoch = ?2 ",
            "ORDER BY artnum ASC"
        ))?;
        let mut rows = stmt.query((group_id.get(), epoch.get()))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let artnum_i64: i64 = r.get(2)?;
            let Ok(artnum) = u32::try_from(artnum_i64) else {
                continue;
            };
            out.push(MaildirEntryRow {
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
            });
        }
        Ok(out)
    }

    /// Fast primary-key lookup of `(article.loc, article.bytes)`
    /// without loading full header metadata or parent chains.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_loc_hint(
        &self,
        aid: Aid,
    ) -> Result<Option<ArticleLocHint>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT loc, bytes FROM article WHERE id = ?1",
        )?;
        let row: Option<(Option<i64>, Option<i64>)> = stmt
            .query_row([aid.get()], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        Ok(row.map(|(raw_loc, raw_bytes)| ArticleLocHint {
            loc: raw_loc.and_then(|v| PackLoc::from_raw(v).ok()),
            bytes: raw_bytes.and_then(|b| u64::try_from(b).ok()),
        }))
    }

    /// Fast index-only lookup of the first `maildir_entry` row for
    /// `aid` via `maildir_entry_aid` without joining server or folder
    /// metadata tables.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn maildir_entry_hit_for_aid(
        &self,
        aid: Aid,
    ) -> Result<Option<MaildirEntryHit>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT grp, epoch, artnum, subdir, filename, ",
            "base_prefix ",
            "FROM maildir_entry WHERE aid = ?1 LIMIT 1"
        ))?;
        let row = stmt
            .query_row([aid.get()], |r| {
                let artnum_i64: i64 = r.get(2)?;
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    artnum_i64,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .optional()?;
        Ok(row.and_then(
            |(grp, ep, artnum_i64, subdir, filename, base_prefix)| {
                let artnum = u32::try_from(artnum_i64).ok()?;
                Some(MaildirEntryHit {
                    group_id: GroupId::new(grp),
                    epoch: Epoch::new(ep),
                    artnum,
                    subdir,
                    filename,
                    base_prefix,
                })
            },
        ))
    }

    /// Return `(server.config, maildir_folder_state.rel_path)` for
    /// `group_id` so callers can cache resolved Maildir folder paths
    /// per group.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn maildir_folder_root_info(
        &self,
        group_id: GroupId,
    ) -> Result<Option<(String, String)>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT s.config, mfs.rel_path ",
            "FROM maildir_folder_state mfs ",
            "JOIN group_info g ON g.id = mfs.grp ",
            "JOIN server s ON s.id = g.server ",
            "WHERE mfs.grp = ?1"
        ))?;
        Ok(stmt
            .query_row([group_id.get()], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?)
    }

    /// Return `true` if `aid` is currently backed by at least one
    /// live `maildir_entry` row.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn has_live_maildir_entry(
        &self,
        aid: Aid,
    ) -> Result<bool, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT 1 FROM maildir_entry WHERE aid = ?1 LIMIT 1",
        )?;
        Ok(stmt
            .query_row([aid.get()], |_| Ok(true))
            .optional()?
            .unwrap_or(false))
    }

    /// Return all active-epoch Maildir physical locations currently
    /// referencing `aid`, ordered deterministically by `(grp,
    /// artnum)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn maildir_body_locations_for_aid(
        &self,
        aid: Aid,
    ) -> Result<Vec<MaildirBodyLocation>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT me.grp, me.epoch, me.artnum, me.aid, ",
            "s.name, s.config, mfs.rel_path, me.subdir, ",
            "me.filename, me.base_prefix, me.disk_flags ",
            "FROM maildir_entry me ",
            "JOIN group_info g ",
            "  ON g.id = me.grp AND g.epoch = me.epoch ",
            "JOIN server s ON s.id = g.server ",
            "JOIN maildir_folder_state mfs ON mfs.grp = me.grp ",
            "WHERE me.aid = ?1 ",
            "ORDER BY me.grp ASC, me.artnum ASC"
        ))?;
        let mut rows = stmt.query([aid.get()])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let artnum_i64: i64 = r.get(2)?;
            let Ok(artnum) = u32::try_from(artnum_i64) else {
                continue;
            };
            out.push(MaildirBodyLocation {
                group_id: GroupId::new(r.get(0)?),
                epoch: Epoch::new(r.get(1)?),
                artnum,
                aid: Aid::new(r.get(3)?),
                server_name: r.get(4)?,
                server_config: r.get(5)?,
                rel_path: r.get(6)?,
                subdir: r.get(7)?,
                filename: r.get(8)?,
                base_prefix: r.get(9)?,
                disk_flags: r.get(10)?,
            });
        }
        Ok(out)
    }

    /// Resolve the preferred local body storage location for `aid`.
    ///
    /// Prefers a `.nnpk` `article.loc` when present (including
    /// persistent copies of Maildir messages) and falls back to the
    /// first live active-epoch `maildir_entry` location.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn body_locator_for_aid(
        &self,
        aid: Aid,
    ) -> Result<Option<BodyLocator>, StoreError> {
        let raw_loc: Option<i64> = self
            .conn
            .query_row(
                "SELECT loc FROM article WHERE id = ?1",
                [aid.get()],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        if let Some(raw) = raw_loc
            && let Ok(loc) = PackLoc::from_raw(raw)
        {
            return Ok(Some(BodyLocator::Pack(loc)));
        }
        let mut md = self.maildir_body_locations_for_aid(aid)?;
        Ok(md.drain(..).next().map(BodyLocator::Maildir))
    }

    /// Enumerate active-epoch articles and user mark flags for
    /// `group_id` in ascending `artnum` order for lossless Maildir
    /// export.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group_id` does not exist
    /// or [`StoreError::Sqlite`] on query failure.
    pub fn group_export_entries(
        &self,
        group_id: GroupId,
    ) -> Result<Vec<GroupExportEntry>, StoreError> {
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
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.artnum, ga.aid, a.mid ",
            "FROM group_article ga ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND ga.epoch = ?2 ",
            "ORDER BY ga.artnum ASC"
        ))?;
        let mut rows = stmt.query((group_id.get(), epoch))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let artnum_i64: i64 = r.get(0)?;
            let Ok(artnum) = u32::try_from(artnum_i64) else {
                continue;
            };
            out.push(GroupExportEntry {
                artnum,
                aid: Aid::new(r.get(1)?),
                mid: r.get(2)?,
                read: read_bm.contains(artnum),
                ticked: tick_bm.contains(artnum),
                replied: rep_bm.contains(artnum),
                forwarded: fwd_bm.contains(artnum),
            });
        }
        Ok(out)
    }
}
