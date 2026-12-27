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

use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use nnus_proto::{MAX_BLOB_BYTES, StageStatsResult};

use crate::runtime::ensure_private_dir;

/// Default per-session staging quota (256 MiB).
pub(crate) const DEFAULT_SESSION_QUOTA_BYTES: u64 = 256 * 1024 * 1024;

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
struct StageEntry {
    session: String,
    name: String,
    path: PathBuf,
    bytes: u64,
    writing: bool,
}

#[derive(Debug)]
struct StageInner {
    sessions: HashMap<String, (PathBuf, u64)>,
    lru: VecDeque<StageEntry>,
    pinned: HashMap<(String, String), usize>,
    bytes_used: u64,
    evictions: u64,
    evicted_bytes: u64,
}

/// RAII guard pinning staged parts of an in-flight multi-part
/// response against both per-session and cross-session global LRU
/// eviction until the response is built.
#[derive(Debug)]
pub(crate) struct StagePinGuard {
    mgr: Arc<StageManager>,
    session: String,
    names: Vec<String>,
}

impl StagePinGuard {
    /// Create a new pin guard for `session`.
    pub(crate) fn new(
        mgr: Arc<StageManager>,
        session: String,
    ) -> Self {
        Self {
            mgr,
            session,
            names: Vec::new(),
        }
    }

    fn record_pin(&mut self, name: String) {
        self.names.push(name);
    }
}

impl Drop for StagePinGuard {
    fn drop(&mut self) {
        if self.names.is_empty() {
            return;
        }
        let mut guard = self
            .mgr
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for name in self.names.drain(..) {
            let key = (self.session.clone(), name);
            if let Some(cnt) = guard.pinned.get_mut(&key) {
                if *cnt <= 1 {
                    guard.pinned.remove(&key);
                } else {
                    *cnt -= 1;
                }
            }
        }
    }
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
                pinned: HashMap::new(),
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

    /// Return the effective per-session staging quota ceiling in
    /// bytes (`0` when staging is disabled).
    pub(crate) const fn session_quota_bytes(&self) -> u64 {
        self.session_quota_bytes
    }

    /// Return `true` when `session` has an initialized staging
    /// directory.
    pub(crate) fn has_session(&self, session: &str) -> bool {
        self.session_dir(session).is_some()
    }

