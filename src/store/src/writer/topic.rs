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

//! Topic hierarchy creation, renaming, deletion, indentation, and
//! group assignment.

use std::collections::HashSet;

use nnus_core::GroupId;
use rusqlite::{OptionalExtension, Transaction};

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use crate::StoreError;

impl StoreWriter {
    /// Create a topic with optional `parent` and sibling `pos`,
    /// returning its new topic ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `name` is empty, already exists, or
    /// `parent` does not exist.
    pub fn topic_create(
        &self,
        name: &str,
        parent: Option<i64>,
        pos: i64,
    ) -> Result<i64, StoreError> {
        self.call(|reply| WriteCmd::TopicCreate {
            name: name.to_owned(),
            parent,
            pos,
            reply,
        })
    }

    /// Rename an existing topic.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `new_name` is empty or `topic_id` is
    /// missing.
    pub fn topic_rename(
        &self,
        topic_id: i64,
        new_name: &str,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::TopicRename {
            topic_id,
            new_name: new_name.to_owned(),
            reply,
        })
    }

    /// Delete a topic, re-parenting its child topics and migrating
    /// its member groups back to its parent topic.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `topic_id` does not exist.
    pub fn topic_delete(
        &self,
        topic_id: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::TopicDelete { topic_id, reply })
    }

    /// Reparent (and optionally reposition) a topic while rejecting
    /// cycles.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if `new_parent` would
    /// create a cycle, or [`StoreError::NotFound`] if missing.
    pub fn topic_indent(
        &self,
        topic_id: i64,
        new_parent: Option<i64>,
        new_pos: Option<i64>,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::TopicIndent {
            topic_id,
            new_parent,
            new_pos,
            reply,
        })
    }

    /// Indent (`dir = 1`, under preceding sibling) or unindent
    /// (`dir = -1`, to grandparent) a topic, returning its new
    /// parent topic ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] on invalid `dir`,
    /// boundary violation, or cycle, or [`StoreError::NotFound`] if
    /// `topic_id` is missing.
    pub fn topic_indent_dir(
        &self,
        topic_id: i64,
        dir: i64,
    ) -> Result<Option<i64>, StoreError> {
        self.call(|reply| WriteCmd::TopicIndentDir {
            topic_id,
            dir,
            reply,
        })
    }

    /// Move `group` into `topic_id` at `pos` (or remove from all
    /// topics when `topic_id` is `None`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` or `topic_id` is
    /// missing.
    pub fn topic_move_group(
        &self,
        group: GroupId,
        topic_id: Option<i64>,
        pos: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::TopicMoveGroup {
            group,
            topic_id,
            pos,
            reply,
        })
    }

    /// Move, copy, or remove a batch of groups across topics.
    ///
    /// When `copy` is `false`, memberships are removed from
    /// `from_topic` (or from all topics if `from_topic` is `None`).
    /// When `to_topic` is `Some(dst)`, groups are appended to `dst`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if any referenced group or
    /// topic does not exist.
    pub fn topic_move_groups(
        &self,
        groups: &[GroupId],
        from_topic: Option<i64>,
        to_topic: Option<i64>,
        copy: bool,
    ) -> Result<Vec<GroupId>, StoreError> {
        self.call(|reply| WriteCmd::TopicMoveGroups {
            groups: groups.to_vec(),
            from_topic,
            to_topic,
            copy,
            reply,
        })
    }

    /// Set a topic's `hidden` (collapsed) flag explicitly.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `topic_id` is missing.
    pub fn topic_set_hidden(
        &self,
        topic_id: i64,
        hidden: bool,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::TopicSetHidden {
            topic_id,
            hidden,
            reply,
        })
    }

    /// Set or toggle (`mode = None`) a topic's `hidden` flag,
    /// returning the resulting persisted state.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `topic_id` is missing.
    pub fn topic_toggle_hidden(
        &self,
        topic_id: i64,
        mode: Option<bool>,
    ) -> Result<bool, StoreError> {
        self.call(|reply| WriteCmd::TopicToggleHidden {
            topic_id,
            mode,
            reply,
        })
    }
}

