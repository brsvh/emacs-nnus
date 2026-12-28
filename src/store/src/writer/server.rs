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

//! Server registry, runtime state, ephemeral sweep, and compaction.

use nnus_core::ServerId;
use rusqlite::OptionalExtension;

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use crate::StoreError;
use crate::schema::{
    BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND,
};

impl StoreWriter {
    /// Ensure a `server` row exists and return its [`ServerId`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn ensure_server(
        &self,
        kind: &str,
        name: &str,
        config: &str,
    ) -> Result<ServerId, StoreError> {
        self.call(|reply| WriteCmd::EnsureServer {
            kind: kind.to_owned(),
            name: name.to_owned(),
            config: config.to_owned(),
            reply,
        })
    }

    /// Upsert a non-sensitive server definition via
    /// `ON CONFLICT(name) DO UPDATE`, preserving any existing
    /// `server.id` and referencing foreign keys.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if attempting to change
    /// the built-in `local` server kind, or [`StoreError`] on SQLite
    /// or channel failure.
    pub fn upsert_server_config(
        &self,
        kind: &str,
        name: &str,
        config: &str,
    ) -> Result<ServerId, StoreError> {
        self.call(|reply| WriteCmd::UpsertServerConfig {
            kind: kind.to_owned(),
            name: name.to_owned(),
            config: config.to_owned(),
            reply,
        })
    }

    /// Upsert an ad-hoc foreign server, setting `ephemeral = 1` on
    /// initial insert when `ephemeral` is `true` without downgrading
    /// an already-promoted permanent server.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on invalid name or SQLite failure.
    pub fn upsert_ephemeral_server(
        &self,
        kind: &str,
        name: &str,
        config: &str,
        ephemeral: bool,
    ) -> Result<ServerId, StoreError> {
        self.call(|reply| WriteCmd::UpsertEphemeralServer {
            kind: kind.to_owned(),
            name: name.to_owned(),
            config: config.to_owned(),
            ephemeral,
            reply,
        })
    }

    /// Cache the latest server `CAPABILITIES`/`OVERVIEW.FMT` JSON
    /// snapshot on `server.caps`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn update_server_caps(
        &self,
        server: ServerId,
        caps_json: &str,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpdateServerCaps {
            server,
            caps: caps_json.to_owned(),
            reply,
        })
    }

    /// Persist `server.state` (`0=ok`, `1=auth-needed`,
    /// `2=disabled/denied`, `3=error`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn update_server_state(
        &self,
        server: ServerId,
        state: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpdateServerState {
            server,
            state,
            reply,
        })
    }

    /// Delete `server` if it owns zero groups and zero `send_queue`
    /// rows; otherwise mark it `SERVER_STATE_DISABLED` (`2`) to keep
    /// foreign keys and reading marks intact.
    ///
    /// Returns `true` when the `server` row was deleted.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn delete_server_if_unused(
        &self,
        server: ServerId,
    ) -> Result<bool, StoreError> {
        self.call(|reply| WriteCmd::DeleteServerIfUnused {
            server,
            reply,
        })
    }

    /// Cascade-delete an ephemeral server and its unsubscribed cached
    /// rows in strict foreign-key order when it has zero kept groups
    /// (`level <= 7`) and zero `send_queue` entries.
    ///
    /// If the server owns any kept group (`level <= 7`), promotes it
    /// to permanent (`ephemeral = 0`) and returns `Ok(false)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn delete_ephemeral_server_if_unsubscribed(
        &self,
        server: ServerId,
    ) -> Result<bool, StoreError> {
        self.call(|reply| {
            WriteCmd::DeleteEphemeralServerIfUnsubscribed {
                server,
                reply,
            }
        })
    }

    /// Sweep all unpromoted `ephemeral = 1` servers that have zero
    /// kept groups (`level <= 7`) and zero `send_queue` entries.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn sweep_ephemeral_servers(
        &self,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::SweepEphemeralServers { reply })
    }

    /// Run a passive WAL checkpoint and `PRAGMA optimize`, returning
    /// the checkpointed frame count.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn compact_store(&self) -> Result<i64, StoreError> {
        self.call(|reply| WriteCmd::CompactStore { reply })
    }
}

