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

//! Zero-`unsafe` writable Maildir primitives: token-preserving
//! same-folder flag renames, token-stripping cross-folder delivery,
//! trashed (`T`) message expunge, and folder create/rename/delete.

use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use nnus_core::MaildirLayout;

use crate::MaildirError;
use crate::discovery::DiscoveredFolder;
use crate::filename::{
    MaildirFlags, MaildirSubdir, parse_filename, strip_sync_tokens,
};
use crate::io::{
    RelocatedMessage, deliver_atomic, ensure_maildir_dirs,
    generate_unique_base,
};
use crate::scan::metadata_mtime_ns;

/// Metadata returned after a same-folder flag rename or cross-folder
/// Maildir delivery (without holding raw body bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrittenMaildirEntry {
    /// Resulting subdirectory (`cur` or `new`).
    pub subdir: MaildirSubdir,
    /// Resulting filename inside `subdir`.
    pub filename: String,
    /// Preserved or newly generated `base_prefix`.
    pub base_prefix: String,
    /// Parsed `,U=<uid>` if preserved on same-folder rename.
    pub uid: Option<u64>,
    /// Canonical `:2,<flags>` string on disk.
    pub disk_flags: String,
    /// File size in bytes.
    pub size: i64,
    /// File modification timestamp in nanoseconds.
    pub mtime_ns: i64,
}

impl From<RelocatedMessage> for WrittenMaildirEntry {
    fn from(r: RelocatedMessage) -> Self {
        Self {
            subdir: r.subdir,
            filename: r.filename,
            base_prefix: r.base_prefix,
            uid: r.uid,
            disk_flags: r.disk_flags,
            size: r.size,
            mtime_ns: r.mtime_ns,
        }
    }
}

/// Locate an existing message file at `<folder>/<subdir>/<filename>`,
/// falling back to a lock-free `base_prefix` scan across `cur/` and
/// `new/` on `ENOENT`.
fn locate_entry_path(
    folder_path: &Path,
    subdir: MaildirSubdir,
    filename: &str,
    base_prefix: &str,
) -> Result<(MaildirSubdir, String, PathBuf), MaildirError> {
    let direct = folder_path.join(subdir.as_str()).join(filename);
    if direct.exists() {
        return Ok((subdir, filename.to_owned(), direct));
    }
    for cand in [MaildirSubdir::Cur, MaildirSubdir::New] {
        let dir_path = folder_path.join(cand.as_str());
        let Ok(rd) = fs::read_dir(&dir_path) else {
            continue;
        };
        for entry in rd.flatten() {
            let os = entry.file_name();
            let Some(fname) = os.to_str() else {
                continue;
            };
            if !fname.starts_with(base_prefix) {
                continue;
            }
            let Ok(parsed) = parse_filename(fname) else {
                continue;
            };
            if parsed.base_prefix == base_prefix {
                return Ok((cand, fname.to_owned(), entry.path()));
            }
        }
    }
    Err(MaildirError::EntryNotFound {
        folder: folder_path.to_path_buf(),
        filename: filename.to_owned(),
        base_prefix: base_prefix.to_owned(),
    })
}

/// Check whether a Maildir message still exists on disk under
/// `folder_path` (trying `<subdir>/<filename>` first and falling
/// back to a lock-free `base_prefix` scan across `cur/` and `new/`).
///
/// Returns `Ok(None)` if the entry is genuinely absent on disk.
/// Used by incremental folder scanning to distinguish true external
/// deletions from transient Linux `readdir`/`getdents64` skips when
/// a concurrent `rename(2)` occurs mid-scan.
///
/// # Errors
///
/// Returns [`MaildirError`] if parsing the located filename or
/// reading file metadata fails with a non-`NotFound` error.
pub fn find_entry_meta(
    folder_path: &Path,
    subdir: MaildirSubdir,
    filename: &str,
    base_prefix: &str,
) -> Result<Option<WrittenMaildirEntry>, MaildirError> {
    let (found_sub, found_name, found_path) = match locate_entry_path(
        folder_path,
        subdir,
        filename,
        base_prefix,
    ) {
        Ok(found) => found,
        Err(MaildirError::EntryNotFound { .. }) => return Ok(None),
        Err(err) => return Err(err),
    };
    let parsed = parse_filename(&found_name)?;
    let meta = match fs::metadata(&found_path) {
        Ok(m) => m,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(err) => return Err(MaildirError::Io(err)),
    };
    Ok(Some(WrittenMaildirEntry {
        subdir: found_sub,
        filename: found_name,
        base_prefix: parsed.base_prefix,
        uid: parsed.uid,
        disk_flags: parsed.flags.canonical_string(),
        size: i64::try_from(meta.len()).unwrap_or(i64::MAX),
        mtime_ns: metadata_mtime_ns(&meta),
    }))
}

