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

//! Asynchronous Maildir `sync_oplog` drainer executing bounded
//! micro-batches on `spawn_blocking` so concurrent foreground UDS
//! queries never experience head-of-line blocking even during
//! 10,000-message bulk `rename(2)` operations.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use nnus_core::{Epoch, GroupId, now_unix_secs};
use nnus_maildir::{
    MaildirError, MaildirFlags, MaildirSubdir, expunge_trashed,
    parse_filename, rename_same_folder, stat_folder_mtimes,
    unlink_entry,
};
use nnus_store::{
    GroupViewMeta, MaildirEntryRow, MaildirWritebackRename,
    OplogCompletion, OplogOp, OplogRow, OplogState, StoreReaderPool,
    StoreWriter,
};

use super::{
    FLAG_FLAGGED, FLAG_PASSED, FLAG_REPLIED, FLAG_SEEN, FLAG_TRASHED,
    OplogDrainReport, OplogExpungeArg, coalesce_flag_run,
    retry_or_fail_completions,
};
use crate::SyncError;
use crate::body::BodyResolver;
use crate::maildir::resolve_maildir_server;
use crate::nntp::NntpRuntime;

/// Micro-batch size for Maildir `rename(2)` / `unlink(2)` loops.
///
/// Small enough that each `spawn_blocking` slice and its trailing
/// SQLite `StoreWriter` commit completes in single-digit
/// milliseconds, keeping foreground UDS queries well under 10 ms P99
/// during 10,000-message catch-up drains.
const MAILDIR_OPLOG_MICRO_BATCH: usize = 200;

