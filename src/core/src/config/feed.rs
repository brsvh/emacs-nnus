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

//! Declarative `[[feeds]]` subscription entries in `config.toml`.

use serde::{Deserialize, Serialize};

use crate::CoreError;

/// Default poll interval in seconds for RSS/Atom/JSON Feed groups
/// (15 minutes).
pub const DEFAULT_FEED_INTERVAL_SECS: u64 = 900;

/// Minimum enforced poll interval in seconds for remote `http(s)://`
/// feeds (15 minutes).
pub const MIN_REMOTE_FEED_INTERVAL_SECS: u64 = 900;

/// Maximum exponential backoff interval in seconds after repeated
/// feed fetch failures (24 hours).
pub const MAX_FEED_BACKOFF_SECS: u64 = 86_400;

/// One declarative `[[feeds]]` entry in `config.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedConfig {
    /// Feed URL (`https://...`, `http://...`, `file://...`) or
    /// explicit local filesystem path (supports leading `~/`).
    pub url: String,
    /// Optional logical group name (defaults to discovered feed
    /// title or URL-derived slug).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional poll interval in seconds (remote HTTP(S) feeds
    /// enforce a 900-second minimum floor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_secs: Option<u64>,
    /// Optional subscription level (`1..=9`, default `3`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<i64>,
    /// Optional topic name to assign this feed group into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// Whether updated feed entries clear their `Read` mark
    /// (default `false`).
    #[serde(default)]
    pub refresh_unread_on_update: bool,
}

impl FeedConfig {
    /// Return `true` when `url` refers to a user-explicit local file
    /// (`file://...`, absolute path, or `~/...`).
    #[must_use]
    pub fn is_local_source(&self) -> bool {
        let u = self.url.trim();
        u.starts_with("file://")
            || u.starts_with('/')
            || u.starts_with("~/")
            || u == "~"
    }

    /// Effective poll interval in seconds, applying the 900-second
    /// floor for remote `http(s)://` feeds.
    #[must_use]
    pub fn effective_interval_secs(&self) -> u64 {
        let raw =
            self.interval_secs.unwrap_or(DEFAULT_FEED_INTERVAL_SECS);
        if self.is_local_source() {
            raw.max(1)
        } else {
            raw.max(MIN_REMOTE_FEED_INTERVAL_SECS)
        }
    }

    /// Effective subscription level (default `3`).
    #[must_use]
    pub fn effective_level(&self) -> i64 {
        self.level.unwrap_or(3)
    }

    /// Validate URL scheme/syntax, optional name, interval, level,
    /// and topic fields.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidConfig`] when any field is
    /// invalid.
    pub fn validate(&self, index: usize) -> Result<(), CoreError> {
        let u = self.url.trim();
        if u.is_empty()
            || u.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(CoreError::InvalidConfig(format!(
                concat!(
                    "feeds[{0}].url must be a non-empty URL or ",
                    "path without whitespace"
                ),
                index
            )));
        }
        let valid_scheme = u.starts_with("https://")
            || u.starts_with("http://")
            || u.starts_with("file://")
            || u.starts_with('/')
            || u.starts_with("~/")
            || u == "~";
        if !valid_scheme {
            return Err(CoreError::InvalidConfig(format!(
                concat!(
                    "feeds[{0}].url '{1}' must use https://, ",
                    "http://, file://, or an absolute/~/ path"
                ),
                index, u
            )));
        }
        if let Some(ref name) = self.name
            && name.trim().is_empty()
        {
            return Err(CoreError::InvalidConfig(format!(
                "feeds[{index}].name cannot be empty"
            )));
        }
        if let Some(iv) = self.interval_secs
            && iv == 0
        {
            return Err(CoreError::InvalidConfig(format!(
                "feeds[{index}].interval_secs must be >= 1"
            )));
        }
        if let Some(lv) = self.level
            && !(1..=9).contains(&lv)
        {
            return Err(CoreError::InvalidConfig(format!(
                "feeds[{index}].level must be within 1..=9"
            )));
        }
        if let Some(ref topic) = self.topic
            && topic.trim().is_empty()
        {
            return Err(CoreError::InvalidConfig(format!(
                "feeds[{index}].topic cannot be empty"
            )));
        }
        Ok(())
    }

    /// Collect non-blocking advisories for this `[[feeds]]` entry.
    #[must_use]
    pub fn warnings(&self, index: usize) -> Vec<String> {
        let mut out = Vec::new();
        if !self.is_local_source()
            && let Some(iv) = self.interval_secs
            && iv < MIN_REMOTE_FEED_INTERVAL_SECS
        {
            out.push(format!(
                concat!(
                    "feeds[{0}].interval_secs ({1}s) is below the ",
                    "polite remote floor and will be clamped to {2}s"
                ),
                index, iv, MIN_REMOTE_FEED_INTERVAL_SECS
            ));
        }
        out
    }
}
