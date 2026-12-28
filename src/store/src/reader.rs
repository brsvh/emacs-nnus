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

//! Read-only WAL snapshot queries, `dbstat` accounting, and full
//! store verification (`nnusctl db stats` / `nnusctl db verify`).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use nnus_core::{Aid, GroupId, PackId, PackLoc, ServerId};
use roaring::RoaringBitmap;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Serialize;

use crate::StoreError;
use crate::hash::{mid_hash, normalize_mid};
use crate::marks::{
    ArticleMark, GlobalMarkKind, GlobalMarks, SyncRange,
    deserialize_bitmap,
};
use crate::recovery::{
    compute_group_unread, load_and_replay_global_marks,
    load_group_mark_bitmap, load_sync_range_bitmap, read_marks_seq,
    rebuild_global_marks_from_truth,
};
use crate::schema::{
    BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND, EXPECTED_TABLES,
    apply_pragmas,
};
use crate::state::{
    ArticleState, GroupKind, LEVEL_SUBSCRIBED_MAX, PostingPolicy,
    XFLAG_FORGOTTEN, is_group_subscribed, posting_allowed,
    validate_group_level,
};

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

/// Server metadata row returned by [`StoreReader::server_list`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ServerRow {
    /// Server primary key (`server.id`).
    pub id: i64,
    /// Protocol kind (`nntp`, `imap`, `rss`, `smtp`, `local`).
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

/// Single group entry returned by [`StoreReader::group_browse_page`].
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
/// [`StoreReader::group_browse_page`].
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

/// Row returned by [`StoreReader::group_list`].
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
/// [`StoreReader::group_descriptions`].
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
/// [`StoreReader::topic_list_wire`].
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

/// Selector for [`StoreReader::pending_body_targets`].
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
    /// Number of `STRICT` tables verified (expected 20).
    pub strict_tables: usize,
    /// Whether all 20 expected tables exist and are `STRICT`.
    pub all_strict: bool,
    /// Number of groups whose cached `unread` differed from truth.
    pub unread_mismatches: usize,
    /// Whether persisted `global_marks` + journal match ground truth
    /// bit-for-bit.
    pub global_marks_exact: bool,
    /// Human-readable error details if `ok == false`.
    pub errors: Vec<String>,
}

/// Read-only WAL handle to `meta.sqlite`.
pub struct StoreReader {
    path: PathBuf,
    conn: Connection,
}

impl fmt::Debug for StoreReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreReader")
            .field("path", &self.path)
            .finish()
    }
}

impl StoreReader {
    /// Open `db_path` in read-only WAL mode.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if the file cannot be opened.
    pub fn open(db_path: &Path) -> Result<Self, StoreError> {
        if db_path.as_os_str().is_empty() {
            return Err(StoreError::InvalidInput(
                "database path cannot be empty".to_owned(),
            ));
        }
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        apply_pragmas(&conn, true)?;
        Ok(Self {
            path: db_path.to_path_buf(),
            conn,
        })
    }