impl WriterEngine {
    pub(super) fn ensure_server(
        &mut self,
        kind: &str,
        name: &str,
        config: &str,
    ) -> Result<ServerId, StoreError> {
        let tx = self.conn.transaction()?;
        let existing: Option<(i64, String, String)> = tx
            .query_row(
                concat!(
                    "SELECT id, kind, config FROM server ",
                    "WHERE name = ?1"
                ),
                [name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let id = match existing {
            Some((id, existing_kind, existing_config)) => {
                if existing_kind != kind {
                    return Err(StoreError::InvalidInput(format!(
                        concat!(
                            "server '{}' already exists with ",
                            "kind '{}', not '{}'"
                        ),
                        name, existing_kind, kind
                    )));
                }
                let trimmed = config.trim();
                if !trimmed.is_empty()
                    && trimmed != "{}"
                    && config != existing_config
                {
                    tx.execute(
                        concat!(
                            "UPDATE server SET config = ?1 ",
                            "WHERE id = ?2"
                        ),
                        (config, id),
                    )?;
                }
                id
            }
            None => {
                tx.execute(
                    concat!(
                        "INSERT INTO server(kind, name, config) ",
                        "VALUES (?1, ?2, ?3)"
                    ),
                    (kind, name, config),
                )?;
                tx.last_insert_rowid()
            }
        };
        tx.commit()?;
        Ok(ServerId::new(id))
    }

    pub(super) fn upsert_server_config(
        &mut self,
        kind: &str,
        name: &str,
        config: &str,
    ) -> Result<ServerId, StoreError> {
        if name.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "server name must not be empty".to_owned(),
            ));
        }
        if name == BUILTIN_LOCAL_SERVER
            && kind != BUILTIN_LOCAL_SERVER_KIND
        {
            return Err(StoreError::InvalidInput(format!(
                concat!(
                    "built-in server '{}' must keep kind '{}', ",
                    "not '{}'"
                ),
                BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND, kind
            )));
        }
        let tx = self.conn.transaction()?;
        let id: i64 = tx.query_row(
            concat!(
                "INSERT INTO server(kind, name, config, ephemeral) ",
                "VALUES (?1, ?2, ?3, 0) ",
                "ON CONFLICT(name) DO UPDATE SET ",
                "kind = excluded.kind, ",
                "config = excluded.config, ",
                "ephemeral = 0 ",
                "RETURNING id"
            ),
            (kind, name, config),
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(ServerId::new(id))
    }

