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

//! Session-scoped Summary view manager (`ViewSnapRing`, anchored
//! virtual windows, `view.*` RPC handlers, and `view.grew` updates).

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{SystemTime, UNIX_EPOCH};

use nnus_core::{Aid, GroupId, ServerId};
use nnus_index::{AidFilter, SearchMode};
use nnus_proto::{
    MarkOpWire, MarkScopeWire, MarksApplyParams, MarksApplyResult,
    RawFrame, RpcErrorCode, SearchScopeWire, TargetsWire,
    ViewAnchorAtWire, ViewCloseParams, ViewCloseResult,
    ViewGrewEvent, ViewLimitOpWire, ViewLimitPopParams,
    ViewLimitPushParams, ViewLimitResult, ViewModeWire,
    ViewNextParams, ViewNextPredWire, ViewNextResult, ViewOpenParams,
    ViewOpenResult, ViewProcessFieldWire, ViewProcessOpWire,
    ViewProcessParams, ViewProcessResult, ViewSortByWire,
    ViewSortParams, ViewSortResult, ViewSortWire,
    ViewThreadKillMarkWire, ViewThreadOpWire, ViewThreadParams,
    ViewThreadResult, ViewWindowParams,
};
use nnus_store::{
    ArticleOrigin, GroupKind, GroupViewMeta, LEVEL_ZOMBIE,
    MarkAction, StoreReader,
};
use nnus_sync::{SyncConfig, sync_nntp_overviews};
use nnus_thread::{
    HeaderLimitField, HeaderSlab, MFLAG_DORMANT, MFLAG_DOWNLOADABLE,
    MFLAG_FETCHED, MFLAG_PERSISTENT, MFLAG_PROCESSABLE,
    MFLAG_REPLIED, MFLAG_TICKED, MFLAG_UNREAD, MFLAG_UNSEEN, NavDir,
    ProcessMarkState, SUMMARY_COLS, SearchSnapshotSpec,
    SnapshotFilter, SnapshotMatchField, SnapshotNavPred,
    SnapshotSpec, SortKey, SortOrder, SortSpec, TargetIntent,
    ThreadError, ThreadSnapshot, ViewMode, ViewSnapRing,
    WindowAnchorPos, WindowSliceSpec, eval_age_limit,
    eval_display_predicate, eval_exclude_childless_dormant,
    eval_header_regex_limit, eval_include_dormant,
    eval_include_thread, eval_marks_limit, eval_singletons_limit,
    eval_unread_limit, resolve_targets, rethread_thread,
    thread_step_down, thread_step_sibling, thread_step_up,
    thread_top_index, view_step, view_step_snapshot,
};
use serde_json::json;
use tracing::warn;

use crate::groups::{
    emit_counts_for_groups, map_store_err, open_or_init_reader,
    with_reader_sync, with_writer_sync,
};
use crate::jobs::ServerJobKind;
use crate::search::{
    BuiltSearchView, apply_marks_in_search_view,
    evaluate_within_view_blocking,
    execute_and_build_search_view_blocking,
    parse_saved_search_params,
};
use crate::server::{
    ServerState, error_frame, error_frame_with_data, response_frame,
};

const MAX_VIEWS_PER_SESSION: usize = 8;
const MAX_WINDOW_SPAN: usize = 1_000;
const MAX_SLAB_BYTES_TOTAL: usize = 64 * 1024 * 1024;
const INLINE_COLLAPSE_THRESHOLD: usize = 4_096;

static RANDOM_SORT_SEQ: AtomicU64 = AtomicU64::new(1);

type CrosspostCache = Arc<(String, HashMap<u32, String>)>;

#[derive(Debug, Clone)]
struct LimitFrame {
    prev_uncollapsed: Arc<ThreadSnapshot>,
    sort_gen: u64,
    label: String,
}

/// Search metadata retained on ephemeral and saved search views for
/// `A W` origin warping, mark propagation, and threading toggles.
#[derive(Debug, Clone)]
pub(crate) struct SearchViewMeta {
    pub(crate) query: String,
    pub(crate) scope: SearchScopeWire,
    pub(crate) scope_groups: Option<Vec<GroupId>>,
    pub(crate) origins: HashMap<u32, ArticleOrigin>,
    pub(crate) all_aids: Vec<u32>,
}

#[derive(Debug)]
struct ViewEntry {
    id: u64,
    session: String,
    group_id: GroupId,
    mode: ViewMode,
    default_sort: SortOrder,
    active_sort: Option<SortSpec>,
    sort_gen: u64,
    base_sort_gen: u64,
    filter: SnapshotFilter,
    ephemeral: bool,
    search: Option<SearchViewMeta>,
    collapsed_aids: HashSet<u32>,
    referred_aids: HashSet<u32>,
    process: ProcessMarkState,
    ring: ViewSnapRing,
    base_snap: Arc<ThreadSnapshot>,
    uncollapsed_snap: Arc<ThreadSnapshot>,
    limit_stack: Vec<LimitFrame>,
    header_slab: Option<Arc<HeaderSlab>>,
    crossposts: Option<CrosspostCache>,
    pending_base:
        Option<(Arc<ThreadSnapshot>, Option<Arc<HeaderSlab>>)>,
    last_access: u64,
}

impl ViewEntry {
    fn unique_snapshots(&self) -> Vec<Arc<ThreadSnapshot>> {
        let mut out: Vec<Arc<ThreadSnapshot>> =
            Vec::with_capacity(5 + self.limit_stack.len());
        let mut push_unique = |arc: &Arc<ThreadSnapshot>| {
            if !out.iter().any(|p| Arc::ptr_eq(p, arc)) {
                out.push(Arc::clone(arc));
            }
        };
        if let Some(cur) = self.ring.current_arc() {
            push_unique(&cur);
        }
        push_unique(&self.uncollapsed_snap);
        push_unique(&self.base_snap);
        if let Some((ref pb, _)) = self.pending_base {
            push_unique(pb);
        }
        for frame in &self.limit_stack {
            push_unique(&frame.prev_uncollapsed);
        }
        out
    }

    fn apply_mflags_action_all(
        &self,
        aids: &[u32],
        action: MarkAction,
    ) {
        self.ring.apply_mflags_action(aids, action);
        let cur = self.ring.current_arc();
        for snap in self.unique_snapshots() {
            if cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, &snap)) {
                continue;
            }
            snap.apply_mflags_action(aids, action);
        }
    }

    fn apply_mflags_bits_all(
        &self,
        aids: &[u32],
        set_bits: u16,
        clear_bits: u16,
    ) {
        self.ring.apply_mflags_bits(aids, set_bits, clear_bits);
        let cur = self.ring.current_arc();
        for snap in self.unique_snapshots() {
            if cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, &snap)) {
                continue;
            }
            snap.apply_mflags_bits(aids, set_bits, clear_bits);
        }
    }

    fn apply_selected_ephemeral_all(&self, aid: u32) -> Option<u16> {
        let mf = self.ring.apply_selected_ephemeral(aid);
        let cur = self.ring.current_arc();
        for snap in self.unique_snapshots() {
            if cur.as_ref().is_some_and(|c| Arc::ptr_eq(c, &snap)) {
                continue;
            }
            let _ = snap.apply_selected_ephemeral(aid);
        }
        mf
    }
}

#[derive(Debug, Clone)]
pub(crate) struct RebuildSpec {
    pub(crate) view_id: u64,
    pub(crate) group_id: GroupId,
    pub(crate) mode: ViewMode,
    pub(crate) sort: SortOrder,
    pub(crate) active_sort: Option<SortSpec>,
    pub(crate) filter: SnapshotFilter,
    pub(crate) collapsed_roots: HashSet<u32>,
    pub(crate) referred_aids: HashSet<u32>,
    pub(crate) prev_snap: Arc<ThreadSnapshot>,
    pub(crate) prev_ver: u64,
}

/// Manages session-scoped Summary view handles and their 2-version
/// [`ViewSnapRing`] instances.
#[derive(Debug)]
pub(crate) struct ViewManager {
    next_id: AtomicU64,
    access_seq: AtomicU64,
    views: StdMutex<HashMap<u64, Arc<StdMutex<ViewEntry>>>>,
}

impl ViewManager {
    /// Construct an empty [`ViewManager`].
    pub(crate) fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            access_seq: AtomicU64::new(1),
            views: StdMutex::new(HashMap::new()),
        }
    }

    fn touch_seq(&self) -> u64 {
        self.access_seq.fetch_add(1, Ordering::Relaxed)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "view registration captures immutable snapshot spec"
    )]
    fn insert(
        &self,
        session: String,
        group_id: GroupId,
        mode: ViewMode,
        sort: SortOrder,
        filter: SnapshotFilter,
        ephemeral: bool,
        initial: ThreadSnapshot,
        header_slab: Option<Arc<HeaderSlab>>,
    ) -> u64 {
        self.insert_internal(
            session,
            group_id,
            mode,
            sort,
            filter,
            ephemeral,
            None,
            initial,
            header_slab,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "search view registration captures query metadata"
    )]
    pub(crate) fn insert_search(
        &self,
        session: String,
        group_id: GroupId,
        mode: ViewMode,
        sort: SortOrder,
        ephemeral: bool,
        initial: ThreadSnapshot,
        header_slab: Option<Arc<HeaderSlab>>,
        meta: SearchViewMeta,
    ) -> u64 {
        self.insert_internal(
            session,
            group_id,
            mode,
            sort,
            SnapshotFilter::all(),
            ephemeral,
            Some(meta),
            initial,
            header_slab,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "view registration captures immutable snapshot spec"
    )]
    fn insert_internal(
        &self,
        session: String,
        group_id: GroupId,
        mode: ViewMode,
        sort: SortOrder,
        filter: SnapshotFilter,
        ephemeral: bool,
        search: Option<SearchViewMeta>,
        initial: ThreadSnapshot,
        header_slab: Option<Arc<HeaderSlab>>,
    ) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let access = self.touch_seq();
        let initial_arc = Arc::new(initial);
        let mut ring = ViewSnapRing::new();
        ring.push_arc(Arc::clone(&initial_arc));
        let entry = Arc::new(StdMutex::new(ViewEntry {
            id,
            session: session.clone(),
            group_id,
            mode,
            default_sort: sort,
            active_sort: None,
            sort_gen: 0,
            base_sort_gen: 0,
            filter,
            ephemeral,
            search,
            collapsed_aids: HashSet::new(),
            referred_aids: HashSet::new(),
            process: ProcessMarkState::new(),
            ring,
            base_snap: Arc::clone(&initial_arc),
            uncollapsed_snap: initial_arc,
            limit_stack: Vec::new(),
            header_slab,
            crossposts: None,
            pending_base: None,
            last_access: access,
        }));

        let mut map = match self.views.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        // Enforce per-session ceiling (8 views) by evicting LRU.
        let mut sess_views: Vec<(u64, u64)> = map
            .values()
            .filter_map(|arc| {
                let g = match arc.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                (g.session == session)
                    .then_some((g.id, g.last_access))
            })
            .collect();
        if sess_views.len() >= MAX_VIEWS_PER_SESSION {
            sess_views.sort_unstable_by_key(|&(_, ts)| ts);
            let drop_n = sess_views.len() + 1 - MAX_VIEWS_PER_SESSION;
            for (evict_id, _) in sess_views.into_iter().take(drop_n) {
                map.remove(&evict_id);
            }
        }

        map.insert(id, entry);
        // Enforce soft total HeaderSlab RAM ceiling (64 MiB) across
        // all open views by evicting oldest slabs first.
        let mut slab_views: Vec<(u64, u64, usize)> = map
            .values()
            .filter_map(|arc| {
                let g = match arc.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                let bytes = g
                    .header_slab
                    .as_ref()
                    .map_or(0, |s| s.approx_bytes());
                (bytes > 0).then_some((g.id, g.last_access, bytes))
            })
            .collect();
        let mut total_slab: usize =
            slab_views.iter().map(|&(_, _, b)| b).sum();
        if total_slab > MAX_SLAB_BYTES_TOTAL {
            slab_views.sort_unstable_by_key(|&(_, ts, _)| ts);
            for (vid, _, bytes) in slab_views {
                if total_slab <= MAX_SLAB_BYTES_TOTAL {
                    break;
                }
                if vid == id {
                    continue;
                }
                if let Some(arc) = map.get(&vid) {
                    let mut g = match arc.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    g.header_slab = None;
                    total_slab = total_slab.saturating_sub(bytes);
                }
            }
        }
        id
    }

    fn get_owned(
        &self,
        view_id: u64,
        session: &str,
    ) -> Option<Arc<StdMutex<ViewEntry>>> {
        let arc = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.get(&view_id).map(Arc::clone)?
        };
        let mut guard = match arc.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.session != session {
            return None;
        }
        guard.last_access = self.touch_seq();
        drop(guard);
        Some(arc)
    }

    fn remove_owned(
        &self,
        view_id: u64,
        session: &str,
    ) -> Option<Arc<StdMutex<ViewEntry>>> {
        let mut map = match self.views.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let owned = map.get(&view_id).is_some_and(|arc| {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.session == session
        });
        if owned { map.remove(&view_id) } else { None }
    }

    /// Release all views owned by `session` on client disconnect.
    pub(crate) fn drop_session(&self, session: &str) {
        let mut map = match self.views.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.retain(|_, arc| {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.session != session
        });
    }

    fn specs_for_group(&self, gid: GroupId) -> Vec<RebuildSpec> {
        let handles: Vec<Arc<StdMutex<ViewEntry>>> = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.values().map(Arc::clone).collect()
        };
        let mut out = Vec::new();
        for arc in handles {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if g.group_id == gid && g.search.is_none() {
                out.push(RebuildSpec {
                    view_id: g.id,
                    group_id: g.group_id,
                    mode: g.mode,
                    sort: g.default_sort,
                    active_sort: g.active_sort.clone(),
                    filter: g.filter,
                    collapsed_roots: g.collapsed_aids.clone(),
                    referred_aids: g.referred_aids.clone(),
                    prev_snap: Arc::clone(&g.base_snap),
                    prev_ver: g.ring.current_version(),
                });
            }
        }
        out
    }

    fn push_next_snapshot(
        &self,
        view_id: u64,
        expected_prev_ver: u64,
        next_snap: ThreadSnapshot,
        next_slab: Option<Arc<HeaderSlab>>,
    ) -> Option<u64> {
        let arc = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.get(&view_id).map(Arc::clone)?
        };
        let mut g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if g.ring.current_version() != expected_prev_ver {
            return None;
        }
        let next_arc = Arc::new(next_snap);
        g.crossposts = None;
        if g.limit_stack.is_empty() {
            let ver = expected_prev_ver.saturating_add(1);
            g.base_snap = Arc::clone(&next_arc);
            g.base_sort_gen = g.sort_gen;
            g.uncollapsed_snap = Arc::clone(&next_arc);
            g.header_slab = next_slab;
            g.pending_base = None;
            let visible = visible_from_uncollapsed(
                &next_arc,
                ver,
                g.mode,
                &g.collapsed_aids,
            );
            g.ring.push_with_version(ver, visible);
            Some(ver)
        } else {
            // Keep active limited view intact; `/ N` adopts pending.
            // `pending_base` on demand without clobbering the limit.
            g.pending_base = Some((next_arc, next_slab));
            Some(expected_prev_ver)
        }
    }

    /// Update live `mflags` for a single ephemeral view in memory
    /// without mutating SQLite.
    pub(crate) fn apply_live_mflags_for_view_ephemeral(
        &self,
        view_id: u64,
        session: &str,
        aids: &[u32],
        action: MarkAction,
    ) {
        if aids.is_empty() {
            return;
        }
        let Some(arc) = self.get_owned(view_id, session) else {
            return;
        };
        let g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.apply_mflags_action_all(aids, action);
    }

    /// Update live `mflags` in every open view targeting `gid`.
    pub(crate) fn apply_live_mflags_for_group(
        &self,
        gid: GroupId,
        aids: &[u32],
        action: MarkAction,
    ) {
        if aids.is_empty() {
            return;
        }
        let handles: Vec<Arc<StdMutex<ViewEntry>>> = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            map.values().map(Arc::clone).collect()
        };
        for arc in handles {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if g.group_id == gid {
                g.apply_mflags_action_all(aids, action);
            }
        }
    }

    /// Propagate `Read`/`Unread` live `mflags` into any open views
    /// pointing at an Xref sibling group.
    pub(crate) fn apply_read_bit_for_group(
        &self,
        gid: GroupId,
        aids: &[u32],
        set_read: bool,
    ) {
        if aids.is_empty() {
            return;
        }
        let (set_bits, clear_bits) = if set_read {
            (0, MFLAG_UNREAD)
        } else {
            (MFLAG_UNREAD, 0)
        };
        let handles: Vec<Arc<StdMutex<ViewEntry>>> = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            map.values().map(Arc::clone).collect()
        };
        for arc in handles {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if g.group_id == gid {
                g.apply_mflags_bits_all(aids, set_bits, clear_bits);
            }
        }
    }

    /// Look up `(group_id, ephemeral)` for an owned view handle.
    pub(crate) fn view_group_and_ephemeral(
        &self,
        view_id: u64,
        session: &str,
    ) -> Option<(GroupId, bool)> {
        let arc = self.get_owned(view_id, session)?;
        let g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        Some((g.group_id, g.ephemeral))
    }

    /// Return search metadata if `view_id` is a search view owned by
    /// `session`.
    pub(crate) fn search_meta_for_view(
        &self,
        view_id: u64,
        session: &str,
    ) -> Option<SearchViewMeta> {
        let arc = self.get_owned(view_id, session)?;
        let g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.search.clone()
    }

    /// Return the current unread count of `view_id`, if live.
    pub(crate) fn unread_count_for_view(
        &self,
        view_id: u64,
    ) -> Option<i64> {
        let arc = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            map.get(&view_id).map(Arc::clone)?
        };
        let g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.ring.current_snapshot().map(|s| s.unread_count() as i64)
    }

    /// Collect all real `aid`s in `view_id`'s active snapshot into an
    /// [`AidFilter`] for `within_view` search evaluation.
    pub(crate) fn real_aids_bitmap(
        &self,
        view_id: u64,
        session: &str,
    ) -> Option<AidFilter> {
        let arc = self.get_owned(view_id, session)?;
        let g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let snap = g.ring.current_snapshot()?;
        let mut bm = AidFilter::new();
        for e in snap.entries() {
            if e.artnum > 0 {
                bm.insert(e.aid);
            }
        }
        Some(bm)
    }

    /// Update live `mflags` in place on a specific view by ID.
    pub(crate) fn apply_live_mflags_for_view_by_id(
        &self,
        view_id: u64,
        aids: &[u32],
        action: MarkAction,
    ) {
        if aids.is_empty() {
            return;
        }
        let arc_opt = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            map.get(&view_id).map(Arc::clone)
        };
        if let Some(arc) = arc_opt {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.apply_mflags_action_all(aids, action);
        }
    }

    /// Clear `MFLAG_UNSEEN` (and `MFLAG_UNREAD` when `marked_read`)
    /// on a specific view by ID.
    pub(crate) fn apply_article_selected_for_view_by_id(
        &self,
        view_id: u64,
        aid: u32,
        marked_read: bool,
    ) {
        let clear = if marked_read {
            MFLAG_UNREAD | MFLAG_UNSEEN
        } else {
            MFLAG_UNSEEN
        };
        let arc_opt = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            map.get(&view_id).map(Arc::clone)
        };
        if let Some(arc) = arc_opt {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.apply_mflags_bits_all(&[aid], 0, clear);
        }
    }

    /// Mark `MFLAG_FETCHED` across all live views containing `aid`.
    pub(crate) fn set_fetched_bit_for_aid(&self, aid: u32) {
        let handles: Vec<Arc<StdMutex<ViewEntry>>> = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.values().map(Arc::clone).collect()
        };
        for arc in handles {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.apply_mflags_bits_all(&[aid], MFLAG_FETCHED, 0);
        }
    }

    /// Update `MFLAG_PERSISTENT` (and `MFLAG_FETCHED` when setting)
    /// across all live views containing any of `aids`.
    pub(crate) fn set_persistent_bit_for_aids(
        &self,
        aids: &[u32],
        persistent: bool,
    ) {
        if aids.is_empty() {
            return;
        }
        let (set_bits, clear_bits) = if persistent {
            (MFLAG_PERSISTENT | MFLAG_FETCHED, 0)
        } else {
            (0, MFLAG_PERSISTENT)
        };
        let handles: Vec<Arc<StdMutex<ViewEntry>>> = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.values().map(Arc::clone).collect()
        };
        for arc in handles {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.apply_mflags_bits_all(aids, set_bits, clear_bits);
        }
    }

    /// Clear `MFLAG_FETCHED` across live views after local expiry.
    pub(crate) fn clear_fetched_bit_for_aids(&self, aids: &[u32]) {
        if aids.is_empty() {
            return;
        }
        let handles: Vec<Arc<StdMutex<ViewEntry>>> = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.values().map(Arc::clone).collect()
        };
        for arc in handles {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.apply_mflags_bits_all(aids, 0, MFLAG_FETCHED);
        }
    }

    /// Set `MFLAG_FETCHED` and clear `MFLAG_DOWNLOADABLE` across all
    /// live views after `agent.fetch` completes.
    pub(crate) fn mark_aids_fetched_and_clear_downloadable(
        &self,
        aids: &[u32],
    ) {
        if aids.is_empty() {
            return;
        }
        let handles: Vec<Arc<StdMutex<ViewEntry>>> = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.values().map(Arc::clone).collect()
        };
        for arc in handles {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.apply_mflags_bits_all(
                aids,
                MFLAG_FETCHED,
                MFLAG_DOWNLOADABLE,
            );
        }
    }

    /// Remove process marks for `aids` on `view_id` after `J s`
    /// downloads them into `Pool::Cache`.
    pub(crate) fn clear_process_marks_for_aids(
        &self,
        view_id: u64,
        aids: &[u32],
    ) {
        let entry_opt = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.get(&view_id).map(Arc::clone)
        };
        if let Some(arc) = entry_opt {
            let mut g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            g.process.clear_many(aids);
        }
    }

    /// Resolve Process/Prefix `targets` against `view_id` owned by
    /// `session`, optionally clearing consumed process marks.
    pub(crate) fn resolve_targets_for_view(
        &self,
        view_id: u64,
        session: &str,
        targets: &TargetsWire,
        clear_process: bool,
    ) -> Result<(i64, Vec<u32>), (RpcErrorCode, String)> {
        let Some(arc) = self.get_owned(view_id, session) else {
            return Err((
                RpcErrorCode::StaleView,
                format!("view {view_id} is closed or invalid"),
            ));
        };
        let mut g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(snap) = g.ring.current_arc() else {
            return Err((
                RpcErrorCode::StaleView,
                format!("view {view_id} has no active snapshot"),
            ));
        };
        let (aids, used_proc) =
            resolve_wire_targets(&snap, targets, &g.process, false);
        if clear_process && used_proc {
            g.process.consume();
        } else if clear_process {
            g.process.clear_many(&aids);
        }
        Ok((g.group_id.get(), aids))
    }

    /// Collect unfetched real article IDs from the snapshot of
    /// `view_id` (optionally restricted to `MFLAG_DOWNLOADABLE`).
    pub(crate) fn view_unfetched_aids(
        &self,
        view_id: u64,
        session: &str,
        downloadable_only: bool,
    ) -> Result<(i64, Vec<u32>), (RpcErrorCode, String)> {
        let Some(arc) = self.get_owned(view_id, session) else {
            return Err((
                RpcErrorCode::StaleView,
                format!("view {view_id} is closed or invalid"),
            ));
        };
        let g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(snap) = g.ring.current_arc() else {
            return Err((
                RpcErrorCode::StaleView,
                format!("view {view_id} has no active snapshot"),
            ));
        };
        let mut out = Vec::new();
        for (idx, e) in snap.entries().iter().enumerate() {
            if e.artnum == 0 {
                continue;
            }
            let mf = snap.mflags_at(idx);
            if (mf & (MFLAG_FETCHED | MFLAG_PERSISTENT)) != 0 {
                continue;
            }
            if downloadable_only && (mf & MFLAG_DOWNLOADABLE) == 0 {
                continue;
            }
            out.push(e.aid);
        }
        Ok((g.group_id.get(), out))
    }

    /// Apply ephemeral selection marks in memory for `view_id` and
    /// return `(mflags, unread_count)`.
    pub(crate) fn apply_article_selected_ephemeral(
        &self,
        view_id: u64,
        session: &str,
        aid: u32,
    ) -> Option<(u16, i64)> {
        let arc = self.get_owned(view_id, session)?;
        let g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut mf = g.apply_selected_ephemeral_all(aid)?;
        if g.process.is_marked(aid) {
            mf |= MFLAG_PROCESSABLE;
        }
        let unread = g
            .ring
            .current_snapshot()
            .map_or(0, |s| s.unread_count() as i64);
        Some((mf, unread))
    }

    /// Clear `MFLAG_UNSEEN` (and `MFLAG_UNREAD` when `marked_read`)
    /// in every live view targeting `gid`.
    pub(crate) fn apply_article_selected_for_group(
        &self,
        gid: GroupId,
        aid: u32,
        marked_read: bool,
    ) {
        let clear = if marked_read {
            MFLAG_UNREAD | MFLAG_UNSEEN
        } else {
            MFLAG_UNSEEN
        };
        let handles: Vec<Arc<StdMutex<ViewEntry>>> = {
            let map = match self.views.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            map.values().map(Arc::clone).collect()
        };
        for arc in handles {
            let g = match arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if g.group_id == gid {
                g.apply_mflags_bits_all(&[aid], 0, clear);
            }
        }
    }

    /// Return current live `mflags` (including session process bit)
    /// for `aid` inside an owned view.
    pub(crate) fn mflags_for_aid(
        &self,
        view_id: u64,
        session: &str,
        aid: u32,
    ) -> Option<u16> {
        let arc = self.get_owned(view_id, session)?;
        let g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut mf =
            g.ring.current_snapshot()?.mflags_for_aid(aid)?;
        if g.process.is_marked(aid) {
            mf |= MFLAG_PROCESSABLE;
        } else {
            mf &= !MFLAG_PROCESSABLE;
        }
        Some(mf)
    }

    /// Record session-referred `aids` on an owned view and return a
    /// [`RebuildSpec`] for constructing the next snapshot.
    pub(crate) fn record_referred_aids(
        &self,
        view_id: u64,
        session: &str,
        aids: &[u32],
    ) -> Option<RebuildSpec> {
        let arc = self.get_owned(view_id, session)?;
        let mut g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        for &aid in aids {
            if aid > 0 {
                g.referred_aids.insert(aid);
            }
        }
        let prev_snap = g.ring.current_arc()?;
        let prev_ver = g.ring.current_version();
        Some(RebuildSpec {
            view_id: g.id,
            group_id: g.group_id,
            mode: g.mode,
            sort: g.default_sort,
            active_sort: g.active_sort.clone(),
            filter: g.filter,
            collapsed_roots: HashSet::new(),
            referred_aids: g.referred_aids.clone(),
            prev_snap,
            prev_ver,
        })
    }

    /// Push a rebuilt snapshot onto `view_id` unconditionally (used
    /// after session referral updates `referred_aids`), assigning a
    /// strictly increasing snapshot version under the view lock.
    pub(crate) fn push_referred_snapshot(
        &self,
        view_id: u64,
        session: &str,
        mut next_snap: ThreadSnapshot,
        next_slab: Option<Arc<HeaderSlab>>,
    ) -> Option<u64> {
        let arc = self.get_owned(view_id, session)?;
        let mut g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let ver = g.ring.current_version().saturating_add(1);
        next_snap.snap = ver;
        let next_arc = Arc::new(next_snap);
        g.base_snap = Arc::clone(&next_arc);
        g.base_sort_gen = g.sort_gen;
        g.crossposts = None;
        if next_slab.is_some() {
            g.header_slab = next_slab;
        }
        let uncollapsed = if g.limit_stack.is_empty() {
            Arc::clone(&next_arc)
        } else {
            // Keep active limited entries plus referred articles.
            let prev_un = Arc::clone(&g.uncollapsed_snap);
            let keep: Vec<bool> = next_arc
                .entries()
                .iter()
                .map(|e| {
                    prev_un
                        .index_of(Aid::new(i64::from(e.aid)))
                        .is_some()
                        || g.referred_aids.contains(&e.aid)
                })
                .collect();
            Arc::new(next_arc.derive_subset(
                ver,
                &keep,
                &HashSet::new(),
            ))
        };
        g.uncollapsed_snap = Arc::clone(&uncollapsed);
        let visible = visible_from_uncollapsed(
            &uncollapsed,
            ver,
            g.mode,
            &g.collapsed_aids,
        );
        g.ring.push_with_version(ver, visible);
        Some(ver)
    }

    #[cfg(test)]
    fn count(&self) -> usize {
        let map = match self.views.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        map.len()
    }
}

