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

/// Wire header visibility mode for `article.get`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ArticleHeadersWire {
    /// Core display headers (matching classic newsreader defaults).
    #[default]
    Standard,
    /// All RFC 5322 headers in message order.
    All,
    /// Suppress all headers (`W W h`).
    None,
}

/// Wire date formatting mode for article `wash.date`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WashDateModeWire {
    /// Default normalized header date.
    #[default]
    Default,
    /// Original raw `Date:` header string (`W T o`).
    Orig,
    /// Universal Time format (`W T u` / `W T z`).
    Ut,
    /// Local timezone RFC 2822 format (`W T l`).
    Local,
    /// Compact ISO-8601 format (`W T i`).
    Iso,
    /// English readable format (`W T p`).
    English,
    /// Relative elapsed time (`W T e`).
    Lapsed,
}

/// Wire header folding mode for article `wash.header_fold`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WashHeaderFoldWire {
    /// Default header formatting.
    #[default]
    Default,
    /// Fold long headers across continuation lines (`W G f`).
    Fold,
    /// Unfold multi-line headers into single logical lines (`W G u`).
    Unfold,
    /// Fold `Newsgroups` and `Followup-To` headers (`W G n`).
    FoldNewsgroups,
}

/// Wire citation hiding mode for article `wash.hide_citation`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WashQuoteHideWire {
    /// Default `quote_fold` threshold behavior (`>= 4` lines).
    #[default]
    Default,
    /// Collapse all cited passages (`W W c`).
    All,
    /// Collapse cited passages preceded by an attribution line.
    Maybe,
    /// Collapse cited passages in non-root followups.
    Followups,
    /// Force all cited passages expanded.
    Show,
}

/// Declarative decoding and washing toggles for `article.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "declarative wire flags map to independent wash toggles"
)]
pub struct ArticleWashWire {
    /// Render `text/html` as raw HTML source (`W h`).
    #[serde(default)]
    pub html_source: bool,
    /// Render all branches of `multipart/alternative` (`W M v`).
    #[serde(default)]
    pub view_all_parts: bool,
    /// Decode RFC 2047 encoded words (`W M w`, default `true`).
    #[serde(default = "default_true")]
    pub decode_mime_words: bool,
    /// Header folding transformation (`W G f/u/n`).
    #[serde(default)]
    pub header_fold: WashHeaderFoldWire,
    /// Collapse excessive whitespace inside headers (`W E w`).
    #[serde(default)]
    pub remove_header_whitespace: bool,
    /// Date header display format (`W T *`).
    #[serde(default)]
    pub date: WashDateModeWire,
    /// Client local UTC offset in seconds for local date formats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz_offset_secs: Option<i32>,
    /// Strip CR (`\r`) characters (`W c`).
    #[serde(default)]
    pub cr: bool,
    /// Strip trailing spaces on each line (`W E e`).
    #[serde(default)]
    pub trailing_space: bool,
    /// Strip leading spaces on each line (`W E s`).
    #[serde(default)]
    pub leading_space: bool,
    /// Strip all blank lines (`W E A`).
    #[serde(default)]
    pub all_blank_lines: bool,
    /// Strip leading, trailing, and multiple blank lines (`W E a`).
    #[serde(default)]
    pub blank_lines: bool,
    /// Collapse multiple consecutive blank lines (`W E m`).
    #[serde(default)]
    pub multiple_blank_lines: bool,
    /// Strip leading blank lines (`W E l`).
    #[serde(default)]
    pub leading_blank: bool,
    /// Strip trailing blank lines (`W E t`).
    #[serde(default)]
    pub trailing_blank: bool,
    /// Citation folding/hiding override (`W W c/C/C-c`).
    #[serde(default)]
    pub hide_citation: WashQuoteHideWire,
    /// Hide signature parts (`W W s`).
    #[serde(default)]
    pub signature_hide: bool,
    /// Hide inline PEM / OpenPGP armor blocks (`W W P`).
    #[serde(default)]
    pub hide_pem: bool,
    /// Strip mailing-list footer banners (`W W B`).
    #[serde(default)]
    pub strip_banner: bool,
    /// Strip mailing-list `[tag]` identifiers from Subject (`W W l`).
    #[serde(default)]
    pub hide_list_identifiers: bool,
    /// Strip offensive or forwarded header blocks in body (`W a`).
    #[serde(default)]
    pub strip_headers_in_body: bool,
    /// Remove form-feed (`^L`) page breaks (`W l`).
    #[serde(default)]
    pub stop_page_break: bool,
    /// Caesar cipher rotation shift (`W r` / `C-c C-r`, e.g. 13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caesar: Option<u8>,
    /// Decode Morse code runs (`W m`).
    #[serde(default)]
    pub morse: bool,
    /// Decode raw Quoted-Printable sequences in body (`W q`).
    #[serde(default)]
    pub qp: bool,
    /// Decode raw Base64 blocks in body (`W 6`).
    #[serde(default)]
    pub base64: bool,
    /// Decode HZ-GB-2312 `~{...~}` runs (`W Z`).
    #[serde(default)]
    pub hz: bool,
    /// Decode IDNA `xn--` Punycode domains (`W i`).
    #[serde(default)]
    pub idna: bool,
    /// Translate smartquotes and Windows-1252 punctuation (`W d`).
    #[serde(default)]
    pub smartquotes: bool,
    /// Transliterate non-ASCII Unicode punctuation/letters (`W U`).
    #[serde(default)]
    pub non_ascii: bool,
    /// Strip ANSI CSI/OSC terminal escape sequences (`W A`).
    #[serde(default)]
    pub ansi: bool,
    /// Resolve backspace overstrike sequences (`W o`).
    #[serde(default)]
    pub overstrike: bool,
    /// Capitalize first word of sentences (`W C`).
    #[serde(default)]
    pub capitalize: bool,
    /// Convert emoji-capable symbols to emoji presentation (`W D e`).
    #[serde(default)]
    pub emojize: bool,
    /// Unwrap hard-wrapped Outlook citation lines (`W Y u`).
    #[serde(default)]
    pub outlook_unwrap: bool,
    /// Repair broken Outlook attribution headers (`W Y a`).
    #[serde(default)]
    pub outlook_attribution: bool,
    /// Rearrange Outlook top-posted citations (`W Y c`).
    #[serde(default)]
    pub outlook_citation: bool,
    /// Fill/reflow cited and prose paragraphs (`W w`).
    #[serde(default)]
    pub fill_cited: bool,
    /// Fill only long lines exceeding `fill_column` (`W Q`).
    #[serde(default)]
    pub fill_long_lines: bool,
    /// Target column width for `fill_cited` / `fill_long_lines`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_column: Option<u16>,
    /// Omit image parts (`W D D`).
    #[serde(default)]
    pub remove_images: bool,
    /// Synthesize missing `multipart/mixed` from body boundary.
    #[serde(default)]
    pub repair_multipart: bool,
}

