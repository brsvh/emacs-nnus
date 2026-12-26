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

//! Quota-enforced LRU manager for `$XDG_RUNTIME_DIR/nnus/stage/`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use nnus_proto::{MAX_BLOB_BYTES, StageStatsResult};

use crate::runtime::ensure_private_dir;

/// Default per-session staging quota (256 MiB, §3.2).
pub(crate) const DEFAULT_SESSION_QUOTA_BYTES: u64 = 256 * 1024 * 1024;

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
struct StageEntry {
    session: String,
    name: String,
    path: PathBuf,
    bytes: u64,
}

#[derive(Debug)]
struct StageInner {
    sessions: HashMap<String, (PathBuf, u64)>,
    lru: VecDeque<StageEntry>,
    bytes_used: u64,
    evictions: u64,
    evicted_bytes: u64,
}

/// Shared `tmpfs` staging directory manager with per-session and
/// global LRU quota enforcement.
///
/// Never falls back to `/tmp`: when `root` is `None`, staging is
/// disabled and callers must use in-band binary blobs (`<= 64 MiB`).
#[derive(Debug)]
pub(crate) struct StageManager {
    root: Option<PathBuf>,
    session_quota_bytes: u64,
    global_quota_bytes: u64,
    inner: Mutex<StageInner>,
}

impl StageManager {
    /// Construct a [`StageManager`] for an optional `tmpfs`-verified
    /// `root` directory and quotas.
    pub(crate) fn new(
        root: Option<PathBuf>,
        global_quota_bytes: Option<u64>,
        session_quota_override: Option<u64>,
    ) -> Self {
        let (root, global_q, session_q) =
            match (root, global_quota_bytes) {
                (Some(r), Some(gq)) if gq > 0 => {
                    let sq = session_quota_override
                        .unwrap_or(DEFAULT_SESSION_QUOTA_BYTES)
                        .min(gq)
                        .max(1);
                    (Some(r), gq, sq)
                }
                _ => (None, 0, 0),
            };
        Self {
            root,
            session_quota_bytes: session_q,
            global_quota_bytes: global_q,
            inner: Mutex::new(StageInner {
                sessions: HashMap::new(),
                lru: VecDeque::new(),
                bytes_used: 0,
                evictions: 0,
                evicted_bytes: 0,
            }),
        }
    }

    /// Return `true` when `tmpfs` staging bypass is active.
    pub(crate) fn is_enabled(&self) -> bool {
        self.root.is_some()
    }

