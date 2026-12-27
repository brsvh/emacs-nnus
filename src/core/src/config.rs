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

//! Declarative `config.toml` model and redacted metadata export.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::CoreError;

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

/// Top-level `config.toml` document.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct NnusConfig {
    /// Global defaults shared across servers.
    #[serde(default)]
    pub general: GeneralConfig,
    /// Declarative Agent fetch and local expiry policies.
    #[serde(
        default,
        skip_serializing_if = "AgentConfig::is_default"
    )]
    pub agent: AgentConfig,
    /// Named server definitions keyed by server name.
    #[serde(default)]
    pub servers: BTreeMap<String, ServerConfig>,
}

impl NnusConfig {
    /// Parse and validate a `config.toml` string (zero I/O).
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidConfig`] on TOML syntax errors or
    /// invalid configuration invariants.
    pub fn parse_toml(raw: &str) -> Result<Self, CoreError> {
        let cfg: Self = toml::from_str(raw).map_err(|err| {
            CoreError::InvalidConfig(err.to_string())
        })?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate all global and per-server invariants.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidConfig`] on any invalid field.
    pub fn validate(&self) -> Result<(), CoreError> {
        if self.general.idle_timeout_secs == 0 {
            return Err(CoreError::InvalidConfig(
                "general.idle_timeout_secs must be >= 1".to_owned(),
            ));
        }
        if self.general.io_timeout_secs == 0 {
            return Err(CoreError::InvalidConfig(
                "general.io_timeout_secs must be >= 1".to_owned(),
            ));
        }
        if self.general.active_ttl_secs == 0 {
            return Err(CoreError::InvalidConfig(
                "general.active_ttl_secs must be >= 1".to_owned(),
            ));
        }
        if self.general.description_ttl_secs == 0 {
            return Err(CoreError::InvalidConfig(
                "general.description_ttl_secs must be >= 1"
                    .to_owned(),
            ));
        }
        for (name, srv) in &self.servers {
            validate_server_name(name)?;
            srv.validate(name, &self.general)?;
        }
        self.agent.validate()?;
        Ok(())
    }

    /// Look up a configured server by name.
    #[must_use]
    pub fn server(&self, name: &str) -> Option<&ServerConfig> {
        self.servers.get(name)
    }

    /// Validate and serialize this configuration to canonical TOML.
    ///
    /// Contains zero secret values (passphrases are never stored in
    /// `NnusConfig`).
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidConfig`] if validation or TOML
    /// serialization fails.
    pub fn to_toml_string(&self) -> Result<String, CoreError> {
        self.validate()?;
        toml::to_string_pretty(self)
            .map_err(|err| CoreError::InvalidConfig(err.to_string()))
    }
}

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

/// Global configuration defaults under `[general]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeneralConfig {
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

const fn default_active_ttl_secs() -> u64 {
    DEFAULT_ACTIVE_TTL_SECS
}

const fn default_description_ttl_secs() -> u64 {
    DEFAULT_DESCRIPTION_TTL_SECS
}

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

/// When to authenticate on an NNTP connection.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AuthMode {
    /// Authenticate immediately after `MODE READER` whenever
    /// credentials are configured.
    #[default]
    Proactive,
    /// Authenticate only after `480 Authentication required`.
    OnDemand,
}

impl AuthMode {
    /// Return the canonical configuration string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proactive => "proactive",
            Self::OnDemand => "on-demand",
        }
    }
}

/// Stdout parsing format for `provider = "command"`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum CommandOutputFormat {
    /// Treat the first non-empty line as the password.
    #[default]
    FirstLine,
    /// Parse first line as password and subsequent `key: value` lines
    /// like password-store entries.
    PassKv,
}

