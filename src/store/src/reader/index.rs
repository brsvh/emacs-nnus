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

//! Search index queue, hydration, and SQLite LIKE fallback queries.

use std::collections::{HashMap, HashSet};

use nnus_core::{Aid, GroupId, PackLoc};
use rusqlite::OptionalExtension;

use super::StoreReader;
use super::types::{
    IndexArticleRow, IndexQueueEntry, IndexQueueStats,
};
use crate::StoreError;
use crate::state::XFLAG_FORGOTTEN;

impl StoreReader {
    /// Return all pending `index_queue` rows `(seq, aid, op)` ordered
    /// by ascending `seq`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn index_queue_entries(
        &self,
    ) -> Result<Vec<(i64, Aid, i64)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, aid, op FROM index_queue ORDER BY seq ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push((r.get(0)?, Aid::new(r.get(1)?), r.get(2)?));
        }
        Ok(out)
    }

    /// Return up to `limit` pending `index_queue` rows with
    /// `seq > after_seq` ordered by ascending `seq`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn index_queue_after(
        &self,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<IndexQueueEntry>, StoreError> {
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT seq, aid, op FROM index_queue ",
            "WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2"
        ))?;
        let mut rows = stmt.query((after_seq, lim))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(IndexQueueEntry {
                seq: r.get(0)?,
                aid: Aid::new(r.get(1)?),
                op: r.get(2)?,
            });
        }
        Ok(out)
    }

    /// Return pending count and `(min_seq, max_seq)` bounds of
    /// `index_queue`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn index_queue_stats(
        &self,
    ) -> Result<IndexQueueStats, StoreError> {
        let (cnt, min_seq, max_seq): (i64, Option<i64>, Option<i64>) =
            self.conn.query_row(
                concat!(
                    "SELECT COUNT(*), MIN(seq), MAX(seq) ",
                    "FROM index_queue"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        Ok(IndexQueueStats {
            pending: u64::try_from(cnt).unwrap_or(0),
            min_seq,
            max_seq,
        })
    }

    /// Load indexable metadata and active-epoch `(group, server)`
    /// memberships for explicit `aids`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn index_articles_by_aids(
        &self,
        aids: &[Aid],
    ) -> Result<Vec<IndexArticleRow>, StoreError> {
        if aids.is_empty() {
            return Ok(Vec::new());
        }
        let mut art_stmt = self.conn.prepare_cached(concat!(
            "SELECT id, state, xflags, date, subject, author, ",
            "extra, mid, loc, bytes, mime_class ",
            "FROM article WHERE id = ?1"
        ))?;
        let mut mem_stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.grp, g.server FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "WHERE ga.aid = ?1 ORDER BY ga.grp ASC"
        ))?;
        let mut out = Vec::with_capacity(aids.len());
        for &aid in aids {
            let row = art_stmt
                .query_row([aid.get()], map_index_article_row)
                .optional()?;
            let Some(mut item) = row else {
                continue;
            };
            let mut mrows = mem_stmt.query([aid.get()])?;
            while let Some(mr) = mrows.next()? {
                let gid: i64 = mr.get(0)?;
                let sid: i64 = mr.get(1)?;
                if !item.groups.contains(&gid) {
                    item.groups.push(gid);
                }
                if !item.servers.contains(&sid) {
                    item.servers.push(sid);
                }
            }
            out.push(item);
        }
        Ok(out)
    }

    /// Stream up to `limit` non-sparse, non-forgotten articles with
    /// `id > after_aid` together with their active-epoch `(group,
    /// server)` memberships for full search index rebuilds.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn index_articles_batch(
        &self,
        after_aid: i64,
        limit: usize,
    ) -> Result<Vec<IndexArticleRow>, StoreError> {
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut art_stmt = self.conn.prepare_cached(concat!(
            "SELECT id, state, xflags, date, subject, author, ",
            "extra, mid, loc, bytes, mime_class ",
            "FROM article ",
            "WHERE id > ?1 AND state > 0 AND (xflags & ?2) = 0 ",
            "AND EXISTS (",
            "  SELECT 1 FROM group_article ga ",
            "  JOIN group_info g ",
            "    ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "  WHERE ga.aid = article.id",
            ") ",
            "ORDER BY id ASC LIMIT ?3"
        ))?;
        let mut rows =
            art_stmt.query((after_aid, XFLAG_FORGOTTEN, lim))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(map_index_article_row(r)?);
        }
        if out.is_empty() {
            return Ok(out);
        }

        let lo = out[0].aid.get();
        let hi = out[out.len() - 1].aid.get();
        let mut idx_by_aid: HashMap<i64, usize> =
            HashMap::with_capacity(out.len());
        for (idx, item) in out.iter().enumerate() {
            idx_by_aid.insert(item.aid.get(), idx);
        }
        let mut mem_stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.aid, ga.grp, g.server ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "WHERE ga.aid >= ?1 AND ga.aid <= ?2 ",
            "ORDER BY ga.aid ASC, ga.grp ASC"
        ))?;
        let mut mrows = mem_stmt.query((lo, hi))?;
        while let Some(mr) = mrows.next()? {
            let aid_i64: i64 = mr.get(0)?;
            if let Some(&pos) = idx_by_aid.get(&aid_i64) {
                let gid: i64 = mr.get(1)?;
                let sid: i64 = mr.get(2)?;
                let item = &mut out[pos];
                if !item.groups.contains(&gid) {
                    item.groups.push(gid);
                }
                if !item.servers.contains(&sid) {
                    item.servers.push(sid);
                }
            }
        }
        Ok(out)
    }

    /// SQLite `LIKE` header fallback used while the full-text index
    /// is rebuilding.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn like_search_fallback(
        &self,
        terms: &[String],
        scope_groups: Option<&[GroupId]>,
        limit: usize,
    ) -> Result<Vec<u32>, StoreError> {
        let cap = limit.max(1);
        let likes: Vec<String> = terms
            .iter()
            .filter(|t| !t.trim().is_empty())
            .map(|t| build_sql_like_pattern(t.trim()))
            .collect();
        let scope_set: Option<HashSet<i64>> = scope_groups
            .map(|gs| gs.iter().map(|g| g.get()).collect());
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT a.id, a.subject, a.author ",
            "FROM article a ",
            "WHERE a.state > 0 AND (a.xflags & ?1) = 0 ",
            "AND EXISTS (",
            "  SELECT 1 FROM group_article ga ",
            "  JOIN group_info g ",
            "    ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "  WHERE ga.aid = a.id",
            ") ",
            "ORDER BY COALESCE(a.date, 0) DESC, a.id DESC"
        ))?;
        let mut mem_stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.grp FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "WHERE ga.aid = ?1"
        ))?;
        let mut rows = stmt.query([XFLAG_FORGOTTEN])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            if out.len() >= cap {
                break;
            }
            let aid_i64: i64 = r.get(0)?;
            let Ok(aid) = u32::try_from(aid_i64) else {
                continue;
            };
            let subj = r
                .get::<_, Option<String>>(1)?
                .unwrap_or_default()
                .to_lowercase();
            let auth = r
                .get::<_, Option<String>>(2)?
                .unwrap_or_default()
                .to_lowercase();
            let matched = likes.iter().all(|pat| {
                let needle = pat.trim_matches('%');
                needle.is_empty()
                    || subj.contains(needle)
                    || auth.contains(needle)
            });
            if !matched {
                continue;
            }
            if let Some(ref allow) = scope_set {
                let mut mrows = mem_stmt.query([aid_i64])?;
                let mut in_scope = false;
                while let Some(mr) = mrows.next()? {
                    if allow.contains(&mr.get::<_, i64>(0)?) {
                        in_scope = true;
                        break;
                    }
                }
                if !in_scope {
                    continue;
                }
            }
            out.push(aid);
        }
        Ok(out)
    }
}

fn map_index_article_row(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<IndexArticleRow> {
    let loc = r
        .get::<_, Option<i64>>(8)?
        .and_then(|v| PackLoc::from_raw(v).ok());
    let bytes = r
        .get::<_, Option<i64>>(9)?
        .and_then(|v| u64::try_from(v).ok());
    let mime_class = r
        .get::<_, Option<i64>>(10)?
        .and_then(|v| u32::try_from(v).ok());
    Ok(IndexArticleRow {
        aid: Aid::new(r.get(0)?),
        state: r.get(1)?,
        xflags: r.get(2)?,
        date: r.get(3)?,
        subject: r.get(4)?,
        author: r.get(5)?,
        extra: r.get(6)?,
        mid: r.get(7)?,
        loc,
        bytes,
        mime_class,
        groups: Vec::new(),
        servers: Vec::new(),
    })
}

pub(super) fn build_sql_like_pattern(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let has_wild = lower.contains('*') || lower.contains('?');
    let mut out = String::with_capacity(lower.len() + 2);
    if !has_wild {
        out.push('%');
    }
    for ch in lower.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            '*' => out.push('%'),
            '?' => out.push('_'),
            other => out.push(other),
        }
    }
    if !has_wild {
        out.push('%');
    }
    out
}
