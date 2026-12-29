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

//! Writable group lifecycle RPC handlers: `group.create` (`G m`),
//! `group.rename` (`G r`), `group.delete` (`G DEL` / Browse
//! `<delete>`), and `group.expunge` (`G x`).

use std::sync::Arc;

use nnus_core::GroupId;
use nnus_proto::{
    GroupCreateParams, GroupCreateResult, GroupDeleteParams,
    GroupDeleteResult, GroupExpungeParams, GroupExpungeResult,
    GroupRenameParams, GroupRenameResult, RawFrame, RpcErrorCode,
};
use nnus_store::GroupKind;
use nnus_sync::{
    create_writable_group, delete_writable_group,
    expunge_writable_group, rename_writable_group,
};
use serde_json::Value;

use crate::errors::{error_frame, map_sync_err_code, response_frame};
use crate::jobs::ServerJobKind;
use crate::state::DaemonState;

/// Handle `group.create` (`G m`).
pub(crate) async fn handle_group_create(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: GroupCreateParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.create params: {err}"),
                );
            }
        };
    let ctx = match state.transfer_context().await {
        Ok(c) => c,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };
    let out = match create_writable_group(
        &ctx,
        params.server.trim(),
        params.name.trim(),
        params.level,
    )
    .await
    {
        Ok(o) => o,
        Err(err) => {
            return error_frame(
                Some(id),
                map_sync_err_code(&err),
                err.to_string(),
            );
        }
    };
    let kind = params.kind.unwrap_or_else(|| {
        if out.server == "local" {
            GroupKind::Archive.as_i64()
        } else {
            GroupKind::Mailbox.as_i64()
        }
    });
    state
        .emit_counts_for_groups(&[out.group_id.get()], true)
        .await;
    response_frame(
        id,
        &GroupCreateResult {
            group_id: out.group_id.get(),
            server: out.server,
            name: out.name,
            kind,
            level: out.level,
        },
        Vec::new(),
    )
}

/// Handle `group.rename` (`G r`).
pub(crate) async fn handle_group_rename(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: GroupRenameParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.rename params: {err}"),
                );
            }
        };
    let ctx = match state.transfer_context().await {
        Ok(c) => c,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };
    let out = match rename_writable_group(
        &ctx,
        GroupId::new(params.group_id),
        params.new_name.trim(),
    )
    .await
    {
        Ok(o) => o,
        Err(err) => {
            return error_frame(
                Some(id),
                map_sync_err_code(&err),
                err.to_string(),
            );
        }
    };
    response_frame(
        id,
        &GroupRenameResult {
            group_id: out.group_id.get(),
            old_name: out.old_name,
            name: out.name,
        },
        Vec::new(),
    )
}

/// Handle `group.delete` (`G DEL` / `G <delete>` / Browse
/// `<delete>`).
pub(crate) async fn handle_group_delete(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: GroupDeleteParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.delete params: {err}"),
                );
            }
        };
    let gid = GroupId::new(params.group_id);
    let ctx = match state.transfer_context().await {
        Ok(c) => c,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };
    let out =
        match delete_writable_group(&ctx, gid, params.force).await {
            Ok(o) => o,
            Err(err) => {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    err.to_string(),
                );
            }
        };
    state.notify_index_dirty();
    response_frame(
        id,
        &GroupDeleteResult {
            group_id: out.group_id.get(),
            deleted: true,
            cleared_oplog: out.cleared_oplog,
            job: None,
        },
        Vec::new(),
    )
}

/// Handle `group.expunge` (`G x`).
pub(crate) async fn handle_group_expunge(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: GroupExpungeParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.expunge params: {err}"),
                );
            }
        };
    let gid = GroupId::new(params.group_id);

    // Check server kind to keep remote IMAP non-blocking unless
    // `sync: true` is requested.
    let store = state.store.clone();
    let meta = match tokio::task::spawn_blocking(move || {
        store.with_reader(|r| {
            r.group_view_meta(gid)
                .map_err(|e| {
                    (RpcErrorCode::StoreError, e.to_string())
                })?
                .ok_or_else(|| {
                    (
                        RpcErrorCode::NotFound,
                        format!("group {} not found", gid.get()),
                    )
                })
        })
    })
    .await
    {
        Ok(Ok(m)) => m,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                err.to_string(),
            );
        }
    };

    let ctx = match state.transfer_context().await {
        Ok(c) => c,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };

    if meta.server_kind == "imap" && !params.sync {
        if state.is_server_blocked_for_kind(
            meta.server_id.get(),
            &meta.server_kind,
            meta.server_state,
        ) {
            return error_frame(
                Some(id),
                RpcErrorCode::SyncError,
                format!(
                    "server '{}' is offline or denied",
                    meta.server_name
                ),
            );
        }
        let scope = format!("expunge:{}", gid.get());
        let ev = Arc::clone(&state.events);
        let st_bg = Arc::clone(state);
        let jid = state.jobs.submit_singleflight(
            meta.server_id.get(),
            ServerJobKind::Expunge,
            Some(scope),
            ev,
            move |_job| async move {
                let rep = expunge_writable_group(&ctx, gid)
                    .await
                    .map_err(|e| e.to_string())?;
                st_bg
                    .emit_counts_for_groups(&[gid.get()], true)
                    .await;
                Ok(Some(rep.expunged as u64))
            },
        );
        return response_frame(
            id,
            &GroupExpungeResult {
                group_id: gid.get(),
                expunged: 0,
                job: Some(jid),
            },
            Vec::new(),
        );
    }

    let out = match expunge_writable_group(&ctx, gid).await {
        Ok(o) => o,
        Err(err) => {
            return error_frame(
                Some(id),
                map_sync_err_code(&err),
                err.to_string(),
            );
        }
    };
    state.emit_counts_for_groups(&[gid.get()], true).await;
    response_frame(
        id,
        &GroupExpungeResult {
            group_id: out.group_id.get(),
            expunged: out.expunged,
            job: None,
        },
        Vec::new(),
    )
}