impl Default for ArticleWashWire {
    fn default() -> Self {
        Self {
            html_source: false,
            view_all_parts: false,
            decode_mime_words: true,
            header_fold: WashHeaderFoldWire::Default,
            remove_header_whitespace: false,
            date: WashDateModeWire::Default,
            tz_offset_secs: None,
            cr: false,
            trailing_space: false,
            leading_space: false,
            all_blank_lines: false,
            blank_lines: false,
            multiple_blank_lines: false,
            leading_blank: false,
            trailing_blank: false,
            hide_citation: WashQuoteHideWire::Default,
            signature_hide: false,
            hide_pem: false,
            strip_banner: false,
            hide_list_identifiers: false,
            strip_headers_in_body: false,
            stop_page_break: false,
            caesar: None,
            morse: false,
            qp: false,
            base64: false,
            hz: false,
            idna: false,
            smartquotes: false,
            non_ascii: false,
            ansi: false,
            overstrike: false,
            capitalize: false,
            emojize: false,
            outlook_unwrap: false,
            outlook_attribution: false,
            outlook_citation: false,
            fill_cited: false,
            fill_long_lines: false,
            fill_column: None,
            remove_images: false,
            repair_multipart: false,
        }
    }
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
    /// Header display filter (`"standard"`, `"all"`, or `"none"`).
    #[serde(default)]
    pub headers: ArticleHeadersWire,
    /// Optional explicit charset overriding MIME-declared charsets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charset: Option<String>,
    /// Optional declarative washing toggles applied during decode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wash: Option<ArticleWashWire>,
    /// When `true`, mark the article selected/read (`Read` + `Seen`
    /// while preserving ticked/dormant/expirable marks) in the
    /// active `view` or `group`.
    #[serde(default)]
    pub select: bool,
    /// Optional active Summary view handle for `select: true` and
    /// live snapshot `mflags` synchronization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Optional explicit group ID when `select: true` is used
    /// without a view handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<i64>,
    /// When `true` (default), fetch uncached remote NNTP bodies on
    /// demand; when `false`, read local cache only.
    #[serde(default = "default_true")]
    pub fetch: bool,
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
    /// Updated group unread count when `select: true` mutated marks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread: Option<i64>,
    /// Updated Summary row `mflags` when a live `view` was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mflags: Option<u16>,
    /// Cross-posted sibling `[gid, unread]` pairs updated via Xref.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub xref: Vec<[i64; 2]>,
    /// True when this call fetched the body on demand from NNTP.
    #[serde(default)]
    pub fetched_remote: bool,
    /// Parsed article `Date:` Unix timestamp in seconds, if valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_epoch: Option<i64>,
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

/// Operation selector for the `article.part` RPC.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArticlePartOpWire {
    /// Save a MIME part or whole article directly to `dest`.
    Save,
    /// Materialize a MIME part for viewing (internal or external).
    View,
    /// Materialize a MIME part for inlining into `*nnus-article*`.
    Inline,
    /// Re-interpret a MIME part using explicit `mime` media type.
    AsType,
    /// Re-decode a MIME part using explicit `charset`.
    Charset,
    /// Materialize a MIME part or article for piping to a command.
    Pipe,
    /// Stage HTML parts and `cid:` images for external WWW browsing.
    BrowseHtml,
}

