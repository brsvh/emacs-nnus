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

//! Complete 20-table SQLite `STRICT` DDL, WAL PRAGMA setup, and
//! startup `R0` forward schema migrations (§3.3).

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use crate::StoreError;

/// Current `meta.sqlite` schema version.
pub const SCHEMA_VERSION: i64 = 3;

/// All 23 `STRICT` tables defined by §3.3 (schema version 3).
pub const EXPECTED_TABLES: [&str; 23] = [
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

const MIGRATE_V1_TO_V2_SQL: &str = concat!(
    "DROP INDEX IF EXISTS message_mid_h;",
    "DROP INDEX IF EXISTS message_parent;",
    "DROP INDEX IF EXISTS message_root_date;",
    "DROP INDEX IF EXISTS message_subjfb;",
    "DROP INDEX IF EXISTS membership_aid;",
    "DROP INDEX IF EXISTS sync_oplog_pending;",
    "DROP INDEX IF EXISTS outbox_due;",
    "ALTER TABLE account RENAME TO server;",
    "ALTER TABLE folder RENAME TO group_info;",
    "ALTER TABLE group_info RENAME COLUMN account TO server;",
    "ALTER TABLE group_info RENAME COLUMN srv_low TO active_low;",
    "ALTER TABLE group_info RENAME COLUMN srv_high TO active_high;",
    "ALTER TABLE group_info RENAME COLUMN srv_count TO active_count;",
    "ALTER TABLE group_info RENAME COLUMN policy TO params;",
    "ALTER TABLE message RENAME TO article;",
    "ALTER TABLE membership RENAME TO group_article;",
    "ALTER TABLE group_article RENAME COLUMN folder TO grp;",
    "ALTER TABLE group_article RENAME COLUMN num TO artnum;",
    "ALTER TABLE keyword RENAME COLUMN account TO server;",
    "ALTER TABLE membership_kw RENAME TO group_article_kw;",
    "ALTER TABLE group_article_kw RENAME COLUMN folder TO grp;",
    "ALTER TABLE group_article_kw RENAME COLUMN num TO artnum;",
    "ALTER TABLE marks RENAME COLUMN folder TO grp;",
    "ALTER TABLE feed_item RENAME COLUMN folder TO grp;",
    "ALTER TABLE feed_state RENAME COLUMN folder TO grp;",
    "ALTER TABLE sync_oplog RENAME COLUMN folder TO grp;",
    "ALTER TABLE sync_oplog RENAME COLUMN num TO artnum;",
    "ALTER TABLE outbox_job RENAME TO send_queue;",
    "ALTER TABLE send_queue RENAME COLUMN account TO server;",
    "ALTER TABLE send_queue RENAME COLUMN fcc TO gcc;",
    "CREATE INDEX article_mid_h ON article(mid_h);",
    "CREATE INDEX article_parent ON article(parent) ",
    "WHERE parent IS NOT NULL;",
    "CREATE INDEX article_root_date ON article(root, date);",
    "CREATE INDEX article_subjfb ON article(subj_h, date) ",
    "WHERE refs IS NULL AND subj_h IS NOT NULL;",
    "CREATE INDEX group_article_aid ON group_article(aid);",
    "CREATE INDEX sync_oplog_pending ON sync_oplog(grp, state) ",
    "WHERE state IN (0, 1);",
    "CREATE INDEX send_queue_due ON send_queue(state, next_try);",
);

const MIGRATE_V2_TO_V3_SQL: &str = concat!(
    "CREATE TABLE IF NOT EXISTS mark(",
    "grp INTEGER NOT NULL, ",
    "kind INTEGER NOT NULL, ",
    "epoch INTEGER NOT NULL, ",
    "bitmap BLOB NOT NULL, ",
    "version INTEGER NOT NULL, ",
    "PRIMARY KEY (grp, kind)) WITHOUT ROWID, STRICT;",
    "CREATE TABLE IF NOT EXISTS sync_range(",
    "grp INTEGER NOT NULL, ",
    "kind INTEGER NOT NULL, ",
    "epoch INTEGER NOT NULL, ",
    "bitmap BLOB NOT NULL, ",
    "version INTEGER NOT NULL, ",
    "PRIMARY KEY (grp, kind)) WITHOUT ROWID, STRICT;",
    "INSERT INTO mark(grp, kind, epoch, bitmap, version) ",
    "SELECT grp, kind, epoch, bitmap, version FROM marks ",
    "WHERE kind IN (0, 1, 2, 3, 4, 7) OR kind >= 100;",
    "INSERT INTO sync_range(grp, kind, epoch, bitmap, version) ",
    "SELECT grp, kind, epoch, bitmap, version FROM marks ",
    "WHERE kind IN (5, 6);",
    "DROP TABLE marks;",
    "UPDATE group_info SET level = 6 ",
    "WHERE subscribed = 0 AND level <= 5;",
    "ALTER TABLE group_info DROP COLUMN subscribed;",
    "ALTER TABLE group_info ADD COLUMN active_status TEXT;",
    "ALTER TABLE group_info ADD COLUMN first_seen INTEGER;",
    "CREATE TABLE IF NOT EXISTS topic(",
    "id INTEGER PRIMARY KEY, ",
    "name TEXT NOT NULL UNIQUE, ",
    "parent INTEGER REFERENCES topic(id), ",
    "pos INTEGER NOT NULL DEFAULT 0, ",
    "hidden INTEGER NOT NULL DEFAULT 0) STRICT;",
    "CREATE TABLE IF NOT EXISTS group_topic(",
    "grp INTEGER NOT NULL REFERENCES group_info(id) ",
    "ON DELETE CASCADE, ",
    "topic INTEGER NOT NULL REFERENCES topic(id) ",
    "ON DELETE CASCADE, ",
    "pos INTEGER NOT NULL DEFAULT 0, ",
    "PRIMARY KEY (grp, topic)) WITHOUT ROWID, STRICT;",
);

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
/// `meta` keys if absent (in-memory or pathless helper).
///
/// # Errors
///
/// Returns [`StoreError`] on DDL or migration failure.
pub fn init_schema(conn: &mut Connection) -> Result<(), StoreError> {
    init_or_migrate_schema(conn, None)?;
    Ok(())
}

/// Initialize a fresh `meta.sqlite` or run `R0` chained forward
/// migrations up to [`SCHEMA_VERSION`].
///
/// Returns the schema version observed prior to initialization or
/// migration (`0` for a brand-new database).
///
/// # Errors
///
/// Returns [`StoreError`] on DDL, I/O, or unsupported version.
pub fn init_or_migrate_schema(
    conn: &mut Connection,
    db_path: Option<&Path>,
) -> Result<i64, StoreError> {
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

    if !has_meta {
        conn.execute_batch(SCHEMA_DDL)?;
        ensure_meta_defaults(conn)?;
        return Ok(0);
    }

    let existing_ver: Option<i64> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()?;

    let mut version = match existing_ver {
        Some(v) => v,
        None => {
            conn.execute_batch(SCHEMA_DDL)?;
            ensure_meta_defaults(conn)?;
            return Ok(0);
        }
    };
    let initial_version = version;

    if version > SCHEMA_VERSION {
        return Err(StoreError::VerificationFailed(format!(
            concat!(
                "unsupported schema_version {} ",
                "(max supported: {})",
            ),
            version, SCHEMA_VERSION,
        )));
    }
    if version < 1 {
        return Err(StoreError::VerificationFailed(format!(
            "invalid schema_version {version}"
        )));
    }

    if version == 1 {
        migrate_v1_to_v2(conn, db_path)?;
        version = 2;
    }
    if version == 2 {
        migrate_v2_to_v3(conn)?;
        version = 3;
    }

    debug_assert_eq!(version, SCHEMA_VERSION);
    conn.execute_batch(SCHEMA_DDL)?;
    ensure_meta_defaults(conn)?;
    Ok(initial_version)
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

fn anchored_dir_prefix(dir: &Path) -> String {
    let raw = dir.to_string_lossy();
    let trimmed = raw.trim_end_matches('/');
    format!("{trimmed}/")
}

struct PersistentDirMigration {
    prefixes: Vec<(String, String)>,
    renamed: Option<(PathBuf, PathBuf)>,
}

fn prepare_persistent_dir_migration(
    db_path: Option<&Path>,
) -> Result<PersistentDirMigration, StoreError> {
    let mut prefixes = Vec::new();
    let mut renamed = None;

    if let Some(p) = db_path
        && let Some(data_dir) = p.parent()
        && !data_dir.as_os_str().is_empty()
    {
        let old_dir = data_dir.join("archive");
        let new_dir = data_dir.join("persistent");
        prefixes.push((
            anchored_dir_prefix(&old_dir),
            anchored_dir_prefix(&new_dir),
        ));
        if let Ok(canon_data) = fs::canonicalize(data_dir) {
            let canon_old = canon_data.join("archive");
            let canon_new = canon_data.join("persistent");
            let pair = (
                anchored_dir_prefix(&canon_old),
                anchored_dir_prefix(&canon_new),
            );
            if !prefixes.contains(&pair) {
                prefixes.push(pair);
            }
        }

        let old_exists = old_dir.exists();
        let new_exists = new_dir.exists();
        match (old_exists, new_exists) {
            (true, false) => {
                fs::rename(&old_dir, &new_dir)?;
                renamed = Some((old_dir, new_dir));
            }
            (false, true) | (false, false) => {
                // Crash-idempotent half-migrated state (directory
                // already renamed before SQLite COMMIT) or fresh
                // store with no archive directory yet.
            }
            (true, true) => {
                let is_empty = fs::read_dir(&old_dir)?
                    .next()
                    .transpose()?
                    .is_none();
                if is_empty {
                    fs::remove_dir(&old_dir)?;
                } else {
                    return Err(StoreError::VerificationFailed(
                        format!(
                            concat!(
                                "both {} and {} exist and old ",
                                "archive directory is non-empty",
                            ),
                            old_dir.display(),
                            new_dir.display(),
                        ),
                    ));
                }
            }
        }
    }

    // Also rewrite relative paths anchored at `archive/`.
    prefixes.push(("archive/".to_owned(), "persistent/".to_owned()));
    Ok(PersistentDirMigration { prefixes, renamed })
}

fn migrate_v1_to_v2(
    conn: &mut Connection,
    db_path: Option<&Path>,
) -> Result<(), StoreError> {
    let PersistentDirMigration { prefixes, renamed } =
        prepare_persistent_dir_migration(db_path)?;

    let res: Result<(), StoreError> = (|| {
        let tx = conn.transaction_with_behavior(
            TransactionBehavior::Immediate,
        )?;
        tx.execute_batch(MIGRATE_V1_TO_V2_SQL)?;

        let mut update_pack = tx.prepare(concat!(
            "UPDATE pack ",
            "SET path = ?2 || substr(path, length(?1) + 1) ",
            "WHERE pool = 0 AND substr(path, 1, length(?1)) = ?1",
        ))?;
        for (old_prefix, new_prefix) in &prefixes {
            update_pack.execute((old_prefix, new_prefix))?;
        }
        drop(update_pack);

        tx.execute(
            "UPDATE meta SET value = 2 WHERE key = 'schema_version'",
            [],
        )?;

        let fk_violations: i64 = tx.query_row(
            "SELECT COUNT(*) FROM pragma_foreign_key_check",
            [],
            |r| r.get(0),
        )?;
        if fk_violations != 0 {
            return Err(StoreError::VerificationFailed(format!(
                concat!(
                    "v1->v2 migration detected {} ",
                    "foreign key violations",
                ),
                fk_violations,
            )));
        }
        tx.commit()?;
        Ok(())
    })();

    if let Err(err) = res {
        if let Some((old_dir, new_dir)) = renamed {
            let _ = fs::rename(&new_dir, &old_dir);
        }
        return Err(err);
    }
    Ok(())
}

fn migrate_v2_to_v3(conn: &mut Connection) -> Result<(), StoreError> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(MIGRATE_V2_TO_V3_SQL)?;
    tx.execute(
        "UPDATE meta SET value = 3 WHERE key = 'schema_version'",
        [],
    )?;
    let fk_violations: i64 = tx.query_row(
        "SELECT COUNT(*) FROM pragma_foreign_key_check",
        [],
        |r| r.get(0),
    )?;
    if fk_violations != 0 {
        return Err(StoreError::VerificationFailed(format!(
            concat!(
                "v2->v3 migration detected {} ",
                "foreign key violations",
            ),
            fk_violations,
        )));
    }
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    const V1_SCHEMA_DDL: &str = concat!(
        "CREATE TABLE meta(key TEXT PRIMARY KEY, value ANY) ",
        "WITHOUT ROWID, STRICT;",
        "CREATE TABLE account(id INTEGER PRIMARY KEY, ",
        "kind TEXT NOT NULL CHECK ",
        "(kind IN ('nntp','imap','rss','smtp','local')), ",
        "name TEXT NOT NULL UNIQUE, config TEXT NOT NULL, ",
        "caps TEXT, state INTEGER NOT NULL DEFAULT 0) STRICT;",
        "CREATE TABLE folder(id INTEGER PRIMARY KEY, ",
        "account INTEGER NOT NULL REFERENCES account(id), ",
        "name TEXT NOT NULL, kind INTEGER NOT NULL, ",
        "epoch INTEGER NOT NULL DEFAULT 0, srv_low INTEGER, ",
        "srv_high INTEGER, srv_count INTEGER, ov_low INTEGER, ",
        "ov_high INTEGER NOT NULL DEFAULT 0, ",
        "highest_modseq INTEGER, ",
        "next_num INTEGER NOT NULL DEFAULT 1, policy TEXT, ",
        "level INTEGER NOT NULL DEFAULT 3, ",
        "subscribed INTEGER NOT NULL DEFAULT 1, ",
        "unread INTEGER NOT NULL DEFAULT 0, ",
        "UNIQUE (account, name)) STRICT;",
        "CREATE TABLE message(id INTEGER PRIMARY KEY, ",
        "mid_h INTEGER NOT NULL, state INTEGER NOT NULL, ",
        "xflags INTEGER NOT NULL DEFAULT 0, ",
        "thread_flags INTEGER NOT NULL DEFAULT 0, date INTEGER, ",
        "arrived INTEGER, parent INTEGER, root INTEGER, ",
        "bytes INTEGER, lines INTEGER, mime_class INTEGER, ",
        "loc INTEGER, body_h BLOB, subj_h INTEGER, ",
        "mid TEXT NOT NULL, subject TEXT, author TEXT, refs BLOB) ",
        "STRICT;",
        "CREATE INDEX message_mid_h ON message(mid_h);",
        "CREATE INDEX message_parent ON message(parent) ",
        "WHERE parent IS NOT NULL;",
        "CREATE INDEX message_root_date ON message(root, date);",
        "CREATE INDEX message_subjfb ON message(subj_h, date) ",
        "WHERE refs IS NULL AND subj_h IS NOT NULL;",
        "CREATE TABLE membership(folder INTEGER NOT NULL, ",
        "epoch INTEGER NOT NULL DEFAULT 0, num INTEGER NOT NULL, ",
        "aid INTEGER NOT NULL, sflags INTEGER NOT NULL DEFAULT 0, ",
        "modseq INTEGER, PRIMARY KEY (folder, epoch, num)) ",
        "WITHOUT ROWID, STRICT;",
        "CREATE INDEX membership_aid ON membership(aid);",
        "CREATE TABLE keyword(id INTEGER PRIMARY KEY, ",
        "account INTEGER NOT NULL, name TEXT NOT NULL, ",
        "UNIQUE (account, name)) STRICT;",
        "CREATE TABLE membership_kw(folder INTEGER NOT NULL, ",
        "epoch INTEGER NOT NULL DEFAULT 0, num INTEGER NOT NULL, ",
        "kw INTEGER NOT NULL, ",
        "PRIMARY KEY (folder, epoch, num, kw)) ",
        "WITHOUT ROWID, STRICT;",
        "CREATE TABLE marks(folder INTEGER NOT NULL, ",
        "kind INTEGER NOT NULL, epoch INTEGER NOT NULL, ",
        "bitmap BLOB NOT NULL, version INTEGER NOT NULL, ",
        "PRIMARY KEY (folder, kind)) WITHOUT ROWID, STRICT;",
        "CREATE TABLE global_marks(kind INTEGER PRIMARY KEY, ",
        "bitmap BLOB NOT NULL, built_seq INTEGER NOT NULL) STRICT;",
        "CREATE TABLE global_marks_journal(seq INTEGER PRIMARY KEY, ",
        "kind INTEGER NOT NULL, op INTEGER NOT NULL, ",
        "aids BLOB NOT NULL) STRICT;",
        "CREATE TABLE zdict(id INTEGER PRIMARY KEY, ",
        "scope TEXT NOT NULL, sha256 BLOB NOT NULL UNIQUE, ",
        "path TEXT NOT NULL, samples INTEGER NOT NULL, ",
        "created INTEGER NOT NULL) STRICT;",
        "CREATE TABLE pack(id INTEGER PRIMARY KEY, ",
        "pool INTEGER NOT NULL, generation INTEGER NOT NULL, ",
        "path TEXT NOT NULL UNIQUE, ",
        "dict INTEGER NOT NULL REFERENCES zdict(id), ",
        "level INTEGER NOT NULL, state INTEGER NOT NULL, ",
        "frames INTEGER NOT NULL DEFAULT 0, ",
        "bytes INTEGER NOT NULL DEFAULT 0, ",
        "live_frames INTEGER NOT NULL DEFAULT 0, ",
        "live_bytes INTEGER NOT NULL DEFAULT 0, ",
        "created INTEGER NOT NULL, sealed INTEGER) STRICT;",
        "CREATE INDEX pack_pool_state ",
        "ON pack(pool, state, generation);",
        "CREATE TABLE article_rev(aid INTEGER NOT NULL, ",
        "rev INTEGER NOT NULL, loc INTEGER NOT NULL, ",
        "body_h BLOB NOT NULL, seen INTEGER NOT NULL, ",
        "PRIMARY KEY (aid, rev)) WITHOUT ROWID, STRICT;",
        "CREATE TABLE feed_item(folder INTEGER NOT NULL, ",
        "guid_h INTEGER NOT NULL, guid TEXT NOT NULL, ",
        "aid INTEGER NOT NULL, content_h BLOB, updated INTEGER, ",
        "PRIMARY KEY (folder, guid_h, guid)) WITHOUT ROWID, STRICT;",
        "CREATE TABLE feed_state(folder INTEGER PRIMARY KEY, ",
        "etag TEXT, last_modified TEXT, last_fetch INTEGER, ",
        "next_fetch INTEGER, http_status INTEGER, error TEXT) ",
        "STRICT;",
        "CREATE TABLE sync_oplog(seq INTEGER PRIMARY KEY, ",
        "folder INTEGER NOT NULL, epoch INTEGER NOT NULL, ",
        "num INTEGER NOT NULL, op INTEGER NOT NULL, arg TEXT, ",
        "base_modseq INTEGER, state INTEGER NOT NULL DEFAULT 0, ",
        "tries INTEGER NOT NULL DEFAULT 0, ",
        "created INTEGER NOT NULL, error TEXT) STRICT;",
        "CREATE INDEX sync_oplog_pending ",
        "ON sync_oplog(folder, state) WHERE state IN (0, 1);",
        "CREATE TABLE draft(id INTEGER PRIMARY KEY, ",
        "reply_to INTEGER, headers TEXT NOT NULL, ",
        "body_loc INTEGER, attachments TEXT, ",
        "updated INTEGER NOT NULL) STRICT;",
        "CREATE TABLE outbox_job(id INTEGER PRIMARY KEY, ",
        "kind INTEGER NOT NULL, ",
        "account INTEGER NOT NULL REFERENCES account(id), ",
        "mid TEXT NOT NULL UNIQUE, loc INTEGER NOT NULL, ",
        "envelope TEXT NOT NULL, state INTEGER NOT NULL, ",
        "attempts INTEGER NOT NULL DEFAULT 0, next_try INTEGER, ",
        "last_error TEXT, reply TEXT, fcc TEXT, ",
        "created INTEGER NOT NULL, updated INTEGER NOT NULL) STRICT;",
        "CREATE INDEX outbox_due ON outbox_job(state, next_try);",
        "CREATE TABLE crypto_status(aid INTEGER NOT NULL, ",
        "part INTEGER NOT NULL, kind INTEGER NOT NULL, ",
        "status INTEGER NOT NULL, signer TEXT, fpr TEXT, ",
        "checked INTEGER NOT NULL, trust_gen INTEGER, ",
        "PRIMARY KEY (aid, part)) WITHOUT ROWID, STRICT;",
        "CREATE TABLE index_queue(seq INTEGER PRIMARY KEY, ",
        "aid INTEGER NOT NULL, op INTEGER NOT NULL) STRICT;",
    );

    fn temp_dir(tag: &str) -> Result<PathBuf, StoreError> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "nnus-schema-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn all_20_tables_are_created_strict_and_meta_preserves_text()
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

        // Writing TEXT into INTEGER column must fail under STRICT.
        conn.execute(
            concat!(
                "INSERT INTO server(id, kind, name, config) ",
                "VALUES (1, 'nntp', 'local', '{}')",
            ),
            [],
        )?;
        let bad = conn.execute(
            concat!(
                "INSERT INTO group_info(server, name, kind, level) ",
                "VALUES (1, 'g.test', 0, 'not-an-int')",
            ),
            [],
        );
        assert!(bad.is_err());
        Ok(())
    }

    #[test]
    fn migrate_v1_to_v2_anchors_pack_prefix_and_is_crash_idempotent()
    -> Result<(), StoreError> {
        // Parent path deliberately contains `/archive/` so a naive
        // global `replace()` would corrupt ancestor segments.
        let base = temp_dir("v1-to-v2")?;
        let data_dir = base.join("archive").join("nnus");
        let old_archive = data_dir.join("archive");
        let new_persistent = data_dir.join("persistent");
        fs::create_dir_all(old_archive.join("2026"))?;
        let pack_file =
            old_archive.join("2026").join("pk-000001.nnpk");
        fs::write(&pack_file, b"sentinel")?;

        let db_path = data_dir.join("meta.sqlite");
        let mut conn = Connection::open(&db_path)?;
        apply_pragmas(&conn, false)?;
        conn.execute_batch(V1_SCHEMA_DDL)?;
        conn.execute(
            concat!(
                "INSERT INTO meta(key, value) ",
                "VALUES ('schema_version', 1)",
            ),
            [],
        )?;
        conn.execute(
            concat!(
                "INSERT INTO account(id, kind, name, config) ",
                "VALUES (1, 'nntp', 'local', '{}')",
            ),
            [],
        )?;
        conn.execute(
            concat!(
                "INSERT INTO folder(id, account, name, kind, level, ",
                "subscribed) VALUES ",
                "(1, 1, 'g.sub', 0, 3, 1), ",
                "(2, 1, 'g.unsub', 0, 3, 0)",
            ),
            [],
        )?;
        conn.execute(
            concat!(
                "INSERT INTO zdict(id, scope, sha256, path, ",
                "samples, created) ",
                "VALUES (1, 's', X'01', '/d', 0, 1)",
            ),
            [],
        )?;
        let abs_old = pack_file.to_string_lossy().into_owned();
        conn.execute(
            concat!(
                "INSERT INTO pack(id, pool, generation, path, dict, ",
                "level, state, created) VALUES ",
                "(1, 0, 0, ?1, 1, 3, 1, 1), ",
                "(2, 0, 0, 'archive/2026/pk-000002.nnpk', ",
                "1, 3, 1, 1), ",
                "(3, 1, 1, '/tmp/archive/cache/pk-000003.nnpk', ",
                "1, 3, 1, 1)",
            ),
            [&abs_old],
        )?;

        // Insert representative user marks (incl. Replied = 7 and
        // archived epoch mark = 100) plus sync ranges (5, 6) into
        // v1 `marks` to verify v1 -> v2 -> v3 split fidelity.
        let mut bm_replied = roaring::RoaringBitmap::new();
        bm_replied.insert(42);
        let mut bm_arch = roaring::RoaringBitmap::new();
        bm_arch.insert(7);
        let mut bm_ov = roaring::RoaringBitmap::new();
        bm_ov.insert_range(1..=100);
        let mut bm_gone = roaring::RoaringBitmap::new();
        bm_gone.insert_range(1..=5);
        conn.execute(
            concat!(
                "INSERT INTO marks(folder, kind, epoch, bitmap, ",
                "version) VALUES ",
                "(1, 7, 0, ?1, 3), ",
                "(1, 100, 0, ?2, 1), ",
                "(1, 5, 0, ?3, 2), ",
                "(1, 6, 0, ?4, 1)",
            ),
            (
                crate::marks::serialize_bitmap(&bm_replied)?,
                crate::marks::serialize_bitmap(&bm_arch)?,
                crate::marks::serialize_bitmap(&bm_ov)?,
                crate::marks::serialize_bitmap(&bm_gone)?,
            ),
        )?;

        // Simulate crash AFTER fs::rename(archive -> persistent)
        // succeeded but BEFORE SQLite COMMIT: archive/ is already
        // gone and persistent/ already exists while schema is v1.
        fs::rename(&old_archive, &new_persistent)?;
        assert!(!old_archive.exists());
        assert!(new_persistent.exists());

        let prev = init_or_migrate_schema(&mut conn, Some(&db_path))?;
        assert_eq!(prev, 1);

        let ver: i64 = conn.query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(ver, SCHEMA_VERSION);

        // Verify v1 `marks` split cleanly into `mark` + `sync_range`.
        let replied_blob: Vec<u8> = conn.query_row(
            "SELECT bitmap FROM mark WHERE grp = 1 AND kind = 7",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(
            crate::marks::deserialize_bitmap(&replied_blob)?,
            bm_replied
        );
        let arch_blob: Vec<u8> = conn.query_row(
            "SELECT bitmap FROM mark WHERE grp = 1 AND kind = 100",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(
            crate::marks::deserialize_bitmap(&arch_blob)?,
            bm_arch
        );
        let ov_blob: Vec<u8> = conn.query_row(
            concat!(
                "SELECT bitmap FROM sync_range ",
                "WHERE grp = 1 AND kind = 5",
            ),
            [],
            |r| r.get(0),
        )?;
        assert_eq!(
            crate::marks::deserialize_bitmap(&ov_blob)?,
            bm_ov
        );
        let gone_blob: Vec<u8> = conn.query_row(
            concat!(
                "SELECT bitmap FROM sync_range ",
                "WHERE grp = 1 AND kind = 6",
            ),
            [],
            |r| r.get(0),
        )?;
        assert_eq!(
            crate::marks::deserialize_bitmap(&gone_blob)?,
            bm_gone
        );
        let old_marks_exists: i64 = conn.query_row(
            concat!(
                "SELECT COUNT(*) FROM sqlite_master ",
                "WHERE type = 'table' AND name = 'marks'",
            ),
            [],
            |r| r.get(0),
        )?;
        assert_eq!(old_marks_exists, 0);

        // Verify `subscribed` column dropped and subscribed=0 mapped
        // to level 6 (unsubscribed).
        let has_subscribed: i64 = conn.query_row(
            concat!(
                "SELECT COUNT(*) FROM ",
                "pragma_table_info('group_info') ",
                "WHERE name = 'subscribed'",
            ),
            [],
            |r| r.get(0),
        )?;
        assert_eq!(has_subscribed, 0);
        let lv1: i64 = conn.query_row(
            "SELECT level FROM group_info WHERE id = 1",
            [],
            |r| r.get(0),
        )?;
        let lv2: i64 = conn.query_row(
            "SELECT level FROM group_info WHERE id = 2",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(lv1, 3);
        assert_eq!(lv2, 6);

        let has_active_cols: i64 = conn.query_row(
            concat!(
                "SELECT COUNT(*) FROM ",
                "pragma_table_info('group_info') ",
                "WHERE name IN ('active_status', 'first_seen')",
            ),
            [],
            |r| r.get(0),
        )?;
        assert_eq!(has_active_cols, 2);

        let p1: String = conn.query_row(
            "SELECT path FROM pack WHERE id = 1",
            [],
            |r| r.get(0),
        )?;
        let expected_p1 = new_persistent
            .join("2026")
            .join("pk-000001.nnpk")
            .to_string_lossy()
            .into_owned();
        assert_eq!(p1, expected_p1);
        assert!(
            p1.contains("/archive/nnus/persistent/"),
            "ancestor /archive/ segment must be preserved: {p1}"
        );

        let p2: String = conn.query_row(
            "SELECT path FROM pack WHERE id = 2",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(p2, "persistent/2026/pk-000002.nnpk");

        let p3: String = conn.query_row(
            "SELECT path FROM pack WHERE id = 3",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(p3, "/tmp/archive/cache/pk-000003.nnpk");

        // Re-running init_or_migrate_schema on v3 is a no-op.
        let prev2 =
            init_or_migrate_schema(&mut conn, Some(&db_path))?;
        assert_eq!(prev2, SCHEMA_VERSION);

        drop(conn);
        let _ = fs::remove_dir_all(&base);
        Ok(())
    }
}
