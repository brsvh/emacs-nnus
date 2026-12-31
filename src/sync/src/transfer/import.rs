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

//! Raw RFC 5322 article import and creation (`B i`, `B I`) into
//! writable `local` and `maildir` groups.

use nnus_core::{Aid, Epoch, GroupId, now_unix_secs};
use nnus_pack::Pool;
use nnus_store::{
    ArticleState, ArticleTransferMarks, AttachArticleRequest,
    AttachNewMessage, NewOplogEntry, OplogOp, mid_hash,
};
use nnus_thread::{ReferredStitchItem, stitch_referred_articles};
use xxhash_rust::xxh3::xxh3_128;

use crate::SyncError;
use crate::lifecycle::target::lock_pack_pool_write;
use crate::maildir::deliver_to_managed_maildir;
use crate::nntp::{classify_extra, parse_rfc5322_headers};
use crate::oplog::OplogTransferArg;

use super::delivery::{
    PackWriteSpec, deliver_to_external_maildir_group,
    write_body_to_pack,
};
use super::helpers::{
    ensure_group_writable, load_group_meta,
    server_uses_managed_maildir,
};
use super::{ArticleTransferReport, TransferContext};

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
            let _pack_guard = match dst_meta_c.server_kind.as_str() {
                "local" if !use_managed_md => {
                    Some(lock_pack_pool_write(Pool::Persistent))
                }
                "imap" => Some(lock_pack_pool_write(Pool::Cache)),
                _ => None,
            };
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
                                    &PackWriteSpec {
                                        pool: Pool::Persistent,
                                        pool_dir: &ctx_c
                                            .persistent_dir,
                                        aid: Aid::new(0),
                                        raw: &raw,
                                        state:
                                            ArticleState::Persistent,
                                        body_h: Some(body_h),
                                        mime_class,
                                    },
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
                                    &PackWriteSpec {
                                        pool: Pool::Cache,
                                        pool_dir: &ctx_c.cache_dir,
                                        aid: Aid::new(0),
                                        raw: &raw,
                                        state: ArticleState::Fetched,
                                        body_h: Some(body_h),
                                        mime_class,
                                    },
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
