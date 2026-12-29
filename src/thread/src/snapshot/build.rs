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

//! Group and search snapshot construction, mark-filter evaluation,
//! sparse ancestor stitching, and `derive_subset` / collapse
//! rebuilds.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicU16;

use nnus_core::GroupId;
use nnus_store::{
    ArticleMark, ArticleOrigin, GlobalMarkKind, StoreError,
    StoreReader,
};
use roaring::RoaringBitmap;

use super::assemble::{
    AssemblySpec, assemble_threaded_snapshot, build_flat_snapshot,
};
use super::{
    HeaderSlab, MFLAG_DORMANT, MFLAG_DOWNLOADABLE, MFLAG_EXPIRABLE,
    MFLAG_FETCHED, MFLAG_FORWARDED, MFLAG_KILLED, MFLAG_PERSISTENT,
    MFLAG_REPLIED, MFLAG_SAVED, MFLAG_SPARSE, MFLAG_TICKED,
    MFLAG_UNREAD, MFLAG_UNSEEN, RawRow, SearchSnapshotSpec,
    SnapshotEntry, SnapshotFilter, SnapshotSpec, SortOrder,
    TFLAG_TREE_COLLAPSED, TFLAG_TREE_HAS_CHILDREN,
    TFLAG_TREE_LAST_CHILD, TREE_BIT_COLLAPSED, TREE_BIT_HAS_CHILDREN,
    TREE_BIT_LAST_CHILD, ThreadSnapshot, ViewMode,
};
use crate::ThreadError;

