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

//! Summary view open, window, navigation, marks, limits, thread, and
//! sort payloads.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::common::default_true;
use super::search::SearchScopeWire;

/// Summary layout mode on the wire (`view.open`).
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ViewModeWire {
    /// Hierarchical DFS threaded order.
    #[default]
    Threaded,
    /// Flat chronological/artnum list.
    Flat,
}

/// Summary sort order on the wire (`view.open`).
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ViewSortWire {
    /// Sort threads by most recent article timestamp.
    #[default]
    Activity,
    /// Sort threads by root/message timestamp.
    Date,
    /// Sort threads by article number.
    Artnum,
}

/// Landing anchor selector when `anchor` is omitted (`view.window`).
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ViewAnchorAtWire {
    /// First unread row (falling back to row 0).
    #[default]
    FirstUnread,
    /// First row in the snapshot.
    First,
    /// Last row in the snapshot.
    Last,
}

/// Navigation predicate on the wire (`view.next`).
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ViewNextPredWire {
    /// Next unread article.
    #[default]
    Unread,
    /// Any visible row.
    Any,
    /// Next unseen article.
    Unseen,
    /// Article sharing the anchor's normalized subject.
    Subject,
    /// Best unread article (highest score / first unread).
    Best,
    /// First unread article from the top of the snapshot.
    FirstUnread,
}

/// Parameters for `view.open`.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct ViewOpenParams {
    /// Target numeric `group_info.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<i64>,
    /// Target server name when opening by name (Browse or `G M`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Target numeric `server.id` when opening by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    /// Target group name when opening by `(server, group)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// Thread layout mode (`"threaded"` or `"flat"`).
    #[serde(default)]
    pub mode: ViewModeWire,
    /// Sort order (`"activity"`, `"date"`, `"artnum"`).
    #[serde(default)]
    pub sort: ViewSortWire,
    /// Include already-read articles (`C-u SPC` / `M-SPC`).
    #[serde(default)]
    pub all: bool,
    /// Optional article count cap (`> 0` latest N, `< 0` oldest N).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<i64>,
    /// Always include all ticked articles outside `last` (`Y t`).
    #[serde(default)]
    pub include_ticked: bool,
    /// Always include all dormant articles even without unread
    /// followups (`Y d`).
    #[serde(default)]
    pub include_dormant: bool,
    /// Open as an ephemeral view that never mutates `mark[seen]`.
    #[serde(default)]
    pub ephemeral: bool,
    /// When `true` and local overviews are empty on an online NNTP
    /// server, dispatch a background singleflight sync job.
    #[serde(default = "default_true")]
    pub auto_sync: bool,
}

/// Result returned by `view.open`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewOpenResult {
    /// Session-scoped view handle (`VHANDLE`).
    pub view: u64,
    /// Initial snapshot version number.
    pub snap: u64,
    /// Numeric `group_info.id`.
    pub group_id: i64,
    /// Newsgroup name.
    pub group: String,
    /// Owning server name.
    pub server: String,
    /// Owning server backend kind (`"nntp"`, `"imap"`, `"maildir"`,
    /// `"feed"`, `"local"`, or `"search"`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_kind: String,
    /// Persisted `group_info.kind` (`0..=6`).
    #[serde(default)]
    pub group_kind: i64,
    /// Whether the owning server or group is read-only.
    #[serde(default)]
    pub read_only: bool,
    /// Last successful sync Unix timestamp for this group, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync: Option<i64>,
    /// Total rows in the initial snapshot.
    pub total: usize,
    /// Unread article count in the initial snapshot.
    pub unread: usize,
    /// Unseen article count in the initial snapshot.
    pub unseen: usize,
    /// Whether this view is ephemeral (no `seen` updates on close).
    pub ephemeral: bool,
    /// Positional column names matching `view.window` rows.
    pub cols: Vec<String>,
    /// Optional background overview sync job ID when the group had
    /// zero cached overviews locally.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// Query string when opened from a saved or ephemeral search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_query: Option<String>,
    /// Scope specification when opened from a saved/ephemeral search.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_scope: Option<SearchScopeWire>,
    /// True when search results had unindexed candidates.
    #[serde(default)]
    pub partial: bool,
    /// Count of candidate articles lacking the required index tier.
    #[serde(default)]
    pub unindexed: usize,
    /// True when saved-search results were capped by `limit`.
    #[serde(default)]
    pub truncated: bool,
    /// True when search used SQLite `LIKE` fallback during rebuild.
    #[serde(default)]
    pub like_fallback: bool,
}

