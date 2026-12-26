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

//! Group listing, description refresh, sync, and backfill RPC
//! handlers for `nnusd`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex as StdMutex};

use nnus_core::GroupId;
use nnus_proto::{
    GROUP_COLS, GroupBackfillParams, GroupBackfillResult,
    GroupCatchupParams, GroupCatchupResult, GroupDescribeParams,
    GroupDescribeResult, GroupKillParams, GroupKillResult,
    GroupLevelParams, GroupLevelResult, GroupListParams,
    GroupListResult, GroupMoveParams, GroupMoveResult, GroupRowWire,
    GroupSelector, GroupSortKeyWire, GroupSortParams,
    GroupSortResult, GroupSubscribeParams, GroupSubscribeResult,
    GroupYankParams, GroupYankResult, JobStateEvent, RawFrame,
    RpcErrorCode, SyncNowParams, SyncNowResult, SyncProgressEvent,
};
use nnus_store::{
    GroupSortKey, GroupSyncTarget, LEVEL_SUBSCRIBED_MAX, StoreError,
    StoreReader, StoreWriter, validate_group_level,
};
use nnus_sync::{
    BackfillConfig, SyncConfig, SyncError, backfill_nntp_group,
    fetch_nntp_descriptions_configured, sync_nntp_overviews,
};
use tracing::warn;

use crate::server::{ServerState, error_frame, response_frame};

pub(crate) fn map_sync_err_code(err: &SyncError) -> RpcErrorCode {
    if err.is_auth_error() {
        RpcErrorCode::AuthFailed
    } else if err.is_timeout() {
        RpcErrorCode::Timeout
    } else {
        match err {
            SyncError::Store(_) => RpcErrorCode::StoreError,
            SyncError::Pack(_) => RpcErrorCode::PackError,
            SyncError::InvalidArg(_) => RpcErrorCode::InvalidParams,
            _ => RpcErrorCode::SyncError,
        }
    }
}

pub(crate) fn open_or_init_reader(
    db_path: &Path,
) -> Result<StoreReader, (RpcErrorCode, String)> {
    if !db_path.exists() {
        let writer = StoreWriter::open(db_path).map_err(|e| {
            (
                RpcErrorCode::StoreError,
                format!("failed initializing store: {e}"),
            )
        })?;
        drop(writer);
    }
    StoreReader::open(db_path).map_err(|e| {
        (
            RpcErrorCode::StoreError,
            format!("failed opening store: {e}"),
        )
    })
}