impl ThreadSnapshot {
    /// Build a versioned DFS or flat snapshot for `group_id` using a
    /// read-only WAL [`StoreReader`].
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] if the group does not exist or any
    /// SQLite query fails.
    pub fn build(
        reader: &StoreReader,
        group_id: GroupId,
        snap: u64,
        mode: ViewMode,
        sort: SortOrder,
        collapsed_roots: &HashSet<u32>,
    ) -> Result<Self, ThreadError> {
        Self::build_filtered(
            reader,
            group_id,
            snap,
            mode,
            sort,
            collapsed_roots,
            SnapshotFilter::all(),
        )
    }

    /// Build a versioned DFS or flat snapshot for `group_id` with an
    /// explicit [`SnapshotFilter`] using a read-only WAL
    /// [`StoreReader`].
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] if the group does not exist or any
    /// SQLite query fails.
    pub fn build_filtered(
        reader: &StoreReader,
        group_id: GroupId,
        snap: u64,
        mode: ViewMode,
        sort: SortOrder,
        collapsed_roots: &HashSet<u32>,
        filter: SnapshotFilter,
    ) -> Result<Self, ThreadError> {
        let empty = HashSet::new();
        Self::build_with_spec(
            reader,
            &SnapshotSpec {
                group_id,
                snap,
                mode,
                sort,
                collapsed_roots,
                filter,
                extra_aids: &empty,
            },
        )
    }

    /// Build a versioned DFS or flat snapshot from [`SnapshotSpec`].
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] if the group does not exist or any
    /// SQLite query fails.
    pub fn build_with_spec(
        reader: &StoreReader,
        spec: &SnapshotSpec<'_>,
    ) -> Result<Self, ThreadError> {
        let (s, _) = build_group_snapshot(reader, spec, false)?;
        Ok(s)
    }

    /// Build a versioned snapshot together with a compact
    /// [`HeaderSlab`] in a single SQLite pass for sub-10ms regex
    /// limit filtering on large groups.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] if the group does not exist or any
    /// SQLite query fails.
    pub fn build_with_headers(
        reader: &StoreReader,
        spec: &SnapshotSpec<'_>,
    ) -> Result<(Self, HeaderSlab), ThreadError> {
        let (s, slab) = build_group_snapshot(reader, spec, true)?;
        Ok((s, slab.unwrap_or_default()))
    }

    /// Build a versioned snapshot and [`HeaderSlab`] over an explicit
    /// list of search-matched `aids`, stitching parent/child threads
    /// among the matched set and computing accurate global or
    /// group-scoped `mflags`.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] on SQLite query failure.
    pub fn build_search_with_headers(
        reader: &StoreReader,
        spec: &SearchSnapshotSpec<'_>,
    ) -> Result<(Self, HeaderSlab), ThreadError> {
        let global_marks = if spec.scoped_groups {
            None
        } else {
            Some(reader.load_global_marks()?)
        };
        build_search_snapshot(reader, spec, global_marks.as_ref())
            .map_err(ThreadError::from)
    }

    /// Derive a new subset [`ThreadSnapshot`] purely in memory from
    /// `keep_mask` (aligned 1-to-1 with `self.entries()`) in O(N)
    /// time with zero SQLite queries.
    ///
    /// Excluded ancestors transparently reparent surviving children
    /// to their nearest surviving ancestor (or promote to root),
    /// recomputing `depth`, `root`, `tree_bits`, and wire `tflags`
    /// while preserving current live `mflags`.
    #[must_use]
    pub fn derive_subset(
        &self,
        next_snap: u64,
        keep_mask: &[bool],
        collapsed_roots: &HashSet<u32>,
    ) -> Self {
        let kept_hint = keep_mask.iter().filter(|&&b| b).count();
        if self.mode == ViewMode::Flat {
            let mut entries: Vec<SnapshotEntry> =
                Vec::with_capacity(kept_hint);
            let mut live_mflags = Vec::with_capacity(kept_hint);
            let mut aid_to_index = HashMap::with_capacity(kept_hint);
            for (i, &orig) in self.entries.iter().enumerate() {
                if !keep_mask.get(i).copied().unwrap_or(false) {
                    continue;
                }
                let mf = self.mflags_at(i);
                let pos = entries.len() as u32;
                aid_to_index.insert(orig.aid, pos);
                let mut e = orig;
                e.mflags = mf;
                e.parent = 0;
                e.root = orig.aid;
                e.depth = 0;
                e.tree_bits = TREE_BIT_LAST_CHILD;
                e.tflags =
                    (orig.tflags & 0x00ff) | TFLAG_TREE_LAST_CHILD;
                entries.push(e);
                live_mflags.push(AtomicU16::new(mf));
            }
            return Self {
                snap: next_snap,
                group_id: self.group_id,
                epoch: self.epoch,
                mode: self.mode,
                sort: self.sort,
                entries,
                live_mflags,
                aid_to_index,
                hidden_parents: HashMap::new(),
            };
        }

        // Single-pass DFS ancestor-stack reparenting.
        // Stack: (orig_depth, aid, new_depth, new_idx, new_root)
        let mut anc_stack: Vec<(u16, u32, u16, usize, u32)> =
            Vec::with_capacity(64);
        let mut entries: Vec<SnapshotEntry> =
            Vec::with_capacity(kept_hint);
        let mut parent_pos: Vec<u32> = Vec::with_capacity(kept_hint);
        let mut last_child_of: Vec<u32> =
            Vec::with_capacity(kept_hint);

        for (i, &orig) in self.entries.iter().enumerate() {
            while anc_stack
                .last()
                .is_some_and(|&(od, _, _, _, _)| od >= orig.depth)
            {
                anc_stack.pop();
            }
            if !keep_mask.get(i).copied().unwrap_or(false) {
                continue;
            }
            let mf = self.mflags_at(i);
            let new_idx = entries.len();
            let (new_parent, new_depth, new_root, p_idx) =
                if let Some(&(_, p_aid, p_depth, p_new_idx, p_root)) =
                    anc_stack.last()
                {
                    (
                        p_aid,
                        p_depth.saturating_add(1),
                        p_root,
                        p_new_idx as u32,
                    )
                } else {
                    (0, 0, orig.aid, u32::MAX)
                };
            if p_idx != u32::MAX {
                let pi = p_idx as usize;
                entries[pi].tree_bits |= TREE_BIT_HAS_CHILDREN;
                entries[pi].tflags |= TFLAG_TREE_HAS_CHILDREN;
                last_child_of[pi] = new_idx as u32;
            }
            let base_tflags = orig.tflags & 0x00ff;
            let (tree_bits, wire_tflags) = if new_depth == 0 {
                (
                    TREE_BIT_LAST_CHILD,
                    base_tflags | TFLAG_TREE_LAST_CHILD,
                )
            } else {
                (0, base_tflags)
            };
            entries.push(SnapshotEntry {
                aid: orig.aid,
                artnum: orig.artnum,
                root: new_root,
                parent: new_parent,
                date: orig.date,
                depth: new_depth,
                tflags: wire_tflags,
                mflags: mf,
                tree_bits,
            });
            parent_pos.push(p_idx);
            last_child_of.push(u32::MAX);
            anc_stack.push((
                orig.depth, orig.aid, new_depth, new_idx, new_root,
            ));
        }

        for &lc in &last_child_of {
            if lc != u32::MAX {
                let idx = lc as usize;
                entries[idx].tree_bits |= TREE_BIT_LAST_CHILD;
                entries[idx].tflags |= TFLAG_TREE_LAST_CHILD;
            }
        }
        drop(parent_pos);
        drop(last_child_of);

        // Apply optional arbitrary-depth collapsed nodes, preserving
        // hidden parent chains for anchor fallback.
        let mut hidden_parents = HashMap::new();
        if !collapsed_roots.is_empty() && !entries.is_empty() {
            let mut visible = Vec::with_capacity(entries.len());
            let mut hide_depth: Option<u16> = None;
            for mut e in entries {
                if let Some(hd) = hide_depth {
                    if e.depth > hd {
                        if e.parent != 0 {
                            hidden_parents.insert(e.aid, e.parent);
                        }
                        continue;
                    }
                    hide_depth = None;
                }
                if collapsed_roots.contains(&e.aid)
                    && e.has_children()
                {
                    e.tree_bits |= TREE_BIT_COLLAPSED;
                    e.tflags |= TFLAG_TREE_COLLAPSED;
                    hide_depth = Some(e.depth);
                }
                visible.push(e);
            }
            entries = visible;
        }

        let mut aid_to_index = HashMap::with_capacity(entries.len());
        let mut live_mflags = Vec::with_capacity(entries.len());
        for (idx, e) in entries.iter().enumerate() {
            aid_to_index.insert(e.aid, idx as u32);
            live_mflags.push(AtomicU16::new(e.mflags));
        }
        Self {
            snap: next_snap,
            group_id: self.group_id,
            epoch: self.epoch,
            mode: self.mode,
            sort: self.sort,
            entries,
            live_mflags,
            aid_to_index,
            hidden_parents,
        }
    }

    /// Construct a [`ThreadSnapshot`] from precomputed entries
    /// (internal helper shared by the sorting engine).
    #[must_use]
    pub(crate) fn from_entries(
        snap: u64,
        group_id: GroupId,
        epoch: i64,
        mode: ViewMode,
        sort: SortOrder,
        entries: Vec<SnapshotEntry>,
        hidden_parents: HashMap<u32, u32>,
    ) -> Self {
        let mut aid_to_index = HashMap::with_capacity(entries.len());
        let mut live_mflags = Vec::with_capacity(entries.len());
        for (idx, e) in entries.iter().enumerate() {
            aid_to_index.insert(e.aid, idx as u32);
            live_mflags.push(AtomicU16::new(e.mflags));
        }
        Self {
            snap,
            group_id,
            epoch,
            mode,
            sort,
            entries,
            live_mflags,
            aid_to_index,
            hidden_parents,
        }
    }

    /// Derive a collapsed view of an uncollapsed [`ThreadSnapshot`]
    /// purely in memory in a single O(N) pass.
    ///
    /// Supports collapsing any node with children at arbitrary
    /// depth, recording hidden parent links for `anchor_fallback`
    /// and copying current live `mflags`.
    #[must_use]
    pub fn apply_collapse(
        &self,
        next_snap: u64,
        collapsed_aids: &HashSet<u32>,
    ) -> Self {
        let mut visible = Vec::with_capacity(self.entries.len());
        let mut hidden_parents = HashMap::new();
        let mut hide_depth: Option<u16> = None;

        for (idx, &orig) in self.entries.iter().enumerate() {
            if let Some(hd) = hide_depth {
                if orig.depth > hd {
                    if orig.parent != 0 {
                        hidden_parents.insert(orig.aid, orig.parent);
                    }
                    continue;
                }
                hide_depth = None;
            }
            let mut e = orig;
            e.mflags = self.mflags_at(idx);
            e.tree_bits &= !TREE_BIT_COLLAPSED;
            e.tflags &= !TFLAG_TREE_COLLAPSED;
            if self.mode == ViewMode::Threaded
                && collapsed_aids.contains(&e.aid)
                && e.has_children()
            {
                e.tree_bits |= TREE_BIT_COLLAPSED;
                e.tflags |= TFLAG_TREE_COLLAPSED;
                hide_depth = Some(e.depth);
            }
            visible.push(e);
        }

        Self::from_entries(
            next_snap,
            self.group_id,
            self.epoch,
            self.mode,
            self.sort,
            visible,
            hidden_parents,
        )
    }
}

