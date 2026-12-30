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

//! `feed.add` RPC handler and singleflight syndication poll workers.

use std::collections::HashMap;
use std::sync::Arc;

use nnus_core::{GroupId, now_unix_secs};
use nnus_proto::{
    FeedAddParams, FeedAddResult, RawFrame, RpcErrorCode,
    SyncProgressEvent,
};
use nnus_store::{
    GroupSyncTarget, GroupViewMeta, validate_group_level,
};
use nnus_sync::{
    AddFeedOptions, DEFAULT_FEED_POLL_CONCURRENCY, is_local_feed_url,
    parse_feed_group_params, parse_topic_path, poll_feed_group,
    poll_feeds_concurrent, register_feed_group,
};
use tracing::warn;

use crate::errors::{
    error_frame, map_store_err, map_sync_err_code, response_frame,
};
use crate::jobs::ServerJobKind;
use crate::state::DaemonState;

/// Handle `feed.add`: validate and register a syndication feed group
/// and optionally run initial HTML auto-discovery and polling (as a
/// non-blocking singleflight `{job}` by default, or synchronously
/// when `sync: true`).
pub(crate) async fn handle_feed_add(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: FeedAddParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid feed.add params: {err}"),
                );
            }
        };

    if let Some(lv) = params.level
        && validate_group_level(lv).is_err()
    {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "level must be within 1..=9".to_owned(),
        );
    }

    let opts = AddFeedOptions {
        url: params.url.trim().to_owned(),
        name: params.name.clone(),
        html_url: None,
        interval_secs: params.interval_secs,
        level: params.level,
        topic_path: parse_topic_path(params.topic.as_deref()),
        refresh_unread_on_update: params.refresh_unread_on_update,
    };

    let store = state.store.clone();
    let reg_res = tokio::task::spawn_blocking(move || {
        store.with_writer_and_reader(|w, r| {
            let reg =
                register_feed_group(w, r, &opts).map_err(|e| {
                    (map_sync_err_code(&e), e.to_string())
                })?;
            let meta = r
                .group_view_meta(reg.group_id)
                .map_err(map_store_err)?;
            Ok((reg, meta))
        })
    })
    .await;

    let (reg, meta_opt) = match reg_res {
        Ok(Ok(pair)) => pair,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("feed.add registration failed: {err}"),
            );
        }
    };

    let gid = reg.group_id;
    let sid = meta_opt.as_ref().map_or(0, |m| m.server_id.get());
    let db_state = meta_opt.as_ref().map_or(0, |m| m.server_state);
    let is_local = is_local_feed_url(&reg.params.url);

    state.emit_counts_for_groups(&[gid.get()], true).await;
    state.notify_config_reload();

    if params.no_fetch {
        return response_frame(
            id,
            &FeedAddResult {
                group_id: gid.get(),
                name: reg.name,
                url: reg.params.url,
                job: None,
                added: 0,
                unread: 0,
            },
            Vec::new(),
        );
    }

    if state.is_feed_group_blocked(sid, db_state, is_local) {
        return error_frame(
            Some(id),
            RpcErrorCode::SyncError,
            "feeds server is offline or nnus is unplugged".to_owned(),
        );
    }

    if params.sync {
        let writer = match state.shared_writer().await {
            Ok(w) => w,
            Err(msg) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StoreError,
                    msg,
                );
            }
        };
        let poll_res = poll_feed_group(
            &writer,
            state.store.reader_pool(),
            &state.feed_client,
            &state.cache_pack_dir,
            gid,
            true,
        )
        .await;
        match poll_res {
            Ok(rep) => {
                state.set_server_runtime_state(sid, "opened", None);
                state
                    .emit_counts_for_groups(&[gid.get()], true)
                    .await;
                crate::views::notify_group_updated(state, gid).await;
                state.notify_index_dirty();
                state.notify_config_reload();
                return response_frame(
                    id,
                    &FeedAddResult {
                        group_id: rep.group_id,
                        name: rep.name,
                        url: rep.url,
                        job: None,
                        added: rep.added,
                        unread: rep.unread,
                    },
                    Vec::new(),
                );
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    map_sync_err_code(&err),
                    err.to_string(),
                );
            }
        }
    }

    let job = submit_feed_group_poll_job(
        state,
        sid,
        gid,
        reg.name.clone(),
        true,
    );
    response_frame(
        id,
        &FeedAddResult {
            group_id: gid.get(),
            name: reg.name,
            url: reg.params.url,
            job: Some(job),
            added: 0,
            unread: 0,
        },
        Vec::new(),
    )
}

