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

//! `article.move` (`B m`), `article.copy` (`B c`, `B B`, `B i`,
//! `B I`), and `article.delete` (`B DEL`) RPC handlers.

use std::fs::OpenOptions;
use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use nnus_core::{Aid, GroupId};
use nnus_proto::{
    ArticleCopyParams, ArticleCopyResult, ArticleDeleteParams,
    ArticleDeleteResult, ArticleMoveParams, ArticleMoveResult,
    MAX_BLOB_BYTES, RawFrame, RpcErrorCode, TargetsWire,
};
use nnus_sync::{
    execute_article_copy, execute_article_delete,
    execute_article_import, execute_article_move,
};
use serde_json::Value;

use crate::errors::{error_frame, map_sync_err_code, response_frame};
use crate::oplog::drain_oplog_for_daemon;
use crate::state::DaemonState;
use crate::views::notify_group_updated;

/// Resolve source `(GroupId, Vec<Aid>)` from either an active Summary
/// view (`view` + `targets`) or explicit `(group, aids)`.
fn resolve_source_targets(
    state: &DaemonState,
    session: &str,
    view: Option<u64>,
    group: Option<i64>,
    targets: Option<&TargetsWire>,
    explicit_aids: &[i64],
    clear_process: bool,
) -> Result<(GroupId, Vec<Aid>), (RpcErrorCode, String)> {
    if let Some(vid) = view {
        return state.views.resolve_transfer_targets(
            vid,
            session,
            targets,
            explicit_aids,
            clear_process,
        );
    }
    let Some(gid_raw) = group else {
        return Err((
            RpcErrorCode::InvalidParams,
            "either 'view' or 'group' is required".to_owned(),
        ));
    };
    let mut aids = Vec::with_capacity(explicit_aids.len());
    for &a in explicit_aids {
        if a > 0 {
            aids.push(Aid::new(a));
        }
    }
    if aids.is_empty()
        && let Some(t) = targets
    {
        if let Some(ref list) = t.article_ids {
            for &a in list {
                if a > 0 {
                    aids.push(Aid::new(a));
                }
            }
        } else if let Some(cur) = t.current
            && cur > 0
        {
            aids.push(Aid::new(cur));
        }
    }
    Ok((GroupId::new(gid_raw), aids))
}

/// Resolve destination target specifier string from `to_gid`,
/// `to_server`, and `to_group`, and report whether the target group
/// already existed beforehand.
async fn build_destination_spec(
    state: &DaemonState,
    to_gid: Option<i64>,
    to_server: Option<&str>,
    to_group: Option<&str>,
) -> Result<(String, bool), (RpcErrorCode, String)> {
    if let Some(gid_raw) = to_gid {
        let store = state.store.clone();
        let meta = tokio::task::spawn_blocking(move || {
            store.with_reader(|r| {
                r.group_view_meta(GroupId::new(gid_raw))
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?
                    .ok_or_else(|| {
                        (
                            RpcErrorCode::NotFound,
                            format!(
                                "target group {gid_raw} not found"
                            ),
                        )
                    })
            })
        })
        .await
        .map_err(|e| {
            (RpcErrorCode::InternalError, e.to_string())
        })??;
        return Ok((
            format!("{}:{}", meta.server_name, meta.group_name),
            true,
        ));
    }

    let Some(raw_group) =
        to_group.map(str::trim).filter(|s| !s.is_empty())
    else {
        return Err((
            RpcErrorCode::InvalidParams,
            "destination 'to_gid' or 'to_group' is required"
                .to_owned(),
        ));
    };
    let spec =
        match to_server.map(str::trim).filter(|s| !s.is_empty()) {
            Some(srv) if !raw_group.contains(':') => {
                format!("{srv}:{raw_group}")
            }
            _ => raw_group.to_owned(),
        };

    let spec_q = spec.clone();
    let store = state.store.clone();
    let existed = tokio::task::spawn_blocking(move || {
        store.with_reader(|r| {
            if let Some((srv, grp)) = spec_q.split_once(':') {
                Ok(r.resolve_group_on_server(grp, Some(srv))
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?
                    .is_some())
            } else {
                Ok(r.resolve_group(&spec_q)
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?
                    .is_some())
            }
        })
    })
    .await
    .map_err(|e| (RpcErrorCode::InternalError, e.to_string()))??;

    Ok((spec, existed))
}

