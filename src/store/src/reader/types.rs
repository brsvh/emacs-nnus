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

//! Read-side query result DTOs returned by [`super::StoreReader`].

use std::path::PathBuf;

use nnus_core::{Aid, Epoch, GroupId, PackId, PackLoc, ServerId};
use roaring::RoaringBitmap;
use serde::Serialize;

use crate::state::PostingPolicy;

/// Metadata for opening a Summary view over a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupViewMeta {
    /// Numeric `group_info.id`.
    pub group_id: GroupId,
    /// Owning `server.id`.
    pub server_id: ServerId,
    /// Newsgroup name.
    pub group_name: String,
    /// Owning server name.
    pub server_name: String,
    /// Owning server backend kind (`"nntp"`, `"local"`, etc.).
    pub server_kind: String,
    /// Sanitized server JSON configuration.
    pub server_config: String,
    /// Persisted `server.state`.
    pub server_state: i64,
    /// Highest synced overview article number (`0` when unsynced).
    pub ov_high: i64,
    /// Group kind (`0` newsgroup, `3` search, etc.).
    pub group_kind: i64,
    /// Optional raw `group_info.params` JSON.
    pub group_params: Option<String>,
}

/// One pending change entry from `index_queue`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct IndexQueueEntry {
    /// Monotonic queue sequence number.
    pub seq: i64,
    /// Target article identifier.
    pub aid: Aid,
    /// Operation code (`1` header, `2` body, `3` drop_body, `4` del).
    pub op: i64,
}

/// Summary statistics for `index_queue`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct IndexQueueStats {
    /// Total queued change entries awaiting prune.
    pub pending: u64,
    /// Minimum pending sequence number, if any.
    pub min_seq: Option<i64>,
    /// Maximum pending sequence number, if any.
    pub max_seq: Option<i64>,
}

/// Article metadata and active group/server memberships needed to
/// build or update one Tantivy search document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexArticleRow {
    /// Global article identifier (`article.id`).
    pub aid: Aid,
    /// Residency state (`0..=3`).
    pub state: i64,
    /// Extended flag bitmask (`article.xflags`).
    pub xflags: i64,
    /// Article UTC timestamp (`article.date`).
    pub date: Option<i64>,
    /// Decoded UTF-8 subject (`article.subject`).
    pub subject: Option<String>,
    /// Decoded UTF-8 author (`article.author`).
    pub author: Option<String>,
    /// Optional JSON extra headers (`article.extra`).
    pub extra: Option<String>,
    /// Normalized `Message-ID` without angle brackets.
    pub mid: String,
    /// Packed `.nnpk` location when a body is present.
    pub loc: Option<PackLoc>,
    /// Raw RFC 5322 byte length hint, if recorded.
    pub bytes: Option<u64>,
    /// Stored 8-bit `article.mime_class`, if classified.
    pub mime_class: Option<u32>,
    /// All active-epoch `group_info.id` values containing `aid`.
    pub groups: Vec<i64>,
    /// Deduplicated owning `server.id` values for active groups.
    pub servers: Vec<i64>,
}

/// Active-epoch origin group membership for a search-hit article.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArticleOrigin {
    /// Active group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Active group name (`group_info.name`).
    pub group_name: String,
    /// Owning server identifier (`group_info.server`).
    pub server_id: ServerId,
    /// Group-local article number (`group_article.artnum`).
    pub artnum: u32,
}

/// Full metadata record for displaying one article (`article.get`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArticleRecord {
    /// Global article identifier.
    pub aid: Aid,
    /// Storage residency state (`0..=3`).
    pub state: i64,
    /// `article.xflags` bitmask (`bit 0 = remote_absent`,
    /// `bit 2 = forgotten`).
    pub xflags: i64,
    /// Normalized `Message-ID` (without angle brackets).
    pub mid: String,
    /// Packed `.nnpk` location when a body is present.
    pub loc: Option<PackLoc>,
    /// Raw RFC 5322 byte length hint, if recorded.
    pub bytes: Option<u64>,
    /// Stored 8-bit `article.mime_class`, if classified.
    pub mime_class: Option<u32>,
    /// Parent article ID, if any.
    pub parent: Option<i64>,
    /// Thread root article ID, if any.
    pub root: Option<i64>,
    /// Computed ancestor depth from root (`0` for root).
    pub depth: u32,
    /// Optional JSON object of extra headers (`to`, `cc`,
    /// `keywords`).
    pub extra: Option<String>,
}

