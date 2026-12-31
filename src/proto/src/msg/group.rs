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

//! Group list, sync, backfill, subscription, sort, catch-up, and
//! bogus payloads.

use serde::{Deserialize, Serialize};

/// Positional column labels returned by `group.list`.
pub const GROUP_COLS: [&str; 14] = [
    "gid",
    "level",
    "unread",
    "ticked",
    "total",
    "name",
    "active_status",
    "kind",
    "topic",
    "pos",
    "desc",
    "server",
    "server_kind",
    "server_state",
];

/// Positional wire row for one `group.list` entry matching
/// [`GROUP_COLS`].
///
/// Serializes on the wire as a 14-element positional JSON array.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupRowWire(
    /// Column 0 (`gid`): group database identifier.
    pub i64,
    /// Column 1 (`level`): Gnus subscription level (`1..=9`).
    pub i64,
    /// Column 2 (`unread`): active-epoch unread article count.
    pub i64,
    /// Column 3 (`ticked`): active-epoch ticked article count.
    pub u64,
    /// Column 4 (`total`): active-epoch or active-estimate total.
    pub u64,
    /// Column 5 (`name`): canonical group or mailbox name.
    pub String,
    /// Column 6 (`active_status`): posting status flag (`y`/`m`/`n`).
    pub Option<String>,
    /// Column 7 (`kind`): numeric group kind (`0..=6`).
    pub i64,
    /// Column 8 (`topic`): primary assigned topic ID, if any.
    pub Option<i64>,
    /// Column 9 (`pos`): flat display order position.
    pub i64,
    /// Column 10 (`desc`): optional cached description text.
    pub Option<String>,
    /// Column 11 (`server`): owning server name.
    pub String,
    /// Column 12 (`server_kind`): owning backend kind string.
    pub String,
    /// Column 13 (`server_state`): effective runtime server state.
    pub String,
);

/// Selector accepting either `"all"` or an explicit list of group
/// IDs (`[gid, ...]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GroupSelector {
    /// All matching groups (`"all"`).
    All(String),
    /// Explicit list of `group_info.id` values.
    Ids(Vec<i64>),
}

impl Default for GroupSelector {
    fn default() -> Self {
        Self::All("all".to_owned())
    }
}

/// Parameters for the `group.list` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct GroupListParams {
    /// Maximum group level to include (`1..=9`, default `5`).
    #[serde(default = "default_group_max_level")]
    pub max_level: i64,
    /// Minimum group level to include (`1..=9`, default `1`).
    #[serde(default = "default_group_min_level")]
    pub min_level: i64,
    /// Optional server name filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Optional topic ID filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_id: Option<i64>,
    /// Optional case-insensitive wildcard or substring name filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Optional group kind filter (`0..=6`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Vec<i64>>,
    /// Include cached `description` text in column 10 (`desc`).
    #[serde(default)]
    pub with_desc: bool,
    /// Include per-group Two-Line detail metadata in `detail`.
    #[serde(default)]
    pub with_detail: bool,
    /// Restrict results to groups with `unread > 0`.
    #[serde(default)]
    pub unread_only: bool,
    /// Restrict results to groups with at least one ticked article.
    #[serde(default)]
    pub ticked_only: bool,
    /// Restrict results to groups with at least one dormant article.
    #[serde(default)]
    pub dormant_only: bool,
    /// Restrict to groups with at least one persistent article.
    #[serde(default)]
    pub persistent_only: bool,
}

/// Sparse per-group health and sync status projected in `group.list`.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct GroupRowHealth {
    /// True when an active RFC 2177 IMAP `IDLE` watcher is attached
    /// to this mailbox.
    #[serde(default, skip_serializing_if = "is_false")]
    pub imap_idle: bool,
    /// Most recent feed fetch error message, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_error: Option<String>,
    /// Most recent failing HTTP status code for a feed group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_http_status: Option<u16>,
    /// Pending or in-flight `sync_oplog` count for this group.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub oplog_pending: u32,
    /// Conflict or failed `sync_oplog` count for this group.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub oplog_failed: u32,
    /// Unix UTC timestamp of the last recorded sync or scan for this
    /// group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync: Option<i64>,
}

impl GroupRowHealth {
    /// Return `true` when this health record carries no non-default
    /// signals.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.imap_idle
            && self.feed_error.is_none()
            && self.feed_http_status.is_none()
            && self.oplog_pending == 0
            && self.oplog_failed == 0
            && self.last_sync.is_none()
    }
}

