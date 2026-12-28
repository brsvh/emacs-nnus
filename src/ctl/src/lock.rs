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

//! Non-blocking `nnusd.lock` guard protecting the default database
//! from concurrent CLI writes while `nnusd` is active.

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nnus_core::XdgPaths;
use nnus_pack::PackFsckRepairer;
use nnus_store::StoreWriter;

fn default_daemon_lock_path(xdg: &XdgPaths) -> PathBuf {
    if let Some(rt) = &xdg.runtime {
        rt.lock_file.clone()
    } else {
        xdg.state_dir.join("run").join("nnusd.lock")
    }
}

/// Probe `lock_path` with a non-blocking shared `flock`; returns an
/// error when an active `nnusd` holds an exclusive lock.
pub(crate) fn probe_daemon_lock(
    lock_path: &Path,
) -> Result<(), String> {
    let file = match OpenOptions::new().read(true).open(lock_path) {
        Ok(f) => f,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(());
        }
        Err(_) => return Ok(()),
    };
    match file.try_lock_shared() {
        Ok(()) => {
            // Drop immediately; we only probed liveness.
            drop(file);
            Ok(())
        }
        Err(fs::TryLockError::WouldBlock) => Err(format!(
            concat!(
                "active nnusd holds {}; use 'nnusctl rpc ...' ",
                "or pass an explicit '--db <PATH>' for offline access"
            ),
            lock_path.display()
        )),
        Err(fs::TryLockError::Error(_)) => Ok(()),
    }
}

/// Reject direct writes to the default XDG database while a live
/// `nnusd` holds `nnusd.lock`. Explicit `--db <PATH>` invocations
/// always bypass this check for offline and test workflows.
pub(crate) fn ensure_no_active_daemon_for_default_db(
    explicit_db: Option<&Path>,
) -> Result<(), String> {
    if explicit_db.is_some() {
        return Ok(());
    }
    let Ok(xdg) = XdgPaths::from_env() else {
        return Ok(());
    };
    let lock_path = default_daemon_lock_path(&xdg);
    probe_daemon_lock(&lock_path)
}

/// Open a [`StoreWriter`] after enforcing the default-DB daemon lock
/// guard when `explicit_db` is `None`.
pub(crate) fn open_writer(
    explicit_db: Option<&Path>,
    db_path: &Path,
) -> Result<StoreWriter, String> {
    ensure_no_active_daemon_for_default_db(explicit_db)?;
    StoreWriter::open(db_path).map_err(|e| e.to_string())
}

/// Open a [`StoreWriter`] with [`PackFsckRepairer`] after enforcing
/// the default-DB daemon lock guard when `explicit_db` is `None`.
pub(crate) fn open_writer_with_pack_repair(
    explicit_db: Option<&Path>,
    db_path: &Path,
) -> Result<StoreWriter, String> {
    ensure_no_active_daemon_for_default_db(explicit_db)?;
    StoreWriter::open_with_pack_repair(
        db_path,
        Some(Arc::new(PackFsckRepairer)),
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_exclusive_lock_blocks_default_db_but_allows_explicit()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnusctl-lock-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let lock_path = dir.join("nnusd.lock");

        // Absent lock passes.
        probe_daemon_lock(&lock_path)?;

        // Exclusive lock held by daemon blocks probe.
        let holder = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| e.to_string())?;
        holder.try_lock().map_err(|e| e.to_string())?;
        let Err(err) = probe_daemon_lock(&lock_path) else {
            return Err("held exclusive lock must block default DB"
                .to_owned());
        };
        assert!(err.contains("active nnusd holds"));

        // Explicit --db always bypasses default-DB lock check.
        let explicit = dir.join("explicit.sqlite");
        ensure_no_active_daemon_for_default_db(Some(&explicit))?;

        // Explicitly unlock before dropping so a concurrent test
        // child `fork()` cannot briefly retain the `flock`.
        holder.unlock().map_err(|e| e.to_string())?;
        drop(holder);
        probe_daemon_lock(&lock_path)?;

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
