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

//! Three-path read-only IMAP incremental sync (`QRESYNC`,
//! `CONDSTORE`, and `FullScan` fallback), `UIDVALIDITY` reset
//! orchestration, `ENVELOPE` -> `article.extra` mapping, and JWZ
//! thread stitching.

use std::time::Instant;

use nnus_core::{GroupId, now_unix_secs};
use nnus_imap::{
    DEFAULT_FETCH_BATCH_SIZE, ExamineOptions, FetchHeaderOptions,
    ImapConn, ImapFlagUpdate, ImapHeaderSummary, ImapPool, ReadOnly,
    VerbAudit, format_uid_set,
};
use nnus_store::{
    GroupKind, ImapFlagChange, ImapGroupSyncState, ImapNewMessage,
    ImapSyncBatch, LEVEL_DEFAULT_SUBSCRIBED, LEVEL_KILLED,
    LEVEL_SUBSCRIBED_MAX, StoreReaderPool, StoreWriter, mid_hash,
    normalize_mid, parse_refs_tokens, parse_rfc2822_timestamp,
    subj_hash,
};
use nnus_thread::{ReferredStitchItem, stitch_referred_articles};
use roaring::RoaringBitmap;
use serde::Serialize;

use super::{ResolvedImapServer, sync_imap_active_list};
use crate::SyncError;

/// Number of IMAP headers committed per SQLite transaction batch so
/// `StoreWriter` never stalls foreground requests during 100k syncs.
const STORE_COMMIT_BATCH: usize = 5_000;

/// Number of UIDs queried per `UID FETCH (FLAGS)` chunk on full scan.
const FLAG_FETCH_BATCH: usize = 2_000;

/// Which incremental synchronization path executed for one mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum ImapSyncPath {
    /// Mailbox `HIGHESTMODSEQ`, `EXISTS`, and `UIDNEXT` matched local
    /// state; zero `UID FETCH` commands issued.
    FastSkip,
    /// RFC 7162 `EXAMINE (QRESYNC ...)` delivered vanished UIDs and
    /// flag deltas directly.
    Qresync,
    /// RFC 7162 `CONDSTORE` (`CHANGEDSINCE` + `UID SEARCH ALL`
    /// vanished diff).
    Condstore,
    /// Standard IMAP4rev1 fallback (`UID SEARCH ALL` + full flags +
    /// new headers).
    FullScan,
    /// Server `UIDVALIDITY` changed; epoch rotated and existing
    /// bodies reused without re-download.
    UidvalidityReset,
}

/// Detailed telemetry returned after syncing a single IMAP mailbox.
#[derive(Debug, Clone, Serialize)]
pub struct ImapMailboxSyncReport {
    /// Logical server name.
    pub server: String,
    /// Mailbox name.
    pub mailbox: String,
    /// Sync path selected based on capabilities and state.
    pub path: ImapSyncPath,
    /// Active mailbox `UIDVALIDITY` epoch.
    pub uidvalidity: u32,
    /// Updated `HIGHESTMODSEQ` if reported by the server.
    pub highest_modseq: Option<u64>,
    /// Newly inserted `group_article` rows.
    pub added: usize,
    /// Existing `article` rows matched across folders or epoch reset.
    pub rematched_articles: usize,
    /// Existing cached `.nnpk` bodies reused without re-download.
    pub bodies_reused: usize,
    /// Existing UIDs whose server flags or keywords updated.
    pub flags_updated: usize,
    /// Expunged/vanished UIDs removed from the active epoch.
    pub vanished: usize,
    /// Elapsed wall-clock seconds.
    pub elapsed_secs: f64,
    /// True iff every transmitted verb was strictly read-only.
    pub strictly_readonly: bool,
    /// Transmitted IMAP verb audit.
    pub audit: VerbAudit,
}

/// Aggregated report returned by [`sync_imap_server`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct ImapServerSyncReport {
    /// Logical server name.
    pub server: String,
    /// Number of mailboxes synced.
    pub mailboxes_synced: usize,
    /// Total new messages added across synced mailboxes.
    pub added: usize,
    /// Total cached bodies reused across `UIDVALIDITY`/Gmail dedup.
    pub bodies_reused: usize,
    /// Total flag updates applied.
    pub flags_updated: usize,
    /// Total vanished UIDs removed.
    pub vanished: usize,
    /// Per-mailbox breakdown.
    pub mailboxes: Vec<ImapMailboxSyncReport>,
}