fn selector_ids(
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

/// Case-insensitive wildcard (`*`, `?`) or substring matcher.
pub(crate) fn pattern_matches(pattern: &str, text: &str) -> bool {
    let pat = pattern.to_ascii_lowercase();
    let txt = text.to_ascii_lowercase();
    if !pat.contains('*') && !pat.contains('?') {
        return txt.contains(&pat);
    }
    wildcard_match(pat.as_bytes(), txt.as_bytes())
}

fn wildcard_match(p: &[u8], s: &[u8]) -> bool {
    let (mut pi, mut si) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_si = 0usize;
    while si < s.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == s[si]) {
            pi += 1;
            si += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            pi += 1;
            star_si = si;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_si += 1;
            si = star_si;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

pub(crate) async fn handle_group_list(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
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

    let db_path = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        let reader = open_or_init_reader(&db_path)?;
        let raw_rows = reader
            .group_list_wire(params.min_level, params.max_level)
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("group.list failed: {e}"),
                )
            })?;

        let mut rows: Vec<GroupRowWire> =
            Vec::with_capacity(raw_rows.len());
        for g in raw_rows {
            if let Some(ref srv) = params.server
                && g.server_name != *srv
            {
                continue;
            }
            if let Some(tid) = params.topic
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
            if params.unread_only && g.unread <= 0 {
                continue;
            }
            if params.ticked_only && g.ticked == 0 {
                continue;
            }
            if params.dormant_only && g.dormant == 0 {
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

        let cols =
            GROUP_COLS.iter().map(|s| (*s).to_owned()).collect();
        Ok::<GroupListResult, (RpcErrorCode, String)>(
            GroupListResult { cols, rows },
        )
    })
    .await;

    match res {
        Ok(Ok(body)) => response_frame(id, &body, Vec::new()),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("group.list task failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_group_describe(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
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

    let db_path = state.meta_db_file.clone();
    let ids_for_load = target_ids.clone();
    let initial = tokio::task::spawn_blocking(move || {
        let reader = open_or_init_reader(&db_path)?;
        let targets = reader
            .group_sync_targets(ids_for_load.as_deref(), Some(9))
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("target query failed: {e}"),
                )
            })?;
        let descs =
            reader.group_descriptions(None, None).map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("description query failed: {e}"),
                )
            })?;
        Ok::<_, (RpcErrorCode, String)>((targets, descs))
    })
    .await;

    let (targets, descs) = match initial {
        Ok(Ok(pair)) => pair,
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

    let need_refresh = params.refresh
        || targets.iter().any(|t| {
            t.server_kind == "nntp"
                && desc_map
                    .get(&t.group_id.get())
                    .is_none_or(|(_, fetched)| fetched.is_none())
        });

    if need_refresh {
        // Group NNTP targets by (server_id, server_name, config) so
        // we skip denied servers and send one LIST NEWSGROUPS each.
        let db_check = state.meta_db_file.clone();
        let db_states: BTreeMap<i64, i64> =
            tokio::task::spawn_blocking(move || {
                open_or_init_reader(&db_check)
                    .and_then(|r| {
                        r.server_list().map_err(|e| {
                            (
                                RpcErrorCode::StoreError,
                                format!("server.list failed: {e}"),
                            )
                        })
                    })
                    .map(|rows| {
                        rows.into_iter()
                            .map(|s| (s.id, s.state))
                            .collect()
                    })
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();

        let mut by_server: BTreeMap<
            (i64, String, String),
            Vec<String>,
        > = BTreeMap::new();
        for t in &targets {
            if t.server_kind != "nntp" {
                continue;
            }
            let sid_i64 = t.server_id.get();
            let db_st = db_states.get(&sid_i64).copied().unwrap_or(0);
            if state.is_server_denied(sid_i64, db_st) {
                continue;
            }
            by_server
                .entry((
                    sid_i64,
                    t.server_name.clone(),
                    t.server_config.clone(),
                ))
                .or_default()
                .push(t.group_name.clone());
        }

        for ((_sid_i64, srv_name, srv_cfg), gnames) in by_server {
            let resolved = match state
                .nntp
                .resolve_nntp_server(&srv_name, Some(&srv_cfg))
            {
                Ok(r) => r,
                Err(err) => {
                    return error_frame(
                        Some(id),
                        map_sync_err_code(&err),
                        format!(
                            "group.describe server config: {err}"
                        ),
                    );
                }
            };
            let pool = state.nntp.pool_for(&resolved);
            let wildmat = if target_ids.is_some() && gnames.len() == 1
            {
                Some(gnames[0].as_str())
            } else {
                None
            };
            let grp_label = wildmat.unwrap_or("*").to_owned();
            state.events.emit_sync_progress(
                SyncProgressEvent {
                    server: srv_name.clone(),
                    group: grp_label.clone(),
                    phase: "describe".to_owned(),
                    done: 0,
                    total: gnames.len() as u64,
                },
                true,
            );
            match fetch_nntp_descriptions_configured(
                &state.meta_db_file,
                &resolved,
                Some(&pool),
                wildmat,
            )
            .await
            {
                Ok(rep) => {
                    state.events.emit_sync_progress(
                        SyncProgressEvent {
                            server: srv_name,
                            group: grp_label,
                            phase: "describe".to_owned(),
                            done: rep.updated as u64,
                            total: gnames.len() as u64,
                        },
                        true,
                    );
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        map_sync_err_code(&err),
                        format!(
                            "group.describe refresh failed: {err}"
                        ),
                    );
                }
            }
        }

        let db_reload = state.meta_db_file.clone();
        let reloaded = tokio::task::spawn_blocking(move || {
            let reader =
                StoreReader::open(&db_reload).map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("failed reopening store: {e}"),
                    )
                })?;
            reader.group_descriptions(None, None).map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("description reload failed: {e}"),
                )
            })
        })
        .await;
        match reloaded {
            Ok(Ok(fresh)) => {
                desc_map = fresh
                    .into_iter()
                    .map(|d| {
                        (d.group_id, (d.description, d.desc_fetched))
                    })
                    .collect();
            }
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("group.describe reload failed: {err}"),
                );
            }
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

    response_frame(id, &GroupDescribeResult { rows }, Vec::new())
}

