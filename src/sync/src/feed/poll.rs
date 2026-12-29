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

//! Concurrent conditional-GET syndication polling, HTML
//! auto-discovery, shared `.nnpk` batch flushing, and backoff state.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use nnus_core::{Aid, GroupId, MAX_FEED_BACKOFF_SECS, now_unix_secs};
use nnus_feed::{
    FeedError, FeedHttpClient, FetchHeaders, FetchOrigin,
    FetchOutcome, FetchedDocument, default_group_slug,
    discover_feed_links, looks_like_html, parse_feed,
    synthesize_rfc5322,
};
use nnus_store::{
    FeedGroupRow, FeedItemRow, FeedNewEntry, FeedPollCommit,
    FeedStateRow, FeedStateUpdate, FeedUpdatedEntry, StoreReaderPool,
    StoreWriter, normalize_mid,
};
use serde::Serialize;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use url::Url;
use xxhash_rust::xxh3::xxh3_128;

use super::{
    FeedGroupParams, effective_feed_interval_secs,
    encode_feed_group_params, parse_feed_group_params,
};
use crate::SyncError;
use crate::nntp::{CachePackRoller, classify_extra};

/// Default upper bound on concurrent outbound feed fetches.
pub const DEFAULT_FEED_POLL_CONCURRENCY: usize = 16;

/// Summary of one feed group poll.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FeedPollReport {
    /// Polled feed group identifier.
    pub group_id: i64,
    /// Group name after optional auto-discovered title adoption.
    pub name: String,
    /// Effective feed URL after redirects or HTML discovery.
    pub url: String,
    /// True when the poll was skipped because `next_fetch > now`.
    pub not_due: bool,
    /// True when the server returned `304 Not Modified` (or a local
    /// file digest matched the previous poll).
    pub not_modified: bool,
    /// Number of newly synthesized entries stored in `.nnpk`.
    pub added: usize,
    /// Number of existing entries that appended `article_rev` rows.
    pub updated: usize,
    /// Resulting unread count for the group.
    pub unread: i64,
    /// Resulting total active-epoch articles in the group.
    pub total: i64,
    /// HTTP status code (`200`, `304`), if applicable.
    pub http_status: Option<i64>,
}

struct PreparedNew {
    guid: String,
    guid_h: i64,
    content_h: [u8; 8],
    updated: i64,
    mid: String,
    mid_h: i64,
    subject: String,
    author: String,
    date: i64,
    bytes: i64,
    lines: i64,
    mime_class: Option<i64>,
    extra: Option<String>,
    raw: Vec<u8>,
}

struct PreparedUpdated {
    guid: String,
    guid_h: i64,
    aid: Aid,
    content_h: [u8; 8],
    updated: i64,
    subject: String,
    author: String,
    date: i64,
    bytes: i64,
    lines: i64,
    mime_class: Option<i64>,
    extra: Option<String>,
    raw: Vec<u8>,
}

enum PreparedOutcome {
    NotDue {
        group_id: GroupId,
        name: String,
        url: String,
        unread: i64,
    },
    NotModified {
        group_id: GroupId,
        name: String,
        url: String,
        unread: i64,
        state: FeedStateUpdate,
    },
    Fetched {
        group_id: GroupId,
        name: String,
        url: String,
        fetched_at: i64,
        refresh_unread_on_update: bool,
        new_name: Option<String>,
        new_params_json: Option<String>,
        description: Option<String>,
        new_entries: Vec<PreparedNew>,
        updated_entries: Vec<PreparedUpdated>,
        state: FeedStateUpdate,
    },
    Failed {
        group_id: GroupId,
        state: FeedStateUpdate,
        error: SyncError,
    },
}

/// Poll one syndication feed group (`force = true` bypasses
/// `next_fetch` scheduling while still using conditional `ETag` /
/// `Last-Modified` validators).
///
/// # Cancellation
///
/// Cancel-safe during HTTP/file fetch; once the blocking SQLite/pack
/// commit phase begins, the active transaction runs to completion.
///
/// # Errors
///
/// Returns [`SyncError`] if the group is missing or fetching/parsing
/// fails (after persisting exponential backoff in `feed_state`).
pub async fn poll_feed_group(
    writer: &StoreWriter,
    reader_pool: &StoreReaderPool,
    client: &FeedHttpClient,
    cache_dir: &Path,
    group_id: GroupId,
    force: bool,
) -> Result<FeedPollReport, SyncError> {
    let mut results = poll_feeds_concurrent(
        writer,
        reader_pool,
        client,
        cache_dir,
        &[group_id],
        force,
        1,
    )
    .await;
    match results.pop() {
        Some(Ok(rep)) => Ok(rep),
        Some(Err((_, err))) => Err(err),
        None => Err(SyncError::InvalidArg(format!(
            "feed group {} not found",
            group_id.get()
        ))),
    }
}