/// Output format for `article.part` save or pipe operations.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ArticleSaveFormatWire {
    /// Decoded bytes of the targeted MIME part.
    #[default]
    Part,
    /// Complete raw RFC 5322 article (headers + body).
    Raw,
    /// Article body bytes only (after the header separator).
    Body,
    /// Unix mbox entry (`From <addr> <asctime>` + `>From ` escaping).
    Mbox,
}

/// Parameters for the `article.part` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticlePartParams {
    /// Target article identifier.
    pub aid: i64,
    /// 1-indexed MIME part identifier (`None` for whole-article ops).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<u32>,
    /// Requested operation (`save`, `view`, `inline`, `as-type`,
    /// `charset`, `pipe`, or `browse-html`).
    pub op: ArticlePartOpWire,
    /// Destination file path when `op == "save"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dest: Option<String>,
    /// Append to `dest` instead of atomically overwriting it.
    #[serde(default)]
    pub append: bool,
    /// Serialization format (`part`, `raw`, `body`, or `mbox`).
    #[serde(default)]
    pub format: ArticleSaveFormatWire,
    /// Explicit MIME media type override for `as-type`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// Explicit charset override for `charset` (or text rendering).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charset: Option<String>,
    /// Preferred MIME types matching the active `article.get` view.
    #[serde(default = "default_article_prefer")]
    pub prefer: Vec<String>,
    /// Expand all branches of `multipart/alternative` to match view.
    #[serde(default)]
    pub view_all_parts: bool,
    /// Repair missing `Content-Type` header on boundary-delimited
    /// multipart articles before resolving parts.
    #[serde(default)]
    pub repair_multipart: bool,
    /// Include RFC 5322 headers in staged HTML (`browse-html`).
    #[serde(default = "default_true")]
    pub include_headers: bool,
    /// Optional active Summary view handle for `mark[saved]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Optional explicit group ID for `mark[saved]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<i64>,
    /// Record `ArticleMark::Saved` when `op == "save"` succeeds.
    #[serde(default = "default_true")]
    pub mark_saved: bool,
    /// Fetch uncached remote NNTP bodies on demand when `true`.
    #[serde(default = "default_true")]
    pub fetch: bool,
}

/// Result returned by the `article.part` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticlePartResult {
    /// Article identifier.
    pub aid: i64,
    /// Resolved 1-indexed part ID, or `None` for whole-article ops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<u32>,
    /// Effective MIME type of the returned payload.
    pub mime: String,
    /// Suggested filename when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Byte length of the extracted or saved payload.
    pub bytes: usize,
    /// Delivery mode (`"saved"`, `"stage"`, `"inband"`, `"notice"`).
    pub mode: String,
    /// Output or staged file path when `mode` is `"saved"` or
    /// `"stage"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Binary slice `[offset, len]` into the response frame blob when
    /// `mode` is `"inband"` or `"notice"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<[usize; 2]>,
    /// Whether `ArticleMark::Saved` was persisted for this article.
    #[serde(default)]
    pub saved_marked: bool,
    /// Updated Summary row `mflags` when a live `view` was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mflags: Option<u16>,
    /// True when payload exceeded staging quota or transfer limits
    /// and degraded deterministically to a notice block.
    #[serde(default)]
    pub degraded: bool,
}

