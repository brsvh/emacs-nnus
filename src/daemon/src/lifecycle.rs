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

//! Daemon RPC handlers for persistent article migration
//! (`article.persist`, `article.unpersist`), declarative Agent
//! policy and offline/plugged state (`agent.policy`, `agent.fetch`),
//! and local expiry / pack compaction (`expire.run`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use nnus_core::{
    AgentCategoryConfig, AgentFetchMode, Aid, DEFAULT_AGENT_CATEGORY,
    GroupId, ServerId, validate_category_name,
};
use nnus_proto::{
    AgentCategoryWire, AgentFetchParams, AgentFetchResult,
    AgentPolicyOpWire, AgentPolicyParams, AgentPolicyResult,
    ArticlePersistParams, ArticlePersistResult, ExpireRunParams,
    ExpireRunResult, GroupSelector, RawFrame, RpcErrorCode,
    SyncProgressEvent, TargetsWire,
};
use nnus_store::{
    FetchSelector, LEVEL_KILLED, LEVEL_SUBSCRIBED_MAX, MarkOp,
    SERVER_STATE_OFFLINE, SERVER_STATE_OK, StoreReader,
};
use nnus_sync::{
    ExpireConfig, FetchConfig, download_nntp_article_configured,
    fetch_nntp_bodies, migrate_articles_pool, run_local_expiry,
    store_downloaded_persistent_articles, write_config_atomic,
};
use serde_json::Value;
use tracing::warn;

use crate::groups::{
    emit_counts_for_groups, map_sync_err_code, open_or_init_reader,
    with_reader_sync, with_writer_sync,
};
use crate::jobs::ServerJobKind;
use crate::server::{ServerState, error_frame, response_frame};

fn category_to_wire(
    name: String,
    cat: AgentCategoryConfig,
) -> AgentCategoryWire {
    AgentCategoryWire {
        name,
        fetch_mode: cat.fetch_mode.as_str().to_owned(),
        recent_count: cat.recent_count,
        max_bytes: cat.max_bytes,
        max_lines: cat.max_lines,
        unread_only: cat.unread_only,
        expire_read_days: cat.expire_read_days,
        expire_unread_days: cat.expire_unread_days,
        expirable_wait_days: cat.expirable_wait_days,
        forget_after_days: cat.forget_after_days,
        groups: cat.groups,
    }
}

fn build_policy_result(
    state: &ServerState,
    cfg: &nnus_core::NnusConfig,
) -> AgentPolicyResult {
    let cats: Vec<AgentCategoryWire> = cfg
        .agent
        .all_categories_with_default()
        .into_iter()
        .map(|(n, c)| category_to_wire(n, c))
        .collect();
    AgentPolicyResult {
        plugged: state.is_plugged(),
        covered_servers: cfg.agent.covered_servers.clone(),
        categories: cats,
        server_state: None,
        sid: None,
        synced_flags: 0,
        updated_groups: 0,
    }
}

fn parse_fetch_mode(
    raw: &str,
) -> Result<AgentFetchMode, (RpcErrorCode, String)> {
    match raw.trim() {
        "none" => Ok(AgentFetchMode::None),
        "recent" => Ok(AgentFetchMode::Recent),
        "all" => Ok(AgentFetchMode::All),
        other => Err((
            RpcErrorCode::InvalidParams,
            format!(
                concat!(
                    "invalid fetch_mode '{0}'; ",
                    "expected none, recent, or all"
                ),
                other
            ),
        )),
    }
}

fn resolve_server_for_policy(
    reader: &StoreReader,
    sid: Option<i64>,
    name: Option<&str>,
    groups: &[i64],
) -> Result<nnus_store::ServerRow, (RpcErrorCode, String)> {
    if let Some(id) = sid {
        let row = reader
            .server_by_id(ServerId::new(id))
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server lookup: {e}"),
                )
            })?
            .ok_or_else(|| {
                (
                    RpcErrorCode::NotFound,
                    format!("server {id} not found"),
                )
            })?;
        return Ok(row);
    }
    if let Some(sname) = name.map(str::trim).filter(|s| !s.is_empty())
    {
        let row = reader
            .server_by_name(sname)
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server lookup: {e}"),
                )
            })?
            .ok_or_else(|| {
                (
                    RpcErrorCode::NotFound,
                    format!("server '{sname}' not found"),
                )
            })?;
        return Ok(row);
    }
    if let Some(&gid) = groups.first() {
        let gmeta = reader
            .group_view_meta(GroupId::new(gid))
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("group lookup: {e}"),
                )
            })?
            .ok_or_else(|| {
                (
                    RpcErrorCode::NotFound,
                    format!("group {gid} not found"),
                )
            })?;
        let row = reader
            .server_by_id(gmeta.server_id)
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server lookup: {e}"),
                )
            })?
            .ok_or_else(|| {
                (
                    RpcErrorCode::NotFound,
                    format!("server {} not found", gmeta.server_id),
                )
            })?;
        return Ok(row);
    }
    Err((
        RpcErrorCode::InvalidParams,
        "sid, server, or groups is required".to_owned(),
    ))
}

