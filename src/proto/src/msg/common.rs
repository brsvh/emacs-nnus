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

//! Wire error codes, RPC envelopes, and shared serde defaults.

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

pub(super) fn default_empty_object() -> Value {
    Value::Object(serde_json::Map::new())
}

pub(super) const fn default_true() -> bool {
    true
}

pub(super) const fn is_false(value: &bool) -> bool {
    !*value
}

pub(super) fn deserialize_explicit_option<'de, D, T>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}
