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

mod agent;
mod auth;
mod feed;
mod general;
mod redacted;
mod server;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

use crate::CoreError;

pub use agent::{
    AgentCategoryConfig, AgentConfig, AgentFetchMode,
    MailExpiryAction,
};
pub use auth::{AuthConfig, AuthMode, CommandOutputFormat};
pub use feed::{
    DEFAULT_FEED_INTERVAL_SECS, FeedConfig, MAX_FEED_BACKOFF_SECS,
    MIN_REMOTE_FEED_INTERVAL_SECS,
};
pub use general::{
    BackgroundAuthPolicy, BodyStorage, DEFAULT_ACTIVE_TTL_SECS,
    DEFAULT_AGENT_CATEGORY, DEFAULT_AGENT_RECENT_COUNT,
    DEFAULT_AUTH_TIMEOUT_SECS, DEFAULT_DESCRIPTION_TTL_SECS,
    DEFAULT_EXPIRABLE_WAIT_DAYS, DEFAULT_EXPIRE_READ_DAYS,
    DEFAULT_EXPIRE_UNREAD_DAYS, DEFAULT_IDLE_TIMEOUT_SECS,
    DEFAULT_IO_TIMEOUT_SECS, DEFAULT_LOCAL_MAX_CONNS,
    DEFAULT_OVERVIEW_DEPTH, DEFAULT_REMOTE_MAX_CONNS, GeneralConfig,
    MAX_AUTH_TIMEOUT_SECS, MAX_SERVER_CONNS, RefreshPolicy,
};
pub use redacted::{RedactedAuthConfig, RedactedServerConfig};
pub use server::{
    CompressMode, DEFAULT_IMAP_IDLE_RENEW_SECS,
    MAX_IMAP_IDLE_RENEW_SECS, MaildirDeleteMode, MaildirLayout,
    ServerConfig, ServerKind, TlsMode,
};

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
    /// Declarative RSS / Atom / JSON Feed subscriptions.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub feeds: Vec<FeedConfig>,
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
        let mut seen_feed_names =
            std::collections::BTreeSet::<&str>::new();
        for (idx, feed) in self.feeds.iter().enumerate() {
            feed.validate(idx)?;
            if let Some(ref name) = feed.name
                && !seen_feed_names.insert(name.trim())
            {
                return Err(CoreError::InvalidConfig(format!(
                    "duplicate feeds[].name '{}'",
                    name.trim()
                )));
            }
        }
        self.agent.validate()?;
        for (cat_name, cat) in &self.agent.categories {
            if let Some(target) = cat.effective_mail_expiry_group()
                && let Some((srv, grp)) = target.split_once(':')
            {
                if grp.trim().is_empty() {
                    return Err(CoreError::InvalidConfig(format!(
                        concat!(
                            "agent.categories.{0}.mail_expiry_group ",
                            "'{1}' has an empty group name"
                        ),
                        cat_name, target
                    )));
                }
                if srv != "local" && !self.servers.contains_key(srv) {
                    return Err(CoreError::InvalidConfig(format!(
                        concat!(
                            "agent.categories.{0}.mail_expiry_group ",
                            "references unknown server '{1}'"
                        ),
                        cat_name, srv
                    )));
                }
            }
        }
        Ok(())
    }

    /// Look up a configured server by name.
    #[must_use]
    pub fn server(&self, name: &str) -> Option<&ServerConfig> {
        self.servers.get(name)
    }

    /// Collect non-blocking configuration advisories across servers,
    /// feeds, and Agent categories.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (name, srv) in &self.servers {
            out.extend(srv.warnings(name, &self.general));
        }
        for (idx, feed) in self.feeds.iter().enumerate() {
            out.extend(feed.warnings(idx));
        }
        out.extend(self.agent.warnings(&self.servers));
        out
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

pub(super) fn validate_non_control(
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