async fn lookup_group_name(
    state: &DaemonState,
    gid: GroupId,
) -> String {
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        store
            .with_reader(|r| {
                Ok(r.group_view_meta(gid)
                    .ok()
                    .flatten()
                    .map(|m| m.group_name)
                    .unwrap_or_default())
            })
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

/// Handle `article.move` (`B m`).
pub(crate) async fn handle_article_move(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ArticleMoveParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid article.move params: {err}"),
                );
            }
        };

    let (src_gid, aids) = match resolve_source_targets(
        state,
        session,
        params.view,
        params.group_id,
        params.targets.as_ref(),
        &params.article_ids,
        params.clear_process,
    ) {
        Ok(pair) => pair,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };

    let (dst_spec, existed) = match build_destination_spec(
        state,
        params.to_group_id,
        params.to_server.as_deref(),
        params.to_group.as_deref(),
    )
    .await
    {
        Ok(pair) => pair,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };
    if !existed && !params.create_target {
        return error_frame(
            Some(id),
            RpcErrorCode::NotFound,
            format!("destination group '{dst_spec}' does not exist"),
        );
    }

    let ctx = match state.transfer_context().await {
        Ok(c) => c,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };

    let rep =
        match execute_article_move(&ctx, src_gid, &aids, &dst_spec)
            .await
        {
            Ok(r) => r,
            Err(err) => {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    err.to_string(),
                );
            }
        };

    let dst_gid = GroupId::new(rep.dst_gid);
    let target_group = lookup_group_name(state, dst_gid).await;

    state.notify_index_dirty();
    if rep.oplog_enqueued > 0 {
        state.notify_oplog_dirty();
        if params.sync {
            let _ = drain_oplog_for_daemon(state, None).await;
        }
    }

    let mut changed = vec![src_gid.get()];
    if rep.dst_gid != src_gid.get() {
        changed.push(rep.dst_gid);
    }
    state.emit_counts_for_groups(&changed, true).await;
    notify_group_updated(state, src_gid).await;
    if dst_gid != src_gid {
        notify_group_updated(state, dst_gid).await;
    }

    let resolved: Vec<i64> = aids.iter().map(|a| a.get()).collect();
    response_frame(
        id,
        &ArticleMoveResult {
            resolved,
            moved: rep.count,
            target_group_id: rep.dst_gid,
            target_group,
            created_target: !existed,
            queued_oplog: rep.oplog_enqueued,
            job: None,
            unread: rep.src_unread,
        },
        Vec::new(),
    )
}

/// Open `path` without blocking on FIFOs, verify it is a regular
/// file within `limit` bytes, and read at most `limit` bytes.
fn read_bounded_import_file(
    path: &Path,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    opts.custom_flags(libc::O_NONBLOCK);
    let file = opts.open(path).map_err(|err| {
        format!("failed opening import_file: {err}")
    })?;
    let meta = file.metadata().map_err(|err| {
        format!("failed stating import_file: {err}")
    })?;
    if !meta.is_file() {
        return Err("import_file must be a regular file".to_owned());
    }
    if meta.len() > limit as u64 {
        return Err(format!(
            "import file exceeds {} MiB limit",
            limit / (1024 * 1024)
        ));
    }
    let mut buf =
        Vec::with_capacity((meta.len() as usize).min(limit));
    let mut limited = file.take((limit as u64).saturating_add(1));
    limited.read_to_end(&mut buf).map_err(|err| {
        format!("failed reading import_file: {err}")
    })?;
    if buf.len() > limit {
        return Err(format!(
            "import file exceeds {} MiB limit",
            limit / (1024 * 1024)
        ));
    }
    Ok(buf)
}