/// Drain all pending `sync_oplog` micro-batches for one writable
/// Maildir folder.
pub(super) async fn drain_maildir_group(
    runtime: &NntpRuntime,
    writer: &StoreWriter,
    reader_pool: &StoreReaderPool,
    meta: &GroupViewMeta,
) -> Result<OplogDrainReport, SyncError> {
    let resolved = resolve_maildir_server(
        runtime,
        &meta.server_name,
        Some(&meta.server_config),
    )?;
    if resolved.read_only {
        return fail_readonly_maildir_rows(writer, meta.group_id)
            .await;
    }

    let folder_path =
        resolve_group_folder_path(reader_pool, meta).await?;
    let mut report = OplogDrainReport::default();

    loop {
        let w = writer.clone();
        let gid = meta.group_id;
        let rows = tokio::task::spawn_blocking(move || {
            w.claim_pending_oplog(gid, MAILDIR_OPLOG_MICRO_BATCH)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;
        if rows.is_empty() {
            break;
        }
        report.groups_processed = 1;

        let batch_len = rows.len();
        let pool = reader_pool.clone();
        let w2 = writer.clone();
        let fpath = folder_path.clone();
        let slice_rep = tokio::task::spawn_blocking(move || {
            run_maildir_micro_batch(&pool, &w2, gid, &fpath, rows)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

        report.rows_completed += slice_rep.rows_completed;
        report.rows_conflict += slice_rep.rows_conflict;
        report.rows_failed += slice_rep.rows_failed;
        report.rows_deferred += slice_rep.rows_deferred;

        // Yield cooperatively between micro-batches so Tokio reactor
        // and foreground UDS tasks get immediate scheduling priority.
        tokio::task::yield_now().await;

        if batch_len < MAILDIR_OPLOG_MICRO_BATCH {
            break;
        }
    }

    Ok(report)
}

async fn fail_readonly_maildir_rows(
    writer: &StoreWriter,
    group_id: GroupId,
) -> Result<OplogDrainReport, SyncError> {
    let w = writer.clone();
    let rows = tokio::task::spawn_blocking(move || {
        w.claim_pending_oplog(group_id, MAILDIR_OPLOG_MICRO_BATCH)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;
    if rows.is_empty() {
        return Ok(OplogDrainReport::default());
    }
    let completions: Vec<OplogCompletion> = rows
        .iter()
        .map(|r| OplogCompletion {
            seq: r.seq,
            state: OplogState::Failed,
            error: Some("server is configured read_only".to_owned()),
            increment_tries: true,
        })
        .collect();
    let failed = completions.len();
    let w2 = writer.clone();
    tokio::task::spawn_blocking(move || {
        w2.complete_oplog_batch(completions)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;
    Ok(OplogDrainReport {
        groups_processed: 1,
        rows_failed: failed,
        ..OplogDrainReport::default()
    })
}

async fn resolve_group_folder_path(
    reader_pool: &StoreReaderPool,
    meta: &GroupViewMeta,
) -> Result<PathBuf, SyncError> {
    let pool = reader_pool.clone();
    let gid = meta.group_id;
    let cfg_json = meta.server_config.clone();
    tokio::task::spawn_blocking(move || {
        pool.try_with_reader(|r| {
            let rel = r
                .maildir_folder_state(gid)?
                .map(|s| s.rel_path)
                .unwrap_or_else(|| ".".to_owned());
            BodyResolver::resolve_maildir_folder_path(&cfg_json, &rel)
                .ok_or_else(|| {
                    SyncError::InvalidArg(format!(
                        "cannot resolve maildir folder for group {}",
                        gid.get()
                    ))
                })
        })
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

fn run_maildir_micro_batch(
    reader_pool: &StoreReaderPool,
    writer: &StoreWriter,
    group_id: GroupId,
    folder_path: &Path,
    rows: Vec<OplogRow>,
) -> Result<OplogDrainReport, SyncError> {
    let mut report = OplogDrainReport::default();
    let mut completions = Vec::with_capacity(rows.len());
    let mut renames: Vec<MaildirWritebackRename> = Vec::new();
    let mut removed_artnums: Vec<u32> = Vec::new();
    let mut touched_disk = false;

    // Cache live `maildir_entry` rows referenced by this micro-batch.
    let mut entries_map: HashMap<(i64, u32), MaildirEntryRow> =
        HashMap::new();
    reader_pool.with_reader(|r| {
        for row in &rows {
            if row.artnum == 0 {
                continue;
            }
            let key = (row.epoch.get(), row.artnum);
            if entries_map.contains_key(&key) {
                continue;
            }
            if let Some(entry) = r.maildir_entry_for_artnum(
                group_id, row.epoch, row.artnum,
            )? {
                entries_map.insert(key, entry);
            }
        }
        Ok(())
    })?;

    let mut idx = 0usize;
    while idx < rows.len() {
        if matches!(
            rows[idx].op,
            OplogOp::AddFlags | OplogOp::RemoveFlags
        ) {
            let start = idx;
            while idx < rows.len()
                && matches!(
                    rows[idx].op,
                    OplogOp::AddFlags | OplogOp::RemoveFlags
                )
            {
                idx += 1;
            }
            let coalesced = coalesce_flag_run(&rows[start..idx]);
            for ((ep, artnum), delta) in coalesced {
                let Some(entry) = entries_map.get_mut(&(ep, artnum))
                else {
                    // Entry was already removed or deleted locally.
                    for seq in delta.seqs {
                        report.rows_completed += 1;
                        completions.push(OplogCompletion {
                            seq,
                            state: OplogState::Done,
                            error: None,
                            increment_tries: false,
                        });
                    }
                    continue;
                };
                let Some(subdir) =
                    MaildirSubdir::from_str_subdir(&entry.subdir)
                else {
                    for seq in delta.seqs {
                        report.rows_failed += 1;
                        completions.push(OplogCompletion {
                            seq,
                            state: OplogState::Failed,
                            error: Some(format!(
                                "invalid subdir '{}'",
                                entry.subdir
                            )),
                            increment_tries: true,
                        });
                    }
                    continue;
                };

                let mut want =
                    MaildirFlags::parse_str(&entry.disk_flags);
                apply_mask_to_maildir_flags(
                    &mut want,
                    delta.add_mask,
                    delta.rem_mask,
                );
                match rename_same_folder(
                    folder_path,
                    subdir,
                    &entry.filename,
                    &entry.base_prefix,
                    &want,
                ) {
                    Ok(written) => {
                        touched_disk = true;
                        entry.subdir =
                            written.subdir.as_str().to_owned();
                        entry.filename = written.filename.clone();
                        entry.base_prefix =
                            written.base_prefix.clone();
                        entry.uid = written
                            .uid
                            .and_then(|u| i64::try_from(u).ok());
                        entry.disk_flags = written.disk_flags.clone();
                        entry.mtime_ns = written.mtime_ns;
                        renames.push(MaildirWritebackRename {
                            artnum,
                            subdir: entry.subdir.clone(),
                            filename: written.filename,
                            base_prefix: written.base_prefix,
                            uid: entry.uid,
                            disk_flags: written.disk_flags,
                            mtime_ns: written.mtime_ns,
                        });
                        for seq in delta.seqs {
                            report.rows_completed += 1;
                            completions.push(OplogCompletion {
                                seq,
                                state: OplogState::Done,
                                error: None,
                                increment_tries: false,
                            });
                        }
                    }
                    Err(MaildirError::EntryNotFound { .. }) => {
                        // Vanished externally on disk: clean up row.
                        removed_artnums.push(artnum);
                        for seq in delta.seqs {
                            report.rows_completed += 1;
                            completions.push(OplogCompletion {
                                seq,
                                state: OplogState::Done,
                                error: None,
                                increment_tries: false,
                            });
                        }
                    }
                    Err(err) => {
                        let msg = err.to_string();
                        for seq in delta.seqs {
                            report.rows_failed += 1;
                            completions.push(OplogCompletion {
                                seq,
                                state: OplogState::Failed,
                                error: Some(msg.clone()),
                                increment_tries: true,
                            });
                        }
                    }
                }
            }
            continue;
        }

        let row = &rows[idx];
        idx += 1;
        match row.op {
            OplogOp::Expunge => {
                if row.artnum == 0 {
                    match expunge_trashed(folder_path) {
                        Ok(_) => {
                            touched_disk = true;
                            report.rows_completed += 1;
                            completions.push(OplogCompletion {
                                seq: row.seq,
                                state: OplogState::Done,
                                error: None,
                                increment_tries: false,
                            });
                        }
                        Err(err) => {
                            let (c, f, d) = retry_or_fail_completions(
                                std::slice::from_ref(row),
                                &err.to_string(),
                            );
                            report.rows_failed += f;
                            report.rows_deferred += d;
                            completions.extend(c);
                        }
                    }
                } else {
                    let arg: OplogExpungeArg = serde_json::from_str(
                        row.arg.as_deref().unwrap_or("{}"),
                    )
                    .unwrap_or_default();
                    let entry_opt = entries_map
                        .get(&(row.epoch.get(), row.artnum));
                    let subdir_str = arg
                        .subdir
                        .as_deref()
                        .or_else(|| {
                            entry_opt.map(|e| e.subdir.as_str())
                        })
                        .unwrap_or("cur");
                    let filename = arg
                        .filename
                        .as_deref()
                        .or_else(|| {
                            entry_opt.map(|e| e.filename.as_str())
                        })
                        .unwrap_or("");
                    let base_prefix = arg
                        .base_prefix
                        .as_deref()
                        .or_else(|| {
                            entry_opt.map(|e| e.base_prefix.as_str())
                        })
                        .unwrap_or("");

                    if base_prefix.is_empty() {
                        report.rows_completed += 1;
                        completions.push(OplogCompletion {
                            seq: row.seq,
                            state: OplogState::Done,
                            error: None,
                            increment_tries: false,
                        });
                        continue;
                    }
                    let subdir =
                        MaildirSubdir::from_str_subdir(subdir_str)
                            .unwrap_or(MaildirSubdir::Cur);

                    let op_res: Result<(), MaildirError> = if arg.mode
                        == "unlink"
                    {
                        unlink_entry(
                            folder_path,
                            subdir,
                            filename,
                            base_prefix,
                        )
                        .map(|_| ())
                    } else {
                        let mut want = entry_opt.map_or_else(
                            || {
                                parse_filename(filename)
                                    .map(|p| p.flags)
                                    .unwrap_or_default()
                            },
                            |e| {
                                MaildirFlags::parse_str(&e.disk_flags)
                            },
                        );
                        want.trashed = true;
                        rename_same_folder(
                            folder_path,
                            subdir,
                            filename,
                            base_prefix,
                            &want,
                        )
                        .map(|_| ())
                    };
                    match op_res {
                        Ok(())
                        | Err(MaildirError::EntryNotFound {
                            ..
                        }) => {
                            touched_disk = true;
                            report.rows_completed += 1;
                            completions.push(OplogCompletion {
                                seq: row.seq,
                                state: OplogState::Done,
                                error: None,
                                increment_tries: false,
                            });
                        }
                        Err(err) => {
                            let (c, f, d) = retry_or_fail_completions(
                                std::slice::from_ref(row),
                                &err.to_string(),
                            );
                            report.rows_failed += f;
                            report.rows_deferred += d;
                            completions.extend(c);
                        }
                    }
                }
            }
            _ => {
                // Move/Copy on Maildir already deliver atomically in
                // the transfer handler; mark any stray row done.
                report.rows_completed += 1;
                completions.push(OplogCompletion {
                    seq: row.seq,
                    state: OplogState::Done,
                    error: None,
                    increment_tries: false,
                });
            }
        }
    }

    let (cur_ns, new_ns) = if touched_disk {
        stat_folder_mtimes(folder_path)
            .map(|m| (m.cur_mtime_ns, m.new_mtime_ns))
            .unwrap_or((0, 0))
    } else {
        (0, 0)
    };

    writer.complete_oplog_batch(completions)?;
    if !renames.is_empty()
        || !removed_artnums.is_empty()
        || touched_disk
    {
        writer.commit_maildir_writeback(
            group_id,
            Epoch::new(0),
            renames,
            removed_artnums,
            cur_ns,
            new_ns,
            now_unix_secs(),
        )?;
    }
    Ok(report)
}

fn apply_mask_to_maildir_flags(
    flags: &mut MaildirFlags,
    add_mask: u8,
    rem_mask: u8,
) {
    if (add_mask & FLAG_SEEN) != 0 {
        flags.seen = true;
    }
    if (rem_mask & FLAG_SEEN) != 0 {
        flags.seen = false;
    }
    if (add_mask & FLAG_FLAGGED) != 0 {
        flags.flagged = true;
    }
    if (rem_mask & FLAG_FLAGGED) != 0 {
        flags.flagged = false;
    }
    if (add_mask & FLAG_REPLIED) != 0 {
        flags.replied = true;
    }
    if (rem_mask & FLAG_REPLIED) != 0 {
        flags.replied = false;
    }
    if (add_mask & FLAG_PASSED) != 0 {
        flags.passed = true;
    }
    if (rem_mask & FLAG_PASSED) != 0 {
        flags.passed = false;
    }
    if (add_mask & FLAG_TRASHED) != 0 {
        flags.trashed = true;
    }
    if (rem_mask & FLAG_TRASHED) != 0 {
        flags.trashed = false;
    }
}
