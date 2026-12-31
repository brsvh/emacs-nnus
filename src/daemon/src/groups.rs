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

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use nnus_core::{
    BodyStorage, DEFAULT_AGENT_CATEGORY, NnusConfig, RefreshPolicy,
    ServerId, now_unix_secs,
};
use nnus_proto::{
    GROUP_COLS, GroupDescribeParams, GroupDescribeResult,
    GroupDescriptionsEvent, GroupListParams, GroupListResult,
    GroupRowDetail, GroupRowHealth, GroupRowWire, GroupSelector,
    RawFrame, RpcErrorCode, SyncProgressEvent,
};
use nnus_store::{
    GroupKind, GroupWireRow, ServerRow, validate_group_level,
};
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
    let with_detail = params.with_detail;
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
            let oplog_counts =
                reader.oplog_group_counts().map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("oplog group counts query: {e}"),
                    )
                })?;
            let maildir_bytes = if with_detail {
                Some(reader.maildir_group_bytes().map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("maildir group bytes query: {e}"),
                    )
                })?)
            } else {
                None
            };
            Ok((raw_rows, pers_gids, oplog_counts, maildir_bytes))
        })
    })
    .await;

    let (raw_rows, pers_gids, oplog_counts, maildir_bytes) = match res
    {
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

    let result = assemble_group_list_result(
        state,
        &params,
        raw_rows,
        pers_gids.as_ref(),
        &oplog_counts,
        maildir_bytes.as_ref(),
    );
    response_frame(id, &result, Vec::new())
}

fn extract_special_use(
    params_obj: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    params_obj
        .and_then(|m| m.get("special_use"))
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn summarize_group_params(
    params_obj: Option<&serde_json::Map<String, serde_json::Value>>,
) -> Option<String> {
    let obj = params_obj?;
    let mut parts: Vec<String> = Vec::new();
    if obj
        .get("subject_fallback")
        .and_then(serde_json::Value::as_bool)
        == Some(false)
    {
        parts.push("[strict-refs]".to_owned());
    }
    if obj.get("visible").and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        parts.push("[pinned]".to_owned());
    }
    if obj.get("read_only").and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        parts.push("[ro]".to_owned());
    }
    if obj
        .get("refresh_unread_on_update")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        parts.push("[refresh-unread]".to_owned());
    }
    if let Some(target) = obj
        .get("expiry_target")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("[expiry:{target}]"));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn resolve_body_storage_label(
    cfg: &NnusConfig,
    row: &GroupWireRow,
) -> Option<String> {
    if row.kind == GroupKind::Search.as_i64() {
        return None;
    }
    if row.server_kind == "maildir" {
        return Some("ext-maildir".to_owned());
    }
    let bs = if let Some(srv) = cfg.server(&row.server_name) {
        srv.effective_body_storage(&cfg.general)
    } else if row.server_kind == "local" {
        cfg.general.body_storage
    } else {
        serde_json::from_str::<serde_json::Value>(&row.server_config)
            .ok()
            .and_then(|v| {
                v.get("body_storage")
                    .and_then(serde_json::Value::as_str)
                    .map(|s| {
                        if s == "maildir" {
                            BodyStorage::Maildir
                        } else {
                            BodyStorage::Nnpk
                        }
                    })
            })
            .unwrap_or(cfg.general.body_storage)
    };
    let label = match bs {
        BodyStorage::Maildir => "maildir",
        BodyStorage::Nnpk | _ => "nnpk",
    };
    Some(label.to_owned())
}

fn compute_row_last_sync(
    row: &GroupWireRow,
    mem_sync: &HashMap<i64, i64>,
) -> Option<i64> {
    [
        mem_sync.get(&row.gid).copied(),
        row.feed_last_fetch,
        row.maildir_last_scan,
        row.active_seen,
        row.server_active_fetched,
    ]
    .into_iter()
    .flatten()
    .filter(|&ts| ts > 0)
    .max()
}

