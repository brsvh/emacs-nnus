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

//! Lock-free `ENOENT` relocation reads and atomic `tmp/ -> fdatasync
//! -> cur/` Maildir message delivery.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::MaildirError;
use crate::filename::{MaildirFlags, MaildirSubdir, parse_filename};
use crate::scan::metadata_mtime_ns;

static DELIVERY_SEQ: AtomicU64 = AtomicU64::new(1);

/// Metadata and raw bytes returned when a message was relocated after
/// an `ENOENT` miss (e.g. concurrent flag rename or `new/ -> cur/`
/// move by `offlineimap` or `mbsync`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelocatedMessage {
    /// New subdirectory where the message was found.
    pub subdir: MaildirSubdir,
    /// New filename on disk.
    pub filename: String,
    /// Preserved `base_prefix`.
    pub base_prefix: String,
    /// Parsed `,U=<uid>` if present.
    pub uid: Option<u64>,
    /// Canonical `:2,<flags>` string observed on disk.
    pub disk_flags: String,
    /// File size in bytes.
    pub size: i64,
    /// File modification timestamp in nanoseconds.
    pub mtime_ns: i64,
    /// Unmodified raw RFC 5322 message bytes.
    pub bytes: Vec<u8>,
}

/// Outcome of [`read_message_with_relocate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadMessageOutcome {
    /// Message was read directly from its cached `(subdir, filename)`
    /// path in one open/read sequence.
    Direct(Vec<u8>),
    /// Cached path returned `ENOENT`; message was relocated in the
    /// same folder via `base_prefix`.
    Relocated(RelocatedMessage),
}

impl ReadMessageOutcome {
    /// Consume this outcome and return the raw RFC 5322 bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Direct(b) => b,
            Self::Relocated(r) => r.bytes,
        }
    }
}

/// Read raw message bytes at `<folder>/<subdir>/<filename>`,
/// automatically relocating by `base_prefix` across `cur/` and `new/`
/// if the cached path fails with `ENOENT`.
///
/// # Errors
///
/// Returns [`MaildirError::EntryNotFound`] when no file matching
/// `base_prefix` exists in `cur/` or `new/`, or [`MaildirError::Io`]
/// on other filesystem errors.
pub fn read_message_with_relocate(
    folder_path: &Path,
    subdir: MaildirSubdir,
    filename: &str,
    base_prefix: &str,
) -> Result<ReadMessageOutcome, MaildirError> {
    let direct_path =
        folder_path.join(subdir.as_str()).join(filename);
    match fs::read(&direct_path) {
        Ok(bytes) => return Ok(ReadMessageOutcome::Direct(bytes)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(MaildirError::Io(err)),
    }

    // Lock-free relocation: search `cur/` first (most concurrent
    // renames are flag changes or `new/ -> cur/`), then `new/`.
    let order = [MaildirSubdir::Cur, MaildirSubdir::New];
    for candidate_dir in order {
        let dir_path = folder_path.join(candidate_dir.as_str());
        let Ok(rd) = fs::read_dir(&dir_path) else {
            continue;
        };
        for entry in rd.flatten() {
            let os_name = entry.file_name();
            let Some(fname) = os_name.to_str() else {
                continue;
            };
            if !fname.starts_with(base_prefix) {
                continue;
            }
            let Ok(parsed) = parse_filename(fname) else {
                continue;
            };
            if parsed.base_prefix != base_prefix {
                continue;
            }
            let path = entry.path();
            match fs::read(&path) {
                Ok(bytes) => {
                    let meta = fs::metadata(&path)?;
                    let size =
                        i64::try_from(meta.len()).unwrap_or(i64::MAX);
                    return Ok(ReadMessageOutcome::Relocated(
                        RelocatedMessage {
                            subdir: candidate_dir,
                            filename: fname.to_owned(),
                            base_prefix: parsed.base_prefix,
                            uid: parsed.uid,
                            disk_flags: parsed
                                .flags
                                .canonical_string(),
                            size,
                            mtime_ns: metadata_mtime_ns(&meta),
                            bytes,
                        },
                    ));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    continue;
                }
                Err(err) => return Err(MaildirError::Io(err)),
            }
        }
    }

    Err(MaildirError::EntryNotFound {
        folder: folder_path.to_path_buf(),
        filename: filename.to_owned(),
        base_prefix: base_prefix.to_owned(),
    })
}

/// Create `<folder>/{cur,new,tmp}` directories with mode `0700`.
///
/// # Errors
///
/// Returns [`MaildirError::Io`] on directory creation failure.
pub fn ensure_maildir_dirs(
    folder_path: &Path,
) -> Result<(), MaildirError> {
    fs::create_dir_all(folder_path)?;
    for sub in ["cur", "new", "tmp"] {
        let p = folder_path.join(sub);
        fs::create_dir_all(&p)?;
        let _ = fs::set_permissions(
            &p,
            fs::Permissions::from_mode(0o700),
        );
    }
    Ok(())
}

/// Generate a collision-free standard Maildir base filename
/// `<unix_secs>.M<micros>P<pid>Q<seq>.nnus`.
#[must_use]
pub fn generate_unique_base(extra_seq: u64) -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seq = DELIVERY_SEQ
        .fetch_add(1, Ordering::Relaxed)
        .wrapping_add(extra_seq);
    let pid = std::process::id();
    format!(
        "{}.M{:06}P{}Q{}.nnus",
        dur.as_secs(),
        dur.subsec_micros(),
        pid,
        seq
    )
}

