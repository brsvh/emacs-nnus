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

//! Runtime directories, `flock` single-instance lock, and `tmpfs`
//! stage probing.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nnus_core::XdgPaths;

/// Resolved runtime paths for a running `nnusd` instance.
#[derive(Debug, Clone)]
pub(crate) struct DaemonPaths {
    /// Directory containing the socket, lock, and PID files.
    pub(crate) runtime_dir: PathBuf,
    /// Unix domain socket file path.
    pub(crate) socket_file: PathBuf,
    /// Single-instance `flock` lock file path.
    pub(crate) lock_file: PathBuf,
    /// Daemon PID file path.
    pub(crate) pid_file: PathBuf,
    /// SQLite metadata database path.
    pub(crate) meta_db_file: PathBuf,
    /// Declarative configuration file path (`config.toml`).
    pub(crate) config_file: PathBuf,
    /// Cache packfile directory used for on-demand body fetches.
    pub(crate) cache_pack_dir: PathBuf,
    /// Persistent pack directory (`$XDG_DATA_HOME/nnus/persistent`).
    pub(crate) persistent_dir: PathBuf,
    /// Full-text search index dir (`$XDG_CACHE_HOME/nnus/index`).
    pub(crate) index_dir: PathBuf,
    /// `tmpfs`-backed `stage/` root, or `None` when staging is
    /// disabled (never falls back to `/tmp`).
    pub(crate) stage_root: Option<PathBuf>,
    /// Global stage quota ceiling in bytes (`<= 10%` of `tmpfs`).
    pub(crate) stage_global_quota_bytes: Option<u64>,
    /// Optional explicit per-session stage quota override.
    pub(crate) stage_session_quota_override: Option<u64>,
}

impl DaemonPaths {
    /// Resolve daemon runtime paths from XDG environment variables
    /// and optional explicit CLI overrides.
    pub(crate) fn resolve(
        explicit_socket: Option<&Path>,
        explicit_db: Option<&Path>,
        explicit_config: Option<&Path>,
        explicit_index: Option<&Path>,
        stage_session_quota_override: Option<u64>,
    ) -> io::Result<Self> {
        if explicit_socket.is_some_and(|p| p.as_os_str().is_empty()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "socket path cannot be empty",
            ));
        }
        if explicit_db.is_some_and(|p| p.as_os_str().is_empty()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "database path cannot be empty",
            ));
        }
        if explicit_config.is_some_and(|p| p.as_os_str().is_empty()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "config path cannot be empty",
            ));
        }
        if explicit_index.is_some_and(|p| p.as_os_str().is_empty()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "index directory path cannot be empty",
            ));
        }
        let xdg = XdgPaths::from_env()
            .map_err(|e| io::Error::other(e.to_string()))?;

        let (runtime_dir, socket_file, lock_file, pid_file) =
            if let Some(sock) = explicit_socket {
                let abs_sock = if sock.is_absolute() {
                    sock.to_path_buf()
                } else {
                    std::env::current_dir()?.join(sock)
                };
                let dir = abs_sock
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("/"))
                    .to_path_buf();
                (
                    dir.clone(),
                    abs_sock,
                    dir.join("nnusd.lock"),
                    dir.join("nnusd.pid"),
                )
            } else if let Some(rt) = &xdg.runtime {
                (
                    rt.root.clone(),
                    rt.socket_file.clone(),
                    rt.lock_file.clone(),
                    rt.pid_file.clone(),
                )
            } else {
                let run_dir = xdg.state_dir.join("run");
                (
                    run_dir.clone(),
                    run_dir.join("nnusd.sock"),
                    run_dir.join("nnusd.lock"),
                    run_dir.join("nnusd.pid"),
                )
            };

        let meta_db_file =
            explicit_db.map(Path::to_path_buf).unwrap_or(xdg.meta_db);
        let config_file = explicit_config
            .map(Path::to_path_buf)
            .unwrap_or(xdg.config_file);
        let (cache_pack_dir, persistent_dir, derived_index_dir) =
            if let Some(db) = explicit_db {
                let base = db
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                (
                    base.join("cache"),
                    base.join("persistent"),
                    base.join("index"),
                )
            } else {
                (
                    xdg.cache_pack_dir,
                    xdg.persistent_dir,
                    xdg.index_dir,
                )
            };
        let index_dir = explicit_index
            .map(Path::to_path_buf)
            .unwrap_or(derived_index_dir);

        // Staging bypass is ONLY allowed under a real tmpfs
        // directory guarded by this daemon's own `InstanceLock`.
        // When `--socket` is explicit, isolate `stage/` beside the
        // explicit socket so secondary instances never sweep or
        // collide with the primary daemon's stage directory.  Never
        // fall back to `/tmp` (non-tmpfs returns `(None, None)`).
        let (stage_root, stage_global_quota_bytes) =
            if explicit_socket.is_some() {
                match &xdg.runtime {
                    Some(_) => {
                        probe_tmpfs_stage(&runtime_dir.join("stage"))
                    }
                    None => (None, None),
                }
            } else {
                match &xdg.runtime {
                    Some(rt) => probe_tmpfs_stage(&rt.stage_dir),
                    None => (None, None),
                }
            };

        Ok(Self {
            runtime_dir,
            socket_file,
            lock_file,
            pid_file,
            meta_db_file,
            config_file,
            cache_pack_dir,
            persistent_dir,
            index_dir,
            stage_root,
            stage_global_quota_bytes,
            stage_session_quota_override,
        })
    }
}

