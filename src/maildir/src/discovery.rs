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

//! Symlink-cycle-safe Maildir, nested, and Maildir++ folder
//! discovery.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use nnus_core::MaildirLayout;

use crate::MaildirError;

/// One discovered Maildir folder under a configured Maildir root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredFolder {
    /// Canonical group name (e.g. `"INBOX"`, `"Sent"`,
    /// `"Work/Lists"`).
    pub name: String,
    /// Relative path beneath the Maildir root (`"."` for root).
    pub rel_path: String,
    /// Resolved absolute path to the folder directory.
    pub abs_path: PathBuf,
}

/// Return `true` when `dir` is a valid Maildir folder containing
/// `cur/`, `new/`, and `tmp/` directories.
#[must_use]
pub fn is_maildir_dir(dir: &Path) -> bool {
    dir.join("cur").is_dir()
        && dir.join("new").is_dir()
        && dir.join("tmp").is_dir()
}

/// Discover all Maildir folders beneath `root` according to `layout`.
///
/// Tracks visited `(dev, ino)` pairs to guarantee termination even in
/// the presence of cyclic symlinks.
///
/// # Errors
///
/// Returns [`MaildirError::InvalidPath`] if `root` does not exist or
/// is not a directory, or [`MaildirError::Io`] on read failure.
pub fn discover_folders(
    root: &Path,
    layout: MaildirLayout,
) -> Result<Vec<DiscoveredFolder>, MaildirError> {
    let meta = fs::metadata(root).map_err(|err| {
        MaildirError::InvalidPath {
            path: root.to_path_buf(),
            reason: err.to_string(),
        }
    })?;
    if !meta.is_dir() {
        return Err(MaildirError::InvalidPath {
            path: root.to_path_buf(),
            reason: "not a directory".to_owned(),
        });
    }

    let mut visited: HashSet<(u64, u64)> = HashSet::new();
    visited.insert((meta.dev(), meta.ino()));

    let mut folders: Vec<DiscoveredFolder> = Vec::new();
    if is_maildir_dir(root) {
        folders.push(DiscoveredFolder {
            name: "INBOX".to_owned(),
            rel_path: ".".to_owned(),
            abs_path: root.to_path_buf(),
        });
    }

    walk_dir(root, root, layout, &mut visited, &mut folders)?;

    // Deduplicate by canonical name (preferring shallower paths) and
    // sort deterministically with `INBOX` first.
    folders.sort_by(|a, b| {
        let a_inbox = a.name.eq_ignore_ascii_case("INBOX");
        let b_inbox = b.name.eq_ignore_ascii_case("INBOX");
        b_inbox
            .cmp(&a_inbox)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    let mut seen_names: HashSet<String> = HashSet::new();
    folders.retain(|f| seen_names.insert(f.name.clone()));

    Ok(folders)
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    layout: MaildirLayout,
    visited: &mut HashSet<(u64, u64)>,
    out: &mut Vec<DiscoveredFolder>,
) -> Result<(), MaildirError> {
    let entries = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) if dir != root => {
            let _ = err;
            return Ok(());
        }
        Err(err) => return Err(MaildirError::Io(err)),
    };

    for entry in entries.flatten() {
        let os_name = entry.file_name();
        let Some(fname) = os_name.to_str() else {
            continue;
        };
        if is_internal_maildir_entry(fname) {
            continue;
        }
        let child_path = entry.path();
        let Ok(cmeta) = fs::metadata(&child_path) else {
            continue;
        };
        if !cmeta.is_dir() {
            continue;
        }
        let dev_ino = (cmeta.dev(), cmeta.ino());
        if !visited.insert(dev_ino) {
            continue;
        }

        let is_dot_folder = fname.starts_with('.');
        let allow_dot = matches!(
            layout,
            MaildirLayout::Auto | MaildirLayout::Maildirpp
        );
        let allow_nested = matches!(
            layout,
            MaildirLayout::Auto | MaildirLayout::Nested
        );

        if is_dot_folder {
            if !allow_dot || dir != root {
                continue;
            }
            if is_maildir_dir(&child_path)
                && let Some(name) = maildirpp_folder_name(fname)
            {
                out.push(DiscoveredFolder {
                    name,
                    rel_path: fname.to_owned(),
                    abs_path: child_path,
                });
            }
            continue;
        }

        if !allow_nested {
            continue;
        }

        if is_maildir_dir(&child_path)
            && let Ok(rel) = child_path.strip_prefix(root)
        {
            let rel_str = path_to_slash_string(rel);
            if !rel_str.is_empty() {
                out.push(DiscoveredFolder {
                    name: rel_str.clone(),
                    rel_path: rel_str,
                    abs_path: child_path.clone(),
                });
            }
        }

        walk_dir(root, &child_path, layout, visited, out)?;
    }

    Ok(())
}

fn is_internal_maildir_entry(name: &str) -> bool {
    matches!(
        name,
        "cur"
            | "new"
            | "tmp"
            | ".nnmaildir"
            | ".notmuch"
            | ".git"
            | ".dovecot"
    ) || name.starts_with(".mbsyncstate")
        || name.starts_with(".uidvalidity")
        || name.starts_with(".offlineimap")
}

fn maildirpp_folder_name(dot_dir: &str) -> Option<String> {
    let trimmed = dot_dir.strip_prefix('.')?;
    if trimmed.is_empty() {
        return None;
    }
    let parts: Vec<&str> =
        trimmed.split('.').filter(|s| !s.is_empty()).collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

fn path_to_slash_string(rel: &Path) -> String {
    rel.components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::io::ensure_maildir_dirs;

    #[test]
    fn discovers_nested_maildirpp_and_breaks_symlink_cycles()
    -> Result<(), MaildirError> {
        let base = std::env::temp_dir().join(format!(
            "nnus-maildir-disc-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        ensure_maildir_dirs(&base)?;
        ensure_maildir_dirs(&base.join("Work/Lists"))?;
        ensure_maildir_dirs(&base.join(".Sent"))?;
        ensure_maildir_dirs(&base.join(".Archive.2026"))?;
        fs::create_dir_all(base.join(".nnmaildir/cur"))?;
        fs::create_dir_all(base.join(".nnmaildir/new"))?;
        fs::create_dir_all(base.join(".nnmaildir/tmp"))?;
        let _ = symlink(&base, base.join("Work/loop"));

        let auto = discover_folders(&base, MaildirLayout::Auto)?;
        let names: Vec<&str> =
            auto.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["INBOX", "Archive/2026", "Sent", "Work/Lists"]
        );

        let nested = discover_folders(&base, MaildirLayout::Nested)?;
        let n_names: Vec<&str> =
            nested.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(n_names, vec!["INBOX", "Work/Lists"]);

        let mpp = discover_folders(&base, MaildirLayout::Maildirpp)?;
        let m_names: Vec<&str> =
            mpp.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(m_names, vec!["INBOX", "Archive/2026", "Sent"]);

        let _ = fs::remove_dir_all(&base);
        Ok(())
    }
}
