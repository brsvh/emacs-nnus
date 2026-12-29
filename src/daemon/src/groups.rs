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

//! Group listing, description, sync, backfill, and group-management
//! RPC handlers for `nnusd`.

mod lifecycle;
mod manage;
mod sync;

use std::collections::BTreeMap;
use std::sync::Arc;

use nnus_core::{RefreshPolicy, ServerId, now_unix_secs};
use nnus_proto::{
    GROUP_COLS, GroupDescribeParams, GroupDescribeResult,
    GroupDescriptionsEvent, GroupListParams, GroupListResult,
    GroupRowWire, GroupSelector, RawFrame, RpcErrorCode,
    SyncProgressEvent,
};
use nnus_store::{ServerRow, validate_group_level};
use nnus_sync::BackendServerRef;

pub(crate) use self::lifecycle::{
    handle_group_create, handle_group_delete, handle_group_expunge,
    handle_group_rename,
};
pub(crate) use self::manage::{
    handle_group_catchup, handle_group_kill, handle_group_level,
    handle_group_move, handle_group_sort, handle_group_subscribe,
    handle_group_yank,
};
pub(crate) use self::sync::{
    handle_group_backfill, handle_sync_now, submit_server_sync_job,
};
use crate::errors::{
    error_frame, map_store_err, map_sync_err_code, pattern_matches,
    response_frame,
};
use crate::jobs::ServerJobKind;
use crate::state::DaemonState;

const MAX_DESC_EVENT_ROWS: usize = 500;

/// Validate a `GroupSelector`, returning `Ok(None)` for `"all"` or
/// `Ok(Some(ids))` for explicit group ID slices.
pub(super) fn selector_ids(
    sel: &GroupSelector,
) -> Result<Option<&[i64]>, (RpcErrorCode, String)> {
    match sel {
        GroupSelector::All(s) if s == "all" => Ok(None),
        GroupSelector::All(other) => Err((
            RpcErrorCode::InvalidParams,
            format!(
                "groups must be \"all\" or [gid, ...], got '{other}'"
            ),
        )),
        GroupSelector::Ids(ids) => Ok(Some(ids.as_slice())),
    }
}

/// Handle `group.list`: query cached group rows and counts on
/// `spawn_blocking` and return positional wire arrays.
pub(crate) async fn handle_group_list(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupListParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.list params: {err}"),
                );
            }
        };

    if validate_group_level(params.min_level).is_err()
        || validate_group_level(params.max_level).is_err()
    {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "min_level and max_level must be within 1..=9".to_owned(),
        );
    }

    let store = state.store.clone();
    let persistent_only = params.persistent_only;
    let res = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            let raw_rows = reader
                .group_list_wire(params.min_level, params.max_level)
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("group.list failed: {e}"),
                    )
                })?;
            let pers_gids = if persistent_only {
                Some(reader.persistent_group_ids().map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("persistent groups query: {e}"),
                    )
                })?)
            } else {
                None
            };
            Ok((raw_rows, pers_gids))
        })
    })
    .await;

    let (raw_rows, pers_gids) = match res {
        Ok(Ok(r)) => r,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("group.list task failed: {err}"),
            );
        }
    };

    let mut rows: Vec<GroupRowWire> =
        Vec::with_capacity(raw_rows.len());
    for g in raw_rows {
        if let Some(ref srv) = params.server
            && g.server_name != *srv
        {
            continue;
        }
        if let Some(tid) = params.topic_id
            && g.topic != Some(tid)
        {
            continue;
        }
        if let Some(ref kinds) = params.kinds
            && !kinds.contains(&g.kind)
        {
            continue;
        }
        if let Some(ref pat) = params.pattern
            && !pat.is_empty()
            && !pattern_matches(pat, &g.name)
        {
            continue;
        }
        if params.unread_only
            && g.unread <= 0
            && g.kind != nnus_store::GroupKind::Search.as_i64()
        {
            continue;
        }
        if params.ticked_only && g.ticked == 0 {
            continue;
        }
        if params.dormant_only && g.dormant == 0 {
            continue;
        }
        if let Some(ref pset) = pers_gids
            && !pset.contains(&g.gid)
        {
            continue;
        }
        let desc = if params.with_desc {
            g.description
        } else {
            None
        };
        rows.push((
            g.gid,
            g.level,
            g.unread,
            g.ticked,
            g.total,
            g.name,
            g.active_status,
            g.kind,
            g.topic,
            g.pos,
            desc,
        ));
    }

    let cols = GROUP_COLS.iter().map(|s| (*s).to_owned()).collect();
    response_frame(id, &GroupListResult { cols, rows }, Vec::new())
}

