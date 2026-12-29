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

//! Cross-pool article persistence migration (`Pool::Cache` <->
//! `Pool::Persistent`).

use std::collections::HashMap;
use std::path::Path;

use nnus_core::{Aid, PackId, now_unix_secs};
use nnus_pack::{
    CACHE_TARGET_BYTES, CompactInputRecord, DEFAULT_ZSTD_LEVEL,
    PERSISTENT_TARGET_BYTES, PackDict, PackReader, Pool, RecordKind,
    copy_live_records,
};
use nnus_store::{
    ArticleLocMigration, ArticleLocRow, ArticleState, ExpireBodyItem,
    PACK_STATE_OPEN, PACK_STATE_SEALED, PackMetaUpdate, StoreReader,
    StoreWriter, TargetPackUpdate,
};
use xxhash_rust::xxh3::xxh3_128;

use crate::SyncError;
use crate::body::BodyResolver;
use crate::nntp::classify_extra;

use super::target::{
    TargetPackOpenSpec, load_pack_dict, lock_pack_pool_write,
    open_cached_reader, open_or_create_target_pack,
};
use super::{PersistMigrationReport, commit_loc_migrations_chunked};

/// Migrate locally fetched articles between `Pool::Cache` and
/// `Pool::Persistent` with pack-sync-before-SQLite-commit ordering.
///
/// When `to_persistent` is `true`, `Overview` (`loc IS NULL`) rows
/// are collected into `report.needs_fetch` so the caller may download
/// them online and pass them to
/// [`store_downloaded_persistent_articles`].
///
/// # Errors
///
/// Returns [`SyncError`] on pack I/O or SQLite failure.
pub fn migrate_articles_pool(
    store_writer: &StoreWriter,
    reader: &StoreReader,
    aids: &[Aid],
    to_persistent: bool,
    persistent_dir: &Path,
    cache_dir: &Path,
) -> Result<PersistMigrationReport, SyncError> {
    let mut report = PersistMigrationReport::default();
    if aids.is_empty() {
        return Ok(report);
    }

    let rows = reader.article_locs(aids)?;
    let mut to_move: Vec<ArticleLocRow> = Vec::new();
    let mut maildir_to_persist: Vec<ArticleLocRow> = Vec::new();
    let mut maildir_to_release: Vec<ArticleLocRow> = Vec::new();
    for row in rows {
        if to_persistent {
            if row.state == ArticleState::Persistent.as_i64() {
                report.already += 1;
            } else if row.state == ArticleState::Fetched.as_i64()
                && row.loc.is_some()
            {
                to_move.push(row);
            } else if row.state == ArticleState::Fetched.as_i64()
                && row.loc.is_none()
                && reader.has_live_maildir_entry(row.aid)?
            {
                maildir_to_persist.push(row);
            } else if row.state == ArticleState::Overview.as_i64() {
                report.needs_fetch.push(row);
            } else {
                report.skipped += 1;
            }
        } else if row.state == ArticleState::Persistent.as_i64()
            && row.loc.is_some()
        {
            if reader.has_live_maildir_entry(row.aid)? {
                maildir_to_release.push(row);
            } else {
                to_move.push(row);
            }
        } else {
            report.already += 1;
        }
    }

    if !maildir_to_persist.is_empty() {
        persist_maildir_copies(
            store_writer,
            reader,
            &maildir_to_persist,
            persistent_dir,
            &mut report,
        )?;
    }

    if !maildir_to_release.is_empty() {
        release_maildir_persistent_copies(
            store_writer,
            reader,
            &maildir_to_release,
            &mut report,
        )?;
    }

    if to_move.is_empty() {
        return Ok(report);
    }

    // Match the source dictionary of the first record when available
    // so cross-pool copy executes zero-decompress raw pass-through.
    let mut target_dict: Option<PackDict> = None;
    let mut target_dict_id = 0u32;
    if let Some(first_loc) = to_move.first().and_then(|r| r.loc)
        && let Some(ploc) =
            reader.pack_location(first_loc.pack_id())?
        && let Some(d) = load_pack_dict(
            ploc.dict_id,
            &ploc.dict_scope,
            ploc.dict_path.as_deref(),
        )?
    {
        target_dict_id = ploc.dict_id;
        target_dict = Some(d);
    }

    let now_secs = now_unix_secs();
    let (dst_pool, dst_dir, dst_gen, dst_state, target_limit) =
        if to_persistent {
            (
                Pool::Persistent,
                persistent_dir,
                0i64,
                ArticleState::Persistent,
                PERSISTENT_TARGET_BYTES,
            )
        } else {
            (
                Pool::Cache,
                cache_dir,
                1i64,
                ArticleState::Fetched,
                CACHE_TARGET_BYTES,
            )
        };

    let _pack_guard = lock_pack_pool_write(dst_pool);
    let mut target = open_or_create_target_pack(
        store_writer,
        reader,
        &TargetPackOpenSpec {
            pool: dst_pool,
            pool_dir: dst_dir,
            generation: dst_gen,
            dict: target_dict.as_ref(),
            dict_id: target_dict_id,
            level: DEFAULT_ZSTD_LEVEL,
            allow_reuse_open: true,
            now_secs,
        },
    )?;

    let mut readers: HashMap<PackId, PackReader> = HashMap::new();
    let mut migrations: Vec<ArticleLocMigration> =
        Vec::with_capacity(to_move.len());
    let mut added_live_bytes = 0i64;

    for row in to_move {
        let Some(old_loc) = row.loc else {
            report.skipped += 1;
            continue;
        };
        let Some(src_reader) = open_cached_reader(
            &mut readers,
            reader,
            old_loc.pack_id(),
        )?
        else {
            report.skipped += 1;
            continue;
        };
        let copy_rep = copy_live_records(
            src_reader,
            &mut target.writer,
            &[CompactInputRecord {
                aid: row.aid,
                old_loc,
            }],
            false,
        )?;
        if let Some(moved) = copy_rep.records.first() {
            let new_comp = i64::from(moved.receipt.comp_len);
            added_live_bytes += new_comp;
            report.moved_bytes =
                report.moved_bytes.saturating_add(new_comp as u64);
            if let Ok(a32) = u32::try_from(row.aid.get()) {
                report.migrated_aids.push(a32);
            }
            migrations.push(ArticleLocMigration {
                aid: row.aid,
                old_loc: Some(old_loc),
                old_comp_bytes: i64::from(moved.old_comp_bytes),
                new_loc: moved.receipt.loc,
                new_state: dst_state,
                new_body_h: None,
                new_bytes: None,
                new_mime_class: None,
                new_extra: None,
                clear_forgotten: false,
                index_op: None,
            });
        }
    }

    if migrations.is_empty() {
        return Ok(report);
    }

    // Flush and fdatasync target packfile before SQLite commit.
    let should_seal = target.writer.current_offset() >= target_limit;
    let (final_bytes, final_state, final_sealed) = if should_seal {
        let seal_rep = target.writer.seal()?;
        (seal_rep.file_size as i64, PACK_STATE_SEALED, Some(now_secs))
    } else {
        target.writer.sync()?;
        (target.writer.current_offset() as i64, PACK_STATE_OPEN, None)
    };

    let added_frames = migrations.len() as i64;
    let pack_update = if target.is_new {
        TargetPackUpdate::Upsert(PackMetaUpdate {
            pack_id: target.pack_id,
            pool: dst_pool as i64,
            generation: target.generation,
            path: target.path.display().to_string(),
            dict_id: i64::from(target.dict_id),
            level: i64::from(target.level),
            state: final_state,
            frames: added_frames,
            bytes: final_bytes,
            live_frames: added_frames,
            live_bytes: added_live_bytes,
            sealed: final_sealed,
        })
    } else {
        TargetPackUpdate::AppendDelta {
            pack_id: target.pack_id,
            added_frames,
            added_live_bytes,
            total_bytes: final_bytes,
            state: final_state,
            sealed: final_sealed,
        }
    };

    // Atomic micro-batched SQLite commits and global_marks updates.
    report.migrated += commit_loc_migrations_chunked(
        store_writer,
        migrations,
        pack_update,
    )?;
    Ok(report)
}

