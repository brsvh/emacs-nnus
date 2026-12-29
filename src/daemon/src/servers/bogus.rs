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

//! `group.bogus` RPC handler detecting and removing dead groups.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use nnus_core::{GroupId, ServerId, now_unix_secs};
use nnus_proto::{
    GroupBogusParams, GroupBogusResult, RawFrame, RpcErrorCode,
};
use nnus_store::{LEVEL_KILLED, LEVEL_SUBSCRIBED_MAX, ServerRow};
use serde_json::Value;

use super::browse::submit_server_active_job;
use super::run_writer;
use crate::errors::{error_frame, response_frame};
use crate::state::DaemonState;

/// Handle `group.bogus`: compare local groups against cached or
/// freshly fetched `LIST ACTIVE` lists and optionally kill missing
/// groups via `StoreWriter`.
pub(crate) async fn handle_group_bogus(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: GroupBogusParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.bogus params: {err}"),
                );
            }
        };

    let store = state.store.clone();
    let sid_filter = params.server_id;
    let loaded = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            let servers = reader.server_list().map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server.list failed: {e}"),
                )
            })?;
            let groups: Vec<_> = reader
                .group_list_wire(1, LEVEL_SUBSCRIBED_MAX)
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("group list failed: {e}"),
                    )
                })?
                .into_iter()
                .filter(|g| {
                    sid_filter.is_none_or(|s| g.server_id == s)
                })
                .collect();
            let local_bogus = reader
                .bogus_subscribed_groups(
                    sid_filter.map(ServerId::new),
                )
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("bogus group query failed: {e}"),
                    )
                })?;
            Ok((servers, groups, local_bogus))
        })
    })
    .await;

    let (servers, groups, bogus) = match loaded {
        Ok(Ok(triple)) => triple,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("group.bogus query failed: {err}"),
            );
        }
    };

    let srv_by_id: BTreeMap<i64, ServerRow> =
        servers.into_iter().map(|s| (s.id, s)).collect();

    let mut jobs = Vec::new();
    let want_check =
        params.refresh || params.max_cache_age_secs.is_some();
    if want_check {
        let now_secs = now_unix_secs();
        let needed_sids: BTreeSet<i64> =
            groups.iter().map(|g| g.server_id).collect();
        for sid_i64 in needed_sids {
            let Some(srv) = srv_by_id.get(&sid_i64) else {
                continue;
            };
            if !matches!(srv.kind.as_str(), "nntp" | "imap")
                || srv.ephemeral
                || state.is_server_network_blocked(srv.id, srv.state)
            {
                continue;
            }
            let stale = if params.refresh {
                true
            } else if let Some(max_age) = params.max_cache_age_secs {
                let limit =
                    i64::try_from(max_age).unwrap_or(i64::MAX);
                srv.active_fetched.is_none_or(|ts| {
                    now_secs.saturating_sub(ts) > limit
                })
            } else {
                false
            };
            if !stale {
                continue;
            }
            match submit_server_active_job(
                Arc::clone(state),
                srv.clone(),
                None,
            ) {
                Ok(jid) => {
                    if !jobs.contains(&jid) {
                        jobs.push(jid);
                    }
                }
                Err((code, msg)) => {
                    return error_frame(Some(id), code, msg);
                }
            }
        }
    }

    let mut killed = Vec::new();
    if jobs.is_empty() && params.kill && !bogus.is_empty() {
        let gids: Vec<GroupId> = bogus
            .iter()
            .map(|(gid, _, _)| GroupId::new(*gid))
            .collect();
        let state_w = Arc::clone(state);
        let kill_res = tokio::task::spawn_blocking(move || {
            run_writer(&state_w, |w| {
                let mut out = Vec::with_capacity(gids.len());
                for gid in gids {
                    w.set_group_level(gid, LEVEL_KILLED)?;
                    out.push(gid.get());
                }
                Ok(out)
            })
        })
        .await;
        match kill_res {
            Ok(Ok(ids)) => killed = ids,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("group.bogus kill failed: {err}"),
                );
            }
        }
    }

    response_frame(
        id,
        &GroupBogusResult {
            bogus,
            killed,
            jobs,
            refresh_skipped: None,
        },
        Vec::new(),
    )
}
