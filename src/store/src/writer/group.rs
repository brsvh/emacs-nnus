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

//! Group creation, subscription levels, ordering, sorting, and saved
//! search groups.

use std::collections::HashSet;

use nnus_core::{GroupId, ServerId};
use rusqlite::{OptionalExtension, Transaction};

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::types::ActiveGroupEntry;
use crate::StoreError;
use crate::schema::{
    BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND,
};
use crate::state::{
    GroupKind, LEVEL_DEFAULT_SUBSCRIBED, LEVEL_DEFAULT_UNSUBSCRIBED,
    LEVEL_SUBSCRIBED_MAX, LEVEL_ZOMBIE, is_group_subscribed,
    validate_group_level,
};

impl StoreWriter {
    /// Ensure a `group_info` row exists under `server` with default
    /// subscribed level (`3`) and return its [`GroupId`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn ensure_group(
        &self,
        server: ServerId,
        name: &str,
        kind: i64,
    ) -> Result<GroupId, StoreError> {
        self.ensure_group_with_level(
            server,
            name,
            kind,
            LEVEL_DEFAULT_SUBSCRIBED,
        )
    }

    /// Ensure a `group_info` row exists under `server`, inserting
    /// with `level` (`1..=9`) if newly created (does not overwrite
    /// an existing group's level).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `level` is outside `1..=9` or
    /// SQLite fails.
    pub fn ensure_group_with_level(
        &self,
        server: ServerId,
        name: &str,
        kind: i64,
        level: i64,
    ) -> Result<GroupId, StoreError> {
        let lv = validate_group_level(level)?;
        self.call(|reply| WriteCmd::EnsureGroup {
            server,
            name: name.to_owned(),
            kind,
            level: lv,
            reply,
        })
    }

    /// Update `group_info.level` to `level` (`1..=9`) and return the
    /// previous level.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if `level` is outside
    /// `1..=9`, or [`StoreError::NotFound`] if `group` is missing.
    pub fn set_group_level(
        &self,
        group: GroupId,
        level: i64,
    ) -> Result<i64, StoreError> {
        let lv = validate_group_level(level)?;
        self.call(|reply| WriteCmd::SetGroupLevel {
            group,
            level: lv,
            reply,
        })
    }

    /// Set or toggle subscription levels for a batch of groups in one
    /// transaction.  When `toggle` is `true`, subscribed groups
    /// (`1..=5`) move to `6` and unsubscribed/zombie/killed groups
    /// (`6..=9`) move to `3`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if `level` is invalid
    /// or both `level` and `toggle` are unset, or
    /// [`StoreError::NotFound`] if any target group does not exist.
    pub fn set_groups_level(
        &self,
        groups: &[GroupId],
        level: Option<i64>,
        toggle: bool,
    ) -> Result<Vec<(GroupId, i64)>, StoreError> {
        if let Some(lv) = level {
            validate_group_level(lv)?;
        } else if !toggle {
            return Err(StoreError::InvalidInput(
                "either level or toggle must be specified".to_owned(),
            ));
        }
        self.call(|reply| WriteCmd::SetGroupsLevel {
            groups: groups.to_vec(),
            level,
            toggle,
            reply,
        })
    }

    /// Ensure and set `level` for named groups under `server_name`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if `level` is outside
    /// `1..=9`, or [`StoreError::NotFound`] if `server_name` is
    /// unknown.
    pub fn subscribe_groups(
        &self,
        server_name: &str,
        names: &[String],
        level: i64,
    ) -> Result<Vec<(GroupId, String, i64)>, StoreError> {
        let lv = validate_group_level(level)?;
        self.call(|reply| WriteCmd::SubscribeGroups {
            server_name: server_name.to_owned(),
            names: names.to_vec(),
            level: lv,
            reply,
        })
    }

    /// Upsert groups discovered via NNTP `LIST ACTIVE`.
    ///
    /// Unknown remote groups are inserted with `level = 8` (zombie)
    /// and `first_seen = now`, never auto-subscribed (`level = 3`).
    /// Existing groups keep their current `level` and `first_seen`
    /// while updating `active_low`, `active_high`, and
    /// `active_status`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn upsert_active_groups(
        &self,
        server: ServerId,
        entries: Vec<ActiveGroupEntry>,
        now: i64,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::UpsertActiveGroups {
            server,
            entries,
            now,
            reply,
        })
    }

    /// Update `active_status` (and `first_seen` if unset) on one
    /// existing group without changing its level.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn update_group_active_status(
        &self,
        group: GroupId,
        status: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpdateGroupActiveStatus {
            group,
            status: status.to_owned(),
            now,
            reply,
        })
    }

    /// Batch-update `group_info.description` and `desc_fetched` for
    /// matching `(server, name)` rows, returning the number of rows
    /// updated.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn update_group_descriptions(
        &self,
        server: ServerId,
        descriptions: Vec<(String, String)>,
        fetched_at: i64,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::UpdateGroupDescriptions {
            server,
            descriptions,
            fetched_at,
            reply,
        })
    }

    /// Set or clear the JSON `policy` string for `group_info`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn set_group_params(
        &self,
        group: GroupId,
        policy: Option<&str>,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::SetGroupParams {
            group,
            policy: policy.map(str::to_owned),
            reply,
        })
    }

    /// Create or update a persistent search group
    /// (`GroupKind::Search`) owned by the built-in `local` server,
    /// storing `params_json` in `group_info.params`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if `name` is empty,
    /// `level` is outside `1..=9`, or a non-search group on `local`
    /// already owns `name`.
    pub fn save_search_group(
        &self,
        name: &str,
        params_json: &str,
        level: i64,
    ) -> Result<GroupId, StoreError> {
        let lv = validate_group_level(level)?;
        if name.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "search group name cannot be empty".to_owned(),
            ));
        }
        self.call(|reply| WriteCmd::SaveSearchGroup {
            name: name.trim().to_owned(),
            params_json: params_json.to_owned(),
            level: lv,
            reply,
        })
    }
}