const fn map_mode(mode: ViewModeWire) -> ViewMode {
    match mode {
        ViewModeWire::Threaded => ViewMode::Threaded,
        ViewModeWire::Flat => ViewMode::Flat,
    }
}

const fn map_mode_wire(mode: ViewMode) -> ViewModeWire {
    match mode {
        ViewMode::Threaded => ViewModeWire::Threaded,
        ViewMode::Flat => ViewModeWire::Flat,
    }
}

fn visible_from_uncollapsed(
    uncollapsed: &Arc<ThreadSnapshot>,
    next_ver: u64,
    mode: ViewMode,
    collapsed_aids: &HashSet<u32>,
) -> Arc<ThreadSnapshot> {
    if mode == ViewMode::Flat || collapsed_aids.is_empty() {
        Arc::clone(uncollapsed)
    } else {
        Arc::new(uncollapsed.apply_collapse(next_ver, collapsed_aids))
    }
}

const fn map_sort(sort: ViewSortWire) -> SortOrder {
    match sort {
        ViewSortWire::Activity => SortOrder::Activity,
        ViewSortWire::Date => SortOrder::Date,
        ViewSortWire::Artnum => SortOrder::Artnum,
    }
}

const fn map_anchor_at(at: ViewAnchorAtWire) -> WindowAnchorPos {
    match at {
        ViewAnchorAtWire::FirstUnread => WindowAnchorPos::UnreadFirst,
        ViewAnchorAtWire::First => WindowAnchorPos::First,
        ViewAnchorAtWire::Last => WindowAnchorPos::Last,
    }
}

fn resolve_view_target_group(
    state: &ServerState,
    params: &ViewOpenParams,
) -> Result<GroupViewMeta, (RpcErrorCode, String)> {
    let reader = open_or_init_reader(&state.meta_db_file)?;
    let gid = if let Some(raw_gid) = params.group {
        GroupId::new(raw_gid)
    } else if let Some(ref gname) = params.group_name {
        let gname = gname.trim();
        if gname.is_empty() {
            return Err((
                RpcErrorCode::InvalidParams,
                "group_name must not be empty".to_owned(),
            ));
        }
        let srv = if let Some(sid) = params.server_id {
            reader.server_by_id(ServerId::new(sid))
        } else if let Some(ref sname) = params.server {
            reader.server_by_name(sname.trim())
        } else {
            return Err((
                RpcErrorCode::InvalidParams,
                "server or server_id is required with group_name"
                    .to_owned(),
            ));
        }
        .map_err(map_store_err)?
        .ok_or_else(|| {
            (RpcErrorCode::NotFound, "server not found".to_owned())
        })?;
        let sid = ServerId::new(srv.id);
        if let Some(existing) = reader
            .resolve_group_on_server(gname, Some(&srv.name))
            .map_err(map_store_err)?
        {
            existing
        } else {
            with_writer_sync(
                &state.writer,
                &state.meta_db_file,
                |w| {
                    let g = w.ensure_group(sid, gname, 0)?;
                    let _ = w.set_group_level(g, LEVEL_ZOMBIE)?;
                    Ok(g)
                },
            )?
        }
    } else {
        return Err((
            RpcErrorCode::InvalidParams,
            "view.open requires group or (server, group_name)"
                .to_owned(),
        ));
    };

    reader
        .group_view_meta(gid)
        .map_err(map_store_err)?
        .ok_or_else(|| {
            (
                RpcErrorCode::NotFound,
                format!("group {} not found", gid.get()),
            )
        })
}

/// Handle `view.open`.
pub(crate) async fn handle_view_open(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: ViewOpenParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.open params: {err}"),
                );
            }
        };

    let mode = map_mode(params.mode);
    let sort = map_sort(params.sort);
    let filter = SnapshotFilter {
        include_read: params.all,
        limit_count: params.last,
        include_all_ticked: params.include_ticked,
        include_all_dormant: params.include_dormant,
    };

    enum BuiltViewKind {
        Group {
            target: GroupViewMeta,
            snap: Box<ThreadSnapshot>,
            slab: Box<HeaderSlab>,
        },
        SavedSearch {
            target: GroupViewMeta,
            built: Box<BuiltSearchView>,
        },
    }

    let st = Arc::clone(state);
    let p_clone = params.clone();
    let built = tokio::task::spawn_blocking(move || {
        let target = resolve_view_target_group(&st, &p_clone)?;
        if target.group_kind == GroupKind::Search.as_i64() {
            let Some(spec) = parse_saved_search_params(
                target.group_params.as_deref(),
            ) else {
                return Err((
                    RpcErrorCode::InvalidParams,
                    format!(
                        "search group '{}' has no query parameters",
                        target.group_name
                    ),
                ));
            };
            let built_search =
                execute_and_build_search_view_blocking(
                    &st,
                    target.group_id,
                    &spec.q,
                    &spec.scope,
                    spec.limit,
                    mode,
                    sort,
                )?;
            return Ok(BuiltViewKind::SavedSearch {
                target,
                built: Box::new(built_search),
            });
        }
        let reader = open_or_init_reader(&st.meta_db_file)?;
        let empty = HashSet::new();
        let (snap, slab) = ThreadSnapshot::build_with_headers(
            &reader,
            &SnapshotSpec {
                group_id: target.group_id,
                snap: 1,
                mode,
                sort,
                collapsed_roots: &empty,
                filter,
                extra_aids: &empty,
            },
        )
        .map_err(|e| {
            (
                RpcErrorCode::StoreError,
                format!("failed building snapshot: {e}"),
            )
        })?;
        Ok::<_, (RpcErrorCode, String)>(BuiltViewKind::Group {
            target,
            snap: Box::new(snap),
            slab: Box::new(slab),
        })
    })
    .await;

    match built {
        Ok(Ok(BuiltViewKind::SavedSearch { target, built })) => {
            let BuiltSearchView {
                snap,
                slab,
                meta,
                outcome,
            } = *built;
            let total = snap.len();
            let unread = snap.unread_count();
            let unseen = snap.unseen_count();
            let q = meta.query.clone();
            let sc = meta.scope.clone();
            let view_id = state.views.insert_search(
                session.to_owned(),
                target.group_id,
                mode,
                sort,
                params.ephemeral,
                snap,
                Some(Arc::new(slab)),
                meta,
            );
            let res = ViewOpenResult {
                view: view_id,
                snap: 1,
                gid: target.group_id.get(),
                group: target.group_name,
                server: target.server_name,
                total,
                unread,
                unseen,
                ephemeral: params.ephemeral,
                cols: SUMMARY_COLS
                    .iter()
                    .map(|&s| s.to_owned())
                    .collect(),
                job: None,
                search_query: Some(q),
                search_scope: Some(sc),
                partial: outcome.partial,
                unindexed: outcome.unindexed,
            };
            response_frame(id, &res, Vec::new())
        }
        Ok(Ok(BuiltViewKind::Group { target, snap, slab })) => {
            let total = snap.len();
            let unread = snap.unread_count();
            let unseen = snap.unseen_count();
            let view_id = state.views.insert(
                session.to_owned(),
                target.group_id,
                mode,
                sort,
                filter,
                params.ephemeral,
                *snap,
                Some(Arc::new(*slab)),
            );

            // Zero-cache remote NNTP group (e.g. Browse RET or G M):
            // dispatch a non-blocking singleflight sync so
            // `view.grew` populates the view as headers arrive.
            let job = if params.auto_sync
                && target.ov_high == 0
                && total == 0
                && target.server_kind == "nntp"
                && !state.is_server_network_blocked(
                    target.server_id.get(),
                    target.server_state,
                ) {
                submit_single_group_sync(state, &target)
            } else {
                None
            };

            let res = ViewOpenResult {
                view: view_id,
                snap: 1,
                gid: target.group_id.get(),
                group: target.group_name,
                server: target.server_name,
                total,
                unread,
                unseen,
                ephemeral: params.ephemeral,
                cols: SUMMARY_COLS
                    .iter()
                    .map(|&s| s.to_owned())
                    .collect(),
                job,
                search_query: None,
                search_scope: None,
                partial: false,
                unindexed: 0,
            };
            response_frame(id, &res, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("view.open task failed: {err}"),
        ),
    }
}

fn submit_single_group_sync(
    state: &Arc<ServerState>,
    target: &GroupViewMeta,
) -> Option<u64> {
    let resolved = state
        .nntp
        .resolve_nntp_server(
            &target.server_name,
            Some(&target.server_config),
        )
        .ok()?;
    let pool = state.nntp.pool_for(&resolved);
    let mut cfg = SyncConfig::from_resolved(&resolved, Some(pool));
    cfg.group = Some(target.group_name.clone());
    cfg.max_conns = cfg.max_conns.min(2);

    let st = Arc::clone(state);
    let sid = target.server_id.get();
    let gid = target.group_id;
    let sname = target.server_name.clone();
    let gname = target.group_name.clone();
    let events = Arc::clone(&state.events);
    let job = state.jobs.submit_singleflight(
        sid,
        ServerJobKind::SyncOverview,
        Some(gname.clone()),
        events,
        move |job_id| async move {
            let lock = st.jobs.server_sync_lock(sid);
            let _guard = lock.lock().await;
            let writer = match st.shared_writer().await {
                Ok(w) => w,
                Err(err) => {
                    st.set_server_runtime_state(
                        sid,
                        "error",
                        Some(err.clone()),
                    );
                    return Err(err);
                }
            };
            match sync_nntp_overviews(&writer, &st.reader_pool, &cfg)
                .await
            {
                Ok(rep) => {
                    st.set_server_runtime_state(sid, "opened", None);
                    st.events.emit_sync_progress(
                        nnus_proto::SyncProgressEvent {
                            server: sname,
                            group: gname,
                            phase: "overview".to_owned(),
                            done: 1,
                            total: 1,
                        },
                        true,
                    );
                    emit_counts_for_groups(&st, &[gid.get()], true)
                        .await;
                    notify_group_updated(&st, gid).await;
                    st.notify_index_dirty();
                    Ok(Some(rep.rows_downloaded as u64))
                }
                Err(err) => {
                    warn!(
                        job = job_id,
                        group = %gname,
                        error = %err,
                        "on-demand view sync failed"
                    );
                    st.set_server_runtime_state(
                        sid,
                        "error",
                        Some(err.to_string()),
                    );
                    Err(err.to_string())
                }
            }
        },
    );
    Some(job)
}

/// Handle `view.window`.
pub(crate) async fn handle_view_window(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: ViewWindowParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.window params: {err}"),
                );
            }
        };

    let Some(entry_arc) = state.views.get_owned(params.view, session)
    else {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} is closed or invalid", params.view),
        );
    };

    let (snap_res, proc_bm, origins_map) = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        (
            g.ring.get_arc(params.snap),
            g.process.bitmap().clone(),
            g.search.as_ref().map(|m| m.origins.clone()),
        )
    };
    let snap = match snap_res {
        Ok(s) => s,
        Err(ThreadError::SnapExpired { requested, current }) => {
            return error_frame_with_data(
                Some(id),
                RpcErrorCode::SnapExpired,
                format!(
                    "snapshot {requested} expired (current {current})"
                ),
                Some(json!({
                    "requested": requested,
                    "current_snap": current,
                })),
            );
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                err.to_string(),
            );
        }
    };

    let anchor = if let Some(artnum) = params.artnum {
        let Some(found) = snap.aid_for_artnum(artnum) else {
            return error_frame(
                Some(id),
                RpcErrorCode::NotFound,
                format!("article #{artnum} is not in current view"),
            );
        };
        Some(found)
    } else {
        params.anchor.map(Aid::new)
    };

    let at = map_anchor_at(params.at);
    let prev_index = params.prev_index;
    let before = params.before.min(MAX_WINDOW_SPAN);
    let after = params.after.min(MAX_WINDOW_SPAN);
    let db_path = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);

    let req_snap = params.snap;
    let sliced = tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db_path, |reader| {
            snap.slice_window_with_spec(
                reader,
                &WindowSliceSpec {
                    snap_ver: req_snap,
                    anchor,
                    at,
                    prev_index,
                    before,
                    after,
                    process: Some(&proc_bm),
                },
            )
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("window slice failed: {e}"),
                )
            })
        })
    })
    .await;

    match sliced {
        Ok(Ok(mut slice)) => {
            for row in &mut slice.rows {
                row.subject = nnus_mime::decode_rfc2047_header(
                    std::mem::take(&mut row.subject),
                );
                row.author = nnus_mime::decode_rfc2047_header(
                    std::mem::take(&mut row.author),
                );
            }
            let mut wire = slice.to_wire_json();
            if let Some(ref omap) = origins_map {
                wire.origins = Some(
                    slice
                        .rows
                        .iter()
                        .map(|r| {
                            omap.get(&r.entry.aid).map(|o| {
                                (
                                    o.group_id.get(),
                                    o.group_name.clone(),
                                    o.artnum,
                                )
                            })
                        })
                        .collect(),
                );
            }
            response_frame(id, &wire, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("view.window task failed: {err}"),
        ),
    }
}