/// Resolved packfile path and optional Zstd dictionary metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackFileLocation {
    /// Pack identifier.
    pub pack_id: PackId,
    /// Filesystem path to the `.nnpk` packfile.
    pub path: PathBuf,
    /// Dictionary identifier (`0` when uncompressed/plain).
    pub dict_id: u32,
    /// Dictionary scope label.
    pub dict_scope: String,
    /// Filesystem path to the dictionary file when `dict_id > 0`.
    pub dict_path: Option<PathBuf>,
}

/// Single row returned by a 70-row Summary window query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SummaryRow {
    /// Group article number (`group_article.artnum`).
    pub artnum: i64,
    /// Global article identifier (`article.id`).
    pub aid: i64,
    /// Article state (`0..=3`).
    pub state: i64,
    /// Message UTC timestamp.
    pub date: Option<i64>,
    /// Line count.
    pub lines: Option<i64>,
    /// Decoded author string.
    pub author: Option<String>,
    /// Decoded subject string.
    pub subject: Option<String>,
}

/// Exact `Message-ID` lookup result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MessageLookup {
    /// Article identifier (`article.id`).
    pub aid: i64,
    /// Article state (`0..=3`).
    pub state: i64,
    /// Stored normalized `Message-ID`.
    pub mid: String,
    /// Decoded subject.
    pub subject: Option<String>,
}

/// Storage size statistics for one table or index from `dbstat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TableStat {
    /// Table or index name.
    pub name: String,
    /// Total allocated SQLite bytes (`SUM(pgsize)`).
    pub bytes: i64,
    /// SQLite page count.
    pub pages: i64,
}

/// Server metadata row returned by
/// [`crate::StoreReader::server_list`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServerRow {
    /// Server primary key (`server.id`).
    pub id: i64,
    /// Protocol kind (`nntp`, `imap`, `feed`, `smtp`, `local`,
    /// `maildir`).
    pub kind: String,
    /// Unique server name (`server.name`).
    pub name: String,
    /// Redacted server configuration JSON (`server.config`).
    pub config: String,
    /// Cached capability JSON (`server.caps`).
    pub caps: Option<String>,
    /// Server state code (`server.state`).
    pub state: i64,
    /// UTC timestamp of the last successful `LIST ACTIVE` sync.
    pub active_fetched: Option<i64>,
    /// True when this server is an unpromoted ad-hoc foreign server.
    pub ephemeral: bool,
    /// Total groups associated with this server.
    pub group_count: i64,
    /// Subscribed (`level <= 5`) groups on this server.
    pub subscribed_count: i64,
}

/// Single group entry returned by
/// [`crate::StoreReader::group_browse_page`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrowseGroupRow {
    /// Group database ID (`group_info.id`).
    pub id: i64,
    /// Canonical group name (`group_info.name`).
    pub name: String,
    /// Subscription level (`1..=9`).
    pub level: i64,
    /// Remote active low watermark (`group_info.active_low`).
    pub active_low: Option<i64>,
    /// Remote active high watermark (`group_info.active_high`).
    pub active_high: Option<i64>,
    /// Estimated article count on the server.
    pub estimated_count: i64,
    /// INN `LIST ACTIVE` 4th-column posting status flag.
    pub active_status: Option<String>,
    /// Derived posting permission from `active_status`.
    pub posting: PostingPolicy,
    /// Cached short description (`group_info.description`).
    pub description: Option<String>,
}

/// Paginated browse result returned by
/// [`crate::StoreReader::group_browse_page`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BrowseGroupPage {
    /// Owning server identifier (`server.id`).
    pub server_id: i64,
    /// Total groups matching `pattern` across all pages.
    pub total: usize,
    /// Requested zero-based starting offset.
    pub offset: usize,
    /// Requested page size ceiling.
    pub limit: usize,
    /// Ordered rows within the requested page slice.
    pub rows: Vec<BrowseGroupRow>,
}

