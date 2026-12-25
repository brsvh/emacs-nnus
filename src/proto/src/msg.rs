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

//! Wire envelope and M1 handshake/ping payload schemas.

use serde::{Deserialize, Serialize};
use serde_json::Value;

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

/// Parameters for the `article.get` RPC (§5.2).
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

/// Wire descriptor for one decoded article part (§5.2).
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

/// Result returned by the `article.get` RPC (§5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleGetResult {
    /// Article identifier.
    pub aid: i64,
    /// Storage residency state (`2` cached, `3` archived/pinned).
    pub state: i64,
    /// 8-bit `message.mime_class` bitmask.
    pub mime_class: u32,
    /// Ordered UTF-8 decoded display headers `[name, value]`.
    pub headers: Vec<[String; 2]>,
    /// Structured decoded parts.
    pub parts: Vec<ArticlePartWire>,
    /// Cryptographic verification/decryption metadata (populated in
    /// M18).
    #[serde(default)]
    pub crypto: Vec<Value>,
    /// Thread ancestry metadata.
    pub thread: ArticleThreadWire,
}

/// Parameters for the `article.raw` RPC (§5.2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleRawParams {
    /// Target article identifier.
    pub aid: i64,
}

/// Result returned by the `article.raw` RPC (§5.2).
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
}