const fn state_mflags(state: i64) -> u16 {
    if state == 0 {
        MFLAG_SPARSE
    } else if state == 2 {
        MFLAG_FETCHED
    } else if state == 3 {
        MFLAG_PERSISTENT | MFLAG_FETCHED
    } else {
        0
    }
}

fn compute_group_mflags(
    marks: &[RoaringBitmap; 10],
    num32: u32,
    state: i64,
) -> u16 {
    let mut mflags = state_mflags(state);
    if !marks[ArticleMark::Read as usize].contains(num32) {
        mflags |= MFLAG_UNREAD;
    }
    if marks[ArticleMark::Ticked as usize].contains(num32) {
        mflags |= MFLAG_TICKED;
    }
    if marks[ArticleMark::Dormant as usize].contains(num32) {
        mflags |= MFLAG_DORMANT;
    }
    if marks[ArticleMark::Expirable as usize].contains(num32) {
        mflags |= MFLAG_EXPIRABLE;
    }
    if marks[ArticleMark::Replied as usize].contains(num32) {
        mflags |= MFLAG_REPLIED;
    }
    if marks[ArticleMark::Forwarded as usize].contains(num32) {
        mflags |= MFLAG_FORWARDED;
    }
    if marks[ArticleMark::Saved as usize].contains(num32) {
        mflags |= MFLAG_SAVED;
    }
    if !marks[ArticleMark::Seen as usize].contains(num32) {
        mflags |= MFLAG_UNSEEN;
    }
    if marks[ArticleMark::Killed as usize].contains(num32) {
        mflags |= MFLAG_KILLED;
    }
    if marks[ArticleMark::Downloadable as usize].contains(num32) {
        mflags |= MFLAG_DOWNLOADABLE;
    }
    mflags
}