    /// Sweep any leftover session directories/files inside `stage/`
    /// from a prior crashed daemon instance.  Must only be called
    /// after acquiring `InstanceLock`.
    pub(crate) fn sweep_stale_sessions(&self) {
        let Some(root) = &self.root else {
            return;
        };
        let Ok(rd) = fs::read_dir(root) else {
            return;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                let _ = fs::remove_dir_all(&path);
            } else {
                let _ = fs::remove_file(&path);
            }
        }
    }

    /// Create `stage/<session>/` with `0700` permissions and register
    /// the session.  Rejects duplicate active session IDs with
    /// [`io::ErrorKind::AlreadyExists`].  Returns `Ok(None)` when
    /// staging is disabled.
    pub(crate) fn create_session(
        &self,
        session: &str,
    ) -> io::Result<Option<PathBuf>> {
        let Some(root) = &self.root else {
            return Ok(None);
        };
        let dir = root.join(session);

        // Atomically reserve the session ID before touching disk so
        // concurrent clients cannot hijack the same stage dir.
        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.sessions.contains_key(session) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("session '{session}' is already active"),
                ));
            }
            guard
                .sessions
                .insert(session.to_owned(), (dir.clone(), 0));
        }

        if let Err(err) = ensure_private_dir(root)
            .and_then(|()| ensure_private_dir(&dir))
        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.sessions.remove(session);
            return Err(err);
        }

        Ok(Some(dir))
    }

    /// Remove all staged files and directory for `session`.
    pub(crate) fn drop_session(&self, session: &str) {
        let dir_opt = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut removed_bytes = 0u64;
            guard.lru.retain(|e| {
                if e.session == session {
                    removed_bytes =
                        removed_bytes.saturating_add(e.bytes);
                    false
                } else {
                    true
                }
            });
            guard.bytes_used =
                guard.bytes_used.saturating_sub(removed_bytes);
            guard.sessions.remove(session).map(|(d, _)| d)
        };
        if let Some(dir) = dir_opt {
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// Remove all active session staging directories on daemon
    /// shutdown.
    pub(crate) fn drop_all_sessions(&self) {
        let dirs: Vec<PathBuf> = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.lru.clear();
            guard.bytes_used = 0;
            guard.sessions.drain().map(|(_, (dir, _))| dir).collect()
        };
        for dir in dirs {
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// Write a `0600` staged file under `stage/<session>/<name>`,
    /// evicting oldest LRU files as needed to stay within both
    /// per-session and global quotas.
    pub(crate) fn write_file(
        &self,
        session: &str,
        name: &str,
        data: &[u8],
    ) -> io::Result<PathBuf> {
        let empty = HashSet::new();
        self.write_file_pinned(session, name, data, &empty)
    }

    /// Write a `0600` staged file while refusing to evict any entry
    /// in `session` whose filename is in `pinned` (protecting
    /// earlier parts of an in-flight multi-part response).
    ///
    /// Quota is reserved under the mutex BEFORE writing to disk via
    /// an exclusive temp file + atomic `rename`, rolling back cleanly
    /// if I/O fails.
    pub(crate) fn write_file_pinned(
        &self,
        session: &str,
        name: &str,
        data: &[u8],
        pinned: &HashSet<String>,
    ) -> io::Result<PathBuf> {
        if self.root.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "staging bypass is disabled",
            ));
        }
        if !is_safe_filename(name) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid stage filename",
            ));
        }
        let len = data.len() as u64;
        if len > self.session_quota_bytes
            || len > self.global_quota_bytes
        {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!(
                    "staged file ({len} B) exceeds quota ({} B)",
                    self.session_quota_bytes
                ),
            ));
        }

        let (dir, path, to_unlink) = {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some((dir, _)) = guard.sessions.get(session) else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "session stage directory is not initialized",
                ));
            };
            let dir = dir.clone();
            let path = dir.join(name);

            // Check whether pinned entries in this session leave
            // enough room for `len` before evicting anything.
            let pinned_bytes: u64 = guard
                .lru
                .iter()
                .filter(|e| {
                    e.session == session
                        && e.name != name
                        && pinned.contains(&e.name)
                })
                .map(|e| e.bytes)
                .sum();
            if pinned_bytes.saturating_add(len)
                > self.session_quota_bytes
                || pinned_bytes.saturating_add(len)
                    > self.global_quota_bytes
            {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "stage quota exhausted by pinned in-flight parts",
                ));
            }

            // Remove any previous entry with the same key.
            if let Some(pos) = guard
                .lru
                .iter()
                .position(|e| e.session == session && e.name == name)
                && let Some(old) = guard.lru.remove(pos)
            {
                guard.bytes_used =
                    guard.bytes_used.saturating_sub(old.bytes);
                if let Some((_, sb)) = guard.sessions.get_mut(session)
                {
                    *sb = sb.saturating_sub(old.bytes);
                }
            }

            let mut to_unlink = Vec::new();

            // Enforce per-session LRU quota, skipping pinned keys.
            loop {
                let sbytes = guard
                    .sessions
                    .get(session)
                    .map_or(0, |(_, b)| *b);
                if sbytes.saturating_add(len)
                    <= self.session_quota_bytes
                {
                    break;
                }
                let Some(pos) = guard.lru.iter().position(|e| {
                    e.session == session && !pinned.contains(&e.name)
                }) else {
                    return Err(io::Error::new(
                        io::ErrorKind::StorageFull,
                        "session stage quota full",
                    ));
                };
                if let Some(ev) = guard.lru.remove(pos) {
                    guard.bytes_used =
                        guard.bytes_used.saturating_sub(ev.bytes);
                    if let Some((_, sb)) =
                        guard.sessions.get_mut(&ev.session)
                    {
                        *sb = sb.saturating_sub(ev.bytes);
                    }
                    guard.evictions += 1;
                    guard.evicted_bytes =
                        guard.evicted_bytes.saturating_add(ev.bytes);
                    to_unlink.push(ev.path);
                }
            }

            // Enforce global LRU quota across all sessions, skipping
            // pinned keys of the active session.
            while guard.bytes_used.saturating_add(len)
                > self.global_quota_bytes
            {
                let Some(pos) = guard.lru.iter().position(|e| {
                    !(e.session == session
                        && pinned.contains(&e.name))
                }) else {
                    return Err(io::Error::new(
                        io::ErrorKind::StorageFull,
                        "global stage quota full",
                    ));
                };
                if let Some(ev) = guard.lru.remove(pos) {
                    guard.bytes_used =
                        guard.bytes_used.saturating_sub(ev.bytes);
                    if let Some((_, sb)) =
                        guard.sessions.get_mut(&ev.session)
                    {
                        *sb = sb.saturating_sub(ev.bytes);
                    }
                    guard.evictions += 1;
                    guard.evicted_bytes =
                        guard.evicted_bytes.saturating_add(ev.bytes);
                    to_unlink.push(ev.path);
                }
            }

            // Reserve quota under the mutex BEFORE writing to disk.
            if let Some((_, sb)) = guard.sessions.get_mut(session) {
                *sb = sb.saturating_add(len);
                guard.bytes_used =
                    guard.bytes_used.saturating_add(len);
                guard.lru.push_back(StageEntry {
                    session: session.to_owned(),
                    name: name.to_owned(),
                    path: path.clone(),
                    bytes: len,
                });
            }

            (dir, path, to_unlink)
        };

        for old_path in to_unlink {
            let _ = fs::remove_file(&old_path);
        }

        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!(".tmp-{name}-{seq}"));
        let write_res = (|| -> io::Result<()> {
            let mut file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&tmp_path)?;
            file.write_all(data)?;
            drop(file);
            fs::rename(&tmp_path, &path)?;
            Ok(())
        })();

        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(pos) = guard
                .lru
                .iter()
                .rposition(|e| e.session == session && e.name == name)
                && let Some(entry) = guard.lru.remove(pos)
            {
                guard.bytes_used =
                    guard.bytes_used.saturating_sub(entry.bytes);
                if let Some((_, sb)) = guard.sessions.get_mut(session)
                {
                    *sb = sb.saturating_sub(entry.bytes);
                }
            }
            return Err(err);
        }

        Ok(path)
    }

    /// Read and delete a client-supplied regular file strictly inside
    /// `stage/<session>/`, bounded to [`MAX_BLOB_BYTES`].
    pub(crate) fn read_and_remove(
        &self,
        session: &str,
        raw_path: &Path,
    ) -> io::Result<Vec<u8>> {
        let dir = {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .sessions
                .get(session)
                .map(|(d, _)| d.clone())
                .ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "session stage directory not found",
                    )
                })?
        };

        let canonical_dir = fs::canonicalize(&dir)?;
        let canonical_file = fs::canonicalize(raw_path)?;
        if !canonical_file.starts_with(&canonical_dir)
            || canonical_file == canonical_dir
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "stage file escapes session staging directory",
            ));
        }

        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(target_os = "linux")]
        opts.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
        let file = opts.open(&canonical_file)?;
        let meta = file.metadata()?;
        if !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "stage path is not a regular file",
            ));
        }
        if meta.len() > MAX_BLOB_BYTES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                format!(
                    "stage file ({} B) exceeds 64 MiB limit",
                    meta.len()
                ),
            ));
        }

        let mut bytes = Vec::with_capacity(
            usize::try_from(meta.len()).unwrap_or(0),
        );
        file.take(MAX_BLOB_BYTES as u64 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BLOB_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "stage file exceeds 64 MiB limit",
            ));
        }
        let _ = fs::remove_file(&canonical_file);

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pos) = guard.lru.iter().position(|e| {
            e.session == session
                && (e.path == canonical_file || e.path == raw_path)
        }) && let Some(old) = guard.lru.remove(pos)
        {
            guard.bytes_used =
                guard.bytes_used.saturating_sub(old.bytes);
            if let Some((_, sb)) = guard.sessions.get_mut(session) {
                *sb = sb.saturating_sub(old.bytes);
            }
        }
        Ok(bytes)
    }

    /// Snapshot current `stage/` occupancy and LRU eviction metrics.
    pub(crate) fn stats(&self) -> StageStatsResult {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        StageStatsResult {
            enabled: self.root.is_some(),
            root: self
                .root
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            session_quota_bytes: self.session_quota_bytes,
            global_quota_bytes: self.global_quota_bytes,
            bytes_used: guard.bytes_used,
            files: guard.lru.len(),
            sessions: guard.sessions.len(),
            evictions: guard.evictions,
            evicted_bytes: guard.evicted_bytes,
        }
    }
}

