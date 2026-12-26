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

//! Wire envelope and IPC handshake/ping/article payload schemas.

use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Stable machine-readable IPC error code returned in
/// [`ErrorBody::code`].
#[non_exhaustive]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum RpcErrorCode {
    /// Framing or wire-level protocol violation.
    ProtocolError,
    /// Frame JSON payload exceeds the 4 MiB wire ceiling.
    JsonTooLarge,
    /// Frame binary blob exceeds the 64 MiB wire ceiling.
    BlobTooLarge,
    /// Unexpected frame kind on the request stream.
    InvalidKind,
    /// Malformed JSON inside a frame.
    InvalidJson,
    /// Client invoked an RPC before completing `hello`.
    HelloRequired,
    /// Requested RPC method is not registered on the daemon.
    UnknownMethod,
    /// Method parameters failed validation or deserialization.
    InvalidParams,
    /// Requested wire protocol version is not supported.
    UnsupportedProto,
    /// Client session identifier failed format validation.
    InvalidSession,
    /// Client session identifier is already held by another session.
    SessionInUse,
    /// Requested or response payload exceeds transfer limits.
    PayloadTooLarge,
    /// `tmpfs` staging bypass is disabled for this session.
    StageUnavailable,
    /// Daemon could not read a staged file.
    StageReadError,
    /// Daemon could not write a staged file.
    StageWriteError,
    /// Unexpected internal daemon failure.
    InternalError,
    /// SQLite metadata store failure.
    StoreError,
    /// Packfile or Zstd dictionary read/write failure.
    PackError,
    /// Referenced `.nnpk` packfile is not registered.
    PackMissing,
    /// Upstream server synchronization failure.
    SyncError,
    /// Upstream server reported the article as absent (`430`).
    RemoteAbsent,
    /// Requested entity was not found.
    NotFound,
    /// Article metadata exists locally without a cached body.
    BodyUnavailable,
    /// Referenced view snapshot has expired and must be reopened.
    SnapExpired,
    /// Referenced view handle is closed or no longer valid.
    StaleView,
    /// Write operation attempted against a read-only server.
    ReadOnlyServer,
    /// Posting prohibited by the group's active status.
    PostingProhibited,
    /// Operation unsupported by this server or backend.
    Unsupported,
    /// Optimistic concurrency conflict (e.g. IMAP `UNCHANGEDSINCE`).
    Conflict,
    /// Operation cancelled before completion.
    Cancelled,
    /// OpenPGP / S/MIME cryptographic failure.
    CryptoError,
    /// Upstream or internal operation timed out.
    Timeout,
    /// Daemon or backend resource is temporarily busy.
    Busy,
    /// Credential resolution or server authentication failed.
    AuthFailed,
}

impl RpcErrorCode {
    /// Complete ordered list of defined wire error codes.
    pub const ALL: [Self; 34] = [
        Self::ProtocolError,
        Self::JsonTooLarge,
        Self::BlobTooLarge,
        Self::InvalidKind,
        Self::InvalidJson,
        Self::HelloRequired,
        Self::UnknownMethod,
        Self::InvalidParams,
        Self::UnsupportedProto,
        Self::InvalidSession,
        Self::SessionInUse,
        Self::PayloadTooLarge,
        Self::StageUnavailable,
        Self::StageReadError,
        Self::StageWriteError,
        Self::InternalError,
        Self::StoreError,
        Self::PackError,
        Self::PackMissing,
        Self::SyncError,
        Self::RemoteAbsent,
        Self::NotFound,
        Self::BodyUnavailable,
        Self::SnapExpired,
        Self::StaleView,
        Self::ReadOnlyServer,
        Self::PostingProhibited,
        Self::Unsupported,
        Self::Conflict,
        Self::Cancelled,
        Self::CryptoError,
        Self::Timeout,
        Self::Busy,
        Self::AuthFailed,
    ];