/// Parameters for `view.window`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewWindowParams {
    /// Target view handle.
    pub view: u64,
    /// Requested snapshot version.
    pub snap: u64,
    /// Optional anchor `aid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<i64>,
    /// Optional group article number to resolve into an anchor `aid`
    /// (`G g`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artnum: Option<u32>,
    /// Landing position when neither `anchor` nor `artnum` is set.
    #[serde(default)]
    pub at: ViewAnchorAtWire,
    /// Caller's previous snapshot index for neighbor fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_index: Option<usize>,
    /// Rows requested before the anchor.
    #[serde(default = "default_window_before")]
    pub before: usize,
    /// Rows requested after the anchor.
    #[serde(default = "default_window_after")]
    pub after: usize,
}

/// Parameters for `view.next`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewNextParams {
    /// Target view handle.
    pub view: u64,
    /// Optional snapshot version (defaults to the view's current
    /// snapshot).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snap: Option<u64>,
    /// Starting `aid` (when omitted, scans from snapshot edge).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<i64>,
    /// Direction: `>= 0` forward (`1`), `< 0` backward (`-1`).
    #[serde(default = "default_nav_dir")]
    pub dir: i32,
    /// Row matching predicate.
    #[serde(default)]
    pub pred: ViewNextPredWire,
    /// Match step count (default `1`).
    #[serde(default = "default_nav_count")]
    pub n: usize,
}

/// Result returned by `view.next`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewNextResult {
    /// Matched article ID, or `None` when no matching row exists.
    pub article_id: Option<i64>,
    /// Zero-based snapshot index of `article_id`, if found.
    pub index: Option<usize>,
    /// Whether navigation wrapped around the snapshot boundary.
    pub wrapped: bool,
}

/// Parameters for `view.close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewCloseParams {
    /// Target view handle.
    pub view: u64,
    /// When `true` and the view is non-ephemeral, merge displayed
    /// article numbers into `mark[seen]`.
    #[serde(default = "default_true")]
    pub merge_seen: bool,
}

/// Result returned by `view.close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewCloseResult {
    /// Whether the view handle existed and was closed.
    pub closed: bool,
    /// Count of newly added entries in `mark[seen]`.
    pub seen_merged: u64,
}

/// Process/Prefix target selector aligned with Gnus
/// `gnus-summary-work-articles` priority (`n` > `region` > `process`
/// > `current`, or explicit `aids`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct TargetsWire {
    /// Optional view handle override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Signed numeric prefix (`> 0` forward, `< 0` backward).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub n: Option<isize>,
    /// Active region endpoints `[start_aid, end_aid]` (inclusive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<[i64; 2]>,
    /// When `true`, target the session's process-marked set if
    /// non-empty (pushing onto undo stack and clearing on execute).
    #[serde(default)]
    pub process: bool,
    /// Fallback current anchor `aid`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<i64>,
    /// Explicit list of target article IDs (CLI or batch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub article_ids: Option<Vec<i64>>,
}

