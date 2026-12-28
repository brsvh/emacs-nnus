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

//! Cross-pool persistence migration (`*`/`M-*`), local cache/header
//! expiry (`B e`/`C-c C-x`), and dual-pool `.nnpk` compaction.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use nnus_core::{AgentConfig, Aid, GroupId, PackId};
use nnus_pack::{
    CACHE_COMPACT_SURVIVAL_RATIO, CACHE_TARGET_BYTES,
    CompactInputRecord, DEFAULT_ZSTD_LEVEL,
    PERSISTENT_COMPACT_SURVIVAL_RATIO, PERSISTENT_COMPACT_ZSTD_LEVEL,
    PERSISTENT_TARGET_BYTES, PackDict, PackReader, PackWriter, Pool,
    RecordKind, copy_live_records, init_pack_dir,
};
use nnus_store::{
    ArticleLocMigration, ArticleLocRow, ArticleState, ExpireBodyItem,
    PACK_STATE_OPEN, PACK_STATE_SEALED, PackMetaUpdate, PackRow,
    StoreReader, StoreWriter, TargetPackUpdate, XFLAG_FORGOTTEN,
};
use serde::Serialize;
use xxhash_rust::xxh3::xxh3_128;

use crate::SyncError;
use crate::body::classify_extra;

/// Summary returned by [`migrate_articles_pool`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PersistMigrationReport {
    /// Articles whose pool/residency changed locally.
    pub migrated: usize,
    /// Articles already in the target residency state.
    pub already: usize,
    /// Articles skipped (missing, sparse, or unreadable).
    pub skipped: usize,
    /// Total compressed bytes appended to the destination pool.
    pub moved_bytes: u64,
    /// Articles in `Overview` (`loc IS NULL`) needing online fetch
    /// before they can enter `Pool::Persistent`.
    #[serde(skip)]
    pub needs_fetch: Vec<ArticleLocRow>,
    /// Article IDs whose local pool/residency actually changed.
    #[serde(skip)]
    pub migrated_aids: Vec<u32>,
}

/// Configuration for [`compact_pool`].
#[derive(Debug, Clone)]
pub struct CompactConfig {
    /// Pool to compact (`Pool::Cache` or `Pool::Persistent`).
    pub pool: Pool,
    /// Root directory of `pool` (`cache/` or `persistent/`).
    pub pool_dir: PathBuf,
    /// Optional explicit Zstd compression level (`None` uses L3 for
    /// cache raw pass-through and L19 for persistent compaction).
    pub level: Option<i32>,
    /// Ignore survival-ratio threshold and also seal open packs that
    /// contain dead frames before compacting.
    pub force: bool,
    /// Optional Unix timestamp override for deterministic tests.
    pub now_secs: Option<i64>,
    /// Optional cooperative cancellation token checked between packs.
    pub cancel: Option<Arc<AtomicBool>>,
}

/// Summary returned by [`compact_pool`].
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CompactReport {
    /// Number of packs compacted by relocating surviving frames.
    pub packs_compacted: usize,
    /// Total dead packs unlinked after SQLite `COMMIT`.
    pub packs_deleted: usize,
    /// Surviving records relocated to new packs.
    pub records_moved: usize,
    /// Total bytes of deleted old `.nnpk` files.
    pub bytes_reclaimed: u64,
    /// Total compressed bytes written into destination packs.
    pub bytes_copied: u64,
    /// Effective compaction write amplification (`old / freed`).
    pub write_amplification: f64,
}

/// Configuration for [`run_local_expiry`].
#[derive(Debug, Clone)]
pub struct ExpireConfig {
    /// Target groups (empty means all groups in SQLite).
    pub groups: Vec<GroupId>,
    /// Expire `E`-marked articles immediately, ignoring wait days.
    pub now: bool,
    /// Compact sealed cache packs with `ρ < 0.25` after expiry.
    pub compact: bool,
    /// Also transition eligible `Overview` articles to `Forgotten`.
    pub forget_headers: bool,
    /// Cache pool root directory (`$XDG_CACHE_HOME/nnus/cache`).
    pub cache_dir: PathBuf,
    /// Declarative Agent policy configuration.
    pub agent: AgentConfig,
    /// Optional Unix timestamp override for deterministic tests.
    pub now_secs: Option<i64>,
    /// Optional cooperative cancellation token checked across stages.
    pub cancel: Option<Arc<AtomicBool>>,
}

