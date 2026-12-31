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

mod events;
mod limit;
mod limit_insert;
mod marks;
mod open;
mod process;
mod sort;
mod thread;
mod thread_edit;
mod window;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard};

use nnus_core::{Aid, GroupId};
use nnus_index::AidFilter;
use nnus_proto::{
    MarkOpWire, RpcErrorCode, SearchScopeWire, TargetsWire,
    ViewAnchorAtWire, ViewModeWire, ViewProcessFieldWire,
    ViewSortWire,
};
use nnus_store::{ArticleOrigin, MarkAction};
use nnus_thread::{
    HeaderSlab, MFLAG_DOWNLOADABLE, MFLAG_FETCHED, MFLAG_PERSISTENT,
    MFLAG_PROCESSABLE, MFLAG_UNREAD, MFLAG_UNSEEN, ProcessMarkState,
    SnapshotFilter, SnapshotMatchField, SortOrder, SortSpec,
    TargetIntent, ThreadSnapshot, ViewMode, ViewSnapRing,
    WindowAnchorPos, resolve_targets,
};

pub(crate) use self::events::notify_group_updated;
pub(crate) use self::limit::{
    handle_view_limit_pop, handle_view_limit_push,
};
pub(crate) use self::marks::handle_marks_apply;
pub(crate) use self::open::{handle_view_close, handle_view_open};
pub(crate) use self::process::handle_view_process;
pub(crate) use self::sort::handle_view_sort;
pub(crate) use self::thread::handle_view_thread;
pub(crate) use self::window::{handle_view_next, handle_view_window};

const MAX_VIEWS_PER_SESSION: usize = 8;
const MAX_WINDOW_SPAN: usize = 1_000;
const MAX_SLAB_BYTES_TOTAL: usize = 64 * 1024 * 1024;
const INLINE_COLLAPSE_THRESHOLD: usize = 4_096;

type CrosspostCache = Arc<(String, HashMap<u32, String>)>;
type ViewMap = HashMap<u64, Arc<StdMutex<ViewEntry>>>;

/// Lock a `ViewEntry` mutex, recovering cleanly from poisoning.
pub(super) fn lock_entry(
    entry: &StdMutex<ViewEntry>,
) -> MutexGuard<'_, ViewEntry> {
    match entry.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// Saved snapshot state pushed onto a view's `/ w` limit stack.
#[derive(Debug, Clone)]
pub(super) struct LimitFrame {
    pub(super) prev_uncollapsed: Arc<ThreadSnapshot>,
    pub(super) sort_gen: u64,
    pub(super) label: String,
}

/// Search metadata retained on ephemeral and saved search views for
/// `A W` origin warping, mark propagation, BM25 score projection,
/// and threading toggles.
#[derive(Debug, Clone)]
pub(crate) struct SearchViewMeta {
    pub(crate) query: String,
    pub(crate) scope: SearchScopeWire,
    pub(crate) scope_groups: Option<Vec<GroupId>>,
    pub(crate) origins: HashMap<u32, ArticleOrigin>,
    pub(crate) all_aids: Vec<u32>,
    pub(crate) scores: HashMap<u32, u8>,
    pub(crate) like_fallback: bool,
}

/// Specification passed to [`ViewManager::insert`] when registering a
/// newly opened group or search Summary view.
#[derive(Debug)]
pub(crate) struct ViewInsertSpec {
    pub(crate) session: String,
    pub(crate) group_id: GroupId,
    pub(crate) server_kind: String,
    pub(crate) group_kind: i64,
    pub(crate) read_only: bool,
    pub(crate) mode: ViewMode,
    pub(crate) sort: SortOrder,
    pub(crate) filter: SnapshotFilter,
    pub(crate) ephemeral: bool,
    pub(crate) search: Option<SearchViewMeta>,
    pub(crate) initial: ThreadSnapshot,
    pub(crate) header_slab: Option<Arc<HeaderSlab>>,
}