/// Pluggable credential provider configuration under
/// `[servers.<name>.auth]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "lowercase")]
#[non_exhaustive]
pub enum AuthConfig {
    /// Standard Unix password store (`pass show -- <entry>`).
    ///
    /// When `entry` is omitted, `nnus` discovers a unique matching
    /// `.gpg` entry under `${PASSWORD_STORE_DIR:-~/.password-store}/`
    /// using Emacs `auth-source-pass.el` suffix precedence.
    Pass {
        /// Optional explicit password-store entry path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry: Option<String>,
        /// Optional explicit account username override.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        /// Authentication trigger policy.
        #[serde(default)]
        mode: AuthMode,
        /// Optional subprocess timeout in seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
    /// Generic external credential helper invoked directly via `argv`
    /// without a shell.
    Command {
        /// Non-empty executable path and argument vector.
        argv: Vec<String>,
        /// Optional explicit account username.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        /// Stdout parser format.
        #[serde(default)]
        format: CommandOutputFormat,
        /// Authentication trigger policy.
        #[serde(default)]
        mode: AuthMode,
        /// Optional subprocess timeout in seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
    /// Emacs `.authinfo.gpg`, `.authinfo`, or `.netrc` file.
    Authinfo {
        /// Optional explicit file path (defaults to searching
        /// `~/.authinfo.gpg`, `~/.authinfo`, `~/.netrc`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file: Option<PathBuf>,
        /// Optional username filter when matching entries.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        /// Optional port/protocol token filter (e.g. `"nntps"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<String>,
        /// Authentication trigger policy.
        #[serde(default)]
        mode: AuthMode,
        /// Optional GPG decryption timeout in seconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_secs: Option<u64>,
    },
    /// Restricted secret file (`0600`/`0400`, never under `/tmp`).
    File {
        /// Path to the restricted password file.
        path: PathBuf,
        /// Account username associated with the secret file.
        username: String,
        /// Authentication trigger policy.
        #[serde(default)]
        mode: AuthMode,
    },
}

impl AuthConfig {
    /// Return the canonical provider name.
    #[must_use]
    pub const fn provider_name(&self) -> &'static str {
        match self {
            Self::Pass { .. } => "pass",
            Self::Command { .. } => "command",
            Self::Authinfo { .. } => "authinfo",
            Self::File { .. } => "file",
        }
    }

    /// Return the configured authentication trigger mode.
    #[must_use]
    pub const fn mode(&self) -> AuthMode {
        match self {
            Self::Pass { mode, .. }
            | Self::Command { mode, .. }
            | Self::Authinfo { mode, .. }
            | Self::File { mode, .. } => *mode,
        }
    }

    /// Return whether resolving this provider is guaranteed not to
    /// invoke an interactive `pinentry` prompt.
    #[must_use]
    pub fn is_noninteractive(&self) -> bool {
        match self {
            Self::File { .. } => true,
            Self::Authinfo { file: Some(p), .. } => {
                p.extension().and_then(|e| e.to_str()) != Some("gpg")
            }
            Self::Pass { .. }
            | Self::Command { .. }
            | Self::Authinfo { file: None, .. } => false,
        }
    }

    /// Return the effective subprocess timeout in seconds.
    #[must_use]
    pub fn timeout_secs(&self) -> u64 {
        match self {
            Self::Pass { timeout_secs, .. }
            | Self::Command { timeout_secs, .. }
            | Self::Authinfo { timeout_secs, .. } => {
                timeout_secs.unwrap_or(DEFAULT_AUTH_TIMEOUT_SECS)
            }
            Self::File { .. } => DEFAULT_AUTH_TIMEOUT_SECS,
        }
    }

    /// Validate static configuration constraints for this provider.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidConfig`] on invalid arguments,
    /// shell wrappers, path traversal, or disallowed `/tmp` paths.
    pub fn validate(
        &self,
        server_name: &str,
    ) -> Result<(), CoreError> {
        let timeout = self.timeout_secs();
        if timeout == 0 || timeout > MAX_AUTH_TIMEOUT_SECS {
            return Err(CoreError::InvalidConfig(format!(
                concat!(
                    "servers.{0}.auth.timeout_secs ",
                    "must be within 1..={1}"
                ),
                server_name, MAX_AUTH_TIMEOUT_SECS
            )));
        }

        match self {
            Self::Pass {
                entry, username, ..
            } => {
                if let Some(e) = entry {
                    validate_pass_entry(server_name, e)?;
                }
                if let Some(u) = username {
                    validate_non_control(
                        server_name,
                        "auth.username",
                        u,
                    )?;
                }
            }
            Self::Command {
                argv,
                username,
                format,
                ..
            } => {
                validate_command_argv(server_name, argv)?;
                if let Some(u) = username {
                    validate_non_control(
                        server_name,
                        "auth.username",
                        u,
                    )?;
                } else if *format == CommandOutputFormat::FirstLine {
                    return Err(CoreError::InvalidConfig(format!(
                        concat!(
                            "servers.{0}.auth.username is required ",
                            "when format = \"first-line\""
                        ),
                        server_name
                    )));
                }
            }
            Self::Authinfo {
                file,
                username,
                port,
                ..
            } => {
                if let Some(p) = file
                    && p.as_os_str().is_empty()
                {
                    return Err(CoreError::InvalidConfig(format!(
                        "servers.{server_name}.auth.file is empty"
                    )));
                }
                if let Some(u) = username {
                    validate_non_control(
                        server_name,
                        "auth.username",
                        u,
                    )?;
                }
                if let Some(p) = port {
                    validate_non_control(
                        server_name,
                        "auth.port",
                        p,
                    )?;
                }
            }
            Self::File { path, username, .. } => {
                if path.as_os_str().is_empty() {
                    return Err(CoreError::InvalidConfig(format!(
                        "servers.{server_name}.auth.path is empty"
                    )));
                }
                if is_disallowed_tmp_path(path) {
                    return Err(CoreError::InvalidConfig(format!(
                        concat!(
                            "servers.{0}.auth.path ",
                            "must not reside under /tmp"
                        ),
                        server_name
                    )));
                }
                validate_non_control(
                    server_name,
                    "auth.username",
                    username,
                )?;
            }
        }
        Ok(())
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

/// Strictly non-sensitive metadata persisted into SQLite
/// `server.config`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedServerConfig {
    /// Target hostname or IP literal.
    pub host: String,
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

/// Return whether `host` refers to a loopback address.
#[must_use]
pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim().trim_matches(['[', ']']);
    trimmed.eq_ignore_ascii_case("localhost")
        || trimmed == "::1"
        || trimmed.starts_with("127.")
}

/// Return whether `path` resides at or underneath `/tmp`.
#[must_use]
pub fn is_disallowed_tmp_path(path: &Path) -> bool {
    let mut comps = path.components();
    matches!(
        (comps.next(), comps.next()),
        (Some(Component::RootDir), Some(Component::Normal(seg)))
            if seg == "tmp"
    )
}

/// Validate a `[servers.<name>]` key (ASCII identifier, not the
/// reserved built-in `"local"` server).
///
/// # Errors
///
/// Returns [`CoreError::InvalidConfig`] when `name` is invalid or
/// reserved.
pub fn validate_server_name(name: &str) -> Result<(), CoreError> {
    if name.is_empty()
        || name == "local"
        || name.len() > 64
        || !name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'-' | b'_' | b'.')
        })
    {
        return Err(CoreError::InvalidConfig(format!(
            "invalid server name '{name}'"
        )));
    }
    Ok(())
}