/// Handle `group.describe`: return cached descriptions immediately
/// and optionally dispatch a background `LIST NEWSGROUPS` refresh
/// job according to TTL and `background_auth` policies.
pub(crate) async fn handle_group_describe(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: GroupDescribeParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.describe params: {err}"),
                );
            }
        };

    let target_ids = match selector_ids(&params.groups) {
        Ok(ids) => ids.map(<[i64]>::to_vec),
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };

    let store = state.store.clone();
    let ids_for_load = target_ids.clone();
    let initial = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            let targets = reader
                .group_sync_targets(ids_for_load.as_deref(), Some(9))
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("target query failed: {e}"),
                    )
                })?;
            let descs = reader
                .group_descriptions(None, None)
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("description query failed: {e}"),
                    )
                })?;
            let servers = reader.server_list().map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server.list failed: {e}"),
                )
            })?;
            Ok((targets, descs, servers))
        })
    })
    .await;

    let (targets, descs, servers) = match initial {
        Ok(Ok(triple)) => triple,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("group.describe task failed: {err}"),
            );
        }
    };

    let mut desc_map: BTreeMap<i64, (Option<String>, Option<i64>)> =
        descs
            .into_iter()
            .map(|d| (d.group_id, (d.description, d.desc_fetched)))
            .collect();
    let srv_by_id: BTreeMap<i64, ServerRow> =
        servers.into_iter().map(|s| (s.id, s)).collect();

    struct DescribeBatch {
        srv_kind: String,
        srv_name: String,
        srv_cfg: String,
        gnames: Vec<String>,
        gids: Vec<i64>,
    }

    let mut by_server: BTreeMap<i64, DescribeBatch> = BTreeMap::new();
    for t in &targets {
        if state
            .backends
            .get_by_kind_str(&t.server_kind)
            .is_none_or(|b| !b.capabilities().descriptions)
        {
            continue;
        }
        let sid_i64 = t.server_id.get();
        let Some(srv) = srv_by_id.get(&sid_i64) else {
            continue;
        };
        if state.is_server_network_blocked(sid_i64, srv.state) {
            continue;
        }
        if target_ids.is_none() && srv.ephemeral {
            continue;
        }
        let entry = by_server.entry(sid_i64).or_insert_with(|| {
            DescribeBatch {
                srv_kind: t.server_kind.clone(),
                srv_name: t.server_name.clone(),
                srv_cfg: t.server_config.clone(),
                gnames: Vec::new(),
                gids: Vec::new(),
            }
        });
        entry.gnames.push(t.group_name.clone());
        entry.gids.push(t.group_id.get());
    }

    let now_secs = now_unix_secs();
    let mut jobs: Vec<u64> = Vec::new();
    let mut refresh_skipped: Option<String> = None;

    for (sid_i64, batch) in by_server {
        let DescribeBatch {
            srv_kind,
            srv_name,
            srv_cfg,
            gnames,
            gids,
        } = batch;
        let cold_missing = gids.iter().any(|gid| {
            desc_map
                .get(gid)
                .is_none_or(|(_, fetched)| fetched.is_none())
        });
        let explicit_or_cold = params.refresh || cold_missing;

        let should_fetch = if explicit_or_cold {
            true
        } else {
            let pol = state.nntp().effective_policies(&srv_name);
            let revalidate = match pol.description_refresh {
                RefreshPolicy::Manual => false,
                RefreshPolicy::Always => true,
                RefreshPolicy::Ttl => {
                    let ttl = i64::try_from(pol.description_ttl_secs)
                        .unwrap_or(i64::MAX);
                    gids.iter().any(|gid| {
                        desc_map.get(gid).is_none_or(|(_, f)| {
                            f.is_none_or(|ts| {
                                now_secs.saturating_sub(ts) >= ttl
                            })
                        })
                    })
                }
                _ => false,
            };
            if revalidate {
                if state
                    .nntp()
                    .allows_background_auth(&srv_name, Some(&srv_cfg))
                {
                    true
                } else {
                    refresh_skipped = Some("cold_auth".to_owned());
                    false
                }
            } else {
                false
            }
        };

        if !should_fetch {
            continue;
        }

        let Some(backend) =
            state.backends.get_by_kind_str(&srv_kind).cloned()
        else {
            continue;
        };
        if srv_kind == "nntp"
            && let Err(err) = state
                .nntp()
                .resolve_nntp_server(&srv_name, Some(&srv_cfg))
        {
            if explicit_or_cold {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("group.describe server config: {err}"),
                );
            }
            continue;
        }

        let wildmat = if target_ids.is_some() && gnames.len() == 1 {
            Some(gnames[0].clone())
        } else {
            None
        };
        let scope = wildmat.clone();
        let st = Arc::clone(state);
        let events = Arc::clone(&state.events);
        let target_gids = gids;
        let gcount = gnames.len() as u64;
        let jid = state.jobs.submit_singleflight(
            sid_i64,
            ServerJobKind::GroupDescribe,
            scope,
            events,
            move |_job| async move {
                let grp_label =
                    wildmat.as_deref().unwrap_or("*").to_owned();
                st.events.emit_sync_progress(
                    SyncProgressEvent {
                        server: srv_name.clone(),
                        group: grp_label.clone(),
                        phase: "describe".to_owned(),
                        done: 0,
                        total: gcount,
                    },
                    true,
                );
                let sref = BackendServerRef {
                    server_name: &srv_name,
                    stored_config_json: Some(&srv_cfg),
                };
                let pairs = backend
                    .fetch_descriptions(sref, wildmat.as_deref())
                    .await
                    .map_err(|e| e.to_string())?;
                let writer = st.shared_writer().await?;
                let now = now_unix_secs();
                let updated =
                    tokio::task::spawn_blocking(move || {
                        writer.update_group_descriptions(
                            ServerId::new(sid_i64),
                            pairs,
                            now,
                        )
                    })
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;

                st.events.emit_sync_progress(
                    SyncProgressEvent {
                        server: srv_name.clone(),
                        group: grp_label,
                        phase: "describe".to_owned(),
                        done: updated as u64,
                        total: gcount,
                    },
                    true,
                );

                let store_reload = st.store.clone();
                let filter_gids = target_gids;
                let single_scope = wildmat.is_some();
                let loaded = tokio::task::spawn_blocking(move || {
                    store_reload
                        .with_reader(|reader| {
                            let all = reader
                                .group_descriptions(
                                    Some(&srv_name),
                                    None,
                                )
                                .map_err(map_store_err)?;
                            let mut rows: Vec<(
                                i64,
                                Option<String>,
                                Option<i64>,
                            )> = all
                                .into_iter()
                                .filter(|d| {
                                    !single_scope
                                        || filter_gids
                                            .contains(&d.group_id)
                                })
                                .map(|d| {
                                    (
                                        d.group_id,
                                        d.description,
                                        d.desc_fetched,
                                    )
                                })
                                .collect();
                            let truncated =
                                rows.len() > MAX_DESC_EVENT_ROWS;
                            if truncated {
                                rows.truncate(MAX_DESC_EVENT_ROWS);
                            }
                            Ok((rows, truncated))
                        })
                        .ok()
                })
                .await
                .ok()
                .flatten();

                if let Some((ev_rows, truncated)) = loaded {
                    st.events.emit_group_descriptions(
                        GroupDescriptionsEvent {
                            server_id: sid_i64,
                            rows: ev_rows,
                            truncated,
                        },
                    );
                }
                Ok(Some(updated as u64))
            },
        );
        if !jobs.contains(&jid) {
            jobs.push(jid);
        }
    }

    let rows = targets
        .into_iter()
        .map(|t| {
            let gid = t.group_id.get();
            let (desc, fetched) =
                desc_map.remove(&gid).unwrap_or((None, None));
            (gid, desc, fetched)
        })
        .collect();

    response_frame(
        id,
        &GroupDescribeResult {
            rows,
            jobs,
            refresh_skipped,
        },
        Vec::new(),
    )
}