    /// Return the stable snake_case wire string for this error code.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ProtocolError => "protocol_error",
            Self::JsonTooLarge => "json_too_large",
            Self::BlobTooLarge => "blob_too_large",
            Self::InvalidKind => "invalid_kind",
            Self::InvalidJson => "invalid_json",
            Self::HelloRequired => "hello_required",
            Self::UnknownMethod => "unknown_method",
            Self::InvalidParams => "invalid_params",
            Self::UnsupportedProto => "unsupported_proto",
            Self::InvalidSession => "invalid_session",
            Self::SessionInUse => "session_in_use",
            Self::PayloadTooLarge => "payload_too_large",
            Self::StageUnavailable => "stage_unavailable",
            Self::StageReadError => "stage_read_error",
            Self::StageWriteError => "stage_write_error",
            Self::InternalError => "internal_error",
            Self::StoreError => "store_error",
            Self::PackError => "pack_error",
            Self::PackMissing => "pack_missing",
            Self::SyncError => "sync_error",
            Self::RemoteAbsent => "remote_absent",
            Self::NotFound => "not_found",
            Self::BodyUnavailable => "body_unavailable",
            Self::SnapExpired => "snap_expired",
            Self::StaleView => "stale_view",
            Self::ReadOnlyServer => "read_only_server",
            Self::PostingProhibited => "posting_prohibited",
            Self::Unsupported => "unsupported",
            Self::Conflict => "conflict",
            Self::Cancelled => "cancelled",
            Self::CryptoError => "crypto_error",
            Self::Timeout => "timeout",
            Self::Busy => "busy",
            Self::AuthFailed => "auth_failed",
        }
    }

    /// Parse a snake_case wire error string into an [`RpcErrorCode`].
    #[must_use]
    pub fn from_str_code(code: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_str() == code)
    }
}

impl fmt::Display for RpcErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Request envelope (`KIND = 'q'`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestEnvelope {
    /// Monotonic client-chosen request identifier.
    pub i: u64,
    /// RPC method name.
    pub m: String,
    /// Method parameters object.
    #[serde(default = "default_empty_object")]
    pub p: Value,
}

/// Successful response envelope (`KIND = 'r'`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResponseEnvelope {
    /// Matching request identifier.
    pub i: u64,
    /// Method result payload.
    pub r: Value,
}

/// Structured error body inside an [`ErrorEnvelope`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    /// Stable machine-readable error code.
    pub code: String,
    /// Human-readable error message.
    pub msg: String,
    /// Optional structured error details.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// Error envelope (`KIND = 'x'`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    /// Matching request identifier, or `None` for stream-level
    /// protocol errors.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub i: Option<u64>,
    /// Structured error payload.
    pub e: ErrorBody,
}

/// Unsolicited daemon event envelope (`KIND = 'e'`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventEnvelope {
    /// Event topic name.
    pub m: String,
    /// Event payload.
    pub p: Value,
}

/// Parameters for the `hello` handshake RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloParams {
    /// Wire protocol version requested by the client.
    pub proto: u32,
    /// Client program identifier (for example `"nnus.el/0.1.0"`).
    pub client: String,
    /// Optional Emacs version string.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emacs: Option<String>,
    /// Client session identifier (`[A-Za-z0-9_-]{1,64}`).
    pub session: String,
}

/// Result returned by the `hello` handshake RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelloResult {
    /// Daemon identifier and version (for example `"nnusd/0.1.0"`).
    pub server: String,
    /// Negotiated wire protocol version.
    pub proto: u32,
    /// Per-session `stage/` directory when `tmpfs` staging is active.
    pub stage: Option<String>,
    /// Soft staging bypass threshold in bytes (`32 KiB`).
    pub stage_threshold: usize,
    /// Hard wire limit for in-band blobs in bytes (`64 MiB`).
    pub max_blob: usize,
    /// Advertised daemon capability labels.
    pub caps: Vec<String>,
}

/// Requested transport mode for the `ping` echo RPC.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PingMode {
    /// Use `stage/` when available and payload exceeds 32 KiB,
    /// otherwise send in-band.
    #[default]
    Auto,
    /// Require `stage/` file bypass (fails if staging is disabled).
    Stage,
    /// Force in-band binary blob transport.
    Inband,
}