/// Validate an `[agent.categories.<name>]` identifier.
///
/// # Errors
///
/// Returns [`CoreError::InvalidConfig`] when `name` is empty, longer
/// than 64 bytes, or contains disallowed characters.
pub fn validate_category_name(name: &str) -> Result<(), CoreError> {
    if name.is_empty()
        || name.len() > 64
        || !name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'-' | b'_' | b'.')
        })
    {
        return Err(CoreError::InvalidConfig(format!(
            "invalid agent category name '{name}'"
        )));
    }
    Ok(())
}

/// Declarative body-fetching policy for an Agent category.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AgentFetchMode {
    /// Fetch bodies only on demand or via explicit downloadable mark.
    #[default]
    None,
    /// Fetch up to `recent_count` newest eligible articles per group.
    Recent,
    /// Fetch all eligible unfetched articles in the group.
    All,
}

impl AgentFetchMode {
    /// Return the canonical TOML/JSON value string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Recent => "recent",
            Self::All => "all",
        }
    }
}

/// Declarative Agent category policy (`[agent.categories.<name>]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentCategoryConfig {
    /// Automatic body download mode (`none`, `recent`, `all`).
    #[serde(default)]
    pub fetch_mode: AgentFetchMode,
    /// Maximum recent articles fetched per group in `recent` mode.
    #[serde(default = "default_agent_recent_count")]
    pub recent_count: u32,
    /// Maximum article size in bytes eligible for automatic fetch
    /// (`0` means unlimited).
    #[serde(default)]
    pub max_bytes: u64,
    /// Maximum line count eligible for automatic fetch
    /// (`0` means unlimited).
    #[serde(default)]
    pub max_lines: u32,
    /// Restrict automatic policy fetches to unread articles.
    #[serde(default = "default_true")]
    pub unread_only: bool,
    /// Local cache body retention in days for read articles.
    #[serde(default = "default_expire_read_days")]
    pub expire_read_days: u32,
    /// Local cache body retention in days for unread articles.
    #[serde(default = "default_expire_unread_days")]
    pub expire_unread_days: u32,
    /// Days before `E`-marked articles expire (`0` immediate).
    #[serde(default = "default_expirable_wait_days")]
    pub expirable_wait_days: u32,
    /// Days before `Overview` headers transition to `Forgotten`
    /// (`0` disables automatic header forgetting).
    #[serde(default)]
    pub forget_after_days: u32,
    /// Newsgroup names explicitly assigned to this category.
    #[serde(default)]
    pub groups: Vec<String>,
}