fn assemble_group_list_result(
    state: &DaemonState,
    params: &GroupListParams,
    raw_rows: Vec<GroupWireRow>,
    pers_gids: Option<&HashSet<i64>>,
    oplog_counts: &HashMap<i64, (u32, u32)>,
    maildir_bytes: Option<&HashMap<i64, u64>>,
) -> GroupListResult {
    let cfg = state.nntp().config();
    let plugged = state.is_plugged();
    let idle_active = state.snapshot_imap_idle();
    let mem_sync = state.snapshot_group_last_sync();
    let config_warnings =
        u32::try_from(cfg.warnings().len()).unwrap_or(u32::MAX);

    let mut writeback_pending: u32 = 0;
    let mut writeback_failed: u32 = 0;
    for &(pend, fail) in oplog_counts.values() {
        writeback_pending = writeback_pending.saturating_add(pend);
        writeback_failed = writeback_failed.saturating_add(fail);
    }

    let mut rows: Vec<GroupRowWire> =
        Vec::with_capacity(raw_rows.len());
    let mut special_use_vec: Vec<Option<String>> =
        Vec::with_capacity(raw_rows.len());
    let mut health_vec: Vec<Option<GroupRowHealth>> =
        Vec::with_capacity(raw_rows.len());
    let mut detail_vec: Vec<Option<GroupRowDetail>> =
        if params.with_detail {
            Vec::with_capacity(raw_rows.len())
        } else {
            Vec::new()
        };
    let mut has_special_use = false;
    let mut has_health = false;
    let mut view_last_sync: Option<i64> = None;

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
            && g.kind != GroupKind::Search.as_i64()
        {
            continue;
        }
        if params.ticked_only && g.ticked == 0 {
            continue;
        }
        if params.dormant_only && g.dormant == 0 {
            continue;
        }
        if let Some(pset) = pers_gids
            && !pset.contains(&g.gid)
        {
            continue;
        }

        let (server_state, _) = state.effective_server_state(
            g.server_id,
            &g.server_kind,
            g.server_state,
        );
        let parsed_params = g.params.as_deref().and_then(|s| {
            serde_json::from_str::<serde_json::Value>(s).ok()
        });
        let params_obj = parsed_params
            .as_ref()
            .and_then(serde_json::Value::as_object);

        let su = extract_special_use(params_obj);
        if su.is_some() {
            has_special_use = true;
        }
        special_use_vec.push(su);

        let row_last_sync = compute_row_last_sync(&g, &mem_sync);
        if let Some(ts) = row_last_sync {
            view_last_sync =
                Some(view_last_sync.map_or(ts, |cur| cur.max(ts)));
        }

        let (op_pend, op_fail) =
            oplog_counts.get(&g.gid).copied().unwrap_or((0, 0));
        let imap_idle = g.server_kind == "imap"
            && idle_active.contains(&(g.server_id, g.name.clone()));
        let feed_error =
            g.feed_error.clone().filter(|s| !s.is_empty());
        let feed_http_status = g
            .feed_http_status
            .and_then(|c| u16::try_from(c).ok())
            .filter(|&c| feed_error.is_some() || c >= 400);
        let has_signal = imap_idle
            || feed_error.is_some()
            || feed_http_status.is_some()
            || op_pend > 0
            || op_fail > 0;
        let health_entry = if has_signal || params.with_detail {
            let h = GroupRowHealth {
                imap_idle,
                feed_error,
                feed_http_status,
                oplog_pending: op_pend,
                oplog_failed: op_fail,
                last_sync: row_last_sync,
            };
            if h.is_empty() { None } else { Some(h) }
        } else {
            None
        };
        if health_entry.is_some() {
            has_health = true;
        }
        health_vec.push(health_entry);

        if params.with_detail {
            let (cat_name, _) =
                cfg.agent.effective_category_for_group(&g.name);
            let agent_category = (cat_name != DEFAULT_AGENT_CATEGORY)
                .then_some(cat_name);
            let body_storage = resolve_body_storage_label(&cfg, &g);
            let mbytes = maildir_bytes
                .and_then(|m| m.get(&g.gid).copied())
                .filter(|&b| b > 0);
            let ov_high = (g.ov_high > 0).then_some(g.ov_high);
            detail_vec.push(Some(GroupRowDetail {
                dormant: g.dormant,
                ov_low: g.ov_low,
                ov_high,
                active_low: g.active_low,
                active_high: g.active_high,
                active_count: g.active_count,
                highest_modseq: g.highest_modseq,
                body_storage,
                maildir_bytes: mbytes,
                agent_category,
                params_summary: summarize_group_params(params_obj),
            }));
        }

        let desc = if params.with_desc {
            g.description
        } else {
            None
        };
        rows.push(GroupRowWire(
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
            g.server_name,
            g.server_kind,
            server_state,
        ));
    }

    let cols = GROUP_COLS.iter().map(|s| (*s).to_owned()).collect();
    GroupListResult {
        cols,
        rows,
        special_use: has_special_use.then_some(special_use_vec),
        health: has_health.then_some(health_vec),
        detail: params.with_detail.then_some(detail_vec),
        plugged,
        last_sync: view_last_sync,
        writeback_pending,
        writeback_failed,
        config_warnings,
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use nnus_core::{Epoch, NnusConfig};
    use nnus_proto::ResponseEnvelope;
    use nnus_store::{
        FeedStateUpdate, MaildirNewEntry, MaildirScanCommit,
        NewOplogEntry, OplogCompletion, OplogOp, OplogState,
        SERVER_STATE_DISABLED,
    };

    #[tokio::test]
    async fn handle_group_list_projects_14_cols_and_detail()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-daemon-grp-list-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let stage = Arc::new(crate::stage::StageManager::new(
            None, None, None,
        ));
        let state = DaemonState::new_for_tests(&dir, stage);

        // Configure an NNTP server with body_storage = "maildir" to
        // generate 1 non-blocking config warning, plus an Agent
        // category.
        let cfg_toml = concat!(
            "[servers.news]\n",
            "kind = \"nntp\"\n",
            "host = \"127.0.0.1\"\n",
            "body_storage = \"maildir\"\n",
            "[agent.categories.work]\n",
            "groups = [\"INBOX\"]\n"
        );
        let cfg = NnusConfig::parse_toml(cfg_toml)
            .map_err(|e| e.to_string())?;
        state.nntp().replace_config(cfg);
        state.set_plugged(false);

        let w = state.shared_writer().await?;
        let imap_sid = w
            .ensure_server(
                "imap",
                "fastmail",
                r#"{"host":"imap.ex"}"#,
            )
            .map_err(|e| e.to_string())?;
        let inbox = w
            .ensure_group(
                imap_sid,
                "INBOX",
                GroupKind::Mailbox.as_i64(),
            )
            .map_err(|e| e.to_string())?;
        w.set_group_params(
            inbox,
            Some(concat!(
                r#"{"special_use":"\\Inbox","#,
                r#""subject_fallback":false,"visible":true}"#,
            )),
        )
        .map_err(|e| e.to_string())?;

        let feed_sid = w
            .ensure_server("feed", "feeds", "{}")
            .map_err(|e| e.to_string())?;
        let fgrp = w
            .ensure_group(
                feed_sid,
                "broken.rss",
                GroupKind::Feed.as_i64(),
            )
            .map_err(|e| e.to_string())?;
        w.upsert_feed_state(FeedStateUpdate {
            group_id: fgrp,
            etag: None,
            last_modified: None,
            last_fetch: 1_767_000_100,
            next_fetch: 1_767_001_000,
            http_status: Some(404),
            error: Some("HTTP 404".to_owned()),
        })
        .map_err(|e| e.to_string())?;

        let md_sid = w
            .ensure_server(
                "maildir",
                "work-md",
                r#"{"path":"/mail"}"#,
            )
            .map_err(|e| e.to_string())?;
        let md_grp = w
            .ensure_group(
                md_sid,
                "INBOX",
                GroupKind::Mailbox.as_i64(),
            )
            .map_err(|e| e.to_string())?;
        w.commit_maildir_scan(MaildirScanCommit {
            group_id: md_grp,
            rel_path: "INBOX".to_owned(),
            cur_mtime_ns: 10,
            new_mtime_ns: 10,
            scanned_at: 1_767_000_200,
            added: vec![MaildirNewEntry {
                subdir: "cur".to_owned(),
                filename: "1700.P1Q1,U=1:2,S".to_owned(),
                base_prefix: "1700.P1Q1,U=1".to_owned(),
                uid: Some(1),
                disk_flags: "S".to_owned(),
                size: 12_345,
                mtime_ns: 10,
                mid: "m-d1@ex".to_owned(),
                mid_h: 12345,
                subject: "Hi".to_owned(),
                author: "Alice <a@ex>".to_owned(),
                date: Some(1_767_000_000),
                refs: None,
                ref_mids: Vec::new(),
                refs_malformed: false,
                subj_h: None,
                lines: Some(3),
                mime_class: None,
                extra: None,
                body_h: None,
            }],
            updated: Vec::new(),
            removed: Vec::new(),
        })
        .map_err(|e| e.to_string())?;

        let denied_sid = w
            .ensure_server("nntp", "news", r#"{"host":"127.0.0.1"}"#)
            .map_err(|e| e.to_string())?;
        w.update_server_state(denied_sid, SERVER_STATE_DISABLED)
            .map_err(|e| e.to_string())?;
        let _ngrp = w
            .ensure_group(
                denied_sid,
                "comp.lang.rust",
                GroupKind::Newsgroup.as_i64(),
            )
            .map_err(|e| e.to_string())?;

        let seqs = w
            .enqueue_oplog(vec![
                NewOplogEntry {
                    group_id: inbox,
                    epoch: Epoch::new(0),
                    artnum: 1,
                    op: OplogOp::AddFlags,
                    arg: Some("S".to_owned()),
                    base_modseq: None,
                },
                NewOplogEntry {
                    group_id: inbox,
                    epoch: Epoch::new(0),
                    artnum: 2,
                    op: OplogOp::AddFlags,
                    arg: Some("F".to_owned()),
                    base_modseq: None,
                },
            ])
            .map_err(|e| e.to_string())?;
        let _ = w
            .complete_oplog_batch(vec![OplogCompletion {
                seq: seqs[1],
                state: OplogState::Failed,
                error: Some("denied".to_owned()),
                increment_tries: true,
            }])
            .map_err(|e| e.to_string())?;

        // Mark IMAP IDLE active; single-line call omits detail.
        state.mark_imap_idle(imap_sid.get(), "INBOX");
        let f1 = handle_group_list(
            1,
            serde_json::json!({ "max_level": 5 }),
            &state,
        )
        .await;
        let env1: ResponseEnvelope = serde_json::from_slice(&f1.json)
            .map_err(|e| e.to_string())?;
        let r1: GroupListResult = serde_json::from_value(env1.r)
            .map_err(|e| e.to_string())?;
        assert_eq!(r1.cols.len(), 14);
        assert_eq!(r1.rows.len(), 4);
        assert!(r1.detail.is_none());
        assert!(!r1.plugged);
        assert_eq!(r1.writeback_pending, 1);
        assert_eq!(r1.writeback_failed, 1);
        assert_eq!(r1.config_warnings, 1);
        assert_eq!(r1.last_sync, Some(1_767_000_200));

        let imap_idx = r1
            .rows
            .iter()
            .position(|r| r.0 == inbox.get())
            .ok_or("imap row missing")?;
        assert_eq!(r1.rows[imap_idx].11, "fastmail");
        assert_eq!(r1.rows[imap_idx].12, "imap");
        assert_eq!(
            r1.special_use
                .as_ref()
                .and_then(|v| v[imap_idx].as_deref()),
            Some("\\Inbox")
        );
        let imap_h = r1
            .health
            .as_ref()
            .and_then(|v| v[imap_idx].as_ref())
            .ok_or("imap health missing")?;
        assert!(imap_h.imap_idle);
        assert_eq!(imap_h.oplog_pending, 1);
        assert_eq!(imap_h.oplog_failed, 1);

        let feed_idx = r1
            .rows
            .iter()
            .position(|r| r.0 == fgrp.get())
            .ok_or("feed row missing")?;
        let feed_h = r1
            .health
            .as_ref()
            .and_then(|v| v[feed_idx].as_ref())
            .ok_or("feed health missing")?;
        assert_eq!(feed_h.feed_http_status, Some(404));
        assert_eq!(feed_h.feed_error.as_deref(), Some("HTTP 404"));

        let news_idx = r1
            .rows
            .iter()
            .position(|r| r.5 == "comp.lang.rust")
            .ok_or("news row missing")?;
        assert_eq!(r1.rows[news_idx].13, "denied");

        // Clear IDLE and request `with_detail: true`.
        state.clear_imap_idle(imap_sid.get(), "INBOX");
        let f2 = handle_group_list(
            2,
            serde_json::json!({
                "max_level": 5,
                "with_detail": true
            }),
            &state,
        )
        .await;
        let env2: ResponseEnvelope = serde_json::from_slice(&f2.json)
            .map_err(|e| e.to_string())?;
        let r2: GroupListResult = serde_json::from_value(env2.r)
            .map_err(|e| e.to_string())?;
        let imap_h2 = r2
            .health
            .as_ref()
            .and_then(|v| v[imap_idx].as_ref())
            .ok_or("imap health2 missing")?;
        assert!(!imap_h2.imap_idle);
        let det = r2.detail.as_ref().ok_or("detail missing")?;
        let imap_d =
            det[imap_idx].as_ref().ok_or("imap detail missing")?;
        assert_eq!(imap_d.agent_category.as_deref(), Some("work"));
        assert_eq!(
            imap_d.params_summary.as_deref(),
            Some("[strict-refs] [pinned]")
        );
        assert_eq!(imap_d.body_storage.as_deref(), Some("nnpk"));

        let md_idx = r2
            .rows
            .iter()
            .position(|r| r.0 == md_grp.get())
            .ok_or("md row missing")?;
        let md_d = det[md_idx].as_ref().ok_or("md detail missing")?;
        assert_eq!(md_d.body_storage.as_deref(), Some("ext-maildir"));
        assert_eq!(md_d.maildir_bytes, Some(12_345));

        state.store.shutdown();
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