/// Submit a singleflight background poll job for one feed group
/// (used by `feed.add`, `view.open`, and `/ N`).
pub(crate) fn submit_single_feed_sync(
    state: &Arc<DaemonState>,
    target: &GroupViewMeta,
) -> Option<u64> {
    let is_local =
        parse_feed_group_params(target.group_params.as_deref())
            .is_some_and(|p| is_local_feed_url(&p.url));
    if state.is_feed_group_blocked(
        target.server_id.get(),
        target.server_state,
        is_local,
    ) {
        return None;
    }
    Some(submit_feed_group_poll_job(
        state,
        target.server_id.get(),
        target.group_id,
        target.group_name.clone(),
        true,
    ))
}

fn submit_feed_group_poll_job(
    state: &Arc<DaemonState>,
    sid: i64,
    gid: GroupId,
    gname: String,
    force: bool,
) -> u64 {
    let st = Arc::clone(state);
    let events = Arc::clone(&state.events);
    state.jobs.submit_singleflight(
        sid,
        ServerJobKind::FeedPoll,
        Some(format!("gid:{}", gid.get())),
        events,
        move |job_id| async move {
            let writer = st.shared_writer().await?;
            match poll_feed_group(
                &writer,
                st.store.reader_pool(),
                &st.feed_client,
                &st.cache_pack_dir,
                gid,
                force,
            )
            .await
            {
                Ok(rep) => {
                    st.set_server_runtime_state(sid, "opened", None);
                    st.record_group_sync(gid);
                    st.events.emit_sync_progress(
                        SyncProgressEvent {
                            server: "feeds".to_owned(),
                            group: rep.name.clone(),
                            phase: "feed".to_owned(),
                            done: 1,
                            total: 1,
                        },
                        true,
                    );
                    st.emit_counts_for_groups(&[gid.get()], true)
                        .await;
                    crate::views::notify_group_updated(&st, gid)
                        .await;
                    st.notify_index_dirty();
                    st.notify_config_reload();
                    Ok(Some((rep.added + rep.updated) as u64))
                }
                Err(err) => {
                    warn!(
                        job = job_id,
                        group = %gname,
                        error = %err,
                        "feed poll failed"
                    );
                    Err(err.to_string())
                }
            }
        },
    )
}

