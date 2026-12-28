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

//! Topic hierarchy read queries.

use rusqlite::OptionalExtension;

use super::StoreReader;
use super::types::{TopicMemberRecord, TopicRecord, TopicWireList};
use crate::StoreError;

impl StoreReader {
    /// Resolve a topic specifier (numeric ID or exact name).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn resolve_topic(
        &self,
        spec: &str,
    ) -> Result<Option<i64>, StoreError> {
        if let Ok(id) = spec.parse::<i64>() {
            let found: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM topic WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            if found.is_some() {
                return Ok(found);
            }
        }
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM topic WHERE name = ?1",
                [spec],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found)
    }

    /// List all topics ordered by `(parent NULLS FIRST, pos, id)`
    /// together with their ordered member group IDs.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn topic_list(&self) -> Result<Vec<TopicRecord>, StoreError> {
        let (topics, _) = self.topic_list_wire()?;
        Ok(topics)
    }

    /// List all topics and explicit `(topic_id, group_id, pos)`
    /// membership rows for wire serialization.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn topic_list_wire(
        &self,
    ) -> Result<TopicWireList, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT id, name, parent, pos, hidden FROM topic ",
            "ORDER BY parent IS NOT NULL, parent, pos, id"
        ))?;
        let mut topics: Vec<TopicRecord> = stmt
            .query_map([], |r| {
                Ok(TopicRecord {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    parent: r.get(2)?,
                    pos: r.get(3)?,
                    hidden: r.get::<_, i64>(4)? != 0,
                    group_ids: Vec::new(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut gstmt = self.conn.prepare(concat!(
            "SELECT topic, grp, pos FROM group_topic ",
            "ORDER BY topic, pos, grp"
        ))?;
        let mut by_topic: std::collections::HashMap<i64, Vec<i64>> =
            std::collections::HashMap::new();
        let mut members = Vec::new();
        let grows = gstmt.query_map([], |r| {
            Ok(TopicMemberRecord {
                topic_id: r.get(0)?,
                group_id: r.get(1)?,
                pos: r.get(2)?,
            })
        })?;
        for row in grows {
            let entry = row?;
            by_topic
                .entry(entry.topic_id)
                .or_default()
                .push(entry.group_id);
            members.push(entry);
        }
        for topic in &mut topics {
            if let Some(gids) = by_topic.remove(&topic.id) {
                topic.group_ids = gids;
            }
        }
        Ok((topics, members))
    }
}