fn compute_search_mflags(
    aid32: u32,
    state: i64,
    origins: &[ArticleOrigin],
    group_marks_cache: &HashMap<i64, [RoaringBitmap; 10]>,
    global_marks: Option<&nnus_store::GlobalMarks>,
) -> u16 {
    let mut mflags = state_mflags(state);
    if let Some(gm) = global_marks {
        if !gm.bitmap(GlobalMarkKind::ReadAll).contains(aid32) {
            mflags |= MFLAG_UNREAD;
        }
        if gm.bitmap(GlobalMarkKind::TickedAny).contains(aid32) {
            mflags |= MFLAG_TICKED;
        }
        if gm.bitmap(GlobalMarkKind::DormantAny).contains(aid32) {
            mflags |= MFLAG_DORMANT;
        }
        if gm.bitmap(GlobalMarkKind::Persistent).contains(aid32) {
            mflags |= MFLAG_PERSISTENT | MFLAG_FETCHED;
        }
        for orig in origins {
            if let Some(bms) =
                group_marks_cache.get(&orig.group_id.get())
            {
                let n = orig.artnum;
                if bms[ArticleMark::Expirable as usize].contains(n) {
                    mflags |= MFLAG_EXPIRABLE;
                }
                if bms[ArticleMark::Replied as usize].contains(n) {
                    mflags |= MFLAG_REPLIED;
                }
                if bms[ArticleMark::Forwarded as usize].contains(n) {
                    mflags |= MFLAG_FORWARDED;
                }
                if bms[ArticleMark::Saved as usize].contains(n) {
                    mflags |= MFLAG_SAVED;
                }
                if !bms[ArticleMark::Seen as usize].contains(n) {
                    mflags |= MFLAG_UNSEEN;
                }
                if bms[ArticleMark::Killed as usize].contains(n) {
                    mflags |= MFLAG_KILLED;
                }
                if bms[ArticleMark::Downloadable as usize].contains(n)
                {
                    mflags |= MFLAG_DOWNLOADABLE;
                }
            }
        }
    } else {
        for orig in origins {
            if let Some(bms) =
                group_marks_cache.get(&orig.group_id.get())
            {
                mflags |=
                    compute_group_mflags(bms, orig.artnum, state);
            }
        }
    }
    mflags
}

