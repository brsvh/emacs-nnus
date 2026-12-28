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

//! `expire.run` RPC handler for local cache expiry and compaction.

use std::sync::Arc;

use nnus_core::GroupId;
use nnus_proto::{
    ExpireRunParams, ExpireRunResult, GroupSelector, RawFrame,
    RpcErrorCode,
};
use nnus_sync::{
    ExpireConfig, MailExpiryReport, run_local_expiry,
    run_writable_mail_expiry,
};
use serde_json::Value;

use super::warn_if_needed;
use crate::errors::{error_frame, map_sync_err_code, response_frame};
use crate::jobs::ServerJobKind;
use crate::state::DaemonState;

/// Handle `expire.run` (`B e`, `B C-M-e`, `C-c C-x`, `C-c C-M-x`).
pub(crate) async fn handle_expire_run(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: ExpireRunParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid expire.run params: {err}"),
                );
            }
        };

    let target_groups: Vec<GroupId> = match params.groups {
        None | Some(GroupSelector::All(_)) => Vec::new(),
        Some(GroupSelector::Ids(ids)) => {
            ids.into_iter().map(GroupId::new).collect()
        }
    };

    let mail_targets = target_groups.clone();
    let run_once = {
        let st = Arc::clone(state);
        move || -> Result<
            nnus_sync::ExpireReport,
            (RpcErrorCode, String),
        > {
            let agent = st.nntp().config().agent;
            let default_cache = st.cache_pack_dir.clone();
            st.store.with_writer_and_reader(|w, r| {
                let eff_cache = r
                    .cache_pack_dir_hint()
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| default_cache.clone());
                run_local_expiry(
                    w,
                    r,
                    &ExpireConfig {
                        groups: target_groups.clone(),
                        now: params.now,
                        compact: params.compact,
                        forget_headers: params.forget_headers,
                        cache_dir: eff_cache,
                        agent: agent.clone(),
                        now_secs: None,
                        cancel: Some(Arc::clone(
                            &st.workers.shutdown_flag,
                        )),
                    },
                )
                .map_err(|e| {
                    (
                        map_sync_err_code(&e),
                        format!("expire failed: {e}"),
                    )
                })
            })
        }
    };

    if params.sync {
        let rep = match state.run_on_maint_worker(run_once).await {
            Ok(Ok(r)) => r,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("expire.run task failed: {err}"),
                );
            }
        };
        if !rep.expired_aids.is_empty() {
            state.views.clear_fetched_bit_for_aids(&rep.expired_aids);
        }
        let mail_rep = match state.transfer_context().await {
            Ok(ctx) => {
                let agent = state.nntp().config().agent;
                match run_writable_mail_expiry(
                    &ctx,
                    &agent,
                    &mail_targets,
                    params.now,
                    None,
                )
                .await
                {
                    Ok(m) => m,
                    Err(err) => {
                        return error_frame(
                            Some(id),
                            map_sync_err_code(&err),
                            format!("mail expire failed: {err}"),
                        );
                    }
                }
            }
            Err(_) => MailExpiryReport::default(),
        };
        if mail_rep.oplog_enqueued > 0 {
            state.notify_oplog_dirty();
        }
        if mail_rep.mail_expired > 0 || mail_rep.mail_archived > 0 {
            state.notify_index_dirty();
        }
        return response_frame(
            id,
            &ExpireRunResult {
                job: None,
                groups: rep.groups,
                bodies_expired: rep.bodies_expired,
                headers_forgotten: rep.headers_forgotten,
                packs_compacted: rep.compaction.packs_compacted,
                packs_deleted: rep.compaction.packs_deleted,
                bytes_reclaimed: rep.compaction.bytes_reclaimed,
                bytes_copied: rep.compaction.bytes_copied,
                mail_expired: mail_rep.mail_expired,
                mail_archived: mail_rep.mail_archived,
            },
            Vec::new(),
        );
    }

    let st_bg = Arc::clone(state);
    let ev = Arc::clone(&state.events);
    let jid = state.jobs.submit_singleflight(
        0,
        ServerJobKind::Expire,
        None,
        ev,
        move |_job| async move {
            let rep = st_bg
                .run_on_maint_worker(run_once)
                .await?
                .map_err(|(_, msg)| msg)?;
            if !rep.expired_aids.is_empty() {
                st_bg
                    .views
                    .clear_fetched_bit_for_aids(&rep.expired_aids);
                st_bg.notify_index_dirty();
            }
            let mail_rep = match st_bg.transfer_context().await {
                Ok(ctx) => {
                    let agent = st_bg.nntp().config().agent;
                    run_writable_mail_expiry(
                        &ctx,
                        &agent,
                        &mail_targets,
                        params.now,
                        None,
                    )
                    .await
                    .map_err(|e| e.to_string())?
                }
                Err(_) => MailExpiryReport::default(),
            };
            if mail_rep.oplog_enqueued > 0 {
                st_bg.notify_oplog_dirty();
            }
            if mail_rep.mail_expired > 0 || mail_rep.mail_archived > 0
            {
                st_bg.notify_index_dirty();
            }
            let count = rep.bodies_expired
                + rep.headers_forgotten
                + mail_rep.mail_expired
                + mail_rep.mail_archived;
            Ok(Some(count as u64))
        },
    );
    let _ = warn_if_needed(jid);

    response_frame(
        id,
        &ExpireRunResult {
            job: Some(jid),
            ..ExpireRunResult::default()
        },
        Vec::new(),
    )
}