fn persist_maildir_copies(
    store_writer: &StoreWriter,
    reader: &StoreReader,
    rows: &[ArticleLocRow],
    persistent_dir: &Path,
    report: &mut PersistMigrationReport,
) -> Result<(), SyncError> {
    let mut resolver =
        BodyResolver::with_writer(store_writer.clone());
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let hint = row.bytes.and_then(|b| u64::try_from(b).ok());
        match resolver
            .read_raw_with_loc(reader, row.aid, None, hint)?
        {
            Some(raw) => items.push((row.aid, raw)),
            None => report.skipped += 1,
        }
    }
    if items.is_empty() {
        return Ok(());
    }
    let (migrated, moved_bytes) =
        store_downloaded_persistent_articles(
            store_writer,
            reader,
            &items,
            persistent_dir,
        )?;
    report.migrated += migrated;
    report.moved_bytes =
        report.moved_bytes.saturating_add(moved_bytes);
    for (aid, _) in &items {
        if let Ok(a32) = u32::try_from(aid.get()) {
            report.migrated_aids.push(a32);
        }
    }
    Ok(())
}

fn release_maildir_persistent_copies(
    store_writer: &StoreWriter,
    reader: &StoreReader,
    rows: &[ArticleLocRow],
    report: &mut PersistMigrationReport,
) -> Result<(), SyncError> {
    let mut readers: HashMap<PackId, PackReader> = HashMap::new();
    let mut items = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(old_loc) = row.loc else {
            continue;
        };
        let comp_bytes = open_cached_reader(
            &mut readers,
            reader,
            old_loc.pack_id(),
        )?
        .and_then(|pr| pr.read_record_header_loc(old_loc).ok())
        .map_or(0, |h| i64::from(h.comp_len));
        items.push(ExpireBodyItem {
            aid: row.aid,
            old_loc,
            comp_bytes,
        });
    }
    drop(readers);
    if items.is_empty() {
        return Ok(());
    }
    let released =
        store_writer.release_persistent_to_maildir(items.clone())?;
    report.migrated += released;
    for item in &items {
        if let Ok(a32) = u32::try_from(item.aid.get()) {
            report.migrated_aids.push(a32);
        }
    }
    Ok(())
}

