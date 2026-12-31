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

//! Ancestor, references, thread, and Message-ID referral RPC handler
//! (`article.refer`).

mod plan;
mod remote;

use std::path::PathBuf;
use std::sync::Arc;

use nnus_core::{Aid, GroupId, now_unix_secs};
use nnus_proto::{
    ArticleReferModeWire, ArticleReferParams, ArticleReferResult,
    ArticleReferredEvent, RawFrame, RpcErrorCode,
};
use nnus_store::{
    ArticleState, ReferServerRow, SERVER_STATE_DISABLED,
    XFLAG_FORGOTTEN, XFLAG_REMOTE_ABSENT, normalize_mid,
};
use nnus_sync::REMOTE_ABSENT_COOLDOWN_SECS;
use nnus_thread::{SnapshotSpec, ThreadSnapshot};
use tracing::warn;

use self::plan::plan_refer_local;
use self::remote::run_remote_refer_job;
use crate::errors::{error_frame, map_sync_err_code, response_frame};
use crate::jobs::ServerJobKind;
use crate::state::DaemonState;

/// Maximum number of articles pulled by a single thread-referral job.
pub(super) const MAX_THREAD_REFER_LIMIT: usize = 50_000;

/// Return `true` when `XFLAG_REMOTE_ABSENT` was recorded within the
/// 30-day `430` cooldown window relative to `now`.
pub(super) const fn is_in_cooldown(
    xflags: i64,
    arrived: Option<i64>,
    now: i64,
) -> bool {
    if (xflags & XFLAG_REMOTE_ABSENT) == 0 {
        return false;
    }
    match arrived {
        Some(ts) => {
            now.saturating_sub(ts) < REMOTE_ABSENT_COOLDOWN_SECS
        }
        None => false,
    }
}

/// Return `true` when an article row is `Sparse` or `Forgotten` and
/// thus requires remote referral to materialize headers/body.
pub(super) const fn needs_refer_fetch(
    state: i64,
    xflags: i64,
) -> bool {
    state == ArticleState::Sparse.as_i64()
        || (state == ArticleState::Overview.as_i64()
            && (xflags & XFLAG_FORGOTTEN) != 0)
}

/// Result of evaluating an `article.refer` request against local
/// SQLite state before deciding whether to launch a remote fetch job.
#[derive(Debug, Clone)]
pub(super) struct LocalPlan {
    pub(super) needs_remote: bool,
    pub(super) aids: Vec<i64>,
    pub(super) target_aid: Option<i64>,
    pub(super) root: Option<i64>,
    pub(super) skipped_cooldown: usize,
    pub(super) truncated: bool,
    pub(super) remote_absent: bool,
    pub(super) server: Option<ReferServerRow>,
    pub(super) cache_dir: PathBuf,
}

/// Map a `StoreError` during referral planning to an IPC
/// `(RpcErrorCode, String)` pair with `ctx` context.
pub(super) fn map_store_rpc(
    ctx: &str,
    err: nnus_store::StoreError,
) -> (RpcErrorCode, String) {
    (RpcErrorCode::StoreError, format!("{ctx}: {err}"))
}

async fn apply_referred_to_view(
    state: &Arc<DaemonState>,
    view_id: Option<u64>,
    session: &str,
    aids: &[i64],
    force_rebuild: bool,
) -> Option<u64> {
    let vid = view_id?;
    let u32_aids: Vec<u32> = aids
        .iter()
        .copied()
        .filter_map(|a| u32::try_from(a).ok())
        .filter(|&a| a > 0)
        .collect();
    if u32_aids.is_empty() && !force_rebuild {
        return None;
    }

    let spec =
        state.views.record_referred_aids(vid, session, &u32_aids)?;

    // Fast path: when all referred articles are already present in
    // the active snapshot and no Sparse nodes were upgraded, avoid
    // rebuilding large group snapshots.
    if !force_rebuild
        && u32_aids.iter().all(|&a| {
            spec.prev_snap.index_of(Aid::new(i64::from(a))).is_some()
        })
    {
        return Some(spec.prev_ver);
    }

    let store = state.store.clone();
    let next_ver = spec.prev_ver.saturating_add(1);
    let rebuilt = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            ThreadSnapshot::build_with_headers(
                reader,
                &SnapshotSpec {
                    group_id: spec.group_id,
                    snap: next_ver,
                    mode: spec.mode,
                    sort: spec.sort,
                    collapsed_roots: &spec.collapsed_roots,
                    filter: spec.filter,
                    extra_aids: &spec.referred_aids,
                },
            )
            .map_err(|e| {
                (
                    RpcErrorCode::InternalError,
                    format!("view rebuild failed: {e}"),
                )
            })
        })
    })
    .await;

    match rebuilt {
        Ok(Ok((next_snap, next_slab))) => {
            state.views.push_referred_snapshot(
                vid,
                session,
                next_snap,
                Some(Arc::new(next_slab)),
            )
        }
        Ok(Err((_, msg))) => {
            warn!(view = vid, error = %msg, "refer rebuild error");
            None
        }
        Err(err) => {
            warn!(view = vid, error = %err, "refer rebuild panic");
            None
        }
    }
}