/// Optional per-group detail metadata returned by `group.list` when
/// `with_detail` is `true`.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct GroupRowDetail {
    /// Active-epoch dormant article count.
    #[serde(default)]
    pub dormant: u64,
    /// Lowest synced overview article number, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ov_low: Option<i64>,
    /// Highest synced overview article number, if synced.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ov_high: Option<i64>,
    /// Remote active low watermark, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_low: Option<i64>,
    /// Remote active high watermark, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_high: Option<i64>,
    /// Remote active article count estimate, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_count: Option<i64>,
    /// Highest IMAP `CONDSTORE`/`QRESYNC` `MODSEQ` value, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub highest_modseq: Option<i64>,
    /// Effective body storage label (`"nnpk"`, `"maildir"`, or
    /// `"ext-maildir"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_storage: Option<String>,
    /// Total active-epoch `maildir_entry` bytes for Maildir groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maildir_bytes: Option<u64>,
    /// Effective non-default Agent category name for this group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_category: Option<String>,
    /// Compact summary of user-visible group parameters, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params_summary: Option<String>,
}

/// Result returned by the `group.list` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupListResult {
    /// Column labels matching [`GROUP_COLS`].
    pub cols: Vec<String>,
    /// Positional group rows.
    pub rows: Vec<GroupRowWire>,
    /// Optional sparse RFC 6154 `SPECIAL-USE` attributes aligned
    /// with `rows`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub special_use: Option<Vec<Option<String>>>,
    /// Optional sparse per-group health records aligned with `rows`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<Vec<Option<GroupRowHealth>>>,
    /// Optional per-group Two-Line detail records aligned with `rows`
    /// (present only when `with_detail` is `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Vec<Option<GroupRowDetail>>>,
    /// Global daemon network plugged state (`true` when online).
    #[serde(default = "default_true")]
    pub plugged: bool,
    /// Most recent sync Unix UTC timestamp across visible groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync: Option<i64>,
    /// Total pending or in-flight `sync_oplog` operations across all
    /// groups.
    #[serde(default)]
    pub writeback_pending: u32,
    /// Total conflict or failed `sync_oplog` operations across all
    /// groups.
    #[serde(default)]
    pub writeback_failed: u32,
    /// Count of non-blocking configuration warnings reported by the
    /// active configuration.
    #[serde(default)]
    pub config_warnings: u32,
}

/// Parameters for the `group.describe` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct GroupDescribeParams {
    /// Target groups (`[gid, ...]` or `"all"`).
    #[serde(default)]
    pub groups: GroupSelector,
    /// Force network `LIST NEWSGROUPS` refresh even if cached.
    #[serde(default)]
    pub refresh: bool,
}

/// Result returned by the `group.describe` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupDescribeResult {
    /// Positional rows `[gid, description, desc_fetched]`.
    pub rows: Vec<(i64, Option<String>, Option<i64>)>,
    /// Singleflight background job IDs dispatched for refresh.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<u64>,
    /// Reason when an automatic background refresh was skipped
    /// (for example `"cold_auth"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_skipped: Option<String>,
}

/// Parameters for the `sync.now` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct SyncNowParams {
    /// Target groups (`[gid, ...]` or `"all"`).
    #[serde(default)]
    pub groups: GroupSelector,
    /// Optional maximum subscription level when `groups == "all"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level_max: Option<i64>,
}

/// Result returned by the `sync.now` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncNowResult {
    /// Monotonic background job identifier.
    pub job: u64,
}

/// Parameters for the `group.backfill` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupBackfillParams {
    /// Target `group_info.id`.
    pub group_id: i64,
    /// Number of older overviews to pull below `ov_low - 1`.
    #[serde(default = "default_backfill_count")]
    pub count: u32,
    /// When `true`, restore forgotten headers instead of pulling
    /// below `ov_low`.
    #[serde(default)]
    pub refetch_forgotten: bool,
}

/// Result returned by the `group.backfill` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupBackfillResult {
    /// Monotonic background job identifier.
    pub job: u64,
    /// Lower bound of requested backfill range, if known.
    pub from: Option<i64>,
    /// Upper bound of requested backfill range, if known.
    pub to: Option<i64>,
}

/// Parameters for the `group.level` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct GroupLevelParams {
    /// Target `group_info.id` values.
    #[serde(default)]
    pub targets: Vec<i64>,
    /// Explicit target level (`1..=9`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<i64>,
    /// When `true`, toggle subscription (`<=5 -> 6`, `>=6 -> 3`).
    #[serde(default)]
    pub toggle: bool,
}

/// Result returned by the `group.level` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupLevelResult {
    /// Updated `(gid, level)` pairs.
    pub rows: Vec<(i64, i64)>,
}

