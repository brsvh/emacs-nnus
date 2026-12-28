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

//! Server catalog, browse pagination, and bogus-group queries.

use nnus_core::{Aid, GroupId, ServerId};
use rusqlite::OptionalExtension;

use super::StoreReader;
use super::index::build_sql_like_pattern;
use super::types::{
    BrowseGroupPage, BrowseGroupRow, ReferServerRow, ServerRow,
};
use crate::StoreError;
use crate::state::{LEVEL_SUBSCRIBED_MAX, posting_allowed};

impl StoreReader {
    /// List all servers registered in `server` with total and
    /// subscribed group counts.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn server_list(&self) -> Result<Vec<ServerRow>, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT s.id, s.kind, s.name, s.config, s.caps, ",
            "s.state, s.active_fetched, s.ephemeral, COUNT(g.id), ",
            "COALESCE(SUM(CASE WHEN g.level <= ?1 ",
            "THEN 1 ELSE 0 END), 0) ",
            "FROM server s ",
            "LEFT JOIN group_info g ON g.server = s.id ",
            "GROUP BY s.id ",
            "ORDER BY s.id ASC"
        ))?;
        let rows = stmt.query_map([LEVEL_SUBSCRIBED_MAX], |r| {
            Ok(ServerRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                name: r.get(2)?,
                config: r.get(3)?,
                caps: r.get(4)?,
                state: r.get(5)?,
                active_fetched: r.get(6)?,
                ephemeral: r.get::<_, i64>(7)? != 0,
                group_count: r.get(8)?,
                subscribed_count: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Look up one server row by numeric [`ServerId`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn server_by_id(
        &self,
        sid: ServerId,
    ) -> Result<Option<ServerRow>, StoreError> {
        self.conn
            .query_row(
                concat!(
                    "SELECT s.id, s.kind, s.name, s.config, s.caps, ",
                    "s.state, s.active_fetched, s.ephemeral, ",
                    "COUNT(g.id), ",
                    "COALESCE(SUM(CASE WHEN g.level <= ?1 ",
                    "THEN 1 ELSE 0 END), 0) ",
                    "FROM server s ",
                    "LEFT JOIN group_info g ON g.server = s.id ",
                    "WHERE s.id = ?2 ",
                    "GROUP BY s.id"
                ),
                (LEVEL_SUBSCRIBED_MAX, sid.get()),
                |r| {
                    Ok(ServerRow {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        name: r.get(2)?,
                        config: r.get(3)?,
                        caps: r.get(4)?,
                        state: r.get(5)?,
                        active_fetched: r.get(6)?,
                        ephemeral: r.get::<_, i64>(7)? != 0,
                        group_count: r.get(8)?,
                        subscribed_count: r.get(9)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Look up one server row by unique server name.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn server_by_name(
        &self,
        name: &str,
    ) -> Result<Option<ServerRow>, StoreError> {
        self.conn
            .query_row(
                concat!(
                    "SELECT s.id, s.kind, s.name, s.config, s.caps, ",
                    "s.state, s.active_fetched, s.ephemeral, ",
                    "COUNT(g.id), ",
                    "COALESCE(SUM(CASE WHEN g.level <= ?1 ",
                    "THEN 1 ELSE 0 END), 0) ",
                    "FROM server s ",
                    "LEFT JOIN group_info g ON g.server = s.id ",
                    "WHERE s.name = ?2 ",
                    "GROUP BY s.id"
                ),
                (LEVEL_SUBSCRIBED_MAX, name),
                |r| {
                    Ok(ServerRow {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        name: r.get(2)?,
                        config: r.get(3)?,
                        caps: r.get(4)?,
                        state: r.get(5)?,
                        active_fetched: r.get(6)?,
                        ephemeral: r.get::<_, i64>(7)? != 0,
                        group_count: r.get(8)?,
                        subscribed_count: r.get(9)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Return subscribed (`level <= 5`) groups whose active status is
    /// `'x'` or which were absent from the owning server's latest
    /// `LIST ACTIVE` refresh (`active_seen < server.active_fetched`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn bogus_subscribed_groups(
        &self,
        server: Option<ServerId>,
    ) -> Result<Vec<(i64, String, String)>, StoreError> {
        let mut out = Vec::new();
        if let Some(sid) = server {
            let mut stmt = self.conn.prepare(concat!(
                "SELECT g.id, s.name, g.name ",
                "FROM group_info g ",
                "JOIN server s ON s.id = g.server ",
                "WHERE g.level <= ?1 AND s.id = ?2 ",
                "AND s.kind != 'local' ",
                "AND (TRIM(COALESCE(g.active_status, '')) = 'x' ",
                "OR (s.active_fetched IS NOT NULL ",
                "AND COALESCE(g.active_seen, 0) ",
                "< s.active_fetched)) ",
                "ORDER BY g.pos ASC, g.id ASC"
            ))?;
            let rows = stmt.query_map(
                (LEVEL_SUBSCRIBED_MAX, sid.get()),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(concat!(
                "SELECT g.id, s.name, g.name ",
                "FROM group_info g ",
                "JOIN server s ON s.id = g.server ",
                "WHERE g.level <= ?1 ",
                "AND s.kind != 'local' ",
                "AND (TRIM(COALESCE(g.active_status, '')) = 'x' ",
                "OR (s.active_fetched IS NOT NULL ",
                "AND COALESCE(g.active_seen, 0) ",
                "< s.active_fetched)) ",
                "ORDER BY g.pos ASC, g.id ASC"
            ))?;
            let rows = stmt
                .query_map([LEVEL_SUBSCRIBED_MAX], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Browse groups belonging to `server` with optional case-
    /// insensitive substring or wildcard (`*`, `?`) filtering and
    /// deterministic `offset`/`limit` pagination.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_browse_page(
        &self,
        server: ServerId,
        pattern: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<BrowseGroupPage, StoreError> {
        let like_pat = pattern
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(build_sql_like_pattern);
        let lim_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let off_i64 = i64::try_from(offset).unwrap_or(i64::MAX);

        let (total_i64, rows) = if let Some(ref pat) = like_pat {
            let tot: i64 = self.conn.query_row(
                concat!(
                    "SELECT COUNT(*) FROM group_info ",
                    "WHERE server = ?1 ",
                    "AND LOWER(name) LIKE ?2 ESCAPE '\\'"
                ),
                (server.get(), pat.as_str()),
                |r| r.get(0),
            )?;
            let mut stmt = self.conn.prepare(concat!(
                "SELECT id, name, level, active_low, active_high, ",
                "active_count, active_status, description ",
                "FROM group_info ",
                "WHERE server = ?1 ",
                "AND LOWER(name) LIKE ?2 ESCAPE '\\' ",
                "ORDER BY name ASC LIMIT ?3 OFFSET ?4"
            ))?;
            let mapped = stmt
                .query_map(
                    (server.get(), pat.as_str(), lim_i64, off_i64),
                    map_browse_row,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            (tot, mapped)
        } else {
            let tot: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM group_info WHERE server = ?1",
                [server.get()],
                |r| r.get(0),
            )?;
            let mut stmt = self.conn.prepare(concat!(
                "SELECT id, name, level, active_low, active_high, ",
                "active_count, active_status, description ",
                "FROM group_info ",
                "WHERE server = ?1 ",
                "ORDER BY name ASC LIMIT ?2 OFFSET ?3"
            ))?;
            let mapped = stmt
                .query_map(
                    (server.get(), lim_i64, off_i64),
                    map_browse_row,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            (tot, mapped)
        };

        Ok(BrowseGroupPage {
            server_id: server.get(),
            total: usize::try_from(total_i64).unwrap_or(0),
            offset,
            limit,
            rows,
        })
    }

    /// Look up an server's `(ServerId, config_json)` by name.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn server_config(
        &self,
        name: &str,
    ) -> Result<Option<(ServerId, String)>, StoreError> {
        let row: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT id, config FROM server WHERE name = ?1",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.map(|(id, cfg)| (ServerId::new(id), cfg)))
    }

    /// List configured servers matching `kind` as
    /// `(ServerId, name, config)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn servers_by_kind(
        &self,
        kind: &str,
    ) -> Result<Vec<(ServerId, String, String)>, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT id, name, config FROM server ",
            "WHERE kind = ?1 ORDER BY id"
        ))?;
        let rows = stmt.query_map([kind], |r| {
            let id: i64 = r.get(0)?;
            let name: String = r.get(1)?;
            let config: String = r.get(2)?;
            Ok((ServerId::new(id), name, config))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Resolve the owning server matching protocol `kind` for a
    /// referral request from `group_id`, `aid`, or optionally the
    /// first configured server of that kind.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn resolve_server_for_kind(
        &self,
        kind: &str,
        group_id: Option<GroupId>,
        aid: Option<Aid>,
        allow_fallback_any: bool,
    ) -> Result<Option<ReferServerRow>, StoreError> {
        if let Some(gid) = group_id
            && let Some(row) = self
                .conn
                .query_row(
                    concat!(
                        "SELECT s.id, s.name, s.config, s.state ",
                        "FROM group_info g ",
                        "JOIN server s ON s.id = g.server ",
                        "WHERE g.id = ?1 AND s.kind = ?2"
                    ),
                    (gid.get(), kind),
                    |r| {
                        Ok(ReferServerRow {
                            sid: r.get(0)?,
                            name: r.get(1)?,
                            config: r.get(2)?,
                            db_state: r.get(3)?,
                        })
                    },
                )
                .optional()?
        {
            return Ok(Some(row));
        }
        if let Some(a) = aid
            && let Some(row) = self
                .conn
                .query_row(
                    concat!(
                        "SELECT s.id, s.name, s.config, s.state ",
                        "FROM group_article ga ",
                        "JOIN group_info g ON g.id = ga.grp ",
                        "JOIN server s ON s.id = g.server ",
                        "WHERE ga.aid = ?1 AND s.kind = ?2 ",
                        "ORDER BY ga.grp ASC LIMIT 1"
                    ),
                    (a.get(), kind),
                    |r| {
                        Ok(ReferServerRow {
                            sid: r.get(0)?,
                            name: r.get(1)?,
                            config: r.get(2)?,
                            db_state: r.get(3)?,
                        })
                    },
                )
                .optional()?
        {
            return Ok(Some(row));
        }
        if allow_fallback_any {
            return Ok(self
                .conn
                .query_row(
                    concat!(
                        "SELECT id, name, config, state ",
                        "FROM server WHERE kind = ?1 ",
                        "ORDER BY id ASC LIMIT 1"
                    ),
                    [kind],
                    |r| {
                        Ok(ReferServerRow {
                            sid: r.get(0)?,
                            name: r.get(1)?,
                            config: r.get(2)?,
                            db_state: r.get(3)?,
                        })
                    },
                )
                .optional()?);
        }
        Ok(None)
    }
}

fn map_browse_row(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<BrowseGroupRow> {
    let active_low: Option<i64> = r.get(3)?;
    let active_high: Option<i64> = r.get(4)?;
    let active_count: Option<i64> = r.get(5)?;
    let active_status: Option<String> = r.get(6)?;
    let estimated_count = match (active_low, active_high) {
        (Some(lo), Some(hi)) if hi > 0 && hi >= lo => {
            hi.saturating_sub(lo).saturating_add(1)
        }
        _ => active_count.unwrap_or(0).max(0),
    };
    let posting = posting_allowed(active_status.as_deref());
    Ok(BrowseGroupRow {
        id: r.get(0)?,
        name: r.get(1)?,
        level: r.get(2)?,
        active_low,
        active_high,
        estimated_count,
        active_status,
        posting,
        description: r.get(7)?,
    })
}
