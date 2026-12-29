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

//! Declarative `[agent]` fetch and local expiry category policies.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::general::{
    DEFAULT_AGENT_CATEGORY, DEFAULT_AGENT_RECENT_COUNT,
    DEFAULT_EXPIRABLE_WAIT_DAYS, DEFAULT_EXPIRE_READ_DAYS,
    DEFAULT_EXPIRE_UNREAD_DAYS,
};
use super::server::{ServerConfig, ServerKind};
use super::{validate_category_name, validate_server_name};
use crate::CoreError;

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

/// Disposition applied to `E`-marked articles in writable mail
/// backends (`imap` / `maildir`).
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum MailExpiryAction {
    /// Keep `E`-marked mail untouched (default; protects external
    /// Maildir and IMAP folders from accidental deletion).
    #[default]
    Keep,
    /// Mark expired mail deleted/trashed via `sync_oplog`.
    Delete,
    /// Crash-safely archive expired mail into `mail_expiry_group`
    /// before removing from the source folder via `sync_oplog`.
    Move,
}

impl MailExpiryAction {
    /// Return the canonical TOML/JSON value string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Keep => "keep",
            Self::Delete => "delete",
            Self::Move => "move",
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
    /// Action for `E`-marked articles in writable mail backends
    /// (`"keep"`, `"delete"`, or `"move"`; defaults to `"keep"`).
    #[serde(default)]
    pub mail_expiry_action: MailExpiryAction,
    /// Destination archive group (e.g. `"local:archive.2026"`)
    /// required when `mail_expiry_action = "move"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_expiry_group: Option<String>,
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
            mail_expiry_action: MailExpiryAction::Keep,
            mail_expiry_group: None,
            groups: Vec::new(),
        }
    }
}

impl AgentCategoryConfig {
    /// Return the normalized destination archive group when
    /// `mail_expiry_action == MailExpiryAction::Move`, else `None`.
    #[must_use]
    pub fn effective_mail_expiry_group(&self) -> Option<&str> {
        if self.mail_expiry_action != MailExpiryAction::Move {
            return None;
        }
        let raw = self.mail_expiry_group.as_deref()?.trim();
        if raw.is_empty() { None } else { Some(raw) }
    }

    /// Validate category fields.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidConfig`] on invalid group entries
    /// or inconsistent `mail_expiry_action` / `mail_expiry_group`.
    pub fn validate(&self, name: &str) -> Result<(), CoreError> {
        match self.mail_expiry_action {
            MailExpiryAction::Move => {
                let raw = self
                    .mail_expiry_group
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("");
                if raw.is_empty()
                    || raw.bytes().any(|b| b < 0x20 || b == 0x7f)
                {
                    return Err(CoreError::InvalidConfig(format!(
                        concat!(
                            "agent.categories.{0}.mail_expiry_group ",
                            "must be a non-empty group name when ",
                            "mail_expiry_action = \"move\""
                        ),
                        name
                    )));
                }
            }
            MailExpiryAction::Keep | MailExpiryAction::Delete => {
                if self.mail_expiry_group.is_some() {
                    return Err(CoreError::InvalidConfig(format!(
                        concat!(
                            "agent.categories.{0}.mail_expiry_group ",
                            "is only valid when ",
                            "mail_expiry_action = \"move\""
                        ),
                        name
                    )));
                }
            }
        }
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

    /// Collect non-blocking advisories for `[agent]` against
    /// configured servers.
    #[must_use]
    pub fn warnings(
        &self,
        servers: &BTreeMap<String, ServerConfig>,
    ) -> Vec<String> {
        let mut out = Vec::new();
        for srv_name in &self.covered_servers {
            match servers.get(srv_name) {
                None => out.push(format!(
                    concat!(
                        "agent.covered_servers references '{0}', ",
                        "which is not defined under [servers.*]"
                    ),
                    srv_name
                )),
                Some(srv)
                    if matches!(
                        srv.kind,
                        ServerKind::Maildir | ServerKind::Feed
                    ) =>
                {
                    out.push(format!(
                        concat!(
                            "agent.covered_servers includes ",
                            "'{0}' (kind = \"{1}\"), where ",
                            "Agent batch body fetching has no effect"
                        ),
                        srv_name,
                        srv.kind.as_str()
                    ));
                }
                Some(_) => {}
            }
        }
        let mail_servers: Vec<&ServerConfig> = servers
            .values()
            .filter(|s| {
                matches!(
                    s.kind,
                    ServerKind::Imap | ServerKind::Maildir
                )
            })
            .collect();
        let all_mail_readonly = !mail_servers.is_empty()
            && mail_servers.iter().all(|s| s.effective_read_only());
        if all_mail_readonly {
            for (name, cat) in &self.categories {
                if cat.mail_expiry_action == MailExpiryAction::Delete
                {
                    out.push(format!(
                        concat!(
                            "agent.categories.{0}: ",
                            "mail_expiry_action = \"delete\" ",
                            "cannot write back because all ",
                            "configured mail servers are read-only"
                        ),
                        name
                    ));
                }
            }
        }
        out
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
