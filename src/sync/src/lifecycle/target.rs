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

//! Target `.nnpk` pack allocation, reader caching, and sealing.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};

use nnus_core::PackId;
use nnus_pack::{
    CACHE_TARGET_BYTES, DEFAULT_ZSTD_LEVEL, PERSISTENT_TARGET_BYTES,
    PackDict, PackReader, PackWriter, Pool, init_pack_dir,
};
use nnus_store::{
    PACK_STATE_OPEN, PackMetaUpdate, PackRow, StoreReader,
    StoreWriter,
};

use crate::SyncError;

static CACHE_POOL_WRITE_LOCK: LazyLock<Mutex<()>> =
    LazyLock::new(|| Mutex::new(()));
static PERSISTENT_POOL_WRITE_LOCK: LazyLock<Mutex<()>> =
    LazyLock::new(|| Mutex::new(()));
static ACTIVE_ROLLER_PACKS: LazyLock<Mutex<HashSet<u32>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

/// Serialize blocking open-pack appends, sealing, and matching
/// SQLite `pack` commits within `pool`.
///
/// Must ONLY be acquired inside synchronous (`spawn_blocking`)
/// sections and NEVER held across `.await`.
pub(crate) fn lock_pack_pool_write(
    pool: Pool,
) -> MutexGuard<'static, ()> {
    let lock = match pool {
        Pool::Cache => &*CACHE_POOL_WRITE_LOCK,
        Pool::Persistent => &*PERSISTENT_POOL_WRITE_LOCK,
    };
    match lock.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Mark `pack_id` as actively held open by a
/// [`crate::CachePackRoller`] so concurrent open-pack reuse or
/// sealing never opens the same file.
pub(crate) fn register_active_roller_pack(pack_id: PackId) {
    let mut guard = match ACTIVE_ROLLER_PACKS.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.insert(pack_id.get());
}

/// Release `pack_id` when its owning [`crate::CachePackRoller`] seals
/// or drops.
pub(crate) fn unregister_active_roller_pack(pack_id: PackId) {
    let mut guard = match ACTIVE_ROLLER_PACKS.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.remove(&pack_id.get());
}

fn is_active_roller_pack(pack_id: PackId) -> bool {
    let guard = match ACTIVE_ROLLER_PACKS.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    guard.contains(&pack_id.get())
}

/// Compute UTC calendar year from Unix seconds (Howard Hinnant's
/// civil-from-days algorithm, zero external dependencies).
#[must_use]
pub(super) fn utc_year_from_unix(secs: i64) -> i64 {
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

pub(super) fn persistent_pack_path(
    persistent_dir: &Path,
    pack_id: PackId,
    now_secs: i64,
) -> PathBuf {
    let year = utc_year_from_unix(now_secs).clamp(1970, 9999);
    persistent_dir
        .join(format!("{year:04}"))
        .join(format!("pk-{:06}.nnpk", pack_id.get()))
}

pub(super) fn cache_pack_path(
    cache_dir: &Path,
    generation: i64,
    pack_id: PackId,
) -> PathBuf {
    cache_dir
        .join(format!("g{generation}"))
        .join(format!("pk-{:06}.nnpk", pack_id.get()))
}

pub(super) fn load_pack_dict(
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

pub(crate) struct OpenedTargetPack {
    pub(crate) writer: PackWriter,
    pub(crate) pack_id: PackId,
    pub(crate) path: PathBuf,
    pub(crate) generation: i64,
    pub(crate) dict_id: u32,
    pub(crate) level: i32,
    pub(crate) is_new: bool,
}

/// Parameters for opening or creating a destination packfile.
pub(crate) struct TargetPackOpenSpec<'a> {
    pub(crate) pool: Pool,
    pub(crate) pool_dir: &'a Path,
    pub(crate) generation: i64,
    pub(crate) dict: Option<&'a PackDict>,
    pub(crate) dict_id: u32,
    pub(crate) level: i32,
    pub(crate) allow_reuse_open: bool,
    pub(crate) now_secs: i64,
}

pub(crate) fn open_or_create_target_pack(
    store_writer: &StoreWriter,
    reader: &StoreReader,
    spec: &TargetPackOpenSpec<'_>,
) -> Result<OpenedTargetPack, SyncError> {
    let target_bytes = match spec.pool {
        Pool::Persistent => PERSISTENT_TARGET_BYTES,
        Pool::Cache => CACHE_TARGET_BYTES,
    };

    if spec.allow_reuse_open
        && let Some(existing) = reader.latest_open_pack(
            spec.pool as i64,
            (spec.pool == Pool::Cache).then_some(spec.generation),
            spec.dict_id,
        )?
        && !is_active_roller_pack(existing.id)
        && (existing.bytes as u64) < target_bytes
        && existing.path.exists()
        && existing.level == i64::from(spec.level)
        && let Ok(pw) = PackWriter::open_append(
            &existing.path,
            spec.dict,
            spec.level,
        )
    {
        return Ok(OpenedTargetPack {
            writer: pw,
            pack_id: existing.id,
            path: existing.path,
            generation: existing.generation,
            dict_id: spec.dict_id,
            level: spec.level,
            is_new: false,
        });
    }

    if spec.dict_id == 0 {
        store_writer
            .ensure_zdict_row(0, "none", &[0u8; 32], "", 0)?;
    }

    let pid = store_writer.allocate_next_pack_id()?;
    let path = match spec.pool {
        Pool::Persistent => {
            persistent_pack_path(spec.pool_dir, pid, spec.now_secs)
        }
        Pool::Cache => {
            cache_pack_path(spec.pool_dir, spec.generation, pid)
        }
    };
    if let Some(parent) = path.parent() {
        let _ = init_pack_dir(parent)?;
    }
    let pw = PackWriter::create_with_level(
        &path, spec.pool, pid, spec.dict, spec.level,
    )?;

    let generation = if spec.pool == Pool::Persistent {
        0
    } else {
        spec.generation
    };

    // Register `pack(state = 0)` immediately so startup crash
    // recovery always tracks the open packfile on early SIGKILL.
    store_writer.upsert_pack_meta(PackMetaUpdate {
        pack_id: pid,
        pool: spec.pool as i64,
        generation,
        path: path.display().to_string(),
        dict_id: i64::from(spec.dict_id),
        level: i64::from(spec.level),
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
        generation,
        dict_id: spec.dict_id,
        level: spec.level,
        is_new: true,
    })
}

pub(super) fn open_cached_reader<'a>(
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

pub(super) fn seal_open_pack_if_dirty(
    store_writer: &StoreWriter,
    pack: &PackRow,
    now_secs: i64,
) -> Result<bool, SyncError> {
    if pack.state != PACK_STATE_OPEN
        || !pack.path.exists()
        || is_active_roller_pack(pack.id)
    {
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