/// Parameters for the `group.subscribe` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct GroupSubscribeParams {
    /// Owning server name.
    pub server: String,
    /// Group names to subscribe or ensure at `level`.
    #[serde(default)]
    pub names: Vec<String>,
    /// Target subscription level (default `3`).
    #[serde(default = "default_subscribe_level")]
    pub level: i64,
}

/// Result returned by the `group.subscribe` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSubscribeResult {
    /// Updated `(gid, name, level)` triples.
    pub rows: Vec<(i64, String, i64)>,
}

/// Parameters for the `group.kill` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct GroupKillParams {
    /// Explicit `group_info.id` values to kill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<i64>>,
    /// Exact subscription level to kill (e.g. `8` for zombies).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<i64>,
    /// Kill all groups with level `<= level_max`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level_max: Option<i64>,
}

/// Result returned by the `group.kill` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupKillResult {
    /// Identifiers of groups moved to level `9`.
    pub killed: Vec<i64>,
}

/// Parameters for the `group.yank` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct GroupYankParams {
    /// Optional `group_info.id` before which yanked groups go.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<i64>,
    /// Number of kill-ring entries to yank (default `1`).
    #[serde(default = "default_yank_count")]
    pub count: usize,
}

/// Result returned by the `group.yank` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupYankResult {
    /// Restored `(gid, level, pos)` triples.
    pub rows: Vec<(i64, i64, i64)>,
}

/// Parameters for the `group.move` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct GroupMoveParams {
    /// Target `group_info.id` to move.
    pub group_id: i64,
    /// Relative signed offset (negative moves up, positive down).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<i64>,
    /// Explicit destination `group_info.id` to insert before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<i64>,
}

/// Result returned by the `group.move` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupMoveResult {
    /// Updated `(gid, pos)` pairs in persisted order.
    pub rows: Vec<(i64, i64)>,
}

/// Wire sort key for the `group.sort` RPC.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum GroupSortKeyWire {
    /// Sort alphabetically by full group name.
    Alphabet,
    /// Sort alphabetically by unprefixed real group name.
    RealName,
    /// Sort by unread article count.
    Unread,
    /// Sort by subscription level.
    Level,
    /// Sort by owning server/method name.
    Method,
    /// Sort by rank (level, then name).
    Rank,
    /// Sort by group score (unsupported until scoring lands).
    Score,
}

/// Parameters for the `group.sort` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupSortParams {
    /// Sorting criterion.
    pub by: GroupSortKeyWire,
    /// Reverse sort order when `true`.
    #[serde(default)]
    pub reverse: bool,
    /// Optional subset of `group_info.id` values to sort in place.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<i64>>,
}

/// Result returned by the `group.sort` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupSortResult {
    /// Updated `(gid, pos)` pairs in persisted order.
    pub rows: Vec<(i64, i64)>,
}

/// Parameters for the `group.catchup` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct GroupCatchupParams {
    /// Target `group_info.id` values.
    #[serde(default)]
    pub targets: Vec<i64>,
    /// When `true`, mark ticked and dormant articles read as well.
    #[serde(default)]
    pub all: bool,
    /// When `true`, clear all user marks and read ranges (`M-c`).
    #[serde(default)]
    pub clear: bool,
}

/// Result returned by the `group.catchup` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupCatchupResult {
    /// Updated `(gid, unread)` pairs.
    pub rows: Vec<(i64, i64)>,
}

/// Parameters for the `group.bogus` RPC (`b`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct GroupBogusParams {
    /// Optional numeric `server.id` to scope the check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    /// Force a fresh `LIST ACTIVE` refresh via singleflight job.
    #[serde(default)]
    pub refresh: bool,
    /// Maximum acceptable cache age in seconds before triggering a
    /// `LIST ACTIVE` refresh job (`None` uses cached data only unless
    /// `refresh` is `true`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cache_age_secs: Option<u64>,
    /// Mark detected bogus groups as killed (`level = 9`) when
    /// `true` and no refresh job is pending.
    #[serde(default)]
    pub kill: bool,
}

/// Result returned by the `group.bogus` RPC (`b`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupBogusResult {
    /// Detected bogus subscribed groups `[gid, server, name]`.
    pub bogus: Vec<(i64, String, String)>,
    /// Group IDs marked killed when `kill` was `true`.
    pub killed: Vec<i64>,
    /// Singleflight `server-active` job IDs dispatched when active
    /// caches needed refreshing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<u64>,
    /// Optional reason when refresh was skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_skipped: Option<String>,
}

