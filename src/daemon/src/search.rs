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

//! Background Tantivy indexing worker, `search.query`, `search.save`,
//! and saved/ephemeral search view orchestration.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;

use nnus_core::{Aid, GroupId, ServerId};
use nnus_index::{
    AidFilter, IndexError, SearchIndex, SearchMode, SearchOutcome,
    SearchRequest, SearchScope, parse_search_query,
};
use nnus_proto::{
    RawFrame, RpcErrorCode, SearchQueryParams, SearchQueryResult,
    SearchSaveParams, SearchSaveResult, SearchScopeWire,
    ViewModeWire, ViewSortWire,
};
use nnus_store::{
    ArticleOrigin, BUILTIN_LOCAL_SERVER, GroupKind,
    LEVEL_DEFAULT_SUBSCRIBED, MarkAction,
};
use nnus_sync::BodyResolver;
use nnus_thread::{
    HeaderSlab, SUMMARY_COLS, SearchSnapshotSpec, SortOrder,
    ThreadSnapshot, ViewMode,
};
use serde::{Deserialize, Serialize};
use tracing::{debug, warn};

use crate::errors::{error_frame, map_store_err, response_frame};
use crate::state::DaemonState;
use crate::views::{SearchViewMeta, ViewInsertSpec};

const INLINE_REBUILD_LIMIT: usize = 256;
const INLINE_QUEUE_SYNC_LIMIT: u64 = 256;
const INDEX_WORKER_POLL_SECS: u64 = 5;
const INDEX_WORKER_DEBOUNCE_MS: u64 = 50;

/// Stored JSON payload inside `group_info.params` for
/// `GroupKind::Search` groups (`G g` / `C-c C-p`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedSearchSpec {
    pub(crate) q: String,
    #[serde(default)]
    pub(crate) scope: SearchScopeWire,
    #[serde(default = "default_saved_limit")]
    pub(crate) limit: usize,
}

const fn default_saved_limit() -> usize {
    10_000
}

#[derive(Debug, Serialize, Deserialize)]
struct SearchParamsEnvelope {
    search: SavedSearchSpec,
}

/// Parse `{"search": {...}}` from `group_info.params`.
pub(crate) fn parse_saved_search_params(
    raw: Option<&str>,
) -> Option<SavedSearchSpec> {
    let text = raw?;
    let env: SearchParamsEnvelope =
        serde_json::from_str(text).ok()?;
    Some(env.search)
}

/// Serialize a [`SavedSearchSpec`] into `group_info.params` JSON.
pub(crate) fn encode_saved_search_params(
    spec: &SavedSearchSpec,
) -> Result<String, (RpcErrorCode, String)> {
    serde_json::to_string(&SearchParamsEnvelope {
        search: spec.clone(),
    })
    .map_err(|e| {
        (
            RpcErrorCode::InternalError,
            format!("failed encoding search group params: {e}"),
        )
    })
}

/// Convert a wire [`SearchScopeWire`] into an index [`SearchScope`].
pub(crate) fn scope_wire_to_index(
    wire: &SearchScopeWire,
) -> Result<SearchScope, (RpcErrorCode, String)> {
    match wire {
        SearchScopeWire::Keyword(kw)
            if kw.eq_ignore_ascii_case("all") =>
        {
            Ok(SearchScope::All)
        }
        SearchScopeWire::Keyword(other) => Err((
            RpcErrorCode::InvalidParams,
            format!(
                concat!(
                    "unsupported search scope keyword '{}' ",
                    "(expected 'all')"
                ),
                other
            ),
        )),
        SearchScopeWire::Target {
            groups: Some(gs),
            server: None,
        } => Ok(SearchScope::Groups(
            gs.iter().copied().map(GroupId::new).collect(),
        )),
        SearchScopeWire::Target {
            groups: None,
            server: Some(sid),
        } => Ok(SearchScope::Server(ServerId::new(*sid))),
        SearchScopeWire::Target {
            groups: None,
            server: None,
        } => Ok(SearchScope::All),
        SearchScopeWire::Target {
            groups: Some(_),
            server: Some(_),
        } => Err((
            RpcErrorCode::InvalidParams,
            "search scope cannot set both groups and server"
                .to_owned(),
        )),
    }
}