    pub(super) fn upsert_ephemeral_server(
        &mut self,
        kind: &str,
        name: &str,
        config: &str,
        ephemeral: bool,
    ) -> Result<ServerId, StoreError> {
        if name.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "server name must not be empty".to_owned(),
            ));
        }
        if name == BUILTIN_LOCAL_SERVER {
            return Err(StoreError::InvalidInput(
                "cannot mark built-in local server ephemeral"
                    .to_owned(),
            ));
        }
        let eph_i64 = i64::from(ephemeral);
        let tx = self.conn.transaction()?;
        let id: i64 = tx.query_row(
            concat!(
                "INSERT INTO server(kind, name, config, ephemeral) ",
                "VALUES (?1, ?2, ?3, ?4) ",
                "ON CONFLICT(name) DO UPDATE SET ",
                "kind = excluded.kind, ",
                "config = excluded.config, ",
                "ephemeral = CASE WHEN excluded.ephemeral = 0 ",
                "THEN 0 ELSE server.ephemeral END ",
                "RETURNING id"
            ),
            (kind, name, config, eph_i64),
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(ServerId::new(id))
    }

    pub(super) fn update_server_caps(
        &mut self,
        server: ServerId,
        caps: &str,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE server SET caps = ?1 WHERE id = ?2",
            (caps, server.get()),
        )?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn update_server_state(
        &mut self,
        server: ServerId,
        state: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE server SET state = ?1 WHERE id = ?2",
            (state, server.get()),
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "server {}",
                server.get()
            )));
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn delete_server_if_unused(
        &mut self,
        server: ServerId,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let exists: Option<String> = tx
            .query_row(
                "SELECT kind FROM server WHERE id = ?1",
                [server.get()],
                |r| r.get(0),
            )
            .optional()?;
        let Some(kind) = exists else {
            return Err(StoreError::NotFound(format!(
                "server {}",
                server.get()
            )));
        };
        if kind == "local" {
            return Err(StoreError::InvalidInput(
                "cannot delete built-in local server".to_owned(),
            ));
        }
        let gcnt: i64 = tx.query_row(
            "SELECT COUNT(*) FROM group_info WHERE server = ?1",
            [server.get()],
            |r| r.get(0),
        )?;
        let qcnt: i64 = tx.query_row(
            "SELECT COUNT(*) FROM send_queue WHERE server = ?1",
            [server.get()],
            |r| r.get(0),
        )?;
        let deleted = if gcnt == 0 && qcnt == 0 {
            tx.execute(
                "DELETE FROM server WHERE id = ?1",
                [server.get()],
            )?;
            true
        } else {
            tx.execute(
                "UPDATE server SET state = ?1 WHERE id = ?2",
                (crate::SERVER_STATE_DISABLED, server.get()),
            )?;
            false
        };
        tx.commit()?;
        Ok(deleted)
    }

    pub(super) fn delete_ephemeral_server_if_unsubscribed(
        &mut self,
        server: ServerId,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let row: Option<(String, i64)> = tx
            .query_row(
                "SELECT kind, ephemeral FROM server WHERE id = ?1",
                [server.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((kind, eph)) = row else {
            return Ok(false);
        };
        if kind == BUILTIN_LOCAL_SERVER_KIND || eph == 0 {
            return Ok(false);
        }
        let kept_groups: i64 = tx.query_row(
            concat!(
                "SELECT COUNT(*) FROM group_info ",
                "WHERE server = ?1 AND level <= 7"
            ),
            [server.get()],
            |r| r.get(0),
        )?;
        let queued: i64 = tx.query_row(
            "SELECT COUNT(*) FROM send_queue WHERE server = ?1",
            [server.get()],
            |r| r.get(0),
        )?;
        if kept_groups > 0 || queued > 0 {
            tx.execute(
                "UPDATE server SET ephemeral = 0 WHERE id = ?1",
                [server.get()],
            )?;
            tx.commit()?;
            return Ok(false);
        }
        // Cascade-delete in strict foreign-key dependency order.
        let sid = server.get();
        for sql in [
            concat!(
                "DELETE FROM group_topic WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM mark WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM sync_range WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM group_article_kw WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM group_article WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM feed_item WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM feed_state WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM sync_oplog WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            "DELETE FROM keyword WHERE server = ?1",
            "DELETE FROM group_info WHERE server = ?1",
            "DELETE FROM server WHERE id = ?1",
        ] {
            tx.execute(sql, [sid])?;
        }
        tx.commit()?;
        Ok(true)
    }

    pub(super) fn sweep_ephemeral_servers(
        &mut self,
    ) -> Result<usize, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM server WHERE ephemeral = 1")?;
        let ids: Vec<i64> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut removed = 0usize;
        for id in ids {
            if self.delete_ephemeral_server_if_unsubscribed(
                ServerId::new(id),
            )? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    pub(super) fn compact_store(
        &mut self,
    ) -> Result<i64, StoreError> {
        let checkpointed: i64 = self.conn.query_row(
            "PRAGMA wal_checkpoint(PASSIVE)",
            [],
            |r| r.get(2),
        )?;
        self.conn.execute_batch("PRAGMA optimize;")?;
        Ok(checkpointed)
    }
}
