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

//! `article.persist` RPC handler migrating articles between pools.

use std::sync::Arc;

use nnus_core::Aid;
use nnus_proto::{
    ArticlePersistParams, ArticlePersistResult, RawFrame,
    RpcErrorCode, TargetsWire,
};
use nnus_sync::{
    download_nntp_article_configured, migrate_articles_pool,
    store_downloaded_persistent_articles,
};
use serde_json::Value;

use crate::errors::{error_frame, map_sync_err_code, response_frame};
use crate::jobs::ServerJobKind;
use crate::state::DaemonState;

/// Handle `article.persist` (`*`) and `article.unpersist` (`M-*`).
pub(crate) async fn handle_article_persist(
    id: u64,
    params_val: Value,
    state: &Arc<DaemonState>,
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
    let store = state.store.clone();
    let pers_dir = state.persistent_dir.clone();
    let cache_dir = state.cache_pack_dir.clone();
    let aids_for_local = resolved_aids.clone();

    let local_res = tokio::task::spawn_blocking(move || {
        store.with_writer_and_reader(|w, r| {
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
                    let store = st_bg.store.clone();
                    let aid = row.aid;
                    let srv_info =
                        tokio::task::spawn_blocking(move || {
                            store.with_reader(|r| {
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
                        .nntp()
                        .resolve_nntp_server(&sname, Some(&sconfig))
                    else {
                        continue;
                    };
                    let pool = st_bg.nntp().pool_for(&resolved_srv);
                    if let Ok(
                        nnus_sync::ArticleDownload::Downloaded {
                            raw,
                            ..
                        },
                    ) = download_nntp_article_configured(
                        st_bg.store.reader_pool(),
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
                let store_s = st_bg.store.clone();
                let pers_dir_s = st_bg.persistent_dir.clone();
                let (cnt, _) =
                    tokio::task::spawn_blocking(move || {
                        store_s.with_writer_and_reader(|w, r| {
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
            let store = state.store.clone();
            let aid = row.aid;
            let srv_info = tokio::task::spawn_blocking(move || {
                store.with_reader(|r| {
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
                .nntp()
                .resolve_nntp_server(&sname, Some(&sconfig))
            {
                Ok(s) => s,
                Err(_) => {
                    mig.skipped += 1;
                    continue;
                }
            };

            let pool = state.nntp().pool_for(&resolved_srv);
            match download_nntp_article_configured(
                state.store.reader_pool(),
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
            let store_s = state.store.clone();
            let pers_dir_s = state.persistent_dir.clone();
            let stored = tokio::task::spawn_blocking(move || {
                store_s.with_writer_and_reader(|w, r| {
                    store_downloaded_persistent_articles(
                        w,
                        r,
                        &downloaded,
                        &pers_dir_s,
                    )
                    .map_err(|e| {
                        (
                            map_sync_err_code(&e),
                            format!("store persistent failed: {e}"),
                        )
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