impl WriterEngine {
    pub(super) fn ensure_group_with_level(
        &mut self,
        server: ServerId,
        name: &str,
        kind: i64,
        level: i64,
    ) -> Result<GroupId, StoreError> {
        let lv = validate_group_level(level)?;
        let tx = self.conn.transaction()?;
        let id = ensure_group_with_level_in_tx(
            &tx,
            server.get(),
            name,
            kind,
            lv,
        )?;
        tx.commit()?;
        Ok(GroupId::new(id))
    }

    pub(super) fn set_group_level(
        &mut self,
        group: GroupId,
        level: i64,
    ) -> Result<i64, StoreError> {
        let lv = validate_group_level(level)?;
        let tx = self.conn.transaction()?;
        let prev: i64 = tx
            .query_row(
                "SELECT level FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;
        tx.execute(
            "UPDATE group_info SET level = ?1 WHERE id = ?2",
            (lv, group.get()),
        )?;
        if lv <= 7 {
            tx.execute(
                concat!(
                    "UPDATE server SET ephemeral = 0 ",
                    "WHERE id = (SELECT server FROM group_info ",
                    "WHERE id = ?1) AND ephemeral = 1"
                ),
                [group.get()],
            )?;
        }
        tx.commit()?;
        Ok(prev)
    }

    pub(super) fn set_groups_level(
        &mut self,
        groups: &[GroupId],
        level: Option<i64>,
        toggle: bool,
    ) -> Result<Vec<(GroupId, i64)>, StoreError> {
        if groups.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.conn.transaction()?;
        let mut out = Vec::with_capacity(groups.len());
        let mut promote_groups: Vec<i64> = Vec::new();
        {
            let mut sel = tx.prepare_cached(
                "SELECT level FROM group_info WHERE id = ?1",
            )?;
            let mut upd = tx.prepare_cached(
                "UPDATE group_info SET level = ?1 WHERE id = ?2",
            )?;
            for &gid in groups {
                let cur: i64 = sel
                    .query_row([gid.get()], |r| r.get(0))
                    .optional()?
                    .ok_or_else(|| {
                        StoreError::NotFound(format!(
                            "group {}",
                            gid.get()
                        ))
                    })?;
                let next = if toggle {
                    if is_group_subscribed(cur) {
                        LEVEL_DEFAULT_UNSUBSCRIBED
                    } else {
                        LEVEL_DEFAULT_SUBSCRIBED
                    }
                } else {
                    validate_group_level(
                        level.unwrap_or(LEVEL_DEFAULT_SUBSCRIBED),
                    )?
                };
                upd.execute((next, gid.get()))?;
                if next <= 7 {
                    promote_groups.push(gid.get());
                }
                out.push((gid, next));
            }
        }
        if !promote_groups.is_empty() {
            let mut promo = tx.prepare_cached(concat!(
                "UPDATE server SET ephemeral = 0 ",
                "WHERE id = (SELECT server FROM group_info ",
                "WHERE id = ?1) AND ephemeral = 1"
            ))?;
            for gid in promote_groups {
                promo.execute([gid])?;
            }
        }
        tx.commit()?;
        Ok(out)
    }

    pub(super) fn subscribe_groups(
        &mut self,
        server_name: &str,
        names: &[String],
        level: i64,
    ) -> Result<Vec<(GroupId, String, i64)>, StoreError> {
        let lv = validate_group_level(level)?;
        let tx = self.conn.transaction()?;
        let sid: i64 = tx
            .query_row(
                "SELECT id FROM server WHERE name = ?1",
                [server_name],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("server {server_name}"))
            })?;
        let mut out = Vec::with_capacity(names.len());
        for raw_name in names {
            let name = raw_name.trim();
            if name.is_empty() {
                continue;
            }
            let gid =
                ensure_group_with_level_in_tx(&tx, sid, name, 0, lv)?;
            tx.execute(
                "UPDATE group_info SET level = ?1 WHERE id = ?2",
                (lv, gid),
            )?;
            out.push((GroupId::new(gid), name.to_owned(), lv));
        }
        if !out.is_empty() && lv <= 7 {
            tx.execute(
                concat!(
                    "UPDATE server SET ephemeral = 0 ",
                    "WHERE id = ?1 AND ephemeral = 1"
                ),
                [sid],
            )?;
        }
        tx.commit()?;
        Ok(out)
    }

    pub(super) fn upsert_active_groups(
        &mut self,
        server: ServerId,
        entries: &[ActiveGroupEntry],
        now: i64,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            concat!(
                "UPDATE group_info SET active_seen = NULL ",
                "WHERE server = ?1"
            ),
            [server.get()],
        )?;
        if !entries.is_empty() {
            let srv_kind: String = tx
                .query_row(
                    "SELECT kind FROM server WHERE id = ?1",
                    [server.get()],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or_default();
            let grp_kind: i64 = match srv_kind.as_str() {
                "imap" | "maildir" => 1,
                "feed" => 2,
                _ => 0,
            };
            let mut next_pos: i64 = tx.query_row(
                "SELECT COALESCE(MAX(pos), 0) FROM group_info",
                [],
                |r| r.get(0),
            )?;
            let mut existing: HashSet<String> = HashSet::new();
            {
                let mut sel = tx.prepare(
                    "SELECT name FROM group_info WHERE server = ?1",
                )?;
                let rows = sel.query_map([server.get()], |r| {
                    r.get::<_, String>(0)
                })?;
                for row in rows {
                    existing.insert(row?);
                }
            }
            let mut seen_new: HashSet<&str> =
                HashSet::with_capacity(entries.len());
            {
                let mut stmt = tx.prepare_cached(concat!(
                    "INSERT INTO group_info(",
                    "server, name, kind, level, active_low, ",
                    "active_high, active_status, first_seen, ",
                    "active_seen, pos",
                    ") VALUES (?1, ?2, ?9, ?3, ?4, ?5, ?6, ",
                    "?7, ?7, ?8) ",
                    "ON CONFLICT(server, name) DO UPDATE SET ",
                    "active_low = excluded.active_low, ",
                    "active_high = excluded.active_high, ",
                    "active_status = excluded.active_status, ",
                    "first_seen = COALESCE(",
                    "group_info.first_seen, excluded.first_seen), ",
                    "active_seen = excluded.active_seen"
                ))?;
                for entry in entries {
                    let pos = if !existing.contains(&entry.name)
                        && seen_new.insert(entry.name.as_str())
                    {
                        next_pos += 1;
                        next_pos
                    } else {
                        0
                    };
                    stmt.execute((
                        server.get(),
                        entry.name.as_str(),
                        LEVEL_ZOMBIE,
                        entry.low,
                        entry.high,
                        entry.status.as_str(),
                        now,
                        pos,
                        grp_kind,
                    ))?;
                }
            }
        }
        tx.execute(
            "UPDATE server SET active_fetched = ?1 WHERE id = ?2",
            (now, server.get()),
        )?;
        tx.commit()?;
        Ok(entries.len())
    }

    pub(super) fn update_group_active_status(
        &mut self,
        group: GroupId,
        status: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            concat!(
                "UPDATE group_info SET active_status = ?1, ",
                "first_seen = COALESCE(first_seen, ?2) ",
                "WHERE id = ?3"
            ),
            (status, now, group.get()),
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "group {}",
                group.get()
            )));
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn update_group_descriptions(
        &mut self,
        server: ServerId,
        descriptions: &[(String, String)],
        fetched_at: i64,
    ) -> Result<usize, StoreError> {
        if descriptions.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut updated = 0usize;
        {
            let mut stmt = tx.prepare_cached(concat!(
                "UPDATE group_info ",
                "SET description = ?1, desc_fetched = ?2 ",
                "WHERE server = ?3 AND name = ?4"
            ))?;
            for (name, desc) in descriptions {
                let changed = stmt.execute((
                    desc.as_str(),
                    fetched_at,
                    server.get(),
                    name.as_str(),
                ))?;
                updated += changed;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    pub(super) fn set_group_params(
        &mut self,
        group: GroupId,
        policy: Option<&str>,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE group_info SET params = ?1 WHERE id = ?2",
            (policy, group.get()),
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "group {}",
                group.get()
            )));
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn save_search_group(
        &mut self,
        name: &str,
        params_json: &str,
        level: i64,
    ) -> Result<GroupId, StoreError> {
        let tx = self.conn.transaction()?;
        let local_sid: i64 = match tx
            .query_row(
                "SELECT id FROM server WHERE name = ?1 AND kind = ?2",
                (BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND),
                |r| r.get(0),
            )
            .optional()?
        {
            Some(id) => id,
            None => {
                tx.execute(
                    concat!(
                        "INSERT INTO server(kind, name, config) ",
                        "VALUES (?1, ?2, '{}')"
                    ),
                    (BUILTIN_LOCAL_SERVER_KIND, BUILTIN_LOCAL_SERVER),
                )?;
                tx.last_insert_rowid()
            }
        };

        let search_kind = GroupKind::Search.as_i64();
        let existing: Option<(i64, i64, i64)> = tx
            .query_row(
                concat!(
                    "SELECT id, kind, level FROM group_info ",
                    "WHERE server = ?1 AND name = ?2"
                ),
                (local_sid, name),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let gid = match existing {
            Some((id, kind, cur_level)) => {
                if kind != search_kind {
                    return Err(StoreError::InvalidInput(format!(
                        concat!(
                            "local group '{}' already exists ",
                            "with kind {}, not search"
                        ),
                        name, kind
                    )));
                }
                let next_level = if cur_level > LEVEL_SUBSCRIBED_MAX {
                    level
                } else {
                    cur_level
                };
                tx.execute(
                    concat!(
                        "UPDATE group_info ",
                        "SET params = ?1, level = ?2 WHERE id = ?3"
                    ),
                    (params_json, next_level, id),
                )?;
                id
            }
            None => {
                let next_pos: i64 = tx.query_row(
                    concat!(
                        "SELECT COALESCE(MAX(pos), 0) + 1 ",
                        "FROM group_info"
                    ),
                    [],
                    |r| r.get(0),
                )?;
                tx.execute(
                    concat!(
                        "INSERT INTO group_info(",
                        "server, name, kind, level, pos, params",
                        ") VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
                    ),
                    (
                        local_sid,
                        name,
                        search_kind,
                        level,
                        next_pos,
                        params_json,
                    ),
                )?;
                tx.last_insert_rowid()
            }
        };
        tx.commit()?;
        Ok(GroupId::new(gid))
    }
}

pub(super) fn ensure_group_in_tx(
    tx: &Transaction<'_>,
    server_id: i64,
    name: &str,
    kind: i64,
) -> Result<i64, StoreError> {
    ensure_group_with_level_in_tx(
        tx,
        server_id,
        name,
        kind,
        LEVEL_DEFAULT_SUBSCRIBED,
    )
}

pub(super) fn ensure_group_with_level_in_tx(
    tx: &Transaction<'_>,
    server_id: i64,
    name: &str,
    kind: i64,
    level: i64,
) -> Result<i64, StoreError> {
    tx.execute(
        concat!(
            "INSERT OR IGNORE INTO group_info(",
            "server, name, kind, level, pos",
            ") VALUES (?1, ?2, ?3, ?4, ",
            "COALESCE((SELECT MAX(pos) + 1 FROM group_info), 1))"
        ),
        (server_id, name, kind, level),
    )?;
    let id: i64 = tx.query_row(
        "SELECT id FROM group_info WHERE server = ?1 AND name = ?2",
        (server_id, name),
        |r| r.get(0),
    )?;
    Ok(id)
}
