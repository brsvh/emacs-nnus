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

//! Article lookup, referral, body-target, and membership queries.

use std::collections::{HashMap, HashSet};

use nnus_core::{Aid, GroupId, PackLoc, ServerId};
use rusqlite::OptionalExtension;

use super::StoreReader;
use super::index::build_sql_like_pattern;
use super::types::{
    ArticleOrigin, ArticleRecord, FetchSelector, MessageLookup,
    PendingBodyTarget, PrimaryGroupInfo, ReferArticleInfo,
    SparseCandidate, SummaryRow,
};
use crate::StoreError;
use crate::hash::{mid_hash, normalize_mid};
use crate::state::{ArticleState, XFLAG_FORGOTTEN};

impl StoreReader {
    /// Fetch up to `limit` Summary rows starting at `num > after_num`
    /// in `group_info`'s active epoch (hitting `(grp, epoch, artnum)`
    /// primary key prefix).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn summary_window(
        &self,
        group: GroupId,
        after_num: i64,
        limit: i64,
    ) -> Result<Vec<SummaryRow>, StoreError> {
        let epoch: i64 = self
            .conn
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT m.artnum, msg.id, msg.state, msg.date, ",
            "msg.lines, msg.author, msg.subject ",
            "FROM group_article m ",
            "JOIN article msg ON msg.id = m.aid ",
            "WHERE m.grp = ?1 AND m.epoch = ?2 AND m.artnum > ?3 ",
            "ORDER BY m.artnum ASC ",
            "LIMIT ?4"
        ))?;
        let rows = stmt
            .query_map((group.get(), epoch, after_num, limit), |r| {
                Ok(SummaryRow {
                    artnum: r.get(0)?,
                    aid: r.get(1)?,
                    state: r.get(2)?,
                    date: r.get(3)?,
                    lines: r.get(4)?,
                    author: r.get(5)?,
                    subject: r.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Exact `Message-ID` lookup via `(mid_h, mid)` contract.
    /// contract.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn lookup_by_mid(
        &self,
        raw_mid: &str,
    ) -> Result<Option<MessageLookup>, StoreError> {
        let norm = normalize_mid(raw_mid);
        self.lookup_by_hash_and_mid(mid_hash(norm), norm)
    }

    /// Lookup a message using an explicit `(mid_h, mid)` pair.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn lookup_by_hash_and_mid(
        &self,
        hash: i64,
        norm_mid: &str,
    ) -> Result<Option<MessageLookup>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, state, mid, subject FROM article ",
            "WHERE mid_h = ?1 AND mid = ?2"
        ))?;
        let row = stmt
            .query_row((hash, norm_mid), |r| {
                Ok(MessageLookup {
                    aid: r.get(0)?,
                    state: r.get(1)?,
                    mid: r.get(2)?,
                    subject: r.get(3)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Return deduplicated `(num, aid)` targets in `group_info`'s
    /// active epoch whose `article.loc IS NULL` (already fetched,
    /// persistent, and crossposted duplicates are excluded).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `group_info` is missing or SQL
    /// fails.
    pub fn pending_body_targets(
        &self,
        group: GroupId,
        selector: &FetchSelector,
    ) -> Result<Vec<PendingBodyTarget>, StoreError> {
        let epoch: i64 = self
            .conn
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let mut seen_aids: HashSet<i64> = HashSet::new();
        let mut out = Vec::new();

        let sparse = ArticleState::Sparse.as_i64();
        match selector {
            FetchSelector::Recent(limit) => {
                let mut stmt = self.conn.prepare(concat!(
                    "SELECT mb.artnum, m.id FROM group_article mb ",
                    "JOIN article m ON m.id = mb.aid ",
                    "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
                    "AND m.loc IS NULL AND m.state > ?3 ",
                    "AND (m.xflags & ?4) = 0 ",
                    "ORDER BY mb.artnum DESC LIMIT ?5"
                ))?;
                let rows = stmt.query_map(
                    (
                        group.get(),
                        epoch,
                        sparse,
                        XFLAG_FORGOTTEN,
                        *limit as i64,
                    ),
                    |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                    },
                )?;
                for row in rows {
                    let (num, aid) = row?;
                    if let Ok(n32) = u32::try_from(num)
                        && seen_aids.insert(aid)
                    {
                        out.push(PendingBodyTarget {
                            artnum: n32,
                            aid: Aid::new(aid),
                        });
                    }
                }
                out.sort_unstable_by_key(|t| t.artnum);
            }
            FetchSelector::All => {
                let mut stmt = self.conn.prepare(concat!(
                    "SELECT mb.artnum, m.id FROM group_article mb ",
                    "JOIN article m ON m.id = mb.aid ",
                    "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
                    "AND m.loc IS NULL AND m.state > ?3 ",
                    "AND (m.xflags & ?4) = 0 ",
                    "ORDER BY mb.artnum ASC"
                ))?;
                let rows = stmt.query_map(
                    (group.get(), epoch, sparse, XFLAG_FORGOTTEN),
                    |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                    },
                )?;
                for row in rows {
                    let (num, aid) = row?;
                    if let Ok(n32) = u32::try_from(num)
                        && seen_aids.insert(aid)
                    {
                        out.push(PendingBodyTarget {
                            artnum: n32,
                            aid: Aid::new(aid),
                        });
                    }
                }
            }
            FetchSelector::Aids(aids) => {
                let mut stmt = self.conn.prepare_cached(concat!(
                    "SELECT mb.artnum, m.id FROM group_article mb ",
                    "JOIN article m ON m.id = mb.aid ",
                    "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
                    "AND mb.aid = ?3 AND m.loc IS NULL ",
                    "AND m.state > ?4 AND (m.xflags & ?5) = 0 ",
                    "LIMIT 1"
                ))?;
                for &aid in aids {
                    if !seen_aids.insert(aid.get()) {
                        continue;
                    }
                    if let Some((num, id)) = stmt
                        .query_row(
                            (
                                group.get(),
                                epoch,
                                aid.get(),
                                sparse,
                                XFLAG_FORGOTTEN,
                            ),
                            |r| {
                                Ok((
                                    r.get::<_, i64>(0)?,
                                    r.get::<_, i64>(1)?,
                                ))
                            },
                        )
                        .optional()?
                        && let Ok(n32) = u32::try_from(num)
                    {
                        out.push(PendingBodyTarget {
                            artnum: n32,
                            aid: Aid::new(id),
                        });
                    }
                }
                out.sort_unstable_by_key(|t| t.artnum);
            }
        }
        Ok(out)
    }

    /// Walk `article.parent` upward from `start_aid` (up to
    /// `max_depth` hops) and collect all sparse/forgotten ancestors.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn sparse_ancestor_chain(
        &self,
        start_aid: Aid,
        max_depth: usize,
    ) -> Result<Vec<SparseCandidate>, StoreError> {
        struct AncestorRow {
            aid: i64,
            state: i64,
            parent: Option<i64>,
            mid: String,
            xflags: i64,
            arrived: Option<i64>,
        }
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, state, parent, mid, xflags, arrived ",
            "FROM article WHERE id = ?1"
        ))?;
        let mut out = Vec::new();
        let mut visited: HashSet<i64> = HashSet::new();
        let mut cur = Some(start_aid.get());

        for _ in 0..=max_depth {
            let Some(id) = cur else {
                break;
            };
            if !visited.insert(id) {
                break;
            }
            let row = stmt
                .query_row([id], |r| {
                    Ok(AncestorRow {
                        aid: r.get(0)?,
                        state: r.get(1)?,
                        parent: r.get(2)?,
                        mid: r.get(3)?,
                        xflags: r.get(4)?,
                        arrived: r.get(5)?,
                    })
                })
                .optional()?;
            let Some(row) = row else {
                break;
            };
            if row.state == ArticleState::Sparse.as_i64()
                || (row.state == ArticleState::Overview.as_i64()
                    && (row.xflags & XFLAG_FORGOTTEN) != 0)
            {
                out.push(SparseCandidate {
                    aid: Aid::new(row.aid),
                    mid: row.mid,
                    xflags: row.xflags,
                    checked_at: row.arrived,
                });
            }
            cur = row.parent;
        }
        Ok(out)
    }

    /// Fetch compact metadata for `aid` needed by referral planning.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_article_info(
        &self,
        aid: Aid,
    ) -> Result<Option<ReferArticleInfo>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, mid, state, xflags, parent, root, ",
            "arrived, refs FROM article WHERE id = ?1"
        ))?;
        let row = stmt
            .query_row([aid.get()], |r| {
                Ok(ReferArticleInfo {
                    aid: r.get(0)?,
                    mid: r.get(1)?,
                    state: r.get(2)?,
                    xflags: r.get(3)?,
                    parent: r.get(4)?,
                    root: r.get(5)?,
                    arrived: r.get(6)?,
                    refs: r.get(7)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Fetch compact referral metadata by normalized `Message-ID`
    /// using the indexed `(mid_h, mid)` double-column lookup.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_article_by_mid(
        &self,
        norm_mid: &str,
    ) -> Result<Option<ReferArticleInfo>, StoreError> {
        let mh = mid_hash(norm_mid);
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, mid, state, xflags, parent, root, ",
            "arrived, refs FROM article ",
            "WHERE mid_h = ?1 AND mid = ?2"
        ))?;
        let row = stmt
            .query_row((mh, norm_mid), |r| {
                Ok(ReferArticleInfo {
                    aid: r.get(0)?,
                    mid: r.get(1)?,
                    state: r.get(2)?,
                    xflags: r.get(3)?,
                    parent: r.get(4)?,
                    root: r.get(5)?,
                    arrived: r.get(6)?,
                    refs: r.get(7)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Fetch referral metadata rows matching any hash in `hashes`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_articles_by_mid_hashes(
        &self,
        hashes: &[i64],
    ) -> Result<Vec<ReferArticleInfo>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, mid, state, xflags, parent, root, ",
            "arrived, refs FROM article WHERE mid_h = ?1"
        ))?;
        let mut out = Vec::new();
        for &h in hashes {
            let rows = stmt.query_map([h], |r| {
                Ok(ReferArticleInfo {
                    aid: r.get(0)?,
                    mid: r.get(1)?,
                    state: r.get(2)?,
                    xflags: r.get(3)?,
                    parent: r.get(4)?,
                    root: r.get(5)?,
                    arrived: r.get(6)?,
                    refs: r.get(7)?,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Return `COALESCE(root, id)` for `aid`, or `None` if absent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_article_root(
        &self,
        aid: Aid,
    ) -> Result<Option<i64>, StoreError> {
        let row = self
            .conn
            .query_row(
                concat!(
                    "SELECT COALESCE(root, id) ",
                    "FROM article WHERE id = ?1"
                ),
                [aid.get()],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Ok(row)
    }

    /// Return all `Sparse` or `Forgotten` candidates in the thread
    /// rooted at `root_id`, ordered by `id ASC`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_thread_sparse_members(
        &self,
        root_id: i64,
    ) -> Result<Vec<SparseCandidate>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, mid, xflags, arrived FROM article ",
            "WHERE (root = ?1 OR id = ?1) ",
            "AND (state = ?2 OR (state = ?3 ",
            "AND (xflags & ?4) <> 0)) ",
            "ORDER BY id ASC"
        ))?;
        let rows = stmt.query_map(
            (
                root_id,
                ArticleState::Sparse.as_i64(),
                ArticleState::Overview.as_i64(),
                XFLAG_FORGOTTEN,
            ),
            |r| {
                Ok(SparseCandidate {
                    aid: Aid::new(r.get(0)?),
                    mid: r.get(1)?,
                    xflags: r.get(2)?,
                    checked_at: r.get(3)?,
                })
            },
        )?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Return readable (`state > 1` or non-forgotten `Overview`)
    /// article IDs belonging to thread `root_id`, scoped to either
    /// `group_id` (plus external referred articles) or all groups on
    /// `server_id` when `server_wide` is `true`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_thread_readable_aids(
        &self,
        root_id: i64,
        group_id: Option<GroupId>,
        server_id: Option<i64>,
        server_wide: bool,
    ) -> Result<Vec<i64>, StoreError> {
        let mut out = Vec::new();
        if server_wide {
            if let Some(sid) = server_id {
                let mut stmt = self.conn.prepare_cached(concat!(
                    "SELECT a.id FROM article a ",
                    "WHERE (a.root = ?1 OR a.id = ?1) ",
                    "AND (a.state > 1 ",
                    "OR (a.state = 1 AND (a.xflags & ?2) = 0)) ",
                    "AND (NOT EXISTS (",
                    "SELECT 1 FROM group_article ga ",
                    "WHERE ga.aid = a.id) ",
                    "OR EXISTS (",
                    "SELECT 1 FROM group_article ga ",
                    "JOIN group_info g ON g.id = ga.grp ",
                    "AND g.epoch = ga.epoch ",
                    "WHERE ga.aid = a.id AND g.server = ?3)) ",
                    "ORDER BY COALESCE(a.date, 0) ASC, a.id ASC"
                ))?;
                let rows = stmt.query_map(
                    (root_id, XFLAG_FORGOTTEN, sid),
                    |r| r.get::<_, i64>(0),
                )?;
                for r in rows {
                    out.push(r?);
                }
            } else {
                let mut stmt = self.conn.prepare_cached(concat!(
                    "SELECT a.id FROM article a ",
                    "WHERE (a.root = ?1 OR a.id = ?1) ",
                    "AND (a.state > 1 ",
                    "OR (a.state = 1 AND (a.xflags & ?2) = 0)) ",
                    "ORDER BY COALESCE(a.date, 0) ASC, a.id ASC"
                ))?;
                let rows = stmt
                    .query_map((root_id, XFLAG_FORGOTTEN), |r| {
                        r.get::<_, i64>(0)
                    })?;
                for r in rows {
                    out.push(r?);
                }
            }
        } else if let Some(gid) = group_id {
            let mut stmt = self.conn.prepare_cached(concat!(
                "SELECT a.id FROM article a ",
                "WHERE (a.root = ?1 OR a.id = ?1) ",
                "AND (a.state > 1 ",
                "OR (a.state = 1 AND (a.xflags & ?2) = 0)) ",
                "AND (EXISTS (",
                "SELECT 1 FROM group_article ga ",
                "JOIN group_info g ON g.id = ga.grp ",
                "AND g.epoch = ga.epoch ",
                "WHERE ga.aid = a.id AND g.id = ?3) ",
                "OR NOT EXISTS (",
                "SELECT 1 FROM group_article ga ",
                "WHERE ga.aid = a.id)) ",
                "ORDER BY COALESCE(a.date, 0) ASC, a.id ASC"
            ))?;
            let rows = stmt.query_map(
                (root_id, XFLAG_FORGOTTEN, gid.get()),
                |r| r.get::<_, i64>(0),
            )?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self.conn.prepare_cached(concat!(
                "SELECT a.id FROM article a ",
                "WHERE (a.root = ?1 OR a.id = ?1) ",
                "AND (a.state > 1 ",
                "OR (a.state = 1 AND (a.xflags & ?2) = 0)) ",
                "ORDER BY COALESCE(a.date, 0) ASC, a.id ASC"
            ))?;
            let rows = stmt
                .query_map((root_id, XFLAG_FORGOTTEN), |r| {
                    r.get::<_, i64>(0)
                })?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Fetch `(state, loc)` for a single message `aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query or invalid `PackLoc`.
    pub fn message_body_loc(
        &self,
        aid: Aid,
    ) -> Result<Option<(i64, Option<PackLoc>)>, StoreError> {
        let row: Option<(i64, Option<i64>)> = self
            .conn
            .query_row(
                "SELECT state, loc FROM article WHERE id = ?1",
                [aid.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            None => Ok(None),
            Some((state, None)) => Ok(Some((state, None))),
            Some((state, Some(raw))) => {
                let loc = PackLoc::from_raw(raw).map_err(|e| {
                    StoreError::InvalidInput(e.to_string())
                })?;
                Ok(Some((state, Some(loc))))
            }
        }
    }

    /// Fetch article metadata and thread depth for `article.get` /
    /// `nnusctl show`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query or invalid `PackLoc`.
    pub fn article_record(
        &self,
        aid: Aid,
    ) -> Result<Option<ArticleRecord>, StoreError> {
        struct MsgRow {
            state: i64,
            xflags: i64,
            mid: String,
            loc: Option<i64>,
            bytes: Option<i64>,
            mime_class: Option<i64>,
            parent: Option<i64>,
            root: Option<i64>,
            extra: Option<String>,
        }
        let row = self
            .conn
            .query_row(
                concat!(
                    "SELECT state, xflags, mid, loc, bytes, ",
                    "mime_class, parent, root, extra ",
                    "FROM article WHERE id = ?1"
                ),
                [aid.get()],
                |r| {
                    Ok(MsgRow {
                        state: r.get(0)?,
                        xflags: r.get(1)?,
                        mid: r.get(2)?,
                        loc: r.get(3)?,
                        bytes: r.get(4)?,
                        mime_class: r.get(5)?,
                        parent: r.get(6)?,
                        root: r.get(7)?,
                        extra: r.get(8)?,
                    })
                },
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(None);
        };
        let loc = match row.loc {
            Some(raw) => {
                Some(PackLoc::from_raw(raw).map_err(|e| {
                    StoreError::InvalidInput(e.to_string())
                })?)
            }
            None => None,
        };
        let mut depth = 0u32;
        let mut cur = row.parent;
        let mut seen = HashSet::new();
        seen.insert(aid.get());
        let mut p_stmt = self.conn.prepare_cached(
            "SELECT parent FROM article WHERE id = ?1",
        )?;
        while let Some(pid) = cur {
            if !seen.insert(pid) || depth >= 65_536 {
                break;
            }
            depth += 1;
            cur = p_stmt
                .query_row([pid], |r| r.get::<_, Option<i64>>(0))
                .optional()?
                .flatten();
        }
        Ok(Some(ArticleRecord {
            aid,
            state: row.state,
            xflags: row.xflags,
            mid: row.mid,
            loc,
            bytes: row.bytes.and_then(|b| u64::try_from(b).ok()),
            mime_class: row
                .mime_class
                .and_then(|m| u32::try_from(m).ok()),
            parent: row.parent,
            root: row.root,
            depth,
            extra: row.extra,
        }))
    }

    /// Resolve the owning server `(name, config_json, state)` for an
    /// article filtered by protocol `kind`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_server_status_by_kind(
        &self,
        aid: Aid,
        kind: &str,
    ) -> Result<Option<(String, String, i64)>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT a.name, a.config, a.state ",
            "FROM group_article mb ",
            "JOIN group_info f ON f.id = mb.grp ",
            "JOIN server a ON a.id = f.server ",
            "WHERE mb.aid = ?1 AND a.kind = ?2 ",
            "ORDER BY mb.grp ASC LIMIT 1"
        ))?;
        let row = stmt
            .query_row((aid.get(), kind), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .optional()?;
        Ok(row)
    }

    /// Resolve the configured endpoint (`"host:port"`) for an article
    /// whose owning server matches `kind`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_endpoint_by_kind(
        &self,
        aid: Aid,
        kind: &str,
    ) -> Result<Option<String>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT a.config FROM group_article mb ",
            "JOIN group_info f ON f.id = mb.grp ",
            "JOIN server a ON a.id = f.server ",
            "WHERE mb.aid = ?1 AND a.kind = ?2 ",
            "ORDER BY mb.grp ASC"
        ))?;
        let rows = stmt.query_map((aid.get(), kind), |r| {
            r.get::<_, String>(0)
        })?;
        for row in rows {
            let cfg_str = row?;
            if let Ok(val) =
                serde_json::from_str::<serde_json::Value>(&cfg_str)
            {
                if let Some(ep) =
                    val.get("endpoint").and_then(|v| v.as_str())
                    && !ep.trim().is_empty()
                {
                    return Ok(Some(ep.to_owned()));
                }
                if let (Some(host), Some(port)) = (
                    val.get("host").and_then(|v| v.as_str()),
                    val.get("port").and_then(|v| v.as_u64()),
                ) && !host.trim().is_empty()
                {
                    if host.contains(':') {
                        return Ok(Some(format!("[{host}]:{port}")));
                    }
                    return Ok(Some(format!("{host}:{port}")));
                }
            }
        }
        Ok(None)
    }

    /// Return `(server_id, server_name, group_id, group_name)` for
    /// the first active group containing `aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn article_primary_group(
        &self,
        aid: Aid,
    ) -> Result<Option<PrimaryGroupInfo>, StoreError> {
        let row: Option<(i64, String, i64, String)> = self
            .conn
            .query_row(
                concat!(
                    "SELECT s.id, s.name, g.id, g.name ",
                    "FROM group_article ga ",
                    "JOIN group_info g ",
                    "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
                    "JOIN server s ON s.id = g.server ",
                    "WHERE ga.aid = ?1 ",
                    "ORDER BY g.id ASC LIMIT 1"
                ),
                [aid.get()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        Ok(row.map(|(sid, sname, gid, gname)| {
            (ServerId::new(sid), sname, GroupId::new(gid), gname)
        }))
    }

    /// Return active-epoch origin memberships for each `aid` in
    /// `aids`, optionally restricted to `scope_groups`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn article_active_memberships(
        &self,
        aids: &[Aid],
        scope_groups: Option<&[GroupId]>,
    ) -> Result<HashMap<u32, Vec<ArticleOrigin>>, StoreError> {
        let mut out: HashMap<u32, Vec<ArticleOrigin>> =
            HashMap::with_capacity(aids.len());
        if aids.is_empty() {
            return Ok(out);
        }
        let scope_set: Option<HashSet<i64>> = scope_groups
            .map(|gs| gs.iter().map(|g| g.get()).collect());
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.grp, g.name, g.server, ga.artnum ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "WHERE ga.aid = ?1 ORDER BY ga.grp ASC"
        ))?;
        for &aid in aids {
            let Ok(aid_u32) = u32::try_from(aid.get()) else {
                continue;
            };
            let mut rows = stmt.query([aid.get()])?;
            let mut list = Vec::new();
            while let Some(r) = rows.next()? {
                let gid: i64 = r.get(0)?;
                if let Some(ref allow) = scope_set
                    && !allow.contains(&gid)
                {
                    continue;
                }
                let Ok(artnum) = u32::try_from(r.get::<_, i64>(3)?)
                else {
                    continue;
                };
                list.push(ArticleOrigin {
                    group_id: GroupId::new(gid),
                    group_name: r.get(1)?,
                    server_id: ServerId::new(r.get(2)?),
                    artnum,
                });
            }
            if !list.is_empty() {
                out.insert(aid_u32, list);
            }
        }
        Ok(out)
    }

    /// Look up `article.id`s matching a `mid:` query value (exact
    /// indexed `(mid_h, mid)` lookup when no wildcards are present,
    /// or `LIKE` match for `*`/`?` wildcards).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn lookup_aids_by_mid_pattern(
        &self,
        raw_pattern: &str,
    ) -> Result<Vec<Aid>, StoreError> {
        let norm = normalize_mid(raw_pattern);
        if norm.is_empty() {
            return Ok(Vec::new());
        }
        if !norm.contains('*') && !norm.contains('?') {
            return Ok(self
                .lookup_by_mid(norm)?
                .map(|m| vec![Aid::new(m.aid)])
                .unwrap_or_default());
        }
        let like = build_sql_like_pattern(norm);
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id FROM article ",
            "WHERE lower(mid) LIKE ?1 ESCAPE '\\' ",
            "AND state > 0 AND (xflags & ?2) = 0 ",
            "ORDER BY id ASC LIMIT 10000"
        ))?;
        let mut rows = stmt.query((like, XFLAG_FORGOTTEN))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(Aid::new(r.get(0)?));
        }
        Ok(out)
    }
}