/// Parameters for the `feed.add` RPC (`G R`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedAddParams {
    /// Feed URL (`https://...`, `http://...`, `file://...`),
    /// website URL for HTML `<link rel="alternate">` discovery, or
    /// user-explicit local filesystem path.
    pub url: String,
    /// Optional explicit logical group name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional poll interval in seconds (remote HTTP(S) feeds
    /// enforce a 900-second minimum floor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_secs: Option<u64>,
    /// Optional subscription level (`1..=9`, default `3`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<i64>,
    /// Optional topic name or `/`-separated topic path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// Whether updated entries clear their `Read` mark (default
    /// `false`).
    #[serde(default)]
    pub refresh_unread_on_update: bool,
    /// Skip the initial discovery/poll fetch (register group only).
    #[serde(default)]
    pub no_fetch: bool,
    /// Wait synchronously for the initial poll before replying
    /// (default `false`: dispatches a non-blocking `{job}`).
    #[serde(default)]
    pub sync: bool,
}

/// Result returned by the `feed.add` RPC (`G R`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedAddResult {
    /// Created or updated feed group identifier.
    pub group_id: i64,
    /// Group name displayed in `*nnus-group*`.
    pub name: String,
    /// Effective feed URL or local source path.
    pub url: String,
    /// Background singleflight job ID when the initial poll runs
    /// asynchronously (`sync: false`, `no_fetch: false`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// Entries added during a synchronous initial poll
    /// (`sync: true`).
    #[serde(default)]
    pub added: usize,
    /// Current unread count for the feed group.
    #[serde(default)]
    pub unread: i64,
}

/// Parameters for the `group.create` RPC (`G m`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupCreateParams {
    /// Target writable server name (`local`, an `imap` server, or a
    /// `maildir` server).
    pub server: String,
    /// New group or folder name.
    pub name: String,
    /// Optional `group_info.kind` override (defaults to `Archive` on
    /// `local` and `Mailbox` on `imap`/`maildir`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<i64>,
    /// Initial subscription level (`1..=9`, default `3`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<i64>,
}

/// Result returned by `group.create` (`G m`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupCreateResult {
    /// Created group identifier.
    pub group_id: i64,
    /// Owning server name.
    pub server: String,
    /// Created group name.
    pub name: String,
    /// Group kind code (`1` Mailbox, `6` Archive, etc.).
    pub kind: i64,
    /// Assigned subscription level.
    pub level: i64,
}

/// Parameters for the `group.rename` RPC (`G r`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupRenameParams {
    /// Target group identifier.
    pub group_id: i64,
    /// New folder/group name on the same server.
    pub new_name: String,
}

/// Result returned by `group.rename` (`G r`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupRenameResult {
    /// Renamed group identifier.
    pub group_id: i64,
    /// Previous group name.
    pub old_name: String,
    /// Updated group name.
    pub name: String,
}

/// Parameters for the `group.delete` RPC (`G DEL` / `G <delete>` /
/// Browse `<delete>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupDeleteParams {
    /// Target group identifier.
    pub group_id: i64,
    /// Required to delete non-empty folders/groups or delete
    /// folders on the upstream server (`C-u`).
    #[serde(default)]
    pub force: bool,
    /// Wait synchronously for backend folder deletion (default
    /// `false` for non-blocking IMAP deletion).
    #[serde(default)]
    pub sync: bool,
}

/// Result returned by `group.delete`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupDeleteResult {
    /// Deleted group identifier.
    pub group_id: i64,
    /// True when deletion completed immediately.
    pub deleted: bool,
    /// Number of pending `sync_oplog` entries cleared for the group.
    #[serde(default)]
    pub cleared_oplog: usize,
    /// Optional background job ID when deletion runs asynchronously.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
}

/// Parameters for the `group.expunge` RPC (`G x`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupExpungeParams {
    /// Target group identifier.
    pub group_id: i64,
    /// Wait synchronously for expunge completion (CLI/tests).
    #[serde(default)]
    pub sync: bool,
}

/// Result returned by `group.expunge` (`G x`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupExpungeResult {
    /// Target group identifier.
    pub group_id: i64,
    /// Number of messages expunged (when synchronous).
    #[serde(default)]
    pub expunged: usize,
    /// Optional background job ID when asynchronous.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
}

const fn default_group_max_level() -> i64 {
    5
}

const fn default_group_min_level() -> i64 {
    1
}

const fn default_backfill_count() -> u32 {
    5000
}

const fn default_subscribe_level() -> i64 {
    3
}

const fn default_yank_count() -> usize {
    1
}

const fn default_true() -> bool {
    true
}

const fn is_false(v: &bool) -> bool {
    !*v
}

const fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}
