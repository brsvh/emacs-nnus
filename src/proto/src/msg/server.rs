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

//! Server management, browse pagination, and compaction payloads.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::common::default_true;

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
#[serde(deny_unknown_fields)]
pub struct ServerStatusParams {
    /// Optional numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
}

/// Result returned by the `server.status` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerStatusResult {
    /// Numeric `server.id`.
    pub server_id: i64,
    /// Protocol kind (`nntp`, `imap`, `feed`, `smtp`, `local`,
    /// `maildir`).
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
#[serde(deny_unknown_fields)]
pub struct ServerOpenParams {
    /// Optional numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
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
#[serde(deny_unknown_fields)]
pub struct ServerCloseParams {
    /// Optional numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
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
#[serde(deny_unknown_fields)]
pub struct ServerBrowseParams {
    /// Optional numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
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
    pub server_id: i64,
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
#[serde(deny_unknown_fields)]
pub struct ServerUpsertParams {
    /// Unique `[servers.<name>]` key.
    pub name: String,
    /// Protocol kind (`nntp`, `imap`, `feed`, `maildir`, `smtp`;
    /// default `nntp`).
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
    pub server_id: i64,
    /// Server name.
    pub name: String,
    /// Updated `config.toml` file path.
    pub config_file: String,
}

/// Parameters for the `server.copy` RPC.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct ServerCopyParams {
    /// Optional source `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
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
#[serde(deny_unknown_fields)]
pub struct ServerRemoveParams {
    /// Optional numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// When `true`, cascade-delete only if the server is still marked
    /// ephemeral with zero kept groups (`level <= 7`).
    #[serde(default)]
    pub if_ephemeral: bool,
}

/// Result returned by the `server.remove` RPC (`k`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerRemoveResult {
    /// Numeric `server.id` of the removed/disabled server.
    pub server_id: i64,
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
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub struct ServerCompactParams {
    /// Optional numeric `server.id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<i64>,
    /// Optional server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
}

/// Result returned by the `server.compact` RPC (`z`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerCompactResult {
    /// Numeric `server.id`.
    pub server_id: i64,
    /// Checkpointed WAL frames reported by SQLite.
    pub pages_checkpointed: i64,
    /// Whether maintenance completed without error.
    pub ok: bool,
}

const fn default_browse_limit() -> usize {
    500
}