impl Default for AgentCategoryConfig {
    fn default() -> Self {
        Self {
            fetch_mode: AgentFetchMode::None,
            recent_count: DEFAULT_AGENT_RECENT_COUNT,
            max_bytes: 0,
            max_lines: 0,
            unread_only: true,
            expire_read_days: DEFAULT_EXPIRE_READ_DAYS,
            expire_unread_days: DEFAULT_EXPIRE_UNREAD_DAYS,
            expirable_wait_days: DEFAULT_EXPIRABLE_WAIT_DAYS,
            forget_after_days: 0,
            groups: Vec::new(),
        }
    }
}

impl AgentCategoryConfig {
    /// Validate category fields.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidConfig`] on invalid group entries.
    pub fn validate(&self, name: &str) -> Result<(), CoreError> {
        for grp in &self.groups {
            if grp.trim().is_empty()
                || grp.bytes().any(|b| b < 0x20 || b == 0x7f)
            {
                return Err(CoreError::InvalidConfig(format!(
                    concat!(
                        "agent.categories.{0}.groups contains ",
                        "an empty or control-character group name"
                    ),
                    name
                )));
            }
        }
        Ok(())
    }
}

/// Top-level `[agent]` declarative policy section in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    /// Global plugged (`true`) vs unplugged/offline (`false`) state.
    #[serde(default = "default_true")]
    pub plugged: bool,
    /// Names of servers enrolled under Agent batch fetching.
    #[serde(default)]
    pub covered_servers: Vec<String>,
    /// Automatically persist articles when ticked (`!`).
    #[serde(default)]
    pub auto_persist_ticked: bool,
    /// Named declarative fetch and expiry policy categories.
    #[serde(default)]
    pub categories: BTreeMap<String, AgentCategoryConfig>,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            plugged: true,
            covered_servers: Vec::new(),
            auto_persist_ticked: false,
            categories: BTreeMap::new(),
        }
    }
}

