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

//! Dual-pool `.nnpk` packfile compaction.

use std::fs;

use nnus_core::now_unix_secs;
use nnus_pack::{
    CACHE_COMPACT_SURVIVAL_RATIO, CompactInputRecord,
    DEFAULT_ZSTD_LEVEL, PERSISTENT_COMPACT_SURVIVAL_RATIO,
    PERSISTENT_COMPACT_ZSTD_LEVEL, PackReader, Pool,
    copy_live_records,
};
use nnus_store::{
    ArticleLocMigration, ArticleState, PACK_STATE_OPEN,
    PACK_STATE_SEALED, PackMetaUpdate, StoreReader, StoreWriter,
    TargetPackUpdate,
};

use crate::SyncError;

use super::target::{
    TargetPackOpenSpec, load_pack_dict, lock_pack_pool_write,
    open_or_create_target_pack, seal_open_pack_if_dirty,
};
use super::{
    CompactConfig, CompactReport, commit_loc_migrations_chunked,
    is_cancelled,
};

/// Compact sealed `.nnpk` packfiles in `cfg.pool`.
///
/// - For `Pool::Cache`: unlinks empty packs (`live_frames == 0`) and
///   raw-copies surviving frames when `ρ = live_bytes / bytes < 0.25`
///   (write amplification `<= 1.33 <= 1.4`), upgrading cold-start
///   non-dictionary frames if a dictionary is present.
/// - For `Pool::Persistent`: unlinks empty packs and recompresses
///   surviving frames at Zstd level 19 (or `cfg.level`) when
///   `ρ < 0.50` or `cfg.force` is set.
///
/// Strict crash order: write destination pack -> `fdatasync` ->
/// SQLite `COMMIT` (`loc` rewrite + `pack.state = DEAD`) -> `unlink`.
///
/// # Errors
///
/// Returns [`SyncError`] on pack I/O or SQLite failure.
pub fn compact_pool(
    store_writer: &StoreWriter,
    reader: &StoreReader,
    cfg: &CompactConfig,
) -> Result<CompactReport, SyncError> {
    let now_secs = cfg.now_secs.unwrap_or_else(now_unix_secs);
    let mut report = CompactReport::default();

    // When `force` is requested (explicit `nnusctl compact`), seal
    // open packs that already accumulated garbage frames first.
    if cfg.force {
        let _pack_guard = lock_pack_pool_write(cfg.pool);
        let open_packs = reader.list_packs(
            Some(cfg.pool as i64),
            Some(PACK_STATE_OPEN),
        )?;
        for pack in open_packs {
            if pack.live_frames < pack.frames {
                let _ = seal_open_pack_if_dirty(
                    store_writer,
                    &pack,
                    now_secs,
                )?;
            }
        }
    }

    let sealed_packs = reader
        .list_packs(Some(cfg.pool as i64), Some(PACK_STATE_SEALED))?;
    let threshold = match cfg.pool {
        Pool::Cache => CACHE_COMPACT_SURVIVAL_RATIO,
        Pool::Persistent => PERSISTENT_COMPACT_SURVIVAL_RATIO,
    };
    let force_recompress = cfg.pool == Pool::Persistent;
    let dst_level = cfg.level.unwrap_or(match cfg.pool {
        Pool::Cache => DEFAULT_ZSTD_LEVEL,
        Pool::Persistent => PERSISTENT_COMPACT_ZSTD_LEVEL,
    });
    let max_gen =
        sealed_packs.iter().map(|p| p.generation).max().unwrap_or(1);

    for pack in sealed_packs {
        if is_cancelled(cfg.cancel.as_ref()) {
            break;
        }
        let live_rows = reader.pack_live_articles(pack.id)?;
        let old_file_bytes = fs::metadata(&pack.path)
            .map(|m| m.len())
            .unwrap_or_else(|_| pack.bytes.max(0) as u64);

        if live_rows.is_empty() {
            store_writer.mark_pack_dead(pack.id)?;
            if pack.path.exists() {
                let _ = fs::remove_file(&pack.path);
            }
            report.packs_deleted += 1;
            report.bytes_reclaimed =
                report.bytes_reclaimed.saturating_add(old_file_bytes);
            continue;
        }

        // Subtract fixed file header (64 B), footer trailer (32 B),
        // and per-record header+footer entries (56 B/frame) so small
        // packs compute an accurate payload survival ratio `ρ`.
        let overhead =
            96i64.saturating_add(pack.frames.saturating_mul(56));
        let payload_denom = pack
            .bytes
            .saturating_sub(overhead)
            .max(pack.live_bytes)
            .max(1);
        let survival =
            (pack.live_bytes.max(0) as f64) / (payload_denom as f64);
        if !cfg.force && survival >= threshold {
            continue;
        }
        if !pack.path.exists() {
            continue;
        }

        let src_dict = load_pack_dict(
            pack.dict_id,
            &pack.dict_scope,
            pack.dict_path.as_deref(),
        )?;
        let src_reader =
            PackReader::open(&pack.path, src_dict.as_ref())?;

        let dst_gen = match cfg.pool {
            Pool::Persistent => 0,
            Pool::Cache => max_gen.saturating_add(1),
        };
        let mut target = open_or_create_target_pack(
            store_writer,
            reader,
            &TargetPackOpenSpec {
                pool: cfg.pool,
                pool_dir: &cfg.pool_dir,
                generation: dst_gen,
                dict: src_dict.as_ref(),
                dict_id: pack.dict_id,
                level: dst_level,
                allow_reuse_open: false,
                now_secs,
            },
        )?;

        let inputs: Vec<CompactInputRecord> = live_rows
            .iter()
            .map(|&(aid, old_loc)| CompactInputRecord {
                aid,
                old_loc,
            })
            .collect();
        let copy_rep = copy_live_records(
            &src_reader,
            &mut target.writer,
            &inputs,
            force_recompress,
        )?;

        let dst_state = match cfg.pool {
            Pool::Persistent => ArticleState::Persistent,
            Pool::Cache => ArticleState::Fetched,
        };
        let mut migrations =
            Vec::with_capacity(copy_rep.records.len());
        let mut added_live_bytes = 0i64;
        for rec in &copy_rep.records {
            added_live_bytes += i64::from(rec.receipt.comp_len);
            migrations.push(ArticleLocMigration {
                aid: rec.aid,
                old_loc: Some(rec.old_loc),
                old_comp_bytes: i64::from(rec.old_comp_bytes),
                new_loc: rec.receipt.loc,
                new_state: dst_state,
                new_body_h: None,
                new_bytes: None,
                new_mime_class: None,
                new_extra: None,
                clear_forgotten: false,
                index_op: None,
            });
        }

        if is_cancelled(cfg.cancel.as_ref()) {
            drop(target.writer);
            let _ = fs::remove_file(&target.path);
            break;
        }

        // Seal compacted pack (footer + header fdatasync).
        let seal_rep = target.writer.seal()?;
        let pack_update = TargetPackUpdate::Upsert(PackMetaUpdate {
            pack_id: target.pack_id,
            pool: cfg.pool as i64,
            generation: target.generation,
            path: target.path.display().to_string(),
            dict_id: i64::from(target.dict_id),
            level: i64::from(dst_level),
            state: PACK_STATE_SEALED,
            frames: migrations.len() as i64,
            bytes: seal_rep.file_size as i64,
            live_frames: migrations.len() as i64,
            live_bytes: added_live_bytes,
            sealed: Some(now_secs),
        });

        // Commit SQLite loc updates in micro-batches so concurrent
        // marks.apply stays millisecond-grade, then mark old pack
        // dead and THEN unlink old file.
        commit_loc_migrations_chunked(
            store_writer,
            migrations,
            pack_update,
        )?;
        store_writer.mark_pack_dead(pack.id)?;
        let _ = fs::remove_file(&pack.path);

        report.packs_compacted += 1;
        report.packs_deleted += 1;
        report.records_moved += copy_rep.records.len();
        report.bytes_reclaimed =
            report.bytes_reclaimed.saturating_add(old_file_bytes);
        report.bytes_copied = report
            .bytes_copied
            .saturating_add(copy_rep.bytes_written);
    }

    if report.bytes_reclaimed > 0 {
        let dead_freed = report
            .bytes_reclaimed
            .saturating_sub(report.bytes_copied);
        report.write_amplification = if dead_freed > 0 {
            (report.bytes_reclaimed as f64) / (dead_freed as f64)
        } else {
            1.0
        };
    }

    Ok(report)
}
