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

//! Durable `sync_oplog` operation kinds, lifecycle states, and
//! writable-server mark-to-flag helpers.

use nnus_core::{Aid, Epoch, GroupId};
use serde::{Deserialize, Serialize};

use crate::marks::ArticleMark;

/// Durable write-back operation kind stored in `sync_oplog.op`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[repr(i64)]
pub enum OplogOp {
    /// Add one or more canonical flags (`arg` contains chars from
    /// `SFRPT`).
    AddFlags = 1,
    /// Remove one or more canonical flags (`arg` contains chars from
    /// `SFRPT`).
    RemoveFlags = 2,
    /// Move message to another group/folder (`arg` is JSON payload).
    Move = 3,
    /// Copy message to another group/folder (`arg` is JSON payload).
    Copy = 4,
    /// Delete/expunge a message (`artnum > 0`) or folder
    /// (`artnum = 0`).
    Expunge = 5,
    /// Add custom IMAP keyword (`arg` is keyword name).
    AddKeyword = 6,
    /// Remove custom IMAP keyword (`arg` is keyword name).
    RemoveKeyword = 7,
}

impl OplogOp {
    /// Convert to SQLite integer discriminant (`1..=7`).
    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self as i64
    }

    /// Decode a SQLite integer discriminant into [`OplogOp`].
    #[must_use]
    pub const fn from_i64(val: i64) -> Option<Self> {
        match val {
            1 => Some(Self::AddFlags),
            2 => Some(Self::RemoveFlags),
            3 => Some(Self::Move),
            4 => Some(Self::Copy),
            5 => Some(Self::Expunge),
            6 => Some(Self::AddKeyword),
            7 => Some(Self::RemoveKeyword),
            _ => None,
        }
    }

    /// Return a stable lowercase diagnostic label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AddFlags => "add_flags",
            Self::RemoveFlags => "remove_flags",
            Self::Move => "move",
            Self::Copy => "copy",
            Self::Expunge => "expunge",
            Self::AddKeyword => "add_keyword",
            Self::RemoveKeyword => "remove_keyword",
        }
    }
}

/// Lifecycle state stored in `sync_oplog.state`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[repr(i64)]
pub enum OplogState {
    /// Queued and awaiting background replay (`0`).
    Pending = 0,
    /// Claimed by an active write-back worker (`1`).
    InFlight = 1,
    /// Successfully replayed to the upstream backend (`2`).
    Done = 2,
    /// Replayed after resolving a `CONDSTORE` `[MODIFIED]` conflict
    /// (`3`).
    Conflict = 3,
    /// Permanently failed after exhausting retries or hard error
    /// (`4`).
    Failed = 4,
}

impl OplogState {
    /// Convert to SQLite integer discriminant (`0..=4`).
    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self as i64
    }

    /// Decode a SQLite integer discriminant into [`OplogState`].
    #[must_use]
    pub const fn from_i64(val: i64) -> Option<Self> {
        match val {
            0 => Some(Self::Pending),
            1 => Some(Self::InFlight),
            2 => Some(Self::Done),
            3 => Some(Self::Conflict),
            4 => Some(Self::Failed),
            _ => None,
        }
    }

    /// Return a stable lowercase diagnostic label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InFlight => "inflight",
            Self::Done => "done",
            Self::Conflict => "conflict",
            Self::Failed => "failed",
        }
    }
}

/// Input descriptor for appending one row to `sync_oplog`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOplogEntry {
    /// Owning group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Active group epoch (`UIDVALIDITY` for IMAP, `0` for Maildir).
    pub epoch: Epoch,
    /// Target article number / IMAP UID (`0` for folder-wide
    /// expunge).
    pub artnum: u32,
    /// Write-back operation kind.
    pub op: OplogOp,
    /// Optional operation argument (flags, keyword, or JSON).
    pub arg: Option<String>,
    /// Optional IMAP `HIGHESTMODSEQ` captured when enqueued for
    /// `CONDSTORE` `UNCHANGEDSINCE` conflict detection.
    pub base_modseq: Option<i64>,
}