/// Exclusive `flock` guard keeping a single `nnusd` per runtime dir.
#[derive(Debug)]
pub(crate) struct InstanceLock {
    _file: File,
    pid_file: PathBuf,
    socket_file: PathBuf,
}

impl InstanceLock {
    /// Create runtime directory (`0700`), acquire an exclusive
    /// non-blocking `flock`, and write the current PID.
    pub(crate) fn acquire(paths: &DaemonPaths) -> io::Result<Self> {
        ensure_private_dir(&paths.runtime_dir)?;

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .mode(0o600)
            .open(&paths.lock_file)?;

        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!(
                        "another nnusd instance holds {}",
                        paths.lock_file.display()
                    ),
                ));
            }
            Err(fs::TryLockError::Error(err)) => return Err(err),
        }

        if let Some(stage_root) = &paths.stage_root {
            ensure_private_dir(stage_root)?;
        }

        let mut pid = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&paths.pid_file)?;
        writeln!(pid, "{}", std::process::id())?;

        // Safe to remove stale socket because we hold `flock`.
        if paths.socket_file.exists() {
            fs::remove_file(&paths.socket_file)?;
        }

        Ok(Self {
            _file: file,
            pid_file: paths.pid_file.clone(),
            socket_file: paths.socket_file.clone(),
        })
    }
}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_file);
        let _ = fs::remove_file(&self.pid_file);
    }
}

/// Create `dir` (and parents) and restrict its mode to `0700`.
pub(crate) fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    if dir.as_os_str().is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "directory path cannot be empty",
        ));
    }
    fs::create_dir_all(dir)?;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = Some(path);
    while let Some(candidate) = cur {
        if candidate.exists() {
            return Some(candidate.to_path_buf());
        }
        cur = candidate.parent();
    }
    None
}

fn probe_tmpfs_stage(
    stage_dir: &Path,
) -> (Option<PathBuf>, Option<u64>) {
    let Some(probed) = nearest_existing_ancestor(stage_dir) else {
        return (None, None);
    };
    #[cfg(target_os = "linux")]
    {
        match linux::statfs_tmpfs_quota(&probed) {
            Some(quota) => {
                (Some(stage_dir.to_path_buf()), Some(quota))
            }
            None => (None, None),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = probed;
        (None, None)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    pub(super) fn statfs_tmpfs_quota(path: &Path) -> Option<u64> {
        let c_path =
            CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut buf = MaybeUninit::<libc::statfs>::uninit();
        #[expect(
            unsafe_code,
            reason = "Linux statfs syscall for tmpfs and quota probe"
        )]
        let rc = unsafe {
            // SAFETY: `c_path` is a valid NUL-terminated path and
            // `buf` points to writable `statfs` storage.
            libc::statfs(c_path.as_ptr(), buf.as_mut_ptr())
        };
        if rc != 0 {
            return None;
        }
        #[expect(
            unsafe_code,
            reason = "statfs succeeded so buffer is initialized"
        )]
        let stat = unsafe {
            // SAFETY: `libc::statfs` returned 0; `buf` is init.
            buf.assume_init()
        };
        if stat.f_type != libc::TMPFS_MAGIC {
            return None;
        }
        let bsize = u64::try_from(stat.f_bsize).ok()?;
        let total = stat.f_blocks.checked_mul(bsize)?;
        Some(total / 10)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_socket_isolates_stage_dir_beside_socket() {
        let sock = PathBuf::from("/tmp/nnus-rt-iso-test/nnusd.sock");
        let Ok(paths) =
            DaemonPaths::resolve(Some(&sock), None, None, None, None)
        else {
            return;
        };
        assert_eq!(
            paths.runtime_dir,
            PathBuf::from("/tmp/nnus-rt-iso-test")
        );
        // If `/tmp` is non-tmpfs (e.g. btrfs), stage_root must be
        // `None`; if `/tmp` is tmpfs, it must stay beside `--socket`
        // and never point at `$XDG_RUNTIME_DIR/nnus/stage`.
        if let Some(root) = paths.stage_root {
            assert_eq!(
                root,
                PathBuf::from("/tmp/nnus-rt-iso-test/stage")
            );
        }

        // Relative `--socket` must always absolutize `runtime_dir`,
        // `socket_file`, and `stage_root` (when on tmpfs).
        let rel = Path::new("nnus-rel-sub/nnusd.sock");
        let Ok(rel_paths) =
            DaemonPaths::resolve(Some(rel), None, None, None, None)
        else {
            return;
        };
        assert!(rel_paths.socket_file.is_absolute());
        assert!(rel_paths.runtime_dir.is_absolute());
        if let Some(root) = rel_paths.stage_root {
            assert!(root.is_absolute());
        }
    }

    #[test]
    fn resolve_and_private_dir_reject_empty_paths() {
        let e1 = DaemonPaths::resolve(
            Some(Path::new("")),
            None,
            None,
            None,
            None,
        );
        assert!(e1.is_err());
        let e2 = DaemonPaths::resolve(
            None,
            Some(Path::new("")),
            None,
            None,
            None,
        );
        assert!(e2.is_err());
        let e3 = DaemonPaths::resolve(
            None,
            None,
            Some(Path::new("")),
            None,
            None,
        );
        assert!(e3.is_err());
        let e4 = DaemonPaths::resolve(
            None,
            None,
            None,
            Some(Path::new("")),
            None,
        );
        assert!(e4.is_err());
        let e5 = ensure_private_dir(Path::new(""));
        assert!(e5.is_err());
    }
}
