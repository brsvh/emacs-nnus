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

//! Unified article move, copy, crosspost, delete, and import/create
//! engine plus writable group lifecycle operations across `local`,
//! `maildir`, and `imap` backends.
//!
//! # Crash-Consistency and Safety Invariants
//!
//! - **Write-guard**: NNTP, RSS/Feed, SMTP, and `read_only = true`
//!   servers are unconditionally rejected with
//!   [`SyncError::ReadOnlyServer`].
//! - **Cross-backend archive safety**: moving an article from
//!   Maildir or IMAP into a `local` archive group writes and
//!   `fdatasync`s the destination `.nnpk` `Pool::Persistent` frame
//!   (or opt-in managed Maildir file) and commits SQLite destination
//!   metadata **before** removing the source row and enqueuing
//!   source `sync_oplog` deletion.
//! - **Managed Maildir**: when a destination server configures
//!   `body_storage = "maildir"`, raw RFC 5322 bytes are written to
//!   `<data_dir>/maildir/<server>/<group>/cur/` instead of `.nnpk`.

mod groups;

use std::path::{Path, PathBuf};

use nnus_core::{
    Aid, BodyStorage, Epoch, GroupId, MaildirDeleteMode, ServerId,
    now_unix_secs,
};
use nnus_maildir::{
    create_folder, deliver_cross_folder, stat_folder_mtimes,
};
use nnus_pack::{
    CACHE_TARGET_BYTES, DEFAULT_ZSTD_LEVEL, PERSISTENT_TARGET_BYTES,
    Pool, RecordKind,
};
use nnus_store::{
    ArticleState, ArticleTransferMarks, AttachArticleRequest,
    AttachMaildirEntry, AttachNewMessage, AttachPackUpdate,
    BUILTIN_LOCAL_SERVER, GroupKind, GroupViewMeta,
    LEVEL_DEFAULT_SUBSCRIBED, NewOplogEntry, OplogOp,
    PACK_STATE_OPEN, PACK_STATE_SEALED, PackMetaUpdate, StoreReader,
    StoreReaderPool, StoreWriter, TargetPackUpdate, mid_hash,
};
use nnus_thread::{ReferredStitchItem, stitch_referred_articles};
use serde::Serialize;
use xxhash_rust::xxh3::xxh3_128;

use crate::SyncError;
use crate::body::BodyResolver;
use crate::imap::{download_imap_article, resolve_imap_server};
use crate::lifecycle::target::{
    TargetPackOpenSpec, open_or_create_target_pack,
};
use crate::maildir::{
    deliver_to_managed_maildir, resolve_maildir_server,
    transfer_marks_to_maildir_flags,
};
use crate::nntp::{
    ArticleDownload, NntpRuntime, classify_extra,
    parse_rfc5322_headers,
};
use crate::oplog::{OplogExpungeArg, OplogTransferArg};

pub use groups::{
    GroupCreateOutcome, GroupDeleteOutcome, GroupExpungeOutcome,
    GroupRenameOutcome, create_writable_group, delete_writable_group,
    expunge_writable_group, rename_writable_group,
};

/// Shared runtime and storage directory handles for writable article
/// and group mutations.
#[derive(Clone, Debug)]
pub struct TransferContext {
    /// Shared configuration and connection pool registry.
    pub runtime: std::sync::Arc<NntpRuntime>,
    /// Single-writer SQLite handle.
    pub writer: StoreWriter,
    /// Warm read-only SQLite reader pool.
    pub reader_pool: StoreReaderPool,
    /// Root `$XDG_DATA_HOME/nnus` directory (for managed Maildir).
    pub data_dir: PathBuf,
    /// Root `Pool::Persistent` packfile directory.
    pub persistent_dir: PathBuf,
    /// Root `Pool::Cache` packfile directory.
    pub cache_dir: PathBuf,
}

/// Summary returned by [`execute_article_move`],
/// [`execute_article_copy`], and [`execute_article_import`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ArticleTransferReport {
    /// Destination group identifier (`group_info.id`).
    pub dst_gid: i64,
    /// Number of articles moved/copied/imported.
    pub count: usize,
    /// Destination `ArticleId`s touched.
    pub aids: Vec<i64>,
    /// Number of `sync_oplog` rows enqueued.
    pub oplog_enqueued: usize,
    /// Updated source group unread count (if source was mutated).
    pub src_unread: Option<i64>,
    /// Updated destination group unread count.
    pub dst_unread: i64,
}

/// Summary returned by [`execute_article_delete`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ArticleDeleteReport {
    /// Number of articles deleted from the source group.
    pub deleted: usize,
    /// Updated source group unread count.
    pub unread: i64,
    /// Number of `sync_oplog` rows enqueued for upstream removal.
    pub oplog_enqueued: usize,
}

/// Move `aids` from `src_gid` to `dst_group_spec` (`B m`).
///
/// Auto-creates `dst_group_spec` if absent on a writable target
/// server (`local`, `maildir`, or `imap`).  When moving from Maildir
/// or IMAP into a `local` archive group, durably writes and commits
/// the destination copy **before** removing the source row and
/// queuing source `sync_oplog` removal.
///
/// # Cancellation
///
/// Destination durability precedes source removal: dropping mid-move
/// before source removal leaves every already-written destination
/// copy intact without deleting the source article.
///
/// # Errors
///
/// Returns [`SyncError::ReadOnlyServer`] if either source or
/// destination is non-writable (`nntp`, `rss`, or
/// `read_only = true`), or [`SyncError`] on I/O, IMAP, or SQLite
/// failure.
pub async fn execute_article_move(
    ctx: &TransferContext,
    src_gid: GroupId,
    aids: &[Aid],
    dst_group_spec: &str,
) -> Result<ArticleTransferReport, SyncError> {
    execute_article_transfer(
        ctx,
        src_gid,
        aids,
        dst_group_spec,
        true,
        false,
    )
    .await
}