pub(crate) async fn handle_sync_now(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
) -> RawFrame {
    let params: SyncNowParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid sync.now params: {err}"),
                );
            }
        };

    let target_ids = match selector_ids(&params.groups) {
        Ok(ids) => ids.map(<[i64]>::to_vec),
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };
    if let Some(lv) = params.level_max
        && validate_group_level(lv).is_err()
    {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "level_max must be within 1..=9".to_owned(),
        );
    }

    let db_path = state.meta_db_file.clone();
    let lv_max = params.level_max.or(Some(LEVEL_SUBSCRIBED_MAX));
    let targets_res = tokio::task::spawn_blocking(move || {
        let reader = open_or_init_reader(&db_path)?;
        reader
            .group_sync_targets(target_ids.as_deref(), lv_max)
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("target query failed: {e}"),
                )
            })
    })
    .await;

    let targets: Vec<GroupSyncTarget> = match targets_res {
        Ok(Ok(t)) => t,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("sync.now lookup failed: {err}"),
            );
        }
    };

    let job = state.next_job_id.fetch_add(1, Ordering::Relaxed);
    let st = Arc::clone(state);
    st.events.emit_job_state(JobStateEvent {
        job,
        kind: "sync".to_owned(),
        state: "queued".to_owned(),
        error: None,
    });

    tokio::spawn(async move {
        run_sync_job(job, targets, st).await;
    });

    response_frame(id, &SyncNowResult { job }, Vec::new())
}