/// Row returned by [`crate::StoreReader::group_list`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupSummary {
    /// Group database ID.
    pub id: i64,
    /// Owning server ID.
    pub server_id: i64,
    /// Owning server name.
    pub server_name: String,
    /// Group name.
    pub name: String,
    /// Group kind code (`0=nntp`, `1=imap`, `2=rss`, `3=local`).
    pub kind: i64,
    /// Subscription level (`1..=9`).
    pub level: i64,
    /// Derived from `level <= LEVEL_SUBSCRIBED_MAX` (`1..=5`).
    pub subscribed: bool,
    /// Cached active-epoch unread article count.
    pub unread: i64,
    /// Active-epoch ticked count (`0` if `with_counts=false`).
    pub ticked: u64,
    /// Remote active low watermark.
    pub active_low: Option<i64>,
    /// Remote active high watermark.
    pub active_high: Option<i64>,
    /// Remote active article count estimate.
    pub active_count: Option<i64>,
    /// INN `LIST ACTIVE` 4th-column posting status flag.
    pub active_status: Option<String>,
    /// Derived posting permission from `active_status`.
    pub posting: PostingPolicy,
    /// Unix timestamp when this group was first discovered.
    pub first_seen: Option<i64>,
    /// Flat-mode display ordering position.
    pub pos: i64,
    /// Cached newsgroup description (`LIST NEWSGROUPS`).
    pub description: Option<String>,
    /// Unix timestamp when `description` was last fetched.
    pub desc_fetched: Option<i64>,
}

/// Full group metadata row for IPC `group.list` positional encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupWireRow {
    /// Group database ID (`group_info.id`).
    pub gid: i64,
    /// Owning server ID (`group_info.server`).
    pub server_id: i64,
    /// Owning server name (`server.name`).
    pub server_name: String,
    /// Owning server backend kind (`server.kind`).
    pub server_kind: String,
    /// Persisted server state code (`server.state`).
    pub server_state: i64,
    /// Redacted server configuration JSON (`server.config`).
    pub server_config: String,
    /// Last successful server active-list sync timestamp.
    pub server_active_fetched: Option<i64>,
    /// Subscription level (`1..=9`).
    pub level: i64,
    /// Cached active-epoch unread article count.
    pub unread: i64,
    /// Active-epoch ticked article count.
    pub ticked: u64,
    /// Active-epoch dormant article count.
    pub dormant: u64,
    /// Active-epoch total article count (`unread + read` or active
    /// estimate).
    pub total: u64,
    /// Canonical group name (`group_info.name`).
    pub name: String,
    /// INN `LIST ACTIVE` 4th-column posting status flag.
    pub active_status: Option<String>,
    /// Group kind code (`0..=6`).
    pub kind: i64,
    /// Assigned topic ID, if any (`group_topic.topic`).
    pub topic: Option<i64>,
    /// Flat-mode display ordering position (`group_info.pos`).
    pub pos: i64,
    /// Cached short description (`group_info.description`).
    pub description: Option<String>,
    /// Unix timestamp when `description` was last fetched.
    pub desc_fetched: Option<i64>,
    /// Lowest synced overview article number (`group_info.ov_low`).
    pub ov_low: Option<i64>,
    /// Highest synced overview article number (`group_info.ov_high`).
    pub ov_high: i64,
    /// Remote active low watermark (`group_info.active_low`).
    pub active_low: Option<i64>,
    /// Remote active high watermark (`group_info.active_high`).
    pub active_high: Option<i64>,
    /// Remote active article count estimate
    /// (`group_info.active_count`).
    pub active_count: Option<i64>,
    /// Last active-list observation timestamp
    /// (`group_info.active_seen`).
    pub active_seen: Option<i64>,
    /// Highest IMAP `MODSEQ` (`group_info.highest_modseq`).
    pub highest_modseq: Option<i64>,
    /// Optional raw JSON parameters (`group_info.params`).
    pub params: Option<String>,
    /// Latest feed fetch error (`feed_state.error`), if any.
    pub feed_error: Option<String>,
    /// Latest feed HTTP status (`feed_state.http_status`), if any.
    pub feed_http_status: Option<i64>,
    /// Latest feed fetch Unix timestamp (`feed_state.last_fetch`).
    pub feed_last_fetch: Option<i64>,
    /// Latest Maildir folder scan timestamp
    /// (`maildir_folder_state.last_scan`).
    pub maildir_last_scan: Option<i64>,
}

/// Target metadata for background `sync.now` / `group.backfill` jobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupSyncTarget {
    /// Group database ID (`group_info.id`).
    pub group_id: GroupId,
    /// Canonical group name.
    pub group_name: String,
    /// Owning server ID.
    pub server_id: ServerId,
    /// Owning server name.
    pub server_name: String,
    /// Owning server kind (`nntp`, `imap`, `rss`, `local`, ...).
    pub server_kind: String,
    /// Owning server JSON config string.
    pub server_config: String,
    /// Current subscription level (`1..=9`).
    pub level: i64,
    /// Lowest synced overview number in active epoch, if any.
    pub ov_low: Option<i64>,
}