impl WriterEngine {
    pub(super) fn topic_create(
        &mut self,
        name: &str,
        parent: Option<i64>,
        pos: i64,
    ) -> Result<i64, StoreError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidInput(
                "topic name must not be empty".to_owned(),
            ));
        }
        let tx = self.conn.transaction()?;
        let dup: Option<i64> = tx
            .query_row(
                "SELECT id FROM topic WHERE name = ?1",
                [trimmed],
                |r| r.get(0),
            )
            .optional()?;
        if dup.is_some() {
            return Err(StoreError::InvalidInput(format!(
                "topic already exists: {trimmed}"
            )));
        }
        if let Some(pid) = parent {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM topic WHERE id = ?1",
                    [pid],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(StoreError::NotFound(format!(
                    "parent topic {pid}"
                )));
            }
        }
        let eff_pos = if pos > 0 {
            pos
        } else {
            tx.query_row(
                concat!(
                    "SELECT COALESCE(MAX(pos), 0) + 1 FROM topic ",
                    "WHERE parent IS ?1"
                ),
                [parent],
                |r| r.get(0),
            )?
        };
        tx.execute(
            concat!(
                "INSERT INTO topic(name, parent, pos) ",
                "VALUES (?1, ?2, ?3)"
            ),
            (trimmed, parent, eff_pos),
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    pub(super) fn topic_rename(
        &mut self,
        topic_id: i64,
        new_name: &str,
    ) -> Result<(), StoreError> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidInput(
                "topic name must not be empty".to_owned(),
            ));
        }
        let tx = self.conn.transaction()?;
        let dup: Option<i64> = tx
            .query_row(
                "SELECT id FROM topic WHERE name = ?1 AND id != ?2",
                (trimmed, topic_id),
                |r| r.get(0),
            )
            .optional()?;
        if dup.is_some() {
            return Err(StoreError::InvalidInput(format!(
                "topic already exists: {trimmed}"
            )));
        }
        let changed = tx.execute(
            "UPDATE topic SET name = ?1 WHERE id = ?2",
            (trimmed, topic_id),
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "topic {topic_id}"
            )));
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn topic_delete(
        &mut self,
        topic_id: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let parent: Option<Option<i64>> = tx
            .query_row(
                "SELECT parent FROM topic WHERE id = ?1",
                [topic_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(grandparent) = parent else {
            return Err(StoreError::NotFound(format!(
                "topic {topic_id}"
            )));
        };
        if let Some(gp) = grandparent {
            let base_pos: i64 = tx.query_row(
                concat!(
                    "SELECT COALESCE(MAX(pos), 0) FROM group_topic ",
                    "WHERE topic = ?1"
                ),
                [gp],
                |r| r.get(0),
            )?;
            let mut stmt = tx.prepare(concat!(
                "SELECT grp FROM group_topic WHERE topic = ?1 ",
                "ORDER BY pos, grp"
            ))?;
            let members: Vec<i64> = stmt
                .query_map([topic_id], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            for (idx, gid) in members.into_iter().enumerate() {
                let next_pos =
                    base_pos + i64::try_from(idx).unwrap_or(0) + 1;
                tx.execute(
                    concat!(
                        "INSERT OR IGNORE INTO ",
                        "group_topic(grp, topic, pos) ",
                        "VALUES (?1, ?2, ?3)"
                    ),
                    (gid, gp, next_pos),
                )?;
            }
        }
        tx.execute(
            "UPDATE topic SET parent = ?1 WHERE parent = ?2",
            (grandparent, topic_id),
        )?;
        tx.execute("DELETE FROM topic WHERE id = ?1", [topic_id])?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn topic_indent(
        &mut self,
        topic_id: i64,
        new_parent: Option<i64>,
        new_pos: Option<i64>,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM topic WHERE id = ?1",
                [topic_id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(StoreError::NotFound(format!(
                "topic {topic_id}"
            )));
        }

        if let Some(pid) = new_parent {
            Self::check_topic_acyclic(&tx, topic_id, pid)?;
        }

        if let Some(pos) = new_pos {
            tx.execute(
                concat!(
                    "UPDATE topic SET parent = ?1, pos = ?2 ",
                    "WHERE id = ?3"
                ),
                (new_parent, pos, topic_id),
            )?;
        } else {
            tx.execute(
                "UPDATE topic SET parent = ?1 WHERE id = ?2",
                (new_parent, topic_id),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn check_topic_acyclic(
        tx: &Transaction<'_>,
        topic_id: i64,
        candidate_parent: i64,
    ) -> Result<(), StoreError> {
        let mut cur = Some(candidate_parent);
        let mut steps = 0usize;
        while let Some(node) = cur {
            if node == topic_id {
                return Err(StoreError::InvalidInput(
                    "topic parent would create a cycle".to_owned(),
                ));
            }
            steps += 1;
            if steps > 10_000 {
                return Err(StoreError::InvalidInput(
                    "topic hierarchy cycle detected".to_owned(),
                ));
            }
            let next: Option<Option<i64>> = tx
                .query_row(
                    "SELECT parent FROM topic WHERE id = ?1",
                    [node],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(next_parent) = next else {
                return Err(StoreError::NotFound(format!(
                    "parent topic {node}"
                )));
            };
            cur = next_parent;
        }
        Ok(())
    }

    pub(super) fn topic_indent_dir(
        &mut self,
        topic_id: i64,
        dir: i64,
    ) -> Result<Option<i64>, StoreError> {
        if dir != 1 && dir != -1 {
            return Err(StoreError::InvalidInput(
                "topic indent dir must be 1 or -1".to_owned(),
            ));
        }
        let tx = self.conn.transaction()?;
        let cur_parent: Option<Option<i64>> = tx
            .query_row(
                "SELECT parent FROM topic WHERE id = ?1",
                [topic_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(cur_parent) = cur_parent else {
            return Err(StoreError::NotFound(format!(
                "topic {topic_id}"
            )));
        };

        let new_parent = if dir == 1 {
            let mut stmt = tx.prepare(concat!(
                "SELECT id FROM topic WHERE parent IS ?1 ",
                "ORDER BY pos, id"
            ))?;
            let siblings: Vec<i64> = stmt
                .query_map([cur_parent], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            let Some(idx) =
                siblings.iter().position(|&id| id == topic_id)
            else {
                return Err(StoreError::NotFound(format!(
                    "topic {topic_id}"
                )));
            };
            if idx == 0 {
                return Err(StoreError::InvalidInput(
                    "no preceding sibling topic to indent under"
                        .to_owned(),
                ));
            }
            let target_parent = siblings[idx - 1];
            Self::check_topic_acyclic(&tx, topic_id, target_parent)?;
            let next_pos: i64 = tx.query_row(
                concat!(
                    "SELECT COALESCE(MAX(pos), 0) + 1 FROM topic ",
                    "WHERE parent = ?1"
                ),
                [target_parent],
                |r| r.get(0),
            )?;
            tx.execute(
                concat!(
                    "UPDATE topic SET parent = ?1, pos = ?2 ",
                    "WHERE id = ?3"
                ),
                (Some(target_parent), next_pos, topic_id),
            )?;
            Some(target_parent)
        } else {
            let Some(parent_id) = cur_parent else {
                return Err(StoreError::InvalidInput(
                    "top-level topic cannot be unindented".to_owned(),
                ));
            };
            let grandparent: Option<i64> = tx.query_row(
                "SELECT parent FROM topic WHERE id = ?1",
                [parent_id],
                |r| r.get(0),
            )?;
            let mut stmt = tx.prepare(concat!(
                "SELECT id FROM topic WHERE parent IS ?1 ",
                "ORDER BY pos, id"
            ))?;
            let mut gp_children: Vec<i64> = stmt
                .query_map([grandparent], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            let insert_at = gp_children
                .iter()
                .position(|&id| id == parent_id)
                .map_or(gp_children.len(), |i| i + 1);
            gp_children.insert(insert_at, topic_id);
            tx.execute(
                "UPDATE topic SET parent = ?1 WHERE id = ?2",
                (grandparent, topic_id),
            )?;
            for (idx, id) in gp_children.into_iter().enumerate() {
                let pos = i64::try_from(idx).unwrap_or(0) + 1;
                tx.execute(
                    "UPDATE topic SET pos = ?1 WHERE id = ?2",
                    (pos, id),
                )?;
            }
            grandparent
        };
        tx.commit()?;
        Ok(new_parent)
    }

    pub(super) fn topic_move_group(
        &mut self,
        group: GroupId,
        topic_id: Option<i64>,
        pos: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let g_exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?;
        if g_exists.is_none() {
            return Err(StoreError::NotFound(format!(
                "group {}",
                group.get()
            )));
        }
        if let Some(tid) = topic_id {
            let t_exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM topic WHERE id = ?1",
                    [tid],
                    |r| r.get(0),
                )
                .optional()?;
            if t_exists.is_none() {
                return Err(StoreError::NotFound(format!(
                    "topic {tid}"
                )));
            }
        }
        tx.execute(
            "DELETE FROM group_topic WHERE grp = ?1",
            [group.get()],
        )?;
        if let Some(tid) = topic_id {
            tx.execute(
                concat!(
                    "INSERT INTO group_topic(grp, topic, pos) ",
                    "VALUES (?1, ?2, ?3)"
                ),
                (group.get(), tid, pos),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn topic_move_groups(
        &mut self,
        groups: &[GroupId],
        from_topic: Option<i64>,
        to_topic: Option<i64>,
        copy: bool,
    ) -> Result<Vec<GroupId>, StoreError> {
        let tx = self.conn.transaction()?;
        if let Some(tid) = from_topic {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM topic WHERE id = ?1",
                    [tid],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(StoreError::NotFound(format!(
                    "topic {tid}"
                )));
            }
        }
        if let Some(tid) = to_topic {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM topic WHERE id = ?1",
                    [tid],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(StoreError::NotFound(format!(
                    "topic {tid}"
                )));
            }
        }
        let mut unique = Vec::with_capacity(groups.len());
        let mut seen = HashSet::new();
        for &g in groups {
            if !seen.insert(g) {
                continue;
            }
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM group_info WHERE id = ?1",
                    [g.get()],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(StoreError::NotFound(format!(
                    "group {}",
                    g.get()
                )));
            }
            unique.push(g);
        }

        let mut next_pos = if let Some(dst) = to_topic {
            tx.query_row(
                concat!(
                    "SELECT COALESCE(MAX(pos), 0) FROM group_topic ",
                    "WHERE topic = ?1"
                ),
                [dst],
                |r| r.get(0),
            )?
        } else {
            0
        };

        for &g in &unique {
            if !copy {
                if let Some(src) = from_topic {
                    tx.execute(
                        concat!(
                            "DELETE FROM group_topic ",
                            "WHERE grp = ?1 AND topic = ?2"
                        ),
                        (g.get(), src),
                    )?;
                } else {
                    tx.execute(
                        "DELETE FROM group_topic WHERE grp = ?1",
                        [g.get()],
                    )?;
                }
            }
            if let Some(dst) = to_topic {
                let present: Option<i64> = tx
                    .query_row(
                        concat!(
                            "SELECT 1 FROM group_topic ",
                            "WHERE grp = ?1 AND topic = ?2"
                        ),
                        (g.get(), dst),
                        |r| r.get(0),
                    )
                    .optional()?;
                if present.is_none() {
                    next_pos += 1;
                    tx.execute(
                        concat!(
                            "INSERT INTO ",
                            "group_topic(grp, topic, pos) ",
                            "VALUES (?1, ?2, ?3)"
                        ),
                        (g.get(), dst, next_pos),
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(unique)
    }

    pub(super) fn topic_set_hidden(
        &mut self,
        topic_id: i64,
        hidden: bool,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE topic SET hidden = ?1 WHERE id = ?2",
            (i64::from(hidden), topic_id),
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "topic {topic_id}"
            )));
        }
        tx.commit()?;
        Ok(())
    }

    pub(super) fn topic_toggle_hidden(
        &mut self,
        topic_id: i64,
        mode: Option<bool>,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let cur: Option<i64> = tx
            .query_row(
                "SELECT hidden FROM topic WHERE id = ?1",
                [topic_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(cur_val) = cur else {
            return Err(StoreError::NotFound(format!(
                "topic {topic_id}"
            )));
        };
        let next = mode.unwrap_or(cur_val == 0);
        tx.execute(
            "UPDATE topic SET hidden = ?1 WHERE id = ?2",
            (i64::from(next), topic_id),
        )?;
        tx.commit()?;
        Ok(next)
    }
}