fn apply_snapshot_filter(
    raw: &mut Vec<RawRow>,
    aid_to_raw: &mut HashMap<u32, usize>,
    slab: &mut Option<HeaderSlab>,
    filter: SnapshotFilter,
    extra_aids: &HashSet<u32>,
) {
    let mut forced_extra: Vec<RawRow> = Vec::new();
    if filter.include_all_ticked
        || filter.include_all_dormant
        || !extra_aids.is_empty()
    {
        for r in raw.iter() {
            let want_t = filter.include_all_ticked
                && (r.mflags & MFLAG_TICKED) != 0;
            let want_d = filter.include_all_dormant
                && (r.mflags & MFLAG_DORMANT) != 0;
            if want_t || want_d || extra_aids.contains(&r.aid) {
                forced_extra.push(RawRow {
                    aid: r.aid,
                    num: r.num,
                    parent: r.parent,
                    root: r.root,
                    date: r.date,
                    tflags: r.tflags,
                    mflags: r.mflags,
                });
            }
        }
    }

    if !filter.include_read {
        let mut unread_roots: HashSet<u32> = HashSet::new();
        if !filter.include_all_dormant {
            for r in raw.iter() {
                if (r.mflags & MFLAG_UNREAD) != 0
                    && (r.mflags & MFLAG_DORMANT) == 0
                {
                    unread_roots.insert(r.root);
                }
            }
        }
        raw.retain(|r| {
            let is_ticked = (r.mflags & MFLAG_TICKED) != 0;
            let is_dormant = (r.mflags & MFLAG_DORMANT) != 0;
            let is_unread = (r.mflags & MFLAG_UNREAD) != 0;
            if is_ticked {
                true
            } else if is_dormant {
                filter.include_all_dormant
                    || unread_roots.contains(&r.root)
            } else {
                is_unread
            }
        });
    }

    if let Some(limit) = filter.limit_count {
        if limit == 0 {
            raw.clear();
        } else if limit > 0 {
            let keep = usize::try_from(limit).unwrap_or(usize::MAX);
            if raw.len() > keep {
                let drop_n = raw.len() - keep;
                raw.drain(0..drop_n);
            }
        } else {
            let keep = usize::try_from(limit.unsigned_abs())
                .unwrap_or(usize::MAX);
            raw.truncate(keep);
        }
    }

    if !forced_extra.is_empty() {
        let existing: HashSet<u32> =
            raw.iter().map(|r| r.aid).collect();
        let mut added = false;
        for extra in forced_extra {
            if !existing.contains(&extra.aid) {
                raw.push(extra);
                added = true;
            }
        }
        if added {
            raw.sort_unstable_by_key(|r| (r.num, r.aid));
        }
    }

    if filter.is_filtered() || !extra_aids.is_empty() {
        aid_to_raw.clear();
        aid_to_raw.reserve(raw.len() + extra_aids.len());
        for (idx, r) in raw.iter().enumerate() {
            aid_to_raw.insert(r.aid, idx);
        }
    }

    if let Some(sb) = slab {
        if raw.len().saturating_mul(2) < sb.len() {
            let keep: HashSet<u32> =
                raw.iter().map(|r| r.aid).collect();
            *sb = sb.compact_to(&keep);
        } else {
            sb.finalize_index();
        }
    }
}

