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

//! Asynchronous IMAP `sync_oplog` drainer with UID-range coalescing,
//! RFC 7162 `CONDSTORE` `UNCHANGEDSINCE` conflict resolution, and
//! `UID MOVE`/`UID COPY`/`APPEND`/`EXPUNGE` execution.

use std::collections::{BTreeMap, HashMap, HashSet};

use nnus_core::{Aid, Epoch, GroupId};
use nnus_imap::{
    ExamineOptions, IMAP_FLAG_ANSWERED, IMAP_FLAG_DELETED,
    IMAP_FLAG_FLAGGED, IMAP_FLAG_SEEN, ImapConn, ImapFlags,
    ReadWrite, StoreFlagAction, format_uid_set,
};
use nnus_store::{
    GroupViewMeta, OplogCompletion, OplogOp, OplogRow, OplogState,
    StoreReaderPool, StoreWriter,
};

use super::{
    CoalescedFlags, FLAG_FLAGGED, FLAG_PASSED, FLAG_REPLIED,
    FLAG_SEEN, FLAG_TRASHED, OplogDrainReport, OplogTransferArg,
    coalesce_flag_run, parse_oplog_imap_flags,
    retry_or_fail_completions,
};
use crate::SyncError;
use crate::body::BodyResolver;
use crate::imap::resolve_imap_server;
use crate::nntp::NntpRuntime;

const IMAP_OPLOG_BATCH: usize = 1_000;

