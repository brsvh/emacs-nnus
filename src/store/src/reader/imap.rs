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

//! Read-only SQLite queries for IMAP incremental sync state,
//! keyword/label lookup, and on-demand IMAP article body location.

use std::collections::HashMap;

use nnus_core::{Aid, Epoch, GroupId, ServerId};
use roaring::RoaringBitmap;
use rusqlite::{OptionalExtension, params_from_iter};

use super::StoreReader;
use crate::StoreError;

/// Persisted incremental sync watermarks and active-epoch UID set
/// for one IMAP mailbox group.
#[derive(Debug, Clone)]
pub struct ImapGroupSyncState {
    /// Owning group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Owning IMAP server identifier (`group_info.server`).
    pub server_id: ServerId,
    /// Stored IMAP `UIDVALIDITY` (`group_info.epoch`; `0` before
    /// first sync).
    pub epoch: Epoch,
    /// Stored `HIGHESTMODSEQ` (`None` before first `CONDSTORE` sync
    /// or after a `UIDVALIDITY` reset).
    pub highest_modseq: Option<u64>,
    /// Lowest synced UID in the current epoch, if any.
    pub ov_low: Option<u32>,
    /// Highest synced UID in the current epoch (`0` when empty).
    pub ov_high: u32,
    /// Last reported mailbox `EXISTS` message count.
    pub active_count: Option<u32>,
    /// Bitmap of all live UIDs in `group_article` for `(group_id,
    /// epoch)`.
    pub known_uids: RoaringBitmap,
    /// Optional mailbox parameters JSON (`special_use`, `delimiter`).
    pub params: Option<String>,
}

/// Resolved active-epoch IMAP location for fetching an uncached
/// article body via `UID FETCH <uid> (BODY.PEEK[])`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImapArticleLocation {
    /// Owning IMAP server identifier (`server.id`).
    pub server_id: ServerId,
    /// Owning IMAP server name (`server.name`).
    pub server_name: String,
    /// Redacted server configuration JSON (`server.config`).
    pub server_config: String,
    /// Persisted `server.state` code (`0` = ok, `2` = denied, `4` =
    /// offline).
    pub server_state: i64,
    /// Mailbox group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Mailbox name (`group_info.name`).
    pub group_name: String,
    /// Active mailbox `UIDVALIDITY` (`group_info.epoch`).
    pub epoch: Epoch,
    /// Article UID inside `(group_id, epoch)`.
    pub uid: u32,
}

