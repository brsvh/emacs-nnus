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

//! Redacted server configuration metadata safe for SQLite persistence
//! and diagnostics.

use serde::{Deserialize, Serialize};

use super::auth::AuthMode;
use super::general::{
    BackgroundAuthPolicy, BodyStorage, RefreshPolicy,
    default_active_ttl_secs, default_description_ttl_secs,
};
use super::server::{
    CompressMode, MaildirDeleteMode, MaildirLayout, TlsMode,
};

/// Strictly non-sensitive metadata persisted into SQLite
/// `server.config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedServerConfig {
    /// Target hostname or IP literal (empty for local Maildir).
    #[serde(default)]
    pub host: String,
    /// Local filesystem root path for `kind = "maildir"` servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Folder discovery layout for `kind = "maildir"` servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<MaildirLayout>,
    /// Deletion semantics for `kind = "maildir"` servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_mode: Option<MaildirDeleteMode>,
    /// Effective body storage backend (`"nnpk"` or `"maildir"`).
    #[serde(default)]
    pub body_storage: BodyStorage,
    /// Effective TCP port.
    pub port: u16,
    /// Formatted `host:port` endpoint.
    pub endpoint: String,
    /// Effective TLS mode.
    pub tls: TlsMode,
    /// Effective compression policy.
    pub compress: CompressMode,
    /// Read-only safeguard flag.
    pub read_only: bool,
    /// Explicit plaintext authentication opt-in flag.
    pub allow_insecure_auth: bool,
    /// Per-server concurrency limit.
    pub max_conns: usize,
    /// Initial overview sliding window depth (`0` = unlimited).
    pub overview_depth: u64,
    /// Idle connection timeout in seconds.
    pub idle_timeout_secs: u64,
    /// Per-operation I/O timeout in seconds.
    pub io_timeout_secs: u64,
    /// Effective `LIST ACTIVE` refresh policy.
    #[serde(default)]
    pub active_refresh: RefreshPolicy,
    /// Effective `LIST ACTIVE` TTL in seconds.
    #[serde(default = "default_active_ttl_secs")]
    pub active_ttl_secs: u64,
    /// Effective `LIST NEWSGROUPS` refresh policy.
    #[serde(default)]
    pub description_refresh: RefreshPolicy,
    /// Effective `LIST NEWSGROUPS` TTL in seconds.
    #[serde(default = "default_description_ttl_secs")]
    pub description_ttl_secs: u64,
    /// Effective silent background credential gate.
    #[serde(default)]
    pub background_auth: BackgroundAuthPolicy,
    /// Effective periodic overview sync interval in seconds.
    #[serde(default)]
    pub auto_sync_interval_secs: u64,
    /// Effective periodic active-list refresh interval in seconds.
    #[serde(default)]
    pub auto_active_interval_secs: u64,
    /// Effective IMAP `IDLE` enabled flag (`kind = "imap"` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<bool>,
    /// Effective IMAP `IDLE` mailbox list (`kind = "imap"` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_mailboxes: Option<Vec<String>>,
    /// Effective IMAP `IDLE` renewal interval (`kind = "imap"` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_renew_secs: Option<u64>,
    /// Redacted authentication summary when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth: Option<RedactedAuthConfig>,
}

/// Non-sensitive authentication summary (no secrets or usernames).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedAuthConfig {
    /// Credential provider (`pass`, `command`, `authinfo`, `file`).
    pub provider: String,
    /// Authentication trigger policy (`proactive` or `on-demand`).
    pub mode: AuthMode,
}
