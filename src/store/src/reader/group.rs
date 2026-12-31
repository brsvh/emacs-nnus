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

//! Group lookup, listing, sync-state, and crosspost queries.

use nnus_core::{GroupId, ServerId};
use rusqlite::OptionalExtension;

use super::StoreReader;
use super::index::build_sql_like_pattern;
use super::types::{
    GroupDescription, GroupSummary, GroupSyncState, GroupSyncTarget,
    GroupViewMeta, GroupWireRow,
};
use crate::StoreError;
use crate::marks::{ArticleMark, SyncRange, deserialize_bitmap};
use crate::recovery::load_sync_range_bitmap;
use crate::state::{
    GroupKind, LEVEL_SUBSCRIBED_MAX, XFLAG_FORGOTTEN,
    is_group_subscribed, posting_allowed, validate_group_level,
};

impl StoreReader {
    /// Resolve a group specifier (either numeric group ID or exact
    /// group name) to its [`GroupId`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn resolve_group(
        &self,
        spec: &str,
    ) -> Result<Option<GroupId>, StoreError> {
        if let Ok(id) = spec.parse::<i64>() {
            let found: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM group_info WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(gid) = found {
                return Ok(Some(GroupId::new(gid)));
            }
        }
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM group_info WHERE name = ?1 LIMIT 1",
                [spec],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.map(GroupId::new))
    }

    /// Look up owning server and sync metadata for `group_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_view_meta(
        &self,
        group_id: GroupId,
    ) -> Result<Option<GroupViewMeta>, StoreError> {
        let row = self
            .conn
            .query_row(
                concat!(
                    "SELECT g.server, g.name, s.name, s.kind, ",
                    "s.config, s.state, g.ov_high, g.kind, ",
                    "g.params ",
                    "FROM group_info g ",
                    "JOIN server s ON s.id = g.server ",
                    "WHERE g.id = ?1"
                ),
                [group_id.get()],
                |r| {
                    Ok(GroupViewMeta {
                        group_id,
                        server_id: ServerId::new(r.get(0)?),
                        group_name: r.get(1)?,
                        server_name: r.get(2)?,
                        server_kind: r.get(3)?,
                        server_config: r.get(4)?,
                        server_state: r.get(5)?,
                        ov_high: r.get(6)?,
                        group_kind: r.get(7)?,
                        group_params: r.get(8)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Resolve `anchor_aid`'s normalized subject hash and all `aid`s
    /// in `(group_id, epoch)` sharing that `subj_h`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn same_subject_aids(
        &self,
        group_id: GroupId,
        epoch: i64,
        anchor_aid: i64,
    ) -> Result<(Option<i64>, Vec<u32>), StoreError> {
        let subj_h: Option<i64> = self
            .conn
            .query_row(
                "SELECT subj_h FROM article WHERE id = ?1",
                [anchor_aid],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let Some(sh) = subj_h else {
            return Ok((None, Vec::new()));
        };
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.aid FROM group_article ga ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND ga.epoch = ?2 ",
            "AND a.subj_h = ?3"
        ))?;
        let rows = stmt
            .query_map((group_id.get(), epoch, sh), |r| {
                r.get::<_, i64>(0)
            })?;
        let mut aids = Vec::new();
        for row in rows {
            if let Ok(a32) = u32::try_from(row?) {
                aids.push(a32);
            }
        }
        Ok((Some(sh), aids))
    }

    /// Resolve a group specifier scoped to an optional server name.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn resolve_group_on_server(
        &self,
        spec: &str,
        server_name: Option<&str>,
    ) -> Result<Option<GroupId>, StoreError> {
        let Some(srv) = server_name else {
            return self.resolve_group(spec);
        };
        if let Ok(id) = spec.parse::<i64>() {
            let found: Option<i64> = self
                .conn
                .query_row(
                    concat!(
                        "SELECT g.id FROM group_info g ",
                        "JOIN server s ON s.id = g.server ",
                        "WHERE g.id = ?1 AND s.name = ?2"
                    ),
                    (id, srv),
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(gid) = found {
                return Ok(Some(GroupId::new(gid)));
            }
        }
        let found: Option<i64> = self
            .conn
            .query_row(
                concat!(
                    "SELECT g.id FROM group_info g ",
                    "JOIN server s ON s.id = g.server ",
                    "WHERE g.name = ?1 AND s.name = ?2 LIMIT 1"
                ),
                (spec, srv),
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.map(GroupId::new))
    }

    /// List groups with `level <= max_level` ordered by group ID.
    ///
    /// When `with_counts` is `true`, decodes each active-epoch
    /// `Ticked` bitmap to populate [`GroupSummary::ticked`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `max_level` is outside `1..=9` or a
    /// query fails.
    pub fn group_list(
        &self,
        max_level: i64,
        with_counts: bool,
    ) -> Result<Vec<GroupSummary>, StoreError> {
        let max_lv = validate_group_level(max_level)?;
        let mut out = Vec::new();
        if with_counts {
            struct ListRow {
                id: i64,
                server_id: i64,
                server_name: String,
                name: String,
                kind: i64,
                level: i64,
                unread: i64,
                active_low: Option<i64>,
                active_high: Option<i64>,
                active_count: Option<i64>,
                active_status: Option<String>,
                first_seen: Option<i64>,
                pos: i64,
                description: Option<String>,
                desc_fetched: Option<i64>,
                tick_blob: Option<Vec<u8>>,
            }
            let mut stmt = self.conn.prepare(concat!(
                "SELECT g.id, g.server, s.name, g.name, g.kind, ",
                "g.level, g.unread, g.active_low, g.active_high, ",
                "g.active_count, g.active_status, g.first_seen, ",
                "g.pos, g.description, g.desc_fetched, m.bitmap ",
                "FROM group_info g ",
                "JOIN server s ON s.id = g.server ",
                "LEFT JOIN mark m ON m.grp = g.id ",
                "AND m.kind = ?1 AND m.epoch = g.epoch ",
                "WHERE g.level <= ?2 ",
                "ORDER BY g.level, g.pos, g.id"
            ))?;
            let rows = stmt.query_map(
                (ArticleMark::Ticked as i64, max_lv),
                |r| -> rusqlite::Result<ListRow> {
                    Ok(ListRow {
                        id: r.get(0)?,
                        server_id: r.get(1)?,
                        server_name: r.get(2)?,
                        name: r.get(3)?,
                        kind: r.get(4)?,
                        level: r.get(5)?,
                        unread: r.get(6)?,
                        active_low: r.get(7)?,
                        active_high: r.get(8)?,
                        active_count: r.get(9)?,
                        active_status: r.get(10)?,
                        first_seen: r.get(11)?,
                        pos: r.get(12)?,
                        description: r.get(13)?,
                        desc_fetched: r.get(14)?,
                        tick_blob: r.get(15)?,
                    })
                },
            )?;
            for row in rows {
                let row = row?;
                let ticked = match row.tick_blob {
                    Some(b) => deserialize_bitmap(&b)?.len(),
                    None => 0,
                };
                let posting =
                    posting_allowed(row.active_status.as_deref());
                out.push(GroupSummary {
                    id: row.id,
                    server_id: row.server_id,
                    server_name: row.server_name,
                    name: row.name,
                    kind: row.kind,
                    level: row.level,
                    subscribed: is_group_subscribed(row.level),
                    unread: row.unread,
                    ticked,
                    active_low: row.active_low,
                    active_high: row.active_high,
                    active_count: row.active_count,
                    active_status: row.active_status,
                    posting,
                    first_seen: row.first_seen,
                    pos: row.pos,
                    description: row.description,
                    desc_fetched: row.desc_fetched,
                });
            }
        } else {
            let mut stmt = self.conn.prepare(concat!(
                "SELECT g.id, g.server, s.name, g.name, g.kind, ",
                "g.level, g.unread, g.active_low, g.active_high, ",
                "g.active_count, g.active_status, g.first_seen, ",
                "g.pos, g.description, g.desc_fetched ",
                "FROM group_info g ",
                "JOIN server s ON s.id = g.server ",
                "WHERE g.level <= ?1 ",
                "ORDER BY g.level, g.pos, g.id"
            ))?;
            let rows = stmt.query_map([max_lv], |r| {
                let level: i64 = r.get(5)?;
                let active_status: Option<String> = r.get(10)?;
                let posting =
                    posting_allowed(active_status.as_deref());
                Ok(GroupSummary {
                    id: r.get(0)?,
                    server_id: r.get(1)?,
                    server_name: r.get(2)?,
                    name: r.get(3)?,
                    kind: r.get(4)?,
                    level,
                    subscribed: is_group_subscribed(level),
                    unread: r.get(6)?,
                    ticked: 0,
                    active_low: r.get(7)?,
                    active_high: r.get(8)?,
                    active_count: r.get(9)?,
                    active_status,
                    posting,
                    first_seen: r.get(11)?,
                    pos: r.get(12)?,
                    description: r.get(13)?,
                    desc_fetched: r.get(14)?,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Query groups within `min_level..=max_level` with O(1) mark
    /// cardinalities (`read`, `ticked`, `dormant`) and topic linkage
    /// for IPC `group.list`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if levels are out of range or SQL
    /// fails.
    pub fn group_list_wire(
        &self,
        min_level: i64,
        max_level: i64,
    ) -> Result<Vec<GroupWireRow>, StoreError> {
        let min_lv = validate_group_level(min_level)?;
        let max_lv = validate_group_level(max_level)?;
        if min_lv > max_lv {
            return Ok(Vec::new());
        }
        struct RawWire {
            gid: i64,
            server_id: i64,
            server_name: String,
            server_kind: String,
            server_state: i64,
            server_config: String,
            server_active_fetched: Option<i64>,
            level: i64,
            unread: i64,
            active_low: Option<i64>,
            active_high: Option<i64>,
            active_count: Option<i64>,
            active_seen: Option<i64>,
            ov_low: Option<i64>,
            ov_high: i64,
            highest_modseq: Option<i64>,
            params: Option<String>,
            name: String,
            active_status: Option<String>,
            kind: i64,
            topic: Option<i64>,
            pos: i64,
            description: Option<String>,
            desc_fetched: Option<i64>,
            feed_error: Option<String>,
            feed_http_status: Option<i64>,
            feed_last_fetch: Option<i64>,
            maildir_last_scan: Option<i64>,
            read_blob: Option<Vec<u8>>,
            tick_blob: Option<Vec<u8>>,
            dorm_blob: Option<Vec<u8>>,
        }
        let mut stmt = self.conn.prepare(concat!(
            "SELECT g.id, g.server, s.name, s.kind, s.state, ",
            "s.config, s.active_fetched, g.level, g.unread, ",
            "g.active_low, g.active_high, g.active_count, ",
            "g.active_seen, g.ov_low, g.ov_high, g.highest_modseq, ",
            "g.params, g.name, g.active_status, g.kind, ",
            "(SELECT gt.topic FROM group_topic gt ",
            " WHERE gt.grp = g.id LIMIT 1), ",
            "g.pos, g.description, g.desc_fetched, ",
            "fs.error, fs.http_status, fs.last_fetch, ",
            "mfs.last_scan, mr.bitmap, mt.bitmap, md.bitmap ",
            "FROM group_info g ",
            "JOIN server s ON s.id = g.server ",
            "LEFT JOIN feed_state fs ON fs.grp = g.id ",
            "LEFT JOIN maildir_folder_state mfs ON mfs.grp = g.id ",
            "LEFT JOIN mark mr ON mr.grp = g.id ",
            "  AND mr.kind = ?1 AND mr.epoch = g.epoch ",
            "LEFT JOIN mark mt ON mt.grp = g.id ",
            "  AND mt.kind = ?2 AND mt.epoch = g.epoch ",
            "LEFT JOIN mark md ON md.grp = g.id ",
            "  AND md.kind = ?3 AND md.epoch = g.epoch ",
            "WHERE g.level >= ?4 AND g.level <= ?5 ",
            "ORDER BY g.pos, g.id"
        ))?;
        let rows = stmt.query_map(
            (
                ArticleMark::Read as i64,
                ArticleMark::Ticked as i64,
                ArticleMark::Dormant as i64,
                min_lv,
                max_lv,
            ),
            |r| -> rusqlite::Result<RawWire> {
                Ok(RawWire {
                    gid: r.get(0)?,
                    server_id: r.get(1)?,
                    server_name: r.get(2)?,
                    server_kind: r.get(3)?,
                    server_state: r.get(4)?,
                    server_config: r.get(5)?,
                    server_active_fetched: r.get(6)?,
                    level: r.get(7)?,
                    unread: r.get(8)?,
                    active_low: r.get(9)?,
                    active_high: r.get(10)?,
                    active_count: r.get(11)?,
                    active_seen: r.get(12)?,
                    ov_low: r.get(13)?,
                    ov_high: r.get(14)?,
                    highest_modseq: r.get(15)?,
                    params: r.get(16)?,
                    name: r.get(17)?,
                    active_status: r.get(18)?,
                    kind: r.get(19)?,
                    topic: r.get(20)?,
                    pos: r.get(21)?,
                    description: r.get(22)?,
                    desc_fetched: r.get(23)?,
                    feed_error: r.get(24)?,
                    feed_http_status: r.get(25)?,
                    feed_last_fetch: r.get(26)?,
                    maildir_last_scan: r.get(27)?,
                    read_blob: r.get(28)?,
                    tick_blob: r.get(29)?,
                    dorm_blob: r.get(30)?,
                })
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let row = row?;
            let read_cnt = match row.read_blob {
                Some(b) => deserialize_bitmap(&b)?.len(),
                None => 0,
            };
            let ticked = match row.tick_blob {
                Some(b) => deserialize_bitmap(&b)?.len(),
                None => 0,
            };
            let dormant = match row.dorm_blob {
                Some(b) => deserialize_bitmap(&b)?.len(),
                None => 0,
            };
            let unread_u64 = u64::try_from(row.unread).unwrap_or(0);
            let local_total = unread_u64.saturating_add(read_cnt);
            let total = if local_total > 0 {
                local_total
            } else {
                row.active_count
                    .and_then(|c| u64::try_from(c).ok())
                    .unwrap_or(0)
            };
            out.push(GroupWireRow {
                gid: row.gid,
                server_id: row.server_id,
                server_name: row.server_name,
                server_kind: row.server_kind,
                server_state: row.server_state,
                server_config: row.server_config,
                server_active_fetched: row.server_active_fetched,
                level: row.level,
                unread: row.unread,
                ticked,
                dormant,
                total,
                name: row.name,
                active_status: row.active_status,
                kind: row.kind,
                topic: row.topic,
                pos: row.pos,
                description: row.description,
                desc_fetched: row.desc_fetched,
                ov_low: row.ov_low,
                ov_high: row.ov_high,
                active_low: row.active_low,
                active_high: row.active_high,
                active_count: row.active_count,
                active_seen: row.active_seen,
                highest_modseq: row.highest_modseq,
                params: row.params,
                feed_error: row.feed_error,
                feed_http_status: row.feed_http_status,
                feed_last_fetch: row.feed_last_fetch,
                maildir_last_scan: row.maildir_last_scan,
            });
        }
        Ok(out)
    }

    /// Resolve target groups with owning server metadata for sync,
    /// backfill, or description refresh jobs.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on invalid level or SQL failure.
    pub fn group_sync_targets(
        &self,
        gids: Option<&[i64]>,
        level_max: Option<i64>,
    ) -> Result<Vec<GroupSyncTarget>, StoreError> {
        let max_lv = match level_max {
            Some(lv) => validate_group_level(lv)?,
            None => LEVEL_SUBSCRIBED_MAX,
        };
        let mut stmt = self.conn.prepare(concat!(
            "SELECT g.id, g.name, g.server, s.name, s.kind, ",
            "s.config, g.level, g.ov_low ",
            "FROM group_info g ",
            "JOIN server s ON s.id = g.server ",
            "ORDER BY g.level, g.pos, g.id"
        ))?;
        let rows = stmt.query_map([], |r| {
            let gid: i64 = r.get(0)?;
            let sid: i64 = r.get(2)?;
            Ok(GroupSyncTarget {
                group_id: GroupId::new(gid),
                group_name: r.get(1)?,
                server_id: ServerId::new(sid),
                server_name: r.get(3)?,
                server_kind: r.get(4)?,
                server_config: r.get(5)?,
                level: r.get(6)?,
                ov_low: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let t = row?;
            let matched = match gids {
                Some(ids) => ids.contains(&t.group_id.get()),
                None => t.level <= max_lv,
            };
            if matched {
                out.push(t);
            }
        }
        Ok(out)
    }

    /// Query cached group descriptions filtered by optional server
    /// name and optional group specifier (exact name or numeric ID).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_descriptions(
        &self,
        server: Option<&str>,
        group: Option<&str>,
    ) -> Result<Vec<GroupDescription>, StoreError> {
        let mut out = Vec::new();
        let group_id_filter =
            group.and_then(|g| g.parse::<i64>().ok());
        let mut stmt = self.conn.prepare(concat!(
            "SELECT g.id, g.server, s.name, g.name, ",
            "g.description, g.desc_fetched ",
            "FROM group_info g ",
            "JOIN server s ON s.id = g.server ",
            "WHERE (?1 IS NULL OR s.name = ?1) ",
            "AND (?2 IS NULL OR g.name = ?2 OR g.id = ?3) ",
            "ORDER BY g.level, g.pos, g.id"
        ))?;
        let rows =
            stmt.query_map((server, group, group_id_filter), |r| {
                Ok(GroupDescription {
                    group_id: r.get(0)?,
                    server_id: r.get(1)?,
                    server_name: r.get(2)?,
                    name: r.get(3)?,
                    description: r.get(4)?,
                    desc_fetched: r.get(5)?,
                })
            })?;
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Load sync watermarks and `OvSynced`/`ServerGone` bitmaps for
    /// `group_info`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `group_info` does not exist or query
    /// fails.
    pub fn group_sync_state(
        &self,
        group: GroupId,
    ) -> Result<GroupSyncState, StoreError> {
        type SyncRow = (
            i64,
            String,
            i64,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            i64,
        );
        let row: Option<SyncRow> = self
            .conn
            .query_row(
                concat!(
                    "SELECT server, name, epoch, active_low, ",
                    "active_high, active_count, ov_low, ov_high ",
                    "FROM group_info WHERE id = ?1"
                ),
                [group.get()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            server,
            name,
            epoch,
            active_low,
            active_high,
            active_count,
            ov_low,
            ov_high,
        )) = row
        else {
            return Err(StoreError::NotFound(format!(
                "group {}",
                group.get()
            )));
        };
        let (_, _, ov_synced) = load_sync_range_bitmap(
            &self.conn,
            group.get(),
            SyncRange::OvSynced,
        )?;
        let (_, _, server_gone) = load_sync_range_bitmap(
            &self.conn,
            group.get(),
            SyncRange::ServerGone,
        )?;
        Ok(GroupSyncState {
            id: group,
            server: ServerId::new(server),
            name,
            epoch,
            active_low,
            active_high,
            active_count,
            ov_low,
            ov_high,
            ov_synced,
            server_gone,
        })
    }

    /// Return sorted active-epoch article numbers in `group_info`
    /// whose `article` carries `xflags.forgotten` (`bit 2`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn forgotten_nums(
        &self,
        group: GroupId,
    ) -> Result<Vec<u32>, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT mb.artnum FROM group_article mb ",
            "JOIN group_info f ON f.id = mb.grp ",
            "AND f.epoch = mb.epoch ",
            "JOIN article m ON m.id = mb.aid ",
            "WHERE mb.grp = ?1 AND (m.xflags & ?2) <> 0 ",
            "ORDER BY mb.artnum"
        ))?;
        let rows = stmt
            .query_map((group.get(), XFLAG_FORGOTTEN), |r| {
                r.get::<_, i64>(0)
            })?;
        let mut out = Vec::new();
        for r in rows {
            if let Ok(n32) = u32::try_from(r?) {
                out.push(n32);
            }
        }
        Ok(out)
    }

    /// Return the raw JSON `group_info.params` string for `group_id`,
    /// if set.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_params(
        &self,
        group_id: GroupId,
    ) -> Result<Option<String>, StoreError> {
        let val: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT params FROM group_info WHERE id = ?1",
                [group_id.get()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(val.flatten())
    }

    /// Return all `aid`s in `group_article` for `(group_id, epoch)`
    /// ordered by descending `artnum` that are not present in
    /// `exclude_aids` (used by `/ o` insert-old-articles).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_absent_aids_desc(
        &self,
        group_id: GroupId,
        epoch: i64,
        exclude_aids: &std::collections::HashSet<u32>,
    ) -> Result<Vec<u32>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT aid FROM group_article ",
            "WHERE grp = ?1 AND epoch = ?2 ",
            "ORDER BY artnum DESC"
        ))?;
        let rows = stmt.query_map((group_id.get(), epoch), |r| {
            r.get::<_, i64>(0)
        })?;
        let mut out = Vec::new();
        for row in rows {
            if let Ok(aid) = u32::try_from(row?)
                && !exclude_aids.contains(&aid)
            {
                out.push(aid);
            }
        }
        Ok(out)
    }

    /// Return `(primary_group_name, crossposted_map)` for
    /// `(group_id, epoch)`.
    ///
    /// Articles belonging solely to `group_id` are omitted from
    /// `crossposted_map` and default to `primary_group_name`.
    /// Cross-posted articles map to their sorted comma-separated
    /// active newsgroup names (including `primary_group_name`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `group_id` does not exist or any
    /// SQLite query fails.
    pub fn group_crosspost_names(
        &self,
        group_id: GroupId,
        epoch: i64,
    ) -> Result<
        (String, std::collections::HashMap<u32, String>),
        StoreError,
    > {
        let primary_name: String = self
            .conn
            .query_row(
                "SELECT name FROM group_info WHERE id = ?1",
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

        // Fast path: if no other group holds any articles, there
        // can be no cross-posts at all.
        let has_other: Option<i64> = self
            .conn
            .query_row(
                concat!(
                    "SELECT 1 FROM group_article ",
                    "WHERE grp <> ?1 LIMIT 1"
                ),
                [group_id.get()],
                |r| r.get(0),
            )
            .optional()?;
        if has_other.is_none() {
            return Ok((
                primary_name,
                std::collections::HashMap::new(),
            ));
        }

        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga2.aid, g2.name ",
            "FROM group_article ga1 ",
            "JOIN group_article ga2 ",
            "  ON ga2.aid = ga1.aid AND ga2.grp <> ga1.grp ",
            "JOIN group_info g2 ",
            "  ON g2.id = ga2.grp AND g2.epoch = ga2.epoch ",
            "WHERE ga1.grp = ?1 AND ga1.epoch = ?2"
        ))?;
        let mut by_aid: std::collections::HashMap<u32, Vec<String>> =
            std::collections::HashMap::new();
        let mut rows = stmt.query((group_id.get(), epoch))?;
        while let Some(r) = rows.next()? {
            let aid_i64: i64 = r.get(0)?;
            let Ok(aid) = u32::try_from(aid_i64) else {
                continue;
            };
            let name: String = r.get(1)?;
            by_aid.entry(aid).or_default().push(name);
        }

        let mut out =
            std::collections::HashMap::with_capacity(by_aid.len());
        for (aid, mut names) in by_aid {
            names.push(primary_name.clone());
            names.sort_unstable();
            names.dedup();
            out.insert(aid, names.join(","));
        }
        Ok((primary_name, out))
    }

    /// Return all non-search `group_info.id` values belonging to
    /// `server_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_ids_for_server(
        &self,
        server_id: ServerId,
    ) -> Result<Vec<GroupId>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id FROM group_info ",
            "WHERE server = ?1 AND kind <> ?2 ",
            "ORDER BY id ASC"
        ))?;
        let mut rows = stmt
            .query((server_id.get(), GroupKind::Search.as_i64()))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(GroupId::new(r.get(0)?));
        }
        Ok(out)
    }

    /// Resolve a `group:` search pattern (exact name first, then
    /// case-insensitive substring or wildcard `*`/`?` match) to
    /// matching non-search `GroupId`s.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_ids_matching_pattern(
        &self,
        pattern: &str,
    ) -> Result<Vec<GroupId>, StoreError> {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let search_kind = GroupKind::Search.as_i64();
        if !trimmed.contains('*') && !trimmed.contains('?') {
            let mut exact_stmt =
                self.conn.prepare_cached(concat!(
                    "SELECT id FROM group_info ",
                    "WHERE lower(name) = lower(?1) AND kind <> ?2 ",
                    "ORDER BY id ASC"
                ))?;
            let mut rows =
                exact_stmt.query((trimmed, search_kind))?;
            let mut exact = Vec::new();
            while let Some(r) = rows.next()? {
                exact.push(GroupId::new(r.get(0)?));
            }
            if !exact.is_empty() {
                return Ok(exact);
            }
        }
        let like = build_sql_like_pattern(trimmed);
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id FROM group_info ",
            "WHERE lower(name) LIKE ?1 ESCAPE '\\' ",
            "AND kind <> ?2 ORDER BY id ASC"
        ))?;
        let mut rows = stmt.query((like, search_kind))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(GroupId::new(r.get(0)?));
        }
        Ok(out)
    }

    /// Cold-start fallback for a group's last sync Unix timestamp
    /// when `nnusd` has not yet recorded an in-memory sync since
    /// startup.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_last_sync_fallback(
        &self,
        group_id: GroupId,
        server_id: ServerId,
        server_kind: &str,
        group_kind: i64,
    ) -> Result<Option<i64>, StoreError> {
        if group_kind == GroupKind::Feed.as_i64()
            || server_kind == "feed"
        {
            let ts: Option<i64> = self
                .conn
                .query_row(
                    concat!(
                        "SELECT last_fetch FROM feed_state ",
                        "WHERE grp = ?1"
                    ),
                    [group_id.get()],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            return Ok(ts.filter(|&v| v > 0));
        }
        if server_kind == "maildir" {
            let ts: Option<i64> = self
                .conn
                .query_row(
                    concat!(
                        "SELECT CASE WHEN last_scan > 0 ",
                        "THEN last_scan ",
                        "ELSE MAX(cur_mtime_ns, new_mtime_ns) ",
                        "/ 1000000000 END ",
                        "FROM maildir_folder_state WHERE grp = ?1"
                    ),
                    [group_id.get()],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            return Ok(ts.filter(|&v| v > 0));
        }
        let ts: Option<i64> = self
            .conn
            .query_row(
                "SELECT active_fetched FROM server WHERE id = ?1",
                [server_id.get()],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(ts.filter(|&v| v > 0))
    }
}
