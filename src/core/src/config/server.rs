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

//! Per-server configuration model under `[servers.<name>]`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::auth::AuthConfig;
use super::general::{
    BackgroundAuthPolicy, BodyStorage, DEFAULT_LOCAL_MAX_CONNS,
    DEFAULT_REMOTE_MAX_CONNS, GeneralConfig, MAX_SERVER_CONNS,
    RefreshPolicy,
};
use super::redacted::{RedactedAuthConfig, RedactedServerConfig};
use super::{
    is_loopback_host, validate_non_control, validate_server_name,
};
use crate::CoreError;
use crate::xdg::expand_tilde_path;

/// Default RFC 2177 IMAP `IDLE` renewal interval (25 minutes).
pub const DEFAULT_IMAP_IDLE_RENEW_SECS: u64 = 1_500;

/// Maximum RFC 2177 IMAP `IDLE` renewal interval (29 minutes).
pub const MAX_IMAP_IDLE_RENEW_SECS: u64 = 1_740;

/// Supported upstream server protocols.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum ServerKind {
    /// NNTP Usenet / mailing-list bridge server.
    #[default]
    Nntp,
    /// IMAP mailbox server.
    Imap,
    /// RSS / Atom / JSON Feed endpoint.
    Feed,
    /// Outbound SMTP submission server.
    Smtp,
    /// Local external Maildir tree (`offlineimap` / `mbsync`).
    Maildir,
}

impl ServerKind {
    /// Return the canonical database `server.kind` string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nntp => "nntp",
            Self::Imap => "imap",
            Self::Feed => "feed",
            Self::Smtp => "smtp",
            Self::Maildir => "maildir",
        }
    }
}

/// Directory traversal layout for `kind = "maildir"` servers.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum MaildirLayout {
    /// Automatically detect nested directories and Maildir++ dots.
    #[default]
    Auto,
    /// Standard hierarchical subdirectories (`Work/Lists`).
    Nested,
    /// Courier/Dovecot Maildir++ dot-prefixed folders
    /// (`.Work.Lists`).
    Maildirpp,
}

impl MaildirLayout {
    /// Return the canonical TOML/JSON value string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Nested => "nested",
            Self::Maildirpp => "maildirpp",
        }
    }
}

/// Deletion behavior for writable Maildir servers.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum MaildirDeleteMode {
    /// Mark messages with Maildir `T` (trashed) flag without unlink.
    #[default]
    TrashFlag,
    /// Immediately unlink deleted messages from disk.
    Unlink,
}

impl MaildirDeleteMode {
    /// Return the canonical TOML/JSON value string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TrashFlag => "trash-flag",
            Self::Unlink => "unlink",
        }
    }
}

/// Transport encryption negotiation mode.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum TlsMode {
    /// Immediate TLS handshake on TCP connect (e.g. port 563 / 443).
    Implicit,
    /// Plain TCP connect followed by mandatory `STARTTLS` upgrade.
    Starttls,
    /// Unencrypted TCP (loopback archives or explicit opt-in).
    None,
}

impl TlsMode {
    /// Return the canonical configuration string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Implicit => "implicit",
            Self::Starttls => "starttls",
            Self::None => "none",
        }
    }
}

/// RFC 8054 `COMPRESS DEFLATE` negotiation policy.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CompressMode {
    /// Enable `COMPRESS DEFLATE` when advertised by the server.
    Auto,
    /// Require `COMPRESS DEFLATE` (fail if unsupported).
    On,
    /// Never negotiate compression.
    Off,
}

impl CompressMode {
    /// Return the canonical configuration string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
            Self::Off => "off",
        }
    }
}

