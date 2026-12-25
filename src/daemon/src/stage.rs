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
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use nnus_proto::StageStatsResult;

use crate::runtime::ensure_private_dir;

/// Default per-session staging quota (256 MiB, §3.2).
pub(crate) const DEFAULT_SESSION_QUOTA_BYTES: u64 = 256 * 1024 * 1024;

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

    /// Create `stage/<session>/` with `0700` permissions and register
    /// the session.  Returns `Ok(None)` when staging is disabled.
    pub(crate) fn create_session(
        &self,
        session: &str,
    ) -> io::Result<Option<PathBuf>> {
        let Some(root) = &self.root else {
            return Ok(None);
        };
        ensure_private_dir(root)?;
        let dir = root.join(session);
        ensure_private_dir(&dir)?;

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .sessions
            .entry(session.to_owned())
            .or_insert_with(|| (dir.clone(), 0));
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

    /// Write a `0600` staged file under `stage/<session>/<name>`,
    /// evicting oldest LRU files as needed to stay within both
    /// per-session and global quotas.
    pub(crate) fn write_file(
        &self,
        session: &str,
        name: &str,
        data: &[u8],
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

        let (path, to_unlink) = {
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
            let path = dir.join(name);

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

            // Enforce per-session LRU quota.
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
                let Some(pos) = guard
                    .lru
                    .iter()
                    .position(|e| e.session == session)
                else {
                    break;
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

            // Enforce global LRU quota across all sessions.
            while guard.bytes_used.saturating_add(len)
                > self.global_quota_bytes
            {
                let Some(ev) = guard.lru.pop_front() else {
                    break;
                };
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

            (path, to_unlink)
        };

        for old_path in to_unlink {
            let _ = fs::remove_file(&old_path);
        }

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)?;
        file.write_all(data)?;

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((_, sb)) = guard.sessions.get_mut(session) {
            *sb = sb.saturating_add(len);
            guard.bytes_used = guard.bytes_used.saturating_add(len);
            guard.lru.push_back(StageEntry {
                session: session.to_owned(),
                name: name.to_owned(),
                path: path.clone(),
                bytes: len,
            });
        }
        Ok(path)
    }

    /// Read and delete a client-supplied file strictly inside
    /// `stage/<session>/`.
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
        let bytes = fs::read(&canonical_file)?;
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
        let _ = mgr.create_session(sess);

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

        mgr.drop_session(sess);
        assert_eq!(mgr.stats().bytes_used, 0);
        assert_eq!(mgr.stats().files, 0);
        let _ = fs::remove_dir_all(&base);
    }
}