/// Handle `view.next`.
pub(crate) async fn handle_view_next(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: ViewNextParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.next params: {err}"),
                );
            }
        };

    let Some(entry_arc) = state.views.get_owned(params.view, session)
    else {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} is closed or invalid", params.view),
        );
    };

    let snap_res = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        match params.snap {
            Some(v) => g.ring.get_arc(v),
            None => {
                g.ring.current_arc().ok_or(ThreadError::SnapExpired {
                    requested: 0,
                    current: 0,
                })
            }
        }
    };
    let snap = match snap_res {
        Ok(s) => s,
        Err(ThreadError::SnapExpired { requested, current }) => {
            return error_frame_with_data(
                Some(id),
                RpcErrorCode::SnapExpired,
                format!(
                    "snapshot {requested} expired (current {current})"
                ),
                Some(json!({
                    "requested": requested,
                    "current_snap": current,
                })),
            );
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                err.to_string(),
            );
        }
    };

    let from_idx =
        params.from.and_then(|a| snap.index_of(Aid::new(a)));
    let dir = if params.dir < 0 {
        NavDir::Backward
    } else {
        NavDir::Forward
    };
    let count = params.n.max(1);

    let hit_idx = if params.pred == ViewNextPredWire::Subject {
        let Some(anchor_aid) = params
            .from
            .or_else(|| snap.entry_at(0).map(|e| i64::from(e.aid)))
        else {
            return response_frame(
                id,
                &ViewNextResult {
                    aid: None,
                    index: None,
                    wrapped: false,
                },
                Vec::new(),
            );
        };
        let db_path = state.meta_db_file.clone();
        let snap_for_q = Arc::clone(&snap);
        let q = tokio::task::spawn_blocking(move || {
            find_same_subject_step(
                &db_path,
                &snap_for_q,
                anchor_aid,
                from_idx,
                dir,
                count,
            )
        })
        .await;
        match q {
            Ok(Ok(idx)) => idx,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("view.next task failed: {err}"),
                );
            }
        }
    } else {
        let pred = match params.pred {
            ViewNextPredWire::Unread => SnapshotNavPred::Unread,
            ViewNextPredWire::Any => SnapshotNavPred::Any,
            ViewNextPredWire::Unseen => SnapshotNavPred::Unseen,
            ViewNextPredWire::Best => SnapshotNavPred::Best,
            ViewNextPredWire::FirstUnread => {
                SnapshotNavPred::FirstUnread
            }
            ViewNextPredWire::Subject => SnapshotNavPred::Unread,
        };
        view_step_snapshot(&snap, from_idx, dir, pred, count, None)
    };

    let aid = hit_idx
        .and_then(|i| snap.entry_at(i))
        .map(|e| i64::from(e.aid));
    let res = ViewNextResult {
        aid,
        index: hit_idx,
        wrapped: false,
    };
    response_frame(id, &res, Vec::new())
}

fn find_same_subject_step(
    db_path: &Path,
    snap: &ThreadSnapshot,
    anchor_aid: i64,
    from_idx: Option<usize>,
    dir: NavDir,
    count: usize,
) -> Result<Option<usize>, (RpcErrorCode, String)> {
    let reader = open_or_init_reader(db_path)?;
    let (target_hash, aids) = reader
        .same_subject_aids(snap.group_id, snap.epoch, anchor_aid)
        .map_err(map_store_err)?;
    let Some(sh) = target_hash else {
        return Ok(None);
    };
    let matching_aids: HashSet<u32> = aids.into_iter().collect();
    let hashes: Vec<Option<i64>> = snap
        .entries()
        .iter()
        .map(|e| matching_aids.contains(&e.aid).then_some(sh))
        .collect();
    Ok(view_step(
        snap.entries(),
        from_idx,
        dir,
        SnapshotNavPred::SameSubject(sh),
        count,
        Some(&hashes),
    ))
}

/// Handle `view.close`.
pub(crate) async fn handle_view_close(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: ViewCloseParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.close params: {err}"),
                );
            }
        };

    let Some(entry_arc) =
        state.views.remove_owned(params.view, session)
    else {
        return response_frame(
            id,
            &ViewCloseResult {
                closed: false,
                seen_merged: 0,
            },
            Vec::new(),
        );
    };

    let merge_payload = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if params.merge_seen && !g.ephemeral && g.search.is_none() {
            Some((
                g.group_id,
                g.uncollapsed_snap.seen_artnums_bitmap(),
            ))
        } else {
            None
        }
    };

    let seen_merged = if let Some((gid, seen_bm)) = merge_payload {
        if seen_bm.is_empty() {
            0
        } else {
            let st = Arc::clone(state);
            let res = tokio::task::spawn_blocking(move || {
                with_writer_sync(&st.writer, &st.meta_db_file, |w| {
                    w.merge_seen_bitmap(gid, seen_bm)
                })
            })
            .await;
            match res {
                Ok(Ok(n)) => n,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("view.close merge failed: {err}"),
                    );
                }
            }
        }
    } else {
        0
    };

    response_frame(
        id,
        &ViewCloseResult {
            closed: true,
            seen_merged,
        },
        Vec::new(),
    )
}

const fn map_mark_op(op: MarkOpWire) -> MarkAction {
    match op {
        MarkOpWire::Read => MarkAction::Read,
        MarkOpWire::Unread => MarkAction::Unread,
        MarkOpWire::Clear => MarkAction::Clear,
        MarkOpWire::Tick => MarkAction::Tick,
        MarkOpWire::Untick => MarkAction::Untick,
        MarkOpWire::Dormant => MarkAction::Dormant,
        MarkOpWire::Undormant => MarkAction::Undormant,
        MarkOpWire::Expirable => MarkAction::Expirable,
        MarkOpWire::Unexpirable => MarkAction::Unexpirable,
        MarkOpWire::Killed => MarkAction::Killed,
        MarkOpWire::Unkilled => MarkAction::Unkilled,
        MarkOpWire::Replied => MarkAction::Replied,
        MarkOpWire::Unreplied => MarkAction::Unreplied,
        MarkOpWire::Forwarded => MarkAction::Forwarded,
        MarkOpWire::Unforwarded => MarkAction::Unforwarded,
        MarkOpWire::Saved => MarkAction::Saved,
        MarkOpWire::Unsaved => MarkAction::Unsaved,
        MarkOpWire::Seen => MarkAction::Seen,
        MarkOpWire::Unseen => MarkAction::Unseen,
        MarkOpWire::Downloadable => MarkAction::Downloadable,
        MarkOpWire::Undownloadable => MarkAction::Undownloadable,
    }
}

const fn map_match_field(
    field: ViewProcessFieldWire,
) -> SnapshotMatchField {
    match field {
        ViewProcessFieldWire::Subject => SnapshotMatchField::Subject,
        ViewProcessFieldWire::Author => SnapshotMatchField::Author,
        ViewProcessFieldWire::Date => SnapshotMatchField::Date,
        ViewProcessFieldWire::Lines => SnapshotMatchField::Lines,
        ViewProcessFieldWire::Artnum => SnapshotMatchField::Artnum,
        ViewProcessFieldWire::Mid => SnapshotMatchField::Mid,
        ViewProcessFieldWire::Any => SnapshotMatchField::Any,
    }
}

/// Resolve wire `targets` in snapshot order following Gnus
/// `Process/Prefix` precedence:
/// `aids` > `n` > `region` > `process` > `current`.
///
/// Returns `(resolved_aids, used_process_set)`.
fn resolve_wire_targets(
    snap: &ThreadSnapshot,
    targets: &TargetsWire,
    process: &ProcessMarkState,
    region_unread_only: bool,
) -> (Vec<u32>, bool) {
    if let Some(ref raw_aids) = targets.aids {
        let mut out = Vec::with_capacity(raw_aids.len());
        for &a in raw_aids {
            if let Ok(a32) = u32::try_from(a) {
                out.push(a32);
            }
        }
        return (out, false);
    }

    let cursor_idx =
        targets.current.and_then(|a| snap.index_of(Aid::new(a)));

    if let Some(n) = targets.n {
        let aids = resolve_targets(
            snap.entries(),
            cursor_idx,
            TargetIntent::Count(n),
            process,
        );
        return (filter_real_aids(snap, aids), false);
    }

    if let Some([a1, a2]) = targets.region {
        let idx1 = snap.index_of(Aid::new(a1));
        let idx2 = snap.index_of(Aid::new(a2));
        if let (Some(i1), Some(i2)) = (idx1, idx2) {
            if region_unread_only {
                return (snap.span_aids(i1, i2, true), false);
            }
            let aids = resolve_targets(
                snap.entries(),
                cursor_idx,
                TargetIntent::Region {
                    start_idx: i1,
                    end_idx: i2,
                },
                process,
            );
            return (filter_real_aids(snap, aids), false);
        }
        return (Vec::new(), false);
    }

    if targets.process && !process.is_empty() {
        let aids = process.ordered_in_entries(snap.entries());
        return (filter_real_aids(snap, aids), true);
    }

    if let Some(idx) = cursor_idx {
        let e = snap.entries()[idx];
        if e.artnum > 0 {
            return (vec![e.aid], false);
        }
    }
    (Vec::new(), false)
}

fn filter_real_aids(
    snap: &ThreadSnapshot,
    aids: Vec<u32>,
) -> Vec<u32> {
    aids.into_iter()
        .filter(|&a| {
            snap.index_of(Aid::new(i64::from(a)))
                .and_then(|idx| snap.entry_at(idx))
                .is_some_and(|e| e.artnum > 0)
        })
        .collect()
}

fn to_i64_vec(aids: &[u32]) -> Vec<i64> {
    aids.iter().map(|&a| i64::from(a)).collect()
}

/// Handle `view.process` (session-only `#` / `M P *` / `T #` / `&`).
pub(crate) async fn handle_view_process(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: ViewProcessParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.process params: {err}"),
                );
            }
        };

    let Some(entry_arc) = state.views.get_owned(params.view, session)
    else {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} is closed or invalid", params.view),
        );
    };

    let (snap, slab_opt) = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(s) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (s, g.header_slab.clone())
    };

    // Header-scanning operations run on `spawn_blocking`.
    match params.op {
        ViewProcessOpWire::Regexp | ViewProcessOpWire::Match => {
            let Some(pattern) = params.pattern.clone() else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "pattern is required for regexp/match".to_owned(),
                );
            };
            let field = map_match_field(params.field);
            let db_path = state.meta_db_file.clone();
            let snap_q = Arc::clone(&snap);
            let slab_q = slab_opt.clone();
            let res = tokio::task::spawn_blocking(move || {
                let reader = open_or_init_reader(&db_path)?;
                snap_q
                    .match_field_regex_with_slab(
                        &reader,
                        slab_q.as_deref(),
                        field,
                        &pattern,
                        true,
                    )
                    .map_err(|e| match e {
                        ThreadError::InvalidArg(m) => {
                            (RpcErrorCode::InvalidParams, m)
                        }
                        other => (
                            RpcErrorCode::StoreError,
                            other.to_string(),
                        ),
                    })
            })
            .await;

            let mut hits = match res {
                Ok(Ok(v)) => v,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("view.process task failed: {err}"),
                    );
                }
            };

            let mut g = match entry_arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if params.op == ViewProcessOpWire::Match {
                if params.backward {
                    hits.reverse();
                }
                let out = ViewProcessResult {
                    count: g.process.len(),
                    resolved: to_i64_vec(&hits),
                    stack_depth: g.process.stack_depth(),
                };
                return response_frame(id, &out, Vec::new());
            }
            if params.unmark {
                g.process.clear_many(&hits);
            } else {
                g.process.set_many(&hits);
            }
            let out = ViewProcessResult {
                count: g.process.len(),
                resolved: to_i64_vec(&hits),
                stack_depth: g.process.stack_depth(),
            };
            return response_frame(id, &out, Vec::new());
        }
        ViewProcessOpWire::Series
        | ViewProcessOpWire::Sparse
        | ViewProcessOpWire::SeriesAll => {
            let seeds: Vec<u32> = {
                let g = match entry_arc.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                match params.op {
                    ViewProcessOpWire::Series => params
                        .targets
                        .current
                        .and_then(|a| u32::try_from(a).ok())
                        .into_iter()
                        .collect(),
                    ViewProcessOpWire::Sparse => {
                        g.process.ordered_in_entries(snap.entries())
                    }
                    ViewProcessOpWire::SeriesAll => Vec::new(),
                    _ => Vec::new(),
                }
            };
            if params.op == ViewProcessOpWire::Sparse
                && seeds.is_empty()
            {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "no articles marked with the process mark"
                        .to_owned(),
                );
            }
            let op = params.op;
            let db_path = state.meta_db_file.clone();
            let snap_q = Arc::clone(&snap);
            let res = tokio::task::spawn_blocking(move || {
                let reader = open_or_init_reader(&db_path)?;
                let hits = if op == ViewProcessOpWire::SeriesAll {
                    snap_q.all_series_ordered_aids(&reader)
                } else {
                    snap_q.series_aids(&reader, &seeds)
                };
                hits.map_err(|e| {
                    (RpcErrorCode::StoreError, e.to_string())
                })
            })
            .await;

            let hits = match res {
                Ok(Ok(v)) => v,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("view.process series failed: {err}"),
                    );
                }
            };

            let mut g = match entry_arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if params.op == ViewProcessOpWire::SeriesAll {
                g.process.replace(&hits);
            } else {
                g.process.set_many(&hits);
            }
            let out = ViewProcessResult {
                count: g.process.len(),
                resolved: to_i64_vec(&hits),
                stack_depth: g.process.stack_depth(),
            };
            return response_frame(id, &out, Vec::new());
        }
        _ => {}
    }

    // Pure in-memory session operations (zero SQLite I/O).
    let mut g = match entry_arc.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let resolved: Vec<u32> = match params.op {
        ViewProcessOpWire::Set => {
            let (aids, _) = resolve_wire_targets(
                &snap,
                &params.targets,
                &g.process,
                false,
            );
            g.process.set_many(&aids);
            aids
        }
        ViewProcessOpWire::Clear => {
            let (aids, _) = resolve_wire_targets(
                &snap,
                &params.targets,
                &g.process,
                false,
            );
            g.process.clear_many(&aids);
            aids
        }
        ViewProcessOpWire::Toggle => {
            let (aids, _) = resolve_wire_targets(
                &snap,
                &params.targets,
                &g.process,
                false,
            );
            g.process.toggle_many(&aids);
            aids
        }
        ViewProcessOpWire::Invert => {
            let all = snap.all_aids(false);
            g.process.invert(&all);
            g.process.ordered_in_entries(snap.entries())
        }
        ViewProcessOpWire::All => {
            let all = snap.all_aids(false);
            g.process.set_many(&all);
            all
        }
        ViewProcessOpWire::None => {
            let prev = g.process.ordered_in_entries(snap.entries());
            g.process.clear();
            prev
        }
        ViewProcessOpWire::Push => {
            g.process.push_stack();
            g.process.ordered_in_entries(snap.entries())
        }
        ViewProcessOpWire::Pop => {
            let _ = g.process.pop_stack();
            g.process.ordered_in_entries(snap.entries())
        }
        ViewProcessOpWire::Kill => {
            let prev = g.process.ordered_in_entries(snap.entries());
            g.process.kill_stack();
            prev
        }
        ViewProcessOpWire::ThreadSet => {
            let aids = params
                .targets
                .current
                .and_then(|a| u32::try_from(a).ok())
                .map_or_else(Vec::new, |a| {
                    g.uncollapsed_snap.subthread_aids(a)
                });
            g.process.set_many(&aids);
            aids
        }
        ViewProcessOpWire::ThreadClear => {
            let aids = params
                .targets
                .current
                .and_then(|a| u32::try_from(a).ok())
                .map_or_else(Vec::new, |a| {
                    g.uncollapsed_snap.subthread_aids(a)
                });
            g.process.clear_many(&aids);
            aids
        }
        ViewProcessOpWire::List => {
            let (aids, _) = resolve_wire_targets(
                &snap,
                &params.targets,
                &g.process,
                false,
            );
            aids
        }
        ViewProcessOpWire::Regexp
        | ViewProcessOpWire::Match
        | ViewProcessOpWire::Series
        | ViewProcessOpWire::Sparse
        | ViewProcessOpWire::SeriesAll => Vec::new(),
    };

    let out = ViewProcessResult {
        count: g.process.len(),
        resolved: to_i64_vec(&resolved),
        stack_depth: g.process.stack_depth(),
    };
    response_frame(id, &out, Vec::new())
}

/// Handle `marks.apply` (transactional user mark mutation, Xref
/// propagation, Process/Prefix consumption, and live `mflags` sync).
pub(crate) async fn handle_marks_apply(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: MarksApplyParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid marks.apply params: {err}"),
                );
            }
        };

    let action = map_mark_op(params.op);
    let view_id_opt = params.view.or(params.targets.view);

    let (gid, entry_opt, resolved_aids, consumed_process) =
        if let Some(vid) = view_id_opt {
            let Some(entry_arc) = state.views.get_owned(vid, session)
            else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StaleView,
                    format!("view {vid} is closed or invalid"),
                );
            };
            let (gid, snap, resolved, used_proc) = {
                let g = match entry_arc.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                let Some(s) = g.ring.current_arc() else {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::StaleView,
                        format!("view {vid} has no active snapshot"),
                    );
                };
                let (aids, used_proc) = match params.scope {
                    None => resolve_wire_targets(
                        &s,
                        &params.targets,
                        &g.process,
                        params.unread_only
                            && !params.include_protected,
                    ),
                    Some(MarkScopeWire::Thread) => {
                        let a = params
                            .targets
                            .current
                            .and_then(|x| u32::try_from(x).ok())
                            .map_or_else(Vec::new, |x| {
                                g.uncollapsed_snap.subthread_aids(x)
                            });
                        (a, false)
                    }
                    Some(MarkScopeWire::FromHere) => {
                        let a = params
                            .targets
                            .current
                            .and_then(|x| u32::try_from(x).ok())
                            .map_or_else(Vec::new, |x| {
                                s.range_aids_from(
                                    x,
                                    !params.include_protected,
                                )
                            });
                        (a, false)
                    }
                    Some(MarkScopeWire::ToHere) => {
                        let a = params
                            .targets
                            .current
                            .and_then(|x| u32::try_from(x).ok())
                            .map_or_else(Vec::new, |x| {
                                s.range_aids_to(
                                    x,
                                    !params.include_protected,
                                )
                            });
                        (a, false)
                    }
                    Some(MarkScopeWire::All) => {
                        (s.all_aids(false), false)
                    }
                    Some(MarkScopeWire::UnreadOnly) => {
                        (s.all_aids(true), false)
                    }
                    Some(MarkScopeWire::Excluded) => {
                        let mut out = Vec::new();
                        for (idx, e) in
                            g.base_snap.entries().iter().enumerate()
                        {
                            if e.artnum == 0 {
                                continue;
                            }
                            if g.uncollapsed_snap
                                .index_of(Aid::new(i64::from(e.aid)))
                                .is_some()
                            {
                                continue;
                            }
                            if !params.include_protected {
                                let mf = g.base_snap.mflags_at(idx);
                                let is_unread =
                                    (mf & MFLAG_UNREAD) != 0;
                                let protected = (mf
                                    & (MFLAG_TICKED | MFLAG_DORMANT))
                                    != 0;
                                if !is_unread || protected {
                                    continue;
                                }
                            }
                            out.push(e.aid);
                        }
                        (out, false)
                    }
                    Some(MarkScopeWire::Unhandled) => {
                        let mut out = Vec::new();
                        for (idx, e) in s.entries().iter().enumerate()
                        {
                            if e.artnum == 0 {
                                continue;
                            }
                            let mf = s.mflags_at(idx);
                            let is_unread = (mf & MFLAG_UNREAD) != 0;
                            let handled = (mf
                                & (MFLAG_PERSISTENT
                                    | MFLAG_FETCHED
                                    | MFLAG_DOWNLOADABLE
                                    | MFLAG_TICKED
                                    | MFLAG_DORMANT))
                                != 0;
                            if is_unread && !handled {
                                out.push(e.aid);
                            }
                        }
                        (out, false)
                    }
                    Some(MarkScopeWire::SameSubject) => {
                        (Vec::new(), false)
                    }
                };
                (g.group_id, s, aids, used_proc)
            };

            let aids = if params.scope
                == Some(MarkScopeWire::SameSubject)
            {
                let Some(anchor) = params.targets.current else {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InvalidParams,
                        "same-subject scope requires targets.current"
                            .to_owned(),
                    );
                };
                let db_path = state.meta_db_file.clone();
                let epoch = snap.epoch;
                let snap_s = Arc::clone(&snap);
                let q = tokio::task::spawn_blocking(move || {
                    let reader = open_or_init_reader(&db_path)?;
                    let (_, list) = reader
                        .same_subject_aids(gid, epoch, anchor)
                        .map_err(map_store_err)?;
                    Ok::<Vec<u32>, (RpcErrorCode, String)>(
                        filter_real_aids(&snap_s, list),
                    )
                })
                .await;
                match q {
                    Ok(Ok(v)) => v,
                    Ok(Err((code, msg))) => {
                        return error_frame(Some(id), code, msg);
                    }
                    Err(err) => {
                        return error_frame(
                            Some(id),
                            RpcErrorCode::InternalError,
                            format!(
                                "same-subject lookup failed: {err}"
                            ),
                        );
                    }
                }
            } else {
                resolved
            };
            (gid, Some(entry_arc), aids, used_proc)
        } else if let Some(raw_gid) = params.group {
            let gid = GroupId::new(raw_gid);
            let aids: Vec<u32> = params
                .targets
                .aids
                .unwrap_or_default()
                .into_iter()
                .filter_map(|a| u32::try_from(a).ok())
                .collect();
            (gid, None, aids, false)
        } else {
            return error_frame(
                Some(id),
                RpcErrorCode::InvalidParams,
                "marks.apply requires `view` or `group`".to_owned(),
            );
        };

    let search_meta = entry_opt.as_ref().and_then(|arc| {
        let g = match arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.search.clone().map(|m| (g.id, m))
    });

    if let Some((vid, meta)) = search_meta {
        let (affected_aids, xref) = match apply_marks_in_search_view(
            state,
            vid,
            &meta,
            resolved_aids,
            action,
        )
        .await
        {
            Ok(pair) => pair,
            Err((code, msg)) => {
                return error_frame(Some(id), code, msg);
            }
        };
        let (unread, process_count) =
            if let Some(ref entry_arc) = entry_opt {
                let mut g = match entry_arc.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                if consumed_process {
                    g.process.consume();
                }
                let unr = g
                    .ring
                    .current_snapshot()
                    .map_or(0, |s| s.unread_count() as i64);
                (unr, g.process.len())
            } else {
                (0, 0)
            };
        let out = MarksApplyResult {
            unread,
            resolved: to_i64_vec(&affected_aids),
            xref,
            process_count,
        };
        return response_frame(id, &out, Vec::new());
    }

    let st = Arc::clone(state);
    let batch_res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&st.writer, &st.meta_db_file, |w| {
            w.apply_mark_batch(gid, resolved_aids, action)
        })
    })
    .await;

    let res = match batch_res {
        Ok(Ok(r)) => r,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("marks.apply task failed: {err}"),
            );
        }
    };

    // Update live `mflags` across all open views for primary + Xref
    // sibling groups, and consume process set when branch `process`
    // executed.
    state.views.apply_live_mflags_for_group(
        gid,
        &res.affected_aids,
        action,
    );
    if let Some(set_read) = action.read_effect() {
        for (sib_gid, sib_aids) in &res.xref_aids {
            state.views.apply_read_bit_for_group(
                GroupId::new(*sib_gid),
                sib_aids,
                set_read,
            );
        }
    }

    let process_count = if let Some(ref entry_arc) = entry_opt {
        let mut g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if consumed_process {
            g.process.consume();
        }
        g.process.len()
    } else {
        0
    };

    let mut changed_gids = Vec::with_capacity(1 + res.xref.len());
    changed_gids.push(gid.get());
    for &(sg, _) in &res.xref {
        changed_gids.push(sg);
    }
    emit_counts_for_groups(state, &changed_gids, true).await;

    let out = MarksApplyResult {
        unread: res.unread,
        resolved: to_i64_vec(&res.affected_aids),
        xref: res.xref,
        process_count,
    };
    response_frame(id, &out, Vec::new())
}