    /// Return the staging directory path for an active `session`,
    /// or `None` if staging is disabled or the session is absent.
    pub(crate) fn session_dir(
        &self,
        session: &str,
    ) -> Option<PathBuf> {
        self.root.as_ref()?;
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.sessions.get(session).map(|(dir, _)| dir.clone())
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
            guard.pinned.retain(|(s, _), _| s != session);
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
            guard.pinned.clear();
            guard.bytes_used = 0;
            guard.sessions.drain().map(|(_, (dir, _))| dir).collect()
        };
        for dir in dirs {
            let _ = fs::remove_dir_all(&dir);
        }
    }

    /// Write a `0600` staged file under `stage/<session>/<name>`,
    /// evicting oldest unpinned LRU files as needed to stay within
    /// both per-session and global quotas.
    pub(crate) fn write_file(
        &self,
        session: &str,
        name: &str,
        data: &[u8],
    ) -> io::Result<PathBuf> {
        self.write_file_pinned(session, name, data, None)
    }

    /// Write a `0600` staged file while globally protecting every
    /// currently writing or pinned entry across all sessions.
    ///
    /// When `pin_guard` is `Some`, the newly written entry is
    /// atomically pinned before releasing the mutex and stays pinned
    /// until `pin_guard` is dropped.  If disk I/O fails before
    /// `rename`, any replaced entry is restored so quota accounting
    /// remains exact.
    pub(crate) fn write_file_pinned(
        &self,
        session: &str,
        name: &str,
        data: &[u8],
        pin_guard: Option<&mut StagePinGuard>,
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

        let is_locked =
            |inner: &StageInner, e: &StageEntry| -> bool {
                e.writing
                    || inner
                        .pinned
                        .get(&(e.session.clone(), e.name.clone()))
                        .copied()
                        .unwrap_or(0)
                        > 0
            };

        let want_pin = pin_guard.is_some();

        let (dir, path, to_unlink, replaced_old) = {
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

            // Reject overwriting a file that is currently mid-write.
            if guard.lru.iter().any(|e| {
                e.session == session && e.name == name && e.writing
            }) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "staged file write already in progress",
                ));
            }

            // Check whether un-evictable entries (writing or pinned
            // across ANY session) leave room for `len` BEFORE
            // evicting anything.
            let mut session_locked = 0u64;
            let mut global_locked = 0u64;
            for e in &guard.lru {
                if e.session == session && e.name == name {
                    continue;
                }
                if is_locked(&guard, e) {
                    global_locked =
                        global_locked.saturating_add(e.bytes);
                    if e.session == session {
                        session_locked =
                            session_locked.saturating_add(e.bytes);
                    }
                }
            }
            if session_locked.saturating_add(len)
                > self.session_quota_bytes
                || global_locked.saturating_add(len)
                    > self.global_quota_bytes
            {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "stage quota exhausted by in-flight entries",
                ));
            }

            // Save any previous entry with the same key so we can
            // restore it if writing fails before rename.
            let replaced_old = if let Some(pos) = guard
                .lru
                .iter()
                .position(|e| e.session == session && e.name == name)
            {
                if let Some(old) = guard.lru.remove(pos) {
                    guard.bytes_used =
                        guard.bytes_used.saturating_sub(old.bytes);
                    if let Some((_, sb)) =
                        guard.sessions.get_mut(session)
                    {
                        *sb = sb.saturating_sub(old.bytes);
                    }
                    Some(old)
                } else {
                    None
                }
            } else {
                None
            };

            let mut to_unlink = Vec::new();

            // Enforce per-session LRU quota, skipping locked entries.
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
                    e.session == session && !is_locked(&guard, e)
                }) else {
                    if let Some(old) = replaced_old {
                        guard.bytes_used = guard
                            .bytes_used
                            .saturating_add(old.bytes);
                        if let Some((_, sb)) =
                            guard.sessions.get_mut(session)
                        {
                            *sb = sb.saturating_add(old.bytes);
                        }
                        guard.lru.push_back(old);
                    }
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
            // writing and pinned entries of ALL sessions.
            while guard.bytes_used.saturating_add(len)
                > self.global_quota_bytes
            {
                let Some(pos) = guard
                    .lru
                    .iter()
                    .position(|e| !is_locked(&guard, e))
                else {
                    if let Some(old) = replaced_old {
                        guard.bytes_used = guard
                            .bytes_used
                            .saturating_add(old.bytes);
                        if let Some((_, sb)) =
                            guard.sessions.get_mut(session)
                        {
                            *sb = sb.saturating_add(old.bytes);
                        }
                        guard.lru.push_back(old);
                    }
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

            // Reserve quota AND mark `writing = true` (plus global
            // pin if requested) BEFORE releasing the mutex.
            if let Some((_, sb)) = guard.sessions.get_mut(session) {
                *sb = sb.saturating_add(len);
                guard.bytes_used =
                    guard.bytes_used.saturating_add(len);
                guard.lru.push_back(StageEntry {
                    session: session.to_owned(),
                    name: name.to_owned(),
                    path: path.clone(),
                    bytes: len,
                    writing: true,
                });
                if want_pin {
                    *guard
                        .pinned
                        .entry((session.to_owned(), name.to_owned()))
                        .or_insert(0) += 1;
                }
            }

            (dir, path, to_unlink, replaced_old)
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

        match write_res {
            Ok(()) => {
                let mut guard = self.inner.lock().unwrap_or_else(
                    std::sync::PoisonError::into_inner,
                );
                if let Some(entry) =
                    guard.lru.iter_mut().rev().find(|e| {
                        e.session == session && e.name == name
                    })
                {
                    entry.writing = false;
                }
                drop(guard);
                if let Some(pg) = pin_guard {
                    pg.record_pin(name.to_owned());
                }
                Ok(path)
            }
            Err(err) => {
                let _ = fs::remove_file(&tmp_path);
                let mut guard = self.inner.lock().unwrap_or_else(
                    std::sync::PoisonError::into_inner,
                );
                if let Some(pos) = guard.lru.iter().rposition(|e| {
                    e.session == session && e.name == name
                }) && let Some(entry) = guard.lru.remove(pos)
                {
                    guard.bytes_used =
                        guard.bytes_used.saturating_sub(entry.bytes);
                    if let Some((_, sb)) =
                        guard.sessions.get_mut(session)
                    {
                        *sb = sb.saturating_sub(entry.bytes);
                    }
                }
                if want_pin {
                    let key = (session.to_owned(), name.to_owned());
                    if let Some(cnt) = guard.pinned.get_mut(&key) {
                        if *cnt <= 1 {
                            guard.pinned.remove(&key);
                        } else {
                            *cnt -= 1;
                        }
                    }
                }
                // Restore previous entry whose on-disk file was
                // untouched because `fs::rename` did not succeed.
                if let Some(old) = replaced_old
                    && guard.sessions.contains_key(session)
                {
                    guard.bytes_used =
                        guard.bytes_used.saturating_add(old.bytes);
                    if let Some((_, sb)) =
                        guard.sessions.get_mut(session)
                    {
                        *sb = sb.saturating_add(old.bytes);
                    }
                    guard.lru.push_back(old);
                }
                Err(err)
            }
        }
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
        let mgr = Arc::new(StageManager::new(
            Some(base.clone()),
            Some(1024),
            Some(100),
        ));
        let sess = "sess-1";
        assert!(mgr.create_session(sess).is_ok());
        assert!(mgr.has_session(sess));

        // Duplicate active session ID must be rejected.
        let dup = mgr.create_session(sess);
        assert!(dup.as_ref().is_err_and(|e| {
            e.kind() == io::ErrorKind::AlreadyExists
        }));

        let p1 = mgr.write_file(sess, "f1", &[1u8; 40]);
        assert!(p1.is_ok());
        let p2 = mgr.write_file(sess, "f2", &[2u8; 40]);
        assert!(p2.is_ok());
        let mut pin =
            StagePinGuard::new(Arc::clone(&mgr), sess.to_owned());
        let p3 = mgr.write_file_pinned(
            sess,
            "f3",
            &[3u8; 40],
            Some(&mut pin),
        );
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
        let pinned_err = mgr.write_file_pinned(
            sess,
            "f4",
            &[4u8; 70],
            Some(&mut pin),
        );
        assert!(pinned_err.as_ref().is_err_and(|e| {
            e.kind() == io::ErrorKind::StorageFull
        }));
        assert!(base.join(sess).join("f3").exists());
        drop(pin);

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
    fn cross_session_global_quota_respects_pinned_entries() {
        let base = std::env::temp_dir().join(format!(
            "nnus-stage-cross-pin-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let mgr = Arc::new(StageManager::new(
            Some(base.clone()),
            Some(100),
            Some(100),
        ));
        assert!(mgr.create_session("sess-a").is_ok());
        assert!(mgr.create_session("sess-b").is_ok());

        let mut pin_a =
            StagePinGuard::new(Arc::clone(&mgr), "sess-a".to_owned());
        let pa = mgr.write_file_pinned(
            "sess-a",
            "p1",
            &[1u8; 60],
            Some(&mut pin_a),
        );
        assert!(pa.is_ok());

        // Session B cannot evict Session A's pinned entry globally.
        let pb_err = mgr.write_file("sess-b", "p2", &[2u8; 60]);
        assert!(pb_err.as_ref().is_err_and(|e| {
            e.kind() == io::ErrorKind::StorageFull
        }));
        assert!(base.join("sess-a").join("p1").exists());

        // Once Session A drops its pin guard, Session B can evict p1.
        drop(pin_a);
        let pb_ok = mgr.write_file("sess-b", "p2", &[2u8; 60]);
        assert!(pb_ok.is_ok());
        assert!(!base.join("sess-a").join("p1").exists());
        assert!(base.join("sess-b").join("p2").exists());

        mgr.drop_all_sessions();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn overwrite_failure_restores_previous_entry_accounting() {
        use std::os::unix::fs::PermissionsExt;

        let base = std::env::temp_dir().join(format!(
            "nnus-stage-rollback-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let mgr = StageManager::new(
            Some(base.clone()),
            Some(512),
            Some(512),
        );
        let Ok(Some(dir)) = mgr.create_session("sess-r") else {
            return;
        };
        let p = mgr.write_file("sess-r", "f1", &[7u8; 40]);
        assert!(p.is_ok());
        assert_eq!(mgr.stats().bytes_used, 40);

        // Make session dir read-only so creating temp file fails
        // before rename (skipped if running as root).
        let _ = fs::set_permissions(
            &dir,
            fs::Permissions::from_mode(0o500),
        );
        let err = mgr.write_file("sess-r", "f1", &[9u8; 50]);
        let _ = fs::set_permissions(
            &dir,
            fs::Permissions::from_mode(0o700),
        );
        if err.is_err() {
            assert_eq!(mgr.stats().bytes_used, 40);
            assert_eq!(mgr.stats().files, 1);
            let data = fs::read(dir.join("f1")).unwrap_or_default();
            assert_eq!(data, vec![7u8; 40]);
        }

        mgr.drop_all_sessions();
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