/// Write freshly downloaded raw RFC 5322 bodies into
/// `Pool::Persistent` and commit `ArticleState::Persistent`.
///
/// # Errors
///
/// Returns [`SyncError`] on pack or SQLite write failure.
pub fn store_downloaded_persistent_articles(
    store_writer: &StoreWriter,
    reader: &StoreReader,
    items: &[(Aid, Vec<u8>)],
    persistent_dir: &Path,
) -> Result<(usize, u64), SyncError> {
    if items.is_empty() {
        return Ok((0, 0));
    }
    let now_secs = now_unix_secs();
    let _pack_guard = lock_pack_pool_write(Pool::Persistent);
    let mut target = open_or_create_target_pack(
        store_writer,
        reader,
        &TargetPackOpenSpec {
            pool: Pool::Persistent,
            pool_dir: persistent_dir,
            generation: 0,
            dict: None,
            dict_id: 0,
            level: DEFAULT_ZSTD_LEVEL,
            allow_reuse_open: true,
            now_secs,
        },
    )?;

    let mut migrations = Vec::with_capacity(items.len());
    let mut added_live_bytes = 0i64;
    for (aid, raw) in items {
        let rec = target.writer.append(
            *aid,
            RecordKind::ArticleRaw,
            raw,
        )?;
        let (mime_class, extra) = classify_extra(raw);
        let body_h = xxh3_128(raw).to_le_bytes();
        added_live_bytes += i64::from(rec.comp_len);
        migrations.push(ArticleLocMigration {
            aid: *aid,
            old_loc: None,
            old_comp_bytes: 0,
            new_loc: rec.loc,
            new_state: ArticleState::Persistent,
            new_body_h: Some(body_h),
            new_bytes: Some(raw.len() as i64),
            new_mime_class: mime_class,
            new_extra: extra,
            clear_forgotten: true,
            index_op: Some(2),
        });
    }

    let should_seal =
        target.writer.current_offset() >= PERSISTENT_TARGET_BYTES;
    let (final_bytes, final_state, final_sealed) = if should_seal {
        let seal_rep = target.writer.seal()?;
        (seal_rep.file_size as i64, PACK_STATE_SEALED, Some(now_secs))
    } else {
        target.writer.sync()?;
        (target.writer.current_offset() as i64, PACK_STATE_OPEN, None)
    };

    let added_frames = migrations.len() as i64;
    let pack_update = if target.is_new {
        TargetPackUpdate::Upsert(PackMetaUpdate {
            pack_id: target.pack_id,
            pool: Pool::Persistent as i64,
            generation: 0,
            path: target.path.display().to_string(),
            dict_id: 0,
            level: i64::from(DEFAULT_ZSTD_LEVEL),
            state: final_state,
            frames: added_frames,
            bytes: final_bytes,
            live_frames: added_frames,
            live_bytes: added_live_bytes,
            sealed: final_sealed,
        })
    } else {
        TargetPackUpdate::AppendDelta {
            pack_id: target.pack_id,
            added_frames,
            added_live_bytes,
            total_bytes: final_bytes,
            state: final_state,
            sealed: final_sealed,
        }
    };

    let migrated =
        store_writer.migrate_article_locs(migrations, pack_update)?;
    Ok((migrated, added_live_bytes as u64))
}