async fn run_sync_job(
    job: u64,
    targets: Vec<GroupSyncTarget>,
    state: Arc<ServerState>,
) {
    let _guard = state.sync_lock.lock().await;
    state.events.emit_job_state(JobStateEvent {
        job,
        kind: "sync".to_owned(),
        state: "running".to_owned(),
        error: None,
    });

    let db_check = state.meta_db_file.clone();
    let db_states: BTreeMap<i64, i64> =
        tokio::task::spawn_blocking(move || {
            open_or_init_reader(&db_check)
                .and_then(|r| {
                    r.server_list().map_err(|e| {
                        (
                            RpcErrorCode::StoreError,
                            format!("server.list failed: {e}"),
                        )
                    })
                })
                .map(|rows| {
                    rows.into_iter()
                        .map(|s| (s.id, s.state))
                        .collect()
                })
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();

    let nntp_targets: Vec<GroupSyncTarget> = targets
        .into_iter()
        .filter(|t| {
            let sid_i64 = t.server_id.get();
            let db_st = db_states.get(&sid_i64).copied().unwrap_or(0);
            t.server_kind == "nntp"
                && !state.is_server_denied(sid_i64, db_st)
        })
        .collect();
    let total = nntp_targets.len() as u64;
    let mut done = 0u64;
    let mut last_err: Option<String> = None;

    for t in nntp_targets {
        let resolved = match state.nntp.resolve_nntp_server(
            &t.server_name,
            Some(&t.server_config),
        ) {
            Ok(r) => r,
            Err(err) => {
                warn!(
                    job,
                    server = %t.server_name,
                    group = %t.group_name,
                    error = %err,
                    "sync.now server resolution failed"
                );
                state.set_server_runtime_state(
                    t.server_id.get(),
                    "error",
                    Some(err.to_string()),
                );
                last_err = Some(err.to_string());
                continue;
            }
        };
        let pool = state.nntp.pool_for(&resolved);
        let mut cfg =
            SyncConfig::from_resolved(&resolved, Some(pool));
        cfg.group = Some(t.group_name.clone());
        cfg.max_conns = cfg.max_conns.min(2);

        match sync_nntp_overviews(&state.meta_db_file, &cfg).await {
            Ok(_rep) => {
                state.set_server_runtime_state(
                    t.server_id.get(),
                    "opened",
                    None,
                );
                done += 1;
                state.events.emit_sync_progress(
                    SyncProgressEvent {
                        server: t.server_name.clone(),
                        group: t.group_name.clone(),
                        phase: "overview".to_owned(),
                        done,
                        total,
                    },
                    done == total,
                );
                emit_counts_for_groups(
                    &state,
                    &[t.group_id.get()],
                    true,
                )
                .await;
            }
            Err(err) => {
                warn!(
                    job,
                    group = %t.group_name,
                    error = %err,
                    "sync.now group failed"
                );
                state.set_server_runtime_state(
                    t.server_id.get(),
                    "error",
                    Some(err.to_string()),
                );
                last_err = Some(err.to_string());
            }
        }
    }

    if let Some(err) = last_err {
        state.events.emit_job_state(JobStateEvent {
            job,
            kind: "sync".to_owned(),
            state: "failed".to_owned(),
            error: Some(err),
        });
    } else {
        state.events.emit_job_state(JobStateEvent {
            job,
            kind: "sync".to_owned(),
            state: "done".to_owned(),
            error: None,
        });
    }
}

pub(crate) async fn handle_group_backfill(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
) -> RawFrame {
    let params: GroupBackfillParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid group.backfill params: {err}"),
                );
            }
        };

    let gid = GroupId::new(params.group);
    let db_path = state.meta_db_file.clone();
    let target_res = tokio::task::spawn_blocking(move || {
        let reader = StoreReader::open(&db_path).map_err(|e| {
            (
                RpcErrorCode::StoreError,
                format!("failed opening store: {e}"),
            )
        })?;
        let mut list = reader
            .group_sync_targets(Some(&[gid.get()]), Some(9))
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("group lookup failed: {e}"),
                )
            })?;
        let Some(target) = list.pop() else {
            return Err((
                RpcErrorCode::NotFound,
                format!("group {} not found", gid.get()),
            ));
        };
        Ok(target)
    })
    .await;

    let target = match target_res {
        Ok(Ok(t)) => t,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("group.backfill lookup failed: {err}"),
            );
        }
    };

    if target.server_kind != "nntp" {
        return error_frame(
            Some(id),
            RpcErrorCode::Unsupported,
            format!(
                "backfill unsupported for server kind '{}'",
                target.server_kind
            ),
        );
    }
    let resolved = match state.nntp.resolve_nntp_server(
        &target.server_name,
        Some(&target.server_config),
    ) {
        Ok(r) => r,
        Err(err) => {
            return error_frame(
                Some(id),
                map_sync_err_code(&err),
                format!(
                    "server '{}' configuration error: {err}",
                    target.server_name
                ),
            );
        }
    };
    let pool = state.nntp.pool_for(&resolved);

    let (from, to) = if params.refetch_forgotten {
        (None, None)
    } else if let Some(ov_low) = target.ov_low
        && ov_low > 1
    {
        let hi = ov_low - 1;
        let span = i64::from(params.count.max(1));
        let lo = hi.saturating_sub(span - 1).max(1);
        (Some(lo), Some(hi))
    } else {
        (None, None)
    };

    let job = state.next_job_id.fetch_add(1, Ordering::Relaxed);
    let st = Arc::clone(state);
    st.events.emit_job_state(JobStateEvent {
        job,
        kind: "backfill".to_owned(),
        state: "queued".to_owned(),
        error: None,
    });

    let cfg = BackfillConfig {
        endpoint: resolved.endpoint(),
        server_name: target.server_name.clone(),
        group: target.group_name.clone(),
        count: params.count,
        refetch_forgotten: params.refetch_forgotten,
        over_batch_size: 1_000,
        max_in_flight: 64,
        connect: Some(resolved.connect),
        auth: resolved.auth,
        pool: Some(pool),
    };
    let target_gid = target.group_id.get();

    tokio::spawn(async move {
        let _guard = st.sync_lock.lock().await;
        st.events.emit_job_state(JobStateEvent {
            job,
            kind: "backfill".to_owned(),
            state: "running".to_owned(),
            error: None,
        });
        match backfill_nntp_group(&st.meta_db_file, &cfg).await {
            Ok(rep) => {
                st.events.emit_sync_progress(
                    SyncProgressEvent {
                        server: cfg.server_name,
                        group: cfg.group,
                        phase: "backfill".to_owned(),
                        done: rep.rows_fetched as u64,
                        total: rep.rows_fetched as u64,
                    },
                    true,
                );
                emit_counts_for_groups(&st, &[target_gid], true)
                    .await;
                st.events.emit_job_state(JobStateEvent {
                    job,
                    kind: "backfill".to_owned(),
                    state: "done".to_owned(),
                    error: None,
                });
            }
            Err(err) => {
                st.events.emit_job_state(JobStateEvent {
                    job,
                    kind: "backfill".to_owned(),
                    state: "failed".to_owned(),
                    error: Some(err.to_string()),
                });
            }
        }
    });

    response_frame(
        id,
        &GroupBackfillResult { job, from, to },
        Vec::new(),
    )
}

const MAX_KILL_RING_ENTRIES: usize = 64;

