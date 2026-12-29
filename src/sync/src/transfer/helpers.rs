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

//! Shared group metadata, write-permission guards, managed Maildir
//! detection, destination auto-creation, and mark-flag helpers.

use nnus_core::{BodyStorage, GroupId, ServerId};
use nnus_store::{
    ArticleTransferMarks, BUILTIN_LOCAL_SERVER, GroupKind,
    GroupViewMeta, LEVEL_DEFAULT_SUBSCRIBED, StoreReaderPool,
};

use crate::SyncError;
use crate::imap::resolve_imap_server;
use crate::maildir::resolve_maildir_server;
use crate::nntp::NntpRuntime;

use super::TransferContext;
use super::groups::create_writable_group;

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

pub(super) async fn resolve_or_create_destination_group(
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

pub(super) const fn marks_to_sflags(
    marks: ArticleTransferMarks,
) -> i64 {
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

pub(super) fn marks_to_oplog_flag_str(
    marks: ArticleTransferMarks,
) -> String {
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