impl PingMode {
    /// Return the lowercase string label for this mode.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Stage => "stage",
            Self::Inband => "inband",
        }
    }
}

/// Parameters for the `ping` echo RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct PingParams {
    /// Payload size in bytes to echo back.
    #[serde(default)]
    pub bytes: usize,
    /// Desired transport mode (`auto`, `stage`, or `inband`).
    #[serde(default)]
    pub mode: PingMode,
    /// Optional client-written file path inside the session's
    /// `stage/` directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// Result returned by the `ping` echo RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PingResult {
    /// Always `true` when echo succeeded.
    pub ok: bool,
    /// Number of echoed bytes.
    pub bytes: usize,
    /// Effective transport mode used for the reply (`"stage"` or
    /// `"inband"`).
    pub mode: String,
    /// Path to the daemon-written reply file when `mode == "stage"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Daemon process ID.
    pub pid: u32,
}

/// Parameters for the `article.get` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleGetParams {
    /// Target article identifier.
    pub aid: i64,
    /// Preferred MIME types for `multipart/alternative` selection.
    #[serde(default = "default_article_prefer")]
    pub prefer: Vec<String>,
    /// When `true`, return raw article bytes via `article.raw`
    /// semantics instead of decoded parts.
    #[serde(default)]
    pub raw: bool,
    /// Mark contiguous `>= 4`-line quotes as `fold: true`.
    #[serde(default = "default_true")]
    pub quote_fold: bool,
}

/// Wire descriptor for one decoded article part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticlePartWire {
    /// 1-indexed part identifier within the article.
    pub id: u32,
    /// Semantic kind (`text`, `quote`, `diff`, `code`, `html-text`,
    /// `signature`, `image`, `attachment`, `notice`).
    pub kind: String,
    /// MIME type string (e.g. `"text/plain"` or `"text/x-diff"`).
    pub mime: String,
    /// Original declared charset label when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charset_orig: Option<String>,
    /// Optional filename for images and attachments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Maximum quote nesting depth for `quote` parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u16>,
    /// Whether the frontend should initially fold this part.
    #[serde(default)]
    pub fold: bool,
    /// Decoded payload byte length.
    pub bytes: usize,
    /// Line count for text-like parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u32>,
    /// Image pixel width when probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w: Option<u32>,
    /// Image pixel height when probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h: Option<u32>,
    /// Byte slice `[offset, len]` into the response frame's `blob`
    /// when delivered in-band.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<[usize; 2]>,
    /// Absolute path under `$XDG_RUNTIME_DIR/nnus/stage/<session>/`
    /// when staged via `tmpfs` bypass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// Thread placement metadata returned by `article.get`.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ArticleThreadWire {
    /// Parent article ID, if any.
    pub parent: Option<i64>,
    /// Thread root article ID, if known.
    pub root: Option<i64>,
    /// Ancestor depth from root (`0` for roots).
    pub depth: u32,
}

/// Result returned by the `article.get` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleGetResult {
    /// Article identifier.
    pub aid: i64,
    /// Storage residency state (`2` fetched, `3` persistent).
    pub state: i64,
    /// 8-bit `article.mime_class` bitmask.
    pub mime_class: u32,
    /// Ordered UTF-8 decoded display headers `[name, value]`.
    pub headers: Vec<[String; 2]>,
    /// Structured decoded parts.
    pub parts: Vec<ArticlePartWire>,
    /// Cryptographic verification/decryption metadata (populated in
    /// signature verification).
    #[serde(default)]
    pub crypto: Vec<Value>,
    /// Thread ancestry metadata.
    pub thread: ArticleThreadWire,
}

/// Parameters for the `article.raw` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleRawParams {
    /// Target article identifier.
    pub aid: i64,
}