impl AgentConfig {
    /// Return whether every field equals [`Self::default`].
    #[must_use]
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }

    /// Validate all `[agent]` fields and categories.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidConfig`] on invalid server or
    /// category names.
    pub fn validate(&self) -> Result<(), CoreError> {
        for srv in &self.covered_servers {
            validate_server_name(srv)?;
        }
        for (name, cat) in &self.categories {
            validate_category_name(name)?;
            cat.validate(name)?;
        }
        Ok(())
    }

    /// Return whether `server_name` is enrolled in the Agent.
    #[must_use]
    pub fn is_server_covered(&self, server_name: &str) -> bool {
        self.covered_servers.iter().any(|s| s == server_name)
    }

    /// Enroll `server_name` in the Agent, returning `true` if added.
    pub fn enroll_server(&mut self, server_name: &str) -> bool {
        if self.is_server_covered(server_name) {
            return false;
        }
        self.covered_servers.push(server_name.to_owned());
        self.covered_servers.sort();
        self.covered_servers.dedup();
        true
    }

    /// Remove `server_name` from Agent, returning `true` if found.
    pub fn remove_server(&mut self, server_name: &str) -> bool {
        let before = self.covered_servers.len();
        self.covered_servers.retain(|s| s != server_name);
        self.covered_servers.len() != before
    }

    /// Return a map containing `"default"` plus all configured
    /// categories.
    #[must_use]
    pub fn all_categories_with_default(
        &self,
    ) -> BTreeMap<String, AgentCategoryConfig> {
        let mut out = self.categories.clone();
        out.entry(DEFAULT_AGENT_CATEGORY.to_owned()).or_default();
        out
    }

    /// Resolve the effective category and policy for `group_name`.
    #[must_use]
    pub fn effective_category_for_group(
        &self,
        group_name: &str,
    ) -> (String, AgentCategoryConfig) {
        for (name, cat) in &self.categories {
            if name != DEFAULT_AGENT_CATEGORY
                && cat.groups.iter().any(|g| g == group_name)
            {
                return (name.clone(), cat.clone());
            }
        }
        let def = self
            .categories
            .get(DEFAULT_AGENT_CATEGORY)
            .cloned()
            .unwrap_or_default();
        (DEFAULT_AGENT_CATEGORY.to_owned(), def)
    }

    /// Assign `group_name` to `category`, removing it from any
    /// previous category first.
    pub fn assign_group(&mut self, category: &str, group_name: &str) {
        for cat in self.categories.values_mut() {
            cat.groups.retain(|g| g != group_name);
        }
        if category != DEFAULT_AGENT_CATEGORY {
            let entry = self
                .categories
                .entry(category.to_owned())
                .or_default();
            entry.groups.push(group_name.to_owned());
            entry.groups.sort();
            entry.groups.dedup();
        }
    }

    /// Remove `group_name` from any explicit category assignment.
    pub fn unassign_group(&mut self, group_name: &str) -> bool {
        let mut removed = false;
        for cat in self.categories.values_mut() {
            let before = cat.groups.len();
            cat.groups.retain(|g| g != group_name);
            if cat.groups.len() != before {
                removed = true;
            }
        }
        removed
    }
}

const fn default_true() -> bool {
    true
}

const fn default_agent_recent_count() -> u32 {
    DEFAULT_AGENT_RECENT_COUNT
}

const fn default_expire_read_days() -> u32 {
    DEFAULT_EXPIRE_READ_DAYS
}

const fn default_expire_unread_days() -> u32 {
    DEFAULT_EXPIRE_UNREAD_DAYS
}

const fn default_expirable_wait_days() -> u32 {
    DEFAULT_EXPIRABLE_WAIT_DAYS
}

fn validate_non_control(
    server_name: &str,
    field: &str,
    value: &str,
) -> Result<(), CoreError> {
    if value.trim().is_empty()
        || value.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(CoreError::InvalidConfig(format!(
            concat!(
                "servers.{0}.{1} is empty or ",
                "contains control characters"
            ),
            server_name, field
        )));
    }
    Ok(())
}

