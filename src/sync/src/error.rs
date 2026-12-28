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

//! Non-exhaustive error types for `nnus-sync`.

use nnus_core::{AuthError, CoreError};
use nnus_feed::FeedError;
use nnus_imap::ImapError;
use nnus_maildir::MaildirError;
use nnus_nntp::NntpError;
use nnus_pack::PackError;
use nnus_store::StoreError;
use nnus_thread::ThreadError;
use thiserror::Error;

/// Errors returned by protocol synchronization and backfill tasks.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SyncError {
    /// Core domain or configuration error.
    #[error("core error: {0}")]
    Core(#[from] CoreError),

    /// Pluggable credential lookup or authentication error.
    #[error("auth error: {0}")]
    Auth(#[from] AuthError),

    /// NNTP transport or protocol error.
    #[error("nntp error: {0}")]
    Nntp(#[from] NntpError),

    /// Local Maildir filesystem or filename error.
    #[error("maildir error: {0}")]
    Maildir(#[from] MaildirError),

    /// RSS / Atom / JSON Feed fetch, discovery, or parse error.
    #[error("feed error: {0}")]
    Feed(#[from] FeedError),

    /// IMAP transport, authentication, or protocol error.
    #[error("imap error: {0}")]
    Imap(#[from] ImapError),

    /// Packfile storage error.
    #[error("pack error: {0}")]
    Pack(#[from] PackError),

    /// SQLite store error.
    #[error("store error: {0}")]
    Store(#[from] StoreError),

    /// Thread stitching or rethreading error.
    #[error("thread error: {0}")]
    Thread(#[from] ThreadError),

    /// Filesystem I/O error.
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),

    /// Background task join or channel error.
    #[error("sync task failed: {0}")]
    Task(String),

    /// Invalid configuration or missing group.
    #[error("invalid sync argument: {0}")]
    InvalidArg(String),

    /// Write operation attempted against a read-only server or
    /// non-writable protocol (such as NNTP or RSS).
    #[error("read-only server: {0}")]
    ReadOnlyServer(String),

    /// Group/folder deletion requested without `force` while
    /// messages remain.
    #[error("group is not empty: {0}")]
    GroupNotEmpty(String),
}

impl SyncError {
    /// True if this error originates from credential lookup,
    /// plaintext auth rejection, or server authentication failure.
    #[must_use]
    pub const fn is_auth_error(&self) -> bool {
        matches!(
            self,
            Self::Auth(_)
                | Self::Nntp(
                    NntpError::Auth(_)
                        | NntpError::InsecureAuthDisallowed
                )
                | Self::Imap(ImapError::Auth(_))
        )
    }

    /// True if this error indicates an I/O or helper timeout.
    #[must_use]
    pub const fn is_timeout(&self) -> bool {
        matches!(
            self,
            Self::Auth(AuthError::Timeout(_))
                | Self::Nntp(NntpError::Timeout)
                | Self::Imap(ImapError::Timeout)
                | Self::Feed(FeedError::Timeout(_))
        )
    }
}
