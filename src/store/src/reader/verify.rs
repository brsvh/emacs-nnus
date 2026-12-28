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

//! Query-plan inspection, database statistics, and invariant checks.

use std::fs;

use rusqlite::OptionalExtension;

use super::StoreReader;
use super::types::{
    DbStats, GlobalMarkCounts, GroupEpochInfo, TableStat,
    VerifyReport,
};
use crate::StoreError;
use crate::marks::{ArticleMark, GlobalMarkKind};
use crate::recovery::{
    compute_group_unread, load_and_replay_global_marks,
    load_group_mark_bitmap, read_marks_seq,
    rebuild_global_marks_from_truth,
};
use crate::schema::{
    BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND, EXPECTED_TABLES,
};

impl StoreReader {
    /// Return `EXPLAIN QUERY PLAN` detail lines for `sql`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if preparing `sql` fails.
    pub fn explain_query_plan(
        &self,
        sql: &str,
    ) -> Result<Vec<String>, StoreError> {
        let query = format!("EXPLAIN QUERY PLAN {sql}");
        let mut stmt = self.conn.prepare(&query)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(3))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Collect `dbstat` table/index sizes, row counts, active epochs,
    /// and `global_marks` cardinalities.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or metadata failure.
    pub fn db_stats(&self) -> Result<DbStats, StoreError> {
        let file_bytes = fs::metadata(&self.path)?.len();
        let messages: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM article",
            [],
            |r| r.get(0),
        )?;
        let group_articles: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM group_article",
            [],
            |r| r.get(0),
        )?;

        let mut objects = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(concat!(
            "SELECT name, SUM(pgsize) AS bytes, COUNT(*) AS pages ",
            "FROM dbstat GROUP BY name ORDER BY bytes DESC, name ASC"
        )) {
            let rows = stmt.query_map([], |r| {
                Ok(TableStat {
                    name: r.get(0)?,
                    bytes: r.get(1)?,
                    pages: r.get(2)?,
                })
            })?;
            for r in rows {
                objects.push(r?);
            }
        }

        let mut fstmt = self.conn.prepare(concat!(
            "SELECT id, name, epoch, unread ",
            "FROM group_info ORDER BY id",
        ))?;
        let groups = fstmt
            .query_map([], |r| {
                Ok(GroupEpochInfo {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    epoch: r.get(2)?,
                    unread: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let gm = match load_and_replay_global_marks(&self.conn)? {
            Some((loaded, _)) => loaded,
            None => rebuild_global_marks_from_truth(&self.conn)?,
        };
        let marks_seq = read_marks_seq(&self.conn)?;

        let denom = group_articles.max(messages).max(1) as f64;
        let bytes_per_row = (file_bytes as f64) / denom;

        Ok(DbStats {
            path: self.path.clone(),
            file_bytes,
            messages,
            group_articles,
            bytes_per_row,
            objects,
            groups,
            global_marks: GlobalMarkCounts {
                marks_seq,
                read_all: gm.bitmap(GlobalMarkKind::ReadAll).len(),
                ticked_any: gm
                    .bitmap(GlobalMarkKind::TickedAny)
                    .len(),
                dormant_any: gm
                    .bitmap(GlobalMarkKind::DormantAny)
                    .len(),
                persistent: gm
                    .bitmap(GlobalMarkKind::Persistent)
                    .len(),
            },
        })
    }

    /// Run `PRAGMA integrity_check`, check all 25 `STRICT` tables,
    /// check `group_info.unread`, and verify `global_marks`
    /// bit-for-bit against `mark` + `group_article` +
    /// `article.state == 3`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if querying SQLite fails.
    pub fn verify(&self) -> Result<VerifyReport, StoreError> {
        let mut errors = Vec::new();

        let integrity_check: String = self.conn.query_row(
            "PRAGMA integrity_check",
            [],
            |r| r.get(0),
        )?;
        if integrity_check != "ok" {
            errors.push(format!(
                "integrity_check failed: {integrity_check}"
            ));
        }

        let mut tstmt = self.conn.prepare(concat!(
            "SELECT name, strict FROM pragma_table_list ",
            "WHERE schema = 'main' AND type = 'table' ",
            "AND name NOT LIKE 'sqlite_%' ",
            "ORDER BY name"
        ))?;
        let tables: Vec<(String, i64)> = tstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;

        let strict_tables =
            tables.iter().filter(|(_, s)| *s == 1).count();
        let names: Vec<&str> =
            tables.iter().map(|(n, _)| n.as_str()).collect();
        let expected_tables = EXPECTED_TABLES.len();
        let all_strict = names == EXPECTED_TABLES
            && strict_tables == expected_tables;
        if !all_strict {
            errors.push(format!(
                "expected {} STRICT tables, got {} ({} STRICT)",
                expected_tables,
                tables.len(),
                strict_tables
            ));
        }

        let has_local_server: bool = self
            .conn
            .query_row(
                concat!(
                    "SELECT 1 FROM server ",
                    "WHERE name = ?1 AND kind = ?2"
                ),
                (BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND),
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !has_local_server {
            errors
                .push("missing built-in local server row".to_owned());
        }

        let mut fstmt = self
            .conn
            .prepare("SELECT id, epoch, unread FROM group_info")?;
        let groups: Vec<(i64, i64, i64)> = fstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut unread_mismatches = 0usize;
        for (gid, epoch, cached) in groups {
            let (_, _, read_bm) = load_group_mark_bitmap(
                &self.conn,
                gid,
                ArticleMark::Read,
            )?;
            let truth = compute_group_unread(
                &self.conn, gid, epoch, &read_bm,
            )?;
            if truth != cached {
                unread_mismatches += 1;
                errors.push(format!(
                    "group {gid} unread {cached} != {truth}"
                ));
            }
        }

        let truth_gm = rebuild_global_marks_from_truth(&self.conn)?;
        let global_marks_exact =
            match load_and_replay_global_marks(&self.conn)? {
                Some((loaded, _)) => {
                    let eq = GlobalMarkKind::ALL.iter().all(|&k| {
                        loaded.bitmap(k) == truth_gm.bitmap(k)
                    });
                    if !eq {
                        errors.push(
                            "global_marks bitmap mismatch vs truth"
                                .to_owned(),
                        );
                    }
                    eq
                }
                None => {
                    errors.push(
                    "global_marks snapshot missing or seq mismatch"
                        .to_owned(),
                );
                    false
                }
            };

        Ok(VerifyReport {
            ok: errors.is_empty(),
            integrity_check,
            strict_tables,
            all_strict,
            unread_mismatches,
            global_marks_exact,
            errors,
        })
    }
}
