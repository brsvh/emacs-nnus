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

//! Article persistence, Agent policy/fetch, and expiry payloads.

use serde::{Deserialize, Serialize};

use super::common::default_true;
use super::group::GroupSelector;
use super::view::TargetsWire;

/// Parameters for `article.persist` (`*`) and `article.unpersist`
/// (`M-*`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct ArticlePersistParams {
    /// Optional Summary view handle used to resolve `targets` and
    /// refresh live `mflags`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Optional Process/Prefix target specification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<TargetsWire>,
    /// Optional explicit article IDs (CLI / direct calls).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub article_ids: Vec<i64>,
    /// Clear process marks on resolved articles after execution
    /// (matches Gnus `*` / `M-*` behavior).
    #[serde(default = "default_true")]
    pub clear_process: bool,
    /// When `false`, dispatch online fetches for uncached `Overview`
    /// articles in a background job and return immediately.
    #[serde(default = "default_true")]
    pub sync: bool,
}

/// Result returned by `article.persist` and `article.unpersist`.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ArticlePersistResult {
    /// Article IDs resolved for the operation.
    pub resolved: Vec<i64>,
    /// Articles whose residency state actually changed.
    pub migrated: usize,
    /// Articles fetched online before persisting (`Overview->Pers`).
    #[serde(default)]
    pub fetched: usize,
    /// Articles already in the requested residency state.
    #[serde(default)]
    pub already: usize,
    /// Articles skipped (e.g. sparse or unavailable offline).
    #[serde(default)]
    pub skipped: usize,
    /// Total compressed bytes moved into the target pool.
    #[serde(default)]
    pub moved_bytes: u64,
    /// Optional background job ID fetching uncached articles when
    /// `sync == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// Number of uncached articles queued for background persistence.
    #[serde(default)]
    pub pending_fetch: usize,
}

/// Operation discriminator for `agent.policy`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentPolicyOpWire {
    /// Return plugged state, covered servers, and all categories.
    List,
    /// Set or toggle global plugged/unplugged state (`J j`).
    SetPlugged,
    /// Set or toggle a single server's offline state (`L`, `J o`).
    SetServerOffline,
    /// Enroll a server in Agent coverage (`J a` in `*nnus-server*`).
    ServerEnroll,
    /// Remove a server from Agent (`J r` in `*nnus-server*`).
    ServerRemove,
    /// Create or update an Agent category (`a`, `p`, `g`, `e`).
    CategoryUpsert,
    /// Duplicate an Agent category under a new name (`c`).
    CategoryCopy,
    /// Delete a non-default Agent category (`k`).
    CategoryDelete,
    /// Assign one or more groups to a category (`J a` in Group).
    GroupAssign,
    /// Remove one or more groups from explicit categories (`J r`).
    GroupUnassign,
    /// Synchronize pending offline flags (`J Y`).
    SyncFlags,
}

/// Wire representation of one declarative Agent category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCategoryWire {
    /// Category name (`"default"` for fallback).
    pub name: String,
    /// Automatic fetch mode (`"none"`, `"recent"`, or `"all"`).
    pub fetch_mode: String,
    /// Recent article limit used when `fetch_mode = "recent"`.
    pub recent_count: u32,
    /// Per-article byte cap (`0` = unlimited).
    pub max_bytes: u64,
    /// Per-article line cap (`0` = unlimited).
    pub max_lines: u32,
    /// Whether automatic fetches consider unread articles only.
    pub unread_only: bool,
    /// Cache body retention in days for read articles.
    pub expire_read_days: u32,
    /// Cache body retention in days for unread articles.
    pub expire_unread_days: u32,
    /// Days to wait before `E`-marked articles expire.
    pub expirable_wait_days: u32,
    /// Days before `Overview` headers transition to `Forgotten`
    /// (`0` = disabled).
    pub forget_after_days: u32,
    /// Writable-mail expiry action (`"keep"`, `"delete"`, or
    /// `"move"`).
    #[serde(default)]
    pub mail_expiry_action: String,
    /// Optional destination archive group when
    /// `mail_expiry_action = "move"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_expiry_group: Option<String>,
    /// Group names explicitly assigned to this category.
    #[serde(default)]
    pub groups: Vec<String>,
}

/// Parameters for `agent.policy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPolicyParams {
    /// Policy action to perform.
    pub op: AgentPolicyOpWire,
    /// Target global plugged state (`None` toggles on `set-plugged`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugged: Option<bool>,
    /// Target server offline state (`None` toggles on
    /// `set-server-offline`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline: Option<bool>,
    /// Optional server numeric ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Optional category name (`category-upsert`/`copy`/`delete`/
    /// `group-assign`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    /// Destination name for `category-copy`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Optional group IDs (`group-assign`/`unassign` or `J o`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_ids: Vec<i64>,
    /// Optional explicit group names for `category-upsert`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<Vec<String>>,
    /// Optional `fetch_mode` update (`none`/`recent`/`all`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_mode: Option<String>,
    /// Optional `recent_count` update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_count: Option<u32>,
    /// Optional `max_bytes` update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bytes: Option<u64>,
    /// Optional `max_lines` update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lines: Option<u32>,
    /// Optional `unread_only` update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread_only: Option<bool>,
    /// Optional `expire_read_days` update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expire_read_days: Option<u32>,
    /// Optional `expire_unread_days` update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expire_unread_days: Option<u32>,
    /// Optional `expirable_wait_days` update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expirable_wait_days: Option<u32>,
    /// Optional `forget_after_days` update.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forget_after_days: Option<u32>,
    /// Optional `mail_expiry_action` update (`"keep"`, `"delete"`,
    /// or `"move"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_expiry_action: Option<String>,
    /// Optional `mail_expiry_group` update (archive group when
    /// `mail_expiry_action = "move"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail_expiry_group: Option<String>,
}