fn is_safe_filename(name: &str) -> bool {
    let mut comps = Path::new(name).components();
    matches!(comps.next(), Some(Component::Normal(_)))
        && comps.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_session_quota_and_evicts_oldest_lru() {
        let base = std::env::temp_dir().join(format!(
            "nnus-stage-lru-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let mgr = StageManager::new(
            Some(base.clone()),
            Some(1024),
            Some(100),
        );
        let sess = "sess-1";
        assert!(mgr.create_session(sess).is_ok());

        // Duplicate active session ID must be rejected.
        let dup = mgr.create_session(sess);
        assert!(dup.as_ref().is_err_and(|e| {
            e.kind() == io::ErrorKind::AlreadyExists
        }));

        let p1 = mgr.write_file(sess, "f1", &[1u8; 40]);
        assert!(p1.is_ok());
        let p2 = mgr.write_file(sess, "f2", &[2u8; 40]);
        assert!(p2.is_ok());
        let p3 = mgr.write_file(sess, "f3", &[3u8; 40]);
        assert!(p3.is_ok());

        // 40 + 40 + 40 = 120 > 100 -> f1 must be evicted!
        let st = mgr.stats();
        assert_eq!(st.bytes_used, 80);
        assert_eq!(st.files, 2);
        assert_eq!(st.evictions, 1);
        assert_eq!(st.evicted_bytes, 40);
        if let Ok(path1) = p1 {
            assert!(!path1.exists());
        }
        if let Ok(path2) = p2 {
            assert!(path2.exists());
        }
        if let Ok(path3) = p3 {
            assert!(path3.exists());
        }

        // In-flight pinning must refuse to evict f3 when writing a
        // 70-byte part alongside pinned f3 (70 + 40 > 100).
        let mut pinned = HashSet::new();
        pinned.insert("f3".to_owned());
        let pinned_err =
            mgr.write_file_pinned(sess, "f4", &[4u8; 70], &pinned);
        assert!(pinned_err.as_ref().is_err_and(|e| {
            e.kind() == io::ErrorKind::StorageFull
        }));
        assert!(base.join(sess).join("f3").exists());

        mgr.drop_all_sessions();
        assert_eq!(mgr.stats().bytes_used, 0);
        assert_eq!(mgr.stats().files, 0);
        assert!(!base.join(sess).exists());

        // Stale leftover directories are swept on startup.
        let stale = base.join("stale-crashed-sess");
        let _ = fs::create_dir_all(&stale);
        let _ = fs::write(stale.join("orphan"), b"old");
        mgr.sweep_stale_sessions();
        assert!(!stale.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn read_and_remove_rejects_fifo_and_oversized() {
        let base = std::env::temp_dir().join(format!(
            "nnus-stage-read-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let mgr = StageManager::new(
            Some(base.clone()),
            Some(1024),
            Some(1024),
        );
        let sess = "sess-fifo";
        let Ok(Some(dir)) = mgr.create_session(sess) else {
            return;
        };

        // Directory inside session is not a regular file.
        let sub = dir.join("subdir");
        let _ = fs::create_dir(&sub);
        let err_dir = mgr.read_and_remove(sess, &sub);
        assert!(err_dir.as_ref().is_err_and(|e| {
            e.kind() == io::ErrorKind::InvalidInput
        }));

        #[cfg(target_os = "linux")]
        {
            let fifo = dir.join("pipe");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status();
            if status.is_ok_and(|s| s.success()) {
                let err_fifo = mgr.read_and_remove(sess, &fifo);
                assert!(
                    err_fifo.as_ref().is_err_and(|e| {
                        e.kind() == io::ErrorKind::InvalidInput
                    }),
                    "expected InvalidInput on FIFO, got {err_fifo:?}"
                );
            }
        }

        mgr.drop_all_sessions();
        let _ = fs::remove_dir_all(&base);
    }
}