/// Operation selector for `view.process`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewProcessOpWire {
    /// Add resolved targets to process-marked set (`#`, `M P p`,
    /// `M P r`).
    Set,
    /// Remove resolved targets from process-marked set (`M-#`,
    /// `M P u`, `M P g`).
    Clear,
    /// Toggle resolved targets in process-marked set.
    Toggle,
    /// Invert process marks across all real articles in view
    /// (`M P i`).
    Invert,
    /// Process-mark every article in the current view (`M P b`).
    All,
    /// Clear every process mark in the current view (`M P U`).
    None,
    /// Push a copy of the current process set onto the stack
    /// (`M P w`).
    Push,
    /// Pop the top saved process set from the stack (`M P y`).
    Pop,
    /// Push the current process set onto the stack and clear it
    /// (`M P k`).
    Kill,
    /// Mark (or unmark when `unmark = true`) articles matching
    /// `pattern` on `field` (`M P R`, `M P G`).
    Regexp,
    /// Mark all articles downwards in the current subthread
    /// (`T #`, `M P t`).
    ThreadSet,
    /// Unmark all articles downwards in the current subthread
    /// (`T M-#`, `M P T`).
    ThreadClear,
    /// Mark all articles sharing the current article's series key
    /// (`M P s`).
    Series,
    /// Mark all series that already have at least one process-marked
    /// article (`M P S`).
    Sparse,
    /// Mark all articles in series order (`M P a`).
    SeriesAll,
    /// Return matching `aid`s for `field`/`pattern` without modifying
    /// process marks (`&` execute command).
    Match,
    /// Resolve `targets` (or current process set) without mutating
    /// marks (`M-&`).
    List,
}

/// Header field selector for `view.process` regex/match operations.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ViewProcessFieldWire {
    /// Decoded `Subject` header.
    #[default]
    Subject,
    /// Decoded `From` / author header.
    Author,
    /// Article Unix timestamp.
    Date,
    /// Article line count.
    Lines,
    /// Group article number.
    Artnum,
    /// `Message-ID` header.
    Mid,
    /// Any of subject, author, or Message-ID.
    Any,
}

/// Parameters for `view.process`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewProcessParams {
    /// Target Summary view handle.
    pub view: u64,
    /// Process-mark operation.
    pub op: ViewProcessOpWire,
    /// Optional targets (`n`/`region`/`current`/`aids`).
    #[serde(default)]
    pub targets: TargetsWire,
    /// Optional regexp pattern (`regexp` / `match`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Target header field for `regexp` / `match`.
    #[serde(default)]
    pub field: ViewProcessFieldWire,
    /// When `true` with `op = "regexp"`, remove matching articles
    /// from the process set (`M P G`).
    #[serde(default)]
    pub unmark: bool,
    /// When `true` with `op = "match"`, return matches in reverse
    /// snapshot order (`C-u &`).
    #[serde(default)]
    pub backward: bool,
}

/// Result returned by `view.process`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewProcessResult {
    /// Total process-marked articles currently in this view.
    pub count: u64,
    /// Resolved or affected `aid`s in snapshot order.
    pub resolved: Vec<i64>,
    /// Current saved process-mark stack depth (`M P w` / `M P y`).
    pub stack_depth: usize,
}

/// Wire operation selector for `marks.apply` (maps strictly to
/// `ArticleMark`, never `SyncRange`).
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkOpWire {
    /// Mark read (`d`, `D`).
    Read,
    /// Clear primary marks to unread (`M-u`, `M-U`).
    Unread,
    /// Alias of `Unread` (`clear`).
    Clear,
    /// Tick article (`!`, `u`, `U`).
    Tick,
    /// Clear ticked bit only.
    Untick,
    /// Mark dormant (`?`).
    Dormant,
    /// Clear dormant bit only.
    Undormant,
    /// Mark expirable + read (`E`).
    Expirable,
    /// Clear expirable bit only.
    Unexpirable,
    /// Mark killed + read.
    Killed,
    /// Clear killed bit only.
    Unkilled,
    /// Set replied bit.
    Replied,
    /// Clear replied bit.
    Unreplied,
    /// Set forwarded bit.
    Forwarded,
    /// Clear forwarded bit.
    Unforwarded,
    /// Set saved bit.
    Saved,
    /// Clear saved bit.
    Unsaved,
    /// Set seen bit.
    Seen,
    /// Clear seen bit.
    Unseen,
    /// Set downloadable bit.
    Downloadable,
    /// Clear downloadable bit.
    Undownloadable,
}