/// Mode selector for the `article.refer` RPC.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArticleReferModeWire {
    /// Refer parent ancestor(s) (`^`, `A ^`, `A r`).
    Parent,
    /// Refer all articles in the `References` chain (`A R`).
    References,
    /// Refer all articles in the current thread (`A T`).
    Thread,
    /// Refer a single article by RFC 5322 `Message-ID` (`M-^`,
    /// `C-c ^`).
    Mid,
}

/// Parameters for the `article.refer` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleReferParams {
    /// Starting article ID (required for `parent`, `references`,
    /// and `thread`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aid: Option<i64>,
    /// Referral mode (`parent`, `references`, `thread`, or `mid`).
    pub mode: ArticleReferModeWire,
    /// Ancestor hop count for `parent` (default `1`; negative `-N`
    /// jumps directly to the `|N|`-th ancestor).
    #[serde(default = "default_refer_depth")]
    pub depth: i32,
    /// Maximum remote articles fetched in `thread` mode (default
    /// `500`).
    #[serde(default = "default_refer_limit")]
    pub limit: usize,
    /// Target RFC 5322 `Message-ID` for `mid` mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid: Option<String>,
    /// Active Summary view handle to inject referred articles into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Optional group ID when called without an active view handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<i64>,
    /// When `true` in `thread` mode, include cross-group thread
    /// members across the server (`C-u A T`).
    #[serde(default)]
    pub server_wide: bool,
}

/// Result returned by the `article.refer` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleReferResult {
    /// True when completed immediately from local storage or
    /// cooldown; false when a background NNTP job was dispatched.
    pub done: bool,
    /// Singleflight background job ID when `done == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// Active view handle updated by this referral, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Updated view snapshot version when `done == true` and a new
    /// snapshot was pushed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snap: Option<u64>,
    /// Resolved or newly referred `aid`s.
    #[serde(default)]
    pub aids: Vec<i64>,
    /// Primary landing `aid` (for `parent` and `mid` modes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_aid: Option<i64>,
    /// Resolved thread root `aid`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<i64>,
    /// Count of sparse/forgotten articles upgraded from NNTP.
    #[serde(default)]
    pub referred: usize,
    /// Count of missing articles marked `remote_absent` (`430`).
    #[serde(default)]
    pub marked_absent: usize,
    /// Count of candidates skipped due to 30-day `430` cooldown.
    #[serde(default)]
    pub skipped_cooldown: usize,
    /// True when `thread` referral hit `limit`.
    #[serde(default)]
    pub truncated: bool,
    /// True when the requested target is unavailable on the server
    /// (`430` or active 30-day cooldown).
    #[serde(default)]
    pub remote_absent: bool,
}

/// Unsolicited `article.referred` event emitted when an
/// `article.refer` operation finishes and updates thread/view state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleReferredEvent {
    /// Associated background job ID, if dispatched asynchronously.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// Updated Summary view handle, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Updated snapshot version pushed onto `view`, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snap: Option<u64>,
    /// Referral mode that produced this event.
    pub mode: ArticleReferModeWire,
    /// Resolved or newly referred `aid`s.
    #[serde(default)]
    pub aids: Vec<i64>,
    /// Primary landing `aid` (for `parent` and `mid` modes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_aid: Option<i64>,
    /// Resolved thread root `aid`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<i64>,
    /// Count of sparse/forgotten articles upgraded from NNTP.
    #[serde(default)]
    pub referred: usize,
    /// Count of missing articles marked `remote_absent` (`430`).
    #[serde(default)]
    pub marked_absent: usize,
    /// Count of candidates skipped due to 30-day `430` cooldown.
    #[serde(default)]
    pub skipped_cooldown: usize,
    /// True when `thread` referral hit `limit`.
    #[serde(default)]
    pub truncated: bool,
    /// True when the target could not be fetched (`430`/cooldown).
    #[serde(default)]
    pub remote_absent: bool,
    /// Optional error message when a background refer job failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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
    /// Restrict to groups with at least one persistent article.
    #[serde(default)]
    pub persistent_only: bool,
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

/// Positional column labels returned by `server.list`.
pub const SERVER_COLS: [&str; 8] = [
    "sid",
    "kind",
    "name",
    "state",
    "groups",
    "caps",
    "active_fetched",
    "ephemeral",
];