/// Atomically deliver `raw` RFC 5322 bytes into `folder_path` using
/// standard Maildir delivery (`tmp/<base> -> write -> fdatasync ->
/// rename -> cur/<base>:2,<flags>` or `new/<base>`).
///
/// Returns the final delivered filename inside `subdir`.
///
/// # Errors
///
/// Returns [`MaildirError`] on invalid filename or I/O failure.
pub fn deliver_atomic(
    folder_path: &Path,
    subdir: MaildirSubdir,
    base_prefix: &str,
    flags: &MaildirFlags,
    raw: &[u8],
) -> Result<String, MaildirError> {
    if base_prefix.is_empty()
        || base_prefix.starts_with('.')
        || base_prefix.contains('/')
        || base_prefix.contains(":2,")
    {
        return Err(MaildirError::InvalidFilename(
            base_prefix.to_owned(),
        ));
    }
    ensure_maildir_dirs(folder_path)?;

    let final_name = match subdir {
        MaildirSubdir::Cur => flags.format_same_folder(base_prefix),
        MaildirSubdir::New => base_prefix.to_owned(),
    };
    let tmp_name = format!(
        "{}.tmp{}",
        base_prefix,
        DELIVERY_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let tmp_path = folder_path.join("tmp").join(&tmp_name);
    let dst_path =
        folder_path.join(subdir.as_str()).join(&final_name);

    let write_res = (|| -> io::Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&tmp_path)?;
        file.write_all(raw)?;
        file.sync_data()?;
        drop(file);
        fs::rename(&tmp_path, &dst_path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(MaildirError::Io(err));
    }

    Ok(final_name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivers_atomically_and_relocates_after_external_rename()
    -> Result<(), MaildirError> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-maildir-io-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let base = "1700000100.M1P1Q1.host,U=7,FMD5=abcdef01";
        let raw =
            b"From: a@example.test\r\nSubject: Hi\r\n\r\nBody\r\n";

        let fname = deliver_atomic(
            &dir,
            MaildirSubdir::New,
            base,
            &MaildirFlags::default(),
            raw,
        )?;
        assert_eq!(fname, base);
        assert!(dir.join("new").join(&fname).is_file());

        let direct = read_message_with_relocate(
            &dir,
            MaildirSubdir::New,
            &fname,
            base,
        )?;
        assert_eq!(direct, ReadMessageOutcome::Direct(raw.to_vec()));

        // Simulate external rename new/<base> -> cur/<base>:2,FSa.
        let moved_name = format!("{base}:2,FSa");
        fs::rename(
            dir.join("new").join(&fname),
            dir.join("cur").join(&moved_name),
        )?;

        let reloc = read_message_with_relocate(
            &dir,
            MaildirSubdir::New,
            &fname,
            base,
        )?;
        match reloc {
            ReadMessageOutcome::Relocated(info) => {
                assert_eq!(info.subdir, MaildirSubdir::Cur);
                assert_eq!(info.filename, moved_name);
                assert_eq!(info.base_prefix, base);
                assert_eq!(info.uid, Some(7));
                assert_eq!(info.disk_flags, "FSa");
                assert_eq!(info.bytes, raw);
            }
            ReadMessageOutcome::Direct(_) => {
                return Err(MaildirError::InvalidFilename(
                    "expected relocated outcome".to_owned(),
                ));
            }
        }

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