/// Rebuild next snapshots for any open views pointing at `gid` and
/// broadcast `view.grew` events without mutating the old snapshots.
pub(crate) async fn notify_group_updated(
    state: &Arc<ServerState>,
    gid: GroupId,
) {
    let specs = state.views.specs_for_group(gid);
    if specs.is_empty() {
        return;
    }

    for spec in specs {
        let db_path = state.meta_db_file.clone();
        let prev_ver = spec.prev_ver;
        let next_ver = prev_ver.saturating_add(1);
        let prev_snap = Arc::clone(&spec.prev_snap);
        let active_sort = spec.active_sort.clone();
        let extras = spec.referred_aids.clone();
        let rebuilt = tokio::task::spawn_blocking(move || {
            let reader = StoreReader::open(&db_path).ok()?;
            let empty_c = HashSet::new();
            let (mut next, slab) =
                ThreadSnapshot::build_with_headers(
                    &reader,
                    &SnapshotSpec {
                        group_id: spec.group_id,
                        snap: next_ver,
                        mode: spec.mode,
                        sort: spec.sort,
                        collapsed_roots: &empty_c,
                        filter: spec.filter,
                        extra_aids: &extras,
                    },
                )
                .ok()?;
            if let Some(ref sspec) = active_sort {
                let res = next
                    .resort(
                        next_ver,
                        sspec,
                        Some(&slab),
                        &reader,
                        None,
                    )
                    .ok()?;
                next = res.snapshot;
            }
            let pending = next
                .entries()
                .iter()
                .filter(|e| {
                    prev_snap
                        .index_of(Aid::new(i64::from(e.aid)))
                        .is_none()
                })
                .count();
            Some((next, slab, pending))
        })
        .await;

        if let Ok(Some((next, slab, pending))) = rebuilt
            && (pending > 0 || next.len() != spec.prev_snap.len())
            && let Some(pushed_ver) = state.views.push_next_snapshot(
                spec.view_id,
                prev_ver,
                next,
                Some(Arc::new(slab)),
            )
        {
            state.events.emit_view_grew(ViewGrewEvent {
                view: spec.view_id,
                snap_next: pushed_ver,
                pending,
            });
        }
    }
}

fn format_limit_label(params: &ViewLimitPushParams) -> String {
    let neg = if params.exclude { "!" } else { "" };
    match params.op {
        ViewLimitOpWire::Subject => {
            format!(
                "{neg}/s {}",
                params.pattern.as_deref().unwrap_or("")
            )
        }
        ViewLimitOpWire::Author => {
            format!(
                "{neg}/a {}",
                params.pattern.as_deref().unwrap_or("")
            )
        }
        ViewLimitOpWire::Address => {
            format!(
                "{neg}/A {}",
                params.pattern.as_deref().unwrap_or("")
            )
        }
        ViewLimitOpWire::Recipient => {
            format!(
                "{neg}/R {}",
                params.pattern.as_deref().unwrap_or("")
            )
        }
        ViewLimitOpWire::Extra => format!(
            "{neg}/x {}:{}",
            params.header.as_deref().unwrap_or(""),
            params.pattern.as_deref().unwrap_or("")
        ),
        ViewLimitOpWire::Unread => {
            if params.strict {
                "strict /u".to_owned()
            } else {
                "/u".to_owned()
            }
        }
        ViewLimitOpWire::Marks => {
            format!(
                "{neg}/m {}",
                params.marks.as_deref().unwrap_or("")
            )
        }
        ViewLimitOpWire::Age => {
            let d = params.days.unwrap_or(1);
            if params.younger {
                format!("/t <{d}d")
            } else {
                format!("/t >={d}d")
            }
        }
        ViewLimitOpWire::Articles => "/n".to_owned(),
        ViewLimitOpWire::Unseen => "/.".to_owned(),
        ViewLimitOpWire::Replied => format!("{neg}/r"),
        ViewLimitOpWire::Singletons => format!("{neg}/S"),
        ViewLimitOpWire::ExcludeDormant => "/d".to_owned(),
        ViewLimitOpWire::IncludeDormant => "/D".to_owned(),
        ViewLimitOpWire::ExcludeChildlessDormant => "/c".to_owned(),
        ViewLimitOpWire::IncludeThread => {
            if params.thread_only {
                "!/T".to_owned()
            } else {
                "/T".to_owned()
            }
        }
        ViewLimitOpWire::DisplayPredicate => "/p".to_owned(),
        ViewLimitOpWire::InsertOld => "/o".to_owned(),
        ViewLimitOpWire::InsertNew => "/N".to_owned(),
        ViewLimitOpWire::Persistent => "/*".to_owned(),
        ViewLimitOpWire::IncludePersistent => "Yc".to_owned(),
        ViewLimitOpWire::Body => {
            format!(
                "{neg}/b {}",
                params.pattern.as_deref().unwrap_or("")
            )
        }
        ViewLimitOpWire::Headers => {
            format!(
                "{neg}/h {}",
                params.pattern.as_deref().unwrap_or("")
            )
        }
    }
}

fn utc_midnight_cutoff(days: i64) -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    let today_midnight = now - now.rem_euclid(86_400);
    today_midnight
        .saturating_sub(days.saturating_sub(1).saturating_mul(86_400))
}

fn unchanged_limit_result(
    snap: &ThreadSnapshot,
    snap_ver: u64,
    depth: usize,
    label: String,
    process_count: u64,
) -> ViewLimitResult {
    ViewLimitResult {
        snap: snap_ver,
        total: snap.len(),
        unread: snap.unread_count(),
        unseen: snap.unseen_count(),
        removed: 0,
        depth,
        label,
        unknown: 0,
        process_count,
        prompt_needed: false,
        available: 0,
        changed: false,
        job: None,
        partial: false,
        unindexed: 0,
    }
}

/// Handle `view.limit.push` (all Summary `/` narrowing and widening
/// operations).
pub(crate) async fn handle_view_limit_push(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: ViewLimitPushParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.limit.push params: {err}"),
                );
            }
        };

    let Some(entry_arc) = state.views.get_owned(params.view, session)
    else {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} is closed or invalid", params.view),
        );
    };

    match params.op {
        ViewLimitOpWire::InsertOld => {
            return handle_limit_insert_old(
                id, &params, &entry_arc, state,
            )
            .await;
        }
        ViewLimitOpWire::InsertNew => {
            return handle_limit_insert_new(
                id, &params, &entry_arc, state,
            )
            .await;
        }
        ViewLimitOpWire::Persistent => {
            return handle_limit_persistent(
                id, &params, &entry_arc, state, false,
            )
            .await;
        }
        ViewLimitOpWire::IncludePersistent => {
            return handle_limit_persistent(
                id, &params, &entry_arc, state, true,
            )
            .await;
        }
        ViewLimitOpWire::Body | ViewLimitOpWire::Headers => {
            return handle_limit_index_search(
                id, &params, &entry_arc, state,
            )
            .await;
        }
        _ => {}
    }

    let (
        gid,
        cur_snap,
        cur_ver,
        base_snap,
        vis_prev_total,
        slab_opt,
        proc_clone,
        depth,
        top_label,
    ) = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(vis) = g.ring.current_snapshot() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (
            g.group_id,
            Arc::clone(&g.uncollapsed_snap),
            g.ring.current_version(),
            Arc::clone(&g.base_snap),
            vis.len(),
            g.header_slab.clone(),
            g.process.clone(),
            g.limit_stack.len(),
            g.limit_stack
                .last()
                .map(|f| f.label.clone())
                .unwrap_or_default(),
        )
    };

    let prev_total = vis_prev_total;
    let next_ver = cur_ver.saturating_add(1);
    let label = format_limit_label(&params);
    let empty_collapsed: HashSet<u32> = HashSet::new();

    // Empty regexp patterns are a no-op matching Gnus.
    if matches!(
        params.op,
        ViewLimitOpWire::Subject
            | ViewLimitOpWire::Author
            | ViewLimitOpWire::Address
            | ViewLimitOpWire::Recipient
            | ViewLimitOpWire::Extra
    ) {
        let pat = params.pattern.as_deref().unwrap_or("");
        if pat.is_empty() {
            let res = unchanged_limit_result(
                &cur_snap,
                cur_ver,
                depth,
                top_label,
                proc_clone.len(),
            );
            return response_frame(id, &res, Vec::new());
        }
    }

    let op = params.op;
    let pattern = params.pattern.clone().unwrap_or_default();
    let header_name = params.header.clone().unwrap_or_default();
    let marks_str = params.marks.clone().unwrap_or_default();
    let exclude = params.exclude;
    let case_fold = params.case_fold;
    let strict = params.strict;
    let younger = params.younger;
    let days = params.days.unwrap_or(1);
    let cutoff =
        params.cutoff.unwrap_or_else(|| utc_midnight_cutoff(days));
    let targets = params.targets.clone();
    let thread_only = params.thread_only;
    let pred_override = params.predicate.clone();
    let db_path = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);

    enum EvalResult {
        Push {
            next: ThreadSnapshot,
            unknown: usize,
            consume_process: bool,
        },
        NoChange,
        Err {
            code: RpcErrorCode,
            msg: String,
            data: Option<serde_json::Value>,
        },
    }

    let computed = tokio::task::spawn_blocking(move || match op {
        ViewLimitOpWire::Subject
        | ViewLimitOpWire::Author
        | ViewLimitOpWire::Address
        | ViewLimitOpWire::Recipient
        | ViewLimitOpWire::Extra => {
            let field = match op {
                ViewLimitOpWire::Subject => HeaderLimitField::Subject,
                ViewLimitOpWire::Author => HeaderLimitField::Author,
                ViewLimitOpWire::Address => HeaderLimitField::Address,
                ViewLimitOpWire::Recipient => {
                    HeaderLimitField::Recipient
                }
                ViewLimitOpWire::Extra => {
                    if header_name.trim().is_empty() {
                        return EvalResult::Err {
                            code: RpcErrorCode::InvalidParams,
                            msg: "extra header name is required"
                                .to_owned(),
                            data: None,
                        };
                    }
                    HeaderLimitField::Extra(
                        header_name.trim().to_owned(),
                    )
                }
                _ => HeaderLimitField::Subject,
            };
            let outcome = with_reader_sync(&readers, &db_path, |r| {
                eval_header_regex_limit(
                    &cur_snap,
                    r,
                    slab_opt.as_deref(),
                    &field,
                    &pattern,
                    exclude,
                    case_fold,
                )
                .map_err(|e| match e {
                    ThreadError::InvalidArg(m) => {
                        (RpcErrorCode::InvalidParams, m)
                    }
                    other => {
                        (RpcErrorCode::StoreError, other.to_string())
                    }
                })
            });
            let out = match outcome {
                Ok(v) => v,
                Err((code, msg)) => {
                    return EvalResult::Err {
                        code,
                        msg,
                        data: None,
                    };
                }
            };
            if !exclude && out.matched == 0 {
                return EvalResult::Err {
                    code: RpcErrorCode::NotFound,
                    msg: format!(
                        "Found no matches for \"{pattern}\""
                    ),
                    data: Some(json!({ "unknown": out.unknown })),
                };
            }
            let next = cur_snap.derive_subset(
                next_ver,
                &out.keep_mask,
                &empty_collapsed,
            );
            EvalResult::Push {
                next,
                unknown: out.unknown,
                consume_process: false,
            }
        }
        ViewLimitOpWire::Unread => {
            let mask = eval_unread_limit(&cur_snap, strict);
            EvalResult::Push {
                next: cur_snap.derive_subset(
                    next_ver,
                    &mask,
                    &empty_collapsed,
                ),
                unknown: 0,
                consume_process: false,
            }
        }
        ViewLimitOpWire::Marks => {
            let mask = eval_marks_limit(
                &cur_snap,
                &proc_clone,
                &marks_str,
                exclude,
            );
            EvalResult::Push {
                next: cur_snap.derive_subset(
                    next_ver,
                    &mask,
                    &empty_collapsed,
                ),
                unknown: 0,
                consume_process: false,
            }
        }
        ViewLimitOpWire::Age => {
            let mask = eval_age_limit(&cur_snap, cutoff, younger);
            EvalResult::Push {
                next: cur_snap.derive_subset(
                    next_ver,
                    &mask,
                    &empty_collapsed,
                ),
                unknown: 0,
                consume_process: false,
            }
        }
        ViewLimitOpWire::Articles => {
            let (aids, _) = resolve_wire_targets(
                &cur_snap,
                &targets,
                &proc_clone,
                false,
            );
            let keep_set: HashSet<u32> = aids.into_iter().collect();
            let mask: Vec<bool> = cur_snap
                .entries()
                .iter()
                .map(|e| keep_set.contains(&e.aid))
                .collect();
            EvalResult::Push {
                next: cur_snap.derive_subset(
                    next_ver,
                    &mask,
                    &empty_collapsed,
                ),
                unknown: 0,
                consume_process: true,
            }
        }
        ViewLimitOpWire::Unseen => {
            let mask: Vec<bool> = (0..cur_snap.len())
                .map(|i| (cur_snap.mflags_at(i) & MFLAG_UNSEEN) != 0)
                .collect();
            EvalResult::Push {
                next: cur_snap.derive_subset(
                    next_ver,
                    &mask,
                    &empty_collapsed,
                ),
                unknown: 0,
                consume_process: false,
            }
        }
        ViewLimitOpWire::Replied => {
            let mask: Vec<bool> = (0..cur_snap.len())
                .map(|i| {
                    let hit =
                        (cur_snap.mflags_at(i) & MFLAG_REPLIED) != 0;
                    if exclude { !hit } else { hit }
                })
                .collect();
            EvalResult::Push {
                next: cur_snap.derive_subset(
                    next_ver,
                    &mask,
                    &empty_collapsed,
                ),
                unknown: 0,
                consume_process: false,
            }
        }
        ViewLimitOpWire::Singletons => {
            let mask = eval_singletons_limit(&cur_snap, exclude);
            if !mask.iter().any(|&b| b) {
                return EvalResult::NoChange;
            }
            EvalResult::Push {
                next: cur_snap.derive_subset(
                    next_ver,
                    &mask,
                    &empty_collapsed,
                ),
                unknown: 0,
                consume_process: false,
            }
        }
        ViewLimitOpWire::ExcludeDormant => {
            let mask: Vec<bool> = (0..cur_snap.len())
                .map(|i| (cur_snap.mflags_at(i) & MFLAG_DORMANT) == 0)
                .collect();
            EvalResult::Push {
                next: cur_snap.derive_subset(
                    next_ver,
                    &mask,
                    &empty_collapsed,
                ),
                unknown: 0,
                consume_process: false,
            }
        }
        ViewLimitOpWire::IncludeDormant => {
            let Some(mask) =
                eval_include_dormant(&base_snap, &cur_snap)
            else {
                return EvalResult::Err {
                    code: RpcErrorCode::NotFound,
                    msg:
                        "There are no dormant articles in this group"
                            .to_owned(),
                    data: None,
                };
            };
            EvalResult::Push {
                next: base_snap.derive_subset(
                    next_ver,
                    &mask,
                    &empty_collapsed,
                ),
                unknown: 0,
                consume_process: false,
            }
        }
        ViewLimitOpWire::ExcludeChildlessDormant => {
            let mask = eval_exclude_childless_dormant(&cur_snap);
            EvalResult::Push {
                next: cur_snap.derive_subset(
                    next_ver,
                    &mask,
                    &empty_collapsed,
                ),
                unknown: 0,
                consume_process: false,
            }
        }
        ViewLimitOpWire::IncludeThread => {
            let Some(cur_aid) =
                targets.current.and_then(|a| u32::try_from(a).ok())
            else {
                return EvalResult::Err {
                    code: RpcErrorCode::InvalidParams,
                    msg: "include-thread requires targets.current"
                        .to_owned(),
                    data: None,
                };
            };
            let res = with_reader_sync(&readers, &db_path, |r| {
                eval_include_thread(
                    &base_snap,
                    &cur_snap,
                    slab_opt.as_deref(),
                    r,
                    cur_aid,
                    thread_only,
                )
                .map_err(|e| match e {
                    ThreadError::InvalidArg(m) => {
                        (RpcErrorCode::NotFound, m)
                    }
                    other => {
                        (RpcErrorCode::StoreError, other.to_string())
                    }
                })
            });
            match res {
                Ok(mask) => EvalResult::Push {
                    next: base_snap.derive_subset(
                        next_ver,
                        &mask,
                        &empty_collapsed,
                    ),
                    unknown: 0,
                    consume_process: false,
                },
                Err((code, msg)) => EvalResult::Err {
                    code,
                    msg,
                    data: None,
                },
            }
        }
        ViewLimitOpWire::DisplayPredicate => {
            let pred_val = if let Some(p) = pred_override {
                p
            } else {
                let raw_res =
                    with_reader_sync(&readers, &db_path, |r| {
                        r.group_params(gid).map_err(map_store_err)
                    });
                let raw_opt = match raw_res {
                    Ok(v) => v,
                    Err((code, msg)) => {
                        return EvalResult::Err {
                            code,
                            msg,
                            data: None,
                        };
                    }
                };
                let parsed = raw_opt
                    .as_deref()
                    .and_then(|s| {
                        serde_json::from_str::<serde_json::Value>(s)
                            .ok()
                    })
                    .and_then(|v| v.get("display").cloned());
                let Some(p) = parsed else {
                    return EvalResult::Err {
                        code: RpcErrorCode::NotFound,
                        msg: "There is no 'display' group parameter"
                            .to_owned(),
                        data: None,
                    };
                };
                p
            };
            match eval_display_predicate(&base_snap, &pred_val) {
                Ok(mask) => EvalResult::Push {
                    next: base_snap.derive_subset(
                        next_ver,
                        &mask,
                        &empty_collapsed,
                    ),
                    unknown: 0,
                    consume_process: false,
                },
                Err(e) => EvalResult::Err {
                    code: RpcErrorCode::InvalidParams,
                    msg: e.to_string(),
                    data: None,
                },
            }
        }
        ViewLimitOpWire::InsertOld
        | ViewLimitOpWire::InsertNew
        | ViewLimitOpWire::Persistent
        | ViewLimitOpWire::IncludePersistent
        | ViewLimitOpWire::Body
        | ViewLimitOpWire::Headers => EvalResult::NoChange,
    })
    .await;

    match computed {
        Ok(EvalResult::Push {
            mut next,
            unknown,
            consume_process,
        }) => {
            let mut g = match entry_arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if g.ring.current_arc().is_none() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StaleView,
                    format!(
                        "view {} has no active snapshot",
                        params.view
                    ),
                );
            }
            if consume_process {
                g.process.consume();
            }
            let ver = g.ring.current_version().saturating_add(1);
            next.snap = ver;
            let prev_uncollapsed = Arc::clone(&g.uncollapsed_snap);
            let next_un = Arc::new(next);
            let visible = visible_from_uncollapsed(
                &next_un,
                ver,
                g.mode,
                &g.collapsed_aids,
            );
            let new_total = visible.len();
            let unread = visible.unread_count();
            let unseen = visible.unseen_count();
            let sgen = g.sort_gen;
            g.limit_stack.push(LimitFrame {
                prev_uncollapsed,
                sort_gen: sgen,
                label: label.clone(),
            });
            g.uncollapsed_snap = next_un;
            g.ring.push_with_version(ver, visible);
            let res = ViewLimitResult {
                snap: ver,
                total: new_total,
                unread,
                unseen,
                removed: prev_total as i64 - new_total as i64,
                depth: g.limit_stack.len(),
                label,
                unknown,
                process_count: g.process.len(),
                prompt_needed: false,
                available: 0,
                changed: true,
                job: None,
                partial: false,
                unindexed: 0,
            };
            response_frame(id, &res, Vec::new())
        }
        Ok(EvalResult::NoChange) => {
            let g = match entry_arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            let Some(cur) = g.ring.current_snapshot() else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StaleView,
                    format!(
                        "view {} has no active snapshot",
                        params.view
                    ),
                );
            };
            let res = unchanged_limit_result(
                cur,
                g.ring.current_version(),
                g.limit_stack.len(),
                g.limit_stack
                    .last()
                    .map(|f| f.label.clone())
                    .unwrap_or_default(),
                g.process.len(),
            );
            response_frame(id, &res, Vec::new())
        }
        Ok(EvalResult::Err { code, msg, data }) => {
            error_frame_with_data(Some(id), code, msg, data)
        }
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("view.limit.push task failed: {err}"),
        ),
    }
}