/// Group description record returned by
/// [`crate::StoreReader::group_descriptions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupDescription {
    /// Group primary key (`group_info.id`).
    pub group_id: i64,
    /// Owning server ID (`group_info.server`).
    pub server_id: i64,
    /// Owning server name (`server.name`).
    pub server_name: String,
    /// Canonical group name (`group_info.name`).
    pub name: String,
    /// Cached description text, if available.
    pub description: Option<String>,
    /// Unix UTC timestamp when the description was last fetched.
    pub desc_fetched: Option<i64>,
}

/// Topic node and its ordered member group IDs (`topic` +
/// `group_topic`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TopicRecord {
    /// Topic identifier.
    pub id: i64,
    /// Unique topic name.
    pub name: String,
    /// Optional parent topic ID (`None` for top-level topics).
    pub parent: Option<i64>,
    /// Ordering position among siblings.
    pub pos: i64,
    /// Whether the topic is collapsed/hidden by default.
    pub hidden: bool,
    /// Member `group_info.id` list ordered by `(pos ASC, grp ASC)`.
    pub group_ids: Vec<i64>,
}

/// Topics and ordered memberships returned by
/// [`crate::StoreReader::topic_list_wire`].
pub type TopicWireList = (Vec<TopicRecord>, Vec<TopicMemberRecord>);

/// Ordered topic membership entry from `group_topic`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TopicMemberRecord {
    /// Owning topic identifier (`topic.id`).
    pub topic_id: i64,
    /// Member group identifier (`group_info.id`).
    pub group_id: i64,
    /// Ordering position of the group within the topic.
    pub pos: i64,
}

/// Active epoch summary for a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupEpochInfo {
    /// Group identifier.
    pub id: i64,
    /// Group name.
    pub name: String,
    /// Active epoch.
    pub epoch: i64,
    /// Cached unread count.
    pub unread: i64,
}

/// Cardinalities of the 4 global `aid`-space bitmaps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GlobalMarkCounts {
    /// `meta.marks_seq` watermark.
    pub marks_seq: i64,
    /// Count of `aid`s in `read_all`.
    pub read_all: u64,
    /// Count of `aid`s in `ticked_any`.
    pub ticked_any: u64,
    /// Count of `aid`s in `dormant_any`.
    pub dormant_any: u64,
    /// Count of `aid`s in `persistent`.
    pub persistent: u64,
}

/// Full output of `nnusctl db stats`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DbStats {
    /// Database file path.
    pub path: PathBuf,
    /// Main SQLite file size on disk in bytes.
    pub file_bytes: u64,
    /// Total `article` rows.
    pub messages: i64,
    /// Total `group_article` rows.
    pub group_articles: i64,
    /// Amortized database bytes per `group_article` (or `article`).
    pub bytes_per_row: f64,
    /// Per-table and per-index size breakdown from `dbstat`.
    pub objects: Vec<TableStat>,
    /// Active group epochs and unread counts.
    pub groups: Vec<GroupEpochInfo>,
    /// Aggregated `global_marks` cardinalities.
    pub global_marks: GlobalMarkCounts,
}

/// Pending article target needing body fetch (`loc IS NULL`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingBodyTarget {
    /// Active-epoch group article number.
    pub artnum: u32,
    /// Deduplicated global article identifier.
    pub aid: Aid,
}

/// Owning `(server_id, server_name, group_id, group_name)` tuple.
pub type PrimaryGroupInfo = (ServerId, String, GroupId, String);

/// Full metadata row from the `pack` table joined with `zdict`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PackRow {
    /// Pack identifier.
    pub id: PackId,
    /// Pool tag (`0` persistent, `1` cache).
    pub pool: i64,
    /// Cache generation (`0` for persistent pool).
    pub generation: i64,
    /// Packfile filesystem path.
    pub path: PathBuf,
    /// Dictionary identifier (`0` = no dictionary).
    pub dict_id: u32,
    /// Dictionary scope label.
    pub dict_scope: String,
    /// Optional dictionary file path on disk.
    pub dict_path: Option<PathBuf>,
    /// Zstd compression level recorded for this pack.
    pub level: i64,
    /// Pack state (`0` open, `1` sealed, `2` compacting, `3` dead).
    pub state: i64,
    /// Total records ever written to this pack.
    pub frames: i64,
    /// Total file size in bytes.
    pub bytes: i64,
    /// Currently live (referenced) record count.
    pub live_frames: i64,
    /// Currently live compressed byte count.
    pub live_bytes: i64,
    /// Creation Unix timestamp.
    pub created: i64,
    /// Optional seal Unix timestamp.
    pub sealed: Option<i64>,
}

