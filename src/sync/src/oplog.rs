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

//! Unified asynchronous `sync_oplog` write-back drainer for writable
//! IMAP and external Maildir servers.
//!
//! # Concurrency and Non-Blocking Invariants
//!
//! - Coalesces consecutive flag mutations per `(epoch, artnum)`
//!   within each claimed batch so repeated user toggles collapse into
//!   a single upstream `UID STORE` or Maildir `rename(2)`.
//! - IMAP write-back batches identical flag operations across UIDs
//!   using compact RFC 3501 UID ranges and honors `CONDSTORE`
//!   `UNCHANGEDSINCE` conflict resolution (`\Seen` = union;
//!   `\Flagged`/`\Deleted` = server wins).
//! - Maildir write-back executes bounded micro-batches on
//!   `spawn_blocking` and yields between batches so foreground UDS
//!   RPCs never experience head-of-line blocking even during 10,000
//!   bulk `rename(2)` operations.
//! - Offline/disabled IMAP servers retain `Pending` rows untouched
//!   until reconnection or explicit flush (`J Y` / `nnusctl oplog
//!   flush`).

mod imap;
mod maildir;

use std::collections::BTreeMap;

use nnus_core::GroupId;
use nnus_store::{
    OplogCompletion, OplogOp, OplogRow, OplogState,
    SERVER_STATE_DISABLED, SERVER_STATE_OFFLINE, StoreReaderPool,
    StoreWriter,
};
use serde::{Deserialize, Serialize};

use crate::SyncError;
use crate::nntp::NntpRuntime;

/// Maximum retry count before a transient failure is marked
/// `OplogState::Failed`.
pub(crate) const MAX_OPLOG_RETRIES: i64 = 5;

/// Summary returned after draining pending `sync_oplog` batches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct OplogDrainReport {
    /// Distinct groups inspected during this drain pass.
    pub groups_processed: usize,
    /// Rows transitioned to `OplogState::Done`.
    pub rows_completed: usize,
    /// Rows resolved via `CONDSTORE` conflict merge
    /// (`OplogState::Conflict`).
    pub rows_conflict: usize,
    /// Rows marked permanently `OplogState::Failed`.
    pub rows_failed: usize,
    /// Rows left `Pending` (or returned to `Pending`) for retry or
    /// because the server is offline/unplugged.
    pub rows_deferred: usize,
}

impl OplogDrainReport {
    pub(crate) fn merge(&mut self, other: &Self) {
        self.groups_processed += other.groups_processed;
        self.rows_completed += other.rows_completed;
        self.rows_conflict += other.rows_conflict;
        self.rows_failed += other.rows_failed;
        self.rows_deferred += other.rows_deferred;
    }
}

/// JSON argument payload stored in `sync_oplog.arg` for `Move` and
/// `Copy` operations.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OplogTransferArg {
    /// Destination mailbox/folder name.
    pub dst_group: String,
    /// Destination `group_info.id` (when known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dst_gid: Option<i64>,
    /// Global article identifier (`article.id`) used when cross-
    /// server `APPEND` or body lookup is required.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aid: Option<i64>,
    /// True when the operation uploads raw bytes via IMAP `APPEND`
    /// rather than same-server `UID COPY`/`UID MOVE`.
    #[serde(default)]
    pub append: bool,
    /// Initial IMAP/Maildir flags applied during `APPEND`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub flags: String,
}

/// JSON argument payload stored in `sync_oplog.arg` for `Expunge`
/// operations on Maildir or IMAP messages.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OplogExpungeArg {
    /// Deletion mode: `"trash"`, `"unlink"`, or `"uid_expunge"`.
    pub mode: String,
    /// Maildir subdirectory captured at delete time (`"cur"` or
    /// `"new"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subdir: Option<String>,
    /// Maildir filename captured at delete time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filename: Option<String>,
    /// Maildir prefix before `:2,` for lock-free relocation if the
    /// file was renamed before drain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_prefix: Option<String>,
}

/// Canonical flag bitmask shared by IMAP and Maildir coalescers.
pub(crate) const FLAG_SEEN: u8 = 1 << 0;
pub(crate) const FLAG_FLAGGED: u8 = 1 << 1;
pub(crate) const FLAG_REPLIED: u8 = 1 << 2;
pub(crate) const FLAG_PASSED: u8 = 1 << 3;
pub(crate) const FLAG_TRASHED: u8 = 1 << 4;