async fn handle_limit_insert_old(
    id: u64,
    params: &ViewLimitPushParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<ServerState>,
) -> RawFrame {
    let (
        gid,
        mode,
        sort,
        active_sort,
        filter,
        referred,
        base_snap,
        cur_uncollapsed,
        vis_snap,
        cur_ver,
        is_limited,
        depth,
        top_label,
        proc_count,
    ) = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(vis) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (
            g.group_id,
            g.mode,
            g.default_sort,
            g.active_sort.clone(),
            g.filter,
            g.referred_aids.clone(),
            Arc::clone(&g.base_snap),
            Arc::clone(&g.uncollapsed_snap),
            vis,
            g.ring.current_version(),
            !g.limit_stack.is_empty(),
            g.limit_stack.len(),
            g.limit_stack
                .last()
                .map(|f| f.label.clone())
                .unwrap_or_default(),
            g.process.len(),
        )
    };

    let count = params.count;
    let all = params.all;
    let max_auto = params.max_auto;
    let prev_total = vis_snap.len();
    let cur_snap_bg = Arc::clone(&cur_uncollapsed);
    let db_path = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);

    struct OldBuilt {
        added: usize,
        added_aids: Vec<u32>,
        new_base: ThreadSnapshot,
        new_slab: HeaderSlab,
        new_cur: Option<ThreadSnapshot>,
    }

    enum OldOutcome {
        NoneAvailable,
        PromptNeeded(usize),
        Built(Box<OldBuilt>),
    }

    let task = tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db_path, |reader| {
            let present: HashSet<u32> = base_snap
                .entries()
                .iter()
                .filter(|e| e.artnum > 0)
                .map(|e| e.aid)
                .collect();
            let absent = reader
                .group_absent_aids_desc(
                    gid,
                    base_snap.epoch,
                    &present,
                )
                .map_err(map_store_err)?;
            let available = absent.len();
            if available == 0 {
                return Ok(OldOutcome::NoneAvailable);
            }
            if count.is_none()
                && !all
                && max_auto.is_some_and(|lim| available > lim)
            {
                return Ok(OldOutcome::PromptNeeded(available));
            }
            let chosen: Vec<u32> = if all || count.is_none() {
                absent
            } else {
                absent.into_iter().take(count.unwrap_or(0)).collect()
            };
            if chosen.is_empty() {
                return Ok(OldOutcome::NoneAvailable);
            }
            let mut next_extras = referred;
            for &a in &chosen {
                next_extras.insert(a);
            }
            let next_ver = cur_ver.saturating_add(1);
            let empty_c: HashSet<u32> = HashSet::new();
            let (mut new_base, new_slab) =
                ThreadSnapshot::build_with_headers(
                    reader,
                    &SnapshotSpec {
                        group_id: gid,
                        snap: next_ver,
                        mode,
                        sort,
                        collapsed_roots: &empty_c,
                        filter,
                        extra_aids: &next_extras,
                    },
                )
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("insert-old rebuild failed: {e}"),
                    )
                })?;
            if let Some(ref sspec) = active_sort {
                new_base = new_base
                    .resort(
                        next_ver,
                        sspec,
                        Some(&new_slab),
                        reader,
                        None,
                    )
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?
                    .snapshot;
            }
            let new_cur = if is_limited {
                let chosen_set: HashSet<u32> =
                    chosen.iter().copied().collect();
                let mask: Vec<bool> = new_base
                    .entries()
                    .iter()
                    .map(|e| {
                        cur_snap_bg
                            .index_of(Aid::new(i64::from(e.aid)))
                            .is_some()
                            || chosen_set.contains(&e.aid)
                    })
                    .collect();
                Some(
                    new_base.derive_subset(next_ver, &mask, &empty_c),
                )
            } else {
                None
            };
            Ok(OldOutcome::Built(Box::new(OldBuilt {
                added: chosen.len(),
                added_aids: chosen,
                new_base,
                new_slab,
                new_cur,
            })))
        })
    })
    .await;

    match task {
        Ok(Ok(OldOutcome::NoneAvailable)) => {
            let res = unchanged_limit_result(
                &vis_snap, cur_ver, depth, top_label, proc_count,
            );
            response_frame(id, &res, Vec::new())
        }
        Ok(Ok(OldOutcome::PromptNeeded(avail))) => {
            let mut res = unchanged_limit_result(
                &vis_snap, cur_ver, depth, top_label, proc_count,
            );
            res.prompt_needed = true;
            res.available = avail;
            response_frame(id, &res, Vec::new())
        }
        Ok(Ok(OldOutcome::Built(built))) => {
            let OldBuilt {
                added,
                added_aids,
                mut new_base,
                new_slab,
                new_cur,
            } = *built;
            let mut g = match entry_arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if g.ring.current_arc().is_none() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StaleView,
                    format!(
                        "view {} has no active snapshot",
                        params.view
                    ),
                );
            }
            for a in added_aids {
                g.referred_aids.insert(a);
            }
            let ver = g.ring.current_version().saturating_add(1);
            new_base.snap = ver;
            let base_arc = Arc::new(new_base);
            let uncollapsed_arc = match new_cur {
                Some(mut c) => {
                    c.snap = ver;
                    Arc::new(c)
                }
                None => Arc::clone(&base_arc),
            };
            let prev_uncollapsed = Arc::clone(&g.uncollapsed_snap);
            let sgen = g.sort_gen;
            let label = format!("/o +{added}");
            g.limit_stack.push(LimitFrame {
                prev_uncollapsed,
                sort_gen: sgen,
                label: label.clone(),
            });
            g.base_snap = base_arc;
            g.base_sort_gen = sgen;
            g.uncollapsed_snap = Arc::clone(&uncollapsed_arc);
            g.header_slab = Some(Arc::new(new_slab));
            g.crossposts = None;
            let visible = visible_from_uncollapsed(
                &uncollapsed_arc,
                ver,
                g.mode,
                &g.collapsed_aids,
            );
            let new_total = visible.len();
            let unread = visible.unread_count();
            let unseen = visible.unseen_count();
            g.ring.push_with_version(ver, visible);
            let res = ViewLimitResult {
                snap: ver,
                total: new_total,
                unread,
                unseen,
                removed: prev_total as i64 - new_total as i64,
                depth: g.limit_stack.len(),
                label,
                unknown: 0,
                process_count: g.process.len(),
                prompt_needed: false,
                available: added,
                changed: true,
                job: None,
                partial: false,
                unindexed: 0,
            };
            response_frame(id, &res, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("insert-old task failed: {err}"),
        ),
    }
}

async fn handle_limit_insert_new(
    id: u64,
    params: &ViewLimitPushParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<ServerState>,
) -> RawFrame {
    let (
        gid,
        mode,
        sort,
        active_sort,
        filter,
        referred,
        old_base,
        cur_uncollapsed,
        vis_prev_total,
        cur_ver,
        is_limited,
        pending_pair,
    ) = {
        let mut g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(vis) = g.ring.current_snapshot() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (
            g.group_id,
            g.mode,
            g.default_sort,
            g.active_sort.clone(),
            g.filter,
            g.referred_aids.clone(),
            Arc::clone(&g.base_snap),
            Arc::clone(&g.uncollapsed_snap),
            vis.len(),
            g.ring.current_version(),
            !g.limit_stack.is_empty(),
            g.pending_base.take(),
        )
    };

    let prev_total = vis_prev_total;
    let db_path = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);
    let next_ver = cur_ver.saturating_add(1);

    // Check already-built `pending_base` or fresh local SQLite state.
    let rebuilt = if let Some((pb, ps)) = pending_pair {
        Ok(Ok((pb, ps, None)))
    } else {
        tokio::task::spawn_blocking(move || {
            with_reader_sync(&readers, &db_path, |reader| {
                let target = reader
                    .group_view_meta(gid)
                    .map_err(map_store_err)?;
                let empty_c = HashSet::new();
                let (mut nb, ns) =
                    ThreadSnapshot::build_with_headers(
                        reader,
                        &SnapshotSpec {
                            group_id: gid,
                            snap: next_ver,
                            mode,
                            sort,
                            collapsed_roots: &empty_c,
                            filter,
                            extra_aids: &referred,
                        },
                    )
                    .map_err(|e| {
                        (
                            RpcErrorCode::StoreError,
                            format!("insert-new rebuild failed: {e}"),
                        )
                    })?;
                if let Some(ref sspec) = active_sort {
                    nb = nb
                        .resort(
                            next_ver,
                            sspec,
                            Some(&ns),
                            reader,
                            None,
                        )
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?
                        .snapshot;
                }
                Ok((Arc::new(nb), Some(Arc::new(ns)), target))
            })
        })
        .await
    };

    let (new_base, new_slab, target_meta) = match rebuilt {
        Ok(Ok(triple)) => triple,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("insert-new task failed: {err}"),
            );
        }
    };

    let new_aids: HashSet<u32> = new_base
        .entries()
        .iter()
        .filter(|e| {
            old_base.index_of(Aid::new(i64::from(e.aid))).is_none()
        })
        .map(|e| e.aid)
        .collect();

    if !new_aids.is_empty() {
        let added = new_aids.len();
        let uncollapsed_arc = if is_limited {
            let mask: Vec<bool> = new_base
                .entries()
                .iter()
                .map(|e| {
                    cur_uncollapsed
                        .index_of(Aid::new(i64::from(e.aid)))
                        .is_some()
                        || new_aids.contains(&e.aid)
                })
                .collect();
            Arc::new(new_base.derive_subset(
                next_ver,
                &mask,
                &HashSet::new(),
            ))
        } else {
            Arc::clone(&new_base)
        };
        let mut g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if g.ring.current_arc().is_none() {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        }
        let ver = g.ring.current_version().saturating_add(1);
        let prev_uncollapsed = Arc::clone(&g.uncollapsed_snap);
        let sgen = g.sort_gen;
        let label = format!("/N +{added}");
        g.limit_stack.push(LimitFrame {
            prev_uncollapsed,
            sort_gen: sgen,
            label: label.clone(),
        });
        g.base_snap = new_base;
        g.base_sort_gen = sgen;
        g.uncollapsed_snap = Arc::clone(&uncollapsed_arc);
        g.crossposts = None;
        if new_slab.is_some() {
            g.header_slab = new_slab;
        }
        let visible = visible_from_uncollapsed(
            &uncollapsed_arc,
            ver,
            g.mode,
            &g.collapsed_aids,
        );
        let new_total = visible.len();
        let unread = visible.unread_count();
        let unseen = visible.unseen_count();
        g.ring.push_with_version(ver, visible);
        let res = ViewLimitResult {
            snap: ver,
            total: new_total,
            unread,
            unseen,
            removed: prev_total as i64 - new_total as i64,
            depth: g.limit_stack.len(),
            label,
            unknown: 0,
            process_count: g.process.len(),
            prompt_needed: false,
            available: added,
            changed: true,
            job: None,
            partial: false,
            unindexed: 0,
        };
        return response_frame(id, &res, Vec::new());
    }

    // No new local articles yet: optionally dispatch a non-blocking
    // remote sync job so Emacs never blocks on slow NNTP servers.
    let job = if params.sync_remote
        && let Some(ref meta) = target_meta
        && meta.server_kind == "nntp"
        && !state.is_server_network_blocked(
            meta.server_id.get(),
            meta.server_state,
        ) {
        submit_single_group_sync(state, meta)
    } else {
        None
    };

    let g = match entry_arc.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let Some(cur) = g.ring.current_snapshot() else {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} has no active snapshot", params.view),
        );
    };
    let mut res = unchanged_limit_result(
        cur,
        g.ring.current_version(),
        g.limit_stack.len(),
        g.limit_stack
            .last()
            .map(|f| f.label.clone())
            .unwrap_or_default(),
        g.process.len(),
    );
    res.job = job;
    response_frame(id, &res, Vec::new())
}

/// Handle `view.limit.push` with `op = "persistent"` (`/ *`) or
/// `op = "include-persistent"` (`Y c`).
async fn handle_limit_persistent(
    id: u64,
    params: &ViewLimitPushParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<ServerState>,
    widen_only: bool,
) -> RawFrame {
    let (
        gid,
        mode,
        sort,
        active_sort,
        filter,
        referred,
        cur_ver,
        cur_snap_bg,
        base_snap,
    ) = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(cur_un) = Some(Arc::clone(&g.uncollapsed_snap))
        else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (
            g.group_id,
            g.mode,
            g.default_sort,
            g.active_sort.clone(),
            g.filter,
            g.referred_aids.clone(),
            g.ring.current_version(),
            cur_un,
            Arc::clone(&g.base_snap),
        )
    };

    let db_path = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);

    struct PersistBuilt {
        added_aids: Vec<u32>,
        new_base: Option<ThreadSnapshot>,
        new_slab: Option<HeaderSlab>,
        next_uncollapsed: ThreadSnapshot,
    }

    let task = tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db_path, |reader| {
            let pers_aids = reader
                .group_persistent_aids(gid)
                .map_err(map_store_err)?;
            if pers_aids.is_empty() {
                return Err((
                    RpcErrorCode::NotFound,
                    "No persistent articles for this group"
                        .to_owned(),
                ));
            }
            let pers_set: HashSet<u32> =
                pers_aids.iter().copied().collect();
            let missing_from_base: Vec<u32> = pers_aids
                .iter()
                .copied()
                .filter(|&a| {
                    base_snap
                        .index_of(Aid::new(i64::from(a)))
                        .is_none()
                })
                .collect();

            let next_ver = cur_ver.saturating_add(1);
            let empty_c: HashSet<u32> = HashSet::new();

            let (new_base_opt, new_slab_opt, work_base) =
                if !missing_from_base.is_empty() {
                    let mut next_extras = referred;
                    for &a in &missing_from_base {
                        next_extras.insert(a);
                    }
                    let (mut nb, ns) =
                        ThreadSnapshot::build_with_headers(
                            reader,
                            &SnapshotSpec {
                                group_id: gid,
                                snap: next_ver,
                                mode,
                                sort,
                                collapsed_roots: &empty_c,
                                filter,
                                extra_aids: &next_extras,
                            },
                        )
                        .map_err(|e| {
                            (
                                RpcErrorCode::StoreError,
                                format!("persistent rebuild: {e}"),
                            )
                        })?;
                    if let Some(ref sspec) = active_sort {
                        nb = nb
                            .resort(
                                next_ver,
                                sspec,
                                Some(&ns),
                                reader,
                                None,
                            )
                            .map_err(|e| {
                                (
                                    RpcErrorCode::StoreError,
                                    e.to_string(),
                                )
                            })?
                            .snapshot;
                    }
                    let base_arc = Arc::new(nb);
                    (Some((*base_arc).clone()), Some(ns), base_arc)
                } else {
                    (None, None, base_snap)
                };

            let mask: Vec<bool> = work_base
                .entries()
                .iter()
                .map(|e| {
                    if widen_only {
                        cur_snap_bg
                            .index_of(Aid::new(i64::from(e.aid)))
                            .is_some()
                            || pers_set.contains(&e.aid)
                    } else {
                        pers_set.contains(&e.aid)
                    }
                })
                .collect();
            let next_uncollapsed =
                work_base.derive_subset(next_ver, &mask, &empty_c);
            Ok(PersistBuilt {
                added_aids: missing_from_base,
                new_base: new_base_opt,
                new_slab: new_slab_opt,
                next_uncollapsed,
            })
        })
    })
    .await;

    let built = match task {
        Ok(Ok(b)) => b,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("persistent limit task failed: {err}"),
            );
        }
    };

    let mut g = match entry_arc.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if g.ring.current_arc().is_none() {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} has no active snapshot", params.view),
        );
    }
    for a in built.added_aids {
        g.referred_aids.insert(a);
    }
    let ver = g.ring.current_version().saturating_add(1);
    if let Some(mut nb) = built.new_base {
        nb.snap = ver;
        g.base_snap = Arc::new(nb);
    }
    if let Some(ns) = built.new_slab {
        g.header_slab = Some(Arc::new(ns));
    }
    let mut next_un = built.next_uncollapsed;
    next_un.snap = ver;
    let next_un_arc = Arc::new(next_un);
    let visible = visible_from_uncollapsed(
        &next_un_arc,
        ver,
        g.mode,
        &g.collapsed_aids,
    );
    let total = visible.len();
    let unread = visible.unread_count();
    let unseen = visible.unseen_count();
    let label = if widen_only {
        "Yc".to_owned()
    } else {
        "/*".to_owned()
    };
    let prev_uncollapsed = Arc::clone(&g.uncollapsed_snap);
    let sgen = g.sort_gen;
    g.limit_stack.push(LimitFrame {
        prev_uncollapsed,
        sort_gen: sgen,
        label: label.clone(),
    });
    g.uncollapsed_snap = next_un_arc;
    g.ring.push_with_version(ver, visible);

    let res = ViewLimitResult {
        snap: ver,
        total,
        unread,
        unseen,
        depth: g.limit_stack.len(),
        label,
        unknown: 0,
        process_count: g.process.len(),
        prompt_needed: false,
        available: 0,
        changed: true,
        removed: 0,
        job: None,
        partial: false,
        unindexed: 0,
    };
    response_frame(id, &res, Vec::new())
}