/// Optional target expansion scope for `marks.apply`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkScopeWire {
    /// Expand from current article to all articles in the group
    /// sharing its normalized subject (`C-k`, `M K`).
    SameSubject,
    /// Expand from current article to its subthread downwards.
    Thread,
    /// Expand from current article (inclusive) to end of view
    /// (`M h`).
    FromHere,
    /// Expand from start of view to strictly before current article
    /// (`M H`).
    ToHere,
    /// All real articles currently in the view (`M C-c`, `Z C`).
    All,
    /// All unticked, non-dormant unread articles currently in the
    /// view (`M C`, `c`, `Z c`).
    UnreadOnly,
    /// All articles in the view's base snapshot currently hidden by
    /// active limits (`/ C`).
    Excluded,
    /// All unread articles in the active view that are neither
    /// persistent, fetched locally, nor marked downloadable (`J c`).
    Unhandled,
}

/// Parameters for `marks.apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarksApplyParams {
    /// Target group ID (optional when `view` is provided).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<i64>,
    /// Optional Summary view handle for snapshot resolution and
    /// live `mflags` synchronization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Process/Prefix targets selector.
    #[serde(default)]
    pub targets: TargetsWire,
    /// User article mark operation.
    pub op: MarkOpWire,
    /// Optional scope expansion (`same-subject`, `thread`,
    /// `from-here`, `to-here`, `all`, `unread-only`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<MarkScopeWire>,
    /// When `true` with `from-here`/`to-here`/region read marking,
    /// also include ticked and dormant articles (`C-u M h`,
    /// `C-u M H`, `C-u C-w`).
    #[serde(default)]
    pub include_protected: bool,
    /// When `true` with explicit region (`C-w`), mark only unread
    /// articles unless `include_protected` is set.
    #[serde(default)]
    pub unread_only: bool,
    /// When `true`, omit the per-article `resolved` ID array from
    /// the reply and report only the scalar `applied` count so bulk
    /// catch-up stays O(1) on the wire.
    #[serde(default)]
    pub omit_resolved: bool,
}

/// Result returned by `marks.apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarksApplyResult {
    /// Updated unread count for the primary group.
    pub unread: i64,
    /// Total number of primary-group articles mutated.
    #[serde(default)]
    pub applied: usize,
    /// Resolved `aid`s mutated in the primary group (empty when
    /// `omit_resolved` was requested).
    pub resolved: Vec<i64>,
    /// Sibling NNTP groups updated via Xref propagation as
    /// `[gid, unread]`.
    pub xref: Vec<(i64, i64)>,
    /// Remaining process-marked article count in the view (when
    /// called with `view`).
    #[serde(default)]
    pub process_count: u64,
}

/// Limit predicate or widening operation selector for
/// `view.limit.push`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewLimitOpWire {
    /// Regexp match on `Subject` (`/ /`, `/ s`).
    Subject,
    /// Regexp match on `From` / author (`/ a`).
    Author,
    /// Regexp match on `From`, `To`, or `Cc` (`/ A`).
    Address,
    /// Regexp match on `To` or `Cc` only (`/ R`).
    Recipient,
    /// Regexp match on a named extra header in `article.extra`
    /// (`/ x`).
    Extra,
    /// Unread articles (`x`, `/ u`; `strict = true` for `C-u`).
    Unread,
    /// Gnus mark character filter (`/ m`, `/ M`).
    Marks,
    /// Article age filter in midnight-delimited days (`/ t`).
    Age,
    /// Process/Prefix explicit article subset (`/ n`).
    Articles,
    /// Unseen articles (`/ .`).
    Unseen,
    /// Replied or unreplied articles (`/ r`).
    Replied,
    /// Singleton or multi-article threads (`/ S`).
    Singletons,
    /// Hide all dormant (`?`) articles (`/ d`).
    ExcludeDormant,
    /// Include all hidden dormant articles in the view's base set
    /// (`/ D`).
    IncludeDormant,
    /// Hide dormant articles with no visible children (`/ c`).
    ExcludeChildlessDormant,
    /// Include (or restrict to, with `thread_only`) the current
    /// article's thread and simplified-subject matches (`/ T`).
    IncludeThread,
    /// Apply the group's `display` predicate parameter (`/ p`).
    DisplayPredicate,
    /// Insert older/read articles from the group into the view
    /// (`/ o`).
    InsertOld,
    /// Adopt or fetch newly arrived articles into the view (`/ N`).
    InsertNew,
    /// Limit to persistent articles (`state = 3`) in group (`/ *`).
    Persistent,
    /// Widen base snapshot to include all persistent articles in the
    /// group (`Y c`).
    IncludePersistent,
    /// Limit to articles whose indexed body matches pattern (`/ b`).
    Body,
    /// Limit to articles whose indexed headers match pattern (`/ h`).
    Headers,
}