/// Mutable per-view state guarded by a mutex inside [`ViewManager`].
#[derive(Debug)]
pub(super) struct ViewEntry {
    pub(super) id: u64,
    pub(super) session: String,
    pub(super) group_id: GroupId,
    pub(super) server_kind: String,
    pub(super) group_kind: i64,
    pub(super) read_only: bool,
    pub(super) mode: ViewMode,
    pub(super) default_sort: SortOrder,
    pub(super) active_sort: Option<SortSpec>,
    pub(super) sort_gen: u64,
    pub(super) base_sort_gen: u64,
    pub(super) filter: SnapshotFilter,
    pub(super) ephemeral: bool,
    pub(super) search: Option<SearchViewMeta>,
    pub(super) collapsed_aids: HashSet<u32>,
    pub(super) referred_aids: HashSet<u32>,
    pub(super) process: ProcessMarkState,
    pub(super) ring: ViewSnapRing,
    pub(super) base_snap: Arc<ThreadSnapshot>,
    pub(super) uncollapsed_snap: Arc<ThreadSnapshot>,
    pub(super) limit_stack: Vec<LimitFrame>,
    pub(super) header_slab: Option<Arc<HeaderSlab>>,
    pub(super) crossposts: Option<CrosspostCache>,
    pub(super) pending_base:
        Option<(Arc<ThreadSnapshot>, Option<Arc<HeaderSlab>>)>,
    pub(super) last_access: u64,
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