/// Handle `view.limit.push` with `op = "body"` (`/ b`) or
/// `op = "headers"` (`/ h`) using the Tantivy index, returning
/// `partial` and `unindexed` counts when articles lack the required
/// index tier.
async fn handle_limit_index_search(
    id: u64,
    params: &ViewLimitPushParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<ServerState>,
) -> RawFrame {
    let (
        cur_snap,
        cur_ver,
        vis_prev_total,
        depth,
        top_label,
        proc_count,
    ) = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(vis) = g.ring.current_snapshot() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (
            Arc::clone(&g.uncollapsed_snap),
            g.ring.current_version(),
            vis.len(),
            g.limit_stack.len(),
            g.limit_stack
                .last()
                .map(|f| f.label.clone())
                .unwrap_or_default(),
            g.process.len(),
        )
    };

    let pat = params.pattern.as_deref().unwrap_or("").trim();
    if pat.is_empty() {
        let res = unchanged_limit_result(
            &cur_snap, cur_ver, depth, top_label, proc_count,
        );
        return response_frame(id, &res, Vec::new());
    }

    let mut within = AidFilter::new();
    for e in cur_snap.entries() {
        if e.artnum > 0 {
            within.insert(e.aid);
        }
    }
    let search_mode = match params.op {
        ViewLimitOpWire::Body => SearchMode::BodyOnly,
        _ => SearchMode::HeadersOnly,
    };
    let st = Arc::clone(state);
    let q_str = pat.to_owned();
    let eval = tokio::task::spawn_blocking(move || {
        evaluate_within_view_blocking(
            &st,
            &q_str,
            search_mode,
            within,
        )
    })
    .await;

    let outcome = match eval {
        Ok(Ok(o)) => o,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("index limit evaluation failed: {err}"),
            );
        }
    };

    let matched_set: HashSet<u32> =
        outcome.aids.into_iter().collect();
    if !params.exclude && matched_set.is_empty() {
        return error_frame_with_data(
            Some(id),
            RpcErrorCode::NotFound,
            format!("Found no matches for \"{pat}\""),
            Some(json!({
                "partial": outcome.partial,
                "unindexed": outcome.unindexed,
            })),
        );
    }

    let mask: Vec<bool> = cur_snap
        .entries()
        .iter()
        .map(|e| {
            let hit = matched_set.contains(&e.aid);
            if params.exclude { !hit } else { hit }
        })
        .collect();
    let label = format_limit_label(params);
    let empty_c: HashSet<u32> = HashSet::new();

    let mut g = match entry_arc.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if g.ring.current_arc().is_none() {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} has no active snapshot", params.view),
        );
    }
    let ver = g.ring.current_version().saturating_add(1);
    let next = cur_snap.derive_subset(ver, &mask, &empty_c);
    let prev_uncollapsed = Arc::clone(&g.uncollapsed_snap);
    let next_un = Arc::new(next);
    let visible = visible_from_uncollapsed(
        &next_un,
        ver,
        g.mode,
        &g.collapsed_aids,
    );
    let new_total = visible.len();
    let unread = visible.unread_count();
    let unseen = visible.unseen_count();
    let sgen = g.sort_gen;
    g.limit_stack.push(LimitFrame {
        prev_uncollapsed,
        sort_gen: sgen,
        label: label.clone(),
    });
    g.uncollapsed_snap = next_un;
    g.ring.push_with_version(ver, visible);

    let res = ViewLimitResult {
        snap: ver,
        total: new_total,
        unread,
        unseen,
        removed: vis_prev_total as i64 - new_total as i64,
        depth: g.limit_stack.len(),
        label,
        unknown: 0,
        process_count: g.process.len(),
        prompt_needed: false,
        available: 0,
        changed: true,
        job: None,
        partial: outcome.partial,
        unindexed: outcome.unindexed,
    };
    response_frame(id, &res, Vec::new())
}

/// Handle `view.limit.pop` (`/ w` and `C-u / w`) in O(1) time when
/// no intervening sort changed the sort generation.
pub(crate) async fn handle_view_limit_pop(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: ViewLimitPopParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.limit.pop params: {err}"),
                );
            }
        };

    let Some(entry_arc) = state.views.get_owned(params.view, session)
    else {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} is closed or invalid", params.view),
        );
    };

    enum PopPlan {
        Fast(ViewLimitResult),
        Err(RpcErrorCode, String),
        ResortNeeded {
            target_uncollapsed: Arc<ThreadSnapshot>,
            spec: SortSpec,
            slab: Option<Arc<HeaderSlab>>,
            crossposts: Option<CrosspostCache>,
            prev_total: usize,
            depth: usize,
            label: String,
            pop_all: bool,
        },
    }

    let plan = {
        let mut g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(cur) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        let prev_total = cur.len();

        let popped = if params.all {
            if g.limit_stack.is_empty() {
                let res = unchanged_limit_result(
                    &cur,
                    g.ring.current_version(),
                    0,
                    String::new(),
                    g.process.len(),
                );
                return response_frame(id, &res, Vec::new());
            }
            g.limit_stack.clear();
            Some((
                Arc::clone(&g.base_snap),
                g.base_sort_gen,
                String::new(),
            ))
        } else {
            g.limit_stack.pop().map(|frame| {
                let lbl = g
                    .limit_stack
                    .last()
                    .map(|f| f.label.clone())
                    .unwrap_or_default();
                (frame.prev_uncollapsed, frame.sort_gen, lbl)
            })
        };

        match popped {
            None => PopPlan::Err(
                RpcErrorCode::NotFound,
                "No limit to pop".to_owned(),
            ),
            Some((target_un, frame_sgen, label)) => {
                if frame_sgen != g.sort_gen {
                    let spec =
                        g.active_sort.clone().unwrap_or_else(|| {
                            SortSpec {
                                key: SortKey::Original(
                                    g.default_sort,
                                ),
                                reverse: false,
                                case_fold: true,
                                seed: 0,
                            }
                        });
                    PopPlan::ResortNeeded {
                        target_uncollapsed: target_un,
                        spec,
                        slab: g.header_slab.clone(),
                        crossposts: g.crossposts.clone(),
                        prev_total,
                        depth: g.limit_stack.len(),
                        label,
                        pop_all: params.all,
                    }
                } else {
                    let ver =
                        g.ring.current_version().saturating_add(1);
                    g.uncollapsed_snap = Arc::clone(&target_un);
                    let visible = visible_from_uncollapsed(
                        &target_un,
                        ver,
                        g.mode,
                        &g.collapsed_aids,
                    );
                    let new_total = visible.len();
                    let unread = visible.unread_count();
                    let unseen = visible.unseen_count();
                    let depth = g.limit_stack.len();
                    g.ring.push_with_version(ver, visible);
                    PopPlan::Fast(ViewLimitResult {
                        snap: ver,
                        total: new_total,
                        unread,
                        unseen,
                        removed: prev_total as i64 - new_total as i64,
                        depth,
                        label,
                        unknown: 0,
                        process_count: g.process.len(),
                        prompt_needed: false,
                        available: 0,
                        changed: true,
                        job: None,
                        partial: false,
                        unindexed: 0,
                    })
                }
            }
        }
    };

    match plan {
        PopPlan::Fast(res) => response_frame(id, &res, Vec::new()),
        PopPlan::Err(code, msg) => error_frame(Some(id), code, msg),
        PopPlan::ResortNeeded {
            target_uncollapsed,
            spec,
            slab,
            crossposts,
            prev_total,
            depth,
            label,
            pop_all,
        } => {
            let db_path = state.meta_db_file.clone();
            let readers = Arc::clone(&state.readers);
            let sorted = tokio::task::spawn_blocking(move || {
                with_reader_sync(&readers, &db_path, |reader| {
                    target_uncollapsed
                        .resort(
                            0,
                            &spec,
                            slab.as_deref(),
                            reader,
                            crossposts.as_deref(),
                        )
                        .map(|o| o.snapshot)
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })
                })
            })
            .await;
            let mut next_un = match sorted {
                Ok(Ok(s)) => s,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("view.limit.pop sort failed: {err}"),
                    );
                }
            };
            let mut g = match entry_arc.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            let ver = g.ring.current_version().saturating_add(1);
            next_un.snap = ver;
            let un_arc = Arc::new(next_un);
            if pop_all {
                g.base_snap = Arc::clone(&un_arc);
                g.base_sort_gen = g.sort_gen;
            }
            g.uncollapsed_snap = Arc::clone(&un_arc);
            let visible = visible_from_uncollapsed(
                &un_arc,
                ver,
                g.mode,
                &g.collapsed_aids,
            );
            let new_total = visible.len();
            let unread = visible.unread_count();
            let unseen = visible.unseen_count();
            g.ring.push_with_version(ver, visible);
            let res = ViewLimitResult {
                snap: ver,
                total: new_total,
                unread,
                unseen,
                removed: prev_total as i64 - new_total as i64,
                depth,
                label,
                unknown: 0,
                process_count: g.process.len(),
                prompt_needed: false,
                available: 0,
                changed: true,
                job: None,
                partial: false,
                unindexed: 0,
            };
            response_frame(id, &res, Vec::new())
        }
    }
}

async fn build_visible_async(
    uncollapsed: Arc<ThreadSnapshot>,
    next_ver: u64,
    mode: ViewMode,
    collapsed_aids: HashSet<u32>,
) -> Result<Arc<ThreadSnapshot>, String> {
    if mode == ViewMode::Flat || collapsed_aids.is_empty() {
        return Ok(uncollapsed);
    }
    if uncollapsed.len() < INLINE_COLLAPSE_THRESHOLD {
        return Ok(Arc::new(
            uncollapsed.apply_collapse(next_ver, &collapsed_aids),
        ));
    }
    tokio::task::spawn_blocking(move || {
        Arc::new(
            uncollapsed.apply_collapse(next_ver, &collapsed_aids),
        )
    })
    .await
    .map_err(|e| format!("collapse task failed: {e}"))
}

fn thread_result_from_snap(
    snap: &ThreadSnapshot,
    ver: u64,
    mode: ViewMode,
    aid: Option<i64>,
    remaining: usize,
    changed: bool,
) -> ViewThreadResult {
    let index = aid.and_then(|a| snap.index_of(Aid::new(a)));
    ViewThreadResult {
        snap: ver,
        total: snap.len(),
        unread: snap.unread_count(),
        unseen: snap.unseen_count(),
        mode: map_mode_wire(mode),
        aid,
        index,
        remaining,
        changed,
        affected: Vec::new(),
        group_unread: None,
        xref: Vec::new(),
    }
}

/// Handle `view.thread` (arbitrary-depth collapse/expand, threading
/// toggle, 4-way subthread kill, targeted rethread, and structural
/// thread navigation).
pub(crate) async fn handle_view_thread(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: ViewThreadParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.thread params: {err}"),
                );
            }
        };

    let Some(entry_arc) = state.views.get_owned(params.view, session)
    else {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} is closed or invalid", params.view),
        );
    };

    match params.op {
        ViewThreadOpWire::Next
        | ViewThreadOpWire::Prev
        | ViewThreadOpWire::Up
        | ViewThreadOpWire::Down
        | ViewThreadOpWire::Top => {
            handle_view_thread_nav(id, &params, &entry_arc).await
        }
        ViewThreadOpWire::Collapse
        | ViewThreadOpWire::Expand
        | ViewThreadOpWire::CollapseAll
        | ViewThreadOpWire::ExpandAll => {
            handle_view_thread_fold(id, &params, &entry_arc).await
        }
        ViewThreadOpWire::ToggleThreading => {
            handle_view_thread_toggle(id, &params, &entry_arc, state)
                .await
        }
        ViewThreadOpWire::Kill => {
            handle_view_thread_kill(
                id, &params, &entry_arc, state, session,
            )
            .await
        }
        ViewThreadOpWire::Rethread => {
            handle_view_thread_rethread(
                id, &params, &entry_arc, state,
            )
            .await
        }
    }
}

async fn handle_view_thread_nav(
    id: u64,
    params: &ViewThreadParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
) -> RawFrame {
    // Special case: `T d` on a collapsed node expands it first so
    // navigation can enter its first child (matching Gnus).
    let maybe_expand = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(cur) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        if params.op == ViewThreadOpWire::Down
            && let Some(aid_i64) = params.aid
            && let Some(idx) = cur.index_of(Aid::new(aid_i64))
            && cur.entries()[idx].is_collapsed()
            && let Ok(a32) = u32::try_from(aid_i64)
        {
            let mut next_c = g.collapsed_aids.clone();
            for d in g.uncollapsed_snap.subthread_all_aids(a32) {
                next_c.remove(&d);
            }
            Some((
                Arc::clone(&g.uncollapsed_snap),
                g.ring.current_version().saturating_add(1),
                g.mode,
                next_c,
            ))
        } else {
            None
        }
    };

    let expanded_changed = if let Some((un, ver, mode, next_c)) =
        maybe_expand
    {
        let vis =
            match build_visible_async(un, ver, mode, next_c.clone())
                .await
            {
                Ok(v) => v,
                Err(msg) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        msg,
                    );
                }
            };
        let mut g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let actual_ver = g.ring.current_version().saturating_add(1);
        g.collapsed_aids = next_c;
        g.ring.push_with_version(actual_ver, vis);
        true
    } else {
        false
    };

    let (cur, ver, mode) = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(c) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (c, g.ring.current_version(), g.mode)
    };

    if cur.is_empty() {
        let res = thread_result_from_snap(
            &cur,
            ver,
            mode,
            None,
            params.n,
            expanded_changed,
        );
        return response_frame(id, &res, Vec::new());
    }

    let from_idx = params
        .aid
        .and_then(|a| cur.index_of(Aid::new(a)))
        .unwrap_or(0);
    let step = match params.op {
        ViewThreadOpWire::Next => {
            thread_step_sibling(&cur, from_idx, false, params.n)
        }
        ViewThreadOpWire::Prev => {
            thread_step_sibling(&cur, from_idx, true, params.n)
        }
        ViewThreadOpWire::Up => {
            thread_step_up(&cur, from_idx, params.n)
        }
        ViewThreadOpWire::Down => {
            thread_step_down(&cur, from_idx, params.n)
        }
        ViewThreadOpWire::Top => thread_top_index(&cur, from_idx),
        _ => None,
    };

    let (aid, remaining) = match step {
        Some(s) => (Some(i64::from(s.aid)), s.remaining),
        None => (None, params.n),
    };
    let res = thread_result_from_snap(
        &cur,
        ver,
        mode,
        aid,
        remaining,
        expanded_changed,
    );
    response_frame(id, &res, Vec::new())
}

async fn handle_view_thread_fold(
    id: u64,
    params: &ViewThreadParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
) -> RawFrame {
    let plan = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(cur) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        let ver = g.ring.current_version();
        let mode = g.mode;
        if mode == ViewMode::Flat {
            let res = thread_result_from_snap(
                &cur, ver, mode, params.aid, 0, false,
            );
            return response_frame(id, &res, Vec::new());
        }

        let mut next_collapsed = g.collapsed_aids.clone();
        let mut anchor_out = params.aid;

        let changed = match params.op {
            ViewThreadOpWire::Collapse => {
                let Some(a32) =
                    params.aid.and_then(|a| u32::try_from(a).ok())
                else {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InvalidParams,
                        "collapse requires aid".to_owned(),
                    );
                };
                let has_ch = g
                    .uncollapsed_snap
                    .index_of(Aid::new(i64::from(a32)))
                    .and_then(|i| g.uncollapsed_snap.entry_at(i))
                    .is_some_and(
                        nnus_thread::SnapshotEntry::has_children,
                    );
                if !has_ch {
                    false
                } else {
                    let already = next_collapsed.contains(&a32);
                    let mut removed_desc = false;
                    for d in
                        g.uncollapsed_snap.subthread_all_aids(a32)
                    {
                        if d != a32 && next_collapsed.remove(&d) {
                            removed_desc = true;
                        }
                    }
                    next_collapsed.insert(a32);
                    !already || removed_desc
                }
            }
            ViewThreadOpWire::Expand => {
                let Some(a32) =
                    params.aid.and_then(|a| u32::try_from(a).ok())
                else {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InvalidParams,
                        "expand requires aid".to_owned(),
                    );
                };
                let mut any = false;
                for d in g.uncollapsed_snap.subthread_all_aids(a32) {
                    if next_collapsed.remove(&d) {
                        any = true;
                    }
                }
                any
            }
            ViewThreadOpWire::CollapseAll => {
                let mut roots_set: HashSet<u32> = HashSet::new();
                for e in g.uncollapsed_snap.entries() {
                    if e.depth == 0 && e.has_children() {
                        roots_set.insert(e.aid);
                    }
                }
                if roots_set.is_empty()
                    || roots_set == g.collapsed_aids
                {
                    false
                } else {
                    if let Some(a_i64) = params.aid
                        && let Some(idx) = g
                            .uncollapsed_snap
                            .index_of(Aid::new(a_i64))
                    {
                        anchor_out = Some(i64::from(
                            g.uncollapsed_snap.entries()[idx].root,
                        ));
                    }
                    next_collapsed = roots_set;
                    true
                }
            }
            ViewThreadOpWire::ExpandAll => {
                if g.collapsed_aids.is_empty() {
                    false
                } else {
                    next_collapsed.clear();
                    true
                }
            }
            _ => false,
        };

        if !changed {
            let res = thread_result_from_snap(
                &cur, ver, mode, params.aid, 0, false,
            );
            return response_frame(id, &res, Vec::new());
        }
        (
            Arc::clone(&g.uncollapsed_snap),
            ver.saturating_add(1),
            mode,
            next_collapsed,
            anchor_out,
        )
    };

    let (uncollapsed, next_ver, mode, next_collapsed, anchor_out) =
        plan;
    let vis = match build_visible_async(
        uncollapsed,
        next_ver,
        mode,
        next_collapsed.clone(),
    )
    .await
    {
        Ok(v) => v,
        Err(msg) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                msg,
            );
        }
    };

    let res = {
        let mut g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let ver = g.ring.current_version().saturating_add(1);
        g.collapsed_aids = next_collapsed;
        let out = thread_result_from_snap(
            &vis, ver, mode, anchor_out, 0, true,
        );
        g.ring.push_with_version(ver, vis);
        out
    };
    response_frame(id, &res, Vec::new())
}

async fn handle_view_thread_toggle(
    id: u64,
    params: &ViewThreadParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<ServerState>,
) -> RawFrame {
    let setup = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(cur) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        let next_mode = match params.threaded {
            Some(true) => ViewMode::Threaded,
            Some(false) => ViewMode::Flat,
            None => match g.mode {
                ViewMode::Threaded => ViewMode::Flat,
                ViewMode::Flat => ViewMode::Threaded,
            },
        };
        if next_mode == g.mode {
            let res = thread_result_from_snap(
                &cur,
                g.ring.current_version(),
                g.mode,
                params.aid,
                0,
                false,
            );
            return response_frame(id, &res, Vec::new());
        }
        let frame_aid_sets: Vec<(HashSet<u32>, String)> = g
            .limit_stack
            .iter()
            .map(|f| {
                let set = f
                    .prev_uncollapsed
                    .entries()
                    .iter()
                    .map(|e| e.aid)
                    .collect();
                (set, f.label.clone())
            })
            .collect();
        let active_aids: Option<HashSet<u32>> =
            (!g.limit_stack.is_empty()).then(|| {
                g.uncollapsed_snap
                    .entries()
                    .iter()
                    .map(|e| e.aid)
                    .collect()
            });
        (
            g.group_id,
            next_mode,
            g.default_sort,
            g.active_sort.clone(),
            g.filter,
            g.referred_aids.clone(),
            g.header_slab.clone(),
            g.crossposts.clone(),
            g.ring.current_version().saturating_add(1),
            active_aids,
            frame_aid_sets,
            g.search.clone(),
        )
    };

    let (
        gid,
        next_mode,
        default_sort,
        active_sort,
        filter,
        referred,
        slab_opt,
        crossposts,
        next_ver,
        active_aids,
        frame_aid_sets,
        search_opt,
    ) = setup;
    let db_path = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);

    let rebuilt = tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db_path, |reader| {
            let empty_c: HashSet<u32> = HashSet::new();
            let (mut new_base, new_slab) =
                if let Some(ref smeta) = search_opt {
                    let aid_objs: Vec<Aid> = smeta
                        .all_aids
                        .iter()
                        .map(|&a| Aid::new(i64::from(a)))
                        .collect();
                    let mems = reader
                        .article_active_memberships(
                            &aid_objs,
                            smeta.scope_groups.as_deref(),
                        )
                        .map_err(map_store_err)?;
                    let (s, sb) =
                        ThreadSnapshot::build_search_with_headers(
                            reader,
                            &SearchSnapshotSpec {
                                group_id: gid,
                                snap: next_ver,
                                mode: next_mode,
                                sort: default_sort,
                                collapsed_roots: &empty_c,
                                aids: &smeta.all_aids,
                                origins_by_aid: &mems,
                                scoped_groups: smeta
                                    .scope_groups
                                    .is_some(),
                            },
                        )
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?;
                    (s, Some(Arc::new(sb)))
                } else if slab_opt.is_some() {
                    let s = ThreadSnapshot::build_with_spec(
                        reader,
                        &SnapshotSpec {
                            group_id: gid,
                            snap: next_ver,
                            mode: next_mode,
                            sort: default_sort,
                            collapsed_roots: &empty_c,
                            filter,
                            extra_aids: &referred,
                        },
                    )
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?;
                    (s, slab_opt)
                } else {
                    let (s, sb) = ThreadSnapshot::build_with_headers(
                        reader,
                        &SnapshotSpec {
                            group_id: gid,
                            snap: next_ver,
                            mode: next_mode,
                            sort: default_sort,
                            collapsed_roots: &empty_c,
                            filter,
                            extra_aids: &referred,
                        },
                    )
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?;
                    (s, Some(Arc::new(sb)))
                };

            if let Some(ref sspec) = active_sort {
                new_base = new_base
                    .resort(
                        next_ver,
                        sspec,
                        new_slab.as_deref(),
                        reader,
                        crossposts.as_deref(),
                    )
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?
                    .snapshot;
            }
            let base_arc = Arc::new(new_base);
            let uncollapsed_arc = match active_aids {
                Some(ref keep_set) => {
                    let mask: Vec<bool> = base_arc
                        .entries()
                        .iter()
                        .map(|e| keep_set.contains(&e.aid))
                        .collect();
                    Arc::new(
                        base_arc
                            .derive_subset(next_ver, &mask, &empty_c),
                    )
                }
                None => Arc::clone(&base_arc),
            };
            let new_frames: Vec<(Arc<ThreadSnapshot>, String)> =
                frame_aid_sets
                    .into_iter()
                    .map(|(set, label)| {
                        let mask: Vec<bool> = base_arc
                            .entries()
                            .iter()
                            .map(|e| set.contains(&e.aid))
                            .collect();
                        let snap = Arc::new(base_arc.derive_subset(
                            next_ver, &mask, &empty_c,
                        ));
                        (snap, label)
                    })
                    .collect();
            Ok((base_arc, uncollapsed_arc, new_slab, new_frames))
        })
    })
    .await;

    let (base_arc, uncollapsed_arc, new_slab, new_frames) =
        match rebuilt {
            Ok(Ok(quad)) => quad,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("toggle-threading task failed: {err}"),
                );
            }
        };

    let res = {
        let mut g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let ver = g.ring.current_version().saturating_add(1);
        let sgen = g.sort_gen;
        g.mode = next_mode;
        g.collapsed_aids.clear();
        g.base_snap = base_arc;
        g.base_sort_gen = sgen;
        g.uncollapsed_snap = Arc::clone(&uncollapsed_arc);
        g.header_slab = new_slab;
        g.limit_stack = new_frames
            .into_iter()
            .map(|(prev_uncollapsed, label)| LimitFrame {
                prev_uncollapsed,
                sort_gen: sgen,
                label,
            })
            .collect();
        let out = thread_result_from_snap(
            &uncollapsed_arc,
            ver,
            next_mode,
            params.aid,
            0,
            true,
        );
        g.ring.push_with_version(ver, uncollapsed_arc);
        out
    };
    response_frame(id, &res, Vec::new())
}