/// Residency and location snapshot for one article used by
/// persistence and migration operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArticleLocRow {
    /// Article identifier.
    pub aid: Aid,
    /// Current residency state (`0..=3`).
    pub state: i64,
    /// Extended flag bitmask (`article.xflags`).
    pub xflags: i64,
    /// Current `.nnpk` location when fetched or persistent.
    pub loc: Option<PackLoc>,
    /// Known raw byte count, if any.
    pub bytes: Option<i64>,
    /// Normalized `Message-ID` without angle brackets.
    pub mid: String,
}

/// Active-epoch candidate article evaluated during local expiry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiryCandidateRow {
    /// Article identifier.
    pub aid: Aid,
    /// Group article number in the active epoch.
    pub artnum: u32,
    /// Residency state (`1` overview, `2` fetched, `3` persistent).
    pub state: i64,
    /// Extended flag bitmask (`article.xflags`).
    pub xflags: i64,
    /// Article `Date` Unix timestamp, if available.
    pub date: Option<i64>,
    /// Local arrival Unix timestamp, if available.
    pub arrived: Option<i64>,
    /// Current `.nnpk` location when `state == 2`.
    pub loc: Option<PackLoc>,
    /// Whether the article is marked read in this group.
    pub is_read: bool,
    /// Whether the article carries `ArticleMark::Expirable` (`E`).
    pub is_expirable: bool,
    /// Whether protected (`ticked`, `dormant`, or `persistent`).
    pub is_protected: bool,
}

/// Candidate article evaluated during declarative Agent policy fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentFetchCandidate {
    /// Article identifier.
    pub aid: Aid,
    /// Active-epoch article number in the group.
    pub artnum: u32,
    /// Known raw byte size from overview (`0` if unknown).
    pub bytes: u64,
    /// Known line count from overview (`0` if unknown).
    pub lines: u32,
    /// Whether the article is unread in the group.
    pub is_unread: bool,
    /// Whether the article carries `ArticleMark::Downloadable` (`@`).
    pub is_downloadable: bool,
}

/// Selector for [`crate::StoreReader::pending_body_targets`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchSelector {
    /// Most recent `N` articles in the group (by `num DESC`).
    Recent(usize),
    /// All articles in the group lacking a cached body.
    All,
    /// Specific explicit `aid`s in the group.
    Aids(Vec<Aid>),
}

/// Ancestor sparse candidate discovered along a `parent` chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SparseCandidate {
    /// Sparse `article.id`.
    pub aid: Aid,
    /// Normalized `Message-ID` (without angle brackets).
    pub mid: String,
    /// `article.xflags` bitmask (`XFLAG_REMOTE_ABSENT`, etc.).
    pub xflags: i64,
    /// Last `430` check timestamp (stored in `arrived` for sparse).
    pub checked_at: Option<i64>,
}

/// Compact article metadata row used during online referral planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferArticleInfo {
    /// Global article identifier (`article.id`).
    pub aid: i64,
    /// Normalized `Message-ID` (without angle brackets).
    pub mid: String,
    /// Residency state (`0..=3`).
    pub state: i64,
    /// Extended flags (`XFLAG_*`).
    pub xflags: i64,
    /// Direct thread parent `article.id`, if linked.
    pub parent: Option<i64>,
    /// Thread root `article.id`, if assigned.
    pub root: Option<i64>,
    /// Arrival / last `430` check Unix timestamp.
    pub arrived: Option<i64>,
    /// Encoded `[i64]` `References` hash blob, if stored.
    pub refs: Option<Vec<u8>>,
}

/// NNTP server resolution row used during online referral planning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferServerRow {
    /// Server identifier (`server.id`).
    pub sid: i64,
    /// Server name (`server.name`).
    pub name: String,
    /// Redacted server configuration JSON (`server.config`).
    pub config: String,
    /// Persisted server state (`SERVER_STATE_*`).
    pub db_state: i64,
}