/// Positional wire tuple for one `server.list` row matching
/// [`SERVER_COLS`].
pub type ServerRowWire = (
    i64,
    String,
    String,
    String,
    i64,
    Option<Value>,
    Option<i64>,
    bool,
);

/// Result returned by the `server.list` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerListResult {
    /// Column labels matching [`SERVER_COLS`].
    pub cols: Vec<String>,
    /// Positional server rows.
    pub rows: Vec<ServerRowWire>,
}

/// Parameters for the `server.status` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ServerStatusParams {
    /// Optional numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Result returned by the `server.status` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerStatusResult {
    /// Numeric `server.id`.
    pub sid: i64,
    /// Protocol kind (`nntp`, `imap`, `rss`, `smtp`, `local`).
    pub kind: String,
    /// Unique server name.
    pub name: String,
    /// Runtime state (`opened`, `closed`, `denied`, `offline`,
    /// `error`).
    pub state: String,
    /// Total known groups belonging to this server.
    pub groups: i64,
    /// Subscribed (`level <= 5`) group count on this server.
    pub subscribed: i64,
    /// Cached capability JSON object, if available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps: Option<Value>,
    /// Most recent runtime error string, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// Currently checked-out live network connections.
    pub conns: usize,
    /// Strictly non-sensitive redacted server configuration JSON.
    pub config: Value,
    /// Path to the daemon's active `config.toml` file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_file: Option<String>,
    /// UTC timestamp of the last successful `LIST ACTIVE` refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_fetched: Option<i64>,
    /// Whether this server is an unpromoted ad-hoc foreign server.
    #[serde(default)]
    pub ephemeral: bool,
}

/// Parameters for the `server.open` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ServerOpenParams {
    /// Optional numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Open all non-local servers when `true` (`M-o`).
    #[serde(default)]
    pub all: bool,
}

/// Result returned by the `server.open` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerOpenResult {
    /// Resulting state of the target server (or summary state when
    /// `all` was requested).
    pub state: String,
    /// Resulting `(sid, state)` pairs for all affected servers.
    #[serde(default)]
    pub rows: Vec<(i64, String)>,
    /// Singleflight background probe job IDs dispatched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub jobs: Vec<u64>,
}

/// Parameters for the `server.close` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ServerCloseParams {
    /// Optional numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Close all non-local servers when `true` (`M-c`).
    #[serde(default)]
    pub all: bool,
    /// Deny the target server (`D`) so it will not be opened until
    /// explicitly opened or denials are cleared.
    #[serde(default)]
    pub deny: bool,
    /// Clear `denied` status across all denied servers (`R`),
    /// returning them to `closed`.
    #[serde(default)]
    pub remove_denials: bool,
}

/// Result returned by the `server.close` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerCloseResult {
    /// Resulting state of the target server (or summary state).
    pub state: String,
    /// Resulting `(sid, state)` pairs for all affected servers.
    #[serde(default)]
    pub rows: Vec<(i64, String)>,
}

/// Positional column labels returned by `server.browse`.
pub const BROWSE_COLS: [&str; 7] = [
    "name",
    "active_status",
    "low",
    "high",
    "count",
    "level",
    "desc",
];

/// Positional wire tuple for one `server.browse` row matching
/// [`BROWSE_COLS`].
pub type BrowseRowWire = (
    String,
    Option<String>,
    Option<i64>,
    Option<i64>,
    i64,
    i64,
    Option<String>,
);

/// Parameters for the `server.browse` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ServerBrowseParams {
    /// Optional numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional ad-hoc foreign NNTP host (`B`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign_host: Option<String>,
    /// Optional ad-hoc foreign NNTP port (`B`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign_port: Option<u16>,
    /// Optional ad-hoc foreign NNTP TLS mode (`implicit`,
    /// `starttls`, or `none`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreign_tls: Option<String>,
    /// When `foreign_host` is provided, mark newly created foreign
    /// servers ephemeral (`true` by default).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ephemeral: Option<bool>,
    /// Optional case-insensitive substring or wildcard (`*`, `?`)
    /// filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// Zero-based page offset.
    #[serde(default)]
    pub offset: usize,
    /// Maximum rows returned per page (defaults to 500).
    #[serde(default = "default_browse_limit")]
    pub limit: usize,
    /// Force a background `LIST ACTIVE` refresh via singleflight job.
    #[serde(default)]
    pub refresh: bool,
    /// Skip automatic TTL/`always` background revalidation on this
    /// pure local page query.
    #[serde(default)]
    pub no_revalidate: bool,
}

