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

//! Writable group/folder lifecycle (`G m` create, `G r` rename,
//! `G DEL` / Browse `<delete>` delete, `G x` expunge) across
//! `local`, `maildir`, and `imap` backends.

use nnus_core::{GroupId, now_unix_secs};
use nnus_imap::ExamineOptions;
use nnus_maildir::{
    create_folder, delete_folder, expunge_trashed, rename_folder,
    stat_folder_mtimes,
};
use nnus_store::{
    GroupKind, LEVEL_DEFAULT_SUBSCRIBED, validate_group_level,
};
use serde::Serialize;

use super::{
    TransferContext, ensure_group_writable, is_reserved_system_group,
    load_group_meta, resolve_server_by_name,
};
use crate::SyncError;
use crate::body::BodyResolver;
use crate::imap::resolve_imap_server;
use crate::maildir::resolve_maildir_server;

/// Result of [`create_writable_group`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupCreateOutcome {
    /// Created `group_info.id`.
    pub group_id: GroupId,
    /// Owning server name.
    pub server: String,
    /// Created group/folder name.
    pub name: String,
    /// Assigned subscription level.
    pub level: i64,
}

/// Result of [`rename_writable_group`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupRenameOutcome {
    /// Renamed `group_info.id`.
    pub group_id: GroupId,
    /// Previous group name.
    pub old_name: String,
    /// New group name.
    pub name: String,
}

/// Result of [`delete_writable_group`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupDeleteOutcome {
    /// Deleted `group_info.id`.
    pub group_id: GroupId,
    /// Pending `sync_oplog` rows cleared during deletion.
    pub cleared_oplog: usize,
}

/// Result of [`expunge_writable_group`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GroupExpungeOutcome {
    /// Target `group_info.id`.
    pub group_id: GroupId,
    /// Number of trashed/deleted messages expunged.
    pub expunged: usize,
}