/// Map [`IndexError`] to an IPC error code and message.
pub(crate) fn map_index_err(
    err: IndexError,
) -> (RpcErrorCode, String) {
    match err {
        IndexError::InvalidQuery(m) | IndexError::InvalidInput(m) => {
            (RpcErrorCode::InvalidParams, m)
        }
        IndexError::Store(e) => map_store_err(e),
        other => (RpcErrorCode::InternalError, other.to_string()),
    }
}

/// Lazily open and cache the daemon's [`SearchIndex`] handle.
pub(crate) fn get_or_open_search_index(
    state: &DaemonState,
) -> Result<Arc<SearchIndex>, (RpcErrorCode, String)> {
    {
        let guard = match state.workers.search_index.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(ref existing) = *guard {
            return Ok(Arc::clone(existing));
        }
    }

    let opened = Arc::new(
        SearchIndex::open_or_create(&state.index_dir)
            .map_err(map_index_err)?,
    );
    let mut guard = match state.workers.search_index.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(ref existing) = *guard {
        return Ok(Arc::clone(existing));
    }
    *guard = Some(Arc::clone(&opened));
    Ok(opened)
}

/// Ensure the index has caught up with small pending queue batches
/// (without blocking on massive rebuilds, which run asynchronously in
/// the background index worker).
pub(crate) fn sync_index_if_small_blocking(
    state: &DaemonState,
    idx: &SearchIndex,
) -> Result<(), (RpcErrorCode, String)> {
    if idx.is_rebuilding() {
        return Ok(());
    }
    if idx.needs_rebuild() {
        let count_check = state.store.with_reader(|r| {
            let sample = r
                .index_articles_batch(0, INLINE_REBUILD_LIMIT + 1)
                .map_err(map_store_err)?;
            Ok(sample.len())
        })?;
        if count_check == 0 {
            let applied = state
                .store
                .with_reader(|r| {
                    let mut resolver = BodyResolver::new();
                    Ok(idx
                        .recover_or_sync_with_reader(r, &mut resolver)
                        .map_or(0, |s| s.applied_seq))
                })
                .unwrap_or(0);
            if applied > 0 {
                let _ = state
                    .store
                    .with_writer(|w| w.prune_index_queue(applied));
            }
            return Ok(());
        }
        if count_check <= INLINE_REBUILD_LIMIT {
            let rep = state.store.with_reader(|r| {
                let mut resolver = BodyResolver::new();
                idx.recover_or_sync_with_reader(r, &mut resolver)
                    .map_err(map_index_err)
            })?;
            if rep.applied_seq > 0 {
                let _ = state.store.with_writer(|w| {
                    w.prune_index_queue(rep.applied_seq)
                });
            }
        } else {
            state.notify_index_dirty();
        }
        return Ok(());
    }

    let pending = state.store.with_reader(|r| {
        r.index_queue_stats()
            .map(|s| s.pending)
            .map_err(map_store_err)
    })?;
    if pending == 0 {
        return Ok(());
    }
    if pending <= INLINE_QUEUE_SYNC_LIMIT {
        let rep = state.store.with_reader(|r| {
            let mut resolver = BodyResolver::new();
            idx.sync_from_queue_with_reader(r, false, &mut resolver)
                .map_err(map_index_err)
        })?;
        if rep.applied_seq > 0 {
            let _ = state.store.with_writer(|w| {
                w.prune_index_queue(rep.applied_seq)
            });
        }
    } else {
        state.notify_index_dirty();
    }
    Ok(())
}

