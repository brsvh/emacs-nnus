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

//! Group level, subscribe, kill/yank, reorder, sort, and catchup
//! RPC handlers.

use std::sync::Arc;

use nnus_core::GroupId;
use nnus_proto::{
    GroupCatchupParams, GroupCatchupResult, GroupKillParams,
    GroupKillResult, GroupLevelParams, GroupLevelResult,
    GroupMoveParams, GroupMoveResult, GroupSortKeyWire,
    GroupSortParams, GroupSortResult, GroupSubscribeParams,
    GroupSubscribeResult, GroupYankParams, GroupYankResult, RawFrame,
    RpcErrorCode,
};
use nnus_store::{GroupSortKey, validate_group_level};

use crate::errors::{error_frame, map_store_err, response_frame};
use crate::state::DaemonState;

const MAX_KILL_RING_ENTRIES: usize = 64;

/// Handle `group.level`: update subscription level (`1..=9`) for one
/// or more groups through `StoreWriter` and broadcast updated counts.
pub(crate) async fn handle_group_level(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupLevelParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.level params: {err}"),
                );
            }
        };
    if params.targets.is_empty() {
        return response_frame(
            id,
            &GroupLevelResult { rows: Vec::new() },
            Vec::new(),
        );
    }
    if params.level.is_none() && !params.toggle {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "group.level requires `level` or `toggle: true`"
                .to_owned(),
        );
    }
    if let Some(lv) = params.level
        && validate_group_level(lv).is_err()
    {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "level must be within 1..=9".to_owned(),
        );
    }

    let gids: Vec<GroupId> =
        params.targets.into_iter().map(GroupId::new).collect();
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| {
            w.set_groups_level(&gids, params.level, params.toggle)
        })
    })
    .await;

    match res {
        Ok(Ok(pairs)) => {
            let rows: Vec<(i64, i64)> = pairs
                .into_iter()
                .map(|(g, lv)| (g.get(), lv))
                .collect();
            response_frame(id, &GroupLevelResult { rows }, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.level worker failed: {err}"),
        ),
    }
}

/// Handle `group.subscribe`: toggle or set group subscription between
/// subscribed (`3`) and unsubscribed (`6`) levels via `StoreWriter`.
pub(crate) async fn handle_group_subscribe(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupSubscribeParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.subscribe params: {err}"),
                );
            }
        };
    if params.server.trim().is_empty() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "server must not be empty".to_owned(),
        );
    }
    if validate_group_level(params.level).is_err() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "level must be within 1..=9".to_owned(),
        );
    }
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| {
            w.subscribe_groups(
                params.server.trim(),
                &params.names,
                params.level,
            )
        })
    })
    .await;

    match res {
        Ok(Ok(triples)) => {
            let rows = triples
                .into_iter()
                .map(|(g, n, lv)| (g.get(), n, lv))
                .collect();
            response_frame(
                id,
                &GroupSubscribeResult { rows },
                Vec::new(),
            )
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.subscribe worker failed: {err}"),
        ),
    }
}

/// Handle `group.kill`: mark target groups killed (`level = 9`) and
/// push a kill-ring snapshot for `group.yank`.
pub(crate) async fn handle_group_kill(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupKillParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.kill params: {err}"),
                );
            }
        };
    if params.targets.is_none()
        && params.level.is_none()
        && params.level_max.is_none()
    {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "group.kill requires targets, level, or level_max"
                .to_owned(),
        );
    }

    let targets = params.targets.map(|ids| {
        ids.into_iter().map(GroupId::new).collect::<Vec<_>>()
    });
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| {
            w.kill_groups(
                targets.as_deref(),
                params.level,
                params.level_max,
            )
        })
    })
    .await;

    match res {
        Ok(Ok(pairs)) => {
            let killed: Vec<i64> =
                pairs.iter().map(|(g, _)| g.get()).collect();
            if !pairs.is_empty()
                && let Ok(mut ring) = state.policy.kill_ring.lock()
            {
                let batch: Vec<(i64, i64)> = pairs
                    .into_iter()
                    .map(|(g, lv)| (g.get(), lv))
                    .collect();
                ring.push(batch);
                if ring.len() > MAX_KILL_RING_ENTRIES {
                    let drop_n = ring.len() - MAX_KILL_RING_ENTRIES;
                    ring.drain(0..drop_n);
                }
            }
            response_frame(
                id,
                &GroupKillResult { killed },
                Vec::new(),
            )
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.kill worker failed: {err}"),
        ),
    }
}