/// Result returned by the `article.raw` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleRawResult {
    /// Article identifier.
    pub aid: i64,
    /// Raw RFC 5322 byte length.
    pub bytes: usize,
    /// Effective transport mode (`"stage"` or `"inband"`).
    pub mode: String,
    /// Path to staged raw file when `mode == "stage"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// Result returned by the `stage.stats` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageStatsResult {
    /// Whether `tmpfs` staging bypass is active.
    pub enabled: bool,
    /// Resolved `stage/` root path when active.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<String>,
    /// Per-session quota ceiling in bytes (default 256 MiB).
    pub session_quota_bytes: u64,
    /// Global `stage/` quota ceiling in bytes (`<= 10%` of `tmpfs`).
    pub global_quota_bytes: u64,
    /// Bytes currently occupied across active sessions.
    pub bytes_used: u64,
    /// Staged files currently tracked across active sessions.
    pub files: usize,
    /// Active sessions holding staged files.
    pub sessions: usize,
    /// Cumulative LRU file evictions since daemon startup.
    pub evictions: u64,
    /// Cumulative bytes reclaimed by LRU evictions.
    pub evicted_bytes: u64,
}

/// Positional column labels returned by `group.list`.
pub const GROUP_COLS: [&str; 11] = [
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
];

/// Positional wire tuple for one `group.list` row matching
/// [`GROUP_COLS`].
pub type GroupRowWire = (
    i64,
    i64,
    i64,
    u64,
    u64,
    String,
    Option<String>,
    i64,
    Option<i64>,
    i64,
    Option<String>,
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
    pub topic: Option<i64>,
    /// Optional case-insensitive wildcard or substring name filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Optional group kind filter (`0..=6`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kinds: Option<Vec<i64>>,
    /// Include cached `description` text in column 10 (`desc`).
    #[serde(default)]
    pub with_desc: bool,
    /// Restrict results to groups with `unread > 0`.
    #[serde(default)]
    pub unread_only: bool,
    /// Restrict results to groups with at least one ticked article.
    #[serde(default)]
    pub ticked_only: bool,
    /// Restrict results to groups with at least one dormant article.
    #[serde(default)]
    pub dormant_only: bool,
}

/// Result returned by the `group.list` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupListResult {
    /// Column labels matching [`GROUP_COLS`].
    pub cols: Vec<String>,
    /// Positional group rows.
    pub rows: Vec<GroupRowWire>,
}

/// Parameters for the `group.describe` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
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
}

/// Parameters for the `sync.now` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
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
pub struct GroupBackfillParams {
    /// Target `group_info.id`.
    pub group: i64,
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
pub struct GroupMoveParams {
    /// Target `group_info.id` to move.
    pub gid: i64,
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

/// Positional column labels returned by `topic.list`.
pub const TOPIC_COLS: [&str; 5] =
    ["tid", "parent", "name", "pos", "hidden"];

/// Positional wire tuple for one `topic.list` row matching
/// [`TOPIC_COLS`].
pub type TopicRowWire = (i64, Option<i64>, String, i64, bool);

/// Result returned by the `topic.list` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicListResult {
    /// Column labels matching [`TOPIC_COLS`].
    pub cols: Vec<String>,
    /// Positional topic rows.
    pub rows: Vec<TopicRowWire>,
    /// Ordered topic membership triples `[tid, gid, pos]`.
    pub members: Vec<(i64, i64, i64)>,
    /// Whether empty topics are displayed in the current session.
    #[serde(default = "default_true")]
    pub show_empty: bool,
}

/// Parameters for the `topic.create` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct TopicCreateParams {
    /// Unique topic name.
    pub name: String,
    /// Optional parent topic ID (`None` for top-level topic).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<i64>,
    /// Optional explicit sibling position (`<= 0` appends).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pos: Option<i64>,
}

/// Result returned by the `topic.create` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicCreateResult {
    /// Identifier of the newly created topic.
    pub tid: i64,
}

/// Parameters for the `topic.rename` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicRenameParams {
    /// Target topic identifier.
    pub tid: i64,
    /// New unique topic name.
    pub name: String,
}