/// Spawn the dedicated OS-thread Tantivy worker (`nnus-index-worker`)
/// so background rebuilds and queue commits never contend with
/// Tokio's foreground `spawn_blocking` pool.
pub(crate) fn spawn_index_worker(
    state: Arc<DaemonState>,
) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("nnus-index-worker".to_owned())
        .spawn(move || {
            if state.db_path().exists()
                && !state
                    .workers
                    .shutdown_flag
                    .load(Ordering::Acquire)
            {
                run_worker_cycle(&state);
            }

            let poll = Duration::from_secs(INDEX_WORKER_POLL_SECS);
            let debounce =
                Duration::from_millis(INDEX_WORKER_DEBOUNCE_MS);
            loop {
                if state.workers.shutdown_flag.load(Ordering::Acquire)
                {
                    break;
                }
                let woke_dirty = {
                    let (lock, cvar) = &*state.workers.index_wakeup;
                    let Ok(mut dirty) = lock.lock() else {
                        break;
                    };
                    if !*dirty {
                        let Ok((guard, _)) =
                            cvar.wait_timeout(dirty, poll)
                        else {
                            break;
                        };
                        dirty = guard;
                    }
                    let was_dirty = *dirty;
                    *dirty = false;
                    was_dirty
                };
                if state.workers.shutdown_flag.load(Ordering::Acquire)
                {
                    break;
                }
                if woke_dirty {
                    thread::sleep(debounce);
                    if state
                        .workers
                        .shutdown_flag
                        .load(Ordering::Acquire)
                    {
                        break;
                    }
                }
                if state.db_path().exists() {
                    run_worker_cycle(&state);
                }
            }
        })
        .ok()
}

fn run_worker_cycle(state: &DaemonState) {
    if !state.db_path().exists()
        || state.workers.shutdown_flag.load(Ordering::Acquire)
    {
        return;
    }
    let idx = match get_or_open_search_index(state) {
        Ok(i) => i,
        Err((_, msg)) => {
            warn!(error = %msg, "index worker failed opening index");
            return;
        }
    };
    let res = state.store.with_reader(|reader| {
        let should_work = if idx.needs_rebuild() {
            true
        } else {
            reader
                .index_queue_stats()
                .map(|s| s.pending > 0)
                .unwrap_or(false)
        };
        if !should_work {
            return Ok(None);
        }
        let mut resolver = BodyResolver::new();
        idx.recover_or_sync_cancellable_with_reader(
            reader,
            &state.workers.shutdown_flag,
            &mut resolver,
        )
        .map(Some)
        .map_err(map_index_err)
    });
    match res {
        Ok(Some(rep)) => {
            if rep.applied_seq > 0 {
                let _ = state.store.with_writer(|w| {
                    w.prune_index_queue(rep.applied_seq)
                });
            }
            if rep.entries_processed > 0 {
                debug!(
                    processed = rep.entries_processed,
                    upserted = rep.docs_upserted,
                    bodies = rep.bodies_indexed,
                    deleted = rep.docs_deleted,
                    seq = rep.applied_seq,
                    "background search index sync complete"
                );
            }
        }
        Ok(None) => {}
        Err((_, msg)) => {
            warn!(
                error = %msg,
                "background search index sync failed"
            );
        }
    }
}

/// Built search snapshot and origin metadata ready to register as a
/// Summary view.
pub(crate) struct BuiltSearchView {
    pub(crate) snap: ThreadSnapshot,
    pub(crate) slab: HeaderSlab,
    pub(crate) meta: SearchViewMeta,
    pub(crate) outcome: SearchOutcome,
}

