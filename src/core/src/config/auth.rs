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

//! Pluggable credential provider configuration under
//! `[servers.<name>.auth]`.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::general::{
    DEFAULT_AUTH_TIMEOUT_SECS, MAX_AUTH_TIMEOUT_SECS,
};
use super::{is_disallowed_tmp_path, validate_non_control};
use crate::CoreError;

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