/// Handle `group.yank`: pop the most recently killed group entry from
/// the daemon kill ring and restore its previous level and position.
pub(crate) async fn handle_group_yank(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupYankParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.yank params: {err}"),
                );
            }
        };
    let count = params.count.max(1);
    let popped: Vec<(GroupId, i64)> = {
        let Ok(mut ring) = state.policy.kill_ring.lock() else {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                "kill ring lock poisoned".to_owned(),
            );
        };
        let mut entries = Vec::new();
        for _ in 0..count {
            let Some(batch) = ring.pop() else {
                break;
            };
            for (gid, prev_lv) in batch {
                entries.push((GroupId::new(gid), prev_lv));
            }
        }
        entries
    };
    if popped.is_empty() {
        return response_frame(
            id,
            &GroupYankResult { rows: Vec::new() },
            Vec::new(),
        );
    }

    let before = params.before.map(GroupId::new);
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| w.yank_groups_before(&popped, before))
    })
    .await;

    match res {
        Ok(Ok(triples)) => {
            let rows = triples
                .into_iter()
                .map(|(g, lv, p)| (g.get(), lv, p))
                .collect();
            response_frame(id, &GroupYankResult { rows }, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.yank worker failed: {err}"),
        ),
    }
}

/// Handle `group.move`: reposition one or more groups relative to an
/// anchor row in flat `group_info.pos` ordering via `StoreWriter`.
pub(crate) async fn handle_group_move(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupMoveParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.move params: {err}"),
                );
            }
        };
    if params.delta.is_none() && params.before.is_none() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "group.move requires `delta` or `before`".to_owned(),
        );
    }

    let gid = GroupId::new(params.group_id);
    let before = params.before.map(GroupId::new);
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| w.move_group(gid, params.delta, before))
    })
    .await;

    match res {
        Ok(Ok(pairs)) => {
            let rows = pairs
                .into_iter()
                .map(|(g, p)| (g.get(), p))
                .collect();
            response_frame(id, &GroupMoveResult { rows }, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.move worker failed: {err}"),
        ),
    }
}

/// Handle `group.sort`: reorder groups by alphabet, unread count,
/// level, or rank in a single `StoreWriter` transaction.
pub(crate) async fn handle_group_sort(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupSortParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.sort params: {err}"),
                );
            }
        };
    let key = match params.by {
        GroupSortKeyWire::Alphabet => GroupSortKey::Alphabet,
        GroupSortKeyWire::RealName => GroupSortKey::RealName,
        GroupSortKeyWire::Unread => GroupSortKey::Unread,
        GroupSortKeyWire::Level => GroupSortKey::Level,
        GroupSortKeyWire::Method => GroupSortKey::Method,
        GroupSortKeyWire::Rank => GroupSortKey::Rank,
        GroupSortKeyWire::Score => {
            return error_frame(
                Some(id),
                RpcErrorCode::Unsupported,
                "sorting groups by score is not yet supported"
                    .to_owned(),
            );
        }
    };
    let targets = params.targets.map(|ids| {
        ids.into_iter().map(GroupId::new).collect::<Vec<_>>()
    });
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| {
            w.sort_groups(key, params.reverse, targets.as_deref())
        })
    })
    .await;

    match res {
        Ok(Ok(pairs)) => {
            let rows = pairs
                .into_iter()
                .map(|(g, p)| (g.get(), p))
                .collect();
            response_frame(id, &GroupSortResult { rows }, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.sort worker failed: {err}"),
        ),
    }
}

/// Handle `group.catchup`: mark unread (and optionally ticked)
/// articles read in target groups with Xref propagation and emit
/// `group.counts`.
pub(crate) async fn handle_group_catchup(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
) -> RawFrame {
    let params: GroupCatchupParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.catchup params: {err}"),
                );
            }
        };
    if params.targets.is_empty() {
        return response_frame(
            id,
            &GroupCatchupResult { rows: Vec::new() },
            Vec::new(),
        );
    }

    let gids: Vec<i64> = params.targets.clone();
    let store = state.store.clone();
    let res = tokio::task::spawn_blocking(move || {
        store.with_writer(|w| {
            let mut out = Vec::with_capacity(gids.len());
            for gid in gids {
                let r = if params.clear {
                    w.clear_group_data(GroupId::new(gid))?
                } else {
                    w.catchup_group(GroupId::new(gid), params.all)?
                };
                out.push((gid, r.unread));
            }
            Ok(out)
        })
    })
    .await;

    match res {
        Ok(Ok(rows)) => {
            if !params.clear {
                state.notify_oplog_dirty();
            }
            let updated_gids: Vec<i64> =
                rows.iter().map(|&(g, _)| g).collect();
            let store = state.store.clone();
            let events = Arc::clone(&state.events);
            tokio::spawn(async move {
                let loaded = tokio::task::spawn_blocking(move || {
                    store
                        .with_reader(|reader| {
                            let all = reader
                                .group_list_wire(1, 9)
                                .map_err(map_store_err)?;
                            let out: Vec<(i64, i64, u64, u64)> = all
                                .into_iter()
                                .filter(|g| {
                                    updated_gids.contains(&g.gid)
                                })
                                .map(|g| {
                                    (
                                        g.gid, g.unread, g.ticked,
                                        g.total,
                                    )
                                })
                                .collect();
                            Ok(out)
                        })
                        .ok()
                })
                .await;
                if let Ok(Some(ev_rows)) = loaded {
                    events.emit_group_counts(ev_rows, true);
                }
            });
            response_frame(
                id,
                &GroupCatchupResult { rows },
                Vec::new(),
            )
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.catchup worker failed: {err}"),
        ),
    }
}