/// Atomically rename a Maildir message in place inside `folder_path`
/// to apply updated standard flags (`DFPRST`) while preserving:
///
/// 1. Every third-party token before `:2,` (including `,U=<uid>`,
///    `,FMD5=<hex>`, `,S=<size>`);
/// 2. Every unknown lowercase/custom flag (`extra_flags`) currently
///    present on disk.
///
/// Messages already in `new/` remain in `new/` if the updated flags
/// are completely empty, and move to `cur/<base>:2,<flags>` only
/// when at least one flag is being written.
///
/// # Errors
///
/// Returns [`MaildirError::EntryNotFound`] if the file vanished, or
/// [`MaildirError::Io`] on rename/metadata failure.
pub fn rename_same_folder(
    folder_path: &Path,
    subdir: MaildirSubdir,
    filename: &str,
    base_prefix: &str,
    updated_std_flags: &MaildirFlags,
) -> Result<WrittenMaildirEntry, MaildirError> {
    let (cur_sub, cur_name, cur_path) = locate_entry_path(
        folder_path,
        subdir,
        filename,
        base_prefix,
    )?;
    let parsed = parse_filename(&cur_name)?;

    // Merge updated standard flags with whatever custom lowercase
    // flags are currently on disk (never dropping unknown flags).
    let mut merged = updated_std_flags.clone();
    if merged.extra_flags.is_empty() {
        merged.extra_flags = parsed.flags.extra_flags.clone();
    } else {
        let mut combined = merged.extra_flags.clone();
        combined.push_str(&parsed.flags.extra_flags);
        let reparsed = MaildirFlags::parse_str(&combined);
        merged.extra_flags = reparsed.extra_flags;
    }

    let canon = merged.canonical_string();
    let (dst_sub, dst_name) =
        if cur_sub == MaildirSubdir::New && canon.is_empty() {
            (MaildirSubdir::New, cur_name.clone())
        } else {
            (
                MaildirSubdir::Cur,
                merged.format_same_folder(&parsed.base_prefix),
            )
        };

    let dst_path = folder_path.join(dst_sub.as_str()).join(&dst_name);
    if cur_path != dst_path {
        ensure_maildir_dirs(folder_path)?;
        fs::rename(&cur_path, &dst_path)?;
    }

    let meta = fs::metadata(&dst_path)?;
    Ok(WrittenMaildirEntry {
        subdir: dst_sub,
        filename: dst_name,
        base_prefix: parsed.base_prefix,
        uid: parsed.uid,
        disk_flags: canon,
        size: i64::try_from(meta.len()).unwrap_or(i64::MAX),
        mtime_ns: metadata_mtime_ns(&meta),
    })
}