fn sync_group_agent_params(
    state: &ServerState,
    cfg: &nnus_core::NnusConfig,
    group_ids: &[GroupId],
) {
    if group_ids.is_empty() {
        return;
    }
    let db = state.meta_db_file.clone();
    let Ok(reader) = open_or_init_reader(&db) else {
        return;
    };
    let mut updates: Vec<(GroupId, String)> = Vec::new();
    for &gid in group_ids {
        let Ok(Some(meta)) = reader.group_view_meta(gid) else {
            continue;
        };
        let (cat_name, _) =
            cfg.agent.effective_category_for_group(&meta.group_name);
        let existing = reader.group_params(gid).ok().flatten();
        let mut obj = existing
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default();
        if cat_name == DEFAULT_AGENT_CATEGORY {
            obj.remove("agent_category");
        } else {
            obj.insert(
                "agent_category".to_owned(),
                Value::String(cat_name),
            );
        }
        if let Ok(raw) = serde_json::to_string(&Value::Object(obj)) {
            updates.push((gid, raw));
        }
    }
    let _ = with_writer_sync(&state.writer, &db, |w| {
        for (gid, raw) in updates {
            w.set_group_params(gid, Some(&raw))?;
        }
        Ok(())
    });
}

/// Handle `article.persist` (`*`) and `article.unpersist` (`M-*`).
pub(crate) async fn handle_article_persist(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
    session: &str,
    to_persistent: bool,
) -> RawFrame {
    let params: ArticlePersistParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid persist params: {err}"),
                );
            }
        };

    let view_opt = params
        .view
        .or_else(|| params.targets.as_ref().and_then(|t| t.view));
    let resolved_u32: Vec<u32> = if let Some(vid) = view_opt {
        let targets = params.targets.unwrap_or(TargetsWire {
            view: Some(vid),
            n: None,
            region: None,
            process: true,
            current: None,
            aids: if params.aids.is_empty() {
                None
            } else {
                Some(params.aids.clone())
            },
        });
        match state.views.resolve_targets_for_view(
            vid,
            session,
            &targets,
            params.clear_process,
        ) {
            Ok((_, aids)) => aids,
            Err((code, msg)) => {
                return error_frame(Some(id), code, msg);
            }
        }
    } else {
        params
            .aids
            .iter()
            .filter_map(|&a| u32::try_from(a).ok())
            .collect()
    };

    if resolved_u32.is_empty() {
        return response_frame(
            id,
            &ArticlePersistResult::default(),
            Vec::new(),
        );
    }

    let resolved_aids: Vec<Aid> = resolved_u32
        .iter()
        .map(|&a| Aid::new(i64::from(a)))
        .collect();
    let db = state.meta_db_file.clone();
    let pers_dir = state.persistent_dir.clone();
    let cache_dir = state.cache_pack_dir.clone();
    let writer_cell = Arc::clone(&state.writer);
    let readers = Arc::clone(&state.readers);
    let aids_for_local = resolved_aids.clone();

    let local_res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&writer_cell, &db, |w| {
            with_reader_sync(&readers, &db, |r| {
                let eff_cache = r
                    .cache_pack_dir_hint()
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| cache_dir.clone());
                migrate_articles_pool(
                    w,
                    r,
                    &aids_for_local,
                    to_persistent,
                    &pers_dir,
                    &eff_cache,
                )
                .map_err(|e| {
                    (
                        map_sync_err_code(&e),
                        format!("pool migration failed: {e}"),
                    )
                })
            })
            .map_err(|(_, msg)| {
                nnus_store::StoreError::InvalidInput(msg)
            })
        })
    })
    .await;

    let mut mig = match local_res {
        Ok(Ok(rep)) => rep,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("persist task failed: {err}"),
            );
        }
    };

    let mut fetched_online = 0usize;
    let mut offline_blocked = 0usize;
    let mut persist_job: Option<u64> = None;
    let mut pending_fetch = 0usize;

    // Non-blocking background fetch path for `Overview -> Persistent`
    // when the caller requests `sync == false`.
    if to_persistent && !mig.needs_fetch.is_empty() && !params.sync {
        let rows_bg = std::mem::take(&mut mig.needs_fetch);
        pending_fetch = rows_bg.len();
        let st_bg = Arc::clone(state);
        let ev_bg = Arc::clone(&state.events);
        let scope = rows_bg
            .first()
            .map(|r| format!("a{}:{}", r.aid.get(), rows_bg.len()));
        let jid = state.jobs.submit_singleflight(
            0,
            ServerJobKind::PersistFetch,
            scope,
            ev_bg,
            move |_job| async move {
                let mut downloaded: Vec<(Aid, Vec<u8>)> = Vec::new();
                for row in &rows_bg {
                    if row.mid.is_empty() {
                        continue;
                    }
                    let db_l = st_bg.meta_db_file.clone();
                    let readers_l = Arc::clone(&st_bg.readers);
                    let aid = row.aid;
                    let srv_info =
                        tokio::task::spawn_blocking(move || {
                            with_reader_sync(&readers_l, &db_l, |r| {
                                let Some((sid, sname, _, _)) = r
                                    .article_primary_group(aid)
                                    .map_err(|e| {
                                        (
                                            RpcErrorCode::StoreError,
                                            format!(
                                                "group lookup: {e}"
                                            ),
                                        )
                                    })?
                                else {
                                    return Ok(None);
                                };
                                let srv = r
                                    .server_by_id(sid)
                                    .map_err(|e| {
                                        (
                                            RpcErrorCode::StoreError,
                                            format!(
                                                "server lookup: {e}"
                                            ),
                                        )
                                    })?;
                                Ok(srv.map(|s| {
                                    (
                                        sid.get(),
                                        sname,
                                        s.config,
                                        s.state,
                                    )
                                }))
                            })
                        })
                        .await;

                    let Some((sid, sname, sconfig, sstate)) =
                        (match srv_info {
                            Ok(Ok(v)) => v,
                            _ => None,
                        })
                    else {
                        continue;
                    };
                    if st_bg.is_server_network_blocked(sid, sstate) {
                        continue;
                    }
                    let Ok(resolved_srv) = st_bg
                        .nntp
                        .resolve_nntp_server(&sname, Some(&sconfig))
                    else {
                        continue;
                    };
                    let pool = st_bg.nntp.pool_for(&resolved_srv);
                    if let Ok(
                        nnus_sync::ArticleDownload::Downloaded {
                            raw,
                            ..
                        },
                    ) = download_nntp_article_configured(
                        &st_bg.reader_pool,
                        row.aid,
                        &resolved_srv,
                        Some(&pool),
                    )
                    .await
                    {
                        downloaded.push((row.aid, raw));
                    }
                }
                if downloaded.is_empty() {
                    return Ok(Some(0));
                }
                let downloaded_aids: Vec<u32> = downloaded
                    .iter()
                    .filter_map(|(a, _)| u32::try_from(a.get()).ok())
                    .collect();
                let db_s = st_bg.meta_db_file.clone();
                let pers_dir_s = st_bg.persistent_dir.clone();
                let writer_s = Arc::clone(&st_bg.writer);
                let readers_s = Arc::clone(&st_bg.readers);
                let (cnt, _) =
                    tokio::task::spawn_blocking(move || {
                        with_writer_sync(&writer_s, &db_s, |w| {
                            with_reader_sync(&readers_s, &db_s, |r| {
                            store_downloaded_persistent_articles(
                                w,
                                r,
                                &downloaded,
                                &pers_dir_s,
                            )
                            .map_err(|e| {
                                (
                                    map_sync_err_code(&e),
                                    format!(
                                        "store persistent failed: {e}"
                                    ),
                                )
                            })
                        })
                        .map_err(|(_, msg)| {
                            nnus_store::StoreError::InvalidInput(msg)
                        })
                        })
                    })
                    .await
                    .map_err(|e| format!("persist task failed: {e}"))?
                    .map_err(|(_, msg)| msg)?;
                if !downloaded_aids.is_empty() {
                    st_bg.views.set_persistent_bit_for_aids(
                        &downloaded_aids,
                        true,
                    );
                    st_bg.notify_index_dirty();
                }
                Ok(Some(cnt as u64))
            },
        );
        persist_job = Some(jid);
    }

    // Online fetch path for `Overview -> Persistent` when plugged.
    if to_persistent && !mig.needs_fetch.is_empty() {
        let mut downloaded: Vec<(Aid, Vec<u8>)> = Vec::new();
        for row in &mig.needs_fetch {
            if row.mid.is_empty() {
                mig.skipped += 1;
                continue;
            }
            let db_l = state.meta_db_file.clone();
            let readers_l = Arc::clone(&state.readers);
            let aid = row.aid;
            let srv_info = tokio::task::spawn_blocking(move || {
                with_reader_sync(&readers_l, &db_l, |r| {
                    let Some((sid, sname, _, _)) = r
                        .article_primary_group(aid)
                        .map_err(|e| {
                            (
                                RpcErrorCode::StoreError,
                                format!("group lookup: {e}"),
                            )
                        })?
                    else {
                        return Ok(None);
                    };
                    let srv = r.server_by_id(sid).map_err(|e| {
                        (
                            RpcErrorCode::StoreError,
                            format!("server lookup: {e}"),
                        )
                    })?;
                    Ok(srv.map(|s| {
                        (sid.get(), sname, s.config, s.state)
                    }))
                })
            })
            .await;

            let Some((sid, sname, sconfig, sstate)) = (match srv_info
            {
                Ok(Ok(v)) => v,
                _ => None,
            }) else {
                mig.skipped += 1;
                continue;
            };

            if state.is_server_network_blocked(sid, sstate) {
                offline_blocked += 1;
                mig.skipped += 1;
                continue;
            }

            let resolved_srv = match state
                .nntp
                .resolve_nntp_server(&sname, Some(&sconfig))
            {
                Ok(s) => s,
                Err(_) => {
                    mig.skipped += 1;
                    continue;
                }
            };

            let pool = state.nntp.pool_for(&resolved_srv);
            match download_nntp_article_configured(
                &state.reader_pool,
                row.aid,
                &resolved_srv,
                Some(&pool),
            )
            .await
            {
                Ok(nnus_sync::ArticleDownload::Downloaded {
                    raw,
                    ..
                }) => {
                    downloaded.push((row.aid, raw));
                }
                _ => {
                    mig.skipped += 1;
                }
            }
        }

        if !downloaded.is_empty() {
            let downloaded_aids: Vec<u32> = downloaded
                .iter()
                .filter_map(|(a, _)| u32::try_from(a.get()).ok())
                .collect();
            let db_s = state.meta_db_file.clone();
            let pers_dir_s = state.persistent_dir.clone();
            let writer_s = Arc::clone(&state.writer);
            let readers_s = Arc::clone(&state.readers);
            let stored = tokio::task::spawn_blocking(move || {
                with_writer_sync(&writer_s, &db_s, |w| {
                    with_reader_sync(&readers_s, &db_s, |r| {
                        store_downloaded_persistent_articles(
                            w,
                            r,
                            &downloaded,
                            &pers_dir_s,
                        )
                        .map_err(|e| {
                            (
                                map_sync_err_code(&e),
                                format!(
                                    "store persistent failed: {e}"
                                ),
                            )
                        })
                    })
                    .map_err(|(_, msg)| {
                        nnus_store::StoreError::InvalidInput(msg)
                    })
                })
            })
            .await;

            match stored {
                Ok(Ok((cnt, bytes))) => {
                    fetched_online = cnt;
                    mig.migrated += cnt;
                    mig.moved_bytes =
                        mig.moved_bytes.saturating_add(bytes);
                    mig.migrated_aids.extend(downloaded_aids);
                }
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!(
                            "store persistent task failed: {err}"
                        ),
                    );
                }
            }
        } else if mig.migrated == 0
            && mig.already == 0
            && offline_blocked > 0
        {
            return error_frame(
                Some(id),
                RpcErrorCode::SyncError,
                concat!(
                    "cannot persist uncached article ",
                    "while offline or unplugged"
                )
                .to_owned(),
            );
        }
    }

    if !mig.migrated_aids.is_empty() {
        state.views.set_persistent_bit_for_aids(
            &mig.migrated_aids,
            to_persistent,
        );
    }

    let result = ArticlePersistResult {
        resolved: resolved_u32.into_iter().map(i64::from).collect(),
        migrated: mig.migrated,
        fetched: fetched_online,
        already: mig.already,
        skipped: mig.skipped,
        moved_bytes: mig.moved_bytes,
        job: persist_job,
        pending_fetch,
    };
    response_frame(id, &result, Vec::new())
}