/// Parse canonical single-char flag codes (`S`, `F`, `R`, `P`, `T`)
/// into a compact bitmask.
#[must_use]
pub(crate) fn parse_oplog_flag_mask(arg: &str) -> u8 {
    let mut mask = 0u8;
    for ch in arg.chars() {
        match ch {
            'S' => mask |= FLAG_SEEN,
            'F' => mask |= FLAG_FLAGGED,
            'R' => mask |= FLAG_REPLIED,
            'P' => mask |= FLAG_PASSED,
            'T' => mask |= FLAG_TRASHED,
            _ => {}
        }
    }
    mask
}

/// Convert canonical single-char flag codes (`S`, `F`, `R`, `P`, `T`)
/// into IMAP flag wire tokens suitable for `APPEND` or `UID STORE`.
#[must_use]
pub(crate) fn parse_oplog_imap_flags(arg: &str) -> Vec<String> {
    let mask = parse_oplog_flag_mask(arg);
    let mut out = Vec::new();
    if (mask & FLAG_SEEN) != 0 {
        out.push("\\Seen".to_owned());
    }
    if (mask & FLAG_FLAGGED) != 0 {
        out.push("\\Flagged".to_owned());
    }
    if (mask & FLAG_REPLIED) != 0 {
        out.push("\\Answered".to_owned());
    }
    if (mask & FLAG_PASSED) != 0 {
        out.push("$Forwarded".to_owned());
    }
    if (mask & FLAG_TRASHED) != 0 {
        out.push("\\Deleted".to_owned());
    }
    out
}

/// Coalesced net flag mutations for one `(epoch, artnum)`.
#[derive(Debug, Clone, Default)]
pub(crate) struct CoalescedFlags {
    pub(crate) add_mask: u8,
    pub(crate) rem_mask: u8,
    pub(crate) min_base_modseq: Option<u64>,
    pub(crate) seqs: Vec<i64>,
}

/// Collapse a contiguous run of `AddFlags`/`RemoveFlags` rows by
/// `(epoch, artnum)`, keeping the net effective add/remove masks and
/// earliest non-zero `base_modseq` per article.
pub(crate) fn coalesce_flag_run(
    rows: &[OplogRow],
) -> BTreeMap<(i64, u32), CoalescedFlags> {
    let mut map: BTreeMap<(i64, u32), CoalescedFlags> =
        BTreeMap::new();
    for row in rows {
        let mask = row
            .arg
            .as_deref()
            .map(parse_oplog_flag_mask)
            .unwrap_or(0);
        let entry =
            map.entry((row.epoch.get(), row.artnum)).or_default();
        entry.seqs.push(row.seq);
        if let Some(bm) =
            row.base_modseq.and_then(|v| u64::try_from(v).ok())
            && bm > 0
        {
            entry.min_base_modseq = Some(
                entry.min_base_modseq.map_or(bm, |cur| cur.min(bm)),
            );
        }
        match row.op {
            OplogOp::AddFlags => {
                entry.add_mask |= mask;
                entry.rem_mask &= !mask;
            }
            OplogOp::RemoveFlags => {
                entry.rem_mask |= mask;
                entry.add_mask &= !mask;
            }
            _ => {}
        }
    }
    map
}