async fn handle_view_thread_kill(
    id: u64,
    params: &ViewThreadParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let Some(anchor_i64) = params.aid else {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "view.thread kill requires aid".to_owned(),
        );
    };
    let Ok(anchor_u32) = u32::try_from(anchor_i64) else {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "invalid article id".to_owned(),
        );
    };

    let (
        gid,
        ephemeral,
        mode,
        subthread_aids,
        has_children,
        search_meta,
    ) = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let aids = g.uncollapsed_snap.subthread_aids(anchor_u32);
        let has_ch = g
            .uncollapsed_snap
            .index_of(Aid::new(anchor_i64))
            .and_then(|i| g.uncollapsed_snap.entry_at(i))
            .is_some_and(nnus_thread::SnapshotEntry::has_children);
        (
            g.group_id,
            g.ephemeral,
            g.mode,
            aids,
            has_ch,
            g.search.clone(),
        )
    };

    let (action, advance_unread, can_hide) = match params.mark {
        ViewThreadKillMarkWire::Killed => {
            (MarkAction::Killed, true, true)
        }
        ViewThreadKillMarkWire::Unread => {
            (MarkAction::Unread, false, false)
        }
        ViewThreadKillMarkWire::Expirable => {
            (MarkAction::Expirable, true, true)
        }
        ViewThreadKillMarkWire::Ticked => {
            (MarkAction::Tick, false, false)
        }
    };

    let (affected, group_unread, xref) = if subthread_aids.is_empty()
    {
        (Vec::new(), None, Vec::new())
    } else if let Some(ref smeta) = search_meta {
        match apply_marks_in_search_view(
            state,
            params.view,
            smeta,
            subthread_aids,
            action,
        )
        .await
        {
            Ok((aff, xr)) => (
                to_i64_vec(&aff),
                state.views.unread_count_for_view(params.view),
                xr,
            ),
            Err((code, msg)) => {
                return error_frame(Some(id), code, msg);
            }
        }
    } else if ephemeral {
        state.views.apply_live_mflags_for_view_ephemeral(
            params.view,
            session,
            &subthread_aids,
            action,
        );
        (to_i64_vec(&subthread_aids), None, Vec::new())
    } else {
        let st = Arc::clone(state);
        let aids_w = subthread_aids.clone();
        let batch_res = tokio::task::spawn_blocking(move || {
            with_writer_sync(&st.writer, &st.meta_db_file, |w| {
                w.apply_mark_batch(gid, aids_w, action)
            })
        })
        .await;
        let res = match batch_res {
            Ok(Ok(r)) => r,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("view.thread kill failed: {err}"),
                );
            }
        };
        state.views.apply_live_mflags_for_group(
            gid,
            &res.affected_aids,
            action,
        );
        if let Some(set_read) = action.read_effect() {
            for (sib_gid, sib_aids) in &res.xref_aids {
                state.views.apply_read_bit_for_group(
                    GroupId::new(*sib_gid),
                    sib_aids,
                    set_read,
                );
            }
        }
        let mut changed_gids = Vec::with_capacity(1 + res.xref.len());
        changed_gids.push(gid.get());
        for &(sg, _) in &res.xref {
            changed_gids.push(sg);
        }
        emit_counts_for_groups(state, &changed_gids, true).await;
        (to_i64_vec(&res.affected_aids), Some(res.unread), res.xref)
    };

    // Apply Gnus hide/expand rule for killed subthreads.
    let want_hide = can_hide
        && params.hide_killed
        && mode == ViewMode::Threaded
        && has_children;
    let fold_plan = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let mut next_c = g.collapsed_aids.clone();
        let mut fold_changed = false;
        if want_hide {
            let already = next_c.contains(&anchor_u32);
            for d in g.uncollapsed_snap.subthread_all_aids(anchor_u32)
            {
                if d != anchor_u32 && next_c.remove(&d) {
                    fold_changed = true;
                }
            }
            if !already {
                next_c.insert(anchor_u32);
                fold_changed = true;
            }
        } else {
            for d in g.uncollapsed_snap.subthread_all_aids(anchor_u32)
            {
                if next_c.remove(&d) {
                    fold_changed = true;
                }
            }
        }
        fold_changed.then(|| {
            (
                Arc::clone(&g.uncollapsed_snap),
                g.ring.current_version().saturating_add(1),
                next_c,
            )
        })
    };

    let vis_snap = if let Some((un, next_ver, next_c)) = fold_plan {
        let vis = match build_visible_async(
            un,
            next_ver,
            mode,
            next_c.clone(),
        )
        .await
        {
            Ok(v) => v,
            Err(msg) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    msg,
                );
            }
        };
        let mut g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let ver = g.ring.current_version().saturating_add(1);
        g.collapsed_aids = next_c;
        g.ring.push_with_version(ver, Arc::clone(&vis));
        (vis, ver)
    } else {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(cur) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (cur, g.ring.current_version())
    };

    let (vis, ver) = vis_snap;
    let next_aid = if advance_unread {
        let from_idx = vis.index_of(Aid::new(anchor_i64));
        view_step_snapshot(
            &vis,
            from_idx,
            NavDir::Forward,
            SnapshotNavPred::Unread,
            1,
            None,
        )
        .and_then(|i| vis.entry_at(i))
        .map(|e| i64::from(e.aid))
        .or(Some(anchor_i64))
    } else {
        Some(anchor_i64)
    };

    let mut out = thread_result_from_snap(
        &vis,
        ver,
        mode,
        next_aid,
        0,
        !affected.is_empty() || want_hide,
    );
    out.affected = affected;
    out.group_unread = group_unread;
    out.xref = xref;
    response_frame(id, &out, Vec::new())
}

async fn handle_view_thread_rethread(
    id: u64,
    params: &ViewThreadParams,
    entry_arc: &Arc<StdMutex<ViewEntry>>,
    state: &Arc<ServerState>,
) -> RawFrame {
    let Some(anchor_i64) = params.aid else {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "view.thread rethread requires aid".to_owned(),
        );
    };

    let setup = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let active_aids: Option<HashSet<u32>> =
            (!g.limit_stack.is_empty()).then(|| {
                g.uncollapsed_snap
                    .entries()
                    .iter()
                    .map(|e| e.aid)
                    .collect()
            });
        let frame_aid_sets: Vec<(HashSet<u32>, String)> = g
            .limit_stack
            .iter()
            .map(|f| {
                let set = f
                    .prev_uncollapsed
                    .entries()
                    .iter()
                    .map(|e| e.aid)
                    .collect();
                (set, f.label.clone())
            })
            .collect();
        (
            g.group_id,
            g.default_sort,
            g.active_sort.clone(),
            g.filter,
            g.referred_aids.clone(),
            g.collapsed_aids.clone(),
            g.header_slab.clone(),
            g.crossposts.clone(),
            g.ring.current_version().saturating_add(1),
            active_aids,
            frame_aid_sets,
        )
    };

    let (
        gid,
        default_sort,
        active_sort,
        filter,
        referred,
        collapsed,
        slab_opt,
        crossposts,
        next_ver,
        active_aids,
        frame_aid_sets,
    ) = setup;
    let st = Arc::clone(state);

    let rebuilt = tokio::task::spawn_blocking(move || {
        let _updated =
            with_writer_sync(&st.writer, &st.meta_db_file, |w| {
                rethread_thread(w, gid, Aid::new(anchor_i64)).map_err(
                    |e| {
                        nnus_store::StoreError::InvalidInput(
                            e.to_string(),
                        )
                    },
                )
            })?;
        with_reader_sync(&st.readers, &st.meta_db_file, |reader| {
            let empty_c: HashSet<u32> = HashSet::new();
            let (mut new_base, new_slab) = if slab_opt.is_some() {
                let s = ThreadSnapshot::build_with_spec(
                    reader,
                    &SnapshotSpec {
                        group_id: gid,
                        snap: next_ver,
                        mode: ViewMode::Threaded,
                        sort: default_sort,
                        collapsed_roots: &empty_c,
                        filter,
                        extra_aids: &referred,
                    },
                )
                .map_err(|e| {
                    (RpcErrorCode::StoreError, e.to_string())
                })?;
                (s, slab_opt)
            } else {
                let (s, sb) = ThreadSnapshot::build_with_headers(
                    reader,
                    &SnapshotSpec {
                        group_id: gid,
                        snap: next_ver,
                        mode: ViewMode::Threaded,
                        sort: default_sort,
                        collapsed_roots: &empty_c,
                        filter,
                        extra_aids: &referred,
                    },
                )
                .map_err(|e| {
                    (RpcErrorCode::StoreError, e.to_string())
                })?;
                (s, Some(Arc::new(sb)))
            };
            if let Some(ref sspec) = active_sort {
                new_base = new_base
                    .resort(
                        next_ver,
                        sspec,
                        new_slab.as_deref(),
                        reader,
                        crossposts.as_deref(),
                    )
                    .map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })?
                    .snapshot;
            }
            let base_arc = Arc::new(new_base);
            let uncollapsed_arc = match active_aids {
                Some(ref keep_set) => {
                    let mask: Vec<bool> = base_arc
                        .entries()
                        .iter()
                        .map(|e| keep_set.contains(&e.aid))
                        .collect();
                    Arc::new(
                        base_arc
                            .derive_subset(next_ver, &mask, &empty_c),
                    )
                }
                None => Arc::clone(&base_arc),
            };
            let new_frames: Vec<(Arc<ThreadSnapshot>, String)> =
                frame_aid_sets
                    .into_iter()
                    .map(|(set, label)| {
                        let mask: Vec<bool> = base_arc
                            .entries()
                            .iter()
                            .map(|e| set.contains(&e.aid))
                            .collect();
                        let snap = Arc::new(base_arc.derive_subset(
                            next_ver, &mask, &empty_c,
                        ));
                        (snap, label)
                    })
                    .collect();
            let visible = visible_from_uncollapsed(
                &uncollapsed_arc,
                next_ver,
                ViewMode::Threaded,
                &collapsed,
            );
            Ok((
                base_arc,
                uncollapsed_arc,
                visible,
                new_slab,
                new_frames,
            ))
        })
    })
    .await;

    let (base_arc, uncollapsed_arc, visible, new_slab, new_frames) =
        match rebuilt {
            Ok(Ok(q)) => q,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("rethread task failed: {err}"),
                );
            }
        };

    let res = {
        let mut g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let ver = g.ring.current_version().saturating_add(1);
        let sgen = g.sort_gen;
        g.mode = ViewMode::Threaded;
        g.base_snap = base_arc;
        g.base_sort_gen = sgen;
        g.uncollapsed_snap = uncollapsed_arc;
        g.header_slab = new_slab;
        g.limit_stack = new_frames
            .into_iter()
            .map(|(prev_uncollapsed, label)| LimitFrame {
                prev_uncollapsed,
                sort_gen: sgen,
                label,
            })
            .collect();
        let out = thread_result_from_snap(
            &visible,
            ver,
            ViewMode::Threaded,
            Some(anchor_i64),
            0,
            true,
        );
        g.ring.push_with_version(ver, visible);
        out
    };
    response_frame(id, &res, Vec::new())
}

fn fresh_random_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let seq = RANDOM_SORT_SEQ.fetch_add(1, Ordering::Relaxed);
    nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn format_sort_label(
    by: ViewSortByWire,
    reverse: bool,
    header: Option<&str>,
) -> String {
    if by == ViewSortByWire::Original {
        return String::new();
    }
    let rev = if reverse { " rev" } else { "" };
    match by {
        ViewSortByWire::Number => format!("number{rev}"),
        ViewSortByWire::MostRecentNumber => {
            format!("recent-num{rev}")
        }
        ViewSortByWire::Date => format!("date{rev}"),
        ViewSortByWire::MostRecentDate => format!("recent-date{rev}"),
        ViewSortByWire::Author => format!("author{rev}"),
        ViewSortByWire::Recipient => format!("recipient{rev}"),
        ViewSortByWire::Subject => format!("subject{rev}"),
        ViewSortByWire::Lines => format!("lines{rev}"),
        ViewSortByWire::Chars => format!("chars{rev}"),
        ViewSortByWire::Newsgroups => format!("newsgroups{rev}"),
        ViewSortByWire::Extra => {
            format!("extra:{}{rev}", header.unwrap_or(""))
        }
        ViewSortByWire::Marks => format!("marks{rev}"),
        ViewSortByWire::Random => format!("random{rev}"),
        ViewSortByWire::Original | ViewSortByWire::Score => {
            String::new()
        }
    }
}