/// Result returned by the `server.browse` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerBrowseResult {
    /// Numeric `server.id` of the browsed server.
    pub sid: i64,
    /// Server name of the browsed server.
    pub server: String,
    /// Column labels matching [`BROWSE_COLS`].
    pub cols: Vec<String>,
    /// Positional browse rows for the requested page.
    pub rows: Vec<BrowseRowWire>,
    /// Total matching groups across all pages.
    pub total: usize,
    /// Zero-based page offset returned.
    pub offset: usize,
    /// Number of groups discovered synchronously (`0` when refresh is
    /// dispatched via background job).
    #[serde(default)]
    pub discovered: usize,
    /// UTC timestamp of the last successful `LIST ACTIVE` refresh.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_fetched: Option<i64>,
    /// Whether this server is an unpromoted ad-hoc foreign server.
    #[serde(default)]
    pub ephemeral: bool,
    /// Singleflight background `server-active` job ID, when running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// Reason when an automatic TTL/`always` refresh was skipped
    /// (for example `"cold_auth"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_skipped: Option<String>,
}

/// Result returned by the `server.reload` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerReloadResult {
    /// Reloaded `config.toml` file path.
    pub config_file: String,
    /// Number of server definitions synced to SQLite.
    pub servers: usize,
}

/// Non-secret server definition parameters for `server.upsert`.
///
/// Passwords are never accepted over IPC; authentication selects a
/// declarative credential provider only.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ServerUpsertParams {
    /// Unique `[servers.<name>]` key.
    pub name: String,
    /// Protocol kind (`nntp`, `imap`, `rss`, `smtp`; default
    /// `nntp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Target hostname or IP literal.
    pub host: String,
    /// Optional TCP port.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Optional TLS mode (`implicit`, `starttls`, `none`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<String>,
    /// Optional compression policy (`auto`, `on`, `off`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compress: Option<String>,
    /// Enforce read-only client safeguards (defaults to `true`).
    #[serde(default = "default_true")]
    pub read_only: bool,
    /// Optional max concurrent connections (`1..=8`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_conns: Option<usize>,
    /// Optional initial overview window (`0` = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overview_depth: Option<u64>,
    /// Optional credential provider (`pass`, `authinfo`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_provider: Option<String>,
    /// Optional authentication trigger mode (`proactive`,
    /// `on-demand`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<String>,
    /// Optional `pass` entry path (never a password).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_entry: Option<String>,
    /// Optional username hint for `pass`/`authinfo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_username: Option<String>,
}

/// Result returned by `server.upsert`, `server.copy`, and
/// `server.yank`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerUpsertResult {
    /// Numeric `server.id` in SQLite.
    pub sid: i64,
    /// Server name.
    pub name: String,
    /// Updated `config.toml` file path.
    pub config_file: String,
}

/// Parameters for the `server.copy` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ServerCopyParams {
    /// Optional source `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<i64>,
    /// Optional source server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Destination server name.
    pub to: String,
}

/// Parameters for the `server.remove` RPC (`k`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ServerRemoveParams {
    /// Optional numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// When `true`, cascade-delete only if the server is still marked
    /// ephemeral with zero kept groups (`level <= 7`).
    #[serde(default)]
    pub if_ephemeral: bool,
}

/// Result returned by the `server.remove` RPC (`k`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerRemoveResult {
    /// Numeric `server.id` of the removed/disabled server.
    pub sid: i64,
    /// Removed server name.
    pub name: String,
    /// Non-secret TOML snippet of the removed server for `y` yank.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_toml: Option<String>,
    /// Whether the SQLite `server` row was deleted (`false` when
    /// preserved in disabled state to protect existing groups).
    pub deleted_row: bool,
}

/// Parameters for the `server.yank` RPC (`y`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerYankParams {
    /// Server name to restore.
    pub name: String,
    /// Non-secret TOML snippet returned by `server.remove`.
    pub toml: String,
}

/// Parameters for the `server.compact` RPC (`z`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ServerCompactParams {
    /// Optional numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Result returned by the `server.compact` RPC (`z`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerCompactResult {
    /// Numeric `server.id`.
    pub sid: i64,
    /// Checkpointed WAL frames reported by SQLite.
    pub pages_checkpointed: i64,
    /// Whether maintenance completed without error.
    pub ok: bool,
}