/// Drain all pending `sync_oplog` entries across every writable group
/// (or a single specified `group_filter`).
///
/// # Cancellation
///
/// Cancellation-safe across micro-batches: any rows left `InFlight`
/// on abrupt shutdown are automatically reset to `Pending` on the
/// next [`StoreWriter::open`] crash recovery pass.
///
/// # Errors
///
/// Returns [`SyncError`] only on fatal SQLite reader/writer failure;
/// per-group network or I/O failures are recorded on the affected
/// `sync_oplog` rows without aborting unrelated groups.
pub async fn drain_pending_oplog(
    runtime: &NntpRuntime,
    writer: &StoreWriter,
    reader_pool: &StoreReaderPool,
    group_filter: Option<GroupId>,
) -> Result<OplogDrainReport, SyncError> {
    let groups: Vec<GroupId> = match group_filter {
        Some(gid) => vec![gid],
        None => {
            let pool = reader_pool.clone();
            tokio::task::spawn_blocking(move || {
                pool.with_reader(
                    nnus_store::StoreReader::oplog_pending_groups,
                )
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??
        }
    };

    let mut total = OplogDrainReport::default();
    for gid in groups {
        let rep =
            drain_group_oplog(runtime, writer, reader_pool, gid)
                .await?;
        total.merge(&rep);
    }
    Ok(total)
}

/// Drain pending `sync_oplog` entries for one `group_id`.
///
/// # Cancellation
///
/// Dropping the future aborts remaining micro-batches and discards
/// any in-flight pooled IMAP socket; claimed rows left `InFlight`
/// reset to `Pending` automatically on next startup recovery.
///
/// # Errors
///
/// Returns [`SyncError`] on fatal SQLite error.
pub async fn drain_group_oplog(
    runtime: &NntpRuntime,
    writer: &StoreWriter,
    reader_pool: &StoreReaderPool,
    group_id: GroupId,
) -> Result<OplogDrainReport, SyncError> {
    let meta_opt = {
        let pool = reader_pool.clone();
        tokio::task::spawn_blocking(move || {
            pool.with_reader(|r| r.group_view_meta(group_id))
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??
    };

    let Some(meta) = meta_opt else {
        // Group was deleted; drop orphaned oplog rows cleanly.
        let w = writer.clone();
        let _ = tokio::task::spawn_blocking(move || {
            w.clear_group_oplog(group_id)
        })
        .await;
        return Ok(OplogDrainReport::default());
    };

    match meta.server_kind.as_str() {
        "maildir" => {
            maildir::drain_maildir_group(
                runtime,
                writer,
                reader_pool,
                &meta,
            )
            .await
        }
        "imap" => {
            if meta.server_state == SERVER_STATE_OFFLINE
                || meta.server_state == SERVER_STATE_DISABLED
            {
                let pending = {
                    let pool = reader_pool.clone();
                    tokio::task::spawn_blocking(move || {
                        pool.with_reader(|r| {
                            r.oplog_entries(
                                Some(group_id),
                                Some(OplogState::Pending),
                                10_000,
                            )
                            .map(|v| v.len())
                        })
                    })
                    .await
                    .map_err(|e| SyncError::Task(e.to_string()))??
                };
                return Ok(OplogDrainReport {
                    groups_processed: usize::from(pending > 0),
                    rows_deferred: pending,
                    ..OplogDrainReport::default()
                });
            }
            imap::drain_imap_group(
                runtime,
                writer,
                reader_pool,
                &meta,
            )
            .await
        }
        _ => {
            // Non-writable server kind: mark any stray rows failed.
            let w = writer.clone();
            let claimed = tokio::task::spawn_blocking(move || {
                w.claim_pending_oplog(group_id, 1_000)
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??;
            if claimed.is_empty() {
                return Ok(OplogDrainReport::default());
            }
            let completions: Vec<OplogCompletion> = claimed
                .iter()
                .map(|r| OplogCompletion {
                    seq: r.seq,
                    state: OplogState::Failed,
                    error: Some(format!(
                        "server '{}' does not support write-back",
                        meta.server_kind
                    )),
                    increment_tries: true,
                })
                .collect();
            let failed = completions.len();
            let w2 = writer.clone();
            let _ = tokio::task::spawn_blocking(move || {
                w2.complete_oplog_batch(completions)
            })
            .await;
            Ok(OplogDrainReport {
                groups_processed: 1,
                rows_failed: failed,
                ..OplogDrainReport::default()
            })
        }
    }
}

pub(crate) fn retry_or_fail_completions(
    rows: &[OplogRow],
    err_msg: &str,
) -> (Vec<OplogCompletion>, usize, usize) {
    let mut completions = Vec::with_capacity(rows.len());
    let mut failed = 0usize;
    let mut deferred = 0usize;
    for row in rows {
        let next_tries = row.tries + 1;
        let permanent = next_tries >= MAX_OPLOG_RETRIES;
        let state = if permanent {
            failed += 1;
            OplogState::Failed
        } else {
            deferred += 1;
            OplogState::Pending
        };
        completions.push(OplogCompletion {
            seq: row.seq,
            state,
            error: Some(err_msg.to_owned()),
            increment_tries: true,
        });
    }
    (completions, failed, deferred)
}