/// Result returned by `agent.policy`.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct AgentPolicyResult {
    /// Current global plugged state.
    pub plugged: bool,
    /// Names of servers enrolled in Agent coverage.
    #[serde(default)]
    pub covered_servers: Vec<String>,
    /// Effective Agent categories including `"default"`.
    #[serde(default)]
    pub categories: Vec<AgentCategoryWire>,
    /// Optional updated server state (`"offline"` / `"closed"` /
    /// `"opened"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_state: Option<String>,
    /// Optional server ID affected by `set-server-offline` or enroll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    /// Pending offline flag operations synchronized (`sync-flags`).
    #[serde(default)]
    pub synced_flags: usize,
    /// Number of groups updated by `group-assign` / `group-unassign`.
    #[serde(default)]
    pub updated_groups: usize,
}

/// Parameters for `agent.fetch` (`J s`, `J u`, `J S`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct AgentFetchParams {
    /// Fetch all Agent-covered online servers (`J s` in Group).
    #[serde(default)]
    pub session: bool,
    /// Explicit group IDs (`J u` in Group, `J S` in Summary).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub group_ids: Vec<i64>,
    /// Optional Summary view handle (`J s` / `J u` in Summary).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Optional Process/Prefix targets for Summary `J s`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<TargetsWire>,
    /// Fetch articles marked downloadable (`@`) in the view/group
    /// (`J u` in Summary).
    #[serde(default)]
    pub downloadable_only: bool,
    /// Fetch all unfetched articles in the view/group (`C-u J u`).
    #[serde(default)]
    pub all: bool,
    /// Wait synchronously for completion (used by CLI/tests; Emacs
    /// passes `false` for non-blocking singleflight jobs).
    #[serde(default)]
    pub sync: bool,
}

/// Result returned by `agent.fetch`.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct AgentFetchResult {
    /// Primary background job ID when dispatched asynchronously.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// All background job IDs dispatched across servers.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<u64>,
    /// Planned unfetched articles (populated when known or `sync`).
    #[serde(default)]
    pub planned: usize,
    /// Articles fetched into `Pool::Cache` (populated when `sync`).
    #[serde(default)]
    pub fetched: usize,
    /// Groups or servers skipped because offline/unplugged.
    #[serde(default)]
    pub skipped_offline: usize,
}

/// Parameters for `expire.run` (`B e`, `B C-M-e`, `C-c C-x`,
/// `C-c C-M-x`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct ExpireRunParams {
    /// Target groups (`"all"` or group IDs; defaults to all).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<GroupSelector>,
    /// Expire all `E`-marked articles immediately, ignoring wait days
    /// (`B C-M-e`).
    #[serde(default)]
    pub now: bool,
    /// Run generational cache pack compaction (`ρ < 0.25`) after
    /// expiry (defaults to `true`).
    #[serde(default = "default_true")]
    pub compact: bool,
    /// Also transition eligible `Overview` rows to `Forgotten`.
    #[serde(default)]
    pub forget_headers: bool,
    /// Wait synchronously for completion (CLI/tests; Emacs defaults
    /// to non-blocking background job).
    #[serde(default)]
    pub sync: bool,
}

/// Result returned by `expire.run`.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ExpireRunResult {
    /// Background job ID when dispatched asynchronously.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// Number of groups evaluated.
    #[serde(default)]
    pub groups: usize,
    /// Cached article bodies expired (`Fetched -> Overview`).
    #[serde(default)]
    pub bodies_expired: usize,
    /// Number of overview headers transitioned to `Forgotten`.
    #[serde(default)]
    pub headers_forgotten: usize,
    /// Number of sealed cache packs compacted.
    #[serde(default)]
    pub packs_compacted: usize,
    /// Number of dead packs deleted after `COMMIT`.
    #[serde(default)]
    pub packs_deleted: usize,
    /// Total file bytes reclaimed by deleting dead packs.
    #[serde(default)]
    pub bytes_reclaimed: u64,
    /// Total compressed bytes copied during compaction.
    #[serde(default)]
    pub bytes_copied: u64,
    /// Writable-mail `E`-marked articles explicitly expired via
    /// `mail_expiry_action`.
    #[serde(default)]
    pub mail_expired: usize,
    /// Writable-mail `E`-marked articles archived to a local target
    /// group before queuing source removal.
    #[serde(default)]
    pub mail_archived: usize,
}
