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

//! Managed local Maildir delivery (`body_storage = "maildir"`) for
//! opt-in non-`.nnpk` archive and server body storage.

use std::path::{Path, PathBuf};

use nnus_core::now_unix_secs;
use nnus_maildir::{
    MaildirFlags, deliver_cross_folder, stat_folder_mtimes,
};
use nnus_store::{ArticleTransferMarks, AttachMaildirEntry};

use crate::SyncError;

/// Compute the deterministic filesystem directory for a managed
/// Maildir folder under `<data_dir>/maildir/<server>/<group>`.
///
/// Rejects path-traversal segments and maps `/` separators into
/// clean nested subdirectories.
///
/// # Errors
///
/// Returns [`SyncError::InvalidArg`] if `server_name` or
/// `group_name` is empty or contains invalid path segments.
pub fn managed_maildir_folder_path(
    data_dir: &Path,
    server_name: &str,
    group_name: &str,
) -> Result<PathBuf, SyncError> {
    let srv = sanitize_segment(server_name, "server")?;
    let mut path = data_dir.join("maildir").join(srv);
    let trimmed = group_name.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Err(SyncError::InvalidArg(
            "managed maildir group name cannot be empty".to_owned(),
        ));
    }
    for seg in trimmed.split('/') {
        path.push(sanitize_segment(seg, "group")?);
    }
    Ok(path)
}

fn sanitize_segment<'a>(
    seg: &'a str,
    kind: &str,
) -> Result<&'a str, SyncError> {
    let s = seg.trim();
    if s.is_empty()
        || s == "."
        || s == ".."
        || s.contains('\\')
        || s.contains('\0')
        || s.chars().any(char::is_control)
    {
        return Err(SyncError::InvalidArg(format!(
            "invalid {kind} path segment '{seg}'"
        )));
    }
    Ok(s)
}

/// Convert [`ArticleTransferMarks`] into standard Maildir flags.
#[must_use]
pub(crate) fn transfer_marks_to_maildir_flags(
    marks: ArticleTransferMarks,
) -> MaildirFlags {
    MaildirFlags {
        seen: marks.read,
        flagged: marks.ticked,
        replied: marks.replied,
        passed: marks.forwarded,
        ..Default::default()
    }
}

/// Deliver `raw` RFC 5322 bytes atomically (`tmp/ -> fdatasync ->
/// cur/`) into a managed Maildir folder under
/// `<data_dir>/maildir/<server_name>/<group_name>` and return an
/// [`AttachMaildirEntry`] ready for transactional SQLite commit.
///
/// Stores the absolute folder path in `rel_path` so
/// [`crate::BodyResolver`] and `nnus-index` read managed bodies
/// directly without modifying `server.config`.
///
/// # Errors
///
/// Returns [`SyncError`] on invalid path or filesystem I/O failure.
pub fn deliver_to_managed_maildir(
    data_dir: &Path,
    server_name: &str,
    group_name: &str,
    marks: ArticleTransferMarks,
    raw: &[u8],
) -> Result<AttachMaildirEntry, SyncError> {
    let folder_path = managed_maildir_folder_path(
        data_dir,
        server_name,
        group_name,
    )?;
    let flags = transfer_marks_to_maildir_flags(marks);
    let written = deliver_cross_folder(&folder_path, &flags, raw)?;
    let mtimes = stat_folder_mtimes(&folder_path)?;
    Ok(AttachMaildirEntry {
        subdir: written.subdir.as_str().to_owned(),
        filename: written.filename,
        base_prefix: written.base_prefix,
        uid: written.uid.and_then(|u| i64::try_from(u).ok()),
        disk_flags: written.disk_flags,
        size: written.size,
        mtime_ns: written.mtime_ns,
        rel_path: folder_path.display().to_string(),
        cur_mtime_ns: mtimes.cur_mtime_ns,
        new_mtime_ns: mtimes.new_mtime_ns,
        now: now_unix_secs(),
    })
}
