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

//! Nanosecond `mtime` fast-skip and zero-`stat` directory scanning.

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::MaildirError;
use crate::filename::{MaildirSubdir, parse_filename};

/// Nanosecond modification timestamps of a folder's `cur/` and `new/`
/// directories.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FolderMtimes {
    /// Nanosecond `mtime` of `<folder>/cur`.
    pub cur_mtime_ns: i64,
    /// Nanosecond `mtime` of `<folder>/new`.
    pub new_mtime_ns: i64,
}

/// Lightweight entry yielded by [`scan_folder_names`] without issuing
/// a per-file `stat(2)` syscall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedName {
    /// Owning subdirectory (`cur` or `new`).
    pub subdir: MaildirSubdir,
    /// Complete filename inside `cur/` or `new/`.
    pub filename: String,
    /// Prefix before `:2,` preserving `,U=`/`,FMD5=`/`,S=` tokens.
    pub base_prefix: String,
    /// Optional `,U=<uid>` numeric value.
    pub uid: Option<u64>,
    /// Canonical ASCII-sorted `:2,<flags>` string (empty in `new/`).
    pub disk_flags: String,
}

/// Convert Unix metadata `mtime` + `mtime_nsec` into signed
/// nanoseconds since the Unix epoch.
#[must_use]
pub(crate) fn metadata_mtime_ns(meta: &fs::Metadata) -> i64 {
    meta.mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(meta.mtime_nsec())
}

/// Stat `<folder>/cur` and `<folder>/new` and return their nanosecond
/// modification timestamps for fast-skip comparison.
///
/// # Errors
///
/// Returns [`MaildirError::Io`] if either subdirectory cannot be
/// stat'd.
pub fn stat_folder_mtimes(
    folder_path: &Path,
) -> Result<FolderMtimes, MaildirError> {
    let cur_meta = fs::metadata(folder_path.join("cur"))?;
    let new_meta = fs::metadata(folder_path.join("new"))?;
    Ok(FolderMtimes {
        cur_mtime_ns: metadata_mtime_ns(&cur_meta),
        new_mtime_ns: metadata_mtime_ns(&new_meta),
    })
}

/// Stat a single Maildir message file and return `(size_bytes,
/// mtime_ns)`.
///
/// # Errors
///
/// Returns [`MaildirError::Io`] if `path` cannot be stat'd.
pub fn stat_file_meta(
    path: &Path,
) -> Result<(i64, i64), MaildirError> {
    let meta = fs::metadata(path)?;
    let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
    Ok((size, metadata_mtime_ns(&meta)))
}

/// Scan `cur/` and `new/` in `folder_path` using directory entries
/// only (zero per-file `stat(2)` calls), without ever moving unread
/// files out of `new/`.
///
/// # Errors
///
/// Returns [`MaildirError::Io`] if `cur/` or `new/` cannot be read.
pub fn scan_folder_names(
    folder_path: &Path,
) -> Result<(FolderMtimes, Vec<ScannedName>), MaildirError> {
    let mtimes = stat_folder_mtimes(folder_path)?;
    let mut entries = Vec::new();
    scan_subdir(folder_path, MaildirSubdir::Cur, &mut entries)?;
    scan_subdir(folder_path, MaildirSubdir::New, &mut entries)?;
    Ok((mtimes, entries))
}

fn scan_subdir(
    folder_path: &Path,
    subdir: MaildirSubdir,
    out: &mut Vec<ScannedName>,
) -> Result<(), MaildirError> {
    let dir = folder_path.join(subdir.as_str());
    for entry in fs::read_dir(&dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let os_name = entry.file_name();
        let Some(fname) = os_name.to_str() else {
            continue;
        };
        if fname.starts_with('.') {
            continue;
        }
        // `file_type()` uses `d_type` from `getdents64` on Linux
        // without issuing extra `stat(2)` calls; skip subdirectories.
        if let Ok(ft) = entry.file_type()
            && ft.is_dir()
        {
            continue;
        }
        let Ok(parsed) = parse_filename(fname) else {
            continue;
        };
        out.push(ScannedName {
            subdir,
            filename: fname.to_owned(),
            base_prefix: parsed.base_prefix,
            uid: parsed.uid,
            disk_flags: parsed.flags.canonical_string(),
        });
    }
    Ok(())
}