/// Parameters for the `group.bogus` RPC (`b`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct GroupBogusParams {
    /// Optional numeric `server.id` to scope the check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<i64>,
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

/// Unsolicited `server.state` event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerStateEvent {
    /// Numeric `server.id`.
    pub sid: i64,
    /// New server state (`opening`, `opened`, `closed`, `denied`,
    /// `offline`, `error`).
    pub state: String,
    /// Updated total known group count when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub groups: Option<i64>,
    /// Updated capability JSON snapshot when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caps: Option<Value>,
    /// Updated `active_fetched` UTC timestamp when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_fetched: Option<i64>,
    /// Optional error detail when `state == "error"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Unsolicited `group.descriptions` event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupDescriptionsEvent {
    /// Owning numeric `server.id`.
    pub sid: i64,
    /// Updated `[gid, description, desc_fetched]` tuples.
    pub rows: Vec<(i64, Option<String>, Option<i64>)>,
    /// True when more descriptions were updated than included inline.
    #[serde(default)]
    pub truncated: bool,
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
    /// Job category (`sync`, `backfill`, `server-open`,
    /// `server-active`, `group-describe`, ...).
    pub kind: String,
    /// Lifecycle state (`queued`, `running`, `done`, `failed`,
    /// `cancelled`).
    pub state: String,
    /// Optional owning numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sid: Option<i64>,
    /// Optional completion item count (groups, rows, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// Optional error message when `state == "failed"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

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
    #[serde(alias = "unread-first")]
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
pub struct ViewOpenParams {
    /// Target numeric `group_info.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<i64>,
    /// Target server name when opening by name (Browse or `G M`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Target numeric `server.id` when opening by name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    /// Target newsgroup name when opening by `(server, group_name)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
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
    pub gid: i64,
    /// Newsgroup name.
    pub group: String,
    /// Owning server name.
    pub server: String,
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
}

/// Parameters for `view.window`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Matched `aid`, or `None` when no matching row exists.
    pub aid: Option<i64>,
    /// Zero-based snapshot index of `aid`, if found.
    pub index: Option<usize>,
    /// Whether navigation wrapped around the snapshot boundary.
    pub wrapped: bool,
}

/// Parameters for `view.close`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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

/// Unsolicited `view.grew` event broadcast when background sync
/// produces a newer snapshot for an open Summary view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ViewGrewEvent {
    /// Target view handle.
    pub view: u64,
    /// New snapshot version ready for adoption.
    pub snap_next: u64,
    /// Net newly arrived article count relative to the prior
    /// snapshot.
    pub pending: usize,
}

/// Process/Prefix target selector aligned with Gnus
/// `gnus-summary-work-articles` priority (`n` > `region` > `process`
/// > `current`, or explicit `aids`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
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
    /// Explicit list of target `aid`s (CLI or pre-resolved batch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aids: Option<Vec<i64>>,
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
pub struct MarksApplyParams {
    /// Target group ID (optional when `view` is provided).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<i64>,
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
}

/// Result returned by `marks.apply`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarksApplyResult {
    /// Updated unread count for the primary group.
    pub unread: i64,
    /// Resolved `aid`s mutated in the primary group.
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
pub struct ViewThreadParams {
    /// Target Summary view handle.
    pub view: u64,
    /// Threading or structural navigation operation.
    pub op: ViewThreadOpWire,
    /// Current anchor `aid` (required for subthread and relative
    /// navigation operations).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aid: Option<i64>,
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
    /// (`nnus-thread-hide-killed`, default `true`).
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
    /// Target or resulting anchor `aid` (moved-to row for nav, next
    /// unread for `kill` with killed/expirable, or current anchor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aid: Option<i64>,
    /// Zero-based snapshot index of `aid`, if present.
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

/// Parameters for `article.persist` (`*`) and `article.unpersist`
/// (`M-*`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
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
    pub aids: Vec<i64>,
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
    /// Group names explicitly assigned to this category.
    #[serde(default)]
    pub groups: Vec<String>,
}

/// Parameters for `agent.policy`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    pub sid: Option<i64>,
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
    pub groups: Vec<i64>,
    /// Optional explicit group names for `category-upsert`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_names: Option<Vec<String>>,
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
    pub sid: Option<i64>,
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
pub struct AgentFetchParams {
    /// Fetch all Agent-covered online servers (`J s` in Group).
    #[serde(default)]
    pub session: bool,
    /// Explicit group IDs (`J u` in Group, `J S` in Summary).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<i64>,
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
}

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
    pub gid: i64,
    /// Display name for the search view.
    pub group: String,
    /// Server label (`"search"` or `"local"`).
    pub server: String,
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
    /// Matched `aid`s (populated when `within_view` is set).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aids: Vec<i64>,
}

