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

//! Unsolicited daemon event payloads.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::article::ArticleReferModeWire;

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
    /// Resolved or newly referred article IDs.
    #[serde(default)]
    pub article_ids: Vec<i64>,
    /// Primary landing article ID (for `parent` and `mid` modes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_article_id: Option<i64>,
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

/// Unsolicited `server.state` event payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerStateEvent {
    /// Numeric `server.id`.
    pub server_id: i64,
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
    pub server_id: i64,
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
    pub server_id: Option<i64>,
    /// Optional completion item count (groups, rows, etc.).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count: Option<u64>,
    /// Optional error message when `state == "failed"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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
