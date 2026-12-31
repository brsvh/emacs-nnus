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

//! Cross-backend and same-backend article delivery, `.nnpk` /
//! Maildir persistence, and source-group move cleanup.

use std::path::Path;

use nnus_core::{
    Aid, Epoch, GroupId, MaildirDeleteMode, now_unix_secs,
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
    AttachMaildirEntry, AttachPackUpdate, GroupViewMeta,
    NewOplogEntry, OplogOp, PACK_STATE_OPEN, PACK_STATE_SEALED,
    PackMetaUpdate, StoreReader, StoreReaderPool, StoreWriter,
    TargetPackUpdate,
};
use xxhash_rust::xxh3::xxh3_128;

use crate::SyncError;
use crate::body::BodyResolver;
use crate::imap::{download_imap_article, resolve_imap_server};
use crate::lifecycle::target::{
    TargetPackOpenSpec, lock_pack_pool_write,
    open_or_create_target_pack,
};
use crate::maildir::{
    deliver_to_managed_maildir, resolve_maildir_server,
    transfer_marks_to_maildir_flags,
};
use crate::nntp::{ArticleDownload, classify_extra};
use crate::oplog::{OplogExpungeArg, OplogTransferArg};

use super::helpers::{
    ensure_group_writable, load_group_meta, marks_to_oplog_flag_str,
    marks_to_sflags, resolve_or_create_destination_group,
    server_uses_managed_maildir,
};
use super::{ArticleTransferReport, TransferContext};

type TransferSourceItem = (
    Aid,
    u32,
    ArticleTransferMarks,
    Option<nnus_store::MaildirEntryRow>,
);

async fn load_transfer_source_items(
    reader_pool: &StoreReaderPool,
    src_gid: GroupId,
    aids: &[Aid],
) -> Result<(Epoch, Vec<TransferSourceItem>), SyncError> {
    let pool = reader_pool.clone();
    let aids_vec = aids.to_vec();
    tokio::task::spawn_blocking(move || -> Result<_, SyncError> {
        pool.try_with_reader(|r| {
            let st = r.group_sync_state(src_gid)?;
            let ep = Epoch::new(st.epoch);
            let pairs =
                r.group_article_artnums_for_aids(src_gid, &aids_vec)?;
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
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

struct SameImapAttachSpec<'a> {
    src_gid: GroupId,
    src_epoch: Epoch,
    src_num: u32,
    dst_meta: &'a GroupViewMeta,
    aid: Aid,
    marks: ArticleTransferMarks,
    sflags: i64,
    is_move: bool,
    crosspost: bool,
}

async fn attach_same_imap_article(
    ctx: &TransferContext,
    spec: &SameImapAttachSpec<'_>,
) -> Result<nnus_store::AttachArticleResult, SyncError> {
    let op_kind = if spec.is_move {
        OplogOp::Move
    } else {
        OplogOp::Copy
    };
    let arg = serde_json::json!(OplogTransferArg {
        dst_group: spec.dst_meta.group_name.clone(),
        dst_gid: Some(spec.dst_meta.group_id.get()),
        aid: Some(spec.aid.get()),
        append: false,
        flags: marks_to_oplog_flag_str(spec.marks),
    })
    .to_string();
    let w = ctx.writer.clone();
    let dst_gid = spec.dst_meta.group_id;
    let src_gid = spec.src_gid;
    let src_epoch = spec.src_epoch;
    let src_num = spec.src_num;
    let aid = spec.aid;
    let marks = spec.marks;
    let sflags = spec.sflags;
    let is_move = spec.is_move;
    let crosspost = spec.crosspost;
    tokio::task::spawn_blocking(move || {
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
                    arg: Some(arg),
                    base_modseq: None,
                })
            },
        })
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
    .map_err(SyncError::from)
}

struct PreparedCrossDelivery {
    pack_update: Option<AttachPackUpdate>,
    maildir: Option<AttachMaildirEntry>,
    extra_oplog: Option<NewOplogEntry>,
}

struct CrossBackendDeliverSpec<'a> {
    dst_meta: &'a GroupViewMeta,
    use_managed_md: bool,
    aid: Aid,
    marks: ArticleTransferMarks,
    sflags: i64,
    crosspost: bool,
    raw: Vec<u8>,
}