/// Handle `article.refer` (non-blocking ancestor, `References`,
/// thread, and `Message-ID` referral with `< 1 ms` local fast path
/// and singleflight background NNTP jobs).
pub(crate) async fn handle_article_refer(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ArticleReferParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid article.refer params: {err}"),
                );
            }
        };

    if params.mode == ArticleReferModeWire::Parent
        && params.depth == 0
    {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "parent refer depth must be non-zero".to_owned(),
        );
    }

    let group_id = if let Some(vid) = params.view {
        match state.views.view_group_and_ephemeral(vid, session) {
            Some((gid, _)) => Some(gid),
            None => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StaleView,
                    format!("view {vid} is closed or invalid"),
                );
            }
        }
    } else {
        params.group_id.map(GroupId::new)
    };

    let now = now_unix_secs();
    let store = state.store.clone();
    let default_cache = state.cache_pack_dir.clone();
    let plan_params = params.clone();

    let plan_res = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            plan_refer_local(
                reader,
                &default_cache,
                &plan_params,
                group_id,
                now,
            )
        })
    })
    .await;

    let plan = match plan_res {
        Ok(Ok(p)) => p,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("refer planning failed: {err}"),
            );
        }
    };

    if !plan.needs_remote {
        let snap = apply_referred_to_view(
            state,
            params.view,
            session,
            &plan.aids,
            false,
        )
        .await;
        let result = ArticleReferResult {
            done: true,
            job: None,
            view: params.view,
            snap,
            article_ids: plan.aids,
            target_article_id: plan.target_aid,
            root: plan.root,
            referred: 0,
            marked_absent: 0,
            skipped_cooldown: plan.skipped_cooldown,
            truncated: plan.truncated,
            remote_absent: plan.remote_absent,
        };
        return response_frame(id, &result, Vec::new());
    }

    let Some(server) = plan.server else {
        return error_frame(
            Some(id),
            RpcErrorCode::NotFound,
            "no NNTP server configured for article referral"
                .to_owned(),
        );
    };
    if server.db_state == SERVER_STATE_DISABLED
        || state
            .is_server_network_blocked(server.sid, server.db_state)
    {
        return error_frame(
            Some(id),
            RpcErrorCode::BodyUnavailable,
            format!("server '{}' is denied or offline", server.name),
        );
    }

    if let Err(err) = state
        .nntp()
        .resolve_nntp_server(&server.name, Some(&server.config))
    {
        return error_frame(
            Some(id),
            map_sync_err_code(&err),
            format!("refer server config error: {err}"),
        );
    }

    let scope = format!(
        "{:?}:{}:{}:{}:{}:{}:{}",
        params.mode,
        params.article_id.unwrap_or(0),
        params.mid.as_deref().map(normalize_mid).unwrap_or(""),
        params.depth,
        params.limit,
        params.server_wide,
        params.view.unwrap_or(0),
    );
    let sid = server.sid;
    let st = Arc::clone(state);
    let sess_owned = session.to_owned();
    let mode = params.mode;
    let view_id = params.view;
    let cache_dir = plan.cache_dir;
    let events = Arc::clone(&state.events);

    let job_id = state.jobs.submit_singleflight(
        sid,
        ServerJobKind::ArticleRefer,
        Some(scope),
        events,
        move |jid| async move {
            let outcome = run_remote_refer_job(
                Arc::clone(&st),
                params,
                group_id,
                server,
                cache_dir,
            )
            .await;
            match outcome {
                Ok(out) => {
                    let snap = apply_referred_to_view(
                        &st,
                        view_id,
                        &sess_owned,
                        &out.aids,
                        out.referred > 0,
                    )
                    .await;
                    let count = out.referred as u64;
                    st.events.emit_article_referred(
                        ArticleReferredEvent {
                            job: Some(jid),
                            view: view_id,
                            snap,
                            mode,
                            article_ids: out.aids,
                            target_article_id: out.target_aid,
                            root: out.root,
                            referred: out.referred,
                            marked_absent: out.marked_absent,
                            skipped_cooldown: out.skipped_cooldown,
                            truncated: out.truncated,
                            remote_absent: out.remote_absent,
                            error: None,
                        },
                    );
                    Ok(Some(count))
                }
                Err(err) => {
                    warn!(
                        job = jid,
                        error = %err,
                        "article.refer background job failed"
                    );
                    st.events.emit_article_referred(
                        ArticleReferredEvent {
                            job: Some(jid),
                            view: view_id,
                            snap: None,
                            mode,
                            article_ids: Vec::new(),
                            target_article_id: None,
                            root: None,
                            referred: 0,
                            marked_absent: 0,
                            skipped_cooldown: 0,
                            truncated: false,
                            remote_absent: false,
                            error: Some(err.clone()),
                        },
                    );
                    Err(err)
                }
            }
        },
    );

    let result = ArticleReferResult {
        done: false,
        job: Some(job_id),
        view: view_id,
        snap: None,
        article_ids: plan.aids,
        target_article_id: plan.target_aid,
        root: plan.root,
        referred: 0,
        marked_absent: 0,
        skipped_cooldown: plan.skipped_cooldown,
        truncated: plan.truncated,
        remote_absent: false,
    };
    response_frame(id, &result, Vec::new())
}
