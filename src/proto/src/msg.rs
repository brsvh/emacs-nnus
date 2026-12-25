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