/// Handle `agent.policy` (declarative `[agent]` config CRUD,
/// plugged/offline toggles, and offline flag sync).
pub(crate) async fn handle_agent_policy(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
) -> RawFrame {
    let params: AgentPolicyParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid agent.policy params: {err}"),
                );
            }
        };

    match params.op {
        AgentPolicyOpWire::List => {
            let cfg = state.nntp.config();
            let res = build_policy_result(state, &cfg);
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::SetPlugged => {
            let next = params.plugged.unwrap_or(!state.is_plugged());
            state.set_plugged(next);
            let mut cfg = state.nntp.config();
            cfg.agent.plugged = next;
            if !next {
                for name in cfg.servers.keys() {
                    state.nntp.evict_server(name);
                }
                state.nntp.evict_all_idle();
            }
            let cfg_file = state.config_file.clone();
            let cfg_w = cfg.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                write_config_atomic(&cfg_file, &cfg_w)
            })
            .await
            .unwrap_or_else(|e| {
                Err(nnus_sync::SyncError::Task(e.to_string()))
            }) {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("failed saving config.toml: {err}"),
                );
            }
            state.nntp.replace_config(cfg.clone());
            state.notify_config_reload();
            let res = build_policy_result(state, &cfg);
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::SetServerOffline => {
            let db = state.meta_db_file.clone();
            let readers = Arc::clone(&state.readers);
            let sid_p = params.sid;
            let srv_p = params.server.clone();
            let grps_p = params.groups.clone();
            let srv_res = tokio::task::spawn_blocking(move || {
                with_reader_sync(&readers, &db, |r| {
                    resolve_server_for_policy(
                        r,
                        sid_p,
                        srv_p.as_deref(),
                        &grps_p,
                    )
                })
            })
            .await;
            let srv = match srv_res {
                Ok(Ok(s)) => s,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("server lookup task failed: {err}"),
                    );
                }
            };
            if srv.kind == "local" {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "cannot set built-in local server offline"
                        .to_owned(),
                );
            }
            let currently_offline =
                state.is_server_explicitly_offline(srv.id, srv.state);
            let next_offline =
                params.offline.unwrap_or(!currently_offline);
            let next_db_state = if next_offline {
                SERVER_STATE_OFFLINE
            } else {
                SERVER_STATE_OK
            };
            let next_rt_state =
                if next_offline { "offline" } else { "closed" };
            if next_offline {
                state.nntp.evict_server(&srv.name);
            }
            let db_w = state.meta_db_file.clone();
            let writer_c = Arc::clone(&state.writer);
            let sid = ServerId::new(srv.id);
            let upd = tokio::task::spawn_blocking(move || {
                with_writer_sync(&writer_c, &db_w, |w| {
                    w.update_server_state(sid, next_db_state)
                })
            })
            .await;
            match upd {
                Ok(Ok(())) => {}
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!(
                            "server offline update failed: {err}"
                        ),
                    );
                }
            }
            state.set_server_runtime_state(
                srv.id,
                next_rt_state,
                None,
            );
            let cfg = state.nntp.config();
            let mut res = build_policy_result(state, &cfg);
            res.sid = Some(srv.id);
            res.server_state = Some(next_rt_state.to_owned());
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::ServerEnroll
        | AgentPolicyOpWire::ServerRemove => {
            let enroll = params.op == AgentPolicyOpWire::ServerEnroll;
            let db = state.meta_db_file.clone();
            let readers = Arc::clone(&state.readers);
            let sid_p = params.sid;
            let srv_p = params.server.clone();
            let srv_res = tokio::task::spawn_blocking(move || {
                with_reader_sync(&readers, &db, |r| {
                    resolve_server_for_policy(
                        r,
                        sid_p,
                        srv_p.as_deref(),
                        &[],
                    )
                })
            })
            .await;
            let srv = match srv_res {
                Ok(Ok(s)) => s,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("server lookup task failed: {err}"),
                    );
                }
            };
            if srv.kind == "local" {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "built-in local server does not use Agent"
                        .to_owned(),
                );
            }
            let mut cfg = state.nntp.config();
            if enroll {
                cfg.agent.enroll_server(&srv.name);
            } else {
                cfg.agent.remove_server(&srv.name);
            }
            if let Err(err) = cfg.validate() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    err.to_string(),
                );
            }
            let cfg_file = state.config_file.clone();
            let cfg_w = cfg.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                write_config_atomic(&cfg_file, &cfg_w)
            })
            .await
            .unwrap_or_else(|e| {
                Err(nnus_sync::SyncError::Task(e.to_string()))
            }) {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("failed saving config.toml: {err}"),
                );
            }
            state.nntp.replace_config(cfg.clone());
            state.notify_config_reload();
            let mut res = build_policy_result(state, &cfg);
            res.sid = Some(srv.id);
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::CategoryUpsert => {
            let Some(cat_name) = params
                .category
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "category name is required".to_owned(),
                );
            };
            if let Err(err) = validate_category_name(cat_name) {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    err.to_string(),
                );
            }
            let mut cfg = state.nntp.config();
            let mut entry = cfg
                .agent
                .categories
                .get(cat_name)
                .cloned()
                .unwrap_or_default();
            if let Some(ref fm) = params.fetch_mode {
                match parse_fetch_mode(fm) {
                    Ok(m) => entry.fetch_mode = m,
                    Err((code, msg)) => {
                        return error_frame(Some(id), code, msg);
                    }
                }
            }
            if let Some(v) = params.recent_count {
                entry.recent_count = v;
            }
            if let Some(v) = params.max_bytes {
                entry.max_bytes = v;
            }
            if let Some(v) = params.max_lines {
                entry.max_lines = v;
            }
            if let Some(v) = params.unread_only {
                entry.unread_only = v;
            }
            if let Some(v) = params.expire_read_days {
                entry.expire_read_days = v;
            }
            if let Some(v) = params.expire_unread_days {
                entry.expire_unread_days = v;
            }
            if let Some(v) = params.expirable_wait_days {
                entry.expirable_wait_days = v;
            }
            if let Some(v) = params.forget_after_days {
                entry.forget_after_days = v;
            }
            if let Some(mut gnames) = params.group_names {
                gnames.retain(|g| !g.trim().is_empty());
                gnames.sort();
                gnames.dedup();
                if cat_name != DEFAULT_AGENT_CATEGORY {
                    for (other_name, other_cat) in
                        &mut cfg.agent.categories
                    {
                        if other_name != cat_name {
                            other_cat
                                .groups
                                .retain(|g| !gnames.contains(g));
                        }
                    }
                    entry.groups = gnames;
                } else {
                    entry.groups.clear();
                }
            }
            cfg.agent.categories.insert(cat_name.to_owned(), entry);
            if let Err(err) = cfg.validate() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    err.to_string(),
                );
            }
            let cfg_file = state.config_file.clone();
            let cfg_w = cfg.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                write_config_atomic(&cfg_file, &cfg_w)
            })
            .await
            .unwrap_or_else(|e| {
                Err(nnus_sync::SyncError::Task(e.to_string()))
            }) {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("failed saving config.toml: {err}"),
                );
            }
            state.nntp.replace_config(cfg.clone());
            state.notify_config_reload();
            let res = build_policy_result(state, &cfg);
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::CategoryCopy => {
            let Some(src_name) = params
                .category
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "source category name is required".to_owned(),
                );
            };
            let Some(dst_name) = params
                .to
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "destination category name 'to' is required"
                        .to_owned(),
                );
            };
            if let Err(err) = validate_category_name(dst_name) {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    err.to_string(),
                );
            }
            let mut cfg = state.nntp.config();
            let all = cfg.agent.all_categories_with_default();
            let Some(mut copied) = all.get(src_name).cloned() else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::NotFound,
                    format!("category '{src_name}' not found"),
                );
            };
            copied.groups.clear();
            cfg.agent.categories.insert(dst_name.to_owned(), copied);
            let cfg_file = state.config_file.clone();
            let cfg_w = cfg.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                write_config_atomic(&cfg_file, &cfg_w)
            })
            .await
            .unwrap_or_else(|e| {
                Err(nnus_sync::SyncError::Task(e.to_string()))
            }) {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("failed saving config.toml: {err}"),
                );
            }
            state.nntp.replace_config(cfg.clone());
            state.notify_config_reload();
            let res = build_policy_result(state, &cfg);
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::CategoryDelete => {
            let Some(cat_name) = params
                .category
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "category name is required".to_owned(),
                );
            };
            if cat_name == DEFAULT_AGENT_CATEGORY {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "cannot delete the built-in 'default' category"
                        .to_owned(),
                );
            }
            let mut cfg = state.nntp.config();
            if cfg.agent.categories.remove(cat_name).is_none() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::NotFound,
                    format!("category '{cat_name}' not found"),
                );
            }
            let cfg_file = state.config_file.clone();
            let cfg_w = cfg.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                write_config_atomic(&cfg_file, &cfg_w)
            })
            .await
            .unwrap_or_else(|e| {
                Err(nnus_sync::SyncError::Task(e.to_string()))
            }) {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("failed saving config.toml: {err}"),
                );
            }
            state.nntp.replace_config(cfg.clone());
            state.notify_config_reload();
            let res = build_policy_result(state, &cfg);
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::GroupAssign
        | AgentPolicyOpWire::GroupUnassign => {
            let assign = params.op == AgentPolicyOpWire::GroupAssign;
            let cat_name = if assign {
                let Some(c) = params
                    .category
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InvalidParams,
                        "category is required for group-assign"
                            .to_owned(),
                    );
                };
                if let Err(err) = validate_category_name(c) {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InvalidParams,
                        err.to_string(),
                    );
                }
                c.to_owned()
            } else {
                DEFAULT_AGENT_CATEGORY.to_owned()
            };
            if params.groups.is_empty() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "groups must not be empty".to_owned(),
                );
            }
            let db = state.meta_db_file.clone();
            let readers = Arc::clone(&state.readers);
            let gids: Vec<GroupId> = params
                .groups
                .iter()
                .map(|&g| GroupId::new(g))
                .collect();
            let gids_q = gids.clone();
            let names_res = tokio::task::spawn_blocking(move || {
                with_reader_sync(&readers, &db, |r| {
                    let mut out = Vec::with_capacity(gids_q.len());
                    for gid in gids_q {
                        if let Some(meta) =
                            r.group_view_meta(gid).map_err(|e| {
                                (
                                    RpcErrorCode::StoreError,
                                    format!("group lookup: {e}"),
                                )
                            })?
                        {
                            out.push((gid, meta.group_name));
                        }
                    }
                    Ok(out)
                })
            })
            .await;
            let resolved_groups = match names_res {
                Ok(Ok(v)) => v,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("group lookup failed: {err}"),
                    );
                }
            };
            let mut cfg = state.nntp.config();
            for (_, gname) in &resolved_groups {
                if assign {
                    cfg.agent.assign_group(&cat_name, gname);
                } else {
                    cfg.agent.unassign_group(gname);
                }
            }
            let cfg_file = state.config_file.clone();
            let cfg_w = cfg.clone();
            if let Err(err) = tokio::task::spawn_blocking(move || {
                write_config_atomic(&cfg_file, &cfg_w)
            })
            .await
            .unwrap_or_else(|e| {
                Err(nnus_sync::SyncError::Task(e.to_string()))
            }) {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    format!("failed saving config.toml: {err}"),
                );
            }
            state.nntp.replace_config(cfg.clone());
            state.notify_config_reload();
            let state_p = Arc::clone(state);
            let cfg_p = cfg.clone();
            let updated_gids: Vec<GroupId> =
                resolved_groups.iter().map(|(g, _)| *g).collect();
            let _ = tokio::task::spawn_blocking(move || {
                sync_group_agent_params(
                    &state_p,
                    &cfg_p,
                    &updated_gids,
                );
            })
            .await;
            let mut res = build_policy_result(state, &cfg);
            res.updated_groups = resolved_groups.len();
            response_frame(id, &res, Vec::new())
        }
        AgentPolicyOpWire::SyncFlags => {
            if !state.is_plugged() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::SyncError,
                    "cannot synchronize flags while unplugged"
                        .to_owned(),
                );
            }
            let cfg = state.nntp.config();
            let mut res = build_policy_result(state, &cfg);
            res.synced_flags = 0;
            response_frame(id, &res, Vec::new())
        }
    }
}