/// Create a new writable folder/mailbox/archive group (`G m`).
///
/// Rejects `nntp`, `rss`, `smtp`, `read_only = true` servers, and
/// collisions with reserved `local` system groups (`drafts`/`queue`).
///
/// # Cancellation
///
/// Dropping mid-IMAP `CREATE` discards the pooled socket; if the
/// server already processed `CREATE`, the next active-list sync
/// discovers the mailbox cleanly.
///
/// # Errors
///
/// Returns [`SyncError::ReadOnlyServer`] for non-writable servers or
/// [`SyncError`] on backend or SQLite error.
pub async fn create_writable_group(
    ctx: &TransferContext,
    server_name: &str,
    group_name: &str,
    level: Option<i64>,
) -> Result<GroupCreateOutcome, SyncError> {
    let trimmed = group_name.trim();
    if trimmed.is_empty() {
        return Err(SyncError::InvalidArg(
            "group name cannot be empty".to_owned(),
        ));
    }
    let lv = validate_group_level(
        level.unwrap_or(LEVEL_DEFAULT_SUBSCRIBED),
    )?;
    let (sid, kind, cfg_json) =
        resolve_server_by_name(&ctx.reader_pool, server_name).await?;

    match kind.as_str() {
        "local" => {
            if matches!(
                trimmed.to_ascii_lowercase().as_str(),
                "drafts" | "queue"
            ) {
                return Err(SyncError::InvalidArg(format!(
                    "cannot create reserved system group '{trimmed}'"
                )));
            }
            let w = ctx.writer.clone();
            let name = trimmed.to_owned();
            let gid = tokio::task::spawn_blocking(move || {
                w.ensure_group_with_level(
                    sid,
                    &name,
                    GroupKind::Archive.as_i64(),
                    lv,
                )
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??;
            Ok(GroupCreateOutcome {
                group_id: gid,
                server: server_name.to_owned(),
                name: trimmed.to_owned(),
                level: lv,
            })
        }
        "maildir" => {
            let resolved = resolve_maildir_server(
                &ctx.runtime,
                server_name,
                Some(&cfg_json),
            )?;
            if resolved.read_only {
                return Err(SyncError::ReadOnlyServer(format!(
                    "Maildir server '{server_name}' is read-only"
                )));
            }
            let name = trimmed.to_owned();
            let w = ctx.writer.clone();
            let gid = tokio::task::spawn_blocking(
                move || -> Result<GroupId, SyncError> {
                    let created = create_folder(
                        &resolved.root_path,
                        resolved.layout,
                        &name,
                    )?;
                    let mtimes =
                        stat_folder_mtimes(&created.abs_path)?;
                    let gid = w.ensure_group_with_level(
                        sid,
                        &name,
                        GroupKind::Mailbox.as_i64(),
                        lv,
                    )?;
                    w.upsert_maildir_folder_state(
                        gid,
                        created.rel_path,
                        mtimes.cur_mtime_ns,
                        mtimes.new_mtime_ns,
                        now_unix_secs(),
                    )?;
                    Ok(gid)
                },
            )
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??;
            Ok(GroupCreateOutcome {
                group_id: gid,
                server: server_name.to_owned(),
                name: trimmed.to_owned(),
                level: lv,
            })
        }
        "imap" => {
            let resolved = resolve_imap_server(
                &ctx.runtime,
                server_name,
                Some(&cfg_json),
            )?;
            if resolved.read_only {
                return Err(SyncError::ReadOnlyServer(format!(
                    "IMAP server '{server_name}' is read-only"
                )));
            }
            let pool = resolved.rw_pool_in(&ctx.runtime);
            let mut pooled = pool.acquire().await?;
            let create_res = match pooled.conn_mut() {
                Some(c) => c.create_mailbox(trimmed).await,
                None => Err(nnus_imap::ImapError::ConnectionPoisoned),
            };
            if let Err(err) = create_res {
                pooled.discard();
                return Err(SyncError::Imap(err));
            }
            let w = ctx.writer.clone();
            let name = trimmed.to_owned();
            let gid = tokio::task::spawn_blocking(move || {
                w.ensure_group_with_level(
                    sid,
                    &name,
                    GroupKind::Mailbox.as_i64(),
                    lv,
                )
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??;
            Ok(GroupCreateOutcome {
                group_id: gid,
                server: server_name.to_owned(),
                name: trimmed.to_owned(),
                level: lv,
            })
        }
        other => Err(SyncError::ReadOnlyServer(format!(
            "cannot create groups on '{other}' server '{server_name}'"
        ))),
    }
}

/// Rename a writable folder/mailbox/archive group (`G r`).
///
/// # Cancellation
///
/// Dropping mid-IMAP `RENAME` discards the pooled socket; local
/// SQLite rename runs only after the backend rename succeeds.
///
/// # Errors
///
/// Returns [`SyncError::ReadOnlyServer`] for non-writable servers or
/// reserved `drafts`/`queue` groups, or [`SyncError`] on backend or
/// SQLite error.
pub async fn rename_writable_group(
    ctx: &TransferContext,
    group_id: GroupId,
    new_name: &str,
) -> Result<GroupRenameOutcome, SyncError> {
    let trimmed = new_name.trim();
    if trimmed.is_empty() {
        return Err(SyncError::InvalidArg(
            "new group name cannot be empty".to_owned(),
        ));
    }
    let meta = load_group_meta(&ctx.reader_pool, group_id).await?;
    ensure_group_writable(&ctx.runtime, &meta)?;
    if is_reserved_system_group(&meta) {
        return Err(SyncError::ReadOnlyServer(format!(
            "cannot rename built-in system group '{}'",
            meta.group_name
        )));
    }
    if meta.server_kind == "local"
        && matches!(
            trimmed.to_ascii_lowercase().as_str(),
            "drafts" | "queue"
        )
    {
        return Err(SyncError::InvalidArg(format!(
            "cannot rename group to reserved name '{trimmed}'"
        )));
    }

    let mut new_rel: Option<String> = None;
    match meta.server_kind.as_str() {
        "maildir" => {
            let resolved = resolve_maildir_server(
                &ctx.runtime,
                &meta.server_name,
                Some(&meta.server_config),
            )?;
            let pool = ctx.reader_pool.clone();
            let old_name = meta.group_name.clone();
            let target_name = trimmed.to_owned();
            let rel = tokio::task::spawn_blocking(
                move || -> Result<String, SyncError> {
                    let old_rel = pool
                        .with_reader(|r| {
                            r.maildir_folder_state(group_id)
                        })?
                        .map(|s| s.rel_path)
                        .unwrap_or(old_name);
                    let moved = rename_folder(
                        &resolved.root_path,
                        resolved.layout,
                        &old_rel,
                        &target_name,
                    )?;
                    Ok(moved.rel_path)
                },
            )
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??;
            new_rel = Some(rel);
        }
        "imap" => {
            let resolved = resolve_imap_server(
                &ctx.runtime,
                &meta.server_name,
                Some(&meta.server_config),
            )?;
            let pool = resolved.rw_pool_in(&ctx.runtime);
            let mut pooled = pool.acquire().await?;
            let ren_res = match pooled.conn_mut() {
                Some(c) => {
                    c.rename_mailbox(&meta.group_name, trimmed).await
                }
                None => Err(nnus_imap::ImapError::ConnectionPoisoned),
            };
            if let Err(err) = ren_res {
                pooled.discard();
                return Err(SyncError::Imap(err));
            }
        }
        "local" => {}
        _ => {}
    }

    let w = ctx.writer.clone();
    let target = trimmed.to_owned();
    let old_name = tokio::task::spawn_blocking(move || {
        w.rename_group(group_id, target, new_rel)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    Ok(GroupRenameOutcome {
        group_id,
        old_name,
        name: trimmed.to_owned(),
    })
}

/// Delete a writable folder/mailbox/archive group (`G DEL` /
/// `G <delete>` / Browse `<delete>`).
///
/// Refuses non-empty groups unless `force` is `true`, and always
/// refuses `nntp`, `rss`, `read_only = true`, and built-in
/// `drafts`/`queue` groups.
///
/// # Cancellation
///
/// Dropping mid-IMAP `DELETE` discards the pooled socket; SQLite
/// cascade deletion runs only after the backend deletion returns.
///
/// # Errors
///
/// Returns [`SyncError::ReadOnlyServer`],
/// [`SyncError::GroupNotEmpty`], or backend/SQLite errors.
pub async fn delete_writable_group(
    ctx: &TransferContext,
    group_id: GroupId,
    force: bool,
) -> Result<GroupDeleteOutcome, SyncError> {
    let meta = load_group_meta(&ctx.reader_pool, group_id).await?;
    ensure_group_writable(&ctx.runtime, &meta)?;
    if is_reserved_system_group(&meta) {
        return Err(SyncError::ReadOnlyServer(format!(
            "cannot delete built-in system group '{}'",
            meta.group_name
        )));
    }

    let pool = ctx.reader_pool.clone();
    let msg_count = tokio::task::spawn_blocking(move || {
        pool.with_reader(|r| r.group_article_count(group_id))
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    if msg_count > 0 && !force {
        return Err(SyncError::GroupNotEmpty(format!(
            concat!(
                "group '{}' still contains {} message(s); ",
                "pass force to delete"
            ),
            meta.group_name, msg_count
        )));
    }

    match meta.server_kind.as_str() {
        "maildir" => {
            let resolved = resolve_maildir_server(
                &ctx.runtime,
                &meta.server_name,
                Some(&meta.server_config),
            )?;
            let pool = ctx.reader_pool.clone();
            let gname = meta.group_name.clone();
            tokio::task::spawn_blocking(
                move || -> Result<(), SyncError> {
                    let rel = pool
                        .with_reader(|r| {
                            r.maildir_folder_state(group_id)
                        })?
                        .map(|s| s.rel_path)
                        .unwrap_or(gname);
                    delete_folder(&resolved.root_path, &rel, force)?;
                    Ok(())
                },
            )
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??;
        }
        "imap" => {
            let resolved = resolve_imap_server(
                &ctx.runtime,
                &meta.server_name,
                Some(&meta.server_config),
            )?;
            let pool = resolved.rw_pool_in(&ctx.runtime);
            let mut pooled = pool.acquire().await?;
            let del_res = match pooled.conn_mut() {
                Some(c) => c.delete_mailbox(&meta.group_name).await,
                None => Err(nnus_imap::ImapError::ConnectionPoisoned),
            };
            if let Err(err) = del_res {
                pooled.discard();
                return Err(SyncError::Imap(err));
            }
        }
        "local" => {}
        _ => {}
    }

    let w = ctx.writer.clone();
    let del = tokio::task::spawn_blocking(move || {
        w.delete_group_cascade(group_id)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    Ok(GroupDeleteOutcome {
        group_id,
        cleared_oplog: del.cleared_oplog,
    })
}

/// Permanently expunge trashed/deleted messages in a writable group
/// (`G x`).
///
/// On Maildir, unlinks `:2,...T` files and updates folder `mtime`s.
/// On IMAP, selects the mailbox and executes `EXPUNGE`.
///
/// # Cancellation
///
/// Dropping mid-IMAP `EXPUNGE` discards the pooled socket; on
/// Maildir, the blocking unlink pass runs to completion before
/// updating folder `mtime`s.
///
/// # Errors
///
/// Returns [`SyncError::ReadOnlyServer`] for non-writable servers or
/// [`SyncError`] on backend error.
pub async fn expunge_writable_group(
    ctx: &TransferContext,
    group_id: GroupId,
) -> Result<GroupExpungeOutcome, SyncError> {
    let meta = load_group_meta(&ctx.reader_pool, group_id).await?;
    ensure_group_writable(&ctx.runtime, &meta)?;

    match meta.server_kind.as_str() {
        "maildir" => {
            let pool = ctx.reader_pool.clone();
            let w = ctx.writer.clone();
            let cfg_json = meta.server_config.clone();
            let expunged = tokio::task::spawn_blocking(
                move || -> Result<usize, SyncError> {
                    let st = pool.with_reader(|r| {
                        r.maildir_folder_state(group_id)
                    })?;
                    let rel = st
                        .map(|s| s.rel_path)
                        .unwrap_or_else(|| ".".to_owned());
                    let folder_path =
                        BodyResolver::resolve_maildir_folder_path(
                            &cfg_json, &rel,
                        )
                        .ok_or_else(|| {
                            SyncError::InvalidArg(format!(
                                "missing maildir path for group {}",
                                group_id.get()
                            ))
                        })?;
                    let removed = expunge_trashed(&folder_path)?;
                    if !removed.is_empty()
                        && let Ok(mtimes) =
                            stat_folder_mtimes(&folder_path)
                    {
                        let _ = w.upsert_maildir_folder_state(
                            group_id,
                            rel,
                            mtimes.cur_mtime_ns,
                            mtimes.new_mtime_ns,
                            now_unix_secs(),
                        );
                    }
                    Ok(removed.len())
                },
            )
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??;
            Ok(GroupExpungeOutcome { group_id, expunged })
        }
        "imap" => {
            let resolved = resolve_imap_server(
                &ctx.runtime,
                &meta.server_name,
                Some(&meta.server_config),
            )?;
            let pool = resolved.rw_pool_in(&ctx.runtime);
            let mut pooled = pool.acquire().await?;
            let exp_res = match pooled.conn_mut() {
                Some(c) => {
                    c.select(
                        &meta.group_name,
                        &ExamineOptions {
                            condstore: true,
                            qresync: None,
                        },
                    )
                    .await?;
                    c.expunge().await
                }
                None => Err(nnus_imap::ImapError::ConnectionPoisoned),
            };
            let seqs = match exp_res {
                Ok(v) => v,
                Err(err) => {
                    pooled.discard();
                    return Err(SyncError::Imap(err));
                }
            };
            Ok(GroupExpungeOutcome {
                group_id,
                expunged: seqs,
            })
        }
        "local" => Ok(GroupExpungeOutcome {
            group_id,
            expunged: 0,
        }),
        other => Err(SyncError::ReadOnlyServer(format!(
            "cannot expunge '{other}' group"
        ))),
    }
}