/// Persisted `sync_oplog` row read from `meta.sqlite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OplogRow {
    /// Monotonic sequence primary key (`sync_oplog.seq`).
    pub seq: i64,
    /// Owning group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Group epoch at enqueue time.
    pub epoch: Epoch,
    /// Target article number / UID (`0` for folder-wide expunge).
    pub artnum: u32,
    /// Operation kind.
    pub op: OplogOp,
    /// Optional operation argument.
    pub arg: Option<String>,
    /// Optional `CONDSTORE` baseline `MODSEQ`.
    pub base_modseq: Option<i64>,
    /// Current lifecycle state.
    pub state: OplogState,
    /// Number of failed/retried replay attempts.
    pub tries: i64,
    /// Unix timestamp (seconds) when enqueued.
    pub created: i64,
    /// Optional diagnostic error or conflict note.
    pub error: Option<String>,
}

/// Outcome applied to one claimed `sync_oplog` row after replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OplogCompletion {
    /// Row sequence identifier (`sync_oplog.seq`).
    pub seq: i64,
    /// Next lifecycle state (`Done`, `Conflict`, `Failed`, or
    /// `Pending` for retry).
    pub state: OplogState,
    /// Optional diagnostic error or conflict description.
    pub error: Option<String>,
    /// Whether to increment `tries` by `1`.
    pub increment_tries: bool,
}

/// Aggregate `sync_oplog` queue counters for diagnostics and CLI.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct OplogStats {
    /// Rows currently in `Pending` (`state = 0`).
    pub pending: usize,
    /// Rows currently in `InFlight` (`state = 1`).
    pub inflight: usize,
    /// Rows currently retained in `Done` (`state = 2`).
    pub done: usize,
    /// Rows resolved with conflict (`state = 3`).
    pub conflict: usize,
    /// Rows permanently failed (`state = 4`).
    pub failed: usize,
    /// Number of distinct groups with `Pending` or `InFlight` rows.
    pub pending_groups: usize,
}

/// Snapshot of user marks carried when moving or copying an article
/// between groups.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArticleTransferMarks {
    /// Article is marked `Read` (`\Seen` / `S`).
    pub read: bool,
    /// Article is marked `Ticked` (`\Flagged` / `F`).
    pub ticked: bool,
    /// Article is marked `Replied` (`\Answered` / `R`).
    pub replied: bool,
    /// Article is marked `Forwarded` (`$Forwarded` / `P`).
    pub forwarded: bool,
    /// Article is marked `Expirable` (`E`).
    pub expirable: bool,
}

/// Candidate `Expirable` (`E`) article eligible for writable-mail
/// expiry (`delete` or archive move).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MailExpiryCandidate {
    /// Global article identifier.
    pub aid: Aid,
    /// Group-scoped article number / IMAP UID.
    pub artnum: u32,
    /// Active group epoch.
    pub epoch: Epoch,
    /// Effective arrival/date timestamp used for wait-day cutoff
    /// (`COALESCE(arrived, date, 0)`).
    pub timestamp: i64,
}

/// Map a user [`ArticleMark`] to its canonical single-character
/// write-back flag code (`S`, `F`, `R`, `P`), if synchronized to
/// writable mail backends.
#[must_use]
pub const fn mark_to_oplog_flag(kind: ArticleMark) -> Option<char> {
    match kind {
        ArticleMark::Read => Some('S'),
        ArticleMark::Ticked => Some('F'),
        ArticleMark::Replied => Some('R'),
        ArticleMark::Forwarded => Some('P'),
        ArticleMark::Dormant
        | ArticleMark::Expirable
        | ArticleMark::Killed
        | ArticleMark::Seen
        | ArticleMark::Saved
        | ArticleMark::Downloadable => None,
    }
}

/// Return `true` when `(server_kind, server_config_json)` identifies
/// a writable backend (`imap` or `maildir`) that participates in
/// `sync_oplog` write-back.
///
/// Matches the per-protocol default: `imap` and `maildir` default to
/// writable unless `"read_only": true` is explicitly stored in
/// `server.config`; `nntp`, `feed`, `smtp`, and `local` never enqueue
/// `sync_oplog` rows.
#[must_use]
pub fn server_is_oplog_writable(
    server_kind: &str,
    server_config_json: &str,
) -> bool {
    if server_kind != "imap" && server_kind != "maildir" {
        return false;
    }
    if let Ok(val) =
        serde_json::from_str::<serde_json::Value>(server_config_json)
        && val.get("read_only").and_then(serde_json::Value::as_bool)
            == Some(true)
    {
        return false;
    }
    true
}