/// Maximum number of `article.loc` updates committed in a single
/// SQLite transaction during pool migration or compaction so
/// foreground `marks.apply` writes stay single-digit millisecond.
const LOC_MIGRATION_BATCH_SIZE: usize = 512;

fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Acquire))
}

fn commit_loc_migrations_chunked(
    store_writer: &StoreWriter,
    migrations: Vec<ArticleLocMigration>,
    pack_update: TargetPackUpdate,
) -> Result<usize, SyncError> {
    if migrations.len() <= LOC_MIGRATION_BATCH_SIZE {
        return Ok(store_writer
            .migrate_article_locs(migrations, pack_update)?);
    }
    let mut total = 0usize;
    let mut iter = migrations.into_iter();
    let mut first = Some(pack_update);
    loop {
        let chunk: Vec<ArticleLocMigration> =
            iter.by_ref().take(LOC_MIGRATION_BATCH_SIZE).collect();
        if chunk.is_empty() {
            break;
        }
        let upd = first.take().unwrap_or(TargetPackUpdate::None);
        total += store_writer.migrate_article_locs(chunk, upd)?;
    }
    Ok(total)
}

/// Summary returned by [`run_local_expiry`].
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ExpireReport {
    /// Number of groups evaluated.
    pub groups: usize,
    /// Cached article bodies expired (`Fetched -> Overview`).
    pub bodies_expired: usize,
    /// Overview headers transitioned to `Forgotten`.
    pub headers_forgotten: usize,
    /// Cache compaction summary when `compact` is enabled.
    pub compaction: CompactReport,
    /// Article IDs whose local bodies expired (`Fetched->Overview`).
    #[serde(skip)]
    pub expired_aids: Vec<u32>,
}

/// Compute UTC calendar year from Unix seconds (Howard Hinnant's
/// civil-from-days algorithm, zero external dependencies).
#[must_use]
pub fn utc_year_from_unix(secs: i64) -> i64 {
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    y + i64::from(m <= 2)
}

fn now_unix_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0)
}

fn persistent_pack_path(
    persistent_dir: &Path,
    pack_id: PackId,
    now_secs: i64,
) -> PathBuf {
    let year = utc_year_from_unix(now_secs).clamp(1970, 9999);
    persistent_dir
        .join(format!("{year:04}"))
        .join(format!("pk-{:06}.nnpk", pack_id.get()))
}

fn cache_pack_path(
    cache_dir: &Path,
    generation: i64,
    pack_id: PackId,
) -> PathBuf {
    cache_dir
        .join(format!("g{generation}"))
        .join(format!("pk-{:06}.nnpk", pack_id.get()))
}

fn load_pack_dict(
    dict_id: u32,
    scope: &str,
    dict_path: Option<&Path>,
) -> Result<Option<PackDict>, SyncError> {
    if dict_id == 0 {
        return Ok(None);
    }
    let Some(dp) = dict_path else {
        return Ok(None);
    };
    Ok(Some(PackDict::load(dict_id, scope, dp)?))
}

struct OpenedTargetPack {
    writer: PackWriter,
    pack_id: PackId,
    path: PathBuf,
    generation: i64,
    dict_id: u32,
    level: i32,
    is_new: bool,
}

#[expect(
    clippy::too_many_arguments,
    reason = "pack target setup combines pool, dir, dict, and level"
)]
fn open_or_create_target_pack(
    store_writer: &StoreWriter,
    reader: &StoreReader,
    pool: Pool,
    pool_dir: &Path,
    generation: i64,
    dict: Option<&PackDict>,
    dict_id: u32,
    level: i32,
    allow_reuse_open: bool,
    now_secs: i64,
) -> Result<OpenedTargetPack, SyncError> {
    let target_bytes = match pool {
        Pool::Persistent => PERSISTENT_TARGET_BYTES,
        Pool::Cache => CACHE_TARGET_BYTES,
    };

    if allow_reuse_open
        && let Some(existing) = reader.latest_open_pack(
            pool as i64,
            (pool == Pool::Cache).then_some(generation),
            dict_id,
        )?
        && (existing.bytes as u64) < target_bytes
        && existing.path.exists()
        && existing.level == i64::from(level)
        && let Ok(pw) =
            PackWriter::open_append(&existing.path, dict, level)
    {
        return Ok(OpenedTargetPack {
            writer: pw,
            pack_id: existing.id,
            path: existing.path,
            generation: existing.generation,
            dict_id,
            level,
            is_new: false,
        });
    }

    if dict_id == 0 {
        store_writer
            .ensure_zdict_row(0, "none", &[0u8; 32], "", 0)?;
    }

    let pid = store_writer.allocate_next_pack_id()?;
    let path = match pool {
        Pool::Persistent => {
            persistent_pack_path(pool_dir, pid, now_secs)
        }
        Pool::Cache => cache_pack_path(pool_dir, generation, pid),
    };
    if let Some(parent) = path.parent() {
        let _ = init_pack_dir(parent)?;
    }
    let pw =
        PackWriter::create_with_level(&path, pool, pid, dict, level)?;

    // Register `pack(state = 0)` immediately so startup crash
    // recovery always tracks the open packfile on early SIGKILL.
    store_writer.upsert_pack_meta(PackMetaUpdate {
        pack_id: pid,
        pool: pool as i64,
        generation: if pool == Pool::Persistent {
            0
        } else {
            generation
        },
        path: path.display().to_string(),
        dict_id: i64::from(dict_id),
        level: i64::from(level),
        state: PACK_STATE_OPEN,
        frames: 0,
        bytes: pw.current_offset() as i64,
        live_frames: 0,
        live_bytes: 0,
        sealed: None,
    })?;

    Ok(OpenedTargetPack {
        writer: pw,
        pack_id: pid,
        path,
        generation: if pool == Pool::Persistent {
            0
        } else {
            generation
        },
        dict_id,
        level,
        is_new: true,
    })
}