/// Handle `article.copy` (`B c`, `B B`, `B i`, `B I`).
pub(crate) async fn handle_article_copy(
    id: u64,
    params_val: Value,
    blob: Vec<u8>,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ArticleCopyParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid article.copy params: {err}"),
                );
            }
        };

    let ctx = match state.transfer_context().await {
        Ok(c) => c,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };

    // Import mode (`B i` via `import_file` or `B I` via `blob`).
    if !blob.is_empty() || params.import_file.is_some() {
        let raw = if !blob.is_empty() {
            blob
        } else if let Some(ref fpath) = params.import_file {
            let p = PathBuf::from(fpath.trim());
            match tokio::task::spawn_blocking(move || {
                read_bounded_import_file(&p, MAX_BLOB_BYTES)
            })
            .await
            {
                Ok(Ok(bytes)) => bytes,
                Ok(Err(msg)) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InvalidParams,
                        msg,
                    );
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("import_file task failed: {err}"),
                    );
                }
            }
        } else {
            Vec::new()
        };

        let dst_gid = if let Some(gid) =
            params.to_group_id.or(params.group_id)
        {
            GroupId::new(gid)
        } else if let Some(vid) = params.view {
            match state.views.group_id_for_view(vid, session) {
                Some(g) => g,
                None => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::StaleView,
                        format!("view {vid} is closed or invalid"),
                    );
                }
            }
        } else {
            return error_frame(
                Some(id),
                RpcErrorCode::InvalidParams,
                "import requires 'view', 'group', or 'to_gid'"
                    .to_owned(),
            );
        };

        let rep =
            match execute_article_import(&ctx, dst_gid, raw).await {
                Ok(r) => r,
                Err(err) => {
                    return error_frame(
                        Some(id),
                        map_sync_err_code(&err),
                        err.to_string(),
                    );
                }
            };
        let target_group = lookup_group_name(state, dst_gid).await;
        state.notify_index_dirty();
        if rep.oplog_enqueued > 0 {
            state.notify_oplog_dirty();
            if params.sync {
                let _ = drain_oplog_for_daemon(state, None).await;
            }
        }
        state.emit_counts_for_groups(&[dst_gid.get()], true).await;
        notify_group_updated(state, dst_gid).await;
        let imported_aid = rep.aids.first().copied();
        return response_frame(
            id,
            &ArticleCopyResult {
                resolved: rep.aids,
                copied: rep.count,
                target_group_id: rep.dst_gid,
                target_group,
                created_target: false,
                queued_oplog: rep.oplog_enqueued,
                job: None,
                imported_article_id: imported_aid,
            },
            Vec::new(),
        );
    }

    // Standard copy (`B c`) or crosspost (`B B`).
    let (src_gid, aids) = match resolve_source_targets(
        state,
        session,
        params.view,
        params.group_id,
        params.targets.as_ref(),
        &params.article_ids,
        params.clear_process,
    ) {
        Ok(pair) => pair,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };

    let (dst_spec, existed) = match build_destination_spec(
        state,
        params.to_group_id,
        params.to_server.as_deref(),
        params.to_group.as_deref(),
    )
    .await
    {
        Ok(pair) => pair,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };
    if !existed && !params.create_target {
        return error_frame(
            Some(id),
            RpcErrorCode::NotFound,
            format!("destination group '{dst_spec}' does not exist"),
        );
    }

    let rep = match execute_article_copy(
        &ctx,
        src_gid,
        &aids,
        &dst_spec,
        params.crosspost,
    )
    .await
    {
        Ok(r) => r,
        Err(err) => {
            return error_frame(
                Some(id),
                map_sync_err_code(&err),
                err.to_string(),
            );
        }
    };

    let dst_gid = GroupId::new(rep.dst_gid);
    let target_group = lookup_group_name(state, dst_gid).await;
    state.notify_index_dirty();
    if rep.oplog_enqueued > 0 {
        state.notify_oplog_dirty();
        if params.sync {
            let _ = drain_oplog_for_daemon(state, None).await;
        }
    }
    state.emit_counts_for_groups(&[rep.dst_gid], true).await;
    notify_group_updated(state, dst_gid).await;

    let resolved: Vec<i64> = aids.iter().map(|a| a.get()).collect();
    response_frame(
        id,
        &ArticleCopyResult {
            resolved,
            copied: rep.count,
            target_group_id: rep.dst_gid,
            target_group,
            created_target: !existed,
            queued_oplog: rep.oplog_enqueued,
            job: None,
            imported_article_id: None,
        },
        Vec::new(),
    )
}

/// Handle `article.delete` (`B DEL` / `B <delete>` /
/// `B <backspace>`).
pub(crate) async fn handle_article_delete(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ArticleDeleteParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid article.delete params: {err}"),
                );
            }
        };

    let (src_gid, aids) = match resolve_source_targets(
        state,
        session,
        params.view,
        params.group_id,
        params.targets.as_ref(),
        &params.article_ids,
        params.clear_process,
    ) {
        Ok(pair) => pair,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };

    let ctx = match state.transfer_context().await {
        Ok(c) => c,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };

    let rep = match execute_article_delete(&ctx, src_gid, &aids).await
    {
        Ok(r) => r,
        Err(err) => {
            return error_frame(
                Some(id),
                map_sync_err_code(&err),
                err.to_string(),
            );
        }
    };

    state.notify_index_dirty();
    if rep.oplog_enqueued > 0 {
        state.notify_oplog_dirty();
        if params.sync {
            let _ =
                drain_oplog_for_daemon(state, Some(src_gid)).await;
        }
    }
    state.emit_counts_for_groups(&[src_gid.get()], true).await;
    notify_group_updated(state, src_gid).await;

    let resolved: Vec<i64> = aids.iter().map(|a| a.get()).collect();
    response_frame(
        id,
        &ArticleDeleteResult {
            resolved,
            deleted: rep.deleted,
            queued_oplog: rep.oplog_enqueued,
            job: None,
            unread: Some(rep.unread),
        },
        Vec::new(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn import_file_reader_rejects_fifo_dir_and_oversized() {
        let dir = std::env::temp_dir().join(format!(
            "nnusd-import-guard-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);

        // Directory is rejected.
        assert!(read_bounded_import_file(&dir, 64).is_err());

        // Oversized regular file is rejected without full read.
        let big = dir.join("big.eml");
        let _ = std::fs::write(&big, vec![b'x'; 128]);
        assert!(read_bounded_import_file(&big, 64).is_err());

        // Valid regular file succeeds.
        let ok = dir.join("ok.eml");
        let _ = std::fs::write(&ok, b"Subject: hi\r\n\r\nbody\r\n");
        let got = read_bounded_import_file(&ok, 64);
        assert_eq!(
            got.ok().as_deref(),
            Some(&b"Subject: hi\r\n\r\nbody\r\n"[..])
        );

        // Named FIFO pipe is rejected immediately without blocking.
        #[cfg(unix)]
        {
            let fifo = dir.join("pipe.eml");
            let status = std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status();
            if status.is_ok_and(|s| s.success()) {
                assert!(read_bounded_import_file(&fifo, 64).is_err());
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