/// Drain pending `sync_oplog` batches for one writable IMAP mailbox.
pub(super) async fn drain_imap_group(
    runtime: &NntpRuntime,
    writer: &StoreWriter,
    reader_pool: &StoreReaderPool,
    meta: &GroupViewMeta,
) -> Result<OplogDrainReport, SyncError> {
    let resolved = resolve_imap_server(
        runtime,
        &meta.server_name,
        Some(&meta.server_config),
    )?;
    if resolved.read_only {
        return fail_readonly_imap_rows(writer, meta.group_id).await;
    }

    let mut report = OplogDrainReport::default();
    let pool = resolved.rw_pool_in(runtime);
    let mut conn_opt = None;
    let mut selected_epoch: Option<u32> = None;
    let mut highest_modseq: Option<u64> = None;

    loop {
        let w = writer.clone();
        let gid = meta.group_id;
        let rows = tokio::task::spawn_blocking(move || {
            w.claim_pending_oplog(gid, IMAP_OPLOG_BATCH)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;
        if rows.is_empty() {
            break;
        }
        report.groups_processed = 1;

        if conn_opt.is_none() {
            match pool.acquire().await {
                Ok(mut c) => {
                    let sel_res = match c.conn_mut() {
                        Some(raw_c) => {
                            raw_c
                                .select(
                                    &meta.group_name,
                                    &ExamineOptions {
                                        condstore: true,
                                        qresync: None,
                                    },
                                )
                                .await
                        }
                        None => Err(
                            nnus_imap::ImapError::ConnectionPoisoned,
                        ),
                    };
                    match sel_res {
                        Ok(sel) => {
                            selected_epoch = Some(sel.uidvalidity);
                            highest_modseq = sel.highest_modseq;
                            conn_opt = Some(c);
                        }
                        Err(err) => {
                            c.discard();
                            let (comps, failed, deferred) =
                                retry_or_fail_completions(
                                    &rows,
                                    &err.to_string(),
                                );
                            report.rows_failed += failed;
                            report.rows_deferred += deferred;
                            let w2 = writer.clone();
                            let _ = tokio::task::spawn_blocking(
                                move || {
                                    w2.complete_oplog_batch(comps)
                                },
                            )
                            .await;
                            break;
                        }
                    }
                }
                Err(err) => {
                    let (comps, failed, deferred) =
                        retry_or_fail_completions(
                            &rows,
                            &err.to_string(),
                        );
                    report.rows_failed += failed;
                    report.rows_deferred += deferred;
                    let w2 = writer.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        w2.complete_oplog_batch(comps)
                    })
                    .await;
                    break;
                }
            }
        }

        let Some(pooled) = conn_opt.as_mut() else {
            break;
        };

        let mut completions: Vec<OplogCompletion> =
            Vec::with_capacity(rows.len());
        let mut sflag_updates: Vec<(u32, i64, Option<u64>)> =
            Vec::new();
        let mut idx = 0usize;
        let mut batch_fatal_err = false;

        while idx < rows.len() {
            let Some(conn) = pooled.conn_mut() else {
                break;
            };
            let is_flag_op = matches!(
                rows[idx].op,
                OplogOp::AddFlags | OplogOp::RemoveFlags
            );
            if is_flag_op {
                let start = idx;
                while idx < rows.len()
                    && matches!(
                        rows[idx].op,
                        OplogOp::AddFlags | OplogOp::RemoveFlags
                    )
                {
                    idx += 1;
                }
                let run = &rows[start..idx];
                match replay_flag_run(
                    conn,
                    selected_epoch,
                    run,
                    &mut highest_modseq,
                    &mut sflag_updates,
                )
                .await
                {
                    Ok(run_out) => {
                        report.rows_completed += run_out.done;
                        report.rows_conflict += run_out.conflict;
                        completions.extend(run_out.completions);
                    }
                    Err(err) => {
                        pooled.discard();
                        batch_fatal_err = true;
                        let (c, f, d) = retry_or_fail_completions(
                            &rows[start..],
                            &err.to_string(),
                        );
                        report.rows_failed += f;
                        report.rows_deferred += d;
                        completions.extend(c);
                        break;
                    }
                }
                continue;
            }

            let row = &rows[idx];
            idx += 1;
            match replay_single_imap_op(
                conn,
                meta,
                reader_pool,
                row,
                &mut highest_modseq,
            )
            .await
            {
                Ok(comp) => {
                    match comp.state {
                        OplogState::Done => {
                            report.rows_completed += 1;
                        }
                        OplogState::Conflict => {
                            report.rows_conflict += 1;
                        }
                        OplogState::Failed => {
                            report.rows_failed += 1;
                        }
                        _ => report.rows_deferred += 1,
                    }
                    completions.push(comp);
                }
                Err(err) => {
                    pooled.discard();
                    batch_fatal_err = true;
                    let (c, f, d) = retry_or_fail_completions(
                        &rows[(idx - 1)..],
                        &err.to_string(),
                    );
                    report.rows_failed += f;
                    report.rows_deferred += d;
                    completions.extend(c);
                    break;
                }
            }
        }

        let w2 = writer.clone();
        let gid = meta.group_id;
        let epoch = Epoch::new(selected_epoch.map_or(0, i64::from));
        let hms = highest_modseq;
        tokio::task::spawn_blocking(
            move || -> Result<(), SyncError> {
                w2.complete_oplog_batch(completions)?;
                if !sflag_updates.is_empty() || hms.is_some() {
                    w2.update_imap_writeback_state(
                        gid,
                        epoch,
                        sflag_updates,
                        hms,
                    )?;
                }
                Ok(())
            },
        )
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

        if batch_fatal_err || rows.len() < IMAP_OPLOG_BATCH {
            break;
        }
    }

    Ok(report)
}