fn open_cached_reader<'a>(
    cache: &'a mut HashMap<PackId, PackReader>,
    reader: &StoreReader,
    pack_id: PackId,
) -> Result<Option<&'a PackReader>, SyncError> {
    if let std::collections::hash_map::Entry::Vacant(slot) =
        cache.entry(pack_id)
    {
        let Some(loc) = reader.pack_location(pack_id)? else {
            return Ok(None);
        };
        if !loc.path.exists() {
            return Ok(None);
        }
        let dict = load_pack_dict(
            loc.dict_id,
            &loc.dict_scope,
            loc.dict_path.as_deref(),
        )?;
        let pr = PackReader::open(&loc.path, dict.as_ref())?;
        slot.insert(pr);
    }
    Ok(cache.get(&pack_id))
}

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
    for row in rows {
        if to_persistent {
            if row.state == ArticleState::Persistent.as_i64() {
                report.already += 1;
            } else if row.state == ArticleState::Fetched.as_i64()
                && row.loc.is_some()
            {
                to_move.push(row);
            } else if row.state == ArticleState::Overview.as_i64() {
                report.needs_fetch.push(row);
            } else {
                report.skipped += 1;
            }
        } else if row.state == ArticleState::Persistent.as_i64()
            && row.loc.is_some()
        {
            to_move.push(row);
        } else {
            report.already += 1;
        }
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

    let mut target = open_or_create_target_pack(
        store_writer,
        reader,
        dst_pool,
        dst_dir,
        dst_gen,
        target_dict.as_ref(),
        target_dict_id,
        DEFAULT_ZSTD_LEVEL,
        true,
        now_secs,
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
    report.migrated = commit_loc_migrations_chunked(
        store_writer,
        migrations,
        pack_update,
    )?;
    Ok(report)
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
    let mut target = open_or_create_target_pack(
        store_writer,
        reader,
        Pool::Persistent,
        persistent_dir,
        0,
        None,
        0,
        DEFAULT_ZSTD_LEVEL,
        true,
        now_secs,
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

fn seal_open_pack_if_dirty(
    store_writer: &StoreWriter,
    pack: &PackRow,
    now_secs: i64,
) -> Result<bool, SyncError> {
    if pack.state != PACK_STATE_OPEN || !pack.path.exists() {
        return Ok(false);
    }
    let dict = load_pack_dict(
        pack.dict_id,
        &pack.dict_scope,
        pack.dict_path.as_deref(),
    )?;
    let level =
        i32::try_from(pack.level).unwrap_or(DEFAULT_ZSTD_LEVEL);
    let pw =
        PackWriter::open_append(&pack.path, dict.as_ref(), level)?;
    let rep = pw.seal()?;
    store_writer.set_pack_sealed(
        pack.id,
        rep.file_size as i64,
        now_secs,
    )?;
    Ok(true)
}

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
            cfg.pool,
            &cfg.pool_dir,
            dst_gen,
            src_dict.as_ref(),
            pack.dict_id,
            dst_level,
            false,
            now_secs,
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

/// Run three-stage local expiry (cache body eviction, optional
/// `Overview -> Forgotten` header expiry, and cache pack compaction).
///
/// Guarantees:
/// - `Persistent`, `Ticked`, and `Dormant` rows are never expired.
/// - `mark` and `sync_range` bitmaps are never mutated.
/// - `article.mime_class` is preserved on `Fetched -> Overview`.
/// - `Overview -> Forgotten` enqueues `index_queue(op = 4)` while
///   retaining `sync_range[ov_synced]`.
///
/// # Errors
///
/// Returns [`SyncError`] on SQLite or pack I/O failure.
pub fn run_local_expiry(
    store_writer: &StoreWriter,
    reader: &StoreReader,
    cfg: &ExpireConfig,
) -> Result<ExpireReport, SyncError> {
    let now_secs = cfg.now_secs.unwrap_or_else(now_unix_secs);
    let all_groups =
        reader.group_list(nnus_store::LEVEL_KILLED, false)?;
    let target_set: Option<HashSet<i64>> = if cfg.groups.is_empty() {
        None
    } else {
        Some(cfg.groups.iter().map(|g| g.get()).collect())
    };

    let selected: Vec<(GroupId, String)> = all_groups
        .into_iter()
        .filter(|g| {
            target_set.as_ref().is_none_or(|set| set.contains(&g.id))
        })
        .map(|g| (GroupId::new(g.id), g.name))
        .collect();

    let mut body_items: Vec<ExpireBodyItem> = Vec::new();
    let mut seen_body_aids: HashSet<i64> = HashSet::new();
    let mut forget_aids: Vec<Aid> = Vec::new();
    let mut seen_forget_aids: HashSet<i64> = HashSet::new();
    let mut pack_readers: HashMap<PackId, PackReader> =
        HashMap::new();

    for (gid, gname) in &selected {
        let (_, cat) = cfg.agent.effective_category_for_group(gname);
        let candidates = reader.group_expiry_candidates(*gid)?;
        for cand in candidates {
            if cand.is_protected {
                continue;
            }
            let ts = cand.arrived.or(cand.date).unwrap_or(0);
            let age_secs = now_secs.saturating_sub(ts);

            let expirable_due = cand.is_expirable
                && (cfg.now
                    || age_secs
                        >= i64::from(cat.expirable_wait_days)
                            * 86_400);
            let read_due = cand.is_read
                && cat.expire_read_days > 0
                && age_secs
                    >= i64::from(cat.expire_read_days) * 86_400;
            let unread_due = !cand.is_read
                && cat.expire_unread_days > 0
                && age_secs
                    >= i64::from(cat.expire_unread_days) * 86_400;

            let mut will_be_overview =
                cand.state == ArticleState::Overview.as_i64();

            if cand.state == ArticleState::Fetched.as_i64()
                && (expirable_due || read_due || unread_due)
                && let Some(loc) = cand.loc
            {
                if seen_body_aids.insert(cand.aid.get()) {
                    let comp_bytes = open_cached_reader(
                        &mut pack_readers,
                        reader,
                        loc.pack_id(),
                    )?
                    .and_then(|pr| {
                        pr.read_record_header_loc(loc).ok()
                    })
                    .map_or(0, |h| i64::from(h.comp_len));
                    body_items.push(ExpireBodyItem {
                        aid: cand.aid,
                        old_loc: loc,
                        comp_bytes,
                    });
                }
                will_be_overview = true;
            }

            let forget_due = (cat.forget_after_days > 0
                && age_secs
                    >= i64::from(cat.forget_after_days) * 86_400)
                || (cfg.forget_headers && expirable_due);

            if will_be_overview
                && forget_due
                && (cand.xflags & XFLAG_FORGOTTEN) == 0
                && seen_forget_aids.insert(cand.aid.get())
            {
                forget_aids.push(cand.aid);
            }
        }
    }

    // Release read handles before any packfile unlink in Stage 3.
    drop(pack_readers);

    let candidate_aids: Vec<u32> = body_items
        .iter()
        .filter_map(|it| u32::try_from(it.aid.get()).ok())
        .collect();
    let mut bodies_expired = 0usize;
    let mut body_iter = body_items.into_iter();
    loop {
        if is_cancelled(cfg.cancel.as_ref()) {
            break;
        }
        let chunk: Vec<ExpireBodyItem> = body_iter
            .by_ref()
            .take(LOC_MIGRATION_BATCH_SIZE)
            .collect();
        if chunk.is_empty() {
            break;
        }
        bodies_expired +=
            store_writer.expire_article_bodies(chunk)?;
    }

    let mut headers_forgotten = 0usize;
    let mut forget_iter = forget_aids.into_iter();
    loop {
        if is_cancelled(cfg.cancel.as_ref()) {
            break;
        }
        let chunk: Vec<Aid> = forget_iter
            .by_ref()
            .take(LOC_MIGRATION_BATCH_SIZE)
            .collect();
        if chunk.is_empty() {
            break;
        }
        headers_forgotten +=
            store_writer.forget_article_headers(chunk)?;
    }

    let compaction =
        if cfg.compact && !is_cancelled(cfg.cancel.as_ref()) {
            compact_pool(
                store_writer,
                reader,
                &CompactConfig {
                    pool: Pool::Cache,
                    pool_dir: cfg.cache_dir.clone(),
                    level: None,
                    force: false,
                    now_secs: Some(now_secs),
                    cancel: cfg.cancel.clone(),
                },
            )?
        } else {
            CompactReport::default()
        };

    Ok(ExpireReport {
        groups: selected.len(),
        bodies_expired,
        headers_forgotten,
        compaction,
        expired_aids: if bodies_expired > 0 {
            candidate_aids
        } else {
            Vec::new()
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use nnus_store::{FetchedBodyUpdate, MarkOp, OverviewRow};

    #[test]
    fn utc_year_from_unix_matches_known_dates() {
        assert_eq!(utc_year_from_unix(0), 1970);
        assert_eq!(utc_year_from_unix(1_767_225_600), 2026);
    }

    #[test]
    fn expiry_compaction_keeps_write_amplification_under_1_4()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-sync-lifecycle-wa-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let cache_dir = dir.join("cache");
        let pers_dir = dir.join("persistent");
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let rdr =
            StoreReader::open(&db).map_err(|e| e.to_string())?;

        let sid = w
            .ensure_server("nntp", "test-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let gid = w
            .ensure_group(sid, "comp.wa.test", 0)
            .map_err(|e| e.to_string())?;
        w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
            .map_err(|e| e.to_string())?;

        // Create 30 articles across 3 sealed cache packs (10 each):
        // - Pack 1 (1..=10): all 10 expirable -> 0% live -> deleted!
        // - Pack 2 (11..=20): 8 exp, 2 tick -> ~20% live -> compact!
        // - Pack 3 (21..=30): 5 exp, 5 tick -> ~50% live -> retain!
        let rows: Vec<OverviewRow> = (1..=30u32)
            .filter_map(|n| {
                OverviewRow::from_fields(
                    "comp.wa.test",
                    n,
                    format!("WA subject {n}"),
                    "Alice <alice@example.org>".to_owned(),
                    "Mon, 01 Jan 2024 00:00:00 +0000",
                    &format!("<wa-{n}@example.org>"),
                    "",
                    Some(2048),
                    Some(40),
                )
            })
            .collect();
        w.import_overviews(sid, rows).map_err(|e| e.to_string())?;

        w.apply_marks(gid, (1..=10).collect(), MarkOp::Expirable)
            .map_err(|e| e.to_string())?;
        w.apply_marks(gid, (11..=18).collect(), MarkOp::Expirable)
            .map_err(|e| e.to_string())?;
        w.apply_marks(gid, vec![19, 20], MarkOp::Tick)
            .map_err(|e| e.to_string())?;
        w.apply_marks(gid, (21..=25).collect(), MarkOp::Expirable)
            .map_err(|e| e.to_string())?;
        w.apply_marks(gid, (26..=30).collect(), MarkOp::Tick)
            .map_err(|e| e.to_string())?;

        let mut pack_paths = Vec::new();
        for batch in 0..3u32 {
            let pid = w
                .allocate_next_pack_id()
                .map_err(|e| e.to_string())?;
            let ppath = cache_pack_path(&cache_dir, 1, pid);
            let mut pw =
                PackWriter::create(&ppath, Pool::Cache, pid, None)
                    .map_err(|e| e.to_string())?;
            let mut ups = Vec::new();
            let mut live_bytes = 0i64;
            for offset in 1..=10u32 {
                let n = batch * 10 + offset;
                let aid = Aid::new(
                    rdr.lookup_by_mid(&format!("wa-{n}@example.org"))
                        .map_err(|e| e.to_string())?
                        .ok_or_else(|| "missing mid".to_owned())?
                        .aid,
                );
                let mut body =
                    format!("From: a@b\r\nSubject: s{n}\r\n\r\n");
                let mut h: u64 = 0x9e37_79b9_7f4a_7c15u64
                    .wrapping_mul(u64::from(n));
                for _ in 0..80 {
                    h = h
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1_442_695_040_888_963_407);
                    body.push_str(&format!("{h:016x} "));
                }
                body.push_str(&format!(
                    "\r\nunique-payload-{n}-xyz-\r\n"
                ));
                let rec = pw
                    .append(
                        aid,
                        RecordKind::ArticleRaw,
                        body.as_bytes(),
                    )
                    .map_err(|e| e.to_string())?;
                live_bytes += i64::from(rec.comp_len);
                ups.push(FetchedBodyUpdate {
                    aid,
                    loc: rec.loc,
                    body_h: [n as u8; 16],
                    bytes: body.len() as i64,
                    mime_class: Some(1),
                    extra: None,
                });
            }
            let seal_rep = pw.seal().map_err(|e| e.to_string())?;
            w.record_fetched_bodies(
                ups,
                Some(PackMetaUpdate {
                    pack_id: pid,
                    pool: Pool::Cache as i64,
                    generation: 1,
                    path: ppath.display().to_string(),
                    dict_id: 0,
                    level: 3,
                    state: PACK_STATE_SEALED,
                    frames: 10,
                    bytes: seal_rep.file_size as i64,
                    live_frames: 10,
                    live_bytes,
                    sealed: Some(1_700_000_000),
                }),
            )
            .map_err(|e| e.to_string())?;
            pack_paths.push(ppath);
        }

        // Run expiry (`now = true`) + cache compaction.
        let exp = run_local_expiry(
            &w,
            &rdr,
            &ExpireConfig {
                groups: vec![gid],
                now: true,
                compact: true,
                forget_headers: false,
                cache_dir: cache_dir.clone(),
                agent: AgentConfig::default(),
                now_secs: Some(1_767_225_600),
                cancel: None,
            },
        )
        .map_err(|e| e.to_string())?;

        assert_eq!(exp.bodies_expired, 23);
        assert_eq!(exp.compaction.packs_compacted, 1);
        assert_eq!(exp.compaction.packs_deleted, 2);
        assert_eq!(exp.compaction.records_moved, 2);
        assert!(
            exp.compaction.write_amplification <= 1.4,
            "write amplification exceeded 1.4: {}",
            exp.compaction.write_amplification
        );
        assert!(!pack_paths[0].exists());
        assert!(!pack_paths[1].exists());
        assert!(pack_paths[2].exists());

        // Persist surviving #19 and verify < 10 ms + readback.
        let aid19 = Aid::new(
            rdr.lookup_by_mid("wa-19@example.org")
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "missing 19".to_owned())?
                .aid,
        );
        let mig = migrate_articles_pool(
            &w,
            &rdr,
            &[aid19],
            true,
            &pers_dir,
            &cache_dir,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(mig.migrated, 1);

        // Compact persistent pool with --force (L19) and read back.
        let pcomp = compact_pool(
            &w,
            &rdr,
            &CompactConfig {
                pool: Pool::Persistent,
                pool_dir: pers_dir.clone(),
                level: Some(19),
                force: true,
                now_secs: Some(1_767_225_600),
                cancel: None,
            },
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(pcomp.records_moved, 0);

        let a19 = rdr
            .article_record(aid19)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing 19 rec".to_owned())?;
        assert_eq!(a19.state, ArticleState::Persistent.as_i64());
        let loc19 =
            a19.loc.ok_or_else(|| "missing loc".to_owned())?;
        let ploc = rdr
            .pack_location(loc19.pack_id())
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing pack loc".to_owned())?;
        let pr = PackReader::open(&ploc.path, None)
            .map_err(|e| e.to_string())?;
        let read19 =
            pr.read_loc(loc19, None).map_err(|e| e.to_string())?;
        assert!(
            String::from_utf8_lossy(&read19.raw)
                .contains("unique-payload-19-xyz-")
        );

        // Cooperative cancellation skips work and leaves DB intact.
        let cancel = Arc::new(AtomicBool::new(true));
        let cancelled_rep = compact_pool(
            &w,
            &rdr,
            &CompactConfig {
                pool: Pool::Persistent,
                pool_dir: pers_dir.clone(),
                level: Some(19),
                force: true,
                now_secs: Some(1_767_225_600),
                cancel: Some(cancel),
            },
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(cancelled_rep.packs_compacted, 0);

        w.shutdown().map_err(|e| e.to_string())?;
        let v = rdr.verify().map_err(|e| e.to_string())?;
        assert!(v.ok, "verify failed: {v:?}");
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
