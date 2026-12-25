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

//! Complete 20-table SQLite `STRICT` DDL and WAL PRAGMA setup (§3.3).

use rusqlite::Connection;

use crate::StoreError;

/// Current `meta.sqlite` schema version.
pub const SCHEMA_VERSION: i64 = 1;

/// All 20 `STRICT` tables defined by §3.3 of the architecture spec.
pub const EXPECTED_TABLES: [&str; 20] = [
    "account",
    "article_rev",
    "crypto_status",
    "draft",
    "feed_item",
    "feed_state",
    "folder",
    "global_marks",
    "global_marks_journal",
    "index_queue",
    "keyword",
    "marks",
    "membership",
    "membership_kw",
    "message",
    "meta",
    "outbox_job",
    "pack",
    "sync_oplog",
    "zdict",
];

const SCHEMA_DDL: &str = include_str!("schema.sql");

/// Configure WAL, page size, cache, and foreign keys on `conn`.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] if any PRAGMA fails.
pub fn apply_pragmas(
    conn: &Connection,
    read_only: bool,
) -> Result<(), StoreError> {
    if !read_only {
        conn.execute_batch(concat!(
            "PRAGMA page_size = 4096;",
            "PRAGMA journal_mode = WAL;",
            "PRAGMA synchronous = NORMAL;",
            "PRAGMA foreign_keys = ON;",
            "PRAGMA wal_autocheckpoint = 4000;",
            "PRAGMA cache_size = -65536;",
            "PRAGMA busy_timeout = 5000;",
        ))?;
    } else {
        conn.execute_batch(concat!(
            "PRAGMA query_only = ON;",
            "PRAGMA cache_size = -65536;",
            "PRAGMA busy_timeout = 5000;",
        ))?;
    }
    Ok(())
}

/// Create all 20 `STRICT` tables, secondary indexes, and initial
/// `meta` keys if absent.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on DDL failure.
pub fn init_schema(conn: &Connection) -> Result<(), StoreError> {
    apply_pragmas(conn, false)?;
    conn.execute_batch(SCHEMA_DDL)?;
    conn.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES (?1, ?2)",
        ("schema_version", SCHEMA_VERSION),
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES (?1, ?2)",
        ("marks_seq", 0i64),
    )?;
    conn.execute(
        "INSERT OR IGNORE INTO meta(key, value) VALUES (?1, ?2)",
        ("index_seq_tail", 0i64),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_20_tables_are_created_strict_and_meta_preserves_text()
    -> Result<(), StoreError> {
        let conn = Connection::open_in_memory()?;
        init_schema(&conn)?;

        let mut stmt = conn.prepare(concat!(
            "SELECT name, strict FROM pragma_table_list ",
            "WHERE schema = 'main' AND type = 'table' ",
            "AND name NOT LIKE 'sqlite_%' ",
            "ORDER BY name",
        ))?;
        let rows: Vec<(String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;

        let names: Vec<&str> =
            rows.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, EXPECTED_TABLES);
        assert!(rows.iter().all(|(_, strict)| *strict == 1));

        // STRICT `ANY` column must preserve `'007'` as TEXT.
        conn.execute(
            "INSERT INTO meta(key, value) VALUES ('probe', '007')",
            [],
        )?;
        let (ty, val): (String, String) = conn.query_row(
            concat!(
                "SELECT typeof(value), value FROM meta ",
                "WHERE key = 'probe'",
            ),
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        assert_eq!(ty, "text");
        assert_eq!(val, "007");

        // Writing TEXT into INTEGER column must fail under STRICT.
        conn.execute(
            concat!(
                "INSERT INTO account(id, kind, name, config) ",
                "VALUES (1, 'nntp', 'local', '{}')",
            ),
            [],
        )?;
        let bad = conn.execute(
            concat!(
                "INSERT INTO folder(account, name, kind, level) ",
                "VALUES (1, 'g.test', 0, 'not-an-int')",
            ),
            [],
        );
        assert!(bad.is_err());
        Ok(())
    }
}