    /// Propagate a [`MarkAction`] to `aids` across every unique
    /// snapshot cached by this view (ring, base, uncollapsed,
    /// pending, and limit frames).
    pub(super) fn apply_mflags_action_all(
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

    /// Apply raw mark flag bit set/clear masks to `aids` across
    /// every unique snapshot cached by this view.
    pub(super) fn apply_mflags_bits_all(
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

/// Snapshot rebuild parameters cloned out of a [`ViewEntry`] lock
/// before rebuilding on `spawn_blocking`.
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
    views: StdMutex<ViewMap>,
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

    fn lock_views(&self) -> MutexGuard<'_, ViewMap> {
        match self.views.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn entry_by_id(
        &self,
        view_id: u64,
    ) -> Option<Arc<StdMutex<ViewEntry>>> {
        self.lock_views().get(&view_id).map(Arc::clone)
    }

    fn all_entries(&self) -> Vec<Arc<StdMutex<ViewEntry>>> {
        self.lock_views().values().map(Arc::clone).collect()
    }

    fn for_each_entry(&self, mut f: impl FnMut(&ViewEntry)) {
        for arc in self.all_entries() {
            f(&lock_entry(&arc));
        }
    }

    fn for_each_group_entry(
        &self,
        gid: GroupId,
        mut f: impl FnMut(&ViewEntry),
    ) {
        self.for_each_entry(|g| {
            if g.group_id == gid {
                f(g);
            }
        });
    }

    fn touch_seq(&self) -> u64 {
        self.access_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Register a newly constructed view, evicting LRU views per
    /// session and trimming oldest header slabs above the RAM cap.
    pub(crate) fn insert(&self, spec: ViewInsertSpec) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let access = self.touch_seq();
        let initial_arc = Arc::new(spec.initial);
        let mut ring = ViewSnapRing::new();
        ring.push_with_uncollapsed(
            initial_arc.snap,
            Arc::clone(&initial_arc),
            Arc::clone(&initial_arc),
        );
        let session = spec.session;
        let entry = Arc::new(StdMutex::new(ViewEntry {
            id,
            session: session.clone(),
            group_id: spec.group_id,
            server_kind: spec.server_kind,
            group_kind: spec.group_kind,
            read_only: spec.read_only,
            mode: spec.mode,
            default_sort: spec.sort,
            active_sort: None,
            sort_gen: 0,
            base_sort_gen: 0,
            filter: spec.filter,
            ephemeral: spec.ephemeral,
            search: spec.search,
            collapsed_aids: HashSet::new(),
            referred_aids: HashSet::new(),
            process: ProcessMarkState::new(),
            ring,
            base_snap: Arc::clone(&initial_arc),
            uncollapsed_snap: initial_arc,
            limit_stack: Vec::new(),
            header_slab: spec.header_slab,
            crossposts: None,
            pending_base: None,
            last_access: access,
        }));

        let mut map = self.lock_views();
        Self::evict_session_lru(&mut map, &session);
        map.insert(id, entry);
        Self::evict_header_slabs(&map, id);
        id
    }

    fn evict_session_lru(map: &mut ViewMap, session: &str) {
        let mut sess_views: Vec<(u64, u64)> = map
            .values()
            .filter_map(|arc| {
                let g = lock_entry(arc);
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
    }

    fn evict_header_slabs(map: &ViewMap, keep_id: u64) {
        let mut slab_views: Vec<(u64, u64, usize)> = map
            .values()
            .filter_map(|arc| {
                let g = lock_entry(arc);
                let bytes = g
                    .header_slab
                    .as_ref()
                    .map_or(0, |s| s.approx_bytes());
                (bytes > 0).then_some((g.id, g.last_access, bytes))
            })
            .collect();
        let mut total_slab: usize =
            slab_views.iter().map(|&(_, _, b)| b).sum();
        if total_slab <= MAX_SLAB_BYTES_TOTAL {
            return;
        }
        slab_views.sort_unstable_by_key(|&(_, ts, _)| ts);
        for (vid, _, bytes) in slab_views {
            if total_slab <= MAX_SLAB_BYTES_TOTAL {
                break;
            }
            if vid == keep_id {
                continue;
            }
            if let Some(arc) = map.get(&vid) {
                lock_entry(arc).header_slab = None;
                total_slab = total_slab.saturating_sub(bytes);
            }
        }
    }

    /// Look up `view_id` owned by `session`, updating its LRU
    /// access sequence if present.
    pub(super) fn get_owned(
        &self,
        view_id: u64,
        session: &str,
    ) -> Option<Arc<StdMutex<ViewEntry>>> {
        let arc = self.entry_by_id(view_id)?;
        let mut guard = lock_entry(&arc);
        if guard.session != session {
            return None;
        }
        guard.last_access = self.touch_seq();
        drop(guard);
        Some(arc)
    }

    /// Remove and return `view_id` only if owned by `session`.
    pub(super) fn remove_owned(
        &self,
        view_id: u64,
        session: &str,
    ) -> Option<Arc<StdMutex<ViewEntry>>> {
        let mut map = self.lock_views();
        let owned = map
            .get(&view_id)
            .is_some_and(|arc| lock_entry(arc).session == session);
        if owned { map.remove(&view_id) } else { None }
    }

    /// Release all views owned by `session` on client disconnect.
    pub(crate) fn drop_session(&self, session: &str) {
        self.lock_views()
            .retain(|_, arc| lock_entry(arc).session != session);
    }

    /// Collect snapshot rebuild specifications for every non-search
    /// Summary view currently tracking `gid`.
    pub(super) fn specs_for_group(
        &self,
        gid: GroupId,
    ) -> Vec<RebuildSpec> {
        let mut out = Vec::new();
        self.for_each_group_entry(gid, |g| {
            if g.search.is_none() {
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
        });
        out
    }

    /// Advance `view_id` from `expected_prev_ver` to `next_snap`
    /// (staging `pending_base` if a limit stack is active) and
    /// return the new snapshot version on success.
    pub(super) fn push_next_snapshot(
        &self,
        view_id: u64,
        expected_prev_ver: u64,
        next_snap: ThreadSnapshot,
        next_slab: Option<Arc<HeaderSlab>>,
    ) -> Option<u64> {
        let arc = self.entry_by_id(view_id)?;
        let mut g = lock_entry(&arc);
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
            g.ring.push_with_uncollapsed(ver, visible, next_arc);
            Some(ver)
        } else {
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
        if !aids.is_empty()
            && let Some(arc) = self.get_owned(view_id, session)
        {
            lock_entry(&arc).apply_mflags_action_all(aids, action);
        }
    }

    /// Update live `mflags` in every open view targeting `gid`.
    pub(crate) fn apply_live_mflags_for_group(
        &self,
        gid: GroupId,
        aids: &[u32],
        action: MarkAction,
    ) {
        if !aids.is_empty() {
            self.for_each_group_entry(gid, |g| {
                g.apply_mflags_action_all(aids, action);
            });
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
        self.for_each_group_entry(gid, |g| {
            g.apply_mflags_bits_all(aids, set_bits, clear_bits);
        });
    }

    /// Look up `(group_id, ephemeral)` for an owned view handle.
    pub(crate) fn view_group_and_ephemeral(
        &self,
        view_id: u64,
        session: &str,
    ) -> Option<(GroupId, bool)> {
        let arc = self.get_owned(view_id, session)?;
        let g = lock_entry(&arc);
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
        lock_entry(&arc).search.clone()
    }

    /// Return the current unread count of `view_id`, if live.
    pub(crate) fn unread_count_for_view(
        &self,
        view_id: u64,
    ) -> Option<i64> {
        let arc = self.entry_by_id(view_id)?;
        lock_entry(&arc)
            .ring
            .current_snapshot()
            .map(|s| s.unread_count() as i64)
    }

    /// Collect all real `aid`s in `view_id`'s active snapshot into an
    /// [`AidFilter`] for `within_view` search evaluation.
    pub(crate) fn real_aids_bitmap(
        &self,
        view_id: u64,
        session: &str,
    ) -> Option<AidFilter> {
        let arc = self.get_owned(view_id, session)?;
        let g = lock_entry(&arc);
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
        if !aids.is_empty()
            && let Some(arc) = self.entry_by_id(view_id)
        {
            lock_entry(&arc).apply_mflags_action_all(aids, action);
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
        if let Some(arc) = self.entry_by_id(view_id) {
            lock_entry(&arc).apply_mflags_bits_all(&[aid], 0, clear);
        }
    }

    /// Mark `MFLAG_FETCHED` across all live views containing `aid`.
    pub(crate) fn set_fetched_bit_for_aid(&self, aid: u32) {
        self.for_each_entry(|g| {
            g.apply_mflags_bits_all(&[aid], MFLAG_FETCHED, 0);
        });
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
        self.for_each_entry(|g| {
            g.apply_mflags_bits_all(aids, set_bits, clear_bits);
        });
    }

    /// Clear `MFLAG_FETCHED` across live views after local expiry.
    pub(crate) fn clear_fetched_bit_for_aids(&self, aids: &[u32]) {
        if !aids.is_empty() {
            self.for_each_entry(|g| {
                g.apply_mflags_bits_all(aids, 0, MFLAG_FETCHED);
            });
        }
    }

    /// Set `MFLAG_FETCHED` and clear `MFLAG_DOWNLOADABLE` across all
    /// live views after `agent.fetch` completes.
    pub(crate) fn mark_aids_fetched_and_clear_downloadable(
        &self,
        aids: &[u32],
    ) {
        if !aids.is_empty() {
            self.for_each_entry(|g| {
                g.apply_mflags_bits_all(
                    aids,
                    MFLAG_FETCHED,
                    MFLAG_DOWNLOADABLE,
                );
            });
        }
    }

    /// Remove process marks for `aids` on `view_id` after `J s`
    /// downloads them into `Pool::Cache`.
    pub(crate) fn clear_process_marks_for_aids(
        &self,
        view_id: u64,
        aids: &[u32],
    ) {
        if let Some(arc) = self.entry_by_id(view_id) {
            lock_entry(&arc).process.clear_many(aids);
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
        let mut g = lock_entry(&arc);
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
        let g = lock_entry(&arc);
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
        let g = lock_entry(&arc);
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
        self.for_each_group_entry(gid, |g| {
            g.apply_mflags_bits_all(&[aid], 0, clear);
        });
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
        let g = lock_entry(&arc);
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
        let mut g = lock_entry(&arc);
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
        let mut g = lock_entry(&arc);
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
        g.ring.push_with_uncollapsed(ver, visible, uncollapsed);
        Some(ver)
    }

    #[cfg(test)]
    pub(super) fn count(&self) -> usize {
        self.lock_views().len()
    }

    /// Return the owning `group_info.id` for `view_id` owned by
    /// `session`, if open.
    pub(crate) fn group_id_for_view(
        &self,
        view_id: u64,
        session: &str,
    ) -> Option<GroupId> {
        let entry = self.get_owned(view_id, session)?;
        let g = lock_entry(&entry);
        Some(g.group_id)
    }

    /// Resolve Process/Prefix or explicit `aids` targets inside
    /// `view_id` for `article.{move,copy,delete}`, consuming process
    /// marks when the process-set branch matched and `clear_process`
    /// is `true`.
    pub(crate) fn resolve_transfer_targets(
        &self,
        view_id: u64,
        session: &str,
        targets: Option<&TargetsWire>,
        explicit_aids: &[i64],
        clear_process: bool,
    ) -> Result<(GroupId, Vec<Aid>), (RpcErrorCode, String)> {
        let Some(entry) = self.get_owned(view_id, session) else {
            return Err((
                RpcErrorCode::StaleView,
                format!("view {view_id} is closed or invalid"),
            ));
        };
        let mut g = lock_entry(&entry);
        let gid = g.group_id;
        if !explicit_aids.is_empty() {
            let aids = explicit_aids
                .iter()
                .copied()
                .filter(|&a| a > 0)
                .map(Aid::new)
                .collect();
            return Ok((gid, aids));
        }
        let Some(snap) = g.ring.current_arc() else {
            return Err((
                RpcErrorCode::StaleView,
                format!("view {view_id} has no active snapshot"),
            ));
        };
        let default_targets = TargetsWire::default();
        let tw = targets.unwrap_or(&default_targets);
        let (resolved_u32, used_proc) =
            resolve_wire_targets(&snap, tw, &g.process, false);
        if clear_process && used_proc {
            g.process.consume();
        }
        let aids = resolved_u32
            .into_iter()
            .map(|a| Aid::new(i64::from(a)))
            .collect();
        Ok((gid, aids))
    }
}

pub(super) const fn map_mode(mode: ViewModeWire) -> ViewMode {
    match mode {
        ViewModeWire::Threaded => ViewMode::Threaded,
        ViewModeWire::Flat => ViewMode::Flat,
    }
}

pub(super) const fn map_mode_wire(mode: ViewMode) -> ViewModeWire {
    match mode {
        ViewMode::Threaded => ViewModeWire::Threaded,
        ViewMode::Flat => ViewModeWire::Flat,
    }
}

pub(super) fn visible_from_uncollapsed(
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

pub(super) const fn map_sort(sort: ViewSortWire) -> SortOrder {
    match sort {
        ViewSortWire::Activity => SortOrder::Activity,
        ViewSortWire::Date => SortOrder::Date,
        ViewSortWire::Artnum => SortOrder::Artnum,
    }
}

pub(super) const fn map_anchor_at(
    at: ViewAnchorAtWire,
) -> WindowAnchorPos {
    match at {
        ViewAnchorAtWire::FirstUnread => WindowAnchorPos::UnreadFirst,
        ViewAnchorAtWire::First => WindowAnchorPos::First,
        ViewAnchorAtWire::Last => WindowAnchorPos::Last,
    }
}

pub(super) const fn map_mark_op(op: MarkOpWire) -> MarkAction {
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

pub(super) const fn map_match_field(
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
pub(super) fn resolve_wire_targets(
    snap: &ThreadSnapshot,
    targets: &TargetsWire,
    process: &ProcessMarkState,
    region_unread_only: bool,
) -> (Vec<u32>, bool) {
    if let Some(ref raw_aids) = targets.article_ids {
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

pub(super) fn filter_real_aids(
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

pub(super) fn to_i64_vec(aids: &[u32]) -> Vec<i64> {
    aids.iter().map(|&a| i64::from(a)).collect()
}
