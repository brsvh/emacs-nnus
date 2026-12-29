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

//! Zero-`unsafe` Maildir discovery, filename token codec, nanosecond
//! `mtime` fast-skip scanning, `ENOENT` relocation, and atomic
//! `tmp/ -> fdatasync -> cur/` delivery (L1).
//!
//! Designed for lossless interoperability with external Maildir
//! synchronizers such as `offlineimap` and `mbsync` (`isync`):
//!
//! - Never forcibly moves unread messages from `new/` to `cur/`.
//! - Preserves every third-party token before `:2,` (including
//!   `,U=<uid>`, `,FMD5=<hex>`, `,S=<size>`) and unknown lowercase
//!   custom flags (`a-z`) on same-folder renames.
//! - Strips `,U=` and `,FMD5=` tokens via [`strip_sync_tokens`] for
//!   cross-folder moves and copies.
//! - Recovers transparently when an external synchronizer renames a
//!   file concurrently (`ENOENT`) by scanning `cur/` and `new/` for
//!   the matching `base_prefix` without locking.
//! - Guards recursive directory discovery against symlink cycles
//!   using `(dev, ino)` tracking in 100% safe Rust.
//!
//! # Examples
//!
//! ```
//! use nnus_maildir::{parse_filename, strip_sync_tokens};
//!
//! let parsed = parse_filename(
//!     "1700000000.M1P2.host,U=42,FMD5=0123abcd:2,FSa",
//! )?;
//! assert_eq!(parsed.uid, Some(42));
//! assert!(parsed.flags.seen);
//! assert!(parsed.flags.flagged);
//! assert_eq!(parsed.flags.extra_flags, "a");
//! assert_eq!(parsed.flags.canonical_string(), "FSa");
//! assert_eq!(
//!     strip_sync_tokens(&parsed.base_prefix),
//!     "1700000000.M1P2.host"
//! );
//! # Ok::<(), nnus_maildir::MaildirError>(())
//! ```

pub mod discovery;
pub mod error;
pub mod filename;
pub mod io;
pub mod scan;
pub mod write;

pub use discovery::{
    DiscoveredFolder, discover_folders, is_maildir_dir,
};
pub use error::MaildirError;
pub use filename::{
    MaildirFlags, MaildirSubdir, ParsedFilename, parse_filename,
    strip_sync_tokens,
};
pub use io::{
    ReadMessageOutcome, RelocatedMessage, deliver_atomic,
    ensure_maildir_dirs, generate_unique_base,
    read_message_with_relocate,
};
pub use scan::{
    FolderMtimes, ScannedName, scan_folder_names, stat_file_meta,
    stat_folder_mtimes,
};
pub use write::{
    WrittenMaildirEntry, create_folder, delete_folder,
    deliver_cross_folder, expunge_trashed, find_entry_meta,
    folder_rel_path, rename_folder, rename_same_folder, unlink_entry,
};