fn append_external_referred_rows(
    reader: &StoreReader,
    extra_aids: &HashSet<u32>,
    raw: &mut Vec<RawRow>,
    aid_to_raw: &mut HashMap<u32, usize>,
    slab: &mut Option<HeaderSlab>,
) -> Result<(), StoreError> {
    if extra_aids.is_empty() {
        return Ok(());
    }
    let mut ext_ids: Vec<u32> = extra_aids
        .iter()
        .copied()
        .filter(|id| !aid_to_raw.contains_key(id))
        .collect();
    if ext_ids.is_empty() {
        return Ok(());
    }
    ext_ids.sort_unstable();
    let mut slab_dirty = false;
    for ext in reader.load_article_snapshot_rows(&ext_ids)? {
        if aid_to_raw.contains_key(&ext.aid) {
            continue;
        }
        if let Some(sb) = slab
            && sb.slot_of(ext.aid).is_none()
        {
            sb.push_raw(
                ext.aid,
                &ext.author,
                &ext.subject,
                ext.lines,
                ext.bytes,
                ext.extra.as_deref(),
            );
            slab_dirty = true;
        }
        let idx = raw.len();
        aid_to_raw.insert(ext.aid, idx);
        raw.push(RawRow {
            aid: ext.aid,
            num: 0,
            parent: ext.parent,
            root: ext.root,
            date: ext.date,
            tflags: ext.tflags,
            mflags: state_mflags(ext.state),
        });
    }
    if slab_dirty && let Some(sb) = slab {
        sb.finalize_index();
    }
    Ok(())
}

pub(super) fn reparent_through_missing(
    reader: &StoreReader,
    raw: &mut [RawRow],
    aid_to_raw: &HashMap<u32, usize>,
) -> Result<(), StoreError> {
    let mut resolved: HashMap<u32, u32> = HashMap::new();
    for r in raw.iter_mut() {
        if r.parent == 0 || aid_to_raw.contains_key(&r.parent) {
            continue;
        }
        r.parent = reader.resolve_nearest_included_parent(
            r.aid,
            r.parent,
            &mut resolved,
            |cand| aid_to_raw.contains_key(&cand),
        )?;
    }
    Ok(())
}

fn build_group_snapshot(
    reader: &StoreReader,
    spec: &SnapshotSpec<'_>,
    collect_headers: bool,
) -> Result<(ThreadSnapshot, Option<HeaderSlab>), StoreError> {
    let epoch =
        reader.group_epoch(spec.group_id)?.ok_or_else(|| {
            StoreError::NotFound(format!(
                "group {}",
                spec.group_id.get()
            ))
        })?;
    let marks = reader.load_all_group_marks(spec.group_id, epoch)?;

    let mut raw: Vec<RawRow> = Vec::new();
    let mut aid_to_raw: HashMap<u32, usize> = HashMap::new();
    let mut slab = collect_headers.then(HeaderSlab::new);

    reader.for_each_group_snapshot_row(
        spec.group_id,
        epoch,
        collect_headers,
        |row| {
            if aid_to_raw.contains_key(&row.aid) {
                return;
            }
            let mflags =
                compute_group_mflags(&marks, row.artnum, row.state);
            if let (Some(sb), Some(hdr)) = (&mut slab, row.headers) {
                sb.push_raw(
                    row.aid,
                    hdr.author,
                    hdr.subject,
                    hdr.lines,
                    hdr.bytes,
                    hdr.extra,
                );
            }
            let idx = raw.len();
            aid_to_raw.insert(row.aid, idx);
            raw.push(RawRow {
                aid: row.aid,
                num: row.artnum,
                parent: row.parent,
                root: row.root,
                date: row.date,
                tflags: row.tflags,
                mflags,
            });
        },
    )?;

    apply_snapshot_filter(
        &mut raw,
        &mut aid_to_raw,
        &mut slab,
        spec.filter,
        spec.extra_aids,
    );
    append_external_referred_rows(
        reader,
        spec.extra_aids,
        &mut raw,
        &mut aid_to_raw,
        &mut slab,
    )?;

    if spec.mode == ViewMode::Flat {
        return Ok((
            build_flat_snapshot(
                spec.group_id,
                epoch,
                spec.snap,
                spec.sort,
                raw,
            ),
            slab,
        ));
    }

    if !spec.filter.is_filtered() {
        let missing: Vec<u32> = raw
            .iter()
            .filter_map(|r| {
                (r.parent != 0 && !aid_to_raw.contains_key(&r.parent))
                    .then_some(r.parent)
            })
            .collect();
        if !missing.is_empty() {
            let present: HashSet<u32> =
                aid_to_raw.keys().copied().collect();
            for anc in reader
                .load_missing_thread_ancestors(missing, &present)?
            {
                if aid_to_raw.contains_key(&anc.aid) {
                    continue;
                }
                let idx = raw.len();
                aid_to_raw.insert(anc.aid, idx);
                raw.push(RawRow {
                    aid: anc.aid,
                    num: 0,
                    parent: anc.parent,
                    root: anc.root,
                    date: anc.date,
                    tflags: anc.tflags,
                    mflags: state_mflags(anc.state),
                });
            }
        }
    } else if !raw.is_empty() {
        reparent_through_missing(reader, &mut raw, &aid_to_raw)?;
    }

    let ctx = AssemblySpec {
        group_id: spec.group_id,
        epoch,
        snap: spec.snap,
        mode: spec.mode,
        sort: spec.sort,
        collapsed_roots: spec.collapsed_roots,
    };
    let (ts, _) = assemble_threaded_snapshot(&ctx, raw, &aid_to_raw);
    Ok((ts, slab))
}