/// Execute a Tantivy search and build a threaded/flat snapshot with
/// origin metadata for `A W` warping and cross-group mark routing.
pub(crate) fn execute_and_build_search_view_blocking(
    state: &DaemonState,
    group_id: GroupId,
    query: &str,
    scope_wire: &SearchScopeWire,
    limit: usize,
    mode: ViewMode,
    sort: SortOrder,
) -> Result<BuiltSearchView, (RpcErrorCode, String)> {
    let scope = scope_wire_to_index(scope_wire)?;
    let _ = parse_search_query(query).map_err(map_index_err)?;
    let idx = get_or_open_search_index(state)?;
    sync_index_if_small_blocking(state, &idx)?;

    state.store.with_reader(|reader| {
        let req = SearchRequest {
            query: query.to_owned(),
            scope: scope.clone(),
            mode: SearchMode::General,
            limit: limit.max(1),
            within_aids: None,
            compute_scores: true,
        };
        let outcome =
            idx.search(reader, &req).map_err(map_index_err)?;

        let scope_groups: Option<Vec<GroupId>> = match &scope {
            SearchScope::All => None,
            SearchScope::Groups(gs) => Some(gs.clone()),
            SearchScope::Server(sid) => Some(
                reader
                    .group_ids_for_server(*sid)
                    .map_err(map_store_err)?,
            ),
        };

        let aid_objs: Vec<Aid> = outcome
            .aids
            .iter()
            .map(|&a| Aid::new(i64::from(a)))
            .collect();
        let all_memberships = reader
            .article_active_memberships(
                &aid_objs,
                scope_groups.as_deref(),
            )
            .map_err(map_store_err)?;

        let primary_origins: HashMap<u32, ArticleOrigin> =
            all_memberships
                .iter()
                .filter_map(|(&aid, list)| {
                    list.first().cloned().map(|o| (aid, o))
                })
                .collect();

        let empty_c = HashSet::new();
        let (snap, slab) = ThreadSnapshot::build_search_with_headers(
            reader,
            &SearchSnapshotSpec {
                group_id,
                snap: 1,
                mode,
                sort,
                collapsed_roots: &empty_c,
                aids: &outcome.aids,
                origins_by_aid: &all_memberships,
                scoped_groups: scope_groups.is_some(),
            },
        )
        .map_err(|e| {
            (
                RpcErrorCode::StoreError,
                format!("failed building search snapshot: {e}"),
            )
        })?;

        let meta = SearchViewMeta {
            query: query.to_owned(),
            scope: scope_wire.clone(),
            scope_groups,
            origins: primary_origins,
            all_aids: outcome.aids.clone(),
            scores: outcome.scores.clone(),
            like_fallback: outcome.used_like_fallback,
        };
        Ok(BuiltSearchView {
            snap,
            slab,
            meta,
            outcome,
        })
    })
}

/// Evaluate a Tantivy body or header search restricted to
/// `within_aids` (used by `view.limit.push` `/ b` & `/ h` and
/// `search.query { within_view }`).
pub(crate) fn evaluate_within_view_blocking(
    state: &DaemonState,
    query: &str,
    mode: SearchMode,
    within_aids: AidFilter,
) -> Result<SearchOutcome, (RpcErrorCode, String)> {
    let _ = parse_search_query(query).map_err(map_index_err)?;
    let idx = get_or_open_search_index(state)?;
    sync_index_if_small_blocking(state, &idx)?;
    let cap =
        usize::try_from(within_aids.len()).unwrap_or(10_000).max(1);
    state.store.with_reader(|reader| {
        let req = SearchRequest {
            query: query.to_owned(),
            scope: SearchScope::All,
            mode,
            limit: cap,
            within_aids: Some(within_aids),
            compute_scores: false,
        };
        idx.search(reader, &req).map_err(map_index_err)
    })
}