impl StoreReader {
    /// Load persisted IMAP sync state and live UID bitmap for
    /// `group_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn imap_group_sync_state(
        &self,
        group_id: GroupId,
    ) -> Result<Option<ImapGroupSyncState>, StoreError> {
        struct RawImapGroupRow {
            srv_id: i64,
            epoch_i64: i64,
            hms: Option<i64>,
            ov_low: Option<i64>,
            ov_high: i64,
            active_cnt: Option<i64>,
            params: Option<String>,
        }
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT server, epoch, highest_modseq, ov_low, ",
            "ov_high, active_count, params ",
            "FROM group_info WHERE id = ?1"
        ))?;
        let row = stmt
            .query_row([group_id.get()], |r| {
                Ok(RawImapGroupRow {
                    srv_id: r.get(0)?,
                    epoch_i64: r.get(1)?,
                    hms: r.get(2)?,
                    ov_low: r.get(3)?,
                    ov_high: r.get(4)?,
                    active_cnt: r.get(5)?,
                    params: r.get(6)?,
                })
            })
            .optional()?;
        let Some(RawImapGroupRow {
            srv_id,
            epoch_i64,
            hms,
            ov_low,
            ov_high,
            active_cnt,
            params,
        }) = row
        else {
            return Ok(None);
        };

        let mut known_uids = RoaringBitmap::new();
        {
            let mut uid_stmt = self.conn.prepare_cached(concat!(
                "SELECT artnum FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2"
            ))?;
            let mut rows =
                uid_stmt.query((group_id.get(), epoch_i64))?;
            while let Some(r) = rows.next()? {
                let raw: i64 = r.get(0)?;
                if let Ok(u) = u32::try_from(raw) {
                    known_uids.insert(u);
                }
            }
        }

        Ok(Some(ImapGroupSyncState {
            group_id,
            server_id: ServerId::new(srv_id),
            epoch: Epoch::new(epoch_i64),
            highest_modseq: hms.and_then(|v| u64::try_from(v).ok()),
            ov_low: ov_low.and_then(|v| u32::try_from(v).ok()),
            ov_high: u32::try_from(ov_high).unwrap_or(0),
            active_count: active_cnt
                .and_then(|v| u32::try_from(v).ok()),
            known_uids,
            params,
        }))
    }

    /// Resolve an active-epoch IMAP mailbox and UID for `aid`,
    /// preferring `\All` mailboxes (e.g. `[Gmail]/All Mail`) and
    /// lower subscription levels when multiple copies exist.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_imap_location(
        &self,
        aid: Aid,
    ) -> Result<Option<ImapArticleLocation>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT s.id, s.name, s.config, s.state, ",
            "g.id, g.name, g.epoch, ga.artnum ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "JOIN server s ON s.id = g.server ",
            "WHERE ga.aid = ?1 AND s.kind = 'imap' ",
            "ORDER BY ",
            "  CASE WHEN COALESCE(g.params, '') ",
            "       LIKE '%\"\\\\All\"%' THEN 0 ELSE 1 END, ",
            "  g.level ASC, g.id ASC ",
            "LIMIT 1"
        ))?;
        let row = stmt
            .query_row([aid.get()], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                ))
            })
            .optional()?;
        Ok(row.and_then(
            |(sid, sname, scfg, sstate, gid, gname, ep, artnum)| {
                let uid = u32::try_from(artnum).ok()?;
                Some(ImapArticleLocation {
                    server_id: ServerId::new(sid),
                    server_name: sname,
                    server_config: scfg,
                    server_state: sstate,
                    group_id: GroupId::new(gid),
                    group_name: gname,
                    epoch: Epoch::new(ep),
                    uid,
                })
            },
        ))
    }

    /// Resolve active-epoch IMAP `(aid, uid)` pairs inside `group_id`
    /// for unfetched articles (`loc IS NULL`) in `aids`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn imap_pending_body_uids(
        &self,
        group_id: GroupId,
        aids: &[Aid],
    ) -> Result<Vec<(Aid, u32)>, StoreError> {
        if aids.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.artnum FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND ga.aid = ?2 AND a.loc IS NULL ",
            "LIMIT 1"
        ))?;
        let mut out = Vec::with_capacity(aids.len());
        for &aid in aids {
            let uid_opt: Option<i64> = stmt
                .query_row((group_id.get(), aid.get()), |r| r.get(0))
                .optional()?;
            if let Some(raw) = uid_opt
                && let Ok(uid) = u32::try_from(raw)
            {
                out.push((aid, uid));
            }
        }
        Ok(out)
    }

    /// Locate a server's `SPECIAL-USE` `\All` mailbox (e.g.
    /// `[Gmail]/All Mail`), if discovered during `LIST`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn imap_all_mail_group(
        &self,
        server_id: ServerId,
    ) -> Result<Option<(GroupId, String)>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, name FROM group_info ",
            "WHERE server = ?1 ",
            "  AND COALESCE(params, '') LIKE '%\"\\\\All\"%' ",
            "ORDER BY id ASC LIMIT 1"
        ))?;
        let row: Option<(i64, String)> = stmt
            .query_row([server_id.get()], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        Ok(row.map(|(id, name)| (GroupId::new(id), name)))
    }

    /// Return sorted IMAP keywords / Gmail labels attached to
    /// `(group_id, epoch, artnum)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_article_keywords(
        &self,
        group_id: GroupId,
        epoch: Epoch,
        artnum: u32,
    ) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT k.name FROM group_article_kw gak ",
            "JOIN keyword k ON k.id = gak.kw ",
            "WHERE gak.grp = ?1 AND gak.epoch = ?2 ",
            "  AND gak.artnum = ?3 ",
            "ORDER BY k.name ASC"
        ))?;
        let mut rows = stmt.query((
            group_id.get(),
            epoch.get(),
            i64::from(artnum),
        ))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(r.get::<_, String>(0)?);
        }
        Ok(out)
    }

    /// Return sorted IMAP keywords / Gmail labels in one batch query
    /// for a slice of active-epoch `artnums`, hitting
    /// `PRIMARY KEY (grp, epoch, artnum, kw)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_article_keywords_batch(
        &self,
        group_id: GroupId,
        epoch: Epoch,
        artnums: &[u32],
    ) -> Result<HashMap<u32, Vec<String>>, StoreError> {
        let mut out: HashMap<u32, Vec<String>> = HashMap::new();
        if artnums.is_empty() {
            return Ok(out);
        }
        for chunk in artnums.chunks(500) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                concat!(
                    "SELECT gak.artnum, k.name ",
                    "FROM group_article_kw gak ",
                    "JOIN keyword k ON k.id = gak.kw ",
                    "WHERE gak.grp = ? AND gak.epoch = ? ",
                    "  AND gak.artnum IN ({}) ",
                    "ORDER BY gak.artnum ASC, k.name ASC"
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
                let raw: i64 = r.get(0)?;
                let name: String = r.get(1)?;
                if let Ok(artnum) = u32::try_from(raw) {
                    out.entry(artnum).or_default().push(name);
                }
            }
        }
        Ok(out)
    }

    /// Batch-fetch custom IMAP keywords for cross-group search
    /// origins `(group_id, artnum)`, grouped by active `group_info`
    /// epoch so each query hits the `(grp, epoch, artnum, kw)` key.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_article_keywords_for_origins(
        &self,
        origins: &[(GroupId, u32)],
    ) -> Result<HashMap<(GroupId, u32), Vec<String>>, StoreError>
    {
        let mut by_group: HashMap<GroupId, Vec<u32>> = HashMap::new();
        for &(gid, artnum) in origins {
            if artnum > 0 {
                by_group.entry(gid).or_default().push(artnum);
            }
        }
        let mut out: HashMap<(GroupId, u32), Vec<String>> =
            HashMap::new();
        for (gid, mut nums) in by_group {
            nums.sort_unstable();
            nums.dedup();
            let epoch: Option<i64> = self
                .conn
                .query_row(
                    concat!(
                        "SELECT g.epoch FROM group_info g ",
                        "JOIN server s ON s.id = g.server ",
                        "WHERE g.id = ?1 AND s.kind = 'imap'"
                    ),
                    [gid.get()],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(ep) = epoch else {
                continue;
            };
            let kw = self.group_article_keywords_batch(
                gid,
                Epoch::new(ep),
                &nums,
            )?;
            for (artnum, names) in kw {
                out.insert((gid, artnum), names);
            }
        }
        Ok(out)
    }

    /// Return the number of retained older-epoch orphan rows in
    /// `group_article` for `group_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn imap_orphan_group_article_count(
        &self,
        group_id: GroupId,
    ) -> Result<usize, StoreError> {
        let count: i64 = self.conn.query_row(
            concat!(
                "SELECT COUNT(*) FROM group_article ga ",
                "JOIN group_info g ON g.id = ga.grp ",
                "WHERE ga.grp = ?1 AND ga.epoch <> g.epoch"
            ),
            [group_id.get()],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(count).unwrap_or(0))
    }
}