async fn fail_readonly_imap_rows(
    writer: &StoreWriter,
    group_id: GroupId,
) -> Result<OplogDrainReport, SyncError> {
    let w = writer.clone();
    let rows = tokio::task::spawn_blocking(move || {
        w.claim_pending_oplog(group_id, IMAP_OPLOG_BATCH)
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

struct FlagRunOutcome {
    done: usize,
    conflict: usize,
    completions: Vec<OplogCompletion>,
}

async fn replay_flag_run(
    conn: &mut ImapConn<ReadWrite>,
    selected_epoch: Option<u32>,
    run: &[OplogRow],
    highest_modseq: &mut Option<u64>,
    sflag_updates: &mut Vec<(u32, i64, Option<u64>)>,
) -> Result<FlagRunOutcome, SyncError> {
    let coalesced = coalesce_flag_run(run);
    let mut completions = Vec::with_capacity(run.len());
    let mut done = 0usize;
    let mut conflict = 0usize;

    // Group UIDs by `(add_mask, rem_mask, min_base_modseq)` so bulk
    // operations (e.g. 1,000 catch-up rows) collapse into compact
    // RFC 3501 UID-range `UID STORE` commands.
    let mut add_groups: BTreeMap<(u8, Option<u64>), Vec<u32>> =
        BTreeMap::new();
    let mut rem_groups: BTreeMap<(u8, Option<u64>), Vec<u32>> =
        BTreeMap::new();
    let mut by_uid: HashMap<u32, CoalescedFlags> =
        HashMap::with_capacity(coalesced.len());

    for ((ep, uid), entry) in coalesced {
        if let Some(sel_uv) = selected_epoch
            && ep > 0
            && ep != i64::from(sel_uv)
        {
            // Stale epoch after UIDVALIDITY rotation: mark conflict
            // instead of mutating an unrelated message UID.
            for seq in entry.seqs {
                conflict += 1;
                completions.push(OplogCompletion {
                    seq,
                    state: OplogState::Conflict,
                    error: Some(format!(
                        "stale UIDVALIDITY epoch {ep} != {sel_uv}"
                    )),
                    increment_tries: false,
                });
            }
            continue;
        }
        if entry.add_mask != 0 {
            add_groups
                .entry((entry.add_mask, entry.min_base_modseq))
                .or_default()
                .push(uid);
        }
        if entry.rem_mask != 0 {
            rem_groups
                .entry((entry.rem_mask, entry.min_base_modseq))
                .or_default()
                .push(uid);
        }
        if entry.add_mask == 0 && entry.rem_mask == 0 {
            for seq in entry.seqs {
                done += 1;
                completions.push(OplogCompletion {
                    seq,
                    state: OplogState::Done,
                    error: None,
                    increment_tries: false,
                });
            }
            continue;
        }
        by_uid.insert(uid, entry);
    }

    let mut modified_uids: HashSet<u32> = HashSet::new();

    for ((mask, base_ms), uids) in add_groups {
        let flags = mask_to_imap_flag_strs(mask);
        if flags.is_empty() {
            continue;
        }
        let res = conn
            .uid_store_flags(
                &uids,
                StoreFlagAction::Add,
                &flags,
                base_ms,
            )
            .await?;
        if let Some(ms) = res.highest_modseq {
            *highest_modseq =
                Some(highest_modseq.map_or(ms, |c| c.max(ms)));
        }
        modified_uids.extend(res.modified_uids);
    }

    for ((mask, base_ms), uids) in rem_groups {
        let flags = mask_to_imap_flag_strs(mask);
        if flags.is_empty() {
            continue;
        }
        let res = conn
            .uid_store_flags(
                &uids,
                StoreFlagAction::Remove,
                &flags,
                base_ms,
            )
            .await?;
        if let Some(ms) = res.highest_modseq {
            *highest_modseq =
                Some(highest_modseq.map_or(ms, |c| c.max(ms)));
        }
        modified_uids.extend(res.modified_uids);
    }

    // Resolve any `CONDSTORE` `[MODIFIED ...]` UIDs:
    // - `\Seen`: union (if either local wanted `\Seen` or server has
    //   `\Seen`, ensure `\Seen` is set)
    // - `\Flagged` / `\Deleted`: server wins on concurrent edit
    let mut conflict_notes: HashMap<u32, String> = HashMap::new();
    if !modified_uids.is_empty() {
        let mut mod_list: Vec<u32> =
            modified_uids.iter().copied().collect();
        mod_list.sort_unstable();
        let uid_spec = format_uid_set(&mod_list);
        let fetched =
            conn.uid_fetch_flags(&uid_spec, None, false).await?;
        let mut srv_map: HashMap<u32, (ImapFlags, Option<u64>)> =
            HashMap::new();
        for upd in fetched {
            if let Some(ms) = upd.modseq {
                *highest_modseq =
                    Some(highest_modseq.map_or(ms, |c| c.max(ms)));
            }
            srv_map.insert(upd.uid, (upd.flags, upd.modseq));
        }

        let mut retry_seen_add = Vec::new();
        let mut retry_rep_add = Vec::new();
        let mut retry_rep_rem = Vec::new();

        for uid in mod_list {
            let Some(local) = by_uid.get(&uid) else {
                continue;
            };
            let (srv_flags, srv_ms) =
                srv_map.get(&uid).cloned().unwrap_or_default();
            let srv_seen = (srv_flags.bits & IMAP_FLAG_SEEN) != 0;
            let srv_answered =
                (srv_flags.bits & IMAP_FLAG_ANSWERED) != 0;
            let srv_flagged =
                (srv_flags.bits & IMAP_FLAG_FLAGGED) != 0;
            let srv_deleted =
                (srv_flags.bits & IMAP_FLAG_DELETED) != 0;
            // `\Seen` union: if local wanted `\Seen` and server lacks
            // it, re-apply `\Seen` unconditionally; if server already
            // set `\Seen`, preserve server `\Seen`.
            let want_seen =
                srv_seen || (local.add_mask & FLAG_SEEN) != 0;
            if want_seen && !srv_seen {
                retry_seen_add.push(uid);
            }
            // `\Answered` follows local intent when server differs.
            if (local.add_mask & FLAG_REPLIED) != 0 && !srv_answered {
                retry_rep_add.push(uid);
            } else if (local.rem_mask & FLAG_REPLIED) != 0
                && srv_answered
            {
                retry_rep_rem.push(uid);
            }
            // `\Flagged` and `\Deleted`: server wins on conflict.
            let mut merged_sflags = 0i64;
            if want_seen {
                merged_sflags |= IMAP_FLAG_SEEN;
            }
            if (local.add_mask & FLAG_REPLIED) != 0
                || (srv_answered
                    && (local.rem_mask & FLAG_REPLIED) == 0)
            {
                merged_sflags |= IMAP_FLAG_ANSWERED;
            }
            if srv_flagged {
                merged_sflags |= IMAP_FLAG_FLAGGED;
            }
            if srv_deleted {
                merged_sflags |= IMAP_FLAG_DELETED;
            }
            sflag_updates.push((uid, merged_sflags, srv_ms));
            conflict_notes.insert(
                uid,
                "resolved CONDSTORE [MODIFIED] conflict".to_owned(),
            );
        }

        if !retry_seen_add.is_empty() {
            let r = conn
                .uid_store_flags(
                    &retry_seen_add,
                    StoreFlagAction::Add,
                    &["\\Seen"],
                    None,
                )
                .await?;
            if let Some(ms) = r.highest_modseq {
                *highest_modseq =
                    Some(highest_modseq.map_or(ms, |c| c.max(ms)));
            }
        }
        if !retry_rep_add.is_empty() {
            let _ = conn
                .uid_store_flags(
                    &retry_rep_add,
                    StoreFlagAction::Add,
                    &["\\Answered"],
                    None,
                )
                .await?;
        }
        if !retry_rep_rem.is_empty() {
            let _ = conn
                .uid_store_flags(
                    &retry_rep_rem,
                    StoreFlagAction::Remove,
                    &["\\Answered"],
                    None,
                )
                .await?;
        }
    }

    for (uid, entry) in by_uid {
        if let Some(note) = conflict_notes.get(&uid) {
            for seq in entry.seqs {
                conflict += 1;
                completions.push(OplogCompletion {
                    seq,
                    state: OplogState::Conflict,
                    error: Some(note.clone()),
                    increment_tries: false,
                });
            }
        } else {
            for seq in entry.seqs {
                done += 1;
                completions.push(OplogCompletion {
                    seq,
                    state: OplogState::Done,
                    error: None,
                    increment_tries: false,
                });
            }
        }
    }

    Ok(FlagRunOutcome {
        done,
        conflict,
        completions,
    })
}

async fn replay_single_imap_op(
    conn: &mut ImapConn<ReadWrite>,
    meta: &GroupViewMeta,
    reader_pool: &StoreReaderPool,
    row: &OplogRow,
    highest_modseq: &mut Option<u64>,
) -> Result<OplogCompletion, SyncError> {
    match row.op {
        OplogOp::Move => {
            let arg: OplogTransferArg = serde_json::from_str(
                row.arg.as_deref().unwrap_or("{}"),
            )?;
            if arg.dst_group.trim().is_empty() {
                return Ok(OplogCompletion {
                    seq: row.seq,
                    state: OplogState::Failed,
                    error: Some("missing dst_group".to_owned()),
                    increment_tries: true,
                });
            }
            let _ =
                conn.uid_move(&[row.artnum], &arg.dst_group).await?;
            Ok(OplogCompletion {
                seq: row.seq,
                state: OplogState::Done,
                error: None,
                increment_tries: false,
            })
        }
        OplogOp::Copy => {
            let arg: OplogTransferArg = serde_json::from_str(
                row.arg.as_deref().unwrap_or("{}"),
            )?;
            let target = if arg.dst_group.trim().is_empty() {
                meta.group_name.as_str()
            } else {
                arg.dst_group.as_str()
            };
            if arg.append {
                let Some(aid_raw) = arg.aid else {
                    return Ok(OplogCompletion {
                        seq: row.seq,
                        state: OplogState::Failed,
                        error: Some(
                            "append op missing aid".to_owned(),
                        ),
                        increment_tries: true,
                    });
                };
                let pool = reader_pool.clone();
                let raw_opt =
                    tokio::task::spawn_blocking(move || {
                        pool.try_with_reader(|r| {
                            let mut resolver = BodyResolver::new();
                            resolver.read_raw_for_aid(
                                r,
                                Aid::new(aid_raw),
                                None,
                            )
                        })
                    })
                    .await
                    .map_err(|e| SyncError::Task(e.to_string()))??;
                let Some(raw) = raw_opt else {
                    return Ok(OplogCompletion {
                        seq: row.seq,
                        state: OplogState::Failed,
                        error: Some(format!(
                            "local body missing for aid {aid_raw}"
                        )),
                        increment_tries: true,
                    });
                };
                let flag_strs = parse_oplog_imap_flags(&arg.flags);
                let flag_refs: Vec<&str> =
                    flag_strs.iter().map(String::as_str).collect();
                let _ = conn.append(target, &flag_refs, &raw).await?;
            } else {
                let _ = conn.uid_copy(&[row.artnum], target).await?;
            }
            Ok(OplogCompletion {
                seq: row.seq,
                state: OplogState::Done,
                error: None,
                increment_tries: false,
            })
        }
        OplogOp::Expunge => {
            if row.artnum == 0 {
                let _ = conn.expunge().await?;
            } else {
                let res = conn
                    .uid_store_flags(
                        &[row.artnum],
                        StoreFlagAction::Add,
                        &["\\Deleted"],
                        None,
                    )
                    .await?;
                if let Some(ms) = res.highest_modseq {
                    *highest_modseq = Some(
                        highest_modseq.map_or(ms, |c| c.max(ms)),
                    );
                }
                let _ = conn.uid_expunge(&[row.artnum]).await?;
            }
            Ok(OplogCompletion {
                seq: row.seq,
                state: OplogState::Done,
                error: None,
                increment_tries: false,
            })
        }
        OplogOp::AddKeyword | OplogOp::RemoveKeyword => {
            let kw = row.arg.as_deref().unwrap_or("").trim();
            if kw.is_empty() {
                return Ok(OplogCompletion {
                    seq: row.seq,
                    state: OplogState::Failed,
                    error: Some("empty IMAP keyword".to_owned()),
                    increment_tries: true,
                });
            }
            let action = if row.op == OplogOp::AddKeyword {
                StoreFlagAction::Add
            } else {
                StoreFlagAction::Remove
            };
            let _ = conn
                .uid_store_flags(
                    &[row.artnum],
                    action,
                    &[kw],
                    row.base_modseq
                        .and_then(|v| u64::try_from(v).ok()),
                )
                .await?;
            Ok(OplogCompletion {
                seq: row.seq,
                state: OplogState::Done,
                error: None,
                increment_tries: false,
            })
        }
        OplogOp::AddFlags | OplogOp::RemoveFlags => {
            Ok(OplogCompletion {
                seq: row.seq,
                state: OplogState::Done,
                error: None,
                increment_tries: false,
            })
        }
    }
}

fn mask_to_imap_flag_strs(mask: u8) -> Vec<&'static str> {
    let mut out = Vec::new();
    if (mask & FLAG_SEEN) != 0 {
        out.push("\\Seen");
    }
    if (mask & FLAG_FLAGGED) != 0 {
        out.push("\\Flagged");
    }
    if (mask & FLAG_REPLIED) != 0 {
        out.push("\\Answered");
    }
    if (mask & FLAG_PASSED) != 0 {
        out.push("$Forwarded");
    }
    if (mask & FLAG_TRASHED) != 0 {
        out.push("\\Deleted");
    }
    out
}