    /// Run a read-only query closure against the underlying WAL
    /// connection (`query_only = ON`).
    ///
    /// # Errors
    ///
    /// Propagates any [`StoreError`] returned by `f`.
    pub fn with_conn<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Connection) -> Result<T, StoreError>,
    {
        f(&self.conn)
    }

    /// Resolve a group specifier (either numeric group ID or exact
    /// group name) to its [`GroupId`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn resolve_group(
        &self,
        spec: &str,
    ) -> Result<Option<GroupId>, StoreError> {
        if let Ok(id) = spec.parse::<i64>() {
            let found: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM group_info WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(gid) = found {
                return Ok(Some(GroupId::new(gid)));
            }
        }
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM group_info WHERE name = ?1 LIMIT 1",
                [spec],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.map(GroupId::new))
    }

    /// Look up owning server and sync metadata for `group_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_view_meta(
        &self,
        group_id: GroupId,
    ) -> Result<Option<GroupViewMeta>, StoreError> {
        let row = self
            .conn
            .query_row(
                concat!(
                    "SELECT g.server, g.name, s.name, s.kind, ",
                    "s.config, s.state, g.ov_high, g.kind, ",
                    "g.params ",
                    "FROM group_info g ",
                    "JOIN server s ON s.id = g.server ",
                    "WHERE g.id = ?1"
                ),
                [group_id.get()],
                |r| {
                    Ok(GroupViewMeta {
                        group_id,
                        server_id: ServerId::new(r.get(0)?),
                        group_name: r.get(1)?,
                        server_name: r.get(2)?,
                        server_kind: r.get(3)?,
                        server_config: r.get(4)?,
                        server_state: r.get(5)?,
                        ov_high: r.get(6)?,
                        group_kind: r.get(7)?,
                        group_params: r.get(8)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    /// Resolve `anchor_aid`'s normalized subject hash and all `aid`s
    /// in `(group_id, epoch)` sharing that `subj_h`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn same_subject_aids(
        &self,
        group_id: GroupId,
        epoch: i64,
        anchor_aid: i64,
    ) -> Result<(Option<i64>, Vec<u32>), StoreError> {
        let subj_h: Option<i64> = self
            .conn
            .query_row(
                "SELECT subj_h FROM article WHERE id = ?1",
                [anchor_aid],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let Some(sh) = subj_h else {
            return Ok((None, Vec::new()));
        };
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.aid FROM group_article ga ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND ga.epoch = ?2 ",
            "AND a.subj_h = ?3"
        ))?;
        let rows = stmt
            .query_map((group_id.get(), epoch, sh), |r| {
                r.get::<_, i64>(0)
            })?;
        let mut aids = Vec::new();
        for row in rows {
            if let Ok(a32) = u32::try_from(row?) {
                aids.push(a32);
            }
        }
        Ok((Some(sh), aids))
    }

    /// Resolve a group specifier scoped to an optional server name.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn resolve_group_on_server(
        &self,
        spec: &str,
        server_name: Option<&str>,
    ) -> Result<Option<GroupId>, StoreError> {
        let Some(srv) = server_name else {
            return self.resolve_group(spec);
        };
        if let Ok(id) = spec.parse::<i64>() {
            let found: Option<i64> = self
                .conn
                .query_row(
                    concat!(
                        "SELECT g.id FROM group_info g ",
                        "JOIN server s ON s.id = g.server ",
                        "WHERE g.id = ?1 AND s.name = ?2"
                    ),
                    (id, srv),
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(gid) = found {
                return Ok(Some(GroupId::new(gid)));
            }
        }
        let found: Option<i64> = self
            .conn
            .query_row(
                concat!(
                    "SELECT g.id FROM group_info g ",
                    "JOIN server s ON s.id = g.server ",
                    "WHERE g.name = ?1 AND s.name = ?2 LIMIT 1"
                ),
                (spec, srv),
                |r| r.get(0),
            )
            .optional()?;
        Ok(found.map(GroupId::new))
    }

    /// List groups with `level <= max_level` ordered by group ID.
    ///
    /// When `with_counts` is `true`, decodes each active-epoch
    /// `Ticked` bitmap to populate [`GroupSummary::ticked`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `max_level` is outside `1..=9` or a
    /// query fails.
    pub fn group_list(
        &self,
        max_level: i64,
        with_counts: bool,
    ) -> Result<Vec<GroupSummary>, StoreError> {
        let max_lv = validate_group_level(max_level)?;
        let mut out = Vec::new();
        if with_counts {
            struct ListRow {
                id: i64,
                server_id: i64,
                server_name: String,
                name: String,
                kind: i64,
                level: i64,
                unread: i64,
                active_low: Option<i64>,
                active_high: Option<i64>,
                active_count: Option<i64>,
                active_status: Option<String>,
                first_seen: Option<i64>,
                pos: i64,
                description: Option<String>,
                desc_fetched: Option<i64>,
                tick_blob: Option<Vec<u8>>,
            }
            let mut stmt = self.conn.prepare(concat!(
                "SELECT g.id, g.server, s.name, g.name, g.kind, ",
                "g.level, g.unread, g.active_low, g.active_high, ",
                "g.active_count, g.active_status, g.first_seen, ",
                "g.pos, g.description, g.desc_fetched, m.bitmap ",
                "FROM group_info g ",
                "JOIN server s ON s.id = g.server ",
                "LEFT JOIN mark m ON m.grp = g.id ",
                "AND m.kind = ?1 AND m.epoch = g.epoch ",
                "WHERE g.level <= ?2 ",
                "ORDER BY g.level, g.pos, g.id"
            ))?;
            let rows = stmt.query_map(
                (ArticleMark::Ticked as i64, max_lv),
                |r| -> rusqlite::Result<ListRow> {
                    Ok(ListRow {
                        id: r.get(0)?,
                        server_id: r.get(1)?,
                        server_name: r.get(2)?,
                        name: r.get(3)?,
                        kind: r.get(4)?,
                        level: r.get(5)?,
                        unread: r.get(6)?,
                        active_low: r.get(7)?,
                        active_high: r.get(8)?,
                        active_count: r.get(9)?,
                        active_status: r.get(10)?,
                        first_seen: r.get(11)?,
                        pos: r.get(12)?,
                        description: r.get(13)?,
                        desc_fetched: r.get(14)?,
                        tick_blob: r.get(15)?,
                    })
                },
            )?;
            for row in rows {
                let row = row?;
                let ticked = match row.tick_blob {
                    Some(b) => deserialize_bitmap(&b)?.len(),
                    None => 0,
                };
                let posting =
                    posting_allowed(row.active_status.as_deref());
                out.push(GroupSummary {
                    id: row.id,
                    server_id: row.server_id,
                    server_name: row.server_name,
                    name: row.name,
                    kind: row.kind,
                    level: row.level,
                    subscribed: is_group_subscribed(row.level),
                    unread: row.unread,
                    ticked,
                    active_low: row.active_low,
                    active_high: row.active_high,
                    active_count: row.active_count,
                    active_status: row.active_status,
                    posting,
                    first_seen: row.first_seen,
                    pos: row.pos,
                    description: row.description,
                    desc_fetched: row.desc_fetched,
                });
            }
        } else {
            let mut stmt = self.conn.prepare(concat!(
                "SELECT g.id, g.server, s.name, g.name, g.kind, ",
                "g.level, g.unread, g.active_low, g.active_high, ",
                "g.active_count, g.active_status, g.first_seen, ",
                "g.pos, g.description, g.desc_fetched ",
                "FROM group_info g ",
                "JOIN server s ON s.id = g.server ",
                "WHERE g.level <= ?1 ",
                "ORDER BY g.level, g.pos, g.id"
            ))?;
            let rows = stmt.query_map([max_lv], |r| {
                let level: i64 = r.get(5)?;
                let active_status: Option<String> = r.get(10)?;
                let posting =
                    posting_allowed(active_status.as_deref());
                Ok(GroupSummary {
                    id: r.get(0)?,
                    server_id: r.get(1)?,
                    server_name: r.get(2)?,
                    name: r.get(3)?,
                    kind: r.get(4)?,
                    level,
                    subscribed: is_group_subscribed(level),
                    unread: r.get(6)?,
                    ticked: 0,
                    active_low: r.get(7)?,
                    active_high: r.get(8)?,
                    active_count: r.get(9)?,
                    active_status,
                    posting,
                    first_seen: r.get(11)?,
                    pos: r.get(12)?,
                    description: r.get(13)?,
                    desc_fetched: r.get(14)?,
                })
            })?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Query groups within `min_level..=max_level` with O(1) mark
    /// cardinalities (`read`, `ticked`, `dormant`) and topic linkage
    /// for IPC `group.list`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if levels are out of range or SQL
    /// fails.
    pub fn group_list_wire(
        &self,
        min_level: i64,
        max_level: i64,
    ) -> Result<Vec<GroupWireRow>, StoreError> {
        let min_lv = validate_group_level(min_level)?;
        let max_lv = validate_group_level(max_level)?;
        if min_lv > max_lv {
            return Ok(Vec::new());
        }
        struct RawWire {
            gid: i64,
            server_id: i64,
            server_name: String,
            level: i64,
            unread: i64,
            active_count: Option<i64>,
            name: String,
            active_status: Option<String>,
            kind: i64,
            topic: Option<i64>,
            pos: i64,
            description: Option<String>,
            desc_fetched: Option<i64>,
            read_blob: Option<Vec<u8>>,
            tick_blob: Option<Vec<u8>>,
            dorm_blob: Option<Vec<u8>>,
        }
        let mut stmt = self.conn.prepare(concat!(
            "SELECT g.id, g.server, s.name, g.level, g.unread, ",
            "g.active_count, g.name, g.active_status, g.kind, ",
            "(SELECT gt.topic FROM group_topic gt ",
            " WHERE gt.grp = g.id LIMIT 1), ",
            "g.pos, g.description, g.desc_fetched, ",
            "mr.bitmap, mt.bitmap, md.bitmap ",
            "FROM group_info g ",
            "JOIN server s ON s.id = g.server ",
            "LEFT JOIN mark mr ON mr.grp = g.id ",
            "  AND mr.kind = ?1 AND mr.epoch = g.epoch ",
            "LEFT JOIN mark mt ON mt.grp = g.id ",
            "  AND mt.kind = ?2 AND mt.epoch = g.epoch ",
            "LEFT JOIN mark md ON md.grp = g.id ",
            "  AND md.kind = ?3 AND md.epoch = g.epoch ",
            "WHERE g.level >= ?4 AND g.level <= ?5 ",
            "ORDER BY g.pos, g.id"
        ))?;
        let rows = stmt.query_map(
            (
                ArticleMark::Read as i64,
                ArticleMark::Ticked as i64,
                ArticleMark::Dormant as i64,
                min_lv,
                max_lv,
            ),
            |r| -> rusqlite::Result<RawWire> {
                Ok(RawWire {
                    gid: r.get(0)?,
                    server_id: r.get(1)?,
                    server_name: r.get(2)?,
                    level: r.get(3)?,
                    unread: r.get(4)?,
                    active_count: r.get(5)?,
                    name: r.get(6)?,
                    active_status: r.get(7)?,
                    kind: r.get(8)?,
                    topic: r.get(9)?,
                    pos: r.get(10)?,
                    description: r.get(11)?,
                    desc_fetched: r.get(12)?,
                    read_blob: r.get(13)?,
                    tick_blob: r.get(14)?,
                    dorm_blob: r.get(15)?,
                })
            },
        )?;
        let mut out = Vec::new();
        for row in rows {
            let row = row?;
            let read_cnt = match row.read_blob {
                Some(b) => deserialize_bitmap(&b)?.len(),
                None => 0,
            };
            let ticked = match row.tick_blob {
                Some(b) => deserialize_bitmap(&b)?.len(),
                None => 0,
            };
            let dormant = match row.dorm_blob {
                Some(b) => deserialize_bitmap(&b)?.len(),
                None => 0,
            };
            let unread_u64 = u64::try_from(row.unread).unwrap_or(0);
            let local_total = unread_u64.saturating_add(read_cnt);
            let total = if local_total > 0 {
                local_total
            } else {
                row.active_count
                    .and_then(|c| u64::try_from(c).ok())
                    .unwrap_or(0)
            };
            out.push(GroupWireRow {
                gid: row.gid,
                server_id: row.server_id,
                server_name: row.server_name,
                level: row.level,
                unread: row.unread,
                ticked,
                dormant,
                total,
                name: row.name,
                active_status: row.active_status,
                kind: row.kind,
                topic: row.topic,
                pos: row.pos,
                description: row.description,
                desc_fetched: row.desc_fetched,
            });
        }
        Ok(out)
    }

    /// Resolve target groups with owning server metadata for sync,
    /// backfill, or description refresh jobs.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on invalid level or SQL failure.
    pub fn group_sync_targets(
        &self,
        gids: Option<&[i64]>,
        level_max: Option<i64>,
    ) -> Result<Vec<GroupSyncTarget>, StoreError> {
        let max_lv = match level_max {
            Some(lv) => validate_group_level(lv)?,
            None => LEVEL_SUBSCRIBED_MAX,
        };
        let mut stmt = self.conn.prepare(concat!(
            "SELECT g.id, g.name, g.server, s.name, s.kind, ",
            "s.config, g.level, g.ov_low ",
            "FROM group_info g ",
            "JOIN server s ON s.id = g.server ",
            "ORDER BY g.level, g.pos, g.id"
        ))?;
        let rows = stmt.query_map([], |r| {
            let gid: i64 = r.get(0)?;
            let sid: i64 = r.get(2)?;
            Ok(GroupSyncTarget {
                group_id: GroupId::new(gid),
                group_name: r.get(1)?,
                server_id: ServerId::new(sid),
                server_name: r.get(3)?,
                server_kind: r.get(4)?,
                server_config: r.get(5)?,
                level: r.get(6)?,
                ov_low: r.get(7)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            let t = row?;
            let matched = match gids {
                Some(ids) => ids.contains(&t.group_id.get()),
                None => t.level <= max_lv,
            };
            if matched {
                out.push(t);
            }
        }
        Ok(out)
    }

    /// Query cached group descriptions filtered by optional server
    /// name and optional group specifier (exact name or numeric ID).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_descriptions(
        &self,
        server: Option<&str>,
        group: Option<&str>,
    ) -> Result<Vec<GroupDescription>, StoreError> {
        let mut out = Vec::new();
        let group_id_filter =
            group.and_then(|g| g.parse::<i64>().ok());
        let mut stmt = self.conn.prepare(concat!(
            "SELECT g.id, g.server, s.name, g.name, ",
            "g.description, g.desc_fetched ",
            "FROM group_info g ",
            "JOIN server s ON s.id = g.server ",
            "WHERE (?1 IS NULL OR s.name = ?1) ",
            "AND (?2 IS NULL OR g.name = ?2 OR g.id = ?3) ",
            "ORDER BY g.level, g.pos, g.id"
        ))?;
        let rows =
            stmt.query_map((server, group, group_id_filter), |r| {
                Ok(GroupDescription {
                    group_id: r.get(0)?,
                    server_id: r.get(1)?,
                    server_name: r.get(2)?,
                    name: r.get(3)?,
                    description: r.get(4)?,
                    desc_fetched: r.get(5)?,
                })
            })?;
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Resolve a topic specifier (numeric ID or exact name).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn resolve_topic(
        &self,
        spec: &str,
    ) -> Result<Option<i64>, StoreError> {
        if let Ok(id) = spec.parse::<i64>() {
            let found: Option<i64> = self
                .conn
                .query_row(
                    "SELECT id FROM topic WHERE id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            if found.is_some() {
                return Ok(found);
            }
        }
        let found: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM topic WHERE name = ?1",
                [spec],
                |r| r.get(0),
            )
            .optional()?;
        Ok(found)
    }

    /// List all topics ordered by `(parent NULLS FIRST, pos, id)`
    /// together with their ordered member group IDs.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn topic_list(&self) -> Result<Vec<TopicRecord>, StoreError> {
        let (topics, _) = self.topic_list_wire()?;
        Ok(topics)
    }

    /// List all topics and explicit `(topic_id, group_id, pos)`
    /// membership rows for wire serialization.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn topic_list_wire(
        &self,
    ) -> Result<TopicWireList, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT id, name, parent, pos, hidden FROM topic ",
            "ORDER BY parent IS NOT NULL, parent, pos, id"
        ))?;
        let mut topics: Vec<TopicRecord> = stmt
            .query_map([], |r| {
                Ok(TopicRecord {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    parent: r.get(2)?,
                    pos: r.get(3)?,
                    hidden: r.get::<_, i64>(4)? != 0,
                    group_ids: Vec::new(),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut gstmt = self.conn.prepare(concat!(
            "SELECT topic, grp, pos FROM group_topic ",
            "ORDER BY topic, pos, grp"
        ))?;
        let mut by_topic: std::collections::HashMap<i64, Vec<i64>> =
            std::collections::HashMap::new();
        let mut members = Vec::new();
        let grows = gstmt.query_map([], |r| {
            Ok(TopicMemberRecord {
                topic_id: r.get(0)?,
                group_id: r.get(1)?,
                pos: r.get(2)?,
            })
        })?;
        for row in grows {
            let entry = row?;
            by_topic
                .entry(entry.topic_id)
                .or_default()
                .push(entry.group_id);
            members.push(entry);
        }
        for topic in &mut topics {
            if let Some(gids) = by_topic.remove(&topic.id) {
                topic.group_ids = gids;
            }
        }
        Ok((topics, members))
    }

    /// Fetch up to `limit` Summary rows starting at `num > after_num`
    /// in `group_info`'s active epoch (hitting `(grp, epoch, artnum)`
    /// primary key prefix).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn summary_window(
        &self,
        group: GroupId,
        after_num: i64,
        limit: i64,
    ) -> Result<Vec<SummaryRow>, StoreError> {
        let epoch: i64 = self
            .conn
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT m.artnum, msg.id, msg.state, msg.date, ",
            "msg.lines, msg.author, msg.subject ",
            "FROM group_article m ",
            "JOIN article msg ON msg.id = m.aid ",
            "WHERE m.grp = ?1 AND m.epoch = ?2 AND m.artnum > ?3 ",
            "ORDER BY m.artnum ASC ",
            "LIMIT ?4"
        ))?;
        let rows = stmt
            .query_map((group.get(), epoch, after_num, limit), |r| {
                Ok(SummaryRow {
                    artnum: r.get(0)?,
                    aid: r.get(1)?,
                    state: r.get(2)?,
                    date: r.get(3)?,
                    lines: r.get(4)?,
                    author: r.get(5)?,
                    subject: r.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Exact `Message-ID` lookup via `(mid_h, mid)` contract.
    /// contract.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn lookup_by_mid(
        &self,
        raw_mid: &str,
    ) -> Result<Option<MessageLookup>, StoreError> {
        let norm = normalize_mid(raw_mid);
        self.lookup_by_hash_and_mid(mid_hash(norm), norm)
    }

    /// Lookup a message using an explicit `(mid_h, mid)` pair.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn lookup_by_hash_and_mid(
        &self,
        hash: i64,
        norm_mid: &str,
    ) -> Result<Option<MessageLookup>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, state, mid, subject FROM article ",
            "WHERE mid_h = ?1 AND mid = ?2"
        ))?;
        let row = stmt
            .query_row((hash, norm_mid), |r| {
                Ok(MessageLookup {
                    aid: r.get(0)?,
                    state: r.get(1)?,
                    mid: r.get(2)?,
                    subject: r.get(3)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Return `EXPLAIN QUERY PLAN` detail lines for `sql`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if preparing `sql` fails.
    pub fn explain_query_plan(
        &self,
        sql: &str,
    ) -> Result<Vec<String>, StoreError> {
        let query = format!("EXPLAIN QUERY PLAN {sql}");
        let mut stmt = self.conn.prepare(&query)?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(3))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Collect `dbstat` table/index sizes, row counts, active epochs,
    /// and `global_marks` cardinalities.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or metadata failure.
    pub fn db_stats(&self) -> Result<DbStats, StoreError> {
        let file_bytes = fs::metadata(&self.path)?.len();
        let messages: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM article",
            [],
            |r| r.get(0),
        )?;
        let group_articles: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM group_article",
            [],
            |r| r.get(0),
        )?;

        let mut objects = Vec::new();
        if let Ok(mut stmt) = self.conn.prepare(concat!(
            "SELECT name, SUM(pgsize) AS bytes, COUNT(*) AS pages ",
            "FROM dbstat GROUP BY name ORDER BY bytes DESC, name ASC"
        )) {
            let rows = stmt.query_map([], |r| {
                Ok(TableStat {
                    name: r.get(0)?,
                    bytes: r.get(1)?,
                    pages: r.get(2)?,
                })
            })?;
            for r in rows {
                objects.push(r?);
            }
        }

        let mut fstmt = self.conn.prepare(concat!(
            "SELECT id, name, epoch, unread ",
            "FROM group_info ORDER BY id",
        ))?;
        let groups = fstmt
            .query_map([], |r| {
                Ok(GroupEpochInfo {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    epoch: r.get(2)?,
                    unread: r.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let gm = match load_and_replay_global_marks(&self.conn)? {
            Some((loaded, _)) => loaded,
            None => rebuild_global_marks_from_truth(&self.conn)?,
        };
        let marks_seq = read_marks_seq(&self.conn)?;

        let denom = group_articles.max(messages).max(1) as f64;
        let bytes_per_row = (file_bytes as f64) / denom;

        Ok(DbStats {
            path: self.path.clone(),
            file_bytes,
            messages,
            group_articles,
            bytes_per_row,
            objects,
            groups,
            global_marks: GlobalMarkCounts {
                marks_seq,
                read_all: gm.bitmap(GlobalMarkKind::ReadAll).len(),
                ticked_any: gm
                    .bitmap(GlobalMarkKind::TickedAny)
                    .len(),
                dormant_any: gm
                    .bitmap(GlobalMarkKind::DormantAny)
                    .len(),
                persistent: gm
                    .bitmap(GlobalMarkKind::Persistent)
                    .len(),
            },
        })
    }

    /// Run `PRAGMA integrity_check`, check all 23 `STRICT` tables,
    /// check `group_info.unread`, and verify `global_marks`
    /// bit-for-bit against `mark` + `group_article` +
    /// `article.state == 3`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if querying SQLite fails.
    pub fn verify(&self) -> Result<VerifyReport, StoreError> {
        let mut errors = Vec::new();

        let integrity_check: String = self.conn.query_row(
            "PRAGMA integrity_check",
            [],
            |r| r.get(0),
        )?;
        if integrity_check != "ok" {
            errors.push(format!(
                "integrity_check failed: {integrity_check}"
            ));
        }

        let mut tstmt = self.conn.prepare(concat!(
            "SELECT name, strict FROM pragma_table_list ",
            "WHERE schema = 'main' AND type = 'table' ",
            "AND name NOT LIKE 'sqlite_%' ",
            "ORDER BY name"
        ))?;
        let tables: Vec<(String, i64)> = tstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;

        let strict_tables =
            tables.iter().filter(|(_, s)| *s == 1).count();
        let names: Vec<&str> =
            tables.iter().map(|(n, _)| n.as_str()).collect();
        let expected_tables = EXPECTED_TABLES.len();
        let all_strict = names == EXPECTED_TABLES
            && strict_tables == expected_tables;
        if !all_strict {
            errors.push(format!(
                "expected {} STRICT tables, got {} ({} STRICT)",
                expected_tables,
                tables.len(),
                strict_tables
            ));
        }

        let has_local_server: bool = self
            .conn
            .query_row(
                concat!(
                    "SELECT 1 FROM server ",
                    "WHERE name = ?1 AND kind = ?2"
                ),
                (BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND),
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !has_local_server {
            errors
                .push("missing built-in local server row".to_owned());
        }

        let mut fstmt = self
            .conn
            .prepare("SELECT id, epoch, unread FROM group_info")?;
        let groups: Vec<(i64, i64, i64)> = fstmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut unread_mismatches = 0usize;
        for (gid, epoch, cached) in groups {
            let (_, _, read_bm) = load_group_mark_bitmap(
                &self.conn,
                gid,
                ArticleMark::Read,
            )?;
            let truth = compute_group_unread(
                &self.conn, gid, epoch, &read_bm,
            )?;
            if truth != cached {
                unread_mismatches += 1;
                errors.push(format!(
                    "group {gid} unread {cached} != {truth}"
                ));
            }
        }

        let truth_gm = rebuild_global_marks_from_truth(&self.conn)?;
        let global_marks_exact =
            match load_and_replay_global_marks(&self.conn)? {
                Some((loaded, _)) => {
                    let eq = GlobalMarkKind::ALL.iter().all(|&k| {
                        loaded.bitmap(k) == truth_gm.bitmap(k)
                    });
                    if !eq {
                        errors.push(
                            "global_marks bitmap mismatch vs truth"
                                .to_owned(),
                        );
                    }
                    eq
                }
                None => {
                    errors.push(
                    "global_marks snapshot missing or seq mismatch"
                        .to_owned(),
                );
                    false
                }
            };

        Ok(VerifyReport {
            ok: errors.is_empty(),
            integrity_check,
            strict_tables,
            all_strict,
            unread_mismatches,
            global_marks_exact,
            errors,
        })
    }

    /// List all servers registered in `server` with total and
    /// subscribed group counts.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn server_list(&self) -> Result<Vec<ServerRow>, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT s.id, s.kind, s.name, s.config, s.caps, ",
            "s.state, s.active_fetched, s.ephemeral, COUNT(g.id), ",
            "COALESCE(SUM(CASE WHEN g.level <= ?1 ",
            "THEN 1 ELSE 0 END), 0) ",
            "FROM server s ",
            "LEFT JOIN group_info g ON g.server = s.id ",
            "GROUP BY s.id ",
            "ORDER BY s.id ASC"
        ))?;
        let rows = stmt.query_map([LEVEL_SUBSCRIBED_MAX], |r| {
            Ok(ServerRow {
                id: r.get(0)?,
                kind: r.get(1)?,
                name: r.get(2)?,
                config: r.get(3)?,
                caps: r.get(4)?,
                state: r.get(5)?,
                active_fetched: r.get(6)?,
                ephemeral: r.get::<_, i64>(7)? != 0,
                group_count: r.get(8)?,
                subscribed_count: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Look up one server row by numeric [`ServerId`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn server_by_id(
        &self,
        sid: ServerId,
    ) -> Result<Option<ServerRow>, StoreError> {
        self.conn
            .query_row(
                concat!(
                    "SELECT s.id, s.kind, s.name, s.config, s.caps, ",
                    "s.state, s.active_fetched, s.ephemeral, ",
                    "COUNT(g.id), ",
                    "COALESCE(SUM(CASE WHEN g.level <= ?1 ",
                    "THEN 1 ELSE 0 END), 0) ",
                    "FROM server s ",
                    "LEFT JOIN group_info g ON g.server = s.id ",
                    "WHERE s.id = ?2 ",
                    "GROUP BY s.id"
                ),
                (LEVEL_SUBSCRIBED_MAX, sid.get()),
                |r| {
                    Ok(ServerRow {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        name: r.get(2)?,
                        config: r.get(3)?,
                        caps: r.get(4)?,
                        state: r.get(5)?,
                        active_fetched: r.get(6)?,
                        ephemeral: r.get::<_, i64>(7)? != 0,
                        group_count: r.get(8)?,
                        subscribed_count: r.get(9)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Look up one server row by unique server name.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn server_by_name(
        &self,
        name: &str,
    ) -> Result<Option<ServerRow>, StoreError> {
        self.conn
            .query_row(
                concat!(
                    "SELECT s.id, s.kind, s.name, s.config, s.caps, ",
                    "s.state, s.active_fetched, s.ephemeral, ",
                    "COUNT(g.id), ",
                    "COALESCE(SUM(CASE WHEN g.level <= ?1 ",
                    "THEN 1 ELSE 0 END), 0) ",
                    "FROM server s ",
                    "LEFT JOIN group_info g ON g.server = s.id ",
                    "WHERE s.name = ?2 ",
                    "GROUP BY s.id"
                ),
                (LEVEL_SUBSCRIBED_MAX, name),
                |r| {
                    Ok(ServerRow {
                        id: r.get(0)?,
                        kind: r.get(1)?,
                        name: r.get(2)?,
                        config: r.get(3)?,
                        caps: r.get(4)?,
                        state: r.get(5)?,
                        active_fetched: r.get(6)?,
                        ephemeral: r.get::<_, i64>(7)? != 0,
                        group_count: r.get(8)?,
                        subscribed_count: r.get(9)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    /// Return subscribed (`level <= 5`) groups whose active status is
    /// `'x'` or which were absent from the owning server's latest
    /// `LIST ACTIVE` refresh (`active_seen < server.active_fetched`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn bogus_subscribed_groups(
        &self,
        server: Option<ServerId>,
    ) -> Result<Vec<(i64, String, String)>, StoreError> {
        let mut out = Vec::new();
        if let Some(sid) = server {
            let mut stmt = self.conn.prepare(concat!(
                "SELECT g.id, s.name, g.name ",
                "FROM group_info g ",
                "JOIN server s ON s.id = g.server ",
                "WHERE g.level <= ?1 AND s.id = ?2 ",
                "AND s.kind != 'local' ",
                "AND (TRIM(COALESCE(g.active_status, '')) = 'x' ",
                "OR (s.active_fetched IS NOT NULL ",
                "AND COALESCE(g.active_seen, 0) ",
                "< s.active_fetched)) ",
                "ORDER BY g.pos ASC, g.id ASC"
            ))?;
            let rows = stmt.query_map(
                (LEVEL_SUBSCRIBED_MAX, sid.get()),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            for row in rows {
                out.push(row?);
            }
        } else {
            let mut stmt = self.conn.prepare(concat!(
                "SELECT g.id, s.name, g.name ",
                "FROM group_info g ",
                "JOIN server s ON s.id = g.server ",
                "WHERE g.level <= ?1 ",
                "AND s.kind != 'local' ",
                "AND (TRIM(COALESCE(g.active_status, '')) = 'x' ",
                "OR (s.active_fetched IS NOT NULL ",
                "AND COALESCE(g.active_seen, 0) ",
                "< s.active_fetched)) ",
                "ORDER BY g.pos ASC, g.id ASC"
            ))?;
            let rows = stmt
                .query_map([LEVEL_SUBSCRIBED_MAX], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?;
            for row in rows {
                out.push(row?);
            }
        }
        Ok(out)
    }

    /// Browse groups belonging to `server` with optional case-
    /// insensitive substring or wildcard (`*`, `?`) filtering and
    /// deterministic `offset`/`limit` pagination.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_browse_page(
        &self,
        server: ServerId,
        pattern: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<BrowseGroupPage, StoreError> {
        let like_pat = pattern
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(build_sql_like_pattern);
        let lim_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        let off_i64 = i64::try_from(offset).unwrap_or(i64::MAX);

        let (total_i64, rows) = if let Some(ref pat) = like_pat {
            let tot: i64 = self.conn.query_row(
                concat!(
                    "SELECT COUNT(*) FROM group_info ",
                    "WHERE server = ?1 ",
                    "AND LOWER(name) LIKE ?2 ESCAPE '\\'"
                ),
                (server.get(), pat.as_str()),
                |r| r.get(0),
            )?;
            let mut stmt = self.conn.prepare(concat!(
                "SELECT id, name, level, active_low, active_high, ",
                "active_count, active_status, description ",
                "FROM group_info ",
                "WHERE server = ?1 ",
                "AND LOWER(name) LIKE ?2 ESCAPE '\\' ",
                "ORDER BY name ASC LIMIT ?3 OFFSET ?4"
            ))?;
            let mapped = stmt
                .query_map(
                    (server.get(), pat.as_str(), lim_i64, off_i64),
                    map_browse_row,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            (tot, mapped)
        } else {
            let tot: i64 = self.conn.query_row(
                "SELECT COUNT(*) FROM group_info WHERE server = ?1",
                [server.get()],
                |r| r.get(0),
            )?;
            let mut stmt = self.conn.prepare(concat!(
                "SELECT id, name, level, active_low, active_high, ",
                "active_count, active_status, description ",
                "FROM group_info ",
                "WHERE server = ?1 ",
                "ORDER BY name ASC LIMIT ?2 OFFSET ?3"
            ))?;
            let mapped = stmt
                .query_map(
                    (server.get(), lim_i64, off_i64),
                    map_browse_row,
                )?
                .collect::<Result<Vec<_>, _>>()?;
            (tot, mapped)
        };

        Ok(BrowseGroupPage {
            server_id: server.get(),
            total: usize::try_from(total_i64).unwrap_or(0),
            offset,
            limit,
            rows,
        })
    }

    /// Look up an server's `(ServerId, config_json)` by name.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn server_config(
        &self,
        name: &str,
    ) -> Result<Option<(ServerId, String)>, StoreError> {
        let row: Option<(i64, String)> = self
            .conn
            .query_row(
                "SELECT id, config FROM server WHERE name = ?1",
                [name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.map(|(id, cfg)| (ServerId::new(id), cfg)))
    }

    /// List configured NNTP servers as `(ServerId, name, config)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn nntp_servers(
        &self,
    ) -> Result<Vec<(ServerId, String, String)>, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT id, name, config FROM server ",
            "WHERE kind = 'nntp' ORDER BY id"
        ))?;
        let rows = stmt.query_map([], |r| {
            let id: i64 = r.get(0)?;
            let name: String = r.get(1)?;
            let config: String = r.get(2)?;
            Ok((ServerId::new(id), name, config))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Load sync watermarks and `OvSynced`/`ServerGone` bitmaps for
    /// `group_info`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `group_info` does not exist or query
    /// fails.
    pub fn group_sync_state(
        &self,
        group: GroupId,
    ) -> Result<GroupSyncState, StoreError> {
        type SyncRow = (
            i64,
            String,
            i64,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            i64,
        );
        let row: Option<SyncRow> = self
            .conn
            .query_row(
                concat!(
                    "SELECT server, name, epoch, active_low, ",
                    "active_high, active_count, ov_low, ov_high ",
                    "FROM group_info WHERE id = ?1"
                ),
                [group.get()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )
            .optional()?;
        let Some((
            server,
            name,
            epoch,
            active_low,
            active_high,
            active_count,
            ov_low,
            ov_high,
        )) = row
        else {
            return Err(StoreError::NotFound(format!(
                "group {}",
                group.get()
            )));
        };
        let (_, _, ov_synced) = load_sync_range_bitmap(
            &self.conn,
            group.get(),
            SyncRange::OvSynced,
        )?;
        let (_, _, server_gone) = load_sync_range_bitmap(
            &self.conn,
            group.get(),
            SyncRange::ServerGone,
        )?;
        Ok(GroupSyncState {
            id: group,
            server: ServerId::new(server),
            name,
            epoch,
            active_low,
            active_high,
            active_count,
            ov_low,
            ov_high,
            ov_synced,
            server_gone,
        })
    }

    /// Return sorted active-epoch article numbers in `group_info`
    /// whose `article` carries `xflags.forgotten` (`bit 2`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn forgotten_nums(
        &self,
        group: GroupId,
    ) -> Result<Vec<u32>, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT mb.artnum FROM group_article mb ",
            "JOIN group_info f ON f.id = mb.grp ",
            "AND f.epoch = mb.epoch ",
            "JOIN article m ON m.id = mb.aid ",
            "WHERE mb.grp = ?1 AND (m.xflags & ?2) <> 0 ",
            "ORDER BY mb.artnum"
        ))?;
        let rows = stmt
            .query_map((group.get(), XFLAG_FORGOTTEN), |r| {
                r.get::<_, i64>(0)
            })?;
        let mut out = Vec::new();
        for r in rows {
            if let Ok(n32) = u32::try_from(r?) {
                out.push(n32);
            }
        }
        Ok(out)
    }

    /// Return deduplicated `(num, aid)` targets in `group_info`'s
    /// active epoch whose `article.loc IS NULL` (already fetched,
    /// persistent, and crossposted duplicates are excluded).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `group_info` is missing or SQL
    /// fails.
    pub fn pending_body_targets(
        &self,
        group: GroupId,
        selector: &FetchSelector,
    ) -> Result<Vec<PendingBodyTarget>, StoreError> {
        let epoch: i64 = self
            .conn
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let mut seen_aids: HashSet<i64> = HashSet::new();
        let mut out = Vec::new();

        let sparse = ArticleState::Sparse.as_i64();
        match selector {
            FetchSelector::Recent(limit) => {
                let mut stmt = self.conn.prepare(concat!(
                    "SELECT mb.artnum, m.id FROM group_article mb ",
                    "JOIN article m ON m.id = mb.aid ",
                    "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
                    "AND m.loc IS NULL AND m.state > ?3 ",
                    "AND (m.xflags & ?4) = 0 ",
                    "ORDER BY mb.artnum DESC LIMIT ?5"
                ))?;
                let rows = stmt.query_map(
                    (
                        group.get(),
                        epoch,
                        sparse,
                        XFLAG_FORGOTTEN,
                        *limit as i64,
                    ),
                    |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                    },
                )?;
                for row in rows {
                    let (num, aid) = row?;
                    if let Ok(n32) = u32::try_from(num)
                        && seen_aids.insert(aid)
                    {
                        out.push(PendingBodyTarget {
                            artnum: n32,
                            aid: Aid::new(aid),
                        });
                    }
                }
                out.sort_unstable_by_key(|t| t.artnum);
            }
            FetchSelector::All => {
                let mut stmt = self.conn.prepare(concat!(
                    "SELECT mb.artnum, m.id FROM group_article mb ",
                    "JOIN article m ON m.id = mb.aid ",
                    "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
                    "AND m.loc IS NULL AND m.state > ?3 ",
                    "AND (m.xflags & ?4) = 0 ",
                    "ORDER BY mb.artnum ASC"
                ))?;
                let rows = stmt.query_map(
                    (group.get(), epoch, sparse, XFLAG_FORGOTTEN),
                    |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                    },
                )?;
                for row in rows {
                    let (num, aid) = row?;
                    if let Ok(n32) = u32::try_from(num)
                        && seen_aids.insert(aid)
                    {
                        out.push(PendingBodyTarget {
                            artnum: n32,
                            aid: Aid::new(aid),
                        });
                    }
                }
            }
            FetchSelector::Aids(aids) => {
                let mut stmt = self.conn.prepare_cached(concat!(
                    "SELECT mb.artnum, m.id FROM group_article mb ",
                    "JOIN article m ON m.id = mb.aid ",
                    "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
                    "AND mb.aid = ?3 AND m.loc IS NULL ",
                    "AND m.state > ?4 AND (m.xflags & ?5) = 0 ",
                    "LIMIT 1"
                ))?;
                for &aid in aids {
                    if !seen_aids.insert(aid.get()) {
                        continue;
                    }
                    if let Some((num, id)) = stmt
                        .query_row(
                            (
                                group.get(),
                                epoch,
                                aid.get(),
                                sparse,
                                XFLAG_FORGOTTEN,
                            ),
                            |r| {
                                Ok((
                                    r.get::<_, i64>(0)?,
                                    r.get::<_, i64>(1)?,
                                ))
                            },
                        )
                        .optional()?
                        && let Ok(n32) = u32::try_from(num)
                    {
                        out.push(PendingBodyTarget {
                            artnum: n32,
                            aid: Aid::new(id),
                        });
                    }
                }
                out.sort_unstable_by_key(|t| t.artnum);
            }
        }
        Ok(out)
    }

    /// Walk `article.parent` upward from `start_aid` (up to
    /// `max_depth` hops) and collect all sparse/forgotten ancestors.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn sparse_ancestor_chain(
        &self,
        start_aid: Aid,
        max_depth: usize,
    ) -> Result<Vec<SparseCandidate>, StoreError> {
        struct AncestorRow {
            aid: i64,
            state: i64,
            parent: Option<i64>,
            mid: String,
            xflags: i64,
            arrived: Option<i64>,
        }
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, state, parent, mid, xflags, arrived ",
            "FROM article WHERE id = ?1"
        ))?;
        let mut out = Vec::new();
        let mut visited: HashSet<i64> = HashSet::new();
        let mut cur = Some(start_aid.get());

        for _ in 0..=max_depth {
            let Some(id) = cur else {
                break;
            };
            if !visited.insert(id) {
                break;
            }
            let row = stmt
                .query_row([id], |r| {
                    Ok(AncestorRow {
                        aid: r.get(0)?,
                        state: r.get(1)?,
                        parent: r.get(2)?,
                        mid: r.get(3)?,
                        xflags: r.get(4)?,
                        arrived: r.get(5)?,
                    })
                })
                .optional()?;
            let Some(row) = row else {
                break;
            };
            if row.state == ArticleState::Sparse.as_i64()
                || (row.state == ArticleState::Overview.as_i64()
                    && (row.xflags & XFLAG_FORGOTTEN) != 0)
            {
                out.push(SparseCandidate {
                    aid: Aid::new(row.aid),
                    mid: row.mid,
                    xflags: row.xflags,
                    checked_at: row.arrived,
                });
            }
            cur = row.parent;
        }
        Ok(out)
    }

    /// Fetch compact metadata for `aid` needed by referral planning.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_article_info(
        &self,
        aid: Aid,
    ) -> Result<Option<ReferArticleInfo>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, mid, state, xflags, parent, root, ",
            "arrived, refs FROM article WHERE id = ?1"
        ))?;
        let row = stmt
            .query_row([aid.get()], |r| {
                Ok(ReferArticleInfo {
                    aid: r.get(0)?,
                    mid: r.get(1)?,
                    state: r.get(2)?,
                    xflags: r.get(3)?,
                    parent: r.get(4)?,
                    root: r.get(5)?,
                    arrived: r.get(6)?,
                    refs: r.get(7)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Fetch compact referral metadata by normalized `Message-ID`
    /// using the indexed `(mid_h, mid)` double-column lookup.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_article_by_mid(
        &self,
        norm_mid: &str,
    ) -> Result<Option<ReferArticleInfo>, StoreError> {
        let mh = mid_hash(norm_mid);
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, mid, state, xflags, parent, root, ",
            "arrived, refs FROM article ",
            "WHERE mid_h = ?1 AND mid = ?2"
        ))?;
        let row = stmt
            .query_row((mh, norm_mid), |r| {
                Ok(ReferArticleInfo {
                    aid: r.get(0)?,
                    mid: r.get(1)?,
                    state: r.get(2)?,
                    xflags: r.get(3)?,
                    parent: r.get(4)?,
                    root: r.get(5)?,
                    arrived: r.get(6)?,
                    refs: r.get(7)?,
                })
            })
            .optional()?;
        Ok(row)
    }

    /// Fetch referral metadata rows matching any hash in `hashes`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_articles_by_mid_hashes(
        &self,
        hashes: &[i64],
    ) -> Result<Vec<ReferArticleInfo>, StoreError> {
        if hashes.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, mid, state, xflags, parent, root, ",
            "arrived, refs FROM article WHERE mid_h = ?1"
        ))?;
        let mut out = Vec::new();
        for &h in hashes {
            let rows = stmt.query_map([h], |r| {
                Ok(ReferArticleInfo {
                    aid: r.get(0)?,
                    mid: r.get(1)?,
                    state: r.get(2)?,
                    xflags: r.get(3)?,
                    parent: r.get(4)?,
                    root: r.get(5)?,
                    arrived: r.get(6)?,
                    refs: r.get(7)?,
                })
            })?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Resolve the owning NNTP server for a referral request from
    /// `group_id`, `aid`, or optionally the first configured NNTP
    /// server.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_resolve_nntp_server(
        &self,
        group_id: Option<GroupId>,
        aid: Option<Aid>,
        allow_fallback_any: bool,
    ) -> Result<Option<ReferServerRow>, StoreError> {
        if let Some(gid) = group_id
            && let Some(row) = self
                .conn
                .query_row(
                    concat!(
                        "SELECT s.id, s.name, s.config, s.state ",
                        "FROM group_info g ",
                        "JOIN server s ON s.id = g.server ",
                        "WHERE g.id = ?1 AND s.kind = 'nntp'"
                    ),
                    [gid.get()],
                    |r| {
                        Ok(ReferServerRow {
                            sid: r.get(0)?,
                            name: r.get(1)?,
                            config: r.get(2)?,
                            db_state: r.get(3)?,
                        })
                    },
                )
                .optional()?
        {
            return Ok(Some(row));
        }
        if let Some(a) = aid
            && let Some(row) = self
                .conn
                .query_row(
                    concat!(
                        "SELECT s.id, s.name, s.config, s.state ",
                        "FROM group_article ga ",
                        "JOIN group_info g ON g.id = ga.grp ",
                        "JOIN server s ON s.id = g.server ",
                        "WHERE ga.aid = ?1 AND s.kind = 'nntp' ",
                        "ORDER BY ga.grp ASC LIMIT 1"
                    ),
                    [a.get()],
                    |r| {
                        Ok(ReferServerRow {
                            sid: r.get(0)?,
                            name: r.get(1)?,
                            config: r.get(2)?,
                            db_state: r.get(3)?,
                        })
                    },
                )
                .optional()?
        {
            return Ok(Some(row));
        }
        if allow_fallback_any {
            return Ok(self
                .conn
                .query_row(
                    concat!(
                        "SELECT id, name, config, state ",
                        "FROM server WHERE kind = 'nntp' ",
                        "ORDER BY id ASC LIMIT 1"
                    ),
                    [],
                    |r| {
                        Ok(ReferServerRow {
                            sid: r.get(0)?,
                            name: r.get(1)?,
                            config: r.get(2)?,
                            db_state: r.get(3)?,
                        })
                    },
                )
                .optional()?);
        }
        Ok(None)
    }

    /// Return `COALESCE(root, id)` for `aid`, or `None` if absent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_article_root(
        &self,
        aid: Aid,
    ) -> Result<Option<i64>, StoreError> {
        let row = self
            .conn
            .query_row(
                concat!(
                    "SELECT COALESCE(root, id) ",
                    "FROM article WHERE id = ?1"
                ),
                [aid.get()],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Ok(row)
    }

    /// Return all `Sparse` or `Forgotten` candidates in the thread
    /// rooted at `root_id`, ordered by `id ASC`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_thread_sparse_members(
        &self,
        root_id: i64,
    ) -> Result<Vec<SparseCandidate>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, mid, xflags, arrived FROM article ",
            "WHERE (root = ?1 OR id = ?1) ",
            "AND (state = ?2 OR (state = ?3 ",
            "AND (xflags & ?4) <> 0)) ",
            "ORDER BY id ASC"
        ))?;
        let rows = stmt.query_map(
            (
                root_id,
                ArticleState::Sparse.as_i64(),
                ArticleState::Overview.as_i64(),
                XFLAG_FORGOTTEN,
            ),
            |r| {
                Ok(SparseCandidate {
                    aid: Aid::new(r.get(0)?),
                    mid: r.get(1)?,
                    xflags: r.get(2)?,
                    checked_at: r.get(3)?,
                })
            },
        )?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Return readable (`state > 1` or non-forgotten `Overview`)
    /// article IDs belonging to thread `root_id`, scoped to either
    /// `group_id` (plus external referred articles) or all groups on
    /// `server_id` when `server_wide` is `true`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn refer_thread_readable_aids(
        &self,
        root_id: i64,
        group_id: Option<GroupId>,
        server_id: Option<i64>,
        server_wide: bool,
    ) -> Result<Vec<i64>, StoreError> {
        let mut out = Vec::new();
        if server_wide {
            if let Some(sid) = server_id {
                let mut stmt = self.conn.prepare_cached(concat!(
                    "SELECT a.id FROM article a ",
                    "WHERE (a.root = ?1 OR a.id = ?1) ",
                    "AND (a.state > 1 ",
                    "OR (a.state = 1 AND (a.xflags & ?2) = 0)) ",
                    "AND (NOT EXISTS (",
                    "SELECT 1 FROM group_article ga ",
                    "WHERE ga.aid = a.id) ",
                    "OR EXISTS (",
                    "SELECT 1 FROM group_article ga ",
                    "JOIN group_info g ON g.id = ga.grp ",
                    "AND g.epoch = ga.epoch ",
                    "WHERE ga.aid = a.id AND g.server = ?3)) ",
                    "ORDER BY COALESCE(a.date, 0) ASC, a.id ASC"
                ))?;
                let rows = stmt.query_map(
                    (root_id, XFLAG_FORGOTTEN, sid),
                    |r| r.get::<_, i64>(0),
                )?;
                for r in rows {
                    out.push(r?);
                }
            } else {
                let mut stmt = self.conn.prepare_cached(concat!(
                    "SELECT a.id FROM article a ",
                    "WHERE (a.root = ?1 OR a.id = ?1) ",
                    "AND (a.state > 1 ",
                    "OR (a.state = 1 AND (a.xflags & ?2) = 0)) ",
                    "ORDER BY COALESCE(a.date, 0) ASC, a.id ASC"
                ))?;
                let rows = stmt
                    .query_map((root_id, XFLAG_FORGOTTEN), |r| {
                        r.get::<_, i64>(0)
                    })?;
                for r in rows {
                    out.push(r?);
                }
            }
        } else if let Some(gid) = group_id {
            let mut stmt = self.conn.prepare_cached(concat!(
                "SELECT a.id FROM article a ",
                "WHERE (a.root = ?1 OR a.id = ?1) ",
                "AND (a.state > 1 ",
                "OR (a.state = 1 AND (a.xflags & ?2) = 0)) ",
                "AND (EXISTS (",
                "SELECT 1 FROM group_article ga ",
                "JOIN group_info g ON g.id = ga.grp ",
                "AND g.epoch = ga.epoch ",
                "WHERE ga.aid = a.id AND g.id = ?3) ",
                "OR NOT EXISTS (",
                "SELECT 1 FROM group_article ga ",
                "WHERE ga.aid = a.id)) ",
                "ORDER BY COALESCE(a.date, 0) ASC, a.id ASC"
            ))?;
            let rows = stmt.query_map(
                (root_id, XFLAG_FORGOTTEN, gid.get()),
                |r| r.get::<_, i64>(0),
            )?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self.conn.prepare_cached(concat!(
                "SELECT a.id FROM article a ",
                "WHERE (a.root = ?1 OR a.id = ?1) ",
                "AND (a.state > 1 ",
                "OR (a.state = 1 AND (a.xflags & ?2) = 0)) ",
                "ORDER BY COALESCE(a.date, 0) ASC, a.id ASC"
            ))?;
            let rows = stmt
                .query_map((root_id, XFLAG_FORGOTTEN), |r| {
                    r.get::<_, i64>(0)
                })?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// Fetch `(state, loc)` for a single message `aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query or invalid `PackLoc`.
    pub fn message_body_loc(
        &self,
        aid: Aid,
    ) -> Result<Option<(i64, Option<PackLoc>)>, StoreError> {
        let row: Option<(i64, Option<i64>)> = self
            .conn
            .query_row(
                "SELECT state, loc FROM article WHERE id = ?1",
                [aid.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            None => Ok(None),
            Some((state, None)) => Ok(Some((state, None))),
            Some((state, Some(raw))) => {
                let loc = PackLoc::from_raw(raw).map_err(|e| {
                    StoreError::InvalidInput(e.to_string())
                })?;
                Ok(Some((state, Some(loc))))
            }
        }
    }

    /// Fetch article metadata and thread depth for `article.get` /
    /// `nnusctl show`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query or invalid `PackLoc`.
    pub fn article_record(
        &self,
        aid: Aid,
    ) -> Result<Option<ArticleRecord>, StoreError> {
        struct MsgRow {
            state: i64,
            xflags: i64,
            mid: String,
            loc: Option<i64>,
            bytes: Option<i64>,
            mime_class: Option<i64>,
            parent: Option<i64>,
            root: Option<i64>,
            extra: Option<String>,
        }
        let row = self
            .conn
            .query_row(
                concat!(
                    "SELECT state, xflags, mid, loc, bytes, ",
                    "mime_class, parent, root, extra ",
                    "FROM article WHERE id = ?1"
                ),
                [aid.get()],
                |r| {
                    Ok(MsgRow {
                        state: r.get(0)?,
                        xflags: r.get(1)?,
                        mid: r.get(2)?,
                        loc: r.get(3)?,
                        bytes: r.get(4)?,
                        mime_class: r.get(5)?,
                        parent: r.get(6)?,
                        root: r.get(7)?,
                        extra: r.get(8)?,
                    })
                },
            )
            .optional()?;
        let Some(row) = row else {
            return Ok(None);
        };
        let loc = match row.loc {
            Some(raw) => {
                Some(PackLoc::from_raw(raw).map_err(|e| {
                    StoreError::InvalidInput(e.to_string())
                })?)
            }
            None => None,
        };
        let mut depth = 0u32;
        let mut cur = row.parent;
        let mut seen = HashSet::new();
        seen.insert(aid.get());
        let mut p_stmt = self.conn.prepare_cached(
            "SELECT parent FROM article WHERE id = ?1",
        )?;
        while let Some(pid) = cur {
            if !seen.insert(pid) || depth >= 65_536 {
                break;
            }
            depth += 1;
            cur = p_stmt
                .query_row([pid], |r| r.get::<_, Option<i64>>(0))
                .optional()?
                .flatten();
        }
        Ok(Some(ArticleRecord {
            aid,
            state: row.state,
            xflags: row.xflags,
            mid: row.mid,
            loc,
            bytes: row.bytes.and_then(|b| u64::try_from(b).ok()),
            mime_class: row
                .mime_class
                .and_then(|m| u32::try_from(m).ok()),
            parent: row.parent,
            root: row.root,
            depth,
            extra: row.extra,
        }))
    }

    /// Resolve the owning NNTP server `(name, config_json, state)`
    /// for an article via `group_article -> group_info -> server`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_nntp_server_status(
        &self,
        aid: Aid,
    ) -> Result<Option<(String, String, i64)>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT a.name, a.config, a.state ",
            "FROM group_article mb ",
            "JOIN group_info f ON f.id = mb.grp ",
            "JOIN server a ON a.id = f.server ",
            "WHERE mb.aid = ?1 AND a.kind = 'nntp' ",
            "ORDER BY mb.grp ASC LIMIT 1"
        ))?;
        let row = stmt
            .query_row([aid.get()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .optional()?;
        Ok(row)
    }

    /// Resolve the owning NNTP server `(name, config_json)` for an
    /// article via `group_article -> group_info -> server`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_nntp_server(
        &self,
        aid: Aid,
    ) -> Result<Option<(String, String)>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT a.name, a.config FROM group_article mb ",
            "JOIN group_info f ON f.id = mb.grp ",
            "JOIN server a ON a.id = f.server ",
            "WHERE mb.aid = ?1 AND a.kind = 'nntp' ",
            "ORDER BY mb.grp ASC LIMIT 1"
        ))?;
        let row = stmt
            .query_row([aid.get()], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .optional()?;
        Ok(row)
    }

    /// Resolve the configured NNTP endpoint (`"host:port"`) for an
    /// article via `group_article -> group -> server.config`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_nntp_endpoint(
        &self,
        aid: Aid,
    ) -> Result<Option<String>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT a.config FROM group_article mb ",
            "JOIN group_info f ON f.id = mb.grp ",
            "JOIN server a ON a.id = f.server ",
            "WHERE mb.aid = ?1 AND a.kind = 'nntp' ",
            "ORDER BY mb.grp ASC"
        ))?;
        let rows =
            stmt.query_map([aid.get()], |r| r.get::<_, String>(0))?;
        for row in rows {
            let cfg_str = row?;
            if let Ok(val) =
                serde_json::from_str::<serde_json::Value>(&cfg_str)
            {
                if let Some(ep) =
                    val.get("endpoint").and_then(|v| v.as_str())
                    && !ep.trim().is_empty()
                {
                    return Ok(Some(ep.to_owned()));
                }
                if let (Some(host), Some(port)) = (
                    val.get("host").and_then(|v| v.as_str()),
                    val.get("port").and_then(|v| v.as_u64()),
                ) && !host.trim().is_empty()
                {
                    if host.contains(':') {
                        return Ok(Some(format!("[{host}]:{port}")));
                    }
                    return Ok(Some(format!("{host}:{port}")));
                }
            }
        }
        Ok(None)
    }

    /// Return the cache pool root directory inferred from the most
    /// recent active/sealed cache pack (`pool = 1`), stripping its
    /// trailing `g<generation>` directory when present.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn cache_pack_dir_hint(
        &self,
    ) -> Result<Option<PathBuf>, StoreError> {
        let row: Option<(String, i64)> = self
            .conn
            .query_row(
                concat!(
                    "SELECT path, generation FROM pack ",
                    "WHERE pool = 1 AND state IN (0, 1) ",
                    "ORDER BY id DESC LIMIT 1"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.and_then(|(p, generation)| {
            let parent = Path::new(&p)
                .parent()
                .filter(|d| !d.as_os_str().is_empty())?;
            let gen_name = format!("g{generation}");
            if parent.file_name()
                == Some(std::ffi::OsStr::new(&gen_name))
                && let Some(root) = parent
                    .parent()
                    .filter(|d| !d.as_os_str().is_empty())
            {
                return Some(root.to_path_buf());
            }
            Some(parent.to_path_buf())
        }))
    }

    /// Resolve `.nnpk` file path and optional dictionary path for
    /// `pack_id` from the `pack` and `zdict` tables.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query error.
    pub fn pack_location(
        &self,
        pack_id: PackId,
    ) -> Result<Option<PackFileLocation>, StoreError> {
        let row: Option<(String, i64, String, String)> = self
            .conn
            .query_row(
                concat!(
                    "SELECT p.path, p.dict, z.scope, z.path ",
                    "FROM pack p JOIN zdict z ON z.id = p.dict ",
                    "WHERE p.id = ?1"
                ),
                [i64::from(pack_id.get())],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((path, dict_id_i64, scope, dpath)) = row else {
            return Ok(None);
        };
        let dict_id = u32::try_from(dict_id_i64).unwrap_or(0);
        let dict_path = if dict_id > 0 && !dpath.trim().is_empty() {
            Some(PathBuf::from(dpath))
        } else {
            None
        };
        Ok(Some(PackFileLocation {
            pack_id,
            path: PathBuf::from(path),
            dict_id,
            dict_scope: scope,
            dict_path,
        }))
    }

    /// Return the raw JSON `group_info.params` string for `group_id`,
    /// if set.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_params(
        &self,
        group_id: GroupId,
    ) -> Result<Option<String>, StoreError> {
        let val: Option<Option<String>> = self
            .conn
            .query_row(
                "SELECT params FROM group_info WHERE id = ?1",
                [group_id.get()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(val.flatten())
    }

    /// Return all `aid`s in `group_article` for `(group_id, epoch)`
    /// ordered by descending `artnum` that are not present in
    /// `exclude_aids` (used by `/ o` insert-old-articles).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_absent_aids_desc(
        &self,
        group_id: GroupId,
        epoch: i64,
        exclude_aids: &std::collections::HashSet<u32>,
    ) -> Result<Vec<u32>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT aid FROM group_article ",
            "WHERE grp = ?1 AND epoch = ?2 ",
            "ORDER BY artnum DESC"
        ))?;
        let rows = stmt.query_map((group_id.get(), epoch), |r| {
            r.get::<_, i64>(0)
        })?;
        let mut out = Vec::new();
        for row in rows {
            if let Ok(aid) = u32::try_from(row?)
                && !exclude_aids.contains(&aid)
            {
                out.push(aid);
            }
        }
        Ok(out)
    }

    /// Return `(primary_group_name, crossposted_map)` for
    /// `(group_id, epoch)`.
    ///
    /// Articles belonging solely to `group_id` are omitted from
    /// `crossposted_map` and default to `primary_group_name`.
    /// Cross-posted articles map to their sorted comma-separated
    /// active newsgroup names (including `primary_group_name`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `group_id` does not exist or any
    /// SQLite query fails.
    pub fn group_crosspost_names(
        &self,
        group_id: GroupId,
        epoch: i64,
    ) -> Result<
        (String, std::collections::HashMap<u32, String>),
        StoreError,
    > {
        let primary_name: String = self
            .conn
            .query_row(
                "SELECT name FROM group_info WHERE id = ?1",
                [group_id.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!(
                    "group {}",
                    group_id.get()
                ))
            })?;

        // Fast path: if no other group holds any articles, there
        // can be no cross-posts at all.
        let has_other: Option<i64> = self
            .conn
            .query_row(
                concat!(
                    "SELECT 1 FROM group_article ",
                    "WHERE grp <> ?1 LIMIT 1"
                ),
                [group_id.get()],
                |r| r.get(0),
            )
            .optional()?;
        if has_other.is_none() {
            return Ok((
                primary_name,
                std::collections::HashMap::new(),
            ));
        }

        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga2.aid, g2.name ",
            "FROM group_article ga1 ",
            "JOIN group_article ga2 ",
            "  ON ga2.aid = ga1.aid AND ga2.grp <> ga1.grp ",
            "JOIN group_info g2 ",
            "  ON g2.id = ga2.grp AND g2.epoch = ga2.epoch ",
            "WHERE ga1.grp = ?1 AND ga1.epoch = ?2"
        ))?;
        let mut by_aid: std::collections::HashMap<u32, Vec<String>> =
            std::collections::HashMap::new();
        let mut rows = stmt.query((group_id.get(), epoch))?;
        while let Some(r) = rows.next()? {
            let aid_i64: i64 = r.get(0)?;
            let Ok(aid) = u32::try_from(aid_i64) else {
                continue;
            };
            let name: String = r.get(1)?;
            by_aid.entry(aid).or_default().push(name);
        }

        let mut out =
            std::collections::HashMap::with_capacity(by_aid.len());
        for (aid, mut names) in by_aid {
            names.push(primary_name.clone());
            names.sort_unstable();
            names.dedup();
            out.insert(aid, names.join(","));
        }
        Ok((primary_name, out))
    }

    /// Return pack metadata rows filtered by optional `pool` and
    /// `state`, ordered by ascending `id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn list_packs(
        &self,
        pool: Option<i64>,
        state: Option<i64>,
    ) -> Result<Vec<PackRow>, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT p.id, p.pool, p.generation, p.path, p.dict, ",
            "z.scope, z.path, p.level, p.state, p.frames, p.bytes, ",
            "p.live_frames, p.live_bytes, p.created, p.sealed ",
            "FROM pack p JOIN zdict z ON z.id = p.dict ",
            "WHERE (?1 IS NULL OR p.pool = ?1) ",
            "  AND (?2 IS NULL OR p.state = ?2) ",
            "ORDER BY p.id ASC"
        ))?;
        let mut rows = stmt.query((pool, state))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let id_raw: i64 = r.get(0)?;
            let Ok(id_u32) = u32::try_from(id_raw) else {
                continue;
            };
            let Ok(pack_id) = PackId::new(id_u32) else {
                continue;
            };
            let dict_id =
                u32::try_from(r.get::<_, i64>(4)?).unwrap_or(0);
            let dpath: String = r.get(6)?;
            let dict_path = if dict_id > 0 && !dpath.trim().is_empty()
            {
                Some(PathBuf::from(dpath))
            } else {
                None
            };
            out.push(PackRow {
                id: pack_id,
                pool: r.get(1)?,
                generation: r.get(2)?,
                path: PathBuf::from(r.get::<_, String>(3)?),
                dict_id,
                dict_scope: r.get(5)?,
                dict_path,
                level: r.get(7)?,
                state: r.get(8)?,
                frames: r.get(9)?,
                bytes: r.get(10)?,
                live_frames: r.get(11)?,
                live_bytes: r.get(12)?,
                created: r.get(13)?,
                sealed: r.get(14)?,
            });
        }
        Ok(out)
    }

    /// Return the newest open pack (`state = 0`) matching `pool`,
    /// optional `generation`, and `dict_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn latest_open_pack(
        &self,
        pool: i64,
        generation: Option<i64>,
        dict_id: u32,
    ) -> Result<Option<PackRow>, StoreError> {
        let mut packs = self.list_packs(Some(pool), Some(0))?;
        packs.retain(|p| {
            p.dict_id == dict_id
                && generation.is_none_or(|g| p.generation == g)
        });
        Ok(packs.pop())
    }

    /// Return all live `(aid, loc)` rows referencing `pack_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn pack_live_articles(
        &self,
        pack_id: PackId,
    ) -> Result<Vec<(Aid, PackLoc)>, StoreError> {
        let lo = i64::from(pack_id.get()) << 32;
        let hi = (i64::from(pack_id.get()) + 1) << 32;
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, loc FROM article ",
            "WHERE loc IS NOT NULL AND loc >= ?1 AND loc < ?2 ",
            "ORDER BY loc ASC"
        ))?;
        let mut rows = stmt.query((lo, hi))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let aid = Aid::new(r.get(0)?);
            let raw_loc: i64 = r.get(1)?;
            if let Ok(loc) = PackLoc::from_raw(raw_loc) {
                out.push((aid, loc));
            }
        }
        Ok(out)
    }

    /// Look up residency states and `.nnpk` locations for `aids` in
    /// input order (omitting unknown IDs).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn article_locs(
        &self,
        aids: &[Aid],
    ) -> Result<Vec<ArticleLocRow>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, state, xflags, loc, bytes, mid ",
            "FROM article WHERE id = ?1"
        ))?;
        let mut out = Vec::with_capacity(aids.len());
        for &aid in aids {
            let row = stmt
                .query_row([aid.get()], |r| {
                    let loc_raw: Option<i64> = r.get(3)?;
                    Ok(ArticleLocRow {
                        aid: Aid::new(r.get(0)?),
                        state: r.get(1)?,
                        xflags: r.get(2)?,
                        loc: loc_raw
                            .and_then(|v| PackLoc::from_raw(v).ok()),
                        bytes: r.get(4)?,
                        mid: r.get(5)?,
                    })
                })
                .optional()?;
            if let Some(item) = row {
                out.push(item);
            }
        }
        Ok(out)
    }

    /// Return the set of `group_info.id` values holding at least one
    /// active-epoch persistent article (`article.state = 3`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn persistent_group_ids(
        &self,
    ) -> Result<HashSet<i64>, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT DISTINCT ga.grp ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE a.state = ?1"
        ))?;
        let mut rows =
            stmt.query([ArticleState::Persistent.as_i64()])?;
        let mut out = HashSet::new();
        while let Some(r) = rows.next()? {
            out.insert(r.get(0)?);
        }
        Ok(out)
    }

    /// Return all active-epoch persistent article IDs (`state = 3`)
    /// belonging to `group_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_persistent_aids(
        &self,
        group_id: GroupId,
    ) -> Result<Vec<u32>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.aid FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND a.state = ?2 ",
            "ORDER BY ga.artnum ASC"
        ))?;
        let mut rows = stmt.query((
            group_id.get(),
            ArticleState::Persistent.as_i64(),
        ))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let aid_i64: i64 = r.get(0)?;
            if let Ok(aid) = u32::try_from(aid_i64) {
                out.push(aid);
            }
        }
        Ok(out)
    }

    /// Return active-epoch downloadable article IDs (`@`) belonging
    /// to `group_id` whose body is not yet locally fetched.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_downloadable_aids(
        &self,
        group_id: GroupId,
    ) -> Result<Vec<Aid>, StoreError> {
        let (_, _, dl_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Downloadable,
        )?;
        if dl_bm.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.artnum, ga.aid, a.state, a.xflags ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND a.state = 1 ",
            "  AND (a.xflags & ?2) = 0 ",
            "ORDER BY ga.artnum ASC"
        ))?;
        let mut rows =
            stmt.query((group_id.get(), XFLAG_FORGOTTEN))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let artnum_i64: i64 = r.get(0)?;
            if let Ok(artnum) = u32::try_from(artnum_i64)
                && dl_bm.contains(artnum)
            {
                out.push(Aid::new(r.get(1)?));
            }
        }
        Ok(out)
    }

    /// Return unfetched active-epoch candidates for Agent policy
    /// evaluation in `group_id`, ordered newest first.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_agent_fetch_candidates(
        &self,
        group_id: GroupId,
    ) -> Result<Vec<AgentFetchCandidate>, StoreError> {
        let (_, _, read_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Read,
        )?;
        let (_, _, dl_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Downloadable,
        )?;
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.artnum, ga.aid, a.bytes, a.lines ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND a.state = 1 ",
            "  AND (a.xflags & ?2) = 0 ",
            "ORDER BY ga.artnum DESC"
        ))?;
        let mut rows =
            stmt.query((group_id.get(), XFLAG_FORGOTTEN))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let artnum_i64: i64 = r.get(0)?;
            let Ok(artnum) = u32::try_from(artnum_i64) else {
                continue;
            };
            let bytes = r
                .get::<_, Option<i64>>(2)?
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0);
            let lines = r
                .get::<_, Option<i64>>(3)?
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            out.push(AgentFetchCandidate {
                aid: Aid::new(r.get(1)?),
                artnum,
                bytes,
                lines,
                is_unread: !read_bm.contains(artnum),
                is_downloadable: dl_bm.contains(artnum),
            });
        }
        Ok(out)
    }

    /// Return all active-epoch expiry candidates for `group_id`
    /// along with read, expirable, and protection flags.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_expiry_candidates(
        &self,
        group_id: GroupId,
    ) -> Result<Vec<ExpiryCandidateRow>, StoreError> {
        let (_, _, read_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Read,
        )?;
        let (_, _, tick_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Ticked,
        )?;
        let (_, _, dorm_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Dormant,
        )?;
        let (_, _, exp_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Expirable,
        )?;
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.artnum, a.id, a.state, a.xflags, ",
            "a.date, a.arrived, a.loc ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND a.state IN (1, 2, 3) ",
            "ORDER BY ga.artnum ASC"
        ))?;
        let mut rows = stmt.query([group_id.get()])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let artnum_i64: i64 = r.get(0)?;
            let Ok(artnum) = u32::try_from(artnum_i64) else {
                continue;
            };
            let state: i64 = r.get(2)?;
            let loc = r
                .get::<_, Option<i64>>(6)?
                .and_then(|v| PackLoc::from_raw(v).ok());
            let is_protected = state
                == ArticleState::Persistent.as_i64()
                || tick_bm.contains(artnum)
                || dorm_bm.contains(artnum);
            out.push(ExpiryCandidateRow {
                aid: Aid::new(r.get(1)?),
                artnum,
                state,
                xflags: r.get(3)?,
                date: r.get(4)?,
                arrived: r.get(5)?,
                loc,
                is_read: read_bm.contains(artnum),
                is_expirable: exp_bm.contains(artnum),
                is_protected,
            });
        }
        Ok(out)
    }

    /// Return `(server_id, server_name, group_id, group_name)` for
    /// the first active group containing `aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn article_primary_group(
        &self,
        aid: Aid,
    ) -> Result<Option<PrimaryGroupInfo>, StoreError> {
        let row: Option<(i64, String, i64, String)> = self
            .conn
            .query_row(
                concat!(
                    "SELECT s.id, s.name, g.id, g.name ",
                    "FROM group_article ga ",
                    "JOIN group_info g ",
                    "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
                    "JOIN server s ON s.id = g.server ",
                    "WHERE ga.aid = ?1 ",
                    "ORDER BY g.id ASC LIMIT 1"
                ),
                [aid.get()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        Ok(row.map(|(sid, sname, gid, gname)| {
            (ServerId::new(sid), sname, GroupId::new(gid), gname)
        }))
    }

    /// Return all pending `index_queue` rows `(seq, aid, op)` ordered
    /// by ascending `seq`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn index_queue_entries(
        &self,
    ) -> Result<Vec<(i64, Aid, i64)>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT seq, aid, op FROM index_queue ORDER BY seq ASC",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push((r.get(0)?, Aid::new(r.get(1)?), r.get(2)?));
        }
        Ok(out)
    }

    /// Return up to `limit` pending `index_queue` rows with
    /// `seq > after_seq` ordered by ascending `seq`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn index_queue_after(
        &self,
        after_seq: i64,
        limit: usize,
    ) -> Result<Vec<IndexQueueEntry>, StoreError> {
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT seq, aid, op FROM index_queue ",
            "WHERE seq > ?1 ORDER BY seq ASC LIMIT ?2"
        ))?;
        let mut rows = stmt.query((after_seq, lim))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(IndexQueueEntry {
                seq: r.get(0)?,
                aid: Aid::new(r.get(1)?),
                op: r.get(2)?,
            });
        }
        Ok(out)
    }

    /// Return pending count and `(min_seq, max_seq)` bounds of
    /// `index_queue`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn index_queue_stats(
        &self,
    ) -> Result<IndexQueueStats, StoreError> {
        let (cnt, min_seq, max_seq): (i64, Option<i64>, Option<i64>) =
            self.conn.query_row(
                concat!(
                    "SELECT COUNT(*), MIN(seq), MAX(seq) ",
                    "FROM index_queue"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        Ok(IndexQueueStats {
            pending: u64::try_from(cnt).unwrap_or(0),
            min_seq,
            max_seq,
        })
    }

    /// Load indexable metadata and active-epoch `(group, server)`
    /// memberships for explicit `aids`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn index_articles_by_aids(
        &self,
        aids: &[Aid],
    ) -> Result<Vec<IndexArticleRow>, StoreError> {
        if aids.is_empty() {
            return Ok(Vec::new());
        }
        let mut art_stmt = self.conn.prepare_cached(concat!(
            "SELECT id, state, xflags, date, subject, author, ",
            "extra, mid, loc, bytes, mime_class ",
            "FROM article WHERE id = ?1"
        ))?;
        let mut mem_stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.grp, g.server FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "WHERE ga.aid = ?1 ORDER BY ga.grp ASC"
        ))?;
        let mut out = Vec::with_capacity(aids.len());
        for &aid in aids {
            let row = art_stmt
                .query_row([aid.get()], map_index_article_row)
                .optional()?;
            let Some(mut item) = row else {
                continue;
            };
            let mut mrows = mem_stmt.query([aid.get()])?;
            while let Some(mr) = mrows.next()? {
                let gid: i64 = mr.get(0)?;
                let sid: i64 = mr.get(1)?;
                if !item.groups.contains(&gid) {
                    item.groups.push(gid);
                }
                if !item.servers.contains(&sid) {
                    item.servers.push(sid);
                }
            }
            out.push(item);
        }
        Ok(out)
    }

    /// Stream up to `limit` non-sparse, non-forgotten articles with
    /// `id > after_aid` together with their active-epoch `(group,
    /// server)` memberships for full search index rebuilds.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn index_articles_batch(
        &self,
        after_aid: i64,
        limit: usize,
    ) -> Result<Vec<IndexArticleRow>, StoreError> {
        let lim = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut art_stmt = self.conn.prepare_cached(concat!(
            "SELECT id, state, xflags, date, subject, author, ",
            "extra, mid, loc, bytes, mime_class ",
            "FROM article ",
            "WHERE id > ?1 AND state > 0 AND (xflags & ?2) = 0 ",
            "ORDER BY id ASC LIMIT ?3"
        ))?;
        let mut rows =
            art_stmt.query((after_aid, XFLAG_FORGOTTEN, lim))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(map_index_article_row(r)?);
        }
        if out.is_empty() {
            return Ok(out);
        }

        let lo = out[0].aid.get();
        let hi = out[out.len() - 1].aid.get();
        let mut idx_by_aid: HashMap<i64, usize> =
            HashMap::with_capacity(out.len());
        for (idx, item) in out.iter().enumerate() {
            idx_by_aid.insert(item.aid.get(), idx);
        }
        let mut mem_stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.aid, ga.grp, g.server ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "WHERE ga.aid >= ?1 AND ga.aid <= ?2 ",
            "ORDER BY ga.aid ASC, ga.grp ASC"
        ))?;
        let mut mrows = mem_stmt.query((lo, hi))?;
        while let Some(mr) = mrows.next()? {
            let aid_i64: i64 = mr.get(0)?;
            if let Some(&pos) = idx_by_aid.get(&aid_i64) {
                let gid: i64 = mr.get(1)?;
                let sid: i64 = mr.get(2)?;
                let item = &mut out[pos];
                if !item.groups.contains(&gid) {
                    item.groups.push(gid);
                }
                if !item.servers.contains(&sid) {
                    item.servers.push(sid);
                }
            }
        }
        Ok(out)
    }

    /// Load and replay current `global_marks` bitmaps from SQLite
    /// (rebuilding from truth if the snapshot is absent).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query or bitmap decode error.
    pub fn load_global_marks(
        &self,
    ) -> Result<GlobalMarks, StoreError> {
        match load_and_replay_global_marks(&self.conn)? {
            Some((gm, _)) => Ok(gm),
            None => rebuild_global_marks_from_truth(&self.conn),
        }
    }

    /// Load active-epoch `(epoch, bitmap)` for `(group_id, kind)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query or bitmap decode error.
    pub fn group_mark_bitmap(
        &self,
        group_id: GroupId,
        kind: ArticleMark,
    ) -> Result<(i64, RoaringBitmap), StoreError> {
        let (epoch, _, bm) =
            load_group_mark_bitmap(&self.conn, group_id.get(), kind)?;
        Ok((epoch, bm))
    }

    /// Evaluate a group-scoped `ArticleMark` predicate over active
    /// `group_article` rows strictly within `group_ids`.
    ///
    /// Semantics:
    /// - `ArticleMark::Read` with `negated == true` (`is:unread`):
    ///   `aid` has at least one active row in `group_ids` not in
    ///   `mark(grp, Read)`.
    /// - `ArticleMark::Read` with `negated == false` (`is:read`):
    ///   `aid` has at least one active row in `group_ids` and ALL
    ///   active rows in `group_ids` are in `mark(grp, Read)`.
    /// - `ArticleMark::Seen` with `negated == true` (`is:unseen`):
    ///   `aid` has at least one active row in `group_ids` not in
    ///   `mark(grp, Seen)`.
    /// - All other marks: `negated == false` matches if ANY active
    ///   row in `group_ids` carries `mark`; `negated == true` matches
    ///   if at least one active row exists in `group_ids` and NONE
    ///   carries `mark`.
    ///
    /// Chooses candidate-driven lookup when `candidate_aids` is
    /// small (`<= 20_000`) and group scan otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn scoped_mark_aids(
        &self,
        group_ids: &[GroupId],
        mark: ArticleMark,
        negated: bool,
        candidate_aids: Option<&RoaringBitmap>,
    ) -> Result<RoaringBitmap, StoreError> {
        if group_ids.is_empty() {
            return Ok(RoaringBitmap::new());
        }
        let mut bms: HashMap<i64, (i64, RoaringBitmap)> =
            HashMap::with_capacity(group_ids.len());
        for &gid in group_ids {
            let (epoch, _, bm) =
                load_group_mark_bitmap(&self.conn, gid.get(), mark)?;
            bms.insert(gid.get(), (epoch, bm));
        }

        let exists_unmarked_semantics = negated
            && matches!(mark, ArticleMark::Read | ArticleMark::Seen);
        let all_marked_semantics =
            !negated && matches!(mark, ArticleMark::Read);

        if let Some(cands) = candidate_aids
            && cands.len() <= 20_000
        {
            let mut stmt = self.conn.prepare_cached(concat!(
                "SELECT ga.grp, ga.artnum FROM group_article ga ",
                "JOIN group_info g ",
                "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
                "WHERE ga.aid = ?1"
            ))?;
            let mut out = RoaringBitmap::new();
            for aid in cands.iter() {
                let mut rows = stmt.query([i64::from(aid)])?;
                let mut has_in_scope = false;
                let mut any_marked = false;
                let mut any_unmarked = false;
                while let Some(r) = rows.next()? {
                    let grp: i64 = r.get(0)?;
                    let Some((_, bm)) = bms.get(&grp) else {
                        continue;
                    };
                    let Ok(artnum) =
                        u32::try_from(r.get::<_, i64>(1)?)
                    else {
                        continue;
                    };
                    has_in_scope = true;
                    if bm.contains(artnum) {
                        any_marked = true;
                    } else {
                        any_unmarked = true;
                    }
                }
                if !has_in_scope {
                    continue;
                }
                let matched = if exists_unmarked_semantics {
                    any_unmarked
                } else if all_marked_semantics {
                    !any_unmarked
                } else if negated {
                    !any_marked
                } else {
                    any_marked
                };
                if matched {
                    out.insert(aid);
                }
            }
            return Ok(out);
        }

        let mut seen_in_scope = RoaringBitmap::new();
        let mut any_marked = RoaringBitmap::new();
        let mut any_unmarked = RoaringBitmap::new();
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT artnum, aid FROM group_article ",
            "WHERE grp = ?1 AND epoch = ?2"
        ))?;
        for (&gid, (epoch, bm)) in &bms {
            let mut rows = stmt.query((gid, *epoch))?;
            while let Some(r) = rows.next()? {
                let Ok(artnum) = u32::try_from(r.get::<_, i64>(0)?)
                else {
                    continue;
                };
                let Ok(aid) = u32::try_from(r.get::<_, i64>(1)?)
                else {
                    continue;
                };
                if let Some(cands) = candidate_aids
                    && !cands.contains(aid)
                {
                    continue;
                }
                seen_in_scope.insert(aid);
                if bm.contains(artnum) {
                    any_marked.insert(aid);
                } else {
                    any_unmarked.insert(aid);
                }
            }
        }
        if exists_unmarked_semantics {
            Ok(any_unmarked)
        } else if all_marked_semantics {
            Ok(seen_in_scope - any_unmarked)
        } else if negated {
            Ok(seen_in_scope - any_marked)
        } else {
            Ok(any_marked)
        }
    }

    /// Return all non-search `group_info.id` values belonging to
    /// `server_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_ids_for_server(
        &self,
        server_id: ServerId,
    ) -> Result<Vec<GroupId>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id FROM group_info ",
            "WHERE server = ?1 AND kind <> ?2 ",
            "ORDER BY id ASC"
        ))?;
        let mut rows = stmt
            .query((server_id.get(), GroupKind::Search.as_i64()))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(GroupId::new(r.get(0)?));
        }
        Ok(out)
    }

    /// Resolve a `group:` search pattern (exact name first, then
    /// case-insensitive substring or wildcard `*`/`?` match) to
    /// matching non-search `GroupId`s.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_ids_matching_pattern(
        &self,
        pattern: &str,
    ) -> Result<Vec<GroupId>, StoreError> {
        let trimmed = pattern.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let search_kind = GroupKind::Search.as_i64();
        if !trimmed.contains('*') && !trimmed.contains('?') {
            let mut exact_stmt =
                self.conn.prepare_cached(concat!(
                    "SELECT id FROM group_info ",
                    "WHERE lower(name) = lower(?1) AND kind <> ?2 ",
                    "ORDER BY id ASC"
                ))?;
            let mut rows =
                exact_stmt.query((trimmed, search_kind))?;
            let mut exact = Vec::new();
            while let Some(r) = rows.next()? {
                exact.push(GroupId::new(r.get(0)?));
            }
            if !exact.is_empty() {
                return Ok(exact);
            }
        }
        let like = build_sql_like_pattern(trimmed);
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id FROM group_info ",
            "WHERE lower(name) LIKE ?1 ESCAPE '\\' ",
            "AND kind <> ?2 ORDER BY id ASC"
        ))?;
        let mut rows = stmt.query((like, search_kind))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(GroupId::new(r.get(0)?));
        }
        Ok(out)
    }

    /// Look up `article.id`s matching a `mid:` query value (exact
    /// indexed `(mid_h, mid)` lookup when no wildcards are present,
    /// or `LIKE` match for `*`/`?` wildcards).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn lookup_aids_by_mid_pattern(
        &self,
        raw_pattern: &str,
    ) -> Result<Vec<Aid>, StoreError> {
        let norm = normalize_mid(raw_pattern);
        if norm.is_empty() {
            return Ok(Vec::new());
        }
        if !norm.contains('*') && !norm.contains('?') {
            return Ok(self
                .lookup_by_mid(norm)?
                .map(|m| vec![Aid::new(m.aid)])
                .unwrap_or_default());
        }
        let like = build_sql_like_pattern(norm);
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id FROM article ",
            "WHERE lower(mid) LIKE ?1 ESCAPE '\\' ",
            "AND state > 0 AND (xflags & ?2) = 0 ",
            "ORDER BY id ASC LIMIT 10000"
        ))?;
        let mut rows = stmt.query((like, XFLAG_FORGOTTEN))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            out.push(Aid::new(r.get(0)?));
        }
        Ok(out)
    }

    /// Return active-epoch origin memberships for each `aid` in
    /// `aids`, optionally restricted to `scope_groups`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn article_active_memberships(
        &self,
        aids: &[Aid],
        scope_groups: Option<&[GroupId]>,
    ) -> Result<HashMap<u32, Vec<ArticleOrigin>>, StoreError> {
        let mut out: HashMap<u32, Vec<ArticleOrigin>> =
            HashMap::with_capacity(aids.len());
        if aids.is_empty() {
            return Ok(out);
        }
        let scope_set: Option<HashSet<i64>> = scope_groups
            .map(|gs| gs.iter().map(|g| g.get()).collect());
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.grp, g.name, g.server, ga.artnum ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "WHERE ga.aid = ?1 ORDER BY ga.grp ASC"
        ))?;
        for &aid in aids {
            let Ok(aid_u32) = u32::try_from(aid.get()) else {
                continue;
            };
            let mut rows = stmt.query([aid.get()])?;
            let mut list = Vec::new();
            while let Some(r) = rows.next()? {
                let gid: i64 = r.get(0)?;
                if let Some(ref allow) = scope_set
                    && !allow.contains(&gid)
                {
                    continue;
                }
                let Ok(artnum) = u32::try_from(r.get::<_, i64>(3)?)
                else {
                    continue;
                };
                list.push(ArticleOrigin {
                    group_id: GroupId::new(gid),
                    group_name: r.get(1)?,
                    server_id: ServerId::new(r.get(2)?),
                    artnum,
                });
            }
            if !list.is_empty() {
                out.insert(aid_u32, list);
            }
        }
        Ok(out)
    }

    /// SQLite `LIKE` header fallback used while the full-text index
    /// is rebuilding.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn like_search_fallback(
        &self,
        terms: &[String],
        scope_groups: Option<&[GroupId]>,
        limit: usize,
    ) -> Result<Vec<u32>, StoreError> {
        let cap = limit.max(1);
        let likes: Vec<String> = terms
            .iter()
            .filter(|t| !t.trim().is_empty())
            .map(|t| build_sql_like_pattern(t.trim()))
            .collect();
        let scope_set: Option<HashSet<i64>> = scope_groups
            .map(|gs| gs.iter().map(|g| g.get()).collect());
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT a.id, a.subject, a.author ",
            "FROM article a ",
            "WHERE a.state > 0 AND (a.xflags & ?1) = 0 ",
            "ORDER BY COALESCE(a.date, 0) DESC, a.id DESC"
        ))?;
        let mut mem_stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.grp FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "WHERE ga.aid = ?1"
        ))?;
        let mut rows = stmt.query([XFLAG_FORGOTTEN])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            if out.len() >= cap {
                break;
            }
            let aid_i64: i64 = r.get(0)?;
            let Ok(aid) = u32::try_from(aid_i64) else {
                continue;
            };
            let subj = r
                .get::<_, Option<String>>(1)?
                .unwrap_or_default()
                .to_lowercase();
            let auth = r
                .get::<_, Option<String>>(2)?
                .unwrap_or_default()
                .to_lowercase();
            let matched = likes.iter().all(|pat| {
                let needle = pat.trim_matches('%');
                needle.is_empty()
                    || subj.contains(needle)
                    || auth.contains(needle)
            });
            if !matched {
                continue;
            }
            if let Some(ref allow) = scope_set {
                let mut mrows = mem_stmt.query([aid_i64])?;
                let mut in_scope = false;
                while let Some(mr) = mrows.next()? {
                    if allow.contains(&mr.get::<_, i64>(0)?) {
                        in_scope = true;
                        break;
                    }
                }
                if !in_scope {
                    continue;
                }
            }
            out.push(aid);
        }
        Ok(out)
    }
}