/// Deliver a message into a destination Maildir folder (cross-folder
/// move, copy, import, or managed Maildir write).
///
/// Always generates a clean base prefix stripped of any source `,U=`
/// or `,FMD5=` tokens and writes atomically via
/// `tmp/ -> fdatasync -> cur/<base>:2,<flags>`.
///
/// # Errors
///
/// Returns [`MaildirError`] on I/O or validation failure.
pub fn deliver_cross_folder(
    dest_folder: &Path,
    flags: &MaildirFlags,
    raw: &[u8],
) -> Result<WrittenMaildirEntry, MaildirError> {
    let raw_base = generate_unique_base(0);
    let clean_base = strip_sync_tokens(&raw_base);
    let fname = deliver_atomic(
        dest_folder,
        MaildirSubdir::Cur,
        &clean_base,
        flags,
        raw,
    )?;
    let path = dest_folder.join("cur").join(&fname);
    let meta = fs::metadata(&path)?;
    Ok(WrittenMaildirEntry {
        subdir: MaildirSubdir::Cur,
        filename: fname,
        base_prefix: clean_base,
        uid: None,
        disk_flags: flags.canonical_string(),
        size: i64::try_from(meta.len()).unwrap_or(i64::MAX),
        mtime_ns: metadata_mtime_ns(&meta),
    })
}

/// Unlink a single Maildir message file (relocating by `base_prefix`
/// on `ENOENT`).  Returns `Ok(false)` if the file was already gone.
///
/// # Errors
///
/// Returns [`MaildirError::Io`] on non-`NotFound` filesystem errors.
pub fn unlink_entry(
    folder_path: &Path,
    subdir: MaildirSubdir,
    filename: &str,
    base_prefix: &str,
) -> Result<bool, MaildirError> {
    let path = match locate_entry_path(
        folder_path,
        subdir,
        filename,
        base_prefix,
    ) {
        Ok((_, _, p)) => p,
        Err(MaildirError::EntryNotFound { .. }) => return Ok(false),
        Err(err) => return Err(err),
    };
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            Ok(false)
        }
        Err(err) => Err(MaildirError::Io(err)),
    }
}

/// Permanently unlink every message in `<folder>/cur/` carrying the
/// Maildir trashed (`T`) flag, returning their `base_prefix` values.
///
/// # Errors
///
/// Returns [`MaildirError::Io`] on directory read or unlink failure.
pub fn expunge_trashed(
    folder_path: &Path,
) -> Result<Vec<String>, MaildirError> {
    let cur_dir = folder_path.join("cur");
    if !cur_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut removed = Vec::new();
    for entry in fs::read_dir(&cur_dir)? {
        let entry = entry?;
        let os = entry.file_name();
        let Some(fname) = os.to_str() else {
            continue;
        };
        if fname.starts_with('.') {
            continue;
        }
        let Ok(parsed) = parse_filename(fname) else {
            continue;
        };
        if !parsed.flags.trashed {
            continue;
        }
        match fs::remove_file(entry.path()) {
            Ok(()) => removed.push(parsed.base_prefix),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(MaildirError::Io(err)),
        }
    }
    Ok(removed)
}

/// Validate a Maildir folder name and map it to a relative path
/// under `root` according to `layout`.
///
/// # Errors
///
/// Returns [`MaildirError::InvalidPath`] on empty, dotted-traversal,
/// control-char, or reserved (`cur`/`new`/`tmp`) names.
pub fn folder_rel_path(
    layout: MaildirLayout,
    folder_name: &str,
) -> Result<String, MaildirError> {
    let trimmed = folder_name.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.starts_with('.')
        || trimmed.contains("//")
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(MaildirError::InvalidPath {
            path: PathBuf::from(folder_name),
            reason: "invalid Maildir folder name".to_owned(),
        });
    }
    if trimmed.eq_ignore_ascii_case("INBOX") {
        return Ok(".".to_owned());
    }
    let segments: Vec<&str> = trimmed.split('/').collect();
    for seg in &segments {
        if seg.is_empty()
            || *seg == "."
            || *seg == ".."
            || matches!(*seg, "cur" | "new" | "tmp")
            || seg.starts_with('.')
        {
            return Err(MaildirError::InvalidPath {
                path: PathBuf::from(folder_name),
                reason: format!(
                    "reserved or invalid segment '{seg}'"
                ),
            });
        }
    }
    match layout {
        MaildirLayout::Maildirpp => {
            if segments.iter().any(|s| s.contains('.')) {
                return Err(MaildirError::InvalidPath {
                    path: PathBuf::from(folder_name),
                    reason: concat!(
                        "Maildir++ folder segments ",
                        "cannot contain '.'"
                    )
                    .to_owned(),
                });
            }
            Ok(format!(".{}", segments.join(".")))
        }
        MaildirLayout::Auto | MaildirLayout::Nested | _ => {
            Ok(segments.join("/"))
        }
    }
}