/// Poll a batch of `kind = 'feed'` sync targets concurrently inside
/// `sync.now`, honoring `unplugged` for remote `http(s)://` feeds
/// while still polling user-explicit `file://` feeds offline.
pub(crate) async fn poll_feed_server_targets(
    job: u64,
    sid_i64: i64,
    targets: Vec<GroupSyncTarget>,
    state: &Arc<DaemonState>,
) -> (u64, Option<String>) {
    let store = state.store.clone();
    let feed_rows = tokio::task::spawn_blocking(move || {
        store
            .with_reader(|r| {
                r.list_feed_groups().map_err(map_store_err)
            })
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();

    let params_by_gid: HashMap<i64, bool> = feed_rows
        .into_iter()
        .map(|row| {
            let local = parse_feed_group_params(Some(&row.params))
                .is_some_and(|p| is_local_feed_url(&p.url));
            (row.group_id.get(), local)
        })
        .collect();

    let plugged = state.is_plugged();
    let mut poll_ids = Vec::with_capacity(targets.len());
    let mut names_by_gid = HashMap::new();
    for t in &targets {
        let is_local = params_by_gid
            .get(&t.group_id.get())
            .copied()
            .unwrap_or(false);
        if !plugged && !is_local {
            continue;
        }
        poll_ids.push(t.group_id);
        names_by_gid.insert(t.group_id.get(), t.group_name.clone());
    }
    if poll_ids.is_empty() {
        return (0, None);
    }

    let writer = match state.shared_writer().await {
        Ok(w) => w,
        Err(msg) => return (0, Some(msg)),
    };
    let outcomes = poll_feeds_concurrent(
        &writer,
        state.store.reader_pool(),
        &state.feed_client,
        &state.cache_pack_dir,
        &poll_ids,
        true,
        DEFAULT_FEED_POLL_CONCURRENCY,
    )
    .await;

    let total = outcomes.len() as u64;
    let mut done = 0u64;
    let mut last_err: Option<String> = None;
    let mut changed_gids = Vec::new();

    for res in outcomes {
        match res {
            Ok(rep) => {
                done += 1;
                state.set_server_runtime_state(
                    sid_i64, "opened", None,
                );
                state.record_group_sync(GroupId::new(rep.group_id));
                state.events.emit_sync_progress(
                    SyncProgressEvent {
                        server: "feeds".to_owned(),
                        group: rep.name,
                        phase: "feed".to_owned(),
                        done,
                        total,
                    },
                    done == total,
                );
                changed_gids.push(rep.group_id);
                if rep.added > 0 || rep.updated > 0 {
                    crate::views::notify_group_updated(
                        state,
                        GroupId::new(rep.group_id),
                    )
                    .await;
                }
            }
            Err((gid, err)) => {
                let gname = names_by_gid
                    .get(&gid.get())
                    .cloned()
                    .unwrap_or_else(|| format!("gid:{}", gid.get()));
                warn!(
                    job,
                    group = %gname,
                    error = %err,
                    "sync.now feed group failed"
                );
                last_err = Some(err.to_string());
            }
        }
    }

    if !changed_gids.is_empty() {
        state.emit_counts_for_groups(&changed_gids, true).await;
        state.notify_index_dirty();
        state.notify_config_reload();
    }
    (done, last_err)
}

/// Inspect subscribed feed groups and return the earliest scheduled
/// `next_fetch` Unix timestamp (or `None` when no subscribed feeds
/// exist).
pub(crate) async fn next_feed_poll_unix_secs(
    state: &Arc<DaemonState>,
) -> Option<i64> {
    if !state.db_path().exists() {
        return None;
    }
    let store = state.store.clone();
    let plugged = state.is_plugged();
    tokio::task::spawn_blocking(move || {
        store
            .with_reader(|r| {
                let rows =
                    r.list_feed_groups().map_err(map_store_err)?;
                let mut earliest: Option<i64> = None;
                for row in rows {
                    if row.level > nnus_store::LEVEL_SUBSCRIBED_MAX {
                        continue;
                    }
                    let is_local =
                        parse_feed_group_params(Some(&row.params))
                            .is_some_and(|p| {
                                is_local_feed_url(&p.url)
                            });
                    if !plugged && !is_local {
                        continue;
                    }
                    let due = row
                        .state
                        .as_ref()
                        .and_then(|s| s.next_fetch)
                        .unwrap_or_else(now_unix_secs);
                    earliest = Some(
                        earliest.map_or(due, |cur| cur.min(due)),
                    );
                }
                Ok(earliest)
            })
            .ok()
            .flatten()
    })
    .await
    .ok()
    .flatten()
}

/// Submit a singleflight background poll for all due subscribed feed
/// groups (`feed_state.next_fetch <= now`).
pub(crate) async fn poll_due_feeds(state: &Arc<DaemonState>) {
    let now = now_unix_secs();
    let store = state.store.clone();
    let plugged = state.is_plugged();
    let due = tokio::task::spawn_blocking(move || {
        store
            .with_reader(|r| {
                r.due_feed_groups(now).map_err(map_store_err)
            })
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();

    let mut targets = Vec::new();
    let mut sid_opt: Option<i64> = None;
    for row in due {
        let is_local = parse_feed_group_params(Some(&row.params))
            .is_some_and(|p| is_local_feed_url(&p.url));
        if !plugged && !is_local {
            continue;
        }
        if state.is_feed_group_blocked(
            row.server_id.get(),
            0,
            is_local,
        ) {
            continue;
        }
        sid_opt = Some(row.server_id.get());
        targets.push(row.group_id);
    }
    if targets.is_empty() {
        return;
    }
    let sid = sid_opt.unwrap_or(0);
    let st = Arc::clone(state);
    let events = Arc::clone(&state.events);
    let _ = state.jobs.submit_singleflight(
        sid,
        ServerJobKind::FeedPoll,
        None,
        events,
        move |_job_id| async move {
            let writer = st.shared_writer().await?;
            let outcomes = poll_feeds_concurrent(
                &writer,
                st.store.reader_pool(),
                &st.feed_client,
                &st.cache_pack_dir,
                &targets,
                false,
                DEFAULT_FEED_POLL_CONCURRENCY,
            )
            .await;
            let mut changed_gids = Vec::new();
            let mut total_added = 0u64;
            for rep in outcomes.into_iter().flatten() {
                changed_gids.push(rep.group_id);
                total_added += (rep.added + rep.updated) as u64;
                if rep.added > 0 || rep.updated > 0 {
                    crate::views::notify_group_updated(
                        &st,
                        GroupId::new(rep.group_id),
                    )
                    .await;
                }
            }
            if !changed_gids.is_empty() {
                st.emit_counts_for_groups(&changed_gids, true).await;
                st.notify_index_dirty();
            }
            Ok(Some(total_added))
        },
    );
}