/// Parameters for the `topic.delete` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicDeleteParams {
    /// Target topic identifier.
    pub tid: i64,
}

/// Parameters for the `topic.move` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct TopicMoveParams {
    /// Explicit group IDs to move, copy, or remove.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<Vec<i64>>,
    /// Case-insensitive wildcard or substring pattern selecting
    /// groups when `targets` is omitted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Optional source topic ID when removing from a single topic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<i64>,
    /// Destination topic ID (`None` removes memberships).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<i64>,
    /// Keep existing topic memberships when `true` (`T c`/`T C`).
    #[serde(default)]
    pub copy: bool,
}

/// Result returned by the `topic.move` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicMoveResult {
    /// Group IDs affected by the operation.
    pub moved: Vec<i64>,
}

/// Parameters for the `topic.indent` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct TopicIndentParams {
    /// Target topic identifier.
    pub tid: i64,
    /// Relative indent direction (`1` indent under previous sibling,
    /// `-1` unindent to grandparent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir: Option<i64>,
    /// Optional explicit parent topic ID (`Some(None)` moves to top
    /// level when explicitly serialized as `null`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_explicit_option"
    )]
    pub parent: Option<Option<i64>>,
}

/// Result returned by the `topic.indent` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicIndentResult {
    /// Target topic identifier.
    pub tid: i64,
    /// Resulting parent topic identifier (`None` for top-level).
    pub parent: Option<i64>,
}

/// Boolean or `"toggle"` action accepted by `topic.hide`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum TopicHideMode {
    /// Explicit boolean value.
    Bool(bool),
    /// Action string (`"toggle"`).
    Action(String),
}

/// Parameters for the `topic.hide` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct TopicHideParams {
    /// Optional target topic identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tid: Option<i64>,
    /// Explicit boolean or `"toggle"` for the target topic's fold
    /// state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<TopicHideMode>,
    /// Explicit boolean or `"toggle"` for displaying empty topics.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub show_empty: Option<TopicHideMode>,
}

/// Result returned by the `topic.hide` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopicHideResult {
    /// Updated topic identifier, when `tid` was provided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tid: Option<i64>,
    /// Resulting `hidden` state of `tid`, when updated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<bool>,
    /// Resulting session setting for displaying empty topics.
    pub show_empty: bool,
}

/// Unsolicited `group.counts` event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupCountsEvent {
    /// Positional rows `[gid, unread, ticked, total]`.
    pub rows: Vec<(i64, i64, u64, u64)>,
}

/// Unsolicited `sync.progress` event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncProgressEvent {
    /// Owning server name.
    pub server: String,
    /// Group name currently being processed.
    pub group: String,
    /// Phase label (`overview`, `backfill`, `bodies`, `index`,
    /// `describe`).
    pub phase: String,
    /// Completed unit count.
    pub done: u64,
    /// Total unit count (`0` when unknown).
    pub total: u64,
}

/// Unsolicited `job.state` event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStateEvent {
    /// Monotonic background job identifier.
    pub job: u64,
    /// Job category (`sync`, `backfill`, `describe`, ...).
    pub kind: String,
    /// Lifecycle state (`queued`, `running`, `done`, `failed`,
    /// `cancelled`).
    pub state: String,
    /// Optional error message when `state == "failed"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Validate a client-supplied session identifier so it cannot escape
/// its `stage/<session>/` directory.
#[must_use]
pub fn is_valid_session_id(session: &str) -> bool {
    !session.is_empty()
        && session.len() <= 64
        && session.bytes().all(|b| {
            b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
        })
}

fn default_empty_object() -> Value {
    Value::Object(serde_json::Map::new())
}

fn default_article_prefer() -> Vec<String> {
    vec!["text/plain".to_owned(), "text/html".to_owned()]
}

