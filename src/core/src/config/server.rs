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

use serde::{Deserialize, Serialize};

use super::auth::AuthConfig;
use super::general::{
    BackgroundAuthPolicy, DEFAULT_LOCAL_MAX_CONNS,
    DEFAULT_REMOTE_MAX_CONNS, GeneralConfig, MAX_SERVER_CONNS,
    RefreshPolicy,
};
use super::redacted::{RedactedAuthConfig, RedactedServerConfig};
use super::{is_loopback_host, validate_server_name};
use crate::CoreError;

const fn default_read_only() -> bool {
    true
}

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
    Rss,
    /// Outbound SMTP submission server.
    Smtp,
}

impl ServerKind {
    /// Return the canonical database `server.kind` string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Nntp => "nntp",
            Self::Imap => "imap",
            Self::Rss => "rss",
            Self::Smtp => "smtp",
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
    /// Hostname or IP literal.
    pub host: String,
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
    /// Enforce read-only client typestate and verb guard.
    #[serde(default = "default_read_only")]
    pub read_only: bool,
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
    /// Optional pluggable credential source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<AuthConfig>,
}

impl ServerConfig {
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
        match self.port {
            Some(119) => TlsMode::Starttls,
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
            (ServerKind::Rss, TlsMode::None) => 80,
            (
                ServerKind::Rss,
                TlsMode::Implicit | TlsMode::Starttls,
            ) => 443,
        }
    }

    /// Return the formatted `host:port` endpoint string (bracketing
    /// IPv6 literals).
    #[must_use]
    pub fn endpoint(&self) -> String {
        let port = self.effective_port();
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{port}", self.host)
        } else {
            format!("{}:{port}", self.host)
        }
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
                general.default_overview_depth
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
        let host = self.host.trim();
        if host.is_empty()
            || host.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err(CoreError::InvalidConfig(format!(
                "servers.{name}.host is empty or invalid"
            )));
        }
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
            port: self.effective_port(),
            endpoint: self.endpoint(),
            tls: self.effective_tls(),
            compress: self.effective_compress(),
            read_only: self.read_only,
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