/// Create a new Maildir folder (`cur/`, `new/`, `tmp/` with mode
/// `0700`) beneath `root`.
///
/// # Errors
///
/// Returns [`MaildirError::FolderExists`] if the folder already
/// exists as a Maildir, or [`MaildirError::InvalidPath`] /
/// [`MaildirError::Io`] on validation or filesystem error.
pub fn create_folder(
    root: &Path,
    layout: MaildirLayout,
    folder_name: &str,
) -> Result<DiscoveredFolder, MaildirError> {
    let rel_path = folder_rel_path(layout, folder_name)?;
    let abs_path = if rel_path == "." {
        root.to_path_buf()
    } else {
        root.join(&rel_path)
    };
    if abs_path.join("cur").is_dir()
        && abs_path.join("new").is_dir()
        && abs_path.join("tmp").is_dir()
    {
        return Err(MaildirError::FolderExists(abs_path));
    }
    ensure_maildir_dirs(&abs_path)?;
    let canonical_name = if rel_path == "." {
        "INBOX".to_owned()
    } else {
        folder_name.trim().to_owned()
    };
    Ok(DiscoveredFolder {
        name: canonical_name,
        rel_path,
        abs_path,
    })
}

/// Validate that `rel_path` is strictly relative (no leading `/`,
/// Windows prefixes, `..`, or backslashes), not a symlink, and
/// canonicalizes strictly underneath `root`.
fn resolve_safe_folder_path(
    root: &Path,
    rel_path: &str,
    must_exist: bool,
) -> Result<(PathBuf, PathBuf), MaildirError> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Err(MaildirError::InvalidPath {
            path: root.to_path_buf(),
            reason: "cannot modify root INBOX Maildir".to_owned(),
        });
    }
    if trimmed.contains('\\') || trimmed.contains('\0') {
        return Err(MaildirError::InvalidPath {
            path: PathBuf::from(trimmed),
            reason: "invalid path separator in Maildir rel_path"
                .to_owned(),
        });
    }
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(_) => {}
            Component::CurDir => {}
            Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(MaildirError::InvalidPath {
                    path: PathBuf::from(trimmed),
                    reason: "Maildir path escapes root".to_owned(),
                });
            }
        }
    }
    let canon_root = fs::canonicalize(root)?;
    let candidate = root.join(trimmed);
    match fs::symlink_metadata(&candidate) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(MaildirError::InvalidPath {
                    path: candidate,
                    reason: "refusing to follow symlinked folder"
                        .to_owned(),
                });
            }
            let canon_target = fs::canonicalize(&candidate)?;
            if !canon_target.starts_with(&canon_root)
                || canon_target == canon_root
            {
                return Err(MaildirError::InvalidPath {
                    path: candidate,
                    reason: "target resolves outside Maildir root"
                        .to_owned(),
                });
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if must_exist {
                return Err(MaildirError::InvalidPath {
                    path: candidate,
                    reason: "source Maildir folder does not exist"
                        .to_owned(),
                });
            }
        }
        Err(err) => return Err(MaildirError::Io(err)),
    }
    Ok((canon_root, candidate))
}

/// Verify that the nearest existing ancestor of `target` stays
/// strictly within `canon_root` (preventing symlink escapes when
/// creating parent directories for a rename destination).
fn ensure_ancestors_within_root(
    canon_root: &Path,
    target: &Path,
) -> Result<(), MaildirError> {
    let mut cur = target.parent();
    while let Some(dir) = cur {
        if let Ok(meta) = fs::symlink_metadata(dir) {
            if meta.file_type().is_symlink() {
                return Err(MaildirError::InvalidPath {
                    path: dir.to_path_buf(),
                    reason: "destination parent is a symlink"
                        .to_owned(),
                });
            }
            let canon = fs::canonicalize(dir)?;
            if !canon.starts_with(canon_root) {
                return Err(MaildirError::InvalidPath {
                    path: dir.to_path_buf(),
                    reason: "destination parent escapes Maildir root"
                        .to_owned(),
                });
            }
            return Ok(());
        }
        cur = dir.parent();
    }
    Ok(())
}