/// Configuration for a single named server under `[servers.<name>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// Upstream server protocol kind.
    #[serde(default)]
    pub kind: ServerKind,
    /// Hostname or IP literal (empty for `kind = "maildir"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    /// Local Maildir root directory for `kind = "maildir"` servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Folder discovery layout for `kind = "maildir"` servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<MaildirLayout>,
    /// Deletion mode for `kind = "maildir"` servers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delete_mode: Option<MaildirDeleteMode>,
    /// Optional per-server body storage override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_storage: Option<BodyStorage>,
    /// Optional TCP port (defaults according to kind and TLS mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Optional TLS mode (defaults to `none` on loopback, `starttls`
    /// on port 119, `implicit` otherwise).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsMode>,
    /// Optional compression policy (defaults to `off` on loopback,
    /// `auto` on remote servers).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compress: Option<CompressMode>,
    /// Optional read-only safeguard override.
    ///
    /// Defaults to `true` for NNTP/Feed/SMTP servers and `false` for
    /// writable `imap` and `maildir` servers when omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
    /// Explicitly opt in to sending `AUTHINFO` over unencrypted TCP.
    #[serde(default)]
    pub allow_insecure_auth: bool,
    /// Maximum concurrent connections (`1..=8`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_conns: Option<usize>,
    /// Initial per-group overview window (`0` = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overview_depth: Option<u64>,
    /// Per-server idle connection timeout in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    /// Per-server I/O timeout in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_timeout_secs: Option<u64>,
    /// Per-server on-demand `LIST ACTIVE` refresh policy override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_refresh: Option<RefreshPolicy>,
    /// Per-server `LIST ACTIVE` cache TTL override in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_ttl_secs: Option<u64>,
    /// Per-server `LIST NEWSGROUPS` refresh policy override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_refresh: Option<RefreshPolicy>,
    /// Per-server `LIST NEWSGROUPS` cache TTL override in seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description_ttl_secs: Option<u64>,
    /// Per-server background credential gate override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_auth: Option<BackgroundAuthPolicy>,
    /// Per-server periodic overview sync interval override (`0` =
    /// disabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_sync_interval_secs: Option<u64>,
    /// Per-server periodic active-list refresh interval override
    /// (`0` = disabled).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_active_interval_secs: Option<u64>,
    /// Enable RFC 2177 background `IDLE` push listener (`kind =
    /// "imap"` only; defaults to `true` for IMAP).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<bool>,
    /// Mailboxes watched by background IMAP `IDLE` (`kind = "imap"`
    /// only; defaults to `["INBOX"]`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_mailboxes: Option<Vec<String>>,
    /// RFC 2177 `IDLE` re-issue interval in seconds (`1..=1740`,
    /// `kind = "imap"` only; defaults to `1500`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_renew_secs: Option<u64>,
    /// Optional pluggable credential source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthConfig>,
}

impl ServerConfig {
    /// Return whether write-back operations are prohibited on this
    /// server (`true` by default for `nntp`/`feed`/`smtp`, `false` by
    /// default for `imap`/`maildir` unless explicitly locked).
    #[must_use]
    pub const fn effective_read_only(&self) -> bool {
        match self.read_only {
            Some(v) => v,
            None => !matches!(
                self.kind,
                ServerKind::Imap | ServerKind::Maildir
            ),
        }
    }

