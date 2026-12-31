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

//! Read-only SQLite queries for syndication feed groups,
//! conditional-GET state, item tracking, and article revisions.

use std::collections::HashMap;

use nnus_core::{Aid, GroupId, PackLoc, ServerId};
use rusqlite::{OptionalExtension, params_from_iter};

use super::StoreReader;
use super::types::{
    ArticleRevRow, FeedGroupRow, FeedItemRow, FeedStateRow,
};
use crate::StoreError;
use crate::state::{
    GroupKind, LEVEL_SUBSCRIBED_MAX, SERVER_STATE_DISABLED,
    SERVER_STATE_OFFLINE,
};

impl StoreReader {
    /// Return the persisted `feed_state` row for `group_id`, if any.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn feed_state(
        &self,
        group_id: GroupId,
    ) -> Result<Option<FeedStateRow>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT grp, etag, last_modified, last_fetch, ",
            "next_fetch, http_status, error ",
            "FROM feed_state WHERE grp = ?1"
        ))?;
        let row = stmt
            .query_row([group_id.get()], |r| {
                Ok(FeedStateRow {
                    group_id: GroupId::new(r.get(0)?),
                    etag: r.get(1)?,
                    last_modified: r.get(2)?,
                    last_fetch: r.get(3)?,
                    next_fetch: r.get(4)?,
                    http_status: r.get(5)?,
                    error: r.get(6)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Return all tracked `feed_item` rows for `group_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn feed_items_for_group(
        &self,
        group_id: GroupId,
    ) -> Result<Vec<FeedItemRow>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT grp, guid_h, guid, aid, content_h, updated ",
            "FROM feed_item WHERE grp = ?1"
        ))?;
        let mut rows = stmt.query([group_id.get()])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(FeedItemRow {
                group_id: GroupId::new(r.get(0)?),
                guid_h: r.get(1)?,
                guid: r.get(2)?,
                aid: Aid::new(r.get(3)?),
                content_h: r.get(4)?,
                updated: r.get(5)?,
            });
        }
        Ok(out)
    }

    /// Batch-fetch `feed_item.updated` timestamps for `aids` in Feed
    /// group `group_id` via the `PRIMARY KEY (grp, guid_h, guid)`
    /// prefix.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn feed_item_updated_batch(
        &self,
        group_id: GroupId,
        aids: &[u32],
    ) -> Result<HashMap<u32, i64>, StoreError> {
        let mut out = HashMap::new();
        if aids.is_empty() {
            return Ok(out);
        }
        for chunk in aids.chunks(500) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                concat!(
                    "SELECT aid, updated FROM feed_item ",
                    "WHERE grp = ? AND updated IS NOT NULL ",
                    "  AND aid IN ({})"
                ),
                placeholders
            );
            let mut params: Vec<i64> =
                Vec::with_capacity(1 + chunk.len());
            params.push(group_id.get());
            for &aid in chunk {
                params.push(i64::from(aid));
            }
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(params_from_iter(params))?;
            while let Some(r) = rows.next()? {
                let raw_aid: i64 = r.get(0)?;
                let upd: i64 = r.get(1)?;
                if let Ok(aid) = u32::try_from(raw_aid)
                    && upd > 0
                {
                    out.insert(aid, upd);
                }
            }
        }
        Ok(out)
    }

    /// Batch-aggregate stored revision counts from `article_rev` for
    /// `aids` via `PRIMARY KEY (aid, rev)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_rev_summary_batch(
        &self,
        aids: &[u32],
    ) -> Result<HashMap<u32, u32>, StoreError> {
        let mut out = HashMap::new();
        if aids.is_empty() {
            return Ok(out);
        }
        for chunk in aids.chunks(500) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                concat!(
                    "SELECT aid, COUNT(*) ",
                    "FROM article_rev ",
                    "WHERE aid IN ({}) ",
                    "GROUP BY aid"
                ),
                placeholders
            );
            let params: Vec<i64> =
                chunk.iter().map(|&a| i64::from(a)).collect();
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query(params_from_iter(params))?;
            while let Some(r) = rows.next()? {
                let raw_aid: i64 = r.get(0)?;
                let total_i: i64 = r.get(1)?;
                if let Ok(aid) = u32::try_from(raw_aid) {
                    let tot = u32::try_from(total_i).unwrap_or(0);
                    if tot > 0 {
                        out.insert(aid, tot);
                    }
                }
            }
        }
        Ok(out)
    }

    /// Return the stored revision count from `article_rev` for `aid`
    /// via `PRIMARY KEY (aid, rev)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_rev_count(
        &self,
        aid: Aid,
    ) -> Result<u32, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT COUNT(*) FROM article_rev WHERE aid = ?1",
        )?;
        let count: i64 = stmt.query_row([aid.get()], |r| r.get(0))?;
        Ok(u32::try_from(count).unwrap_or(0))
    }

    /// Return all stored revision snapshots for `aid` ordered by
    /// ascending `rev`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_revisions(
        &self,
        aid: Aid,
    ) -> Result<Vec<ArticleRevRow>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT aid, rev, loc, body_h, seen ",
            "FROM article_rev WHERE aid = ?1 ORDER BY rev ASC"
        ))?;
        let mut rows = stmt.query([aid.get()])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let raw_loc: i64 = r.get(2)?;
            let Ok(loc) = PackLoc::from_raw(raw_loc) else {
                continue;
            };
            out.push(ArticleRevRow {
                aid: Aid::new(r.get(0)?),
                rev: r.get(1)?,
                loc,
                body_h: r.get(3)?,
                seen: r.get(4)?,
            });
        }
        Ok(out)
    }

    /// Return all syndication feed groups (`group_info.kind = 2`)
    /// joined with `feed_state` and primary topic paths.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn list_feed_groups(
        &self,
    ) -> Result<Vec<FeedGroupRow>, StoreError> {
        let topic_paths = self.load_group_topic_paths()?;
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT g.id, g.server, g.name, g.level, g.unread, ",
            "COALESCE(g.params, '{}'), g.description, ",
            "fs.grp, fs.etag, fs.last_modified, fs.last_fetch, ",
            "fs.next_fetch, fs.http_status, fs.error ",
            "FROM group_info g ",
            "LEFT JOIN feed_state fs ON fs.grp = g.id ",
            "WHERE g.kind = ?1 ",
            "ORDER BY g.pos ASC, g.id ASC"
        ))?;
        let mut rows = stmt.query([GroupKind::Feed.as_i64()])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let gid_i64: i64 = r.get(0)?;
            let gid = GroupId::new(gid_i64);
            let state_grp: Option<i64> = r.get(7)?;
            let state = state_grp.map(|g| FeedStateRow {
                group_id: GroupId::new(g),
                etag: r.get(8).unwrap_or(None),
                last_modified: r.get(9).unwrap_or(None),
                last_fetch: r.get(10).unwrap_or(None),
                next_fetch: r.get(11).unwrap_or(None),
                http_status: r.get(12).unwrap_or(None),
                error: r.get(13).unwrap_or(None),
            });
            out.push(FeedGroupRow {
                group_id: gid,
                server_id: ServerId::new(r.get(1)?),
                name: r.get(2)?,
                level: r.get(3)?,
                unread: r.get(4)?,
                params: r.get(5)?,
                description: r.get(6)?,
                topic_path: topic_paths
                    .get(&gid_i64)
                    .cloned()
                    .unwrap_or_default(),
                state,
            });
        }
        Ok(out)
    }

    /// Return subscribed feed groups (`level <= 5`) whose owning
    /// server is enabled/online and whose `next_fetch` is unset or
    /// `<= now_secs`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn due_feed_groups(
        &self,
        now_secs: i64,
    ) -> Result<Vec<FeedGroupRow>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT g.id, g.server, g.name, g.level, g.unread, ",
            "COALESCE(g.params, '{}'), g.description, ",
            "fs.grp, fs.etag, fs.last_modified, fs.last_fetch, ",
            "fs.next_fetch, fs.http_status, fs.error ",
            "FROM group_info g ",
            "JOIN server s ON s.id = g.server ",
            "LEFT JOIN feed_state fs ON fs.grp = g.id ",
            "WHERE g.kind = ?1 ",
            "  AND g.level <= ?2 ",
            "  AND s.state NOT IN (?3, ?4) ",
            "  AND (fs.next_fetch IS NULL OR fs.next_fetch <= ?5) ",
            "ORDER BY COALESCE(fs.next_fetch, 0) ASC, g.id ASC"
        ))?;
        let mut rows = stmt.query((
            GroupKind::Feed.as_i64(),
            LEVEL_SUBSCRIBED_MAX,
            SERVER_STATE_DISABLED,
            SERVER_STATE_OFFLINE,
            now_secs,
        ))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let gid = GroupId::new(r.get(0)?);
            let state_grp: Option<i64> = r.get(7)?;
            let state = state_grp.map(|g| FeedStateRow {
                group_id: GroupId::new(g),
                etag: r.get(8).unwrap_or(None),
                last_modified: r.get(9).unwrap_or(None),
                last_fetch: r.get(10).unwrap_or(None),
                next_fetch: r.get(11).unwrap_or(None),
                http_status: r.get(12).unwrap_or(None),
                error: r.get(13).unwrap_or(None),
            });
            out.push(FeedGroupRow {
                group_id: gid,
                server_id: ServerId::new(r.get(1)?),
                name: r.get(2)?,
                level: r.get(3)?,
                unread: r.get(4)?,
                params: r.get(5)?,
                description: r.get(6)?,
                topic_path: Vec::new(),
                state,
            });
        }
        Ok(out)
    }

    /// Find an existing feed group whose `params` JSON contains
    /// `{"feed":{"url": url}}`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn find_feed_group_by_url(
        &self,
        url: &str,
    ) -> Result<Option<FeedGroupRow>, StoreError> {
        let groups = self.list_feed_groups()?;
        for row in groups {
            if let Ok(val) =
                serde_json::from_str::<serde_json::Value>(&row.params)
                && val
                    .get("feed")
                    .and_then(|f| f.get("url"))
                    .and_then(serde_json::Value::as_str)
                    == Some(url)
            {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    fn load_group_topic_paths(
        &self,
    ) -> Result<HashMap<i64, Vec<String>>, StoreError> {
        let mut topics: HashMap<i64, (String, Option<i64>)> =
            HashMap::new();
        {
            let mut tstmt = self.conn.prepare_cached(
                "SELECT id, name, parent FROM topic",
            )?;
            let mut rows = tstmt.query([])?;
            while let Some(r) = rows.next()? {
                topics.insert(r.get(0)?, (r.get(1)?, r.get(2)?));
            }
        }
        let mut out: HashMap<i64, Vec<String>> = HashMap::new();
        let mut gstmt = self.conn.prepare_cached(concat!(
            "SELECT grp, topic FROM group_topic ",
            "ORDER BY pos ASC, topic ASC"
        ))?;
        let mut rows = gstmt.query([])?;
        while let Some(r) = rows.next()? {
            let grp: i64 = r.get(0)?;
            if out.contains_key(&grp) {
                continue;
            }
            let mut cur = Some(r.get::<_, i64>(1)?);
            let mut path = Vec::new();
            let mut guard = 0usize;
            while let Some(tid) = cur {
                if guard >= 32 {
                    break;
                }
                guard += 1;
                let Some((name, parent)) = topics.get(&tid) else {
                    break;
                };
                path.push(name.clone());
                cur = *parent;
            }
            path.reverse();
            out.insert(grp, path);
        }
        Ok(out)
    }
}