/// Sync watermark and bitmap snapshot for one group.
#[derive(Debug, Clone)]
pub struct GroupSyncState {
    /// Group identifier.
    pub id: GroupId,
    /// Owning server identifier.
    pub server: ServerId,
    /// Group / newsgroup name.
    pub name: String,
    /// Active epoch.
    pub epoch: i64,
    /// Last observed server low watermark.
    pub active_low: Option<i64>,
    /// Last observed server high watermark.
    pub active_high: Option<i64>,
    /// Last observed server article count.
    pub active_count: Option<i64>,
    /// Lowest synced overview number in the active epoch.
    pub ov_low: Option<i64>,
    /// Highest synced overview number in the active epoch.
    pub ov_high: i64,
    /// `marks[OvSynced]` bitmap for the active epoch.
    pub ov_synced: RoaringBitmap,
    /// `marks[ServerGone]` bitmap for the active epoch.
    pub server_gone: RoaringBitmap,
}

/// Full output of `nnusctl db verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct VerifyReport {
    /// Overall pass/fail status.
    pub ok: bool,
    /// Result of `PRAGMA integrity_check`.
    pub integrity_check: String,
    /// Number of `STRICT` tables verified (expected 25).
    pub strict_tables: usize,
    /// Whether all 25 expected tables exist and are `STRICT`.
    pub all_strict: bool,
    /// Number of groups whose cached `unread` differed from truth.
    pub unread_mismatches: usize,
    /// Whether persisted `global_marks` + journal match ground truth
    /// bit-for-bit.
    pub global_marks_exact: bool,
    /// Human-readable error details if `ok == false`.
    pub errors: Vec<String>,
}

/// Persisted Maildir folder scan cursor (`maildir_folder_state`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaildirFolderStateRow {
    /// Group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Relative folder path beneath the Maildir server root.
    pub rel_path: String,
    /// Cached nanosecond `mtime` of `<folder>/cur`.
    pub cur_mtime_ns: i64,
    /// Cached nanosecond `mtime` of `<folder>/new`.
    pub new_mtime_ns: i64,
    /// Unix timestamp (seconds) of the last completed scan.
    pub last_scan: i64,
}

/// Persisted Maildir message sidecar row (`maildir_entry`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaildirEntryRow {
    /// Group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Active group epoch.
    pub epoch: Epoch,
    /// Monotonic local article number in `(group_id, epoch)`.
    pub artnum: u32,
    /// Deduplicated global article identifier (`article.id`).
    pub aid: Aid,
    /// Subdirectory (`"cur"` or `"new"`).
    pub subdir: String,
    /// Complete Maildir filename inside `subdir`.
    pub filename: String,
    /// Prefix before `:2,` preserving `,U=`, `,FMD5=`, `,S=` tokens.
    pub base_prefix: String,
    /// Optional numeric `,U=<uid>` token.
    pub uid: Option<i64>,
    /// Last scanned canonical `:2,<flags>` baseline string.
    pub disk_flags: String,
    /// Message byte size on disk.
    pub size: i64,
    /// File modification timestamp in Unix nanoseconds.
    pub mtime_ns: i64,
}

/// Lightweight primary-key snapshot of `article.loc` and
/// `article.bytes` for fast [`crate::StoreReader::article_loc_hint`]
/// lookups.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArticleLocHint {
    /// Current `.nnpk` location when stored in a packfile.
    pub loc: Option<PackLoc>,
    /// Recorded raw byte size hint, if known.
    pub bytes: Option<u64>,
}

/// Lightweight `maildir_entry` lookup row returned by
/// [`crate::StoreReader::maildir_entry_hit_for_aid`] without joining
/// server or folder-state tables.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaildirEntryHit {
    /// Group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Active group epoch.
    pub epoch: Epoch,
    /// Article number inside `(group_id, epoch)`.
    pub artnum: u32,
    /// Subdirectory (`"cur"` or `"new"`).
    pub subdir: String,
    /// Cached Maildir filename.
    pub filename: String,
    /// Prefix before `:2,` for `ENOENT` relocation.
    pub base_prefix: String,
}