fn build_search_snapshot(
    reader: &StoreReader,
    spec: &SearchSnapshotSpec<'_>,
    global_marks: Option<&nnus_store::GlobalMarks>,
) -> Result<(ThreadSnapshot, HeaderSlab), StoreError> {
    let mut slab = HeaderSlab::new();
    if spec.aids.is_empty() {
        return Ok((
            ThreadSnapshot::from_entries(
                spec.snap,
                spec.group_id,
                1,
                spec.mode,
                spec.sort,
                Vec::new(),
                HashMap::new(),
            ),
            slab,
        ));
    }

    let mut group_marks_cache: HashMap<i64, [RoaringBitmap; 10]> =
        HashMap::new();
    for origins in spec.origins_by_aid.values() {
        for orig in origins {
            let gid_i64 = orig.group_id.get();
            if group_marks_cache.contains_key(&gid_i64) {
                continue;
            }
            if let Some(ep) = reader.group_epoch(orig.group_id)? {
                let bms =
                    reader.load_all_group_marks(orig.group_id, ep)?;
                group_marks_cache.insert(gid_i64, bms);
            }
        }
    }

    let mut unique_aids: Vec<u32> =
        Vec::with_capacity(spec.aids.len());
    let mut seen: HashSet<u32> =
        HashSet::with_capacity(spec.aids.len());
    for &aid32 in spec.aids {
        if seen.insert(aid32) {
            unique_aids.push(aid32);
        }
    }

    let mut raw: Vec<RawRow> = Vec::with_capacity(unique_aids.len());
    let mut aid_to_raw: HashMap<u32, usize> =
        HashMap::with_capacity(unique_aids.len());
    for art in reader.load_article_snapshot_rows(&unique_aids)? {
        let origins = spec
            .origins_by_aid
            .get(&art.aid)
            .map_or(&[][..], Vec::as_slice);
        let num32 = origins
            .first()
            .map_or(art.aid.max(1), |o| o.artnum.max(1));
        let mflags = compute_search_mflags(
            art.aid,
            art.state,
            origins,
            &group_marks_cache,
            global_marks,
        );
        slab.push_raw(
            art.aid,
            &art.author,
            &art.subject,
            art.lines,
            art.bytes,
            art.extra.as_deref(),
        );
        let idx = raw.len();
        aid_to_raw.insert(art.aid, idx);
        raw.push(RawRow {
            aid: art.aid,
            num: num32,
            parent: art.parent,
            root: art.root,
            date: art.date,
            tflags: art.tflags,
            mflags,
        });
    }
    slab.finalize_index();

    if spec.mode == ViewMode::Flat {
        return Ok((
            build_flat_snapshot(
                spec.group_id,
                1,
                spec.snap,
                spec.sort,
                raw,
            ),
            slab,
        ));
    }

    reparent_through_missing(reader, &mut raw, &aid_to_raw)?;

    let ctx = AssemblySpec {
        group_id: spec.group_id,
        epoch: 1,
        snap: spec.snap,
        mode: spec.mode,
        sort: spec.sort,
        collapsed_roots: spec.collapsed_roots,
    };
    let (ts, _) = assemble_threaded_snapshot(&ctx, raw, &aid_to_raw);
    Ok((ts, slab))
}