fn validate_pass_entry(
    server_name: &str,
    entry: &str,
) -> Result<(), CoreError> {
    validate_non_control(server_name, "auth.entry", entry)?;
    let path = Path::new(entry);
    if path.is_absolute()
        || path.components().any(|c| {
            matches!(c, Component::ParentDir | Component::RootDir)
        })
    {
        return Err(CoreError::InvalidConfig(format!(
            concat!(
                "servers.{0}.auth.entry must be ",
                "a relative path without '..'"
            ),
            server_name
        )));
    }
    Ok(())
}

fn validate_command_argv(
    server_name: &str,
    argv: &[String],
) -> Result<(), CoreError> {
    let Some(program) = argv.first() else {
        return Err(CoreError::InvalidConfig(format!(
            "servers.{server_name}.auth.argv must not be empty"
        )));
    };
    if program.trim().is_empty()
        || argv
            .iter()
            .any(|arg| arg.bytes().any(|b| b < 0x20 || b == 0x7f))
    {
        return Err(CoreError::InvalidConfig(format!(
            concat!(
                "servers.{0}.auth.argv contains ",
                "empty program or control characters"
            ),
            server_name
        )));
    }

    let basename = Path::new(program)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(program);
    let is_posix_shell = matches!(
        basename,
        "sh" | "bash"
            | "dash"
            | "zsh"
            | "ash"
            | "ksh"
            | "csh"
            | "tcsh"
            | "fish"
    );
    let invokes_shell_cmd = argv.iter().skip(1).any(|arg| {
        arg == "-c"
            || arg == "--command"
            || (arg.starts_with('-')
                && !arg.starts_with("--")
                && arg.bytes().skip(1).any(|b| b == b'c'))
    });
    if is_posix_shell && invokes_shell_cmd {
        return Err(CoreError::InvalidConfig(format!(
            concat!(
                "servers.{0}.auth.argv ",
                "must not invoke a shell with -c"
            ),
            server_name
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_server_config_and_redacts_secrets()
    -> Result<(), CoreError> {
        let raw = r#"
[general]
default_overview_depth = 5000
idle_timeout_secs = 120
io_timeout_secs = 30

[servers.local-inn]
kind = "nntp"
host = "127.0.0.1"
port = 1119
tls = "none"
compress = "off"
read_only = true

[servers.gmane]
kind = "nntp"
host = "news.gmane.io"
port = 119
tls = "starttls"
compress = "auto"

[servers.eternal-september]
kind = "nntp"
host = "news.eternal-september.org"
port = 563
tls = "implicit"
compress = "auto"

[servers.eternal-september.auth]
provider = "pass"
entry = "news.eternal-september.org/private-user"
mode = "proactive"

[servers.solani]
kind = "nntp"
host = "news.solani.org"
port = 563
tls = "implicit"

[servers.solani.auth]
provider = "pass"
"#;
        let cfg = NnusConfig::parse_toml(raw)?;
        let Some(local) = cfg.server("local-inn") else {
            return Err(CoreError::InvalidConfig(
                "missing local-inn".to_owned(),
            ));
        };
        assert_eq!(local.effective_overview_depth(&cfg.general), 0);
        assert_eq!(local.effective_max_conns(), 4);

        let Some(gmane) = cfg.server("gmane") else {
            return Err(CoreError::InvalidConfig(
                "missing gmane".to_owned(),
            ));
        };
        assert_eq!(gmane.effective_tls(), TlsMode::Starttls);
        assert_eq!(gmane.effective_port(), 119);
        assert_eq!(
            gmane.effective_overview_depth(&cfg.general),
            5000
        );

        let Some(es) = cfg.server("eternal-september") else {
            return Err(CoreError::InvalidConfig(
                "missing eternal-september".to_owned(),
            ));
        };
        let json = es.to_redacted_json(&cfg.general)?;
        assert!(!json.contains("private-user"));
        assert!(json.contains("\"provider\":\"pass\""));
        assert!(json.contains("\"mode\":\"proactive\""));

        let Some(solani) = cfg.server("solani") else {
            return Err(CoreError::InvalidConfig(
                "missing solani".to_owned(),
            ));
        };
        assert!(matches!(
            solani.auth,
            Some(AuthConfig::Pass { entry: None, .. })
        ));
        Ok(())
    }

    #[test]
    fn rejects_shell_c_and_plaintext_auth_and_tmp_file() {
        let shell_cfg = r#"
[servers.bad]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.bad.auth]
provider = "command"
username = "alice"
argv = ["/bin/sh", "-c", "cat /secret"]
"#;
        assert!(NnusConfig::parse_toml(shell_cfg).is_err());

        let plain_auth = r#"
[servers.bad]
host = "news.example.org"
port = 119
tls = "none"
[servers.bad.auth]
provider = "pass"
"#;
        assert!(NnusConfig::parse_toml(plain_auth).is_err());

        let tmp_file = r#"
[servers.bad]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.bad.auth]
provider = "file"
username = "alice"
path = "/tmp/nnus-secret"
"#;
        assert!(NnusConfig::parse_toml(tmp_file).is_err());

        let reserved_local = r#"
[servers.local]
host = "127.0.0.1"
"#;
        assert!(NnusConfig::parse_toml(reserved_local).is_err());
    }

    #[test]
    fn serializes_and_roundtrips_config_and_server_snippet()
    -> Result<(), CoreError> {
        let raw = r#"
[general]
default_overview_depth = 200
idle_timeout_secs = 90
io_timeout_secs = 25

[servers.gmane]
kind = "nntp"
host = "news.gmane.io"
port = 119
tls = "starttls"
compress = "auto"
read_only = true
"#;
        let cfg = NnusConfig::parse_toml(raw)?;
        let rendered = cfg.to_toml_string()?;
        let reparsed = NnusConfig::parse_toml(&rendered)?;
        assert_eq!(cfg, reparsed);

        let Some(gmane) = cfg.server("gmane") else {
            return Err(CoreError::InvalidConfig(
                "missing gmane".to_owned(),
            ));
        };
        let snippet = gmane.to_toml_snippet()?;
        let restored = ServerConfig::parse_toml_snippet(
            "gmane-copy",
            &snippet,
            &cfg.general,
        )?;
        assert_eq!(&restored, gmane);
        Ok(())
    }

    #[test]
    fn parses_refresh_ttl_background_auth_and_timers()
    -> Result<(), CoreError> {
        let raw = r#"
[general]
active_refresh = "manual"
active_ttl_secs = 3600
description_refresh = "always"
description_ttl_secs = 7200
background_auth = "anonymous-only"
auto_sync_interval_secs = 600
auto_active_interval_secs = 1800

[servers.s1]
kind = "nntp"
host = "news.example.org"
active_refresh = "ttl"
active_ttl_secs = 120
background_auth = "allow-cold"
auto_active_interval_secs = 0

[servers.s2]
kind = "nntp"
host = "news.example.net"
[servers.s2.auth]
provider = "file"
path = "/etc/nnus/secret"
username = "alice"
"#;
        let cfg = NnusConfig::parse_toml(raw)?;
        assert_eq!(cfg.general.active_refresh, RefreshPolicy::Manual);
        assert_eq!(cfg.general.active_ttl_secs, 3600);
        assert_eq!(
            cfg.general.description_refresh,
            RefreshPolicy::Always
        );
        assert_eq!(cfg.general.description_ttl_secs, 7200);
        assert_eq!(
            cfg.general.background_auth,
            BackgroundAuthPolicy::AnonymousOnly
        );
        assert_eq!(cfg.general.auto_sync_interval_secs, 600);
        assert_eq!(cfg.general.auto_active_interval_secs, 1800);

        let s1 = cfg.server("s1").ok_or_else(|| {
            CoreError::InvalidConfig("missing s1".to_owned())
        })?;
        assert_eq!(
            s1.effective_active_refresh(&cfg.general),
            RefreshPolicy::Ttl
        );
        assert_eq!(s1.effective_active_ttl_secs(&cfg.general), 120);
        assert_eq!(
            s1.effective_background_auth(&cfg.general),
            BackgroundAuthPolicy::AllowCold
        );
        assert_eq!(
            s1.effective_auto_active_interval_secs(&cfg.general),
            0
        );
        assert_eq!(
            s1.effective_auto_sync_interval_secs(&cfg.general),
            600
        );

        let s2 = cfg.server("s2").ok_or_else(|| {
            CoreError::InvalidConfig("missing s2".to_owned())
        })?;
        assert!(
            s2.auth
                .as_ref()
                .is_some_and(AuthConfig::is_noninteractive)
        );
        assert_eq!(
            s2.effective_active_refresh(&cfg.general),
            RefreshPolicy::Manual
        );

        // Zero TTLs must be rejected both globally and per-server.
        let bad_global = "[general]\nactive_ttl_secs = 0\n";
        assert!(NnusConfig::parse_toml(bad_global).is_err());
        let bad_srv = concat!(
            "[servers.x]\nkind = \"nntp\"\n",
            "host = \"news.example.org\"\n",
            "description_ttl_secs = 0\n"
        );
        assert!(NnusConfig::parse_toml(bad_srv).is_err());
        Ok(())
    }

    #[test]
    fn agent_config_parses_validates_and_resolves_categories()
    -> Result<(), CoreError> {
        let raw = concat!(
            "[agent]\n",
            "plugged = false\n",
            "covered_servers = [\"local-inn\"]\n",
            "auto_persist_ticked = true\n",
            "\n",
            "[agent.categories.default]\n",
            "fetch_mode = \"none\"\n",
            "expire_read_days = 10\n",
            "\n",
            "[agent.categories.emacs]\n",
            "fetch_mode = \"recent\"\n",
            "recent_count = 50\n",
            "max_bytes = 65536\n",
            "max_lines = 500\n",
            "unread_only = false\n",
            "expire_read_days = 14\n",
            "expire_unread_days = 60\n",
            "expirable_wait_days = 3\n",
            "forget_after_days = 90\n",
            "groups = [\"gmane.emacs.devel\"]\n",
        );
        let mut cfg = NnusConfig::parse_toml(raw)?;
        assert!(!cfg.agent.plugged);
        assert!(cfg.agent.auto_persist_ticked);
        assert!(cfg.agent.is_server_covered("local-inn"));

        let (cat_name, cat) = cfg
            .agent
            .effective_category_for_group("gmane.emacs.devel");
        assert_eq!(cat_name, "emacs");
        assert_eq!(cat.fetch_mode, AgentFetchMode::Recent);
        assert_eq!(cat.recent_count, 50);
        assert_eq!(cat.max_bytes, 65_536);
        assert_eq!(cat.forget_after_days, 90);

        let (def_name, def_cat) = cfg
            .agent
            .effective_category_for_group("comp.security.ssh");
        assert_eq!(def_name, "default");
        assert_eq!(def_cat.expire_read_days, 10);

        cfg.agent.assign_group("emacs", "comp.security.ssh");
        assert_eq!(
            cfg.agent
                .effective_category_for_group("comp.security.ssh")
                .0,
            "emacs"
        );
        assert!(cfg.agent.unassign_group("comp.security.ssh"));
        assert_eq!(
            cfg.agent
                .effective_category_for_group("comp.security.ssh")
                .0,
            "default"
        );

        let rendered = cfg.to_toml_string()?;
        let reparsed = NnusConfig::parse_toml(&rendered)?;
        assert_eq!(reparsed, cfg);

        let bad_cat = "[agent.categories.\"bad name\"]\n";
        assert!(NnusConfig::parse_toml(bad_cat).is_err());
        Ok(())
    }
}