const fn default_true() -> bool {
    true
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

fn deserialize_explicit_option<'de, D, T>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_validator_rejects_traversal_and_empty() {
        assert!(is_valid_session_id("nnusctl-1234-1"));
        assert!(is_valid_session_id("abc_DEF-09"));
        assert!(!is_valid_session_id(""));
        assert!(!is_valid_session_id(".."));
        assert!(!is_valid_session_id("a/b"));
        assert!(!is_valid_session_id("a..b"));
        assert!(!is_valid_session_id(&"a".repeat(65)));
    }

    #[test]
    fn rpc_error_codes_roundtrip_snake_case() -> Result<(), String> {
        assert_eq!(RpcErrorCode::ALL.len(), 34);
        let mut seen = std::collections::HashSet::new();
        for code in RpcErrorCode::ALL {
            let s = code.as_str();
            assert!(seen.insert(s), "duplicate error code {s}");
            assert_eq!(RpcErrorCode::from_str_code(s), Some(code));
            assert_eq!(code.to_string(), s);
            let encoded = serde_json::to_string(&code)
                .map_err(|e| e.to_string())?;
            assert_eq!(encoded, format!("\"{s}\""));
            let decoded: RpcErrorCode =
                serde_json::from_str(&encoded)
                    .map_err(|e| e.to_string())?;
            assert_eq!(decoded, code);
        }
        assert_eq!(RpcErrorCode::from_str_code("no_such_code"), None);
        Ok(())
    }

    #[test]
    fn group_rpc_payloads_deserialize_defaults() -> Result<(), String>
    {
        let gl: GroupListParams =
            serde_json::from_str("{}").map_err(|e| e.to_string())?;
        assert_eq!(gl.min_level, 1);
        assert_eq!(gl.max_level, 5);
        assert!(!gl.with_desc);

        let gd_all: GroupDescribeParams = serde_json::from_str(
            r#"{"groups":"all","refresh":true}"#,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(
            gd_all.groups,
            GroupSelector::All("all".to_owned())
        );
        assert!(gd_all.refresh);

        let gd_ids: GroupDescribeParams =
            serde_json::from_str(r#"{"groups":[1,2]}"#)
                .map_err(|e| e.to_string())?;
        assert_eq!(gd_ids.groups, GroupSelector::Ids(vec![1, 2]));
        assert!(!gd_ids.refresh);

        let bf: GroupBackfillParams =
            serde_json::from_str(r#"{"group":7}"#)
                .map_err(|e| e.to_string())?;
        assert_eq!(bf.group, 7);
        assert_eq!(bf.count, 5000);
        assert!(!bf.refetch_forgotten);

        let gs: GroupSortParams =
            serde_json::from_str(r#"{"by":"real-name"}"#)
                .map_err(|e| e.to_string())?;
        assert_eq!(gs.by, GroupSortKeyWire::RealName);
        assert!(!gs.reverse);
        assert!(gs.targets.is_none());

        let gy: GroupYankParams =
            serde_json::from_str("{}").map_err(|e| e.to_string())?;
        assert_eq!(gy.count, 1);
        assert!(gy.before.is_none());

        let gc: GroupCatchupParams =
            serde_json::from_str(r#"{"targets":[1,2],"clear":true}"#)
                .map_err(|e| e.to_string())?;
        assert_eq!(gc.targets, vec![1, 2]);
        assert!(gc.clear);
        assert!(!gc.all);

        let ti_dir: TopicIndentParams =
            serde_json::from_str(r#"{"tid":4,"dir":1}"#)
                .map_err(|e| e.to_string())?;
        assert_eq!(ti_dir.dir, Some(1));
        assert_eq!(ti_dir.parent, None);

        let ti_root: TopicIndentParams =
            serde_json::from_str(r#"{"tid":4,"parent":null}"#)
                .map_err(|e| e.to_string())?;
        assert_eq!(ti_root.parent, Some(None));

        let th: TopicHideParams = serde_json::from_str(
            r#"{"tid":2,"hidden":"toggle","show_empty":false}"#,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(th.tid, Some(2));
        assert_eq!(
            th.hidden,
            Some(TopicHideMode::Action("toggle".to_owned()))
        );
        assert_eq!(th.show_empty, Some(TopicHideMode::Bool(false)));
        Ok(())
    }
}