/// Rename an existing Maildir folder under `root` to `new_name`.
///
/// Refuses to rename the root `INBOX` (`rel_path == "."`) or any
/// path escaping `root`.
///
/// # Errors
///
/// Returns [`MaildirError`] on invalid name, path traversal,
/// existing target, or filesystem rename failure.
pub fn rename_folder(
    root: &Path,
    layout: MaildirLayout,
    old_rel_path: &str,
    new_name: &str,
) -> Result<DiscoveredFolder, MaildirError> {
    let (canon_root, src) =
        resolve_safe_folder_path(root, old_rel_path, true)?;
    let new_rel = folder_rel_path(layout, new_name)?;
    if new_rel == "." {
        return Err(MaildirError::InvalidPath {
            path: PathBuf::from(new_name),
            reason: "cannot rename folder onto root INBOX".to_owned(),
        });
    }
    let (_, dst) = resolve_safe_folder_path(root, &new_rel, false)?;
    if !src.is_dir() {
        return Err(MaildirError::InvalidPath {
            path: src,
            reason: "source Maildir folder does not exist".to_owned(),
        });
    }
    if dst.exists() {
        return Err(MaildirError::FolderExists(dst));
    }
    ensure_ancestors_within_root(&canon_root, &dst)?;
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&src, &dst)?;
    Ok(DiscoveredFolder {
        name: new_name.trim().to_owned(),
        rel_path: new_rel,
        abs_path: dst,
    })
}

