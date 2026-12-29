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
//! - **Write-guard**: NNTP, Feed, SMTP, and `read_only = true`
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

mod delivery;
mod groups;
mod helpers;
mod import;
#[cfg(test)]
mod tests;

use std::path::PathBuf;

use nnus_core::{Aid, Epoch, GroupId, MaildirDeleteMode};
use nnus_store::{OplogOp, StoreReaderPool, StoreWriter};
use serde::Serialize;

use crate::SyncError;
use crate::maildir::resolve_maildir_server;
use crate::nntp::NntpRuntime;
use crate::oplog::OplogExpungeArg;

use delivery::execute_article_transfer;
pub use groups::{
    GroupCreateOutcome, GroupDeleteOutcome, GroupExpungeOutcome,
    GroupRenameOutcome, create_writable_group, delete_writable_group,
    expunge_writable_group, rename_writable_group,
};
pub(crate) use helpers::{
    ensure_group_writable, is_reserved_system_group, load_group_meta,
    resolve_server_by_name,
};
pub use import::execute_article_import;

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
/// destination is non-writable (`nntp`, `feed`, or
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
/// non-writable (`nntp`, `feed`, or `read_only = true`), or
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
