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

//! Complete 25-table SQLite `STRICT` DDL and WAL PRAGMA setup.

use rusqlite::{Connection, OptionalExtension};

use crate::StoreError;

/// Current `meta.sqlite` schema version.
pub const SCHEMA_VERSION: i64 = 1;

/// Return the linked `libsqlite3` `(version_number, version_string)`.
#[must_use]
pub fn sqlite_version() -> (i32, &'static str) {
    (rusqlite::version_number(), rusqlite::version())
}

/// Name of the built-in local server row seeded during schema init.
pub const BUILTIN_LOCAL_SERVER: &str = "local";

/// Kind of the built-in local server row seeded during schema init.
pub const BUILTIN_LOCAL_SERVER_KIND: &str = "local";

/// Name of the built-in RSS / Atom / JSON Feed server row lazily
/// ensured when the first feed group is added.
pub const BUILTIN_FEEDS_SERVER: &str = "feeds";

/// Kind of the built-in RSS / Atom / JSON Feed server row.
pub const BUILTIN_FEEDS_SERVER_KIND: &str = "feed";

/// All 25 `STRICT` tables in `meta.sqlite`.
pub const EXPECTED_TABLES: [&str; 25] = [
    "article",
    "article_rev",
    "crypto_status",
    "draft",
    "feed_item",
    "feed_state",
    "global_marks",
    "global_marks_journal",
    "group_article",
    "group_article_kw",
    "group_info",
    "group_topic",
    "index_queue",
    "keyword",
    "maildir_entry",
    "maildir_folder_state",
    "mark",
    "meta",
    "pack",
    "send_queue",
    "server",
    "sync_oplog",
    "sync_range",
    "topic",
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

/// Initialize all 25 `STRICT` tables, secondary indexes, and initial
/// `meta` keys if absent, rejecting databases with a mismatched
/// `meta.schema_version`.
///
/// # Errors
///
/// Returns [`StoreError`] on DDL failure or unsupported version.
pub fn init_schema(conn: &mut Connection) -> Result<(), StoreError> {
    apply_pragmas(conn, false)?;

    let has_meta: bool = conn
        .query_row(
            concat!(
                "SELECT 1 FROM sqlite_master ",
                "WHERE type = 'table' AND name = 'meta'",
            ),
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);

    if has_meta {
        let existing_ver: Option<i64> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(version) = existing_ver
            && version != SCHEMA_VERSION
        {
            return Err(StoreError::VerificationFailed(format!(
                concat!(
                    "unsupported schema_version {} ",
                    "(expected {})",
                ),
                version, SCHEMA_VERSION,
            )));
        }
    }

    conn.execute_batch(SCHEMA_DDL)?;
    ensure_meta_defaults(conn)?;
    ensure_builtin_local_server(conn)?;
    Ok(())
}

fn ensure_meta_defaults(conn: &Connection) -> Result<(), StoreError> {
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

fn ensure_builtin_local_server(
    conn: &Connection,
) -> Result<(), StoreError> {
    conn.execute(
        concat!(
            "INSERT OR IGNORE INTO server(kind, name, config) ",
            "VALUES (?1, ?2, '{}')",
        ),
        (BUILTIN_LOCAL_SERVER_KIND, BUILTIN_LOCAL_SERVER),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_25_tables_are_created_strict_and_meta_preserves_text()
    -> Result<(), StoreError> {
        let mut conn = Connection::open_in_memory()?;
        init_schema(&mut conn)?;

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

        // Built-in local server must be seeded idempotently.
        let (local_kind, local_cfg): (String, String) = conn
            .query_row(
                concat!(
                    "SELECT kind, config FROM server ",
                    "WHERE name = ?1",
                ),
                [BUILTIN_LOCAL_SERVER],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
        assert_eq!(local_kind, BUILTIN_LOCAL_SERVER_KIND);
        assert_eq!(local_cfg, "{}");

        // Writing TEXT into INTEGER column must fail under STRICT.
        conn.execute(
            concat!(
                "INSERT INTO server(kind, name, config) ",
                "VALUES ('nntp', 'local-nntp', '{}')",
            ),
            [],
        )?;
        let sid: i64 = conn.query_row(
            "SELECT id FROM server WHERE name = 'local-nntp'",
            [],
            |r| r.get(0),
        )?;
        let bad = conn.execute(
            concat!(
                "INSERT INTO group_info(server, name, kind, level) ",
                "VALUES (?1, 'g.test', 0, 'not-an-int')",
            ),
            [sid],
        );
        assert!(bad.is_err());

        // CHECK constraint must reject out-of-range group level.
        let bad_level = conn.execute(
            concat!(
                "INSERT INTO group_info(server, name, kind, level) ",
                "VALUES (?1, 'g.bad', 0, 10)",
            ),
            [sid],
        );
        assert!(bad_level.is_err());

        // New columns on group_info, article, and draft exist and
        // group_info_level_pos is used by ordered level queries.
        conn.execute(
            concat!(
                "INSERT INTO group_info(server, name, kind, level, ",
                "pos, description, desc_fetched) ",
                "VALUES (?1, 'g.ok', 0, 3, 7, 'Sample desc', 100)",
            ),
            [sid],
        )?;
        conn.execute(
            concat!(
                "INSERT INTO article(mid_h, state, mid, extra) ",
                "VALUES (1, 1, 'a@ex', '{\"to\":\"b@ex\"}')",
            ),
            [],
        )?;
        conn.execute(
            concat!(
                "INSERT INTO draft(headers, updated, flags) ",
                "VALUES ('{}', 100, 1)",
            ),
            [],
        )?;
        let plan: String = conn.query_row(
            concat!(
                "EXPLAIN QUERY PLAN ",
                "SELECT id FROM group_info ",
                "WHERE level <= 5 ORDER BY level, pos, id",
            ),
            [],
            |r| r.get(3),
        )?;
        assert!(
            plan.contains("group_info_level_pos"),
            "expected group_info_level_pos in plan, got: {plan}"
        );

        // Maildir server kind, maildir_entry CHECK, and indexes.
        conn.execute(
            concat!(
                "INSERT INTO server(kind, name, config) ",
                "VALUES ('maildir', 'local-md', ",
                "'{\"path\":\"/tmp\"}')",
            ),
            [],
        )?;
        let md_sid: i64 = conn.query_row(
            "SELECT id FROM server WHERE name = 'local-md'",
            [],
            |r| r.get(0),
        )?;
        conn.execute(
            concat!(
                "INSERT INTO group_info(server, name, kind, level) ",
                "VALUES (?1, 'INBOX', 1, 3)",
            ),
            [md_sid],
        )?;
        let md_gid: i64 = conn.query_row(
            "SELECT id FROM group_info WHERE server = ?1",
            [md_sid],
            |r| r.get(0),
        )?;
        conn.execute(
            concat!(
                "INSERT INTO maildir_folder_state(",
                "grp, rel_path, cur_mtime_ns, new_mtime_ns, ",
                "last_scan) VALUES (?1, 'INBOX', 10, 20, 30)",
            ),
            [md_gid],
        )?;
        let bad_sub = conn.execute(
            concat!(
                "INSERT INTO maildir_entry(",
                "grp, epoch, artnum, aid, subdir, filename, ",
                "base_prefix, disk_flags, size, mtime_ns) ",
                "VALUES (?1, 0, 1, 1, 'tmp', 'x', 'x', '', 1, 1)",
            ),
            [md_gid],
        );
        assert!(bad_sub.is_err());
        conn.execute(
            concat!(
                "INSERT INTO maildir_entry(",
                "grp, epoch, artnum, aid, subdir, filename, ",
                "base_prefix, uid, disk_flags, size, mtime_ns) ",
                "VALUES (?1, 0, 1, 1, 'cur', 'a,U=1:2,S', ",
                "'a,U=1', 1, 'S', 42, 99)",
            ),
            [md_gid],
        )?;
        let pk_plan: String = conn.query_row(
            concat!(
                "EXPLAIN QUERY PLAN ",
                "SELECT filename FROM maildir_entry ",
                "WHERE grp = ?1 AND epoch = 0 AND artnum = 1",
            ),
            [md_gid],
            |r| r.get(3),
        )?;
        assert!(
            pk_plan.contains("PRIMARY KEY"),
            "expected PRIMARY KEY in plan, got: {pk_plan}"
        );
        let aid_plan: String = conn.query_row(
            concat!(
                "EXPLAIN QUERY PLAN ",
                "SELECT filename FROM maildir_entry WHERE aid = 1",
            ),
            [],
            |r| r.get(3),
        )?;
        assert!(
            aid_plan.contains("maildir_entry_aid"),
            "expected maildir_entry_aid in plan, got: {aid_plan}"
        );
        Ok(())
    }

    #[test]
    fn init_schema_rejects_mismatched_schema_version()
    -> Result<(), StoreError> {
        let mut conn = Connection::open_in_memory()?;
        init_schema(&mut conn)?;
        conn.execute(
            "UPDATE meta SET value = 99 WHERE key = 'schema_version'",
            [],
        )?;
        let err = init_schema(&mut conn);
        assert!(matches!(
            err,
            Err(StoreError::VerificationFailed(_))
        ));
        Ok(())
    }
}