/// Delete a Maildir folder directory under `root`.
///
/// Refuses to delete root `INBOX` (`rel_path == "."`), symlinks, or
/// any path escaping `root`.  When the folder contains messages in
/// `cur/` or `new/` or nested child subdirectories and `force` is
/// `false`, returns [`MaildirError::FolderNotEmpty`] without
/// touching disk.
///
/// # Errors
///
/// Returns [`MaildirError`] on protected root, path traversal,
/// non-empty folder without `force`, or filesystem removal error.
pub fn delete_folder(
    root: &Path,
    rel_path: &str,
    force: bool,
) -> Result<usize, MaildirError> {
    let (_, target) =
        resolve_safe_folder_path(root, rel_path, false)?;
    if !target.exists() {
        return Ok(0);
    }
    let mut msg_count = 0usize;
    let mut nested_children = 0usize;
    for entry in fs::read_dir(&target)? {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), "cur" | "new" | "tmp") {
            continue;
        }
        if entry.file_type()?.is_dir() {
            nested_children += 1;
        }
    }
    for sub in ["cur", "new"] {
        let p = target.join(sub);
        if p.is_dir() {
            for entry in fs::read_dir(&p)? {
                let entry = entry?;
                if entry
                    .file_name()
                    .to_str()
                    .is_some_and(|n| !n.starts_with('.'))
                {
                    msg_count += 1;
                }
            }
        }
    }
    if (msg_count > 0 || nested_children > 0) && !force {
        return Err(MaildirError::FolderNotEmpty {
            path: target,
            count: msg_count.max(nested_children),
        });
    }
    fs::remove_dir_all(&target)?;
    Ok(msg_count)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rename_preserves_third_party_tokens_and_unknown_flags()
    -> Result<(), MaildirError> {
        let root = std::env::temp_dir().join(format!(
            "nnus-maildir-write-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let base = "1700000200.M1P1.host,U=42,FMD5=0123abcd";
        let raw = b"From: a@b.test\r\nSubject: Token\r\n\r\nHi\r\n";

        let init = deliver_atomic(
            &root,
            MaildirSubdir::Cur,
            base,
            &MaildirFlags::parse_str("a"),
            raw,
        )?;
        assert_eq!(init, format!("{base}:2,a"));

        let want = MaildirFlags {
            seen: true,
            flagged: true,
            ..Default::default()
        };
        let renamed = rename_same_folder(
            &root,
            MaildirSubdir::Cur,
            &init,
            base,
            &want,
        )?;
        assert_eq!(renamed.subdir, MaildirSubdir::Cur);
        assert_eq!(renamed.base_prefix, base);
        assert_eq!(renamed.uid, Some(42));
        assert_eq!(renamed.disk_flags, "FSa");
        assert_eq!(renamed.filename, format!("{base}:2,FSa"));
        assert!(root.join("cur").join(&renamed.filename).is_file());

        // Cross-folder delivery strips ,U= and ,FMD5=.
        let dst = create_folder(
            &root,
            MaildirLayout::Nested,
            "Archive/2026",
        )?;
        let copied = deliver_cross_folder(&dst.abs_path, &want, raw)?;
        assert!(!copied.base_prefix.contains(",U="));
        assert!(!copied.base_prefix.contains(",FMD5="));
        assert_eq!(copied.disk_flags, "FS");

        // Folder delete blocks non-empty without force, succeeds
        // with force=true.
        assert!(matches!(
            delete_folder(&root, &dst.rel_path, false),
            Err(MaildirError::FolderNotEmpty { count: 1, .. })
        ));
        assert_eq!(delete_folder(&root, &dst.rel_path, true)?, 1);

        // Expunge trashed removes only T-flagged files.
        let mut trash = want.clone();
        trash.trashed = true;
        let _ = rename_same_folder(
            &root,
            MaildirSubdir::Cur,
            &renamed.filename,
            base,
            &trash,
        )?;
        let exp = expunge_trashed(&root)?;
        assert_eq!(exp, vec![base.to_owned()]);

        let _ = fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn folder_ops_reject_traversal_symlinks_and_nested_children()
    -> Result<(), MaildirError> {
        let base = std::env::temp_dir().join(format!(
            "nnus-maildir-contain-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("maildir");
        let outside = base.join("outside");
        ensure_maildir_dirs(&root)?;
        fs::create_dir_all(&outside)?;

        // Reject absolute and parent-traversal paths.
        assert!(matches!(
            delete_folder(&root, "/tmp", true),
            Err(MaildirError::InvalidPath { .. })
        ));
        assert!(matches!(
            delete_folder(&root, "../outside", true),
            Err(MaildirError::InvalidPath { .. })
        ));
        assert!(matches!(
            rename_folder(
                &root,
                MaildirLayout::Nested,
                "../outside",
                "Hijack",
            ),
            Err(MaildirError::InvalidPath { .. })
        ));
        assert!(outside.is_dir());

        // Reject symlinks inside root pointing outside.
        #[cfg(unix)]
        {
            let link = root.join("Escape");
            std::os::unix::fs::symlink(&outside, &link)?;
            assert!(matches!(
                delete_folder(&root, "Escape", true),
                Err(MaildirError::InvalidPath { .. })
            ));
            assert!(matches!(
                rename_folder(
                    &root,
                    MaildirLayout::Nested,
                    "Escape",
                    "Renamed",
                ),
                Err(MaildirError::InvalidPath { .. })
            ));
            assert!(outside.is_dir());
        }

        // Empty parent with nested child folder cannot be deleted
        // without force=true.
        let parent =
            create_folder(&root, MaildirLayout::Nested, "Work")?;
        let _child =
            create_folder(&root, MaildirLayout::Nested, "Work/Sub")?;
        assert!(matches!(
            delete_folder(&root, &parent.rel_path, false),
            Err(MaildirError::FolderNotEmpty { count: 1, .. })
        ));
        assert!(root.join("Work/Sub").is_dir());
        assert_eq!(delete_folder(&root, &parent.rel_path, true)?, 0);

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }
}