/// Apply `action` across the active origin groups of `aids` within a
/// search view's scope, updating live `mflags` across all open views
/// and broadcasting `group.counts`.
pub(crate) async fn apply_marks_in_search_view(
    state: &Arc<DaemonState>,
    view_id: u64,
    meta: &SearchViewMeta,
    aids: Vec<u32>,
    action: MarkAction,
) -> Result<(Vec<u32>, Vec<(i64, i64)>), (RpcErrorCode, String)> {
    if aids.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let st = Arc::clone(state);
    let scope_groups = meta.scope_groups.clone();
    let aids_in = aids.clone();

    let (affected_all, xref_map, live_updates) =
        tokio::task::spawn_blocking(move || {
            let aid_objs: Vec<Aid> = aids_in
                .iter()
                .map(|&a| Aid::new(i64::from(a)))
                .collect();
            let memberships = st.store.with_reader(|reader| {
                reader
                    .article_active_memberships(
                        &aid_objs,
                        scope_groups.as_deref(),
                    )
                    .map_err(map_store_err)
            })?;

            let mut by_group: BTreeMap<i64, Vec<u32>> =
                BTreeMap::new();
            for (&aid, list) in &memberships {
                for orig in list {
                    by_group
                        .entry(orig.group_id.get())
                        .or_default()
                        .push(aid);
                }
            }

            let mut affected_set: HashSet<u32> = HashSet::new();
            let mut xref_unread: BTreeMap<i64, i64> = BTreeMap::new();
            let mut per_group_aids: Vec<(GroupId, Vec<u32>, bool)> =
                Vec::new();

            for (gid_i64, gaids) in by_group {
                let gid = GroupId::new(gid_i64);
                let batch = st.store.with_writer(|w| {
                    w.apply_mark_batch(gid, gaids, action)
                })?;
                for &a in &batch.affected_aids {
                    affected_set.insert(a);
                }
                xref_unread.insert(gid_i64, batch.unread);
                per_group_aids.push((gid, batch.affected_aids, true));
                for (sg, su) in batch.xref {
                    xref_unread.insert(sg, su);
                }
                for (sg, saids) in batch.xref_aids {
                    per_group_aids.push((
                        GroupId::new(sg),
                        saids,
                        false,
                    ));
                }
            }

            let affected: Vec<u32> = aids_in
                .into_iter()
                .filter(|a| affected_set.contains(a))
                .collect();
            Ok::<_, (RpcErrorCode, String)>((
                affected,
                xref_unread,
                per_group_aids,
            ))
        })
        .await
        .map_err(|e| {
            (
                RpcErrorCode::InternalError,
                format!("search mark routing failed: {e}"),
            )
        })??;

    // Sync live mflags on the search view itself + open origin views.
    state.views.apply_live_mflags_for_view_by_id(
        view_id,
        &affected_all,
        action,
    );
    let read_eff = action.read_effect();
    for (gid, gaids, is_primary) in live_updates {
        if is_primary {
            state
                .views
                .apply_live_mflags_for_group(gid, &gaids, action);
        } else if let Some(set_read) = read_eff {
            state
                .views
                .apply_read_bit_for_group(gid, &gaids, set_read);
        }
    }

    let changed_gids: Vec<i64> = xref_map.keys().copied().collect();
    if !changed_gids.is_empty() {
        state.emit_counts_for_groups(&changed_gids, true).await;
    }
    let xref: Vec<(i64, i64)> = xref_map.into_iter().collect();
    Ok((affected_all, xref))
}