/// Parameters for `view.limit.push`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "wire DTO maps directly to independent limit flags"
)]
#[serde(deny_unknown_fields)]
pub struct ViewLimitPushParams {
    /// Target Summary view handle.
    pub view: u64,
    /// Limit operation to evaluate and push.
    pub op: ViewLimitOpWire,
    /// Regexp pattern for `subject`, `author`, `address`,
    /// `recipient`, or `extra`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Extra header name for `op = "extra"` (e.g. `"To"`, `"Cc"`,
    /// `"Keywords"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// Gnus mark character string for `op = "marks"` (e.g. `"!?"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marks: Option<String>,
    /// When `true`, invert/exclude matches (`C-u` prefix).
    #[serde(default)]
    pub exclude: bool,
    /// When `true` (default), perform case-insensitive regexp
    /// matching (`case-fold-search`).
    #[serde(default = "default_true")]
    pub case_fold: bool,
    /// When `true` with `op = "unread"`, keep strictly pure unread
    /// articles only (`C-u / u`, `C-u x`).
    #[serde(default)]
    pub strict: bool,
    /// When `true` with `op = "age"`, keep articles strictly younger
    /// than `days` (`C-u / t`); default `false` keeps articles older
    /// than or equal to `days`.
    #[serde(default)]
    pub younger: bool,
    /// Day threshold for `op = "age"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<i64>,
    /// Explicit Unix timestamp cutoff computed in client local time
    /// for `op = "age"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cutoff: Option<i64>,
    /// Process/Prefix target selector (`op = "articles"` or
    /// `op = "include-thread"` current anchor).
    #[serde(default)]
    pub targets: TargetsWire,
    /// When `true` with `op = "include-thread"`, limit strictly to
    /// the current thread (`C-u / T`).
    #[serde(default)]
    pub thread_only: bool,
    /// Optional declarative display predicate overriding
    /// `group_info.params.display` (`op = "display-predicate"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicate: Option<Value>,
    /// Explicit count of older articles to insert (`insert-old`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<usize>,
    /// When `true` with `op = "insert-old"`, insert all older
    /// articles without prompting (`C-u / o`).
    #[serde(default)]
    pub all: bool,
    /// Auto-insert threshold for `op = "insert-old"` when neither
    /// `count` nor `all` is set; if more older articles exist,
    /// returns `prompt_needed = true` without mutating the stack.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_auto: Option<usize>,
    /// When `true` with `op = "insert-new"`, trigger a non-blocking
    /// remote sync job if no newer local articles are waiting.
    #[serde(default = "default_true")]
    pub sync_remote: bool,
}

/// Parameters for `view.limit.pop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewLimitPopParams {
    /// Target Summary view handle.
    pub view: u64,
    /// When `true`, pop every limit frame back to the view's base
    /// snapshot (`C-u / w`).
    #[serde(default)]
    pub all: bool,
}

