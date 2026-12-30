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

//! Background `sync_oplog` write-back worker for `nnusd`.
//!
//! Wakes immediately whenever user mark mutations, catch-ups, article
//! transfers/deletions, or mail expiry enqueue rows into
//! `sync_oplog`, plus runs a periodic retry sweep every 30 seconds
//! for transient IMAP disconnects.  Respects global `unplugged` mode
//! (`J j`) for IMAP while letting local Maildir folders drain
//! continuously.

use std::sync::Arc;
use std::time::Duration;

use nnus_core::{GroupId, now_unix_secs};
use nnus_sync::{OplogDrainReport, drain_group_oplog};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::state::DaemonState;

const OPLOG_RETRY_POLL_SECS: u64 = 30;
const OPLOG_DONE_RETENTION_SECS: i64 = 86_400;

/// Spawn the background `sync_oplog` drainer task tied to
/// `shutdown_rx`.
pub(crate) fn spawn_oplog_worker(
    state: Arc<DaemonState>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        // Trigger an initial pass on daemon startup if a database
        // already exists (e.g. draining rows recovered from crash).
        if state.db_path().exists() {
            let _ = drain_oplog_for_daemon(&state, None).await;
        }

        let mut ticker = tokio::time::interval(Duration::from_secs(
            OPLOG_RETRY_POLL_SECS,
        ));
        ticker.set_missed_tick_behavior(
            tokio::time::MissedTickBehavior::Skip,
        );
        // Consume immediate first tick.
        ticker.tick().await;

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                () = state.workers.oplog_wakeup.notified() => {}
                _ = ticker.tick() => {}
            }
            if *shutdown_rx.borrow() {
                break;
            }
            if !state.db_path().exists() {
                continue;
            }
            match drain_oplog_for_daemon(&state, None).await {
                Ok(rep)
                    if rep.rows_completed > 0
                        || rep.rows_conflict > 0
                        || rep.rows_failed > 0 =>
                {
                    debug!(
                        groups = rep.groups_processed,
                        done = rep.rows_completed,
                        conflict = rep.rows_conflict,
                        failed = rep.rows_failed,
                        deferred = rep.rows_deferred,
                        "sync_oplog drain pass finished"
                    );
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(error = %err, "sync_oplog drain failed");
                }
            }
        }
    })
}

/// Drain pending `sync_oplog` rows for `group_filter` (or all
/// pending groups when `None`), honoring per-server offline/denied
/// status and global `unplugged` mode for IMAP.
pub(crate) async fn drain_oplog_for_daemon(
    state: &Arc<DaemonState>,
    group_filter: Option<GroupId>,
) -> Result<OplogDrainReport, String> {
    let _drain_guard = state.workers.oplog_drain_lock.lock().await;
    let writer = state.shared_writer().await?;
    let reader_pool = state.store.reader_pool().clone();

    let groups: Vec<GroupId> = match group_filter {
        Some(gid) => vec![gid],
        None => {
            let rp = reader_pool.clone();
            tokio::task::spawn_blocking(move || {
                rp.with_reader(
                    nnus_store::StoreReader::oplog_pending_groups,
                )
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?
        }
    };

    let mut total = OplogDrainReport::default();
    for gid in groups {
        let rp = reader_pool.clone();
        let meta_opt = tokio::task::spawn_blocking(move || {
            rp.with_reader(|r| r.group_view_meta(gid))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

        if let Some(ref meta) = meta_opt
            && state.is_server_blocked_for_kind(
                meta.server_id.get(),
                &meta.server_kind,
                meta.server_state,
            )
        {
            total.rows_deferred += 1;
            continue;
        }

        let rep = drain_group_oplog(
            state.nntp(),
            &writer,
            &reader_pool,
            gid,
        )
        .await
        .map_err(|e| e.to_string())?;
        if rep.rows_completed > 0
            || rep.rows_conflict > 0
            || rep.rows_failed > 0
        {
            state.emit_counts_for_groups(&[gid.get()], true).await;
        }
        total.groups_processed += rep.groups_processed;
        total.rows_completed += rep.rows_completed;
        total.rows_conflict += rep.rows_conflict;
        total.rows_failed += rep.rows_failed;
        total.rows_deferred += rep.rows_deferred;
    }

    if total.rows_completed > 0 {
        let cutoff =
            now_unix_secs().saturating_sub(OPLOG_DONE_RETENTION_SECS);
        let w = writer.clone();
        let _ = tokio::task::spawn_blocking(move || {
            w.prune_done_oplog(cutoff)
        })
        .await;
    }

    Ok(total)
}