/// Apply `article.get { select: true }` on an article inside a search
/// view, marking the article selected in its active origin group(s)
/// within the search scope and updating live `mflags` & group counts.
pub(crate) async fn select_article_in_search_view(
    state: &Arc<DaemonState>,
    view_id: u64,
    meta: &SearchViewMeta,
    aid_u32: u32,
) -> Result<(bool, Vec<[i64; 2]>), (RpcErrorCode, String)> {
    let st = Arc::clone(state);
    let scope_groups = meta.scope_groups.clone();

    let (any_marked_read, xref_map, live_groups) =
        tokio::task::spawn_blocking(move || {
            let memberships = st.store.with_reader(|reader| {
                reader
                    .article_active_memberships(
                        &[Aid::new(i64::from(aid_u32))],
                        scope_groups.as_deref(),
                    )
                    .map_err(map_store_err)
            })?;
            let origins = memberships
                .get(&aid_u32)
                .cloned()
                .unwrap_or_default();
            let mut any_read = false;
            let mut xref_unread: BTreeMap<i64, i64> = BTreeMap::new();
            struct SelectLiveUpdate {
                gid: GroupId,
                marked_read: bool,
                xref_aids: Vec<(i64, Vec<u32>)>,
            }
            let mut live: Vec<SelectLiveUpdate> = Vec::new();
            for orig in origins {
                let sel = st.store.with_writer(|w| {
                    w.mark_article_selected(orig.group_id, aid_u32)
                })?;
                if sel.marked_read {
                    any_read = true;
                }
                if sel.unread_changed {
                    xref_unread
                        .insert(orig.group_id.get(), sel.unread);
                    for (sg, su) in sel.xref {
                        xref_unread.insert(sg, su);
                    }
                }
                live.push(SelectLiveUpdate {
                    gid: orig.group_id,
                    marked_read: sel.marked_read,
                    xref_aids: sel.xref_aids,
                });
            }
            Ok::<_, (RpcErrorCode, String)>((
                any_read,
                xref_unread,
                live,
            ))
        })
        .await
        .map_err(|e| {
            (
                RpcErrorCode::InternalError,
                format!("search select routing failed: {e}"),
            )
        })??;

    state.views.apply_article_selected_for_view_by_id(
        view_id,
        aid_u32,
        any_marked_read,
    );
    for upd in live_groups {
        state.views.apply_article_selected_for_group(
            upd.gid,
            aid_u32,
            upd.marked_read,
        );
        if upd.marked_read {
            for (sg, saids) in upd.xref_aids {
                state.views.apply_read_bit_for_group(
                    GroupId::new(sg),
                    &saids,
                    true,
                );
            }
        }
    }
    let changed_gids: Vec<i64> = xref_map.keys().copied().collect();
    if !changed_gids.is_empty() {
        state.emit_counts_for_groups(&changed_gids, true).await;
    }
    let xref: Vec<[i64; 2]> =
        xref_map.into_iter().map(|(g, u)| [g, u]).collect();
    Ok((any_marked_read, xref))
}

const fn map_mode(mode: ViewModeWire) -> ViewMode {
    match mode {
        ViewModeWire::Threaded => ViewMode::Threaded,
        ViewModeWire::Flat => ViewMode::Flat,
    }
}

const fn map_sort(sort: ViewSortWire) -> SortOrder {
    match sort {
        ViewSortWire::Activity => SortOrder::Activity,
        ViewSortWire::Date => SortOrder::Date,
        ViewSortWire::Artnum => SortOrder::Artnum,
    }
}