fn map_index_article_row(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<IndexArticleRow> {
    let loc = r
        .get::<_, Option<i64>>(8)?
        .and_then(|v| PackLoc::from_raw(v).ok());
    let bytes = r
        .get::<_, Option<i64>>(9)?
        .and_then(|v| u64::try_from(v).ok());
    let mime_class = r
        .get::<_, Option<i64>>(10)?
        .and_then(|v| u32::try_from(v).ok());
    Ok(IndexArticleRow {
        aid: Aid::new(r.get(0)?),
        state: r.get(1)?,
        xflags: r.get(2)?,
        date: r.get(3)?,
        subject: r.get(4)?,
        author: r.get(5)?,
        extra: r.get(6)?,
        mid: r.get(7)?,
        loc,
        bytes,
        mime_class,
        groups: Vec::new(),
        servers: Vec::new(),
    })
}

fn build_sql_like_pattern(raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    let has_wild = lower.contains('*') || lower.contains('?');
    let mut out = String::with_capacity(lower.len() + 2);
    if !has_wild {
        out.push('%');
    }
    for ch in lower.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            '*' => out.push('%'),
            '?' => out.push('_'),
            other => out.push(other),
        }
    }
    if !has_wild {
        out.push('%');
    }
    out
}

fn map_browse_row(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<BrowseGroupRow> {
    let active_low: Option<i64> = r.get(3)?;
    let active_high: Option<i64> = r.get(4)?;
    let active_count: Option<i64> = r.get(5)?;
    let active_status: Option<String> = r.get(6)?;
    let estimated_count = match (active_low, active_high) {
        (Some(lo), Some(hi)) if hi > 0 && hi >= lo => {
            hi.saturating_sub(lo).saturating_add(1)
        }
        _ => active_count.unwrap_or(0).max(0),
    };
    let posting = posting_allowed(active_status.as_deref());
    Ok(BrowseGroupRow {
        id: r.get(0)?,
        name: r.get(1)?,
        level: r.get(2)?,
        active_low,
        active_high,
        estimated_count,
        active_status,
        posting,
        description: r.get(7)?,
    })
}