pub(crate) fn map_store_err(
    err: StoreError,
) -> (RpcErrorCode, String) {
    match err {
        StoreError::NotFound(msg) => (RpcErrorCode::NotFound, msg),
        StoreError::InvalidInput(msg) => {
            (RpcErrorCode::InvalidParams, msg)
        }
        other => (RpcErrorCode::StoreError, other.to_string()),
    }
}

pub(crate) fn with_writer_sync<F, T>(
    writer_slot: &StdMutex<Option<StoreWriter>>,
    db_path: &Path,
    f: F,
) -> Result<T, (RpcErrorCode, String)>
where
    F: FnOnce(&StoreWriter) -> Result<T, StoreError>,
{
    let mut guard = writer_slot.lock().map_err(|_| {
        (
            RpcErrorCode::InternalError,
            "store writer lock poisoned".to_owned(),
        )
    })?;
    if guard.is_none() {
        let w = StoreWriter::open(db_path).map_err(map_store_err)?;
        *guard = Some(w);
    }
    let Some(ref writer) = *guard else {
        return Err((
            RpcErrorCode::InternalError,
            "store writer unavailable".to_owned(),
        ));
    };
    f(writer).map_err(map_store_err)
}

pub(crate) async fn handle_group_level(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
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
    let slot = Arc::clone(&state.writer);
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&slot, &db, |w| {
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

pub(crate) async fn handle_group_subscribe(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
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
    let slot = Arc::clone(&state.writer);
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&slot, &db, |w| {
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

pub(crate) async fn handle_group_kill(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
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
    let slot = Arc::clone(&state.writer);
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&slot, &db, |w| {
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
                && let Ok(mut ring) = state.kill_ring.lock()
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

pub(crate) async fn handle_group_yank(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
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
        let Ok(mut ring) = state.kill_ring.lock() else {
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
    let slot = Arc::clone(&state.writer);
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&slot, &db, |w| {
            w.yank_groups_before(&popped, before)
        })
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

pub(crate) async fn handle_group_move(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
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

    let gid = GroupId::new(params.gid);
    let before = params.before.map(GroupId::new);
    let slot = Arc::clone(&state.writer);
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&slot, &db, |w| {
            w.move_group(gid, params.delta, before)
        })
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

pub(crate) async fn handle_group_sort(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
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
    let slot = Arc::clone(&state.writer);
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&slot, &db, |w| {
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

pub(crate) async fn handle_group_catchup(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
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
    let slot = Arc::clone(&state.writer);
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&slot, &db, |w| {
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
            let updated_gids: Vec<i64> =
                rows.iter().map(|&(g, _)| g).collect();
            let db_path = state.meta_db_file.clone();
            let events = Arc::clone(&state.events);
            tokio::spawn(async move {
                let loaded = tokio::task::spawn_blocking(move || {
                    let reader = StoreReader::open(&db_path).ok()?;
                    let all = reader.group_list_wire(1, 9).ok()?;
                    let out: Vec<(i64, i64, u64, u64)> = all
                        .into_iter()
                        .filter(|g| updated_gids.contains(&g.gid))
                        .map(|g| (g.gid, g.unread, g.ticked, g.total))
                        .collect();
                    Some(out)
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

async fn emit_counts_for_groups(
    state: &ServerState,
    gids: &[i64],
    force: bool,
) {
    let db_path: PathBuf = state.meta_db_file.clone();
    let want: Vec<i64> = gids.to_vec();
    let loaded = tokio::task::spawn_blocking(move || {
        let reader = StoreReader::open(&db_path).ok()?;
        let all = reader.group_list_wire(1, 9).ok()?;
        let rows: Vec<(i64, i64, u64, u64)> = all
            .into_iter()
            .filter(|g| want.contains(&g.gid))
            .map(|g| (g.gid, g.unread, g.ticked, g.total))
            .collect();
        Some(rows)
    })
    .await;

    if let Ok(Some(rows)) = loaded {
        state.events.emit_group_counts(rows, force);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wildcard_and_substring_matching_is_case_insensitive() {
        assert!(pattern_matches("emacs", "gmane.Emacs.Devel"));
        assert!(pattern_matches(
            "gmane.*.devel",
            "gmane.emacs.devel"
        ));
        assert!(pattern_matches("comp.?.c", "comp.x.c"));
        assert!(!pattern_matches("comp.?.c", "comp.lang.c"));
        assert!(!pattern_matches("rust", "gmane.emacs.devel"));
    }
}