/// Result returned by `view.limit.push` and `view.limit.pop`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewLimitResult {
    /// Active snapshot version after the limit operation.
    pub snap: u64,
    /// Visible rows in the active snapshot.
    pub total: usize,
    /// Unread real articles in the active snapshot.
    pub unread: usize,
    /// Unseen real articles in the active snapshot.
    pub unseen: usize,
    /// Signed change in visible rows (`prev_total - new_total`;
    /// negative when widening or popping adds rows).
    pub removed: i64,
    /// Active limit stack depth (`0` when unlimited).
    pub depth: usize,
    /// Short human-readable label for the top limit frame (empty
    /// when unlimited).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// Count of candidate articles with `article.extra IS NULL`
    /// during `/ A`, `/ R`, or `/ x` evaluation.
    #[serde(default)]
    pub unknown: usize,
    /// Remaining process-marked articles in this view (updated when
    /// `/ n` consumes `#`).
    #[serde(default)]
    pub process_count: u64,
    /// True when `insert-old` exceeded `max_auto` and requires a
    /// user count prompt before mutating the view.
    #[serde(default)]
    pub prompt_needed: bool,
    /// Count of available older articles (`insert-old`) or newly
    /// inserted articles (`insert-new`).
    #[serde(default)]
    pub available: usize,
    /// True when the active snapshot changed and was pushed/popped.
    #[serde(default)]
    pub changed: bool,
    /// Optional non-blocking sync job ID spawned by `insert-new`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// True when `/ b` or `/ h` encountered unindexed articles.
    #[serde(default)]
    pub partial: bool,
    /// Number of candidate articles lacking the required index tier.
    #[serde(default)]
    pub unindexed: usize,
}

/// Threading operation selector for `view.thread`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewThreadOpWire {
    /// Collapse the subthread rooted at `aid` (`T h`, `C-M-h`).
    Collapse,
    /// Expand the collapsed subthread rooted at `aid` (`T s`,
    /// `C-M-s`).
    Expand,
    /// Collapse all top-level threads that have children (`T H`).
    CollapseAll,
    /// Expand all collapsed threads (`T S`).
    ExpandAll,
    /// Toggle or set threaded vs flat layout (`T T`, `C-M-t`).
    ToggleThreading,
    /// Mark all articles in the subthread rooted at `aid` (`T k`,
    /// `C-M-k`).
    Kill,
    /// Force threaded layout and re-stitch the thread component
    /// containing `aid` (`T t`).
    Rethread,
    /// Move to the `n`-th next row at same or shallower depth
    /// (`T n`, `C-M-f`, `M-<down>`).
    Next,
    /// Move to the `n`-th previous row at same or shallower depth
    /// (`T p`, `C-M-b`, `M-<up>`).
    Prev,
    /// Move up `n` parent steps (`T u`).
    Up,
    /// Move down `n` first-child steps (`T d`).
    Down,
    /// Move to the top-level root of the current thread (`T o`).
    Top,
}

/// Mark action applied by `view.thread` with `op = "kill"`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ViewThreadKillMarkWire {
    /// Default (no prefix): mark subthread killed (`K` / read).
    #[default]
    Killed,
    /// Positive prefix (`C-u` / `1`): clear marks to unread.
    Unread,
    /// Zero prefix (`0`): mark subthread expirable (`E` / read).
    Expirable,
    /// Negative prefix (`-1`): tick all articles in subthread (`!`).
    Ticked,
}

/// Parameters for the `view.thread` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewThreadParams {
    /// Target Summary view handle.
    pub view: u64,
    /// Threading or structural navigation operation.
    pub op: ViewThreadOpWire,
    /// Current anchor article ID (required for subthread and
    /// relative navigation operations).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub article_id: Option<i64>,
    /// Repeat count for `next`, `prev`, `up`, `down` (default `1`).
    #[serde(default = "default_nav_count")]
    pub n: usize,
    /// Explicit threading mode for `toggle-threading` (`None`
    /// toggles, `Some(true)` enables threading, `Some(false)` flat).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threaded: Option<bool>,
    /// Mark variant for `op = "kill"`.
    #[serde(default)]
    pub mark: ViewThreadKillMarkWire,
    /// Whether `op = "kill"` hides killed/expirable subthreads
    /// (`nnus-summary-hide-killed-threads`, default `true`).
    #[serde(default = "default_true")]
    pub hide_killed: bool,
}