#[derive(Debug, Clone)]
struct PlannedGroupFetch {
    server_id: i64,
    server_name: String,
    server_config: String,
    group_id: GroupId,
    group_name: String,
    aids: Vec<Aid>,
    clear_process_view: Option<u64>,
}

fn select_policy_aids(
    cat: &AgentCategoryConfig,
    cands: &[nnus_store::AgentFetchCandidate],
) -> Vec<Aid> {
    let mut out = Vec::new();
    let mut policy_taken = 0u32;
    let mut seen = HashSet::new();

    // Always include explicitly `@` downloadable articles first.
    for c in cands {
        if c.is_downloadable && seen.insert(c.aid.get()) {
            out.push(c.aid);
        }
    }

    if cat.fetch_mode == AgentFetchMode::None {
        return out;
    }

    for c in cands {
        if cat.fetch_mode == AgentFetchMode::Recent
            && policy_taken >= cat.recent_count
        {
            break;
        }
        if cat.unread_only && !c.is_unread {
            continue;
        }
        if cat.max_bytes > 0 && c.bytes > cat.max_bytes {
            continue;
        }
        if cat.max_lines > 0 && c.lines > cat.max_lines {
            continue;
        }
        policy_taken += 1;
        if seen.insert(c.aid.get()) {
            out.push(c.aid);
        }
    }
    out
}