/// Copy (or crosspost when `crosspost == true`) `aids` from `src_gid`
/// to `dst_group_spec` (`B c` / `B B`).
///
/// # Cancellation
///
/// Dropping mid-batch stops copying remaining articles; articles
/// already committed to the destination group remain consistent and
/// source rows are never modified.
///
/// # Errors
///
/// Returns [`SyncError::ReadOnlyServer`] if the destination server is
/// non-writable (`nntp`, `rss`, or `read_only = true`), or
/// [`SyncError`] on I/O, IMAP, or SQLite failure.
pub async fn execute_article_copy(
    ctx: &TransferContext,
    src_gid: GroupId,
    aids: &[Aid],
    dst_group_spec: &str,
    crosspost: bool,
) -> Result<ArticleTransferReport, SyncError> {
    execute_article_transfer(
        ctx,
        src_gid,
        aids,
        dst_group_spec,
        false,
        crosspost,
    )
    .await
}

/// Delete `aids` from writable group `src_gid` (`B DEL` /
/// `B <delete>`).
///
/// Removes local rows immediately so Summary updates in milliseconds
/// and enqueues asynchronous `sync_oplog` deletion (`trash-flag` or
/// `unlink` on Maildir; `\Deleted` + `UID EXPUNGE` on IMAP).
///
/// # Cancellation
///
/// Dropping before the blocking SQLite commit leaves source rows
/// untouched; once submitted, local removal and `sync_oplog`
/// insertion commit atomically.
///
/// # Errors
///
/// Returns [`SyncError::ReadOnlyServer`] for NNTP, RSS, or
/// `read_only = true` groups, or [`SyncError`] on SQLite failure.
pub async fn execute_article_delete(
    ctx: &TransferContext,
    src_gid: GroupId,
    aids: &[Aid],
) -> Result<ArticleDeleteReport, SyncError> {
    let src_meta = load_group_meta(&ctx.reader_pool, src_gid).await?;
    ensure_group_writable(&ctx.runtime, &src_meta)?;
    if aids.is_empty() {
        return Ok(ArticleDeleteReport::default());
    }

    let pool = ctx.reader_pool.clone();
    let aids_vec = aids.to_vec();
    let (epoch, pairs, md_entries) = tokio::task::spawn_blocking(
        move || -> Result<_, SyncError> {
            pool.try_with_reader(|r| {
                let st = r.group_sync_state(src_gid)?;
                let ep = Epoch::new(st.epoch);
                let pairs = r.group_article_artnums_for_aids(
                    src_gid, &aids_vec,
                )?;
                let mut md_map = std::collections::HashMap::new();
                for &(_, num) in &pairs {
                    if let Some(entry) =
                        r.maildir_entry_for_artnum(src_gid, ep, num)?
                    {
                        md_map.insert(num, entry);
                    }
                }
                Ok((ep, pairs, md_map))
            })
        },
    )
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    if pairs.is_empty() {
        return Ok(ArticleDeleteReport::default());
    }

    let artnums: Vec<u32> = pairs.iter().map(|&(_, n)| n).collect();
    let mut oplog_ops: Vec<(u32, OplogOp, Option<String>)> =
        Vec::new();
    match src_meta.server_kind.as_str() {
        "maildir" => {
            let resolved = resolve_maildir_server(
                &ctx.runtime,
                &src_meta.server_name,
                Some(&src_meta.server_config),
            )?;
            let mode = match resolved.delete_mode {
                MaildirDeleteMode::Unlink => "unlink",
                MaildirDeleteMode::TrashFlag | _ => "trash",
            };
            for &num in &artnums {
                let arg = md_entries.get(&num).map(|e| {
                    serde_json::json!(OplogExpungeArg {
                        mode: mode.to_owned(),
                        subdir: Some(e.subdir.clone()),
                        filename: Some(e.filename.clone()),
                        base_prefix: Some(e.base_prefix.clone()),
                    })
                    .to_string()
                });
                oplog_ops.push((num, OplogOp::Expunge, arg));
            }
        }
        "imap" => {
            for &num in &artnums {
                let arg = serde_json::json!(OplogExpungeArg {
                    mode: "uid_expunge".to_owned(),
                    subdir: None,
                    filename: None,
                    base_prefix: None,
                })
                .to_string();
                oplog_ops.push((num, OplogOp::Expunge, Some(arg)));
            }
        }
        "local" => {}
        _ => {}
    }

    let w = ctx.writer.clone();
    let res = tokio::task::spawn_blocking(move || {
        w.remove_group_articles_local(
            src_gid, epoch, artnums, oplog_ops,
        )
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    Ok(ArticleDeleteReport {
        deleted: res.removed,
        unread: res.unread,
        oplog_enqueued: res.oplog_seqs.len(),
    })
}

/// Import raw RFC 5322 bytes into writable destination group
/// `dst_gid` (`B i` from file or `B I` from compose buffer).
///
/// # Cancellation
///
/// Dropping before the blocking delivery/SQLite commit aborts
/// cleanly; once the blocking write starts, payload persistence and
/// SQLite attach complete together.
///
/// # Errors
///
/// Returns [`SyncError::ReadOnlyServer`] if `dst_gid` is not
/// writable, or [`SyncError`] on I/O, pack, or SQLite failure.
pub async fn execute_article_import(
    ctx: &TransferContext,
    dst_gid: GroupId,
    raw: Vec<u8>,
) -> Result<ArticleTransferReport, SyncError> {
    if raw.is_empty() {
        return Err(SyncError::InvalidArg(
            "cannot import empty article".to_owned(),
        ));
    }
    let dst_meta = load_group_meta(&ctx.reader_pool, dst_gid).await?;
    ensure_group_writable(&ctx.runtime, &dst_meta)?;
    let use_managed_md =
        server_uses_managed_maildir(&ctx.runtime, &dst_meta);

    let now = now_unix_secs();
    let body_hash = xxh3_128(&raw);
    let body_h = body_hash.to_le_bytes();
    let fallback_mid =
        format!("{body_hash:032x}@import.nnus.invalid");
    let parsed = parse_rfc5322_headers(&raw, &fallback_mid);
    let mid = if parsed.mid.is_empty() {
        fallback_mid
    } else {
        parsed.mid
    };
    let (mime_class, extra) = classify_extra(&raw);
    let lines = raw.iter().filter(|&&b| b == b'\n').count() as i64;
    let new_msg = AttachNewMessage {
        mid_h: mid_hash(&mid),
        mid,
        subject: parsed.subject,
        author: parsed.author,
        date: parsed.date,
        arrived: now,
        bytes: raw.len() as i64,
        lines,
        mime_class: mime_class.unwrap_or(0),
        body_h: Some(body_h),
        subj_h: parsed.subj_h,
        refs: parsed.refs_blob,
        refs_malformed: parsed.refs_malformed,
        extra,
        state: if dst_meta.server_kind == "local" && !use_managed_md {
            ArticleState::Persistent
        } else {
            ArticleState::Fetched
        },
    };
    let ref_mids = parsed.ref_mids;
    let refs_malformed = parsed.refs_malformed;

    let ctx_c = ctx.clone();
    let dst_meta_c = dst_meta.clone();
    let attached = tokio::task::spawn_blocking(
        move || -> Result<_, SyncError> {
            let marks = ArticleTransferMarks::default();
            let (pack_update, maildir, enqueue_oplog) =
                match dst_meta_c.server_kind.as_str() {
                    "maildir" => {
                        let md = deliver_to_external_maildir_group(
                            &ctx_c,
                            &dst_meta_c,
                            marks,
                            &raw,
                        )?;
                        (None, Some(md), None)
                    }
                    "local" if use_managed_md => {
                        let md = deliver_to_managed_maildir(
                            &ctx_c.data_dir,
                            &dst_meta_c.server_name,
                            &dst_meta_c.group_name,
                            marks,
                            &raw,
                        )?;
                        (None, Some(md), None)
                    }
                    "local" => {
                        let pu = ctx_c.reader_pool.try_with_reader(
                            |r| {
                                write_body_to_pack(
                                    &ctx_c.writer,
                                    r,
                                    Pool::Persistent,
                                    &ctx_c.persistent_dir,
                                    Aid::new(0),
                                    &raw,
                                    ArticleState::Persistent,
                                    Some(body_h),
                                    mime_class,
                                )
                            },
                        )?;
                        (Some(pu), None, None)
                    }
                    "imap" => {
                        let pu = ctx_c.reader_pool.try_with_reader(
                            |r| {
                                write_body_to_pack(
                                    &ctx_c.writer,
                                    r,
                                    Pool::Cache,
                                    &ctx_c.cache_dir,
                                    Aid::new(0),
                                    &raw,
                                    ArticleState::Fetched,
                                    Some(body_h),
                                    mime_class,
                                )
                            },
                        )?;
                        let ep = ctx_c
                            .reader_pool
                            .with_reader(|r| {
                                r.group_sync_state(dst_gid)
                            })?
                            .epoch;
                        let op = NewOplogEntry {
                            group_id: dst_gid,
                            epoch: Epoch::new(ep),
                            artnum: 0,
                            op: OplogOp::Copy,
                            arg: Some(
                                serde_json::json!(OplogTransferArg {
                                    dst_group: dst_meta_c
                                        .group_name
                                        .clone(),
                                    dst_gid: Some(dst_gid.get()),
                                    aid: None,
                                    append: true,
                                    flags: String::new(),
                                })
                                .to_string(),
                            ),
                            base_modseq: None,
                        };
                        (Some(pu), None, Some(op))
                    }
                    other => {
                        return Err(SyncError::ReadOnlyServer(
                            format!(
                                "cannot import into '{other}' group"
                            ),
                        ));
                    }
                };

            let res = ctx_c.writer.attach_article_to_group(
                AttachArticleRequest {
                    group_id: dst_gid,
                    existing_aid: None,
                    new_message: Some(new_msg),
                    explicit_artnum: None,
                    dedup_in_group: false,
                    sflags: 0,
                    marks,
                    pack_update,
                    maildir,
                    enqueue_oplog: if dst_meta_c.server_kind == "imap"
                    {
                        None
                    } else {
                        enqueue_oplog
                    },
                },
            )?;

            let mut enq = usize::from(res.oplog_seq.is_some());
            // For IMAP import, now that `aid` is assigned, enqueue
            // `APPEND` carrying `aid` so the IMAP drainer reads the
            // cached `.nnpk` frame and appends it upstream.
            if dst_meta_c.server_kind == "imap" {
                let arg = serde_json::json!(OplogTransferArg {
                    dst_group: dst_meta_c.group_name.clone(),
                    dst_gid: Some(dst_gid.get()),
                    aid: Some(res.aid.get()),
                    append: true,
                    flags: String::new(),
                })
                .to_string();
                let seqs = ctx_c.writer.enqueue_oplog(vec![
                    NewOplogEntry {
                        group_id: dst_gid,
                        epoch: res.epoch,
                        artnum: res.artnum,
                        op: OplogOp::Copy,
                        arg: Some(arg),
                        base_modseq: None,
                    },
                ])?;
                enq += seqs.len();
            }

            if !ref_mids.is_empty() || refs_malformed {
                let _ = stitch_referred_articles(
                    &ctx_c.writer,
                    &[ReferredStitchItem {
                        aid: res.aid,
                        ref_mids,
                        refs_malformed,
                    }],
                )?;
            }
            Ok((res, enq))
        },
    )
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    Ok(ArticleTransferReport {
        dst_gid: dst_gid.get(),
        count: 1,
        aids: vec![attached.0.aid.get()],
        oplog_enqueued: attached.1,
        src_unread: None,
        dst_unread: attached.0.unread,
    })
}

async fn execute_article_transfer(
    ctx: &TransferContext,
    src_gid: GroupId,
    aids: &[Aid],
    dst_group_spec: &str,
    is_move: bool,
    crosspost: bool,
) -> Result<ArticleTransferReport, SyncError> {
    let src_meta = load_group_meta(&ctx.reader_pool, src_gid).await?;
    if is_move {
        ensure_group_writable(&ctx.runtime, &src_meta)?;
    }
    let dst_meta = resolve_or_create_destination_group(
        ctx,
        &src_meta,
        dst_group_spec,
    )
    .await?;
    ensure_group_writable(&ctx.runtime, &dst_meta)?;
    if is_move && dst_meta.group_id == src_gid {
        // Moving an article onto its own group is a no-op; never
        // duplicate or destroy existing Maildir sync tokens.
        return Ok(ArticleTransferReport {
            dst_gid: dst_meta.group_id.get(),
            ..ArticleTransferReport::default()
        });
    }
    if crosspost
        && src_meta.server_kind != "maildir"
        && src_meta.server_kind != "imap"
        && src_meta.server_kind != "local"
    {
        return Err(SyncError::ReadOnlyServer(format!(
            "cannot crosspost from '{}' server '{}'",
            src_meta.server_kind, src_meta.server_name
        )));
    }
    if aids.is_empty() {
        return Ok(ArticleTransferReport {
            dst_gid: dst_meta.group_id.get(),
            ..ArticleTransferReport::default()
        });
    }

    let same_imap_server = src_meta.server_kind == "imap"
        && dst_meta.server_kind == "imap"
        && src_meta.server_id == dst_meta.server_id;

    let pool = ctx.reader_pool.clone();
    let aids_vec = aids.to_vec();
    let (src_epoch, items) = tokio::task::spawn_blocking(
        move || -> Result<_, SyncError> {
            pool.try_with_reader(|r| {
                let st = r.group_sync_state(src_gid)?;
                let ep = Epoch::new(st.epoch);
                let pairs = r.group_article_artnums_for_aids(
                    src_gid, &aids_vec,
                )?;
                let mut out = Vec::with_capacity(pairs.len());
                for (aid, num) in pairs {
                    let marks =
                        r.group_article_transfer_marks(src_gid, num)?;
                    let md_entry =
                        r.maildir_entry_for_artnum(src_gid, ep, num)?;
                    out.push((aid, num, marks, md_entry));
                }
                Ok((ep, out))
            })
        },
    )
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    let mut report = ArticleTransferReport {
        dst_gid: dst_meta.group_id.get(),
        ..ArticleTransferReport::default()
    };
    let use_managed_md =
        server_uses_managed_maildir(&ctx.runtime, &dst_meta);

    let mut source_removals: Vec<(
        u32,
        Option<nnus_store::MaildirEntryRow>,
    )> = Vec::new();

    for (aid, src_num, marks, src_md_opt) in items {
        let sflags = marks_to_sflags(marks);
        if same_imap_server {
            // Fast path: attach locally in destination mailbox and
            // enqueue same-server IMAP `UID MOVE` or `UID COPY`.
            let op_kind = if is_move {
                OplogOp::Move
            } else {
                OplogOp::Copy
            };
            let arg = serde_json::json!(OplogTransferArg {
                dst_group: dst_meta.group_name.clone(),
                dst_gid: Some(dst_meta.group_id.get()),
                aid: Some(aid.get()),
                append: false,
                flags: marks_to_oplog_flag_str(marks),
            })
            .to_string();
            let w = ctx.writer.clone();
            let dst_gid = dst_meta.group_id;
            let attached = tokio::task::spawn_blocking(move || {
                w.attach_article_to_group(AttachArticleRequest {
                    group_id: dst_gid,
                    existing_aid: Some(aid),
                    new_message: None,
                    explicit_artnum: None,
                    dedup_in_group: crosspost,
                    sflags,
                    marks,
                    pack_update: None,
                    maildir: None,
                    enqueue_oplog: if is_move {
                        None
                    } else {
                        Some(NewOplogEntry {
                            group_id: src_gid,
                            epoch: src_epoch,
                            artnum: src_num,
                            op: op_kind,
                            arg: Some(arg.clone()),
                            base_modseq: None,
                        })
                    },
                })
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??;
            report.count += 1;
            report.aids.push(attached.aid.get());
            report.dst_unread = attached.unread;
            if attached.oplog_seq.is_some() {
                report.oplog_enqueued += 1;
            }
            if is_move {
                source_removals.push((src_num, src_md_opt));
            }
            continue;
        }

        // Cross-folder Maildir, cross-backend archive, or
        // cross-server IMAP APPEND: load raw RFC 5322 bytes first.
        let raw =
            load_or_fetch_raw_body(ctx, &src_meta, aid, src_num)
                .await?;
        let ctx_c = ctx.clone();
        let dst_meta_c = dst_meta.clone();
        let attached = tokio::task::spawn_blocking(
            move || -> Result<_, SyncError> {
                let (pack_update, maildir, extra_oplog) =
                    match dst_meta_c.server_kind.as_str() {
                        "maildir" => {
                            let md =
                                deliver_to_external_maildir_group(
                                    &ctx_c,
                                    &dst_meta_c,
                                    marks,
                                    &raw,
                                )?;
                            (None, Some(md), None)
                        }
                        "local" if use_managed_md => {
                            let md = deliver_to_managed_maildir(
                                &ctx_c.data_dir,
                                &dst_meta_c.server_name,
                                &dst_meta_c.group_name,
                                marks,
                                &raw,
                            )?;
                            (None, Some(md), None)
                        }
                        "local" => {
                            let body_h = xxh3_128(&raw).to_le_bytes();
                            let (mime_class, _) =
                                classify_extra(&raw);
                            let pu = ctx_c
                                .reader_pool
                                .try_with_reader(|r| {
                                    write_body_to_pack(
                                        &ctx_c.writer,
                                        r,
                                        Pool::Persistent,
                                        &ctx_c.persistent_dir,
                                        aid,
                                        &raw,
                                        ArticleState::Persistent,
                                        Some(body_h),
                                        mime_class,
                                    )
                                })?;
                            (Some(pu), None, None)
                        }
                        "imap" => {
                            let (ep, needs_pack_backup) = ctx_c
                                .reader_pool
                                .try_with_reader(|r| {
                                    let ep = r
                                        .group_sync_state(
                                            dst_meta_c.group_id,
                                        )?
                                        .epoch;
                                    let has_loc = r
                                        .article_loc_hint(aid)?
                                        .and_then(|h| h.loc)
                                        .is_some();
                                    Ok::<_, SyncError>((ep, !has_loc))
                                })?;
                            // When copying or moving from an external
                            // Maildir (where `article.loc` is NULL)
                            // to IMAP, durably persist the raw bytes
                            // into `.nnpk` `Pool::Persistent` BEFORE
                            // removing the Maildir source so the
                            // queued IMAP `APPEND` cannot lose the
                            // body if Maildir drains while IMAP is
                            // offline or unplugged.
                            let pu = if needs_pack_backup {
                                let body_h =
                                    xxh3_128(&raw).to_le_bytes();
                                let (mime_class, _) =
                                    classify_extra(&raw);
                                Some(
                                    ctx_c
                                        .reader_pool
                                        .try_with_reader(|r| {
                                            write_body_to_pack(
                                            &ctx_c.writer,
                                            r,
                                            Pool::Persistent,
                                            &ctx_c.persistent_dir,
                                            aid,
                                            &raw,
                                            ArticleState::Persistent,
                                            Some(body_h),
                                            mime_class,
                                        )
                                        })?,
                                )
                            } else {
                                None
                            };
                            let flags =
                                marks_to_oplog_flag_str(marks);
                            let arg_json =
                                serde_json::json!(OplogTransferArg {
                                    dst_group: dst_meta_c
                                        .group_name
                                        .clone(),
                                    dst_gid: Some(
                                        dst_meta_c.group_id.get()
                                    ),
                                    aid: Some(aid.get()),
                                    append: true,
                                    flags,
                                })
                                .to_string();
                            let op = NewOplogEntry {
                                group_id: dst_meta_c.group_id,
                                epoch: Epoch::new(ep),
                                artnum: 0,
                                op: OplogOp::Copy,
                                arg: Some(arg_json),
                                base_modseq: None,
                            };
                            (pu, None, Some(op))
                        }
                        other => {
                            return Err(SyncError::ReadOnlyServer(
                                format!(
                                    "cannot write to '{other}' group"
                                ),
                            ));
                        }
                    };
                ctx_c
                    .writer
                    .attach_article_to_group(AttachArticleRequest {
                        group_id: dst_meta_c.group_id,
                        existing_aid: Some(aid),
                        new_message: None,
                        explicit_artnum: None,
                        dedup_in_group: crosspost,
                        sflags,
                        marks,
                        pack_update,
                        maildir,
                        enqueue_oplog: extra_oplog,
                    })
                    .map_err(SyncError::from)
            },
        )
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

        report.count += 1;
        report.aids.push(attached.aid.get());
        report.dst_unread = attached.unread;
        if attached.oplog_seq.is_some() {
            report.oplog_enqueued += 1;
        }
        if is_move {
            source_removals.push((src_num, src_md_opt));
        }
    }

    // Crash-safe step 2: ONLY after every destination copy is
    // durably written and committed in SQLite, remove source rows
    // and enqueue source `sync_oplog` deletion/move.
    if is_move && !source_removals.is_empty() {
        let artnums: Vec<u32> =
            source_removals.iter().map(|&(n, _)| n).collect();
        let mut oplog_ops: Vec<(u32, OplogOp, Option<String>)> =
            Vec::new();
        if same_imap_server {
            let arg = serde_json::json!(OplogTransferArg {
                dst_group: dst_meta.group_name.clone(),
                dst_gid: Some(dst_meta.group_id.get()),
                aid: None,
                append: false,
                flags: String::new(),
            })
            .to_string();
            for &num in &artnums {
                oplog_ops.push((
                    num,
                    OplogOp::Move,
                    Some(arg.clone()),
                ));
            }
        } else if src_meta.server_kind == "imap" {
            let arg = serde_json::json!(OplogExpungeArg {
                mode: "uid_expunge".to_owned(),
                subdir: None,
                filename: None,
                base_prefix: None,
            })
            .to_string();
            for &num in &artnums {
                oplog_ops.push((
                    num,
                    OplogOp::Expunge,
                    Some(arg.clone()),
                ));
            }
        } else if src_meta.server_kind == "maildir" {
            let resolved = resolve_maildir_server(
                &ctx.runtime,
                &src_meta.server_name,
                Some(&src_meta.server_config),
            )?;
            let mode = match resolved.delete_mode {
                MaildirDeleteMode::Unlink => "unlink",
                MaildirDeleteMode::TrashFlag | _ => "trash",
            };
            for (num, md_opt) in &source_removals {
                let arg = md_opt.as_ref().map(|e| {
                    serde_json::json!(OplogExpungeArg {
                        mode: mode.to_owned(),
                        subdir: Some(e.subdir.clone()),
                        filename: Some(e.filename.clone()),
                        base_prefix: Some(e.base_prefix.clone()),
                    })
                    .to_string()
                });
                oplog_ops.push((*num, OplogOp::Expunge, arg));
            }
        }

        let w = ctx.writer.clone();
        let rem = tokio::task::spawn_blocking(move || {
            w.remove_group_articles_local(
                src_gid, src_epoch, artnums, oplog_ops,
            )
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;
        report.src_unread = Some(rem.unread);
        report.oplog_enqueued += rem.oplog_seqs.len();
    }

    Ok(report)
}

pub(crate) async fn load_group_meta(
    reader_pool: &StoreReaderPool,
    gid: GroupId,
) -> Result<GroupViewMeta, SyncError> {
    let pool = reader_pool.clone();
    tokio::task::spawn_blocking(move || {
        pool.try_with_reader(|r| {
            r.group_view_meta(gid)?.ok_or_else(|| {
                SyncError::InvalidArg(format!(
                    "group {} not found",
                    gid.get()
                ))
            })
        })
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

pub(crate) fn ensure_group_writable(
    runtime: &NntpRuntime,
    meta: &GroupViewMeta,
) -> Result<(), SyncError> {
    match meta.server_kind.as_str() {
        "local" => Ok(()),
        "imap" => {
            let resolved = resolve_imap_server(
                runtime,
                &meta.server_name,
                Some(&meta.server_config),
            )?;
            if resolved.read_only {
                return Err(SyncError::ReadOnlyServer(format!(
                    "IMAP server '{}' is read-only",
                    meta.server_name
                )));
            }
            Ok(())
        }
        "maildir" => {
            let resolved = resolve_maildir_server(
                runtime,
                &meta.server_name,
                Some(&meta.server_config),
            )?;
            if resolved.read_only {
                return Err(SyncError::ReadOnlyServer(format!(
                    "Maildir server '{}' is read-only",
                    meta.server_name
                )));
            }
            Ok(())
        }
        other => Err(SyncError::ReadOnlyServer(format!(
            "server '{}' ({other}) is read-only",
            meta.server_name
        ))),
    }
}

pub(crate) fn server_uses_managed_maildir(
    runtime: &NntpRuntime,
    meta: &GroupViewMeta,
) -> bool {
    let cfg = runtime.config();
    if let Some(srv) = cfg.server(&meta.server_name) {
        return srv.effective_body_storage(&cfg.general)
            == BodyStorage::Maildir;
    }
    if meta.server_kind == "local" {
        return cfg.general.body_storage == BodyStorage::Maildir;
    }
    serde_json::from_str::<serde_json::Value>(&meta.server_config)
        .ok()
        .and_then(|v| {
            v.get("body_storage")
                .and_then(serde_json::Value::as_str)
                .map(|s| s == "maildir")
        })
        .unwrap_or(false)
}

async fn resolve_or_create_destination_group(
    ctx: &TransferContext,
    src_meta: &GroupViewMeta,
    dst_spec: &str,
) -> Result<GroupViewMeta, SyncError> {
    let trimmed = dst_spec.trim();
    if trimmed.is_empty() {
        return Err(SyncError::InvalidArg(
            "destination group cannot be empty".to_owned(),
        ));
    }

    // Parse optional `server:group` qualifier (e.g. `local:archive`).
    let (explicit_srv, group_name) = match trimmed.split_once(':') {
        Some((s, g)) if !s.is_empty() && !g.is_empty() => {
            (Some(s.trim()), g.trim())
        }
        _ => (None, trimmed),
    };

    // First try resolving an existing group (by numeric ID or name).
    let pool = ctx.reader_pool.clone();
    let spec_owned = trimmed.to_owned();
    let srv_owned = explicit_srv.map(str::to_owned);
    let gname_owned = group_name.to_owned();
    let src_srv_name = src_meta.server_name.clone();
    let found_gid = tokio::task::spawn_blocking(move || {
        pool.with_reader(|r| {
            if let Some(ref srv) = srv_owned {
                return r.resolve_group_on_server(
                    &gname_owned,
                    Some(srv.as_str()),
                );
            }
            if let Some(gid) = r.resolve_group_on_server(
                &gname_owned,
                Some(src_srv_name.as_str()),
            )? {
                return Ok(Some(gid));
            }
            r.resolve_group(&spec_owned)
        })
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    if let Some(gid) = found_gid {
        return load_group_meta(&ctx.reader_pool, gid).await;
    }

    // Auto-create destination group on the specified server (or
    // source server if writable, otherwise built-in `local`).
    let target_srv = if let Some(s) = explicit_srv {
        s.to_owned()
    } else if matches!(
        src_meta.server_kind.as_str(),
        "local" | "maildir" | "imap"
    ) {
        src_meta.server_name.clone()
    } else {
        BUILTIN_LOCAL_SERVER.to_owned()
    };
    let created = create_writable_group(
        ctx,
        &target_srv,
        group_name,
        Some(LEVEL_DEFAULT_SUBSCRIBED),
    )
    .await?;
    load_group_meta(&ctx.reader_pool, created.group_id).await
}

async fn load_or_fetch_raw_body(
    ctx: &TransferContext,
    src_meta: &GroupViewMeta,
    aid: Aid,
    src_artnum: u32,
) -> Result<Vec<u8>, SyncError> {
    let pool = ctx.reader_pool.clone();
    let w = ctx.writer.clone();
    let local_opt = tokio::task::spawn_blocking(move || {
        pool.try_with_reader(|r| {
            let mut resolver = BodyResolver::with_writer(w);
            resolver.read_raw_for_aid(r, aid, None)
        })
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    if let Some(raw) = local_opt {
        return Ok(raw);
    }

    if src_meta.server_kind == "imap" {
        let resolved = resolve_imap_server(
            &ctx.runtime,
            &src_meta.server_name,
            Some(&src_meta.server_config),
        )?;
        let imap_pool = resolved.pool_in(&ctx.runtime);
        let dl = download_imap_article(
            &ctx.reader_pool,
            aid,
            &resolved,
            Some(&imap_pool),
            &src_meta.group_name,
            src_artnum,
        )
        .await?;
        if let ArticleDownload::Downloaded { raw, .. } = dl {
            return Ok(raw);
        }
    }

    Err(SyncError::InvalidArg(format!(
        "article {} body is not locally cached",
        aid.get()
    )))
}

fn deliver_to_external_maildir_group(
    ctx: &TransferContext,
    dst_meta: &GroupViewMeta,
    marks: ArticleTransferMarks,
    raw: &[u8],
) -> Result<AttachMaildirEntry, SyncError> {
    let resolved = resolve_maildir_server(
        &ctx.runtime,
        &dst_meta.server_name,
        Some(&dst_meta.server_config),
    )?;
    let cached_rel = ctx
        .reader_pool
        .with_reader(|r| r.maildir_folder_state(dst_meta.group_id))?
        .map(|s| s.rel_path);
    let (rel_path, folder_path) = if let Some(rel) = cached_rel {
        let fp = BodyResolver::resolve_maildir_folder_path(
            &dst_meta.server_config,
            &rel,
        )
        .ok_or_else(|| {
            SyncError::InvalidArg(format!(
                "invalid maildir folder path for '{}'",
                dst_meta.group_name
            ))
        })?;
        (rel, fp)
    } else {
        let created = create_folder(
            &resolved.root_path,
            resolved.layout,
            &dst_meta.group_name,
        )?;
        (created.rel_path, created.abs_path)
    };
    let flags = transfer_marks_to_maildir_flags(marks);
    let written = deliver_cross_folder(&folder_path, &flags, raw)?;
    let mtimes = stat_folder_mtimes(&folder_path)?;
    Ok(AttachMaildirEntry {
        subdir: written.subdir.as_str().to_owned(),
        filename: written.filename,
        base_prefix: written.base_prefix,
        uid: written.uid.and_then(|u| i64::try_from(u).ok()),
        disk_flags: written.disk_flags,
        size: written.size,
        mtime_ns: written.mtime_ns,
        rel_path,
        cur_mtime_ns: mtimes.cur_mtime_ns,
        new_mtime_ns: mtimes.new_mtime_ns,
        now: now_unix_secs(),
    })
}

#[allow(clippy::too_many_arguments)]
fn write_body_to_pack(
    store_writer: &StoreWriter,
    reader: &StoreReader,
    pool: Pool,
    pool_dir: &Path,
    aid: Aid,
    raw: &[u8],
    state: ArticleState,
    body_h: Option<[u8; 16]>,
    mime_class: Option<i64>,
) -> Result<AttachPackUpdate, SyncError> {
    let now_secs = now_unix_secs();
    let generation = if pool == Pool::Persistent { 0 } else { 1 };
    let target_limit = match pool {
        Pool::Persistent => PERSISTENT_TARGET_BYTES,
        Pool::Cache => CACHE_TARGET_BYTES,
    };
    let mut target = open_or_create_target_pack(
        store_writer,
        reader,
        &TargetPackOpenSpec {
            pool,
            pool_dir,
            generation,
            dict: None,
            dict_id: 0,
            level: DEFAULT_ZSTD_LEVEL,
            allow_reuse_open: true,
            now_secs,
        },
    )?;
    let rec =
        target.writer.append(aid, RecordKind::ArticleRaw, raw)?;
    let should_seal = target.writer.current_offset() >= target_limit;
    let (final_bytes, final_state, final_sealed) = if should_seal {
        let seal_rep = target.writer.seal()?;
        (seal_rep.file_size as i64, PACK_STATE_SEALED, Some(now_secs))
    } else {
        target.writer.sync()?;
        (target.writer.current_offset() as i64, PACK_STATE_OPEN, None)
    };
    let comp_len = i64::from(rec.comp_len);
    let pack_update = if target.is_new {
        TargetPackUpdate::Upsert(PackMetaUpdate {
            pack_id: target.pack_id,
            pool: pool as i64,
            generation: target.generation,
            path: target.path.display().to_string(),
            dict_id: i64::from(target.dict_id),
            level: i64::from(target.level),
            state: final_state,
            frames: 1,
            bytes: final_bytes,
            live_frames: 1,
            live_bytes: comp_len,
            sealed: final_sealed,
        })
    } else {
        TargetPackUpdate::AppendDelta {
            pack_id: target.pack_id,
            added_frames: 1,
            added_live_bytes: comp_len,
            total_bytes: final_bytes,
            state: final_state,
            sealed: final_sealed,
        }
    };
    Ok(AttachPackUpdate {
        loc: rec.loc,
        state,
        body_h,
        bytes: Some(raw.len() as i64),
        mime_class,
        target_pack: pack_update,
    })
}

const fn marks_to_sflags(marks: ArticleTransferMarks) -> i64 {
    let mut bits = 0i64;
    if marks.read {
        bits |= 1;
    }
    if marks.replied {
        bits |= 2;
    }
    if marks.ticked {
        bits |= 4;
    }
    bits
}

fn marks_to_oplog_flag_str(marks: ArticleTransferMarks) -> String {
    let mut s = String::new();
    if marks.read {
        s.push('S');
    }
    if marks.ticked {
        s.push('F');
    }
    if marks.replied {
        s.push('R');
    }
    if marks.forwarded {
        s.push('P');
    }
    s
}

pub(crate) fn is_reserved_system_group(meta: &GroupViewMeta) -> bool {
    if meta.group_kind == GroupKind::Drafts.as_i64()
        || meta.group_kind == GroupKind::Queue.as_i64()
    {
        return true;
    }
    if meta.server_kind == "local"
        && matches!(
            meta.group_name.to_ascii_lowercase().as_str(),
            "drafts" | "queue"
        )
    {
        return true;
    }
    false
}

pub(crate) async fn resolve_server_by_name(
    reader_pool: &StoreReaderPool,
    server_name: &str,
) -> Result<(ServerId, String, String), SyncError> {
    let pool = reader_pool.clone();
    let name = server_name.to_owned();
    tokio::task::spawn_blocking(move || {
        pool.try_with_reader(|r| {
            let row = r.server_by_name(&name)?.ok_or_else(|| {
                SyncError::InvalidArg(format!(
                    "server '{name}' not found"
                ))
            })?;
            Ok((ServerId::new(row.id), row.kind, row.config))
        })
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;

    use nnus_core::{
        AgentCategoryConfig, AgentConfig, BodyStorage, NnusConfig,
    };
    use nnus_maildir::{MaildirFlags, MaildirSubdir, deliver_atomic};
    use nnus_store::{
        MarkAction, MarkOp, StoreReader, StoreReaderPool, StoreWriter,
    };

    use super::*;
    use crate::lifecycle::run_writable_mail_expiry;
    use crate::maildir::{
        resolve_maildir_server, sync_maildir_server,
    };
    use crate::oplog::drain_pending_oplog;

    #[tokio::test]
    async fn maildir_writeback_archive_managed_and_expiry_work()
    -> Result<(), SyncError> {
        let root = std::env::temp_dir()
            .join(format!("nnus-sync-xfer-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let md_root = root.join("maildir");
        let data_dir = root.join("data");
        let pers_dir = data_dir.join("persistent");
        let cache_dir = root.join("cache");
        fs::create_dir_all(&pers_dir)?;
        fs::create_dir_all(&cache_dir)?;

        let raw1 = concat!(
            "From: alice@example.org\r\n",
            "Message-ID: <m1@example.org>\r\n",
            "Date: Thu, 01 Jan 1970 00:10:00 +0000\r\n",
            "Subject: First\r\n\r\nBody one\r\n"
        );
        let raw2 = concat!(
            "From: bob@example.org\r\n",
            "Message-ID: <m2@example.org>\r\n",
            "Date: Thu, 01 Jan 1970 00:10:00 +0000\r\n",
            "Subject: Second\r\n\r\nBody two\r\n"
        );
        let base1 = "1700000001.M1P1.host,U=11,FMD5=abcdef01";
        let base2 = "1700000002.M2P1.host,U=12,FMD5=abcdef02";
        deliver_atomic(
            &md_root,
            MaildirSubdir::Cur,
            base1,
            &MaildirFlags::parse_str("a"),
            raw1.as_bytes(),
        )?;
        deliver_atomic(
            &md_root,
            MaildirSubdir::Cur,
            base2,
            &MaildirFlags::default(),
            raw2.as_bytes(),
        )?;

        let toml_src = format!(
            concat!(
                "[servers.home-mail]\n",
                "kind = \"maildir\"\n",
                "path = \"{}\"\n",
                "layout = \"nested\"\n",
                "read_only = false\n"
            ),
            md_root.display()
        );
        let cfg = NnusConfig::parse_toml(&toml_src)?;
        let runtime = Arc::new(NntpRuntime::new(cfg));
        let db = data_dir.join("meta.sqlite");
        let writer = StoreWriter::open(&db)?;
        let reader_pool = StoreReaderPool::new(&db, 4);
        let ctx = TransferContext {
            runtime: Arc::clone(&runtime),
            writer: writer.clone(),
            reader_pool: reader_pool.clone(),
            data_dir: data_dir.clone(),
            persistent_dir: pers_dir.clone(),
            cache_dir: cache_dir.clone(),
        };

        let resolved =
            resolve_maildir_server(&runtime, "home-mail", None)?;
        let r = StoreReader::open(&db)?;
        sync_maildir_server(&writer, &r, &resolved, None, false)?;
        let inbox_gid = r
            .resolve_group_on_server("INBOX", Some("home-mail"))?
            .ok_or_else(|| {
                SyncError::InvalidArg("missing INBOX".to_owned())
            })?;
        let aid1 = Aid::new(
            r.lookup_by_mid("<m1@example.org>")?
                .ok_or_else(|| {
                    SyncError::InvalidArg("missing m1".to_owned())
                })?
                .aid,
        );
        let aid2 = Aid::new(
            r.lookup_by_mid("<m2@example.org>")?
                .ok_or_else(|| {
                    SyncError::InvalidArg("missing m2".to_owned())
                })?
                .aid,
        );

        // 1. Mark m1 read + ticked -> drains sync_oplog preserving
        // `,U=11,FMD5=abcdef01` and custom lowercase `a`.
        let aid1_u32 = u32::try_from(aid1.get()).unwrap_or(0);
        writer.apply_mark_batch(
            inbox_gid,
            vec![aid1_u32],
            MarkAction::Read,
        )?;
        let drained = drain_pending_oplog(
            &runtime,
            &writer,
            &reader_pool,
            Some(inbox_gid),
        )
        .await?;
        assert_eq!(drained.rows_completed, 1);
        assert!(
            md_root
                .join("cur")
                .join(format!("{base1}:2,Sa"))
                .is_file()
        );

        // Next Maildir scan fast-skips cleanly with zero echo.
        let rescan =
            sync_maildir_server(&writer, &r, &resolved, None, false)?;
        assert_eq!(rescan.groups_skipped, 1);

        // 2. Cross-backend archive move:
        // Maildir -> local:archive.2026 (.nnpk).
        let moved = execute_article_move(
            &ctx,
            inbox_gid,
            &[aid1],
            "local:archive.2026",
        )
        .await?;
        assert_eq!(moved.count, 1);
        let mut resolver = BodyResolver::new();
        let archived_raw = resolver
            .read_raw_for_aid(&r, aid1, None)?
            .unwrap_or_default();
        assert_eq!(archived_raw, raw1.as_bytes());
        // Source Maildir oplog marks original `:2,STa` (trash-flag).
        let d2 = drain_pending_oplog(
            &runtime,
            &writer,
            &reader_pool,
            Some(inbox_gid),
        )
        .await?;
        assert_eq!(d2.rows_completed, 1);
        assert!(
            md_root
                .join("cur")
                .join(format!("{base1}:2,STa"))
                .is_file()
        );
        // `G x` expunges trashed file.
        let exp = expunge_writable_group(&ctx, inbox_gid).await?;
        assert_eq!(exp.expunged, 1);

        // 3. Writable mail E-expiry archives m2 to managed Maildir
        // when general.body_storage = Maildir.
        let mut cfg2 = runtime.config();
        cfg2.general.body_storage = BodyStorage::Maildir;
        runtime.replace_config(cfg2);
        let pairs =
            r.group_article_artnums_for_aids(inbox_gid, &[aid2])?;
        writer.apply_marks(
            inbox_gid,
            vec![pairs[0].1],
            MarkOp::Expirable,
        )?;
        let mut agent = AgentConfig::default();
        agent.categories.insert(
            "default".to_owned(),
            AgentCategoryConfig {
                mail_expiry_target: Some(
                    "local:managed-archive".to_owned(),
                ),
                expirable_wait_days: 0,
                ..AgentCategoryConfig::default()
            },
        );
        let mrep = run_writable_mail_expiry(
            &ctx,
            &agent,
            &[inbox_gid],
            true,
            None,
        )
        .await?;
        assert_eq!(mrep.mail_archived, 1);
        let managed_gid = r
            .resolve_group_on_server(
                "managed-archive",
                Some("local"),
            )?
            .ok_or_else(|| {
                SyncError::InvalidArg("missing managed".to_owned())
            })?;
        assert_eq!(r.group_article_count(managed_gid)?, 1);
        let mut resolver2 = BodyResolver::new();
        assert_eq!(
            resolver2.read_raw_for_aid(&r, aid2, None)?,
            Some(raw2.as_bytes().to_vec())
        );

        // 4. Writable group lifecycle: create, rename, delete guard.
        let created = create_writable_group(
            &ctx,
            "home-mail",
            "Work/Temp",
            None,
        )
        .await?;
        let renamed =
            rename_writable_group(&ctx, created.group_id, "Work/Old")
                .await?;
        assert_eq!(renamed.old_name, "Work/Temp");
        let deleted =
            delete_writable_group(&ctx, created.group_id, false)
                .await?;
        assert_eq!(deleted.group_id, created.group_id);

        // Non-empty delete without force fails with GroupNotEmpty.
        let err =
            delete_writable_group(&ctx, managed_gid, false).await;
        assert!(matches!(err, Err(SyncError::GroupNotEmpty(_))));

        writer.shutdown()?;
        let _ = fs::remove_dir_all(&root);
        Ok(())
    }
}