/// Result returned by the `view.thread` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewThreadResult {
    /// Active snapshot version after the operation.
    pub snap: u64,
    /// Total visible rows in the active snapshot.
    pub total: usize,
    /// Unread article count in the active snapshot.
    pub unread: usize,
    /// Unseen article count in the active snapshot.
    pub unseen: usize,
    /// Effective view layout mode (`"threaded"` or `"flat"`).
    pub mode: ViewModeWire,
    /// Target or resulting anchor article ID (moved-to row for nav,
    /// next unread for `kill` with killed/expirable, or current
    /// anchor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub article_id: Option<i64>,
    /// Zero-based snapshot index of `article_id`, if present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<usize>,
    /// Unfulfilled step count for `next`/`prev`/`up`/`down` (`0`
    /// when all requested steps succeeded).
    #[serde(default)]
    pub remaining: usize,
    /// True when the snapshot or persisted marks changed.
    #[serde(default)]
    pub changed: bool,
    /// Affected article IDs for `op = "kill"`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub affected: Vec<i64>,
    /// Updated database group unread count after `op = "kill"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_unread: Option<i64>,
    /// Sibling NNTP groups updated via Xref propagation as
    /// `[gid, unread]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub xref: Vec<(i64, i64)>,
}

/// Sort criterion selector for `view.sort` (`C-c C-s *`).
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewSortByWire {
    /// Group article number ascending (`C-c C-s C-n`).
    Number,
    /// Thread highest article number descending in threaded mode,
    /// ascending in flat mode (`C-c C-s RET C-n`).
    MostRecentNumber,
    /// Article Date ascending (`C-c C-s C-d`).
    Date,
    /// Thread latest Date descending in threaded mode, ascending in
    /// flat mode (`C-c C-s RET C-d`).
    MostRecentDate,
    /// Extracted author name/address alphabetically (`C-c C-s C-a`).
    Author,
    /// Recipient (`To` in `article.extra`) alphabetically, missing
    /// sorted last (`C-c C-s C-t`).
    Recipient,
    /// Simplified subject (`Re:` stripped) alphabetically
    /// (`C-c C-s C-s`).
    Subject,
    /// Article line count ascending (`C-c C-s C-l`).
    Lines,
    /// Article byte length ascending (`C-c C-s C-c`).
    Chars,
    /// Sorted comma-separated newsgroups alphabetically
    /// (`C-c C-s C-u`).
    Newsgroups,
    /// Named extra header in `article.extra` alphabetically, missing
    /// sorted last (`C-c C-s C-x`).
    Extra,
    /// Primary Gnus mark character ASCII order (`C-c C-s RET RET`).
    Marks,
    /// Pseudorandom shuffle (`C-c C-s C-r`).
    Random,
    /// Restore view's initial default sort (`C-c C-s C-o`).
    Original,
    /// Article score sort (`C-c C-s TAB`, reserved).
    Score,
}

/// Parameters for the `view.sort` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewSortParams {
    /// Target Summary view handle.
    pub view: u64,
    /// Requested sort criterion.
    pub by: ViewSortByWire,
    /// When `true`, reverse the sort order (`C-u` prefix).
    #[serde(default)]
    pub reverse: bool,
    /// When `true` (default), compare text keys case-insensitively.
    #[serde(default = "default_true")]
    pub case_fold: bool,
    /// Extra header name when `by = "extra"` (e.g. `"To"`, `"Cc"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// Optional deterministic seed when `by = "random"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
}

/// Result returned by the `view.sort` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewSortResult {
    /// Active snapshot version after sorting.
    pub snap: u64,
    /// Total visible rows in the active snapshot.
    pub total: usize,
    /// Unread article count in the active snapshot.
    pub unread: usize,
    /// Unseen article count in the active snapshot.
    pub unseen: usize,
    /// Effective sort criterion applied.
    pub by: ViewSortByWire,
    /// Whether reverse ordering was applied.
    pub reverse: bool,
    /// Short human-readable sort label (empty for `original`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// Count of rows lacking `article.extra` metadata for
    /// `recipient` or `extra` sorting.
    #[serde(default)]
    pub unknown: usize,
}

const fn default_window_before() -> usize {
    10
}

const fn default_window_after() -> usize {
    60
}

const fn default_nav_dir() -> i32 {
    1
}

const fn default_nav_count() -> usize {
    1
}
