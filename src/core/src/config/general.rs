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

//! Global `[general]` defaults, cache TTL policies, and background
//! credential gates.

use serde::{Deserialize, Serialize};

/// Default overview sliding window depth for remote servers.
pub const DEFAULT_OVERVIEW_DEPTH: u64 = 5_000;

/// Default idle connection pool timeout in seconds.
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 120;

/// Default network I/O timeout in seconds.
pub const DEFAULT_IO_TIMEOUT_SECS: u64 = 30;

/// Default TTL for cached server active lists (24 hours).
pub const DEFAULT_ACTIVE_TTL_SECS: u64 = 86_400;

/// Default TTL for cached newsgroup descriptions (7 days).
pub const DEFAULT_DESCRIPTION_TTL_SECS: u64 = 604_800;

/// Default external credential command timeout in seconds.
pub const DEFAULT_AUTH_TIMEOUT_SECS: u64 = 30;

/// Maximum permitted external credential timeout in seconds.
pub const MAX_AUTH_TIMEOUT_SECS: u64 = 300;

/// Default concurrent connections for remote servers.
pub const DEFAULT_REMOTE_MAX_CONNS: usize = 2;

/// Default concurrent connections for loopback servers.
pub const DEFAULT_LOCAL_MAX_CONNS: usize = 4;

/// Hard upper bound on per-server concurrent connections.
pub const MAX_SERVER_CONNS: usize = 8;

/// Built-in default Agent category name.
pub const DEFAULT_AGENT_CATEGORY: &str = "default";

/// Default recent article count for Agent `recent` fetch mode.
pub const DEFAULT_AGENT_RECENT_COUNT: u32 = 200;

/// Default local cache retention in days for read articles.
pub const DEFAULT_EXPIRE_READ_DAYS: u32 = 7;

/// Default local cache retention in days for unread articles.
pub const DEFAULT_EXPIRE_UNREAD_DAYS: u32 = 30;

/// Default waiting period in days before `E`-marked articles expire.
pub const DEFAULT_EXPIRABLE_WAIT_DAYS: u32 = 7;

/// On-demand cache revalidation strategy for server active lists and
/// newsgroup descriptions.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum RefreshPolicy {
    /// Serve cached rows immediately and silently revalidate in the
    /// background when uncached or older than the configured TTL.
    #[default]
    Ttl,
    /// Serve cached rows immediately and never auto-refresh except
    /// for first-time cold loads; refresh only on explicit commands.
    Manual,
    /// Serve cached rows immediately and always revalidate in the
    /// background.
    Always,
}

impl RefreshPolicy {
    /// Return the canonical TOML/JSON value string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ttl => "ttl",
            Self::Manual => "manual",
            Self::Always => "always",
        }
    }
}

/// Credential gate applied to silent background tasks (periodic
/// pre-warm timers and TTL/always silent revalidation).
///
/// Explicit user-initiated refreshes always bypass this gate.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum BackgroundAuthPolicy {
    /// Allow silent refreshes for anonymous servers, non-interactive
    /// secret files, and servers whose credentials are already warm
    /// in memory; skip cold interactive credential helpers.
    #[default]
    WarmOrNoninteractive,
    /// Allow silent refreshes for anonymous servers only.
    AnonymousOnly,
    /// Allow silent refreshes to invoke external credential helpers
    /// even when credentials are cold.
    AllowCold,
}

impl BackgroundAuthPolicy {
    /// Return the canonical TOML/JSON value string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WarmOrNoninteractive => "warm-or-noninteractive",
            Self::AnonymousOnly => "anonymous-only",
            Self::AllowCold => "allow-cold",
        }
    }
}

/// Managed body storage backend for local caching and archives.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum BodyStorage {
    /// Default `.nnpk` dual-pool Zstd packfiles.
    #[default]
    Nnpk,
    /// Standard one-file-per-message Maildir directory storage.
    Maildir,
}

impl BodyStorage {
    /// Return the canonical TOML/JSON value string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nnpk => "nnpk",
            Self::Maildir => "maildir",
        }
    }
}

/// Global configuration defaults under `[general]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneralConfig {
    /// Default managed body storage format (`"nnpk"` or `"maildir"`).
    #[serde(default)]
    pub body_storage: BodyStorage,
    /// Default remote initial overview depth (`0` = unlimited).
    #[serde(default = "default_overview_depth")]
    pub default_overview_depth: u64,
    /// Default idle connection timeout in seconds.
    #[serde(default = "default_idle_timeout_secs")]
    pub idle_timeout_secs: u64,
    /// Default network I/O timeout in seconds.
    #[serde(default = "default_io_timeout_secs")]
    pub io_timeout_secs: u64,
    /// On-demand revalidation policy for `LIST ACTIVE` caches.
    #[serde(default)]
    pub active_refresh: RefreshPolicy,
    /// Freshness TTL in seconds for `LIST ACTIVE` caches.
    #[serde(default = "default_active_ttl_secs")]
    pub active_ttl_secs: u64,
    /// On-demand revalidation policy for `LIST NEWSGROUPS` caches.
    #[serde(default)]
    pub description_refresh: RefreshPolicy,
    /// Freshness TTL in seconds for `LIST NEWSGROUPS` caches.
    #[serde(default = "default_description_ttl_secs")]
    pub description_ttl_secs: u64,
    /// Credential gate for silent background and TTL refreshes.
    #[serde(default)]
    pub background_auth: BackgroundAuthPolicy,
    /// Periodic subscribed-group overview sync interval in seconds
    /// (`0` disables periodic sync).
    #[serde(default)]
    pub auto_sync_interval_secs: u64,
    /// Periodic `LIST ACTIVE` refresh interval in seconds
    /// (`0` disables periodic active-list refresh).
    #[serde(default)]
    pub auto_active_interval_secs: u64,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            body_storage: BodyStorage::default(),
            default_overview_depth: DEFAULT_OVERVIEW_DEPTH,
            idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
            io_timeout_secs: DEFAULT_IO_TIMEOUT_SECS,
            active_refresh: RefreshPolicy::default(),
            active_ttl_secs: DEFAULT_ACTIVE_TTL_SECS,
            description_refresh: RefreshPolicy::default(),
            description_ttl_secs: DEFAULT_DESCRIPTION_TTL_SECS,
            background_auth: BackgroundAuthPolicy::default(),
            auto_sync_interval_secs: 0,
            auto_active_interval_secs: 0,
        }
    }
}

const fn default_overview_depth() -> u64 {
    DEFAULT_OVERVIEW_DEPTH
}

const fn default_idle_timeout_secs() -> u64 {
    DEFAULT_IDLE_TIMEOUT_SECS
}

const fn default_io_timeout_secs() -> u64 {
    DEFAULT_IO_TIMEOUT_SECS
}

pub(super) const fn default_active_ttl_secs() -> u64 {
    DEFAULT_ACTIVE_TTL_SECS
}

pub(super) const fn default_description_ttl_secs() -> u64 {
    DEFAULT_DESCRIPTION_TTL_SECS
}