/// Resolved Maildir message location joined with server config and
/// folder relative path for `BodyResolver`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaildirBodyLocation {
    /// Group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Active group epoch.
    pub epoch: Epoch,
    /// Article number inside `(group_id, epoch)`.
    pub artnum: u32,
    /// Global article identifier (`article.id`).
    pub aid: Aid,
    /// Owning Maildir server name (`server.name`).
    pub server_name: String,
    /// Redacted server configuration JSON (`server.config`).
    pub server_config: String,
    /// Folder relative path beneath the Maildir server root.
    pub rel_path: String,
    /// Subdirectory (`"cur"` or `"new"`).
    pub subdir: String,
    /// Cached Maildir filename.
    pub filename: String,
    /// Prefix before `:2,` for `ENOENT` relocation.
    pub base_prefix: String,
    /// Cached canonical `:2,<flags>` baseline string.
    pub disk_flags: String,
}

/// Local physical storage locator returned by
/// [`crate::StoreReader::body_locator_for_aid`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BodyLocator {
    /// Raw RFC 5322 body stored in a `.nnpk` packfile.
    Pack(PackLoc),
    /// Raw RFC 5322 body stored in an external or managed Maildir.
    Maildir(MaildirBodyLocation),
}

/// Active-epoch article and mark flags for lossless Maildir export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupExportEntry {
    /// Active-epoch article number.
    pub artnum: u32,
    /// Global article identifier.
    pub aid: Aid,
    /// Normalized `Message-ID`.
    pub mid: String,
    /// Whether `ArticleMark::Read` (`S`) is set.
    pub read: bool,
    /// Whether `ArticleMark::Ticked` (`F`) is set.
    pub ticked: bool,
    /// Whether `ArticleMark::Replied` (`R`) is set.
    pub replied: bool,
    /// Whether `ArticleMark::Forwarded` (`P`) is set.
    pub forwarded: bool,
}

/// Persisted HTTP conditional-GET and backoff state from
/// `feed_state`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeedStateRow {
    /// Owning feed group identifier (`feed_state.grp`).
    pub group_id: GroupId,
    /// Last received HTTP `ETag` validator, if any.
    pub etag: Option<String>,
    /// Last received HTTP `Last-Modified` validator, if any.
    pub last_modified: Option<String>,
    /// Unix timestamp of the most recent poll attempt.
    pub last_fetch: Option<i64>,
    /// Earliest Unix timestamp for the next scheduled poll.
    pub next_fetch: Option<i64>,
    /// Most recent HTTP status code (`200`, `304`, etc.).
    pub http_status: Option<i64>,
    /// Last poll error summary, if the previous poll failed.
    pub error: Option<String>,
}

/// One known entry row from `feed_item`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedItemRow {
    /// Owning feed group identifier.
    pub group_id: GroupId,
    /// `xxh3_64` hash of `guid`.
    pub guid_h: i64,
    /// Entry GUID string.
    pub guid: String,
    /// Linked global `article.id`.
    pub aid: Aid,
    /// Stored 8-byte content digest for revision detection.
    pub content_h: Option<Vec<u8>>,
    /// Entry last-updated Unix timestamp.
    pub updated: Option<i64>,
}

/// Historical article body snapshot row from `article_rev`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArticleRevRow {
    /// Article identifier.
    pub aid: Aid,
    /// Monotonic revision number (`1`, `2`, ...).
    pub rev: i64,
    /// `.nnpk` pack location for this revision snapshot.
    pub loc: PackLoc,
    /// 16-byte `XXH3-128` hash of raw RFC 5322 bytes.
    pub body_h: Vec<u8>,
    /// Unix timestamp when this revision was stored.
    pub seen: i64,
}

/// Summary of one subscribed or unsubscribed syndication feed group
/// (`group_info.kind = 2`) joined with `feed_state` and its primary
/// topic hierarchy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FeedGroupRow {
    /// Feed group identifier.
    pub group_id: GroupId,
    /// Owning `rss` server identifier.
    pub server_id: ServerId,
    /// Group name displayed in `*nnus-group*`.
    pub name: String,
    /// Subscription level (`1..=9`).
    pub level: i64,
    /// Current unread count.
    pub unread: i64,
    /// Raw JSON `group_info.params` string.
    pub params: String,
    /// Optional feed subtitle/description.
    pub description: Option<String>,
    /// Enclosing topic path from outermost to innermost (empty if
    /// unassigned).
    pub topic_path: Vec<String>,
    /// Optional `feed_state` snapshot.
    pub state: Option<FeedStateRow>,
}