/// Poll multiple feed groups using bounded async concurrency for
/// network/file I/O and a single shared [`CachePackRoller`] flush
/// for all newly added or updated entries.
///
/// # Cancellation
///
/// Dropping the future aborts all in-flight HTTP fetch tasks in the
/// internal `JoinSet`; once the blocking pack/SQLite commit phase is
/// entered, that atomic batch finishes cleanly.
pub async fn poll_feeds_concurrent(
    writer: &StoreWriter,
    reader_pool: &StoreReaderPool,
    client: &FeedHttpClient,
    cache_dir: &Path,
    group_ids: &[GroupId],
    force: bool,
    max_concurrency: usize,
) -> Vec<Result<FeedPollReport, (GroupId, SyncError)>> {
    if group_ids.is_empty() {
        return Vec::new();
    }
    let sem = Arc::new(Semaphore::new(max_concurrency.max(1)));
    let mut set = JoinSet::new();
    for (idx, &gid) in group_ids.iter().enumerate() {
        let permit_sem = Arc::clone(&sem);
        let pool = reader_pool.clone();
        let cli = client.clone();
        set.spawn(async move {
            let _permit = permit_sem.acquire_owned().await;
            let prep =
                prepare_single_poll(&pool, &cli, gid, force).await;
            (idx, gid, prep)
        });
    }

    let mut prepared: Vec<(
        usize,
        GroupId,
        Result<PreparedOutcome, SyncError>,
    )> = Vec::with_capacity(group_ids.len());
    while let Some(res) = set.join_next().await {
        if let Ok(item) = res {
            prepared.push(item);
        }
    }
    prepared.sort_by_key(|(idx, _, _)| *idx);

    let w = writer.clone();
    let cdir = cache_dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        commit_prepared_batch(&w, &cdir, prepared)
    })
    .await
    .unwrap_or_else(|err| {
        vec![Err((
            group_ids[0],
            SyncError::Task(format!(
                "feed commit join failed: {err}"
            )),
        ))]
    })
}