/// Handle `view.sort` (`C-c C-s *` in-memory Summary sorting).
pub(crate) async fn handle_view_sort(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<ServerState>,
    session: &str,
) -> RawFrame {
    let params: ViewSortParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.sort params: {err}"),
                );
            }
        };

    if params.by == ViewSortByWire::Score {
        return error_frame(
            Some(id),
            RpcErrorCode::Unsupported,
            "Sorting by score is not yet implemented".to_owned(),
        );
    }

    let extra_header = params
        .header
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if params.by == ViewSortByWire::Extra && extra_header.is_none() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "extra header name is required for view.sort by extra"
                .to_owned(),
        );
    }

    let Some(entry_arc) = state.views.get_owned(params.view, session)
    else {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} is closed or invalid", params.view),
        );
    };

    let (
        gid,
        mode,
        default_sort,
        uncollapsed,
        collapsed,
        slab_opt,
        cached_cp,
        next_ver,
    ) = {
        let g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if g.ring.current_arc().is_none() {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        }
        (
            g.group_id,
            g.mode,
            g.default_sort,
            Arc::clone(&g.uncollapsed_snap),
            g.collapsed_aids.clone(),
            g.header_slab.clone(),
            g.crossposts.clone(),
            g.ring.current_version().saturating_add(1),
        )
    };

    let effective_reverse = if params.by == ViewSortByWire::Original {
        false
    } else {
        params.reverse
    };
    let sort_key = match params.by {
        ViewSortByWire::Number => SortKey::Number,
        ViewSortByWire::MostRecentNumber => SortKey::MostRecentNumber,
        ViewSortByWire::Date => SortKey::Date,
        ViewSortByWire::MostRecentDate => SortKey::MostRecentDate,
        ViewSortByWire::Author => SortKey::Author,
        ViewSortByWire::Recipient => SortKey::Recipient,
        ViewSortByWire::Subject => SortKey::Subject,
        ViewSortByWire::Lines => SortKey::Lines,
        ViewSortByWire::Chars => SortKey::Chars,
        ViewSortByWire::Newsgroups => SortKey::Newsgroups,
        ViewSortByWire::Extra => {
            SortKey::Extra(extra_header.clone().unwrap_or_default())
        }
        ViewSortByWire::Marks => SortKey::Marks,
        ViewSortByWire::Random => SortKey::Random,
        ViewSortByWire::Original | ViewSortByWire::Score => {
            SortKey::Original(default_sort)
        }
    };
    let spec = SortSpec {
        key: sort_key,
        reverse: effective_reverse,
        case_fold: params.case_fold,
        seed: params.seed.unwrap_or_else(fresh_random_seed),
    };
    let need_cp = params.by == ViewSortByWire::Newsgroups
        || (params.by == ViewSortByWire::Extra
            && extra_header.as_deref().is_some_and(|h| {
                h.eq_ignore_ascii_case("newsgroups")
            }));

    let db_path = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);
    let spec_bg = spec.clone();

    let sorted = tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db_path, |reader| {
            let cp_arc = if need_cp {
                match cached_cp {
                    Some(c) => Some(c),
                    None => {
                        let loaded = reader
                            .group_crosspost_names(
                                gid,
                                uncollapsed.epoch,
                            )
                            .map_err(map_store_err)?;
                        Some(Arc::new(loaded))
                    }
                }
            } else {
                cached_cp
            };
            let outcome = uncollapsed
                .resort(
                    next_ver,
                    &spec_bg,
                    slab_opt.as_deref(),
                    reader,
                    cp_arc.as_deref(),
                )
                .map_err(|e| {
                    (RpcErrorCode::StoreError, e.to_string())
                })?;
            let new_un = Arc::new(outcome.snapshot);
            let visible = visible_from_uncollapsed(
                &new_un, next_ver, mode, &collapsed,
            );
            Ok((new_un, visible, cp_arc, outcome.unknown))
        })
    })
    .await;

    let (new_un, visible, cp_arc, unknown) = match sorted {
        Ok(Ok(q)) => q,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("view.sort task failed: {err}"),
            );
        }
    };

    let label = format_sort_label(
        params.by,
        effective_reverse,
        extra_header.as_deref(),
    );
    let res = {
        let mut g = match entry_arc.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let ver = g.ring.current_version().saturating_add(1);
        g.sort_gen = g.sort_gen.saturating_add(1);
        if params.by == ViewSortByWire::Original {
            g.active_sort = None;
        } else {
            g.active_sort = Some(spec);
        }
        if g.limit_stack.is_empty() {
            g.base_snap = Arc::clone(&new_un);
            g.base_sort_gen = g.sort_gen;
        }
        g.uncollapsed_snap = new_un;
        if cp_arc.is_some() {
            g.crossposts = cp_arc;
        }
        let total = visible.len();
        let unread = visible.unread_count();
        let unseen = visible.unseen_count();
        g.ring.push_with_version(ver, visible);
        ViewSortResult {
            snap: ver,
            total,
            unread,
            unseen,
            by: params.by,
            reverse: effective_reverse,
            label,
            unknown,
        }
    };
    response_frame(id, &res, Vec::new())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use nnus_proto::{EventEnvelope, FrameKind, ResponseEnvelope};
    use nnus_store::{
        MarkOp, StoreReader, StoreWriter, parse_overview_tsv_line,
    };
    use nnus_thread::import_and_stitch_overviews;
    use tokio::sync::{Mutex as AsyncMutex, watch};

    use super::*;
    use crate::events::EventHub;
    use crate::jobs::JobCoordinator;
    use crate::stage::StageManager;

    fn test_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nnus-views-test-{label}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        dir
    }

    fn make_state(dir: &std::path::Path) -> Arc<ServerState> {
        let (tx, _) = watch::channel(0u64);
        Arc::new(ServerState::new_for_tests(
            dir.join("meta.sqlite"),
            dir.join("cache"),
            dir.join("config.toml"),
            Arc::new(StageManager::new(None, None, None)),
            Arc::new(AsyncMutex::new(())),
            Arc::new(JobCoordinator::new()),
            tx,
            Arc::new(EventHub::new()),
        ))
    }

    fn seed_group(
        db: &std::path::Path,
        count: usize,
    ) -> Result<(ServerId, GroupId), String> {
        let w = StoreWriter::open(db).map_err(|e| e.to_string())?;
        let sid = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let mut rows = Vec::with_capacity(count);
        for i in 1..=count {
            let parent_ref = if i > 1 && i % 5 != 1 {
                format!("<msg{}@v.test>", i - 1)
            } else {
                String::new()
            };
            let line = format!(
                concat!(
                    "comp.views\t{0}\tSubject {0}\t",
                    "Alice {0} <a{0}@v.test>\t",
                    "Thu, 01 Jan 2026 00:{1:02}:{2:02} +0000\t",
                    "<msg{0}@v.test>\t{3}\t120\t10\t",
                    "Xref: local comp.views:{0}"
                ),
                i,
                (i / 60) % 60,
                i % 60,
                parent_ref
            );
            let parsed = parse_overview_tsv_line(&line)
                .ok_or_else(|| format!("bad overview: {line}"))?;
            rows.push(parsed);
        }
        import_and_stitch_overviews(&w, sid, rows)
            .map_err(|e| e.to_string())?;
        let gid = w
            .ensure_group(sid, "comp.views", 0)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
        Ok((sid, gid))
    }

    fn decode_resp<T: serde::de::DeserializeOwned>(
        frame: &RawFrame,
    ) -> Result<T, String> {
        if frame.kind != FrameKind::Response {
            return Err(format!(
                "expected response, got {:?}: {}",
                frame.kind,
                String::from_utf8_lossy(&frame.json)
            ));
        }
        let env: ResponseEnvelope =
            serde_json::from_slice(&frame.json)
                .map_err(|e| e.to_string())?;
        serde_json::from_value(env.r).map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn view_lifecycle_snap_expired_grew_and_seen_merge()
    -> Result<(), String> {
        let dir = test_dir("lifecycle");
        let state = make_state(&dir);
        let (sid, gid) = seed_group(&state.meta_db_file, 15)?;
        let mut ev_rx = state.events.subscribe();

        // Open view (all unread = 15, unseen = 15).
        let open_frame = handle_view_open(
            1,
            json!({"group": gid.get(), "all": false}),
            &state,
            "sess-a",
        )
        .await;
        let opened: ViewOpenResult = decode_resp(&open_frame)?;
        assert_eq!(opened.snap, 1);
        assert_eq!(opened.total, 15);
        assert_eq!(opened.unseen, 15);
        assert_eq!(opened.cols.len(), 9);

        // Fetch window anchored at first unread.
        let win1 = handle_view_window(
            2,
            json!({
                "view": opened.view,
                "snap": 1,
                "at": "first-unread",
                "before": 2,
                "after": 5
            }),
            &state,
            "sess-a",
        )
        .await;
        let win1_val: serde_json::Value = decode_resp(&win1)?;
        assert_eq!(win1_val["snap"], 1);
        assert_eq!(win1_val["total"], 15);
        let anchor_aid = win1_val["anchor"]
            .as_i64()
            .ok_or_else(|| "missing anchor".to_owned())?;

        // Insert 3 new articles -> notify_group_updated pushes snap 2
        // and broadcasts view.grew without mutating snap 1.
        {
            let w = StoreWriter::open(&state.meta_db_file)
                .map_err(|e| e.to_string())?;
            let new_rows: Vec<_> = (16..=18)
                .map(|i| {
                    let line = format!(
                        concat!(
                            "comp.views\t{0}\tNew {0}\t",
                            "Bob <b@v.test>\t",
                            "Thu, 01 Jan 2026 01:00:{0:02} +0000\t",
                            "<msg{0}@v.test>\t\t100\t8\t",
                            "Xref: local comp.views:{0}"
                        ),
                        i
                    );
                    parse_overview_tsv_line(&line)
                })
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| "bad new rows".to_owned())?;
            import_and_stitch_overviews(&w, sid, new_rows)
                .map_err(|e| e.to_string())?;
            w.shutdown().map_err(|e| e.to_string())?;
        }

        notify_group_updated(&state, gid).await;
        let ev_frame = ev_rx
            .try_recv()
            .map_err(|e| format!("missing view.grew: {e}"))?;
        let ev_env: EventEnvelope =
            serde_json::from_slice(&ev_frame.json)
                .map_err(|e| e.to_string())?;
        assert_eq!(ev_env.m, "view.grew");
        let grew: ViewGrewEvent = serde_json::from_value(ev_env.p)
            .map_err(|e| e.to_string())?;
        assert_eq!(grew.view, opened.view);
        assert_eq!(grew.snap_next, 2);
        assert_eq!(grew.pending, 3);

        // Old snap 1 is still readable and still has total 15.
        let win1_again = handle_view_window(
            3,
            json!({
                "view": opened.view,
                "snap": 1,
                "anchor": anchor_aid,
                "before": 2,
                "after": 5
            }),
            &state,
            "sess-a",
        )
        .await;
        let w1_val: serde_json::Value = decode_resp(&win1_again)?;
        assert_eq!(w1_val["total"], 15);
        assert_eq!(w1_val["anchor"], anchor_aid);

        // Push snap 3 so snap 1 is evicted -> snap_expired with
        // current_snap == 3.
        {
            let w = StoreWriter::open(&state.meta_db_file)
                .map_err(|e| e.to_string())?;
            let line = concat!(
                "comp.views\t19\tNew 19\tBob <b@v.test>\t",
                "Thu, 01 Jan 2026 01:05:00 +0000\t",
                "<msg19@v.test>\t\t100\t8\t",
                "Xref: local comp.views:19"
            );
            let parsed = parse_overview_tsv_line(line)
                .ok_or_else(|| "bad row 19".to_owned())?;
            import_and_stitch_overviews(&w, sid, vec![parsed])
                .map_err(|e| e.to_string())?;
            w.shutdown().map_err(|e| e.to_string())?;
        }
        notify_group_updated(&state, gid).await;

        let expired = handle_view_window(
            4,
            json!({
                "view": opened.view,
                "snap": 1,
                "anchor": anchor_aid
            }),
            &state,
            "sess-a",
        )
        .await;
        assert_eq!(expired.kind, FrameKind::Error);
        let err_env: nnus_proto::ErrorEnvelope =
            serde_json::from_slice(&expired.json)
                .map_err(|e| e.to_string())?;
        assert_eq!(err_env.e.code, "snap_expired");
        let cur = err_env
            .e
            .data
            .as_ref()
            .and_then(|d| d["current_snap"].as_u64());
        assert_eq!(cur, Some(3));

        // Close with merge_seen=true -> merges all 19 visible artnums
        // into mark[Seen].
        let closed_f = handle_view_close(
            5,
            json!({"view": opened.view, "merge_seen": true}),
            &state,
            "sess-a",
        )
        .await;
        let closed: ViewCloseResult = decode_resp(&closed_f)?;
        assert!(closed.closed);
        assert_eq!(closed.seen_merged, 19);

        // Reopen: unseen count is now 0!
        let open2_f = handle_view_open(
            6,
            json!({"group": gid.get(), "all": false}),
            &state,
            "sess-a",
        )
        .await;
        let open2: ViewOpenResult = decode_resp(&open2_f)?;
        assert_eq!(open2.unseen, 0);

        // Ephemeral view must not merge seen on close.
        let w = StoreWriter::open(&state.meta_db_file)
            .map_err(|e| e.to_string())?;
        let line20 = concat!(
            "comp.views\t20\tNew 20\tBob <b@v.test>\t",
            "Thu, 01 Jan 2026 01:06:00 +0000\t",
            "<msg20@v.test>\t\t100\t8\t",
            "Xref: local comp.views:20"
        );
        let p20 = parse_overview_tsv_line(line20)
            .ok_or_else(|| "bad row 20".to_owned())?;
        import_and_stitch_overviews(&w, sid, vec![p20])
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;

        let eph_f = handle_view_open(
            7,
            json!({
                "group": gid.get(),
                "all": true,
                "ephemeral": true
            }),
            &state,
            "sess-a",
        )
        .await;
        let eph: ViewOpenResult = decode_resp(&eph_f)?;
        assert_eq!(eph.unseen, 1);
        let eph_close_f = handle_view_close(
            8,
            json!({"view": eph.view, "merge_seen": true}),
            &state,
            "sess-a",
        )
        .await;
        let eph_close: ViewCloseResult = decode_resp(&eph_close_f)?;
        assert_eq!(eph_close.seen_merged, 0);

        // Verify 8-view-per-session cap evicts LRU and returns
        // stale_view.
        let mut handles = Vec::new();
        for _ in 0..9 {
            let f = handle_view_open(
                9,
                json!({"group": gid.get(), "all": true}),
                &state,
                "sess-cap",
            )
            .await;
            let r: ViewOpenResult = decode_resp(&f)?;
            handles.push(r.view);
        }
        let evicted = handle_view_window(
            10,
            json!({"view": handles[0], "snap": 1}),
            &state,
            "sess-cap",
        )
        .await;
        assert_eq!(evicted.kind, FrameKind::Error);
        let evicted_err: nnus_proto::ErrorEnvelope =
            serde_json::from_slice(&evicted.json)
                .map_err(|e| e.to_string())?;
        assert_eq!(evicted_err.e.code, "stale_view");
        state.views.drop_session("sess-cap");

        // Disconnect drops remaining session views cleanly.
        assert_eq!(state.views.count(), 1);
        state.views.drop_session("sess-a");
        assert_eq!(state.views.count(), 0);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn view_next_goto_artnum_and_100k_scrolls_zero_drift()
    -> Result<(), String> {
        let dir = test_dir("random-scroll-100k");
        let state = make_state(&dir);
        let (_, gid) = seed_group(&state.meta_db_file, 200)?;

        // Mark even articles read so unread navigation skips them.
        {
            let w = StoreWriter::open(&state.meta_db_file)
                .map_err(|e| e.to_string())?;
            let evens: Vec<u32> =
                (2..=200).step_by(2).map(|n| n as u32).collect();
            w.apply_marks(gid, evens, MarkOp::Read)
                .map_err(|e| e.to_string())?;
            w.shutdown().map_err(|e| e.to_string())?;
        }

        let open_f = handle_view_open(
            1,
            json!({"group": gid.get(), "all": true}),
            &state,
            "sess-scroll",
        )
        .await;
        let opened: ViewOpenResult = decode_resp(&open_f)?;
        assert_eq!(opened.total, 200);
        assert_eq!(opened.unread, 100);

        // `G g` goto by artnum resolves directly to article #77.
        let goto_f = handle_view_window(
            2,
            json!({
                "view": opened.view,
                "snap": 1,
                "artnum": 77,
                "before": 3,
                "after": 3
            }),
            &state,
            "sess-scroll",
        )
        .await;
        let goto_v: serde_json::Value = decode_resp(&goto_f)?;
        let aid77 = goto_v["anchor"]
            .as_i64()
            .ok_or_else(|| "missing anchor for #77".to_owned())?;

        // `view.next` steps forward 3 unread articles.
        let next_f = handle_view_next(
            3,
            json!({
                "view": opened.view,
                "from": aid77,
                "dir": 1,
                "pred": "unread",
                "n": 3
            }),
            &state,
            "sess-scroll",
        )
        .await;
        let next_r: ViewNextResult = decode_resp(&next_f)?;
        assert!(next_r.aid.is_some());
        assert!(
            next_r.index
                > goto_v["index"].as_u64().map(|u| u as usize)
        );

        // 100,000 deterministic random anchored window scrolls:
        // verify zero anchor drift (effective anchor == requested
        // anchor, index == snapshot.index_of(anchor), start_index
        // aligns rows[index - start_index] == anchor).
        let reader = StoreReader::open(&state.meta_db_file)
            .map_err(|e| e.to_string())?;
        let entry_arc = state
            .views
            .get_owned(opened.view, "sess-scroll")
            .ok_or_else(|| "missing view".to_owned())?;
        let snap = {
            let g = entry_arc
                .lock()
                .map_err(|_| "poisoned".to_owned())?;
            g.ring.get_arc(1).map_err(|e| e.to_string())?
        };
        let entries = snap.entries();
        let len = entries.len();
        let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut anchor_idx = 0usize;
        for step in 0..100_000usize {
            // SplitMix64 step.
            rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            let r = z ^ (z >> 31);

            let delta = ((r % 41) as isize) - 20;
            anchor_idx =
                anchor_idx.saturating_add_signed(delta).min(len - 1);
            let target_aid = entries[anchor_idx].aid;
            let before = ((r >> 8) % 25) as usize;
            let after = ((r >> 16) % 50) as usize;
            let expected_start = anchor_idx.saturating_sub(before);
            let expected_end = anchor_idx
                .saturating_add(1)
                .saturating_add(after)
                .min(len);

            // Every 500th step run full SQLite slice hydration;
            // all 100k steps validate anchor & index bounds exactly.
            if step % 500 == 0 {
                let slice = snap
                    .slice_window(
                        &reader,
                        Some(Aid::new(i64::from(target_aid))),
                        WindowAnchorPos::First,
                        Some(anchor_idx),
                        before,
                        after,
                    )
                    .map_err(|e| e.to_string())?;
                assert_eq!(slice.anchor, target_aid);
                assert_eq!(slice.index, anchor_idx);
                assert!(!slice.fallback);
                assert_eq!(slice.start_index, expected_start);
                assert_eq!(
                    slice.rows.len(),
                    expected_end - expected_start
                );
                let rel = slice.index - slice.start_index;
                assert_eq!(slice.rows[rel].entry.aid, target_aid);
            } else {
                let resolved =
                    snap.index_of(Aid::new(i64::from(target_aid)));
                assert_eq!(resolved, Some(anchor_idx));
                assert_eq!(entries[anchor_idx].aid, target_aid);
            }
        }

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn view_process_and_marks_apply_four_branches_and_xref()
    -> Result<(), String> {
        let dir = test_dir("process-marks-xref");
        let db = dir.join("meta.sqlite");

        // Seed two NNTP groups with a crossposted article + series.
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sid = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let lines = [
            concat!(
                "comp.a\t1\tSeries [1/2] alpha\tAlice <a@ex>\t",
                "Thu, 01 Jan 2026 00:00:00 +0000\t<s1@ex>\t\t",
                "100\t10\tXref: local comp.a:1 comp.b:10"
            ),
            concat!(
                "comp.b\t10\tSeries [1/2] alpha\tAlice <a@ex>\t",
                "Thu, 01 Jan 2026 00:00:00 +0000\t<s1@ex>\t\t",
                "100\t10\tXref: local comp.a:1 comp.b:10"
            ),
            concat!(
                "comp.a\t2\tRe: Series [2/2] alpha\tBob <b@ex>\t",
                "Thu, 01 Jan 2026 00:01:00 +0000\t<s2@ex>\t<s1@ex>\t",
                "100\t12\tXref: local comp.a:2"
            ),
            concat!(
                "comp.a\t3\tUnrelated topic\tCarol <c@ex>\t",
                "Thu, 01 Jan 2026 00:02:00 +0000\t<s3@ex>\t\t",
                "100\t8\tXref: local comp.a:3"
            ),
            concat!(
                "comp.a\t4\tUnrelated topic\tDan <d@ex>\t",
                "Thu, 01 Jan 2026 00:03:00 +0000\t<s4@ex>\t\t",
                "100\t9\tXref: local comp.a:4"
            ),
        ];
        let parsed: Vec<_> = lines
            .iter()
            .map(|l| {
                parse_overview_tsv_line(l)
                    .ok_or_else(|| format!("bad overview: {l}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        import_and_stitch_overviews(&w, sid, parsed)
            .map_err(|e| e.to_string())?;
        let ga = w
            .ensure_group(sid, "comp.a", 0)
            .map_err(|e| e.to_string())?;
        let gb = w
            .ensure_group(sid, "comp.b", 0)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;

        let state = make_state(&dir);

        // Open views on both crossposted groups.
        let open_a = handle_view_open(
            1,
            json!({"group": ga.get(), "all": true, "sort": "artnum"}),
            &state,
            "s1",
        )
        .await;
        let va: ViewOpenResult = decode_resp(&open_a)?;
        assert_eq!(va.total, 4);

        let open_b = handle_view_open(
            2,
            json!({"group": gb.get(), "all": true, "sort": "artnum"}),
            &state,
            "s1",
        )
        .await;
        let vb: ViewOpenResult = decode_resp(&open_b)?;
        assert_eq!(vb.total, 1);

        let win_a = handle_view_window(
            3,
            json!({"view": va.view, "snap": 1, "at": "first"}),
            &state,
            "s1",
        )
        .await;
        let wj: serde_json::Value = decode_resp(&win_a)?;
        let rows = wj["rows"]
            .as_array()
            .ok_or_else(|| "missing rows".to_owned())?;
        let aids: Vec<i64> =
            rows.iter().filter_map(|r| r[0].as_i64()).collect();
        assert_eq!(aids.len(), 4);

        // 1. Subthread process mark (`T #`) on root `aids[0]` marks
        //    both `aids[0]` and its reply `aids[1]`.
        let p_thr = handle_view_process(
            4,
            json!({
                "view": va.view,
                "op": "thread-set",
                "targets": {"current": aids[0]}
            }),
            &state,
            "s1",
        )
        .await;
        let pr: ViewProcessResult = decode_resp(&p_thr)?;
        assert_eq!(pr.count, 2);
        assert_eq!(pr.resolved, vec![aids[0], aids[1]]);

        // 2. `marks.apply` with `process: true` marks both read,
        //    propagates Xref to `comp.b`, updates live `mflags` in
        //    `vb`, and consumes process marks onto the stack.
        let m_proc = handle_marks_apply(
            5,
            json!({
                "view": va.view,
                "targets": {"process": true},
                "op": "read"
            }),
            &state,
            "s1",
        )
        .await;
        let mr: MarksApplyResult = decode_resp(&m_proc)?;
        assert_eq!(mr.unread, 2);
        assert_eq!(mr.resolved, vec![aids[0], aids[1]]);
        assert_eq!(mr.xref, vec![(gb.get(), 0)]);
        assert_eq!(mr.process_count, 0);

        // Live `mflags` in sibling view `vb` now shows `MFLAG_UNREAD`
        // cleared immediately without reopening!
        let win_b = handle_view_window(
            6,
            json!({"view": vb.view, "snap": 1, "at": "first"}),
            &state,
            "s1",
        )
        .await;
        let wbj: serde_json::Value = decode_resp(&win_b)?;
        let b_mflags = wbj["rows"][0][3]
            .as_u64()
            .ok_or_else(|| "missing b mflags".to_owned())?;
        assert_eq!(b_mflags & u64::from(MFLAG_UNREAD), 0);

        // 3. `M P y` (`pop`) restores the consumed process set.
        let p_pop = handle_view_process(
            7,
            json!({"view": va.view, "op": "pop"}),
            &state,
            "s1",
        )
        .await;
        let popped: ViewProcessResult = decode_resp(&p_pop)?;
        assert_eq!(popped.count, 2);
        assert_eq!(popped.resolved, vec![aids[0], aids[1]]);

        // 4. `n` precedence beats active `process` set.
        let m_n = handle_marks_apply(
            8,
            json!({
                "view": va.view,
                "targets": {
                    "n": 1,
                    "process": true,
                    "current": aids[2]
                },
                "op": "tick"
            }),
            &state,
            "s1",
        )
        .await;
        let mr_n: MarksApplyResult = decode_resp(&m_n)?;
        assert_eq!(mr_n.resolved, vec![aids[2]]);
        assert_eq!(mr_n.process_count, 2);

        // 5. `M h` (`from-here`, unread-only) skips ticked `aids[2]`
        //    and marks only `aids[3]` read.
        let m_from = handle_marks_apply(
            9,
            json!({
                "view": va.view,
                "targets": {"current": aids[2]},
                "op": "read",
                "scope": "from-here"
            }),
            &state,
            "s1",
        )
        .await;
        let mr_from: MarksApplyResult = decode_resp(&m_from)?;
        assert_eq!(mr_from.resolved, vec![aids[3]]);
        assert_eq!(mr_from.unread, 1);

        // 6. Verify store invariants (unread + global_marks parity).
        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let rep = reader.verify().map_err(|e| e.to_string())?;
        assert!(rep.ok, "verify failed: {rep:?}");
        assert_eq!(rep.unread_mismatches, 0);
        assert!(rep.global_marks_exact);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[tokio::test]
    async fn marks_apply_10k_articles_within_budget()
    -> Result<(), String> {
        let dir = test_dir("marks-10k");
        let db = dir.join("meta.sqlite");
        let (_, gid) = seed_group(&db, 10_000)?;
        let state = make_state(&dir);

        let open = handle_view_open(
            1,
            json!({
                "group": gid.get(),
                "all": true,
                "sort": "artnum"
            }),
            &state,
            "s1",
        )
        .await;
        let vo: ViewOpenResult = decode_resp(&open)?;
        assert_eq!(vo.total, 10_000);

        let t0 = std::time::Instant::now();
        let res = handle_marks_apply(
            2,
            json!({
                "view": vo.view,
                "op": "read",
                "scope": "unread-only"
            }),
            &state,
            "s1",
        )
        .await;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let mr: MarksApplyResult = decode_resp(&res)?;
        assert_eq!(mr.resolved.len(), 10_000);
        assert_eq!(mr.unread, 0);
        eprintln!(
            "marks.apply 10k articles elapsed: {elapsed_ms:.2} ms"
        );

        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let rep = reader.verify().map_err(|e| e.to_string())?;
        assert!(rep.ok, "verify failed: {rep:?}");

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