/// Synchronize one IMAP mailbox using the highest supported
/// incremental path (`QRESYNC` -> `CONDSTORE` -> `FullScan`) while
/// keeping `StoreWriter` unblocked across network I/O.
///
/// # Cancellation
///
/// Cancel-safe: dropping the future mid-sync poisons and closes the
/// in-flight IMAP socket without corrupting committed SQLite batches.
///
/// # Errors
///
/// Returns [`SyncError`] on network, authentication, protocol, or
/// SQLite failure.
pub async fn sync_imap_mailbox(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    resolved: &ResolvedImapServer,
    pool: Option<&ImapPool>,
    group_id: GroupId,
    mailbox: &str,
    overview_depth_override: Option<u64>,
) -> Result<ImapMailboxSyncReport, SyncError> {
    let started = Instant::now();
    let state = {
        let rp = readers.clone();
        tokio::task::spawn_blocking(move || {
            rp.with_reader(|r| r.imap_group_sync_state(group_id))
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??
        .ok_or_else(|| {
            SyncError::InvalidArg(format!(
                "IMAP group {} not found",
                group_id.get()
            ))
        })?
    };

    let depth =
        overview_depth_override.unwrap_or(resolved.overview_depth);

    if let Some(p) = pool {
        let mut pooled = p.acquire().await?;
        let Some(conn) = pooled.conn_mut() else {
            return Err(SyncError::Imap(
                nnus_imap::ImapError::ConnectionPoisoned,
            ));
        };
        let res = sync_mailbox_on_conn(
            writer, conn, resolved, &state, mailbox, depth, started,
        )
        .await;
        if res.is_err() {
            pooled.discard();
        }
        res
    } else {
        let mut conn = ImapConn::connect_readonly_configured(
            resolved.connect.clone(),
            resolved.auth.clone(),
        )
        .await?;
        let res = sync_mailbox_on_conn(
            writer, &mut conn, resolved, &state, mailbox, depth,
            started,
        )
        .await;
        let _ = conn.logout().await;
        res
    }
}

async fn sync_mailbox_on_conn(
    writer: &StoreWriter,
    conn: &mut ImapConn<ReadOnly>,
    resolved: &ResolvedImapServer,
    state: &ImapGroupSyncState,
    mailbox: &str,
    overview_depth: u64,
    started: Instant,
) -> Result<ImapMailboxSyncReport, SyncError> {
    let caps = conn.capabilities().clone();
    let stored_epoch = u32::try_from(state.epoch.get()).unwrap_or(0);
    let can_qresync = caps.qresync
        && stored_epoch > 0
        && state.highest_modseq.is_some_and(|m| m > 0);
    let opts = ExamineOptions {
        condstore: caps.condstore,
        qresync: can_qresync
            .then(|| state.highest_modseq.map(|m| (stored_epoch, m)))
            .flatten(),
    };

    let sel = conn.examine(mailbox, &opts).await?;
    let uidvalidity = if sel.uidvalidity > 0 {
        sel.uidvalidity
    } else {
        stored_epoch.max(1)
    };

    let now = now_unix_secs();
    let mut epoch_reset = false;
    let mut known_uids = state.known_uids.clone();
    let mut ov_high = state.ov_high;
    let mut stored_modseq = state.highest_modseq;

    if stored_epoch != 0 && uidvalidity != stored_epoch {
        epoch_reset = true;
        let w = writer.clone();
        let gid = state.group_id;
        tokio::task::spawn_blocking(move || {
            w.begin_imap_uidvalidity_reset(gid, uidvalidity, now)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;
        known_uids.clear();
        ov_high = 0;
        stored_modseq = None;
    }

    // Fast-skip when CONDSTORE/QRESYNC proves zero changes.
    let expected_high = sel.uidnext.saturating_sub(1);
    if !epoch_reset
        && !sel.nomodseq
        && caps.condstore
        && stored_modseq.is_some()
        && sel.highest_modseq == stored_modseq
        && sel.vanished.is_empty()
        && sel.initial_flag_updates.is_empty()
        && sel.exists as u64 == known_uids.len()
        && (sel.uidnext == 0 || expected_high <= ov_high)
    {
        return Ok(ImapMailboxSyncReport {
            server: resolved.server_name.clone(),
            mailbox: mailbox.to_owned(),
            path: ImapSyncPath::FastSkip,
            uidvalidity,
            highest_modseq: sel.highest_modseq,
            added: 0,
            rematched_articles: 0,
            bodies_reused: 0,
            flags_updated: 0,
            vanished: 0,
            elapsed_secs: started.elapsed().as_secs_f64(),
            strictly_readonly: conn.audit().is_strictly_readonly(),
            audit: conn.audit().clone(),
        });
    }

    let path = if epoch_reset {
        ImapSyncPath::UidvalidityReset
    } else if can_qresync && !sel.nomodseq {
        ImapSyncPath::Qresync
    } else if caps.condstore
        && !sel.nomodseq
        && stored_modseq.is_some_and(|m| m > 0)
        && ov_high > 0
    {
        ImapSyncPath::Condstore
    } else {
        ImapSyncPath::FullScan
    };

    let mut vanished_uids: Vec<u32> = Vec::new();
    let mut flag_updates: Vec<ImapFlagUpdate> = Vec::new();
    let mut new_uids: Vec<u32> = Vec::new();

    match path {
        ImapSyncPath::Qresync => {
            vanished_uids = sel.vanished.clone();
            flag_updates = sel.initial_flag_updates.clone();
            if sel.exists > 0
                && (sel.uidnext == 0 || sel.uidnext > ov_high + 1)
            {
                let start = ov_high.saturating_add(1);
                if sel.uidnext > start {
                    new_uids.extend(start..sel.uidnext);
                } else {
                    let all = conn.uid_search_all().await?;
                    new_uids.extend(
                        all.into_iter().filter(|&u| u > ov_high),
                    );
                }
            }
        }
        ImapSyncPath::Condstore => {
            if ov_high > 0 {
                let range = format!("1:{ov_high}");
                flag_updates = conn
                    .uid_fetch_flags(
                        &range,
                        stored_modseq,
                        caps.gmail_ext,
                    )
                    .await?;
            }
            let server_uids = if sel.exists == 0 {
                Vec::new()
            } else {
                conn.uid_search_all().await?
            };
            let mut server_bm = RoaringBitmap::new();
            for &u in &server_uids {
                server_bm.insert(u);
                if !known_uids.contains(u) {
                    new_uids.push(u);
                }
            }
            for old in &known_uids {
                if !server_bm.contains(old) {
                    vanished_uids.push(old);
                }
            }
        }
        ImapSyncPath::FullScan | ImapSyncPath::UidvalidityReset => {
            let server_uids = if sel.exists == 0 {
                Vec::new()
            } else {
                conn.uid_search_all().await?
            };
            let mut server_bm = RoaringBitmap::new();
            let mut existing_live = Vec::new();
            for &u in &server_uids {
                server_bm.insert(u);
                if known_uids.contains(u) {
                    existing_live.push(u);
                } else {
                    new_uids.push(u);
                }
            }
            for old in &known_uids {
                if !server_bm.contains(old) {
                    vanished_uids.push(old);
                }
            }
            // Apply overview_depth sliding window on cold initial
            // sync (ov_high == 0 and depth > 0).
            if ov_high == 0
                && overview_depth > 0
                && (new_uids.len() as u64) > overview_depth
            {
                let keep = usize::try_from(overview_depth)
                    .unwrap_or(new_uids.len());
                let drop_n = new_uids.len().saturating_sub(keep);
                new_uids.drain(..drop_n);
            }
            for chunk in existing_live.chunks(FLAG_FETCH_BATCH) {
                let set = format_uid_set(chunk);
                if set.is_empty() {
                    continue;
                }
                let mut part = conn
                    .uid_fetch_flags(&set, None, caps.gmail_ext)
                    .await?;
                flag_updates.append(&mut part);
            }
        }
        ImapSyncPath::FastSkip => {}
    }

    let mut total_added = 0usize;
    let mut total_rematched = 0usize;
    let mut total_reused = 0usize;
    let mut total_flags = 0usize;
    let mut total_vanished = 0usize;

    let fetch_opts = FetchHeaderOptions {
        include_modseq: caps.condstore && !sel.nomodseq,
        include_gmail: caps.gmail_ext,
    };

    let mut pending_msgs: Vec<ImapNewMessage> =
        Vec::with_capacity(STORE_COMMIT_BATCH.min(new_uids.len()));
    let mut first_batch = true;
    let mut batch_min_uid: Option<u32> = None;
    let mut batch_max_uid: Option<u32> = None;

    for uid_chunk in new_uids.chunks(DEFAULT_FETCH_BATCH_SIZE) {
        let spec = format_uid_set(uid_chunk);
        if spec.is_empty() {
            continue;
        }
        let fetched =
            conn.uid_fetch_headers(&spec, &fetch_opts).await?;
        for hdr in fetched {
            batch_min_uid = Some(
                batch_min_uid.map_or(hdr.uid, |cur| cur.min(hdr.uid)),
            );
            batch_max_uid = Some(
                batch_max_uid.map_or(hdr.uid, |cur| cur.max(hdr.uid)),
            );
            pending_msgs.push(header_to_store_message(
                state.server_id.get(),
                state.group_id.get(),
                uidvalidity,
                hdr,
            ));
        }

        if pending_msgs.len() >= STORE_COMMIT_BATCH {
            let chunk_msgs = std::mem::take(&mut pending_msgs);
            let flags = if first_batch {
                convert_flag_updates(std::mem::take(
                    &mut flag_updates,
                ))
            } else {
                Vec::new()
            };
            let vanished = if first_batch {
                std::mem::take(&mut vanished_uids)
            } else {
                Vec::new()
            };
            first_batch = false;

            let rep = commit_and_stitch_batch(
                writer,
                ImapSyncBatch {
                    group_id: state.group_id,
                    server_id: state.server_id,
                    uidvalidity,
                    highest_modseq: None,
                    exists: Some(sel.exists),
                    uidnext: (sel.uidnext > 0).then_some(sel.uidnext),
                    ov_low: batch_min_uid,
                    ov_high: batch_max_uid,
                    new_messages: chunk_msgs,
                    flag_updates: flags,
                    vanished_uids: vanished,
                    now,
                },
            )
            .await?;
            total_added += rep.added;
            total_rematched += rep.rematched_articles;
            total_reused += rep.bodies_reused;
            total_flags += rep.flags_updated;
            total_vanished += rep.vanished;
        }
    }

    // Final commit (persists remaining new messages, flag updates,
    // vanished UIDs, and final HIGHESTMODSEQ / watermarks).
    let final_flags = if first_batch {
        convert_flag_updates(flag_updates)
    } else {
        Vec::new()
    };
    let final_vanished = if first_batch {
        vanished_uids
    } else {
        Vec::new()
    };
    let rep = commit_and_stitch_batch(
        writer,
        ImapSyncBatch {
            group_id: state.group_id,
            server_id: state.server_id,
            uidvalidity,
            highest_modseq: sel.highest_modseq,
            exists: Some(sel.exists),
            uidnext: (sel.uidnext > 0).then_some(sel.uidnext),
            ov_low: batch_min_uid,
            ov_high: batch_max_uid,
            new_messages: pending_msgs,
            flag_updates: final_flags,
            vanished_uids: final_vanished,
            now,
        },
    )
    .await?;
    total_added += rep.added;
    total_rematched += rep.rematched_articles;
    total_reused += rep.bodies_reused;
    total_flags += rep.flags_updated;
    total_vanished += rep.vanished;

    Ok(ImapMailboxSyncReport {
        server: resolved.server_name.clone(),
        mailbox: mailbox.to_owned(),
        path,
        uidvalidity,
        highest_modseq: sel.highest_modseq,
        added: total_added,
        rematched_articles: total_rematched,
        bodies_reused: total_reused,
        flags_updated: total_flags,
        vanished: total_vanished,
        elapsed_secs: started.elapsed().as_secs_f64(),
        strictly_readonly: conn.audit().is_strictly_readonly(),
        audit: conn.audit().clone(),
    })
}

async fn commit_and_stitch_batch(
    writer: &StoreWriter,
    batch: ImapSyncBatch,
) -> Result<nnus_store::ImapSyncBatchResult, SyncError> {
    let stitch_meta: Vec<(Vec<String>, bool)> = batch
        .new_messages
        .iter()
        .map(|m| (m.ref_mids.clone(), m.refs_malformed))
        .collect();
    let w = writer.clone();
    tokio::task::spawn_blocking(move || {
        let res = w.commit_imap_sync_batch(batch)?;
        if !res.added_aids.is_empty() {
            let items: Vec<ReferredStitchItem> = res
                .added_aids
                .iter()
                .zip(stitch_meta)
                .filter(|(_, (refs, mal))| !refs.is_empty() || *mal)
                .map(|(&aid, (ref_mids, refs_malformed))| {
                    ReferredStitchItem {
                        aid,
                        ref_mids,
                        refs_malformed,
                    }
                })
                .collect();
            if !items.is_empty() {
                let _ = stitch_referred_articles(&w, &items)?;
            }
        }
        Ok::<_, SyncError>(res)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

fn convert_flag_updates(
    updates: Vec<ImapFlagUpdate>,
) -> Vec<ImapFlagChange> {
    updates
        .into_iter()
        .map(|u| {
            let keywords = match u.gm_labels {
                Some(labels) => {
                    let mut merged = u.flags.keywords;
                    for lb in labels {
                        if !merged.contains(&lb) {
                            merged.push(lb);
                        }
                    }
                    Some(merged)
                }
                None if !u.flags.keywords.is_empty() => {
                    Some(u.flags.keywords)
                }
                None => None,
            };
            ImapFlagChange {
                uid: u.uid,
                sflags: u.flags.bits,
                modseq: u.modseq,
                keywords,
            }
        })
        .collect()
}

fn header_to_store_message(
    server_id: i64,
    group_id: i64,
    uidvalidity: u32,
    hdr: ImapHeaderSummary,
) -> ImapNewMessage {
    let env = hdr.envelope.unwrap_or_default();
    let subject = env
        .subject
        .map(nnus_mime::decode_rfc2047_header)
        .unwrap_or_default();
    let author = env
        .from
        .first()
        .and_then(|a| a.format_display())
        .map(nnus_mime::decode_rfc2047_header)
        .unwrap_or_default();
    let date = env
        .date
        .as_deref()
        .and_then(parse_rfc2822_timestamp)
        .or(hdr.internaldate);

    let raw_mid = env.message_id.as_deref().unwrap_or("");
    let norm = normalize_mid(raw_mid);
    let mid = if !norm.is_empty() {
        norm.to_owned()
    } else if let Some(gm_id) = hdr.gm_msgid {
        format!("gm-{gm_id}@gmail.nnus.invalid")
    } else {
        format!(
            concat!("imap-s{}-g{}-e{}-u{}@imap.nnus.invalid"),
            server_id, group_id, uidvalidity, hdr.uid
        )
    };
    let m_hash = mid_hash(&mid);

    let mut refs_raw = hdr.references.unwrap_or_default();
    if let Some(irt) = env.in_reply_to.as_deref() {
        if !refs_raw.is_empty() {
            refs_raw.push(' ');
        }
        refs_raw.push_str(irt);
    }
    let parsed_refs = parse_refs_tokens(&refs_raw, m_hash);
    let s_hash = if parsed_refs.blob.is_none() {
        subj_hash(&subject)
    } else {
        None
    };

    let mut keywords = hdr.flags.keywords;
    for lb in hdr.gm_labels {
        if !keywords.contains(&lb) {
            keywords.push(lb);
        }
    }

    let to_vals: Vec<String> = env
        .to
        .iter()
        .filter_map(|a| {
            a.format_display().map(nnus_mime::decode_rfc2047_header)
        })
        .collect();
    let cc_vals: Vec<String> = env
        .cc
        .iter()
        .filter_map(|a| {
            a.format_display().map(nnus_mime::decode_rfc2047_header)
        })
        .collect();

    let mut extra_map = serde_json::Map::new();
    if !to_vals.is_empty() {
        extra_map.insert(
            "to".to_owned(),
            serde_json::Value::String(to_vals.join(", ")),
        );
    }
    if !cc_vals.is_empty() {
        extra_map.insert(
            "cc".to_owned(),
            serde_json::Value::String(cc_vals.join(", ")),
        );
    }
    if !keywords.is_empty() {
        extra_map.insert(
            "keywords".to_owned(),
            serde_json::Value::Array(
                keywords
                    .iter()
                    .map(|k| serde_json::Value::String(k.clone()))
                    .collect(),
            ),
        );
    }
    if let Some(gm_id) = hdr.gm_msgid {
        extra_map.insert(
            "gm_msgid".to_owned(),
            serde_json::Value::from(gm_id),
        );
    }
    let extra = (!extra_map.is_empty())
        .then(|| serde_json::Value::Object(extra_map).to_string());

    ImapNewMessage {
        uid: hdr.uid,
        mid,
        mid_h: m_hash,
        gm_msgid: hdr.gm_msgid,
        subject,
        author,
        date,
        arrived: hdr.internaldate,
        bytes: i64::try_from(hdr.size).unwrap_or(0),
        refs: parsed_refs.blob,
        ref_mids: parsed_refs.mids,
        refs_malformed: parsed_refs.malformed,
        subj_h: s_hash,
        extra,
        sflags: hdr.flags.bits,
        modseq: hdr.modseq,
        keywords,
    }
}

/// Synchronize one mailbox or all subscribed mailboxes of an IMAP
/// server (auto-discovering mailboxes via `LIST` on cold start).
///
/// # Cancellation
///
/// Dropping the future aborts awaiting IMAP network I/O and discards
/// any in-flight pooled connection; mailboxes already committed in
/// SQLite remain consistent.
///
/// # Errors
///
/// Returns [`SyncError`] on network, protocol, or store failure.
pub async fn sync_imap_server(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    resolved: &ResolvedImapServer,
    pool: Option<&ImapPool>,
    group_filter: Option<&str>,
    overview_depth_override: Option<u64>,
) -> Result<ImapServerSyncReport, SyncError> {
    let srv_name = resolved.server_name.clone();
    let redacted = resolved.redacted_config_json.clone();
    let w = writer.clone();
    let sid = tokio::task::spawn_blocking(move || {
        w.upsert_server_config("imap", &srv_name, &redacted)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    let targets: Vec<(GroupId, String)> = if let Some(target_mb) =
        group_filter
    {
        let w = writer.clone();
        let name = target_mb.to_owned();
        let gid = tokio::task::spawn_blocking(move || {
            w.ensure_group_with_level(
                sid,
                &name,
                GroupKind::Mailbox.as_i64(),
                LEVEL_DEFAULT_SUBSCRIBED,
            )
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;
        vec![(gid, target_mb.to_owned())]
    } else {
        let rp = readers.clone();
        let existing: Vec<_> =
            tokio::task::spawn_blocking(move || {
                rp.with_reader(|r| r.group_list(LEVEL_KILLED, false))
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??
            .into_iter()
            .filter(|g| g.server_id == sid.get())
            .collect();

        if existing.is_empty() {
            let _ =
                sync_imap_active_list(writer, sid, resolved, pool)
                    .await?;
            let rp = readers.clone();
            let discovered: Vec<_> =
                tokio::task::spawn_blocking(move || {
                    rp.with_reader(|r| {
                        r.group_list(LEVEL_KILLED, false)
                    })
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))??
                .into_iter()
                .filter(|g| g.server_id == sid.get())
                .collect();
            let mut subscribed = Vec::new();
            for g in discovered {
                let gid = GroupId::new(g.id);
                let w = writer.clone();
                tokio::task::spawn_blocking(move || {
                    w.set_group_level(gid, LEVEL_DEFAULT_SUBSCRIBED)
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))??;
                subscribed.push((gid, g.name));
            }
            subscribed
        } else {
            existing
                .into_iter()
                .filter(|g| g.level <= LEVEL_SUBSCRIBED_MAX)
                .map(|g| (GroupId::new(g.id), g.name))
                .collect()
        }
    };

    let mut report = ImapServerSyncReport {
        server: resolved.server_name.clone(),
        ..ImapServerSyncReport::default()
    };
    for (gid, mb_name) in targets {
        let rep = sync_imap_mailbox(
            writer,
            readers,
            resolved,
            pool,
            gid,
            &mb_name,
            overview_depth_override,
        )
        .await?;
        report.mailboxes_synced += 1;
        report.added += rep.added;
        report.bodies_reused += rep.bodies_reused;
        report.flags_updated += rep.flags_updated;
        report.vanished += rep.vanished;
        report.mailboxes.push(rep);
    }
    Ok(report)
}