async fn prepare_single_poll(
    reader_pool: &StoreReaderPool,
    client: &FeedHttpClient,
    group_id: GroupId,
    force: bool,
) -> Result<PreparedOutcome, SyncError> {
    let pool = reader_pool.clone();
    let (group_row, items) = tokio::task::spawn_blocking(move || {
        pool.with_reader(|r| {
            let groups = r.list_feed_groups()?;
            let found =
                groups.into_iter().find(|g| g.group_id == group_id);
            let items = if found.is_some() {
                r.feed_items_for_group(group_id)?
            } else {
                Vec::new()
            };
            Ok((found, items))
        })
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    let Some(group) = group_row else {
        return Err(SyncError::InvalidArg(format!(
            "feed group {} not found",
            group_id.get()
        )));
    };
    let Some(mut params) =
        parse_feed_group_params(Some(&group.params))
    else {
        return Err(SyncError::InvalidArg(format!(
            "feed group '{}' has invalid params",
            group.name
        )));
    };

    let now = now_unix_secs();
    if !force
        && let Some(ref st) = group.state
        && let Some(next_fetch) = st.next_fetch
        && next_fetch > now
    {
        return Ok(PreparedOutcome::NotDue {
            group_id,
            name: group.name,
            url: params.url,
            unread: group.unread,
        });
    }

    let cond = group.state.as_ref().map_or_else(
        FetchHeaders::default,
        |s| FetchHeaders {
            etag: s.etag.clone(),
            last_modified: s.last_modified.clone(),
        },
    );

    let outcome = match client
        .fetch(&params.url, FetchOrigin::UserExplicit, &cond)
        .await
    {
        Ok(o) => o,
        Err(err) => {
            let state = build_error_state(
                group_id,
                &params,
                group.state.as_ref(),
                now,
                &err,
            );
            return Ok(PreparedOutcome::Failed {
                group_id,
                state,
                error: SyncError::Feed(err),
            });
        }
    };

    match outcome {
        FetchOutcome::NotModified {
            final_url,
            etag,
            last_modified,
            cache_max_age_secs,
        } => {
            let next_fetch = compute_next_fetch(
                now,
                &params,
                cache_max_age_secs,
                None,
            );
            Ok(PreparedOutcome::NotModified {
                group_id,
                name: group.name,
                url: final_url,
                unread: group.unread,
                state: FeedStateUpdate {
                    group_id,
                    etag,
                    last_modified,
                    last_fetch: now,
                    next_fetch,
                    http_status: Some(304),
                    error: None,
                },
            })
        }
        FetchOutcome::Fetched(doc) => {
            process_fetched_doc(
                client,
                group,
                &mut params,
                items,
                doc,
                now,
            )
            .await
        }
    }
}

async fn process_fetched_doc(
    client: &FeedHttpClient,
    group: FeedGroupRow,
    params: &mut FeedGroupParams,
    items: Vec<FeedItemRow>,
    mut doc: FetchedDocument,
    now: i64,
) -> Result<PreparedOutcome, SyncError> {
    let mut params_changed = false;
    if let Some(ref perm) = doc.permanent_redirect_url
        && perm != &params.url
    {
        params.url = perm.clone();
        params_changed = true;
    }

    let parsed = match parse_feed(&doc.body, Some(&doc.final_url)) {
        Ok(p) => p,
        Err(first_err) => {
            // Try HTML <link rel="alternate"> auto-discovery.
            if !looks_like_html(
                doc.content_type.as_deref(),
                &doc.body,
            ) {
                let state = build_error_state(
                    group.group_id,
                    params,
                    group.state.as_ref(),
                    now,
                    &first_err,
                );
                return Ok(PreparedOutcome::Failed {
                    group_id: group.group_id,
                    state,
                    error: SyncError::Feed(first_err),
                });
            }
            let Ok(base) = Url::parse(&doc.final_url) else {
                let state = build_error_state(
                    group.group_id,
                    params,
                    group.state.as_ref(),
                    now,
                    &first_err,
                );
                return Ok(PreparedOutcome::Failed {
                    group_id: group.group_id,
                    state,
                    error: SyncError::Feed(first_err),
                });
            };
            let links = discover_feed_links(&doc.body, &base);
            let Some(best) = links.first() else {
                let err = FeedError::DiscoveryNotFound(
                    doc.final_url.clone(),
                );
                let state = build_error_state(
                    group.group_id,
                    params,
                    group.state.as_ref(),
                    now,
                    &err,
                );
                return Ok(PreparedOutcome::Failed {
                    group_id: group.group_id,
                    state,
                    error: SyncError::Feed(err),
                });
            };
            let discovered_url = best.url.clone();
            let fetched2 = match client
                .fetch(
                    &discovered_url,
                    FetchOrigin::AutoDiscovery,
                    &FetchHeaders::default(),
                )
                .await
            {
                Ok(FetchOutcome::Fetched(d2)) => d2,
                Ok(FetchOutcome::NotModified { .. }) => {
                    let err = FeedError::Http(
                        "unexpected 304 during discovery".to_owned(),
                    );
                    let state = build_error_state(
                        group.group_id,
                        params,
                        group.state.as_ref(),
                        now,
                        &err,
                    );
                    return Ok(PreparedOutcome::Failed {
                        group_id: group.group_id,
                        state,
                        error: SyncError::Feed(err),
                    });
                }
                Err(err) => {
                    let state = build_error_state(
                        group.group_id,
                        params,
                        group.state.as_ref(),
                        now,
                        &err,
                    );
                    return Ok(PreparedOutcome::Failed {
                        group_id: group.group_id,
                        state,
                        error: SyncError::Feed(err),
                    });
                }
            };
            params.html_url = Some(doc.final_url.clone());
            params.url = fetched2.final_url.clone();
            params_changed = true;
            doc = fetched2;
            match parse_feed(&doc.body, Some(&doc.final_url)) {
                Ok(p2) => p2,
                Err(err) => {
                    let state = build_error_state(
                        group.group_id,
                        params,
                        group.state.as_ref(),
                        now,
                        &err,
                    );
                    return Ok(PreparedOutcome::Failed {
                        group_id: group.group_id,
                        state,
                        error: SyncError::Feed(err),
                    });
                }
            }
        }
    };

    let feed_title =
        parsed.title.clone().unwrap_or_else(|| group.name.clone());
    let new_name = if !params.explicit_name
        && let Some(ref title) = parsed.title
    {
        let slug = default_group_slug(Some(title), &params.url);
        if slug != group.name { Some(slug) } else { None }
    } else {
        None
    };

    if params.html_url.is_none()
        && let Some(ref link) = parsed.link
    {
        params.html_url = Some(link.clone());
        params_changed = true;
    }

    let existing_map: HashMap<(i64, String), FeedItemRow> = items
        .into_iter()
        .map(|it| ((it.guid_h, it.guid.clone()), it))
        .collect();
    let mut seen_in_poll = HashSet::<(i64, String)>::new();
    let mut new_entries = Vec::new();
    let mut updated_entries = Vec::new();

    for entry in &parsed.entries {
        let key = (entry.guid_hash, entry.guid.clone());
        if !seen_in_poll.insert(key.clone()) {
            continue;
        }
        let content_h = entry.content_hash.to_le_bytes();
        if let Some(prev) = existing_map.get(&key) {
            let same = prev
                .content_h
                .as_deref()
                .is_some_and(|b| b == content_h);
            if same {
                continue;
            }
            let synth = synthesize_rfc5322(
                &feed_title,
                group.group_id,
                entry,
                now,
            );
            let (mime_class, extra) = classify_extra(&synth.raw);
            updated_entries.push(PreparedUpdated {
                guid: entry.guid.clone(),
                guid_h: entry.guid_hash,
                aid: prev.aid,
                content_h,
                updated: if entry.updated > 0 {
                    entry.updated
                } else {
                    now
                },
                subject: synth.subject,
                author: synth.author,
                date: synth.date,
                bytes: synth.bytes as i64,
                lines: synth.lines as i64,
                mime_class,
                extra,
                raw: synth.raw,
            });
        } else {
            let synth = synthesize_rfc5322(
                &feed_title,
                group.group_id,
                entry,
                now,
            );
            let (mime_class, extra) = classify_extra(&synth.raw);
            let norm_mid =
                normalize_mid(&synth.message_id).to_owned();
            new_entries.push(PreparedNew {
                guid: entry.guid.clone(),
                guid_h: entry.guid_hash,
                content_h,
                updated: if entry.updated > 0 {
                    entry.updated
                } else {
                    now
                },
                mid: norm_mid,
                mid_h: synth.message_id_hash,
                subject: synth.subject,
                author: synth.author,
                date: synth.date,
                bytes: synth.bytes as i64,
                lines: synth.lines as i64,
                mime_class,
                extra,
                raw: synth.raw,
            });
        }
    }

    let next_fetch = compute_next_fetch(
        now,
        params,
        doc.cache_max_age_secs,
        parsed.ttl_secs,
    );
    let new_params_json = if params_changed {
        Some(encode_feed_group_params(params)?)
    } else {
        None
    };

    Ok(PreparedOutcome::Fetched {
        group_id: group.group_id,
        name: new_name.clone().unwrap_or(group.name),
        url: params.url.clone(),
        fetched_at: now,
        refresh_unread_on_update: params.refresh_unread_on_update,
        new_name,
        new_params_json,
        description: parsed.description,
        new_entries,
        updated_entries,
        state: FeedStateUpdate {
            group_id: group.group_id,
            etag: doc.etag,
            last_modified: doc.last_modified,
            last_fetch: now,
            next_fetch,
            http_status: Some(200),
            error: None,
        },
    })
}

fn commit_prepared_batch(
    writer: &StoreWriter,
    cache_dir: &Path,
    prepared: Vec<(
        usize,
        GroupId,
        Result<PreparedOutcome, SyncError>,
    )>,
) -> Vec<Result<FeedPollReport, (GroupId, SyncError)>> {
    let any_bodies = prepared.iter().any(|(_, _, r)| match r {
        Ok(PreparedOutcome::Fetched {
            new_entries,
            updated_entries,
            ..
        }) => !new_entries.is_empty() || !updated_entries.is_empty(),
        _ => false,
    });

    let mut roller = if any_bodies {
        match CachePackRoller::open(writer, cache_dir, None) {
            Ok(r) => Some(r),
            Err(err) => {
                return prepared
                    .into_iter()
                    .map(|(_, gid, _)| {
                        Err((gid, SyncError::Task(err.to_string())))
                    })
                    .collect();
            }
        }
    } else {
        None
    };

    // Phase 2a: Append every new/updated synthesized frame to the
    // shared CachePackRoller and perform one fdatasync before
    // committing SQLite metadata rows.
    enum StagedItem {
        Passthrough(Result<FeedPollReport, (GroupId, SyncError)>),
        NotModified {
            group_id: GroupId,
            name: String,
            url: String,
            unread: i64,
            state: FeedStateUpdate,
        },
        Failed {
            group_id: GroupId,
            state: FeedStateUpdate,
            error: SyncError,
        },
        ReadyCommit {
            name: String,
            url: String,
            commit: Box<FeedPollCommit>,
        },
    }

    let mut staged = Vec::with_capacity(prepared.len());
    for (_, gid, res) in prepared {
        match res {
            Err(err) => {
                staged.push(StagedItem::Passthrough(Err((gid, err))));
            }
            Ok(PreparedOutcome::NotDue {
                group_id,
                name,
                url,
                unread,
            }) => {
                staged.push(StagedItem::Passthrough(Ok(
                    FeedPollReport {
                        group_id: group_id.get(),
                        name,
                        url,
                        not_due: true,
                        unread,
                        ..FeedPollReport::default()
                    },
                )));
            }
            Ok(PreparedOutcome::NotModified {
                group_id,
                name,
                url,
                unread,
                state,
            }) => {
                staged.push(StagedItem::NotModified {
                    group_id,
                    name,
                    url,
                    unread,
                    state,
                });
            }
            Ok(PreparedOutcome::Failed {
                group_id,
                state,
                error,
            }) => {
                staged.push(StagedItem::Failed {
                    group_id,
                    state,
                    error,
                });
            }
            Ok(PreparedOutcome::Fetched {
                group_id,
                name,
                url,
                fetched_at,
                refresh_unread_on_update,
                new_name,
                new_params_json,
                description,
                new_entries,
                updated_entries,
                state,
            }) => {
                let mut built_new =
                    Vec::with_capacity(new_entries.len());
                let mut built_upd =
                    Vec::with_capacity(updated_entries.len());
                let mut pack_err: Option<SyncError> = None;

                if let Some(ref mut r) = roller {
                    for item in new_entries {
                        match r.append(writer, Aid::new(0), &item.raw)
                        {
                            Ok(rec) => {
                                built_new.push(FeedNewEntry {
                                    guid: item.guid,
                                    guid_h: item.guid_h,
                                    content_h: item.content_h,
                                    updated: item.updated,
                                    mid: item.mid,
                                    mid_h: item.mid_h,
                                    subject: item.subject,
                                    author: item.author,
                                    date: item.date,
                                    bytes: item.bytes,
                                    lines: item.lines,
                                    mime_class: item.mime_class,
                                    extra: item.extra,
                                    loc: rec.loc,
                                    body_h: xxh3_128(&item.raw)
                                        .to_le_bytes(),
                                });
                                if r.needs_roll()
                                    && let Ok(Some(sm)) =
                                        r.seal_active()
                                {
                                    let _ =
                                        writer.upsert_pack_meta(sm);
                                }
                            }
                            Err(err) => {
                                pack_err = Some(err);
                                break;
                            }
                        }
                    }
                    if pack_err.is_none() {
                        for item in updated_entries {
                            match r
                                .append(writer, item.aid, &item.raw)
                            {
                                Ok(rec) => {
                                    let new_body_h =
                                        xxh3_128(&item.raw)
                                            .to_le_bytes();
                                    built_upd.push(
                                        FeedUpdatedEntry {
                                            guid: item.guid,
                                            guid_h: item.guid_h,
                                            aid: item.aid,
                                            content_h: item.content_h,
                                            updated: item.updated,
                                            subject: item.subject,
                                            author: item.author,
                                            date: item.date,
                                            bytes: item.bytes,
                                            lines: item.lines,
                                            mime_class: item
                                                .mime_class,
                                            extra: item.extra,
                                            new_loc: rec.loc,
                                            new_body_h,
                                        },
                                    );
                                    if r.needs_roll()
                                        && let Ok(Some(sm)) =
                                            r.seal_active()
                                    {
                                        let _ = writer
                                            .upsert_pack_meta(sm);
                                    }
                                }
                                Err(err) => {
                                    pack_err = Some(err);
                                    break;
                                }
                            }
                        }
                    }
                }

                if let Some(err) = pack_err {
                    staged.push(StagedItem::Passthrough(Err((
                        group_id, err,
                    ))));
                } else {
                    staged.push(StagedItem::ReadyCommit {
                        name,
                        url,
                        commit: Box::new(FeedPollCommit {
                            group_id,
                            fetched_at,
                            refresh_unread_on_update,
                            new_name,
                            new_params_json,
                            description,
                            new_entries: built_new,
                            updated_entries: built_upd,
                            state,
                            pack_meta: None,
                        }),
                    });
                }
            }
        }
    }

    // Single fdatasync for all frames written across this poll batch.
    let mut shared_pack_meta = match roller.as_mut() {
        Some(r) => match r.sync_current() {
            Ok(meta) => meta,
            Err(err) => {
                return staged
                    .into_iter()
                    .map(|s| match s {
                        StagedItem::Passthrough(r) => r,
                        StagedItem::NotModified {
                            group_id, ..
                        }
                        | StagedItem::Failed { group_id, .. } => {
                            Err((
                                group_id,
                                SyncError::Task(err.to_string()),
                            ))
                        }
                        StagedItem::ReadyCommit {
                            commit, ..
                        } => Err((
                            commit.group_id,
                            SyncError::Task(err.to_string()),
                        )),
                    })
                    .collect();
            }
        },
        None => None,
    };

    // Phase 2b: Commit metadata to SQLite (attaching pack_meta once).
    let mut out = Vec::with_capacity(staged.len());
    for item in staged {
        match item {
            StagedItem::Passthrough(r) => out.push(r),
            StagedItem::NotModified {
                group_id,
                name,
                url,
                unread,
                state,
            } => match writer.upsert_feed_state(state) {
                Ok(()) => out.push(Ok(FeedPollReport {
                    group_id: group_id.get(),
                    name,
                    url,
                    not_modified: true,
                    unread,
                    http_status: Some(304),
                    ..FeedPollReport::default()
                })),
                Err(err) => {
                    out.push(Err((group_id, SyncError::Store(err))));
                }
            },
            StagedItem::Failed {
                group_id,
                state,
                error,
            } => {
                let _ = writer.upsert_feed_state(state);
                out.push(Err((group_id, error)));
            }
            StagedItem::ReadyCommit {
                name,
                url,
                mut commit,
            } => {
                let gid = commit.group_id;
                if !commit.new_entries.is_empty()
                    || !commit.updated_entries.is_empty()
                {
                    commit.pack_meta = shared_pack_meta.take();
                }
                match writer.commit_feed_poll(*commit) {
                    Ok(res) => out.push(Ok(FeedPollReport {
                        group_id: res.group_id,
                        name,
                        url,
                        not_due: false,
                        not_modified: false,
                        added: res.added,
                        updated: res.updated,
                        unread: res.unread,
                        total: res.total,
                        http_status: Some(200),
                    })),
                    Err(err) => {
                        out.push(Err((gid, SyncError::Store(err))));
                    }
                }
            }
        }
    }
    if let Some(meta) = shared_pack_meta {
        let _ = writer.upsert_pack_meta(meta);
    }
    out
}

fn compute_next_fetch(
    now: i64,
    params: &FeedGroupParams,
    cache_max_age: Option<u64>,
    feed_ttl: Option<u64>,
) -> i64 {
    let base = effective_feed_interval_secs(
        &params.url,
        Some(params.interval_secs),
    );
    let mut wait = base;
    if let Some(ma) = cache_max_age {
        wait = wait.max(ma);
    }
    if let Some(ttl) = feed_ttl {
        wait = wait.max(ttl);
    }
    let clamped = wait.min(MAX_FEED_BACKOFF_SECS);
    now.saturating_add(clamped as i64)
}

fn build_error_state(
    group_id: GroupId,
    params: &FeedGroupParams,
    prev: Option<&FeedStateRow>,
    now: i64,
    err: &FeedError,
) -> FeedStateUpdate {
    let base = effective_feed_interval_secs(
        &params.url,
        Some(params.interval_secs),
    );
    let prev_gap = prev
        .and_then(|s| {
            if s.error.is_some() {
                Some(
                    s.next_fetch
                        .unwrap_or(0)
                        .saturating_sub(s.last_fetch.unwrap_or(0)),
                )
            } else {
                None
            }
        })
        .and_then(|g| u64::try_from(g).ok())
        .unwrap_or(0);
    let backoff = if prev_gap >= base {
        prev_gap.saturating_mul(2).min(MAX_FEED_BACKOFF_SECS)
    } else {
        base.min(MAX_FEED_BACKOFF_SECS)
    };
    let http_status = match err {
        FeedError::HttpStatus { status, .. } => {
            Some(i64::from(*status))
        }
        _ => None,
    };
    FeedStateUpdate {
        group_id,
        etag: prev.and_then(|s| s.etag.clone()),
        last_modified: prev.and_then(|s| s.last_modified.clone()),
        last_fetch: now,
        next_fetch: now.saturating_add(backoff as i64),
        http_status,
        error: Some(err.to_string()),
    }
}
