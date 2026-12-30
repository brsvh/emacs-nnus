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

//! Structured full-text search query and saved search payloads.

use serde::{Deserialize, Serialize};

use super::view::{ViewModeWire, ViewSortWire};

/// Search scope on the wire (`"all"`, `{groups:[...]}`, or
/// `{server:sid}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SearchScopeWire {
    /// Keyword `"all"` targeting all indexed groups.
    Keyword(String),
    /// Explicit group list or server target.
    Target {
        /// Restrict search to these group IDs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        groups: Option<Vec<i64>>,
        /// Restrict search to all groups on this server ID.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        server: Option<i64>,
    },
}

impl Default for SearchScopeWire {
    fn default() -> Self {
        Self::Keyword("all".to_owned())
    }
}

const fn default_search_limit() -> usize {
    10_000
}

/// Parameters for the `search.query` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct SearchQueryParams {
    /// Structured search query string.
    pub q: String,
    /// Search scope (`"all"`, `{groups:[...]}`, or `{server:sid}`).
    #[serde(default)]
    pub scope: SearchScopeWire,
    /// Maximum returned articles (default `10_000`).
    #[serde(default = "default_search_limit")]
    pub limit: usize,
    /// Summary layout mode (`"threaded"` or `"flat"`).
    #[serde(default)]
    pub mode: ViewModeWire,
    /// Summary sort order (`"activity"`, `"date"`, `"artnum"`).
    #[serde(default)]
    pub sort: ViewSortWire,
    /// Optional view handle to filter within instead of opening a
    /// new search view (`/ b`, `/ h`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub within_view: Option<u64>,
    /// Optional field mode (`"general"`, `"body"`, `"headers"`)
    /// when evaluating `within_view`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field_mode: Option<String>,
    /// Optional display label for the ephemeral search view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// Result returned by the `search.query` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchQueryResult {
    /// Session-scoped Summary view handle (`0` when `within_view`
    /// returned matched `aids` without opening a new view).
    pub view: u64,
    /// Initial snapshot version (`0` when `within_view` was used).
    pub snap: u64,
    /// Group ID (`0` for ephemeral search views).
    pub group_id: i64,
    /// Display name for the search view.
    pub group: String,
    /// Server label (`"search"` or `"local"`).
    pub server: String,
    /// Backend kind (`"search"` for ephemeral search views).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_kind: String,
    /// Group kind (`3` for search views).
    #[serde(default)]
    pub group_kind: i64,
    /// Whether the view is read-only.
    #[serde(default)]
    pub read_only: bool,
    /// Optional last sync Unix timestamp.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync: Option<i64>,
    /// Visible rows in the opened search view (or matched count).
    pub total: usize,
    /// Unread articles in the opened search view.
    pub unread: usize,
    /// Unseen articles in the opened search view.
    pub unseen: usize,
    /// Whether this view is ephemeral (`G G` / Server `G`).
    pub ephemeral: bool,
    /// Positional column names matching `view.window` rows.
    pub cols: Vec<String>,
    /// Original query string.
    pub query: String,
    /// Effective search scope.
    pub scope: SearchScopeWire,
    /// Total matching articles before `limit` truncation.
    pub total_matches: usize,
    /// True when results were capped by `limit`.
    #[serde(default)]
    pub truncated: bool,
    /// True when some candidate articles lacked indexed content.
    #[serde(default)]
    pub partial: bool,
    /// Count of candidate articles lacking the required index tier.
    #[serde(default)]
    pub unindexed: usize,
    /// True when search used SQLite `LIKE` fallback during rebuild.
    #[serde(default)]
    pub like_fallback: bool,
    /// Matched article IDs (populated when `within_view` is set).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub article_ids: Vec<i64>,
}

/// Parameters for the `search.save` RPC (`G g`, `C-c C-p`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct SearchSaveParams {
    /// Unique group name under the built-in `local` server.
    pub name: String,
    /// Structured search query string.
    pub q: String,
    /// Persisted search scope.
    #[serde(default)]
    pub scope: SearchScopeWire,
    /// Persisted result cap (default `10_000`).
    #[serde(default = "default_search_limit")]
    pub limit: usize,
}

/// Result returned by the `search.save` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchSaveResult {
    /// Persistent `group_info.id` (`kind = 3` search group).
    pub group_id: i64,
    /// Saved search group name.
    pub name: String,
    /// Owning server name (`"local"`).
    pub server: String,
}