async fn deliver_and_attach_cross_backend(
    ctx: &TransferContext,
    spec: CrossBackendDeliverSpec<'_>,
) -> Result<nnus_store::AttachArticleResult, SyncError> {
    let ctx_c = ctx.clone();
    let dst_meta_c = spec.dst_meta.clone();
    let use_managed_md = spec.use_managed_md;
    let aid = spec.aid;
    let marks = spec.marks;
    let sflags = spec.sflags;
    let crosspost = spec.crosspost;
    let raw = spec.raw;
    tokio::task::spawn_blocking(move || -> Result<_, SyncError> {
        let _pack_guard = match dst_meta_c.server_kind.as_str() {
            "local" if !use_managed_md => {
                Some(lock_pack_pool_write(Pool::Persistent))
            }
            "imap" => Some(lock_pack_pool_write(Pool::Persistent)),
            _ => None,
        };
        let prepared = prepare_cross_backend_delivery(
            &ctx_c,
            &dst_meta_c,
            use_managed_md,
            aid,
            marks,
            &raw,
        )?;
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
                pack_update: prepared.pack_update,
                maildir: prepared.maildir,
                enqueue_oplog: prepared.extra_oplog,
            })
            .map_err(SyncError::from)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

fn prepare_cross_backend_delivery(
    ctx: &TransferContext,
    dst_meta: &GroupViewMeta,
    use_managed_md: bool,
    aid: Aid,
    marks: ArticleTransferMarks,
    raw: &[u8],
) -> Result<PreparedCrossDelivery, SyncError> {
    match dst_meta.server_kind.as_str() {
        "maildir" => {
            let md = deliver_to_external_maildir_group(
                ctx, dst_meta, marks, raw,
            )?;
            Ok(PreparedCrossDelivery {
                pack_update: None,
                maildir: Some(md),
                extra_oplog: None,
            })
        }
        "local" if use_managed_md => {
            let md = deliver_to_managed_maildir(
                &ctx.data_dir,
                &dst_meta.server_name,
                &dst_meta.group_name,
                marks,
                raw,
            )?;
            Ok(PreparedCrossDelivery {
                pack_update: None,
                maildir: Some(md),
                extra_oplog: None,
            })
        }
        "local" => {
            let pu = persist_raw_for_transfer(ctx, aid, raw)?;
            Ok(PreparedCrossDelivery {
                pack_update: Some(pu),
                maildir: None,
                extra_oplog: None,
            })
        }
        "imap" => {
            let (ep, needs_pack_backup) =
                ctx.reader_pool.try_with_reader(|r| {
                    let ep =
                        r.group_sync_state(dst_meta.group_id)?.epoch;
                    let has_loc = r
                        .article_loc_hint(aid)?
                        .and_then(|h| h.loc)
                        .is_some();
                    Ok::<_, SyncError>((ep, !has_loc))
                })?;
            // When copying or moving from an external Maildir (where
            // `article.loc` is NULL) to IMAP, durably persist the raw
            // bytes into `.nnpk` `Pool::Persistent` BEFORE removing
            // the Maildir source so the queued IMAP `APPEND` cannot
            // lose the body if Maildir drains while IMAP is offline
            // or unplugged.
            let pu = if needs_pack_backup {
                Some(persist_raw_for_transfer(ctx, aid, raw)?)
            } else {
                None
            };
            let arg_json = serde_json::json!(OplogTransferArg {
                dst_group: dst_meta.group_name.clone(),
                dst_gid: Some(dst_meta.group_id.get()),
                aid: Some(aid.get()),
                append: true,
                flags: marks_to_oplog_flag_str(marks),
            })
            .to_string();
            let op = NewOplogEntry {
                group_id: dst_meta.group_id,
                epoch: Epoch::new(ep),
                artnum: 0,
                op: OplogOp::Copy,
                arg: Some(arg_json),
                base_modseq: None,
            };
            Ok(PreparedCrossDelivery {
                pack_update: pu,
                maildir: None,
                extra_oplog: Some(op),
            })
        }
        other => Err(SyncError::ReadOnlyServer(format!(
            "cannot write to '{other}' group"
        ))),
    }
}

fn persist_raw_for_transfer(
    ctx: &TransferContext,
    aid: Aid,
    raw: &[u8],
) -> Result<AttachPackUpdate, SyncError> {
    let body_h = xxh3_128(raw).to_le_bytes();
    let (mime_class, _) = classify_extra(raw);
    ctx.reader_pool.try_with_reader(|r| {
        write_body_to_pack(
            &ctx.writer,
            r,
            &PackWriteSpec {
                pool: Pool::Persistent,
                pool_dir: &ctx.persistent_dir,
                aid,
                raw,
                state: ArticleState::Persistent,
                body_h: Some(body_h),
                mime_class,
            },
        )
    })
}

async fn remove_moved_source_articles(
    ctx: &TransferContext,
    src_gid: GroupId,
    src_epoch: Epoch,
    src_meta: &GroupViewMeta,
    dst_meta: &GroupViewMeta,
    same_imap_server: bool,
    source_removals: &[(u32, Option<nnus_store::MaildirEntryRow>)],
) -> Result<nnus_store::RemoveArticlesResult, SyncError> {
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
            oplog_ops.push((num, OplogOp::Move, Some(arg.clone())));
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
        for (num, md_opt) in source_removals {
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
    tokio::task::spawn_blocking(move || {
        w.remove_group_articles_local(
            src_gid, src_epoch, artnums, oplog_ops,
        )
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
    .map_err(SyncError::from)
}

pub(super) async fn execute_article_transfer(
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
        && !matches!(
            src_meta.server_kind.as_str(),
            "maildir" | "imap" | "local"
        )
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
    let (src_epoch, items) =
        load_transfer_source_items(&ctx.reader_pool, src_gid, aids)
            .await?;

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
        let attached = if same_imap_server {
            attach_same_imap_article(
                ctx,
                &SameImapAttachSpec {
                    src_gid,
                    src_epoch,
                    src_num,
                    dst_meta: &dst_meta,
                    aid,
                    marks,
                    sflags,
                    is_move,
                    crosspost,
                },
            )
            .await?
        } else {
            let raw =
                load_or_fetch_raw_body(ctx, &src_meta, aid, src_num)
                    .await?;
            deliver_and_attach_cross_backend(
                ctx,
                CrossBackendDeliverSpec {
                    dst_meta: &dst_meta,
                    use_managed_md,
                    aid,
                    marks,
                    sflags,
                    crosspost,
                    raw,
                },
            )
            .await?
        };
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
        let rem = remove_moved_source_articles(
            ctx,
            src_gid,
            src_epoch,
            &src_meta,
            &dst_meta,
            same_imap_server,
            &source_removals,
        )
        .await?;
        report.src_unread = Some(rem.unread);
        report.oplog_enqueued += rem.oplog_seqs.len();
    }

    Ok(report)
}

pub(super) fn deliver_to_external_maildir_group(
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

pub(super) struct PackWriteSpec<'a> {
    pub(super) pool: Pool,
    pub(super) pool_dir: &'a Path,
    pub(super) aid: Aid,
    pub(super) raw: &'a [u8],
    pub(super) state: ArticleState,
    pub(super) body_h: Option<[u8; 16]>,
    pub(super) mime_class: Option<i64>,
}

pub(super) fn write_body_to_pack(
    store_writer: &StoreWriter,
    reader: &StoreReader,
    spec: &PackWriteSpec<'_>,
) -> Result<AttachPackUpdate, SyncError> {
    let pool = spec.pool;
    let pool_dir = spec.pool_dir;
    let aid = spec.aid;
    let raw = spec.raw;
    let state = spec.state;
    let body_h = spec.body_h;
    let mime_class = spec.mime_class;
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