    /// Return whether `host` targets a local loopback interface.
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        is_loopback_host(&self.host)
    }

    /// Return the effective TLS negotiation mode.
    #[must_use]
    pub fn effective_tls(&self) -> TlsMode {
        if let Some(tls) = self.tls {
            return tls;
        }
        if self.is_loopback() {
            return TlsMode::None;
        }
        match (self.kind, self.port) {
            (ServerKind::Nntp, Some(119))
            | (ServerKind::Imap, Some(143)) => TlsMode::Starttls,
            _ => TlsMode::Implicit,
        }
    }

    /// Return the effective TCP port.
    #[must_use]
    pub fn effective_port(&self) -> u16 {
        if let Some(port) = self.port {
            return port;
        }
        match (self.kind, self.effective_tls()) {
            (ServerKind::Nntp, TlsMode::Implicit) => 563,
            (ServerKind::Nntp, TlsMode::Starttls | TlsMode::None) => {
                119
            }
            (ServerKind::Imap, TlsMode::Implicit) => 993,
            (ServerKind::Imap, TlsMode::Starttls | TlsMode::None) => {
                143
            }
            (ServerKind::Smtp, TlsMode::Implicit) => 465,
            (ServerKind::Smtp, TlsMode::Starttls | TlsMode::None) => {
                587
            }
            (ServerKind::Feed, TlsMode::None) => 80,
            (
                ServerKind::Feed,
                TlsMode::Implicit | TlsMode::Starttls,
            ) => 443,
            (ServerKind::Maildir, _) => 0,
        }
    }

    /// Return the formatted `host:port` endpoint string (bracketing
    /// IPv6 literals), or the Maildir path for `kind = "maildir"`.
    #[must_use]
    pub fn endpoint(&self) -> String {
        if self.kind == ServerKind::Maildir {
            return self.path.clone().unwrap_or_default();
        }
        let port = self.effective_port();
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{port}", self.host)
        } else {
            format!("{}:{port}", self.host)
        }
    }

    /// Return the effective body storage backend for this server.
    #[must_use]
    pub fn effective_body_storage(
        &self,
        general: &GeneralConfig,
    ) -> BodyStorage {
        if self.kind == ServerKind::Maildir {
            BodyStorage::Maildir
        } else {
            self.body_storage.unwrap_or(general.body_storage)
        }
    }

    /// Return the effective Maildir folder layout.
    #[must_use]
    pub fn effective_layout(&self) -> MaildirLayout {
        self.layout.unwrap_or_default()
    }

    /// Return the effective Maildir deletion mode.
    #[must_use]
    pub fn effective_delete_mode(&self) -> MaildirDeleteMode {
        self.delete_mode.unwrap_or_default()
    }

    /// Resolve and tilde-expand the local Maildir root directory for
    /// `kind = "maildir"` servers.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError`] if `path` is missing or invalid.
    pub fn resolved_maildir_path(
        &self,
    ) -> Result<Option<PathBuf>, CoreError> {
        if self.kind != ServerKind::Maildir {
            return Ok(None);
        }
        let Some(ref raw) = self.path else {
            return Err(CoreError::InvalidConfig(
                "maildir server requires a non-empty path".to_owned(),
            ));
        };
        expand_tilde_path(raw).map(Some)
    }

    /// Return non-blocking configuration advisories for this server.
    #[must_use]
    pub fn warnings(
        &self,
        name: &str,
        general: &GeneralConfig,
    ) -> Vec<String> {
        let mut out = Vec::new();
        if self.kind == ServerKind::Nntp
            && self.effective_body_storage(general)
                == BodyStorage::Maildir
        {
            out.push(format!(
                concat!(
                    "servers.{name}: body_storage = \"maildir\" on ",
                    "NNTP increases inode usage and per-file ",
                    "fdatasync write overhead compared to .nnpk"
                ),
                name = name
            ));
        }
        if self.kind == ServerKind::Nntp
            && self.read_only == Some(false)
        {
            out.push(format!(
                concat!(
                    "servers.{name}: read_only = false has no ",
                    "effect on NNTP yet; outbound posting is ",
                    "disabled and the server remains read-only"
                ),
                name = name
            ));
        }
        let has_bg_work = self
            .effective_auto_sync_interval_secs(general)
            > 0
            || self.effective_auto_active_interval_secs(general) > 0
            || self.effective_active_refresh(general)
                == RefreshPolicy::Always
            || self.effective_description_refresh(general)
                == RefreshPolicy::Always;
        if self.auth.is_some()
            && has_bg_work
            && self.effective_background_auth(general)
                == BackgroundAuthPolicy::Anonymous
        {
            out.push(format!(
                concat!(
                    "servers.{name}: background_auth = ",
                    "\"anonymous\" always skips silent background ",
                    "refresh on this authenticated server"
                ),
                name = name
            ));
        }
        out
    }

    /// Return the effective compression negotiation policy.
    #[must_use]
    pub fn effective_compress(&self) -> CompressMode {
        if let Some(c) = self.compress {
            return c;
        }
        if self.is_loopback() {
            CompressMode::Off
        } else {
            CompressMode::Auto
        }
    }

    /// Return the effective per-server connection concurrency limit.
    #[must_use]
    pub fn effective_max_conns(&self) -> usize {
        self.max_conns.unwrap_or_else(|| {
            if self.is_loopback() {
                DEFAULT_LOCAL_MAX_CONNS
            } else {
                DEFAULT_REMOTE_MAX_CONNS
            }
        })
    }

    /// Return the effective initial overview sliding window depth
    /// (`0` means unlimited).
    #[must_use]
    pub fn effective_overview_depth(
        &self,
        general: &GeneralConfig,
    ) -> u64 {
        self.overview_depth.unwrap_or_else(|| {
            if self.is_loopback() {
                0
            } else {
                general.overview_depth
            }
        })
    }

    /// Return the effective idle timeout in seconds.
    #[must_use]
    pub fn effective_idle_timeout_secs(
        &self,
        general: &GeneralConfig,
    ) -> u64 {
        self.idle_timeout_secs.unwrap_or(general.idle_timeout_secs)
    }

    /// Return the effective I/O timeout in seconds.
    #[must_use]
    pub fn effective_io_timeout_secs(
        &self,
        general: &GeneralConfig,
    ) -> u64 {
        self.io_timeout_secs.unwrap_or(general.io_timeout_secs)
    }

    /// Return the effective `LIST ACTIVE` refresh policy.
    #[must_use]
    pub fn effective_active_refresh(
        &self,
        general: &GeneralConfig,
    ) -> RefreshPolicy {
        self.active_refresh.unwrap_or(general.active_refresh)
    }

    /// Return the effective `LIST ACTIVE` TTL in seconds.
    #[must_use]
    pub fn effective_active_ttl_secs(
        &self,
        general: &GeneralConfig,
    ) -> u64 {
        self.active_ttl_secs.unwrap_or(general.active_ttl_secs)
    }

    /// Return the effective `LIST NEWSGROUPS` refresh policy.
    #[must_use]
    pub fn effective_description_refresh(
        &self,
        general: &GeneralConfig,
    ) -> RefreshPolicy {
        self.description_refresh
            .unwrap_or(general.description_refresh)
    }

    /// Return the effective `LIST NEWSGROUPS` TTL in seconds.
    #[must_use]
    pub fn effective_description_ttl_secs(
        &self,
        general: &GeneralConfig,
    ) -> u64 {
        self.description_ttl_secs
            .unwrap_or(general.description_ttl_secs)
    }

    /// Return the effective silent background credential gate.
    #[must_use]
    pub fn effective_background_auth(
        &self,
        general: &GeneralConfig,
    ) -> BackgroundAuthPolicy {
        self.background_auth.unwrap_or(general.background_auth)
    }

    /// Return the effective periodic overview sync interval (`0` =
    /// disabled).
    #[must_use]
    pub fn effective_auto_sync_interval_secs(
        &self,
        general: &GeneralConfig,
    ) -> u64 {
        self.auto_sync_interval_secs
            .unwrap_or(general.auto_sync_interval_secs)
    }

    /// Return the effective periodic active-list refresh interval
    /// (`0` = disabled).
    #[must_use]
    pub fn effective_auto_active_interval_secs(
        &self,
        general: &GeneralConfig,
    ) -> u64 {
        self.auto_active_interval_secs
            .unwrap_or(general.auto_active_interval_secs)
    }

    /// Return whether RFC 2177 background `IDLE` is enabled.
    #[must_use]
    pub fn effective_idle(&self) -> bool {
        if self.kind != ServerKind::Imap {
            return false;
        }
        self.idle.unwrap_or(true)
    }

    /// Return the list of mailboxes watched by background IMAP
    /// `IDLE`.
    #[must_use]
    pub fn effective_idle_mailboxes(&self) -> Vec<String> {
        if self.kind != ServerKind::Imap {
            return Vec::new();
        }
        match &self.idle_mailboxes {
            Some(list) if !list.is_empty() => list.clone(),
            _ => vec!["INBOX".to_owned()],
        }
    }

    /// Return the effective RFC 2177 `IDLE` renewal interval in
    /// seconds.
    #[must_use]
    pub fn effective_idle_renew_secs(&self) -> u64 {
        self.idle_renew_secs.unwrap_or(DEFAULT_IMAP_IDLE_RENEW_SECS)
    }

    /// Validate all invariants for this server definition.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidConfig`] on invalid host, port,
    /// connection limit, timeout, or insecure authentication config.
    pub fn validate(
        &self,
        name: &str,
        general: &GeneralConfig,
    ) -> Result<(), CoreError> {
        if self.kind == ServerKind::Maildir {
            self.validate_maildir_fields(name)?;
        } else {
            self.validate_remote_fields(name)?;
        }
        self.validate_limits_and_timeouts(name, general)?;
        self.validate_imap_idle(name)?;
        self.validate_auth(name)?;
        Ok(())
    }

    fn validate_maildir_fields(
        &self,
        name: &str,
    ) -> Result<(), CoreError> {
        let raw_path = self.path.as_deref().map(str::trim);
        match raw_path {
            Some(p)
                if !p.is_empty()
                    && !p.bytes().any(|b| b < 0x20 || b == 0x7f)
                    && (p.starts_with('/')
                        || p == "~"
                        || p.starts_with("~/")) => {}
            _ => {
                return Err(CoreError::InvalidConfig(format!(
                    concat!(
                        "servers.{name}.path must be an ",
                        "absolute or '~/' Maildir directory"
                    ),
                    name = name
                )));
            }
        }
        if self.auth.is_some() {
            return Err(CoreError::InvalidConfig(format!(
                concat!(
                    "servers.{name}: maildir servers do not ",
                    "accept remote auth credentials"
                ),
                name = name
            )));
        }
        if !self.host.trim().is_empty()
            || self.port.is_some()
            || self.tls.is_some()
            || self.compress.is_some()
            || self.max_conns.is_some()
            || self.allow_insecure_auth
        {
            return Err(CoreError::InvalidConfig(format!(
                concat!(
                    "servers.{name}: maildir servers do not ",
                    "accept host, port, tls, compress, ",
                    "max_conns, or allow_insecure_auth"
                ),
                name = name
            )));
        }
        if self.body_storage == Some(BodyStorage::Nnpk) {
            return Err(CoreError::InvalidConfig(format!(
                concat!(
                    "servers.{name}: body_storage = \"nnpk\" ",
                    "is incompatible with kind = \"maildir\""
                ),
                name = name
            )));
        }
        Ok(())
    }

    fn validate_remote_fields(
        &self,
        name: &str,
    ) -> Result<(), CoreError> {
        if self.path.is_some() {
            return Err(CoreError::InvalidConfig(format!(
                concat!(
                    "servers.{name}.path is only valid when ",
                    "kind = \"maildir\""
                ),
                name = name
            )));
        }
        if self.layout.is_some() || self.delete_mode.is_some() {
            return Err(CoreError::InvalidConfig(format!(
                concat!(
                    "servers.{name}: layout and delete_mode ",
                    "are only valid when kind = \"maildir\""
                ),
                name = name
            )));
        }
        if self.kind == ServerKind::Feed
            && self.read_only == Some(false)
        {
            return Err(CoreError::InvalidConfig(format!(
                concat!(
                    "servers.{name}: feed servers are ",
                    "strictly read-only and reject ",
                    "read_only = false"
                ),
                name = name
            )));
        }
        let host = self.host.trim();
        if host.is_empty()
            || host.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err(CoreError::InvalidConfig(format!(
                "servers.{name}.host is empty or invalid"
            )));
        }
        Ok(())
    }

    fn validate_limits_and_timeouts(
        &self,
        name: &str,
        general: &GeneralConfig,
    ) -> Result<(), CoreError> {
        if self.port == Some(0) {
            return Err(CoreError::InvalidConfig(format!(
                "servers.{name}.port must be within 1..=65535"
            )));
        }
        let max_conns = self.effective_max_conns();
        if max_conns == 0 || max_conns > MAX_SERVER_CONNS {
            return Err(CoreError::InvalidConfig(format!(
                concat!(
                    "servers.{0}.max_conns ",
                    "must be within 1..={1}"
                ),
                name, MAX_SERVER_CONNS
            )));
        }
        if self.effective_idle_timeout_secs(general) == 0 {
            return Err(CoreError::InvalidConfig(format!(
                "servers.{name}.idle_timeout_secs must be >= 1"
            )));
        }
        if self.effective_io_timeout_secs(general) == 0 {
            return Err(CoreError::InvalidConfig(format!(
                "servers.{name}.io_timeout_secs must be >= 1"
            )));
        }
        if self.effective_active_ttl_secs(general) == 0 {
            return Err(CoreError::InvalidConfig(format!(
                "servers.{name}.active_ttl_secs must be >= 1"
            )));
        }
        if self.effective_description_ttl_secs(general) == 0 {
            return Err(CoreError::InvalidConfig(format!(
                "servers.{name}.description_ttl_secs must be >= 1"
            )));
        }
        Ok(())
    }

    fn validate_imap_idle(
        &self,
        name: &str,
    ) -> Result<(), CoreError> {
        if self.kind != ServerKind::Imap {
            if self.idle.is_some()
                || self.idle_mailboxes.is_some()
                || self.idle_renew_secs.is_some()
            {
                return Err(CoreError::InvalidConfig(format!(
                    concat!(
                        "servers.{name}: idle, idle_mailboxes, and ",
                        "idle_renew_secs are only valid when ",
                        "kind = \"imap\""
                    ),
                    name = name
                )));
            }
            return Ok(());
        }
        let renew = self.effective_idle_renew_secs();
        if renew == 0 || renew > MAX_IMAP_IDLE_RENEW_SECS {
            return Err(CoreError::InvalidConfig(format!(
                concat!(
                    "servers.{0}.idle_renew_secs ",
                    "must be within 1..={1}"
                ),
                name, MAX_IMAP_IDLE_RENEW_SECS
            )));
        }
        if let Some(mboxes) = &self.idle_mailboxes {
            for mb in mboxes {
                validate_non_control(name, "idle_mailboxes", mb)?;
            }
        }
        Ok(())
    }

    fn validate_auth(&self, name: &str) -> Result<(), CoreError> {
        if let Some(auth) = &self.auth {
            auth.validate(name)?;
            if self.effective_tls() == TlsMode::None
                && !self.allow_insecure_auth
            {
                return Err(CoreError::InvalidConfig(format!(
                    concat!(
                        "servers.{0} configures auth with ",
                        "tls = \"none\"; enable TLS or set ",
                        "allow_insecure_auth = true"
                    ),
                    name
                )));
            }
        }
        Ok(())
    }

    /// Build a strictly redacted metadata view safe for SQLite
    /// `server.config` storage and diagnostics.
    ///
    /// Contains zero passwords, usernames, pass entry paths, or
    /// command arguments.
    #[must_use]
    pub fn redacted(
        &self,
        general: &GeneralConfig,
    ) -> RedactedServerConfig {
        RedactedServerConfig {
            host: self.host.clone(),
            path: self.path.clone(),
            layout: (self.kind == ServerKind::Maildir)
                .then(|| self.effective_layout()),
            delete_mode: (self.kind == ServerKind::Maildir)
                .then(|| self.effective_delete_mode()),
            body_storage: self.effective_body_storage(general),
            port: self.effective_port(),
            endpoint: self.endpoint(),
            tls: self.effective_tls(),
            compress: self.effective_compress(),
            read_only: self.effective_read_only(),
            allow_insecure_auth: self.allow_insecure_auth,
            max_conns: self.effective_max_conns(),
            overview_depth: self.effective_overview_depth(general),
            idle_timeout_secs: self
                .effective_idle_timeout_secs(general),
            io_timeout_secs: self.effective_io_timeout_secs(general),
            active_refresh: self.effective_active_refresh(general),
            active_ttl_secs: self.effective_active_ttl_secs(general),
            description_refresh: self
                .effective_description_refresh(general),
            description_ttl_secs: self
                .effective_description_ttl_secs(general),
            background_auth: self.effective_background_auth(general),
            auto_sync_interval_secs: self
                .effective_auto_sync_interval_secs(general),
            auto_active_interval_secs: self
                .effective_auto_active_interval_secs(general),
            idle: (self.kind == ServerKind::Imap)
                .then(|| self.effective_idle()),
            idle_mailboxes: (self.kind == ServerKind::Imap)
                .then(|| self.effective_idle_mailboxes()),
            idle_renew_secs: (self.kind == ServerKind::Imap)
                .then(|| self.effective_idle_renew_secs()),
            auth: self.auth.as_ref().map(|a| RedactedAuthConfig {
                provider: a.provider_name().to_owned(),
                mode: a.mode(),
            }),
        }
    }

    /// Serialize [`Self::redacted`] to compact JSON for SQLite
    /// `server.config`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidConfig`] if JSON serialization
    /// fails.
    pub fn to_redacted_json(
        &self,
        general: &GeneralConfig,
    ) -> Result<String, CoreError> {
        serde_json::to_string(&self.redacted(general))
            .map_err(|err| CoreError::InvalidConfig(err.to_string()))
    }

    /// Serialize this single server definition to TOML (without any
    /// secret password values) for kill/yank snapshots.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidConfig`] on TOML serialization
    /// failure.
    pub fn to_toml_snippet(&self) -> Result<String, CoreError> {
        toml::to_string_pretty(self)
            .map_err(|err| CoreError::InvalidConfig(err.to_string()))
    }

    /// Parse a single [`ServerConfig`] TOML snippet previously
    /// produced by [`Self::to_toml_snippet`].
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidConfig`] on TOML syntax or
    /// validation failure.
    pub fn parse_toml_snippet(
        name: &str,
        raw: &str,
        general: &GeneralConfig,
    ) -> Result<Self, CoreError> {
        validate_server_name(name)?;
        let srv: Self = toml::from_str(raw).map_err(|err| {
            CoreError::InvalidConfig(err.to_string())
        })?;
        srv.validate(name, general)?;
        Ok(srv)
    }
}
