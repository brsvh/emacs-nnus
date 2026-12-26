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

/// Top-level `config.toml` document.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct NnusConfig {
    /// Global defaults shared across servers.
    #[serde(default)]
    pub general: GeneralConfig,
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
        for (name, srv) in &self.servers {
            validate_server_name(name)?;
            srv.validate(name, &self.general)?;
        }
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
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            default_overview_depth: DEFAULT_OVERVIEW_DEPTH,
            idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
            io_timeout_secs: DEFAULT_IO_TIMEOUT_SECS,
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
}