/// Parameters for the `search.save` RPC (`G g`, `C-c C-p`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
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
    pub gid: i64,
    /// Saved search group name.
    pub name: String,
    /// Owning server name (`"local"`).
    pub server: String,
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

const fn default_browse_limit() -> usize {
    500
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

const fn default_refer_depth() -> i32 {
    1
}

const fn default_refer_limit() -> usize {
    500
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

        let sb: ServerBrowseParams =
            serde_json::from_str(r#"{"sid":2}"#)
                .map_err(|e| e.to_string())?;
        assert_eq!(sb.sid, Some(2));
        assert_eq!(sb.offset, 0);
        assert_eq!(sb.limit, 500);
        assert!(!sb.refresh);

        let sc: ServerCloseParams =
            serde_json::from_str(r#"{"sid":2,"deny":true}"#)
                .map_err(|e| e.to_string())?;
        assert!(sc.deny);
        assert!(!sc.all);
        assert!(!sc.remove_denials);

        let su: ServerUpsertParams = serde_json::from_str(
            r#"{"name":"gmane","host":"news.gmane.io"}"#,
        )
        .map_err(|e| e.to_string())?;
        assert!(su.read_only);
        assert_eq!(su.host, "news.gmane.io");

        let vo: ViewOpenParams =
            serde_json::from_str(r#"{"group":3}"#)
                .map_err(|e| e.to_string())?;
        assert_eq!(vo.group, Some(3));
        assert_eq!(vo.mode, ViewModeWire::Threaded);
        assert_eq!(vo.sort, ViewSortWire::Activity);
        assert!(!vo.all);
        assert!(!vo.ephemeral);
        assert!(vo.auto_sync);

        let vw: ViewWindowParams = serde_json::from_str(
            r#"{"view":7,"snap":1,"at":"unread-first"}"#,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(vw.at, ViewAnchorAtWire::FirstUnread);
        assert_eq!(vw.before, 10);
        assert_eq!(vw.after, 60);

        let vn: ViewNextParams = serde_json::from_str(
            r#"{"view":7,"from":42,"dir":-1,"pred":"unseen","n":2}"#,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(vn.dir, -1);
        assert_eq!(vn.pred, ViewNextPredWire::Unseen);
        assert_eq!(vn.n, 2);

        let vc: ViewCloseParams =
            serde_json::from_str(r#"{"view":7}"#)
                .map_err(|e| e.to_string())?;
        assert!(vc.merge_seen);

        let ar: ArticleReferParams =
            serde_json::from_str(r#"{"aid":42,"mode":"thread"}"#)
                .map_err(|e| e.to_string())?;
        assert_eq!(ar.mode, ArticleReferModeWire::Thread);
        assert_eq!(ar.depth, 1);
        assert_eq!(ar.limit, 500);
        assert!(!ar.server_wide);

        let vlp: ViewLimitPushParams = serde_json::from_str(
            r#"{"view":7,"op":"author","pattern":"alice"}"#,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(vlp.op, ViewLimitOpWire::Author);
        assert!(vlp.case_fold);
        assert!(!vlp.exclude);
        assert!(vlp.sync_remote);

        let pop: ViewLimitPopParams =
            serde_json::from_str(r#"{"view":7}"#)
                .map_err(|e| e.to_string())?;
        assert!(!pop.all);

        let excl: MarkScopeWire =
            serde_json::from_str(r#""excluded""#)
                .map_err(|e| e.to_string())?;
        assert_eq!(excl, MarkScopeWire::Excluded);

        let vt: ViewThreadParams = serde_json::from_str(
            r#"{"view":7,"op":"kill","aid":42}"#,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(vt.op, ViewThreadOpWire::Kill);
        assert_eq!(vt.n, 1);
        assert_eq!(vt.mark, ViewThreadKillMarkWire::Killed);
        assert!(vt.hide_killed);

        let vs: ViewSortParams = serde_json::from_str(
            r#"{"view":7,"by":"most-recent-date","reverse":true}"#,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(vs.by, ViewSortByWire::MostRecentDate);
        assert!(vs.reverse);
        assert!(vs.case_fold);
        Ok(())
    }
}