async fn execute_agent_fetch_plan(
    state: Arc<ServerState>,
    plan: Vec<PlannedGroupFetch>,
) -> Result<usize, String> {
    let mut total_fetched = 0usize;
    let mut touched_groups = Vec::new();

    for item in plan {
        if item.aids.is_empty() {
            continue;
        }
        let resolved = state
            .nntp
            .resolve_nntp_server(
                &item.server_name,
                Some(&item.server_config),
            )
            .map_err(|e| e.to_string())?;
        let pool = state.nntp.pool_for(&resolved);
        let db = state.meta_db_file.clone();
        let default_cache = state.cache_pack_dir.clone();
        let readers = Arc::clone(&state.readers);
        let eff_cache = tokio::task::spawn_blocking(move || {
            with_reader_sync(&readers, &db, |r| {
                Ok(r.cache_pack_dir_hint()
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| default_cache.clone()))
            })
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_else(|| state.cache_pack_dir.clone());

        let fetch_cfg = FetchConfig {
            endpoint: resolved.endpoint(),
            group: item.group_name.clone(),
            selector: FetchSelector::Aids(item.aids.clone()),
            cache_dir: eff_cache,
            dict_path: None,
            max_conns: resolved.max_conns,
            batch_size: 400,
            connect: Some(resolved.connect),
            auth: resolved.auth,
            pool: Some(pool),
        };

        let writer = state.shared_writer().await?;
        let rep = fetch_nntp_bodies(
            &writer,
            &state.reader_pool,
            &fetch_cfg,
        )
        .await
        .map_err(|e| {
            format!("agent fetch {}: {e}", item.group_name)
        })?;

        total_fetched += rep.fetched;
        touched_groups.push(item.group_id);

        // Clear Downloadable (`@`) mark on successfully fetched rows
        // and update live Summary views.
        let fetched_aids_u32: Vec<u32> = item
            .aids
            .iter()
            .filter_map(|a| u32::try_from(a.get()).ok())
            .collect();
        let db_c = state.meta_db_file.clone();
        let writer_c = Arc::clone(&state.writer);
        let readers_c = Arc::clone(&state.readers);
        let gid = item.group_id;
        let check_aids = item.aids.clone();
        let actually_fetched: Vec<u32> =
            tokio::task::spawn_blocking(move || {
                let fetched_set: Vec<Aid> =
                    with_reader_sync(&readers_c, &db_c, |r| {
                        let locs = r
                            .article_locs(&check_aids)
                            .unwrap_or_default();
                        Ok(locs
                            .into_iter()
                            .filter(|l| l.loc.is_some())
                            .map(|l| l.aid)
                            .collect())
                    })
                    .unwrap_or_default();
                let mut artnums = Vec::new();
                if !fetched_set.is_empty() {
                    let _ =
                        with_reader_sync(&readers_c, &db_c, |r| {
                            let cands = r
                                .group_expiry_candidates(gid)
                                .unwrap_or_default();
                            let fset: HashSet<i64> = fetched_set
                                .iter()
                                .map(|a| a.get())
                                .collect();
                            for c in cands {
                                if fset.contains(&c.aid.get()) {
                                    artnums.push(c.artnum);
                                }
                            }
                            Ok(())
                        });
                }
                if !artnums.is_empty() {
                    let _ = with_writer_sync(&writer_c, &db_c, |w| {
                        let _ = w.apply_marks(
                            gid,
                            artnums,
                            MarkOp::Undownloadable,
                        )?;
                        Ok(())
                    });
                }
                fetched_set
                    .into_iter()
                    .filter_map(|a| u32::try_from(a.get()).ok())
                    .collect()
            })
            .await
            .unwrap_or(fetched_aids_u32);

        if !actually_fetched.is_empty() {
            state.views.mark_aids_fetched_and_clear_downloadable(
                &actually_fetched,
            );
            if let Some(vid) = item.clear_process_view {
                state.views.clear_process_marks_for_aids(
                    vid,
                    &actually_fetched,
                );
            }
        }

        state.events.emit_sync_progress(
            SyncProgressEvent {
                server: item.server_name,
                group: item.group_name,
                phase: "bodies".to_owned(),
                done: rep.fetched as u64,
                total: rep.planned as u64,
            },
            true,
        );
    }

    if !touched_groups.is_empty() {
        let gids: Vec<i64> =
            touched_groups.iter().map(|g| g.get()).collect();
        emit_counts_for_groups(&state, &gids, true).await;
    }
    Ok(total_fetched)
}

/// Handle `agent.fetch` (`J s`, `J u`, `J S`).
pub(crate) async fn handle_agent_fetch(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: AgentFetchParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid agent.fetch params: {err}"),
                );
            }
        };

    if !state.is_plugged() {
        return error_frame(
            Some(id),
            RpcErrorCode::SyncError,
            concat!(
                "nnus is unplugged; toggle plugged mode (J j) ",
                "before fetching"
            )
            .to_owned(),
        );
    }

    let cfg = state.nntp.config();
    let mut plan: Vec<PlannedGroupFetch> = Vec::new();
    let mut skipped_offline = 0usize;

    if let Some(vid) = params
        .view
        .or_else(|| params.targets.as_ref().and_then(|t| t.view))
    {
        let (gid, aids_u32, clear_proc) = if let Some(ref targets) =
            params.targets
        {
            match state.views.resolve_targets_for_view(
                vid, session, targets, false,
            ) {
                Ok((g, a)) => (g, a, Some(vid)),
                Err((code, msg)) => {
                    return error_frame(Some(id), code, msg);
                }
            }
        } else if params.downloadable_only || params.all {
            match state.views.view_unfetched_aids(
                vid,
                session,
                params.downloadable_only && !params.all,
            ) {
                Ok((g, a)) => (g, a, None),
                Err((code, msg)) => {
                    return error_frame(Some(id), code, msg);
                }
            }
        } else {
            let Some((g, _)) =
                state.views.view_group_and_ephemeral(vid, session)
            else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StaleView,
                    format!("view {vid} is closed or invalid"),
                );
            };
            (g.get(), Vec::new(), None)
        };

        let db = state.meta_db_file.clone();
        let readers = Arc::clone(&state.readers);
        let use_policy = params.targets.is_none()
            && !params.downloadable_only
            && !params.all;
        let agent_cfg = cfg.agent.clone();
        let resolved = tokio::task::spawn_blocking(move || {
            with_reader_sync(&readers, &db, |r| {
                let Some(meta) =
                    r.group_view_meta(GroupId::new(gid)).map_err(
                        |e| (RpcErrorCode::StoreError, e.to_string()),
                    )?
                else {
                    return Err((
                        RpcErrorCode::NotFound,
                        format!("group {gid} not found"),
                    ));
                };
                let Some(srv) =
                    r.server_by_id(meta.server_id).map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?
                else {
                    return Err((
                        RpcErrorCode::NotFound,
                        "server not found".to_owned(),
                    ));
                };
                let aids = if use_policy {
                    let (_, cat) = agent_cfg
                        .effective_category_for_group(
                            &meta.group_name,
                        );
                    let cands = r
                        .group_agent_fetch_candidates(GroupId::new(
                            gid,
                        ))
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?;
                    select_policy_aids(&cat, &cands)
                } else {
                    aids_u32
                        .into_iter()
                        .map(|a| Aid::new(i64::from(a)))
                        .collect()
                };
                Ok((meta, srv, aids))
            })
        })
        .await;

        match resolved {
            Ok(Ok((meta, srv, aids))) => {
                if srv.kind != "nntp" {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::Unsupported,
                        format!("server '{}' is not NNTP", srv.name),
                    );
                }
                if state.is_server_network_blocked(srv.id, srv.state)
                {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::SyncError,
                        format!(
                            "server '{}' is offline or denied",
                            srv.name
                        ),
                    );
                }
                if !aids.is_empty() {
                    plan.push(PlannedGroupFetch {
                        server_id: srv.id,
                        server_name: srv.name,
                        server_config: srv.config,
                        group_id: meta.group_id,
                        group_name: meta.group_name,
                        aids,
                        clear_process_view: clear_proc,
                    });
                }
            }
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("agent.fetch plan failed: {err}"),
                );
            }
        }
    } else {
        let db = state.meta_db_file.clone();
        let readers = Arc::clone(&state.readers);
        let explicit_gids = params.groups.clone();
        let session_mode = params.session;
        let agent_cfg = cfg.agent.clone();
        let state_check = Arc::clone(state);

        let planned = tokio::task::spawn_blocking(move || {
            with_reader_sync(&readers, &db, |r| {
                let servers: HashMap<i64, nnus_store::ServerRow> = r
                    .server_list()
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?
                    .into_iter()
                    .map(|s| (s.id, s))
                    .collect();

                let groups = if !explicit_gids.is_empty() {
                    let gset: HashSet<i64> =
                        explicit_gids.into_iter().collect();
                    r.group_list(LEVEL_KILLED, false)
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?
                        .into_iter()
                        .filter(|g| gset.contains(&g.id))
                        .collect::<Vec<_>>()
                } else if session_mode {
                    r.group_list(LEVEL_SUBSCRIBED_MAX, false)
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?
                } else {
                    Vec::new()
                };

                let mut items = Vec::new();
                let mut offline_cnt = 0usize;
                for g in groups {
                    let Some(srv) = servers.get(&g.server_id) else {
                        continue;
                    };
                    if srv.kind != "nntp" {
                        continue;
                    }
                    if session_mode
                        && !agent_cfg.covered_servers.is_empty()
                        && !agent_cfg.is_server_covered(&srv.name)
                    {
                        continue;
                    }
                    if state_check
                        .is_server_network_blocked(srv.id, srv.state)
                    {
                        offline_cnt += 1;
                        continue;
                    }
                    let (_, cat) = agent_cfg
                        .effective_category_for_group(&g.name);
                    let cands = r
                        .group_agent_fetch_candidates(GroupId::new(
                            g.id,
                        ))
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?;
                    let aids = select_policy_aids(&cat, &cands);
                    if !aids.is_empty() {
                        items.push(PlannedGroupFetch {
                            server_id: srv.id,
                            server_name: srv.name.clone(),
                            server_config: srv.config.clone(),
                            group_id: GroupId::new(g.id),
                            group_name: g.name,
                            aids,
                            clear_process_view: None,
                        });
                    }
                }
                Ok((items, offline_cnt))
            })
        })
        .await;

        match planned {
            Ok(Ok((items, off))) => {
                plan = items;
                skipped_offline = off;
            }
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("agent.fetch plan task failed: {err}"),
                );
            }
        }
    }

    let planned_count: usize =
        plan.iter().map(|p| p.aids.len()).sum();

    if plan.is_empty() {
        return response_frame(
            id,
            &AgentFetchResult {
                job: None,
                jobs: Vec::new(),
                planned: 0,
                fetched: 0,
                skipped_offline,
            },
            Vec::new(),
        );
    }

    if params.sync {
        match execute_agent_fetch_plan(Arc::clone(state), plan).await
        {
            Ok(fetched) => {
                return response_frame(
                    id,
                    &AgentFetchResult {
                        job: None,
                        jobs: Vec::new(),
                        planned: planned_count,
                        fetched,
                        skipped_offline,
                    },
                    Vec::new(),
                );
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::SyncError,
                    err,
                );
            }
        }
    }

    // Group plans per server so independent servers fetch in parallel
    // under per-server singleflight `ServerJobKind::AgentFetch`.
    let mut by_server: BTreeMap<i64, Vec<PlannedGroupFetch>> =
        BTreeMap::new();
    for item in plan {
        by_server.entry(item.server_id).or_default().push(item);
    }
    let mut jobs = Vec::with_capacity(by_server.len());
    for (sid, srv_plan) in by_server {
        let st = Arc::clone(state);
        let ev = Arc::clone(&state.events);
        let jid = state.jobs.submit_singleflight(
            sid,
            ServerJobKind::AgentFetch,
            None,
            ev,
            move |_job| async move {
                let lock = st.jobs.server_sync_lock(sid);
                let _guard = lock.lock().await;
                let fetched =
                    execute_agent_fetch_plan(st, srv_plan).await?;
                Ok(Some(fetched as u64))
            },
        );
        jobs.push(jid);
    }

    response_frame(
        id,
        &AgentFetchResult {
            job: jobs.first().copied(),
            jobs,
            planned: planned_count,
            fetched: 0,
            skipped_offline,
        },
        Vec::new(),
    )
}

/// Handle `expire.run` (`B e`, `B C-M-e`, `C-c C-x`, `C-c C-M-x`).
pub(crate) async fn handle_expire_run(
    id: u64,
    params_val: Value,
    state: &Arc<ServerState>,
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

    let run_once = {
        let st = Arc::clone(state);
        move || -> Result<
            nnus_sync::ExpireReport,
            (RpcErrorCode, String),
        > {
            let db = st.meta_db_file.clone();
            let agent = st.nntp.config().agent;
            let default_cache = st.cache_pack_dir.clone();
            with_writer_sync(&st.writer, &db, |w| {
                with_reader_sync(&st.readers, &db, |r| {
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
                                &st.shutdown_flag,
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
                .map_err(|(_, msg)| {
                    nnus_store::StoreError::InvalidInput(msg)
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
            let count = rep.bodies_expired + rep.headers_forgotten;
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

fn warn_if_needed(jid: u64) -> bool {
    if jid == 0 {
        warn!("unexpected zero expire job id");
        return true;
    }
    false
}