/// Handle `search.query`.
pub(crate) async fn handle_search_query(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: SearchQueryParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid search.query params: {err}"),
                );
            }
        };

    // Mode 1: `within_view` returns matched `aids` + `partial` +
    // `unindexed` without opening a new Summary view.
    if let Some(vid) = params.within_view {
        let Some(within_bm) =
            state.views.real_aids_bitmap(vid, session)
        else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!("view {vid} is closed or invalid"),
            );
        };
        let field_mode =
            match params.field_mode.as_deref().unwrap_or("general") {
                "body" => SearchMode::BodyOnly,
                "headers" => SearchMode::HeadersOnly,
                "general" => SearchMode::General,
                other => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InvalidParams,
                        format!("unsupported field_mode '{other}'"),
                    );
                }
            };
        let st = Arc::clone(state);
        let q = params.q.clone();
        let eval = tokio::task::spawn_blocking(move || {
            evaluate_within_view_blocking(
                &st, &q, field_mode, within_bm,
            )
        })
        .await;
        return match eval {
            Ok(Ok(outcome)) => {
                let aids: Vec<i64> = outcome
                    .aids
                    .iter()
                    .map(|&a| i64::from(a))
                    .collect();
                let res = SearchQueryResult {
                    view: 0,
                    snap: 0,
                    group_id: 0,
                    group: String::new(),
                    server: "search".to_owned(),
                    server_kind: "search".to_owned(),
                    group_kind: GroupKind::Search.as_i64(),
                    read_only: false,
                    last_sync: None,
                    total: aids.len(),
                    unread: 0,
                    unseen: 0,
                    ephemeral: true,
                    cols: SUMMARY_COLS
                        .iter()
                        .map(|&s| s.to_owned())
                        .collect(),
                    query: params.q,
                    scope: params.scope,
                    total_matches: outcome.total_matches,
                    truncated: outcome.truncated,
                    partial: outcome.partial,
                    unindexed: outcome.unindexed,
                    like_fallback: outcome.used_like_fallback,
                    article_ids: aids,
                };
                response_frame(id, &res, Vec::new())
            }
            Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
            Err(err) => error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("search.query within_view failed: {err}"),
            ),
        };
    }

    // Mode 2: open an ephemeral virtual search Summary view.
    let mode = map_mode(params.mode);
    let sort = map_sort(params.sort);
    let limit = params.limit.max(1);
    let q = params.q.clone();
    let scope_wire = params.scope.clone();
    let st = Arc::clone(state);

    let built = tokio::task::spawn_blocking(move || {
        execute_and_build_search_view_blocking(
            &st,
            GroupId::new(0),
            &q,
            &scope_wire,
            limit,
            mode,
            sort,
        )
    })
    .await;

    let BuiltSearchView {
        snap,
        slab,
        meta,
        outcome,
    } = match built {
        Ok(Ok(v)) => v,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("search.query task failed: {err}"),
            );
        }
    };

    let total = snap.len();
    let unread = snap.unread_count();
    let unseen = snap.unseen_count();
    let view_id = state.views.insert(ViewInsertSpec {
        session: session.to_owned(),
        group_id: GroupId::new(0),
        server_kind: "search".to_owned(),
        group_kind: GroupKind::Search.as_i64(),
        read_only: false,
        mode,
        sort,
        filter: nnus_thread::SnapshotFilter::all(),
        ephemeral: true,
        search: Some(meta),
        initial: snap,
        header_slab: Some(Arc::new(slab)),
    });

    let title = params
        .title
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("search: {}", params.q));
    let res = SearchQueryResult {
        view: view_id,
        snap: 1,
        group_id: 0,
        group: title,
        server: "search".to_owned(),
        server_kind: "search".to_owned(),
        group_kind: GroupKind::Search.as_i64(),
        read_only: false,
        last_sync: None,
        total,
        unread,
        unseen,
        ephemeral: true,
        cols: SUMMARY_COLS.iter().map(|&s| s.to_owned()).collect(),
        query: params.q,
        scope: params.scope,
        total_matches: outcome.total_matches,
        truncated: outcome.truncated,
        partial: outcome.partial,
        unindexed: outcome.unindexed,
        like_fallback: outcome.used_like_fallback,
        article_ids: Vec::new(),
    };
    response_frame(id, &res, Vec::new())
}

/// Handle `search.save` (`G g`, `C-c C-p`), persisting a
/// `GroupKind::Search` group under the built-in `local` server.
pub(crate) async fn handle_search_save(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
) -> RawFrame {
    let params: SearchSaveParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid search.save params: {err}"),
                );
            }
        };

    let name = params.name.trim().to_owned();
    if name.is_empty() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "search group name cannot be empty".to_owned(),
        );
    }
    if let Err(err) = parse_search_query(&params.q) {
        let (code, msg) = map_index_err(err);
        return error_frame(Some(id), code, msg);
    }
    if let Err((code, msg)) = scope_wire_to_index(&params.scope) {
        return error_frame(Some(id), code, msg);
    }

    let spec = SavedSearchSpec {
        q: params.q,
        scope: params.scope,
        limit: params.limit.max(1),
    };
    let params_json = match encode_saved_search_params(&spec) {
        Ok(s) => s,
        Err((code, msg)) => return error_frame(Some(id), code, msg),
    };

    let st = Arc::clone(state);
    let name_w = name.clone();
    let saved = tokio::task::spawn_blocking(move || {
        st.store.with_writer(|w| {
            w.save_search_group(
                &name_w,
                &params_json,
                LEVEL_DEFAULT_SUBSCRIBED,
            )
        })
    })
    .await;

    match saved {
        Ok(Ok(gid)) => {
            let res = SearchSaveResult {
                group_id: gid.get(),
                name,
                server: BUILTIN_LOCAL_SERVER.to_owned(),
            };
            response_frame(id, &res, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("search.save task failed: {err}"),
        ),
    }
}
