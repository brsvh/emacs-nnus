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

//! Snapshot row accessors, atomic mark updates, subthread and
//! regex/series queries, anchored window hydration, and ASCII tree
//! rendering.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::atomic::Ordering;

use nnus_core::Aid;
use nnus_store::{MarkAction, StoreReader};
use regex::RegexBuilder;
use roaring::RoaringBitmap;

use super::assemble::mflags_masks_for_action;
use super::{
    HeaderSlab, HydratedRow, MFLAG_DORMANT, MFLAG_EXPIRABLE,
    MFLAG_KILLED, MFLAG_PERSISTENT, MFLAG_PROCESSABLE, MFLAG_SPARSE,
    MFLAG_TICKED, MFLAG_UNREAD, MFLAG_UNSEEN, SnapshotEntry,
    SnapshotMatchField, ThreadSnapshot, ViewMode, WindowAnchorPos,
    WindowSlice, WindowSliceSpec, XFLAG_SUBJECT_CHANGED,
};
use crate::ThreadError;

impl ThreadSnapshot {
    /// Total visible entries in this snapshot.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether this snapshot has zero entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Borrow all compact entries in display order.
    #[must_use]
    pub fn entries(&self) -> &[SnapshotEntry] {
        &self.entries
    }

    /// Return the live `mflags` bitmask at zero-based `index`.
    #[must_use]
    pub fn mflags_at(&self, index: usize) -> u16 {
        self.live_mflags
            .get(index)
            .map_or(0, |a| a.load(Ordering::Relaxed))
    }

    /// Return the live `mflags` bitmask for `aid`, if present in
    /// this snapshot.
    #[must_use]
    pub fn mflags_for_aid(&self, aid: u32) -> Option<u16> {
        let idx = *self.aid_to_index.get(&aid)? as usize;
        Some(self.mflags_at(idx))
    }

    /// Update live `mflags` in place when selecting `aid` in an
    /// ephemeral view (clears `MFLAG_UNSEEN`; clears `MFLAG_UNREAD`
    /// only when no protected primary mark is present).
    pub fn apply_selected_ephemeral(&self, aid: u32) -> Option<u16> {
        let idx = *self.aid_to_index.get(&aid)? as usize;
        if self.entries[idx].artnum == 0 {
            return Some(self.mflags_at(idx));
        }
        let protected = MFLAG_TICKED
            | MFLAG_DORMANT
            | MFLAG_EXPIRABLE
            | MFLAG_KILLED;
        let _ = self.live_mflags[idx].try_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |cur| {
                let mut next = cur & !MFLAG_UNSEEN;
                if (cur & protected) == 0 {
                    next &= !MFLAG_UNREAD;
                }
                Some(next)
            },
        );
        Some(self.mflags_at(idx))
    }

    /// Return the entry at zero-based `index` with live `mflags`, if
    /// in bounds.
    #[must_use]
    pub fn entry_at(&self, index: usize) -> Option<SnapshotEntry> {
        let mut e = self.entries.get(index).copied()?;
        e.mflags = self.mflags_at(index);
        Some(e)
    }

    /// Update live `mflags` in place for every real group article in
    /// `aids` according to [`MarkAction`].
    pub fn apply_mflags_action(
        &self,
        aids: &[u32],
        action: MarkAction,
    ) {
        let (set_bits, clear_bits) = mflags_masks_for_action(action);
        self.apply_mflags_bits(aids, set_bits, clear_bits);
    }

    /// Update live `mflags` in place for every real group article in
    /// `aids` by setting `set_bits` and clearing `clear_bits`.
    pub fn apply_mflags_bits(
        &self,
        aids: &[u32],
        set_bits: u16,
        clear_bits: u16,
    ) {
        for &aid in aids {
            if let Some(&idx_u32) = self.aid_to_index.get(&aid) {
                let idx = idx_u32 as usize;
                if self.entries[idx].artnum == 0 {
                    continue;
                }
                let _ = self.live_mflags[idx].try_update(
                    Ordering::Relaxed,
                    Ordering::Relaxed,
                    |cur| Some((cur & !clear_bits) | set_bits),
                );
            }
        }
    }

    /// Count unread real group articles in this snapshot using live
    /// `mflags`.
    #[must_use]
    pub fn unread_count(&self) -> usize {
        self.entries
            .iter()
            .enumerate()
            .filter(|&(i, e)| {
                e.artnum > 0
                    && (self.mflags_at(i) & MFLAG_UNREAD) != 0
            })
            .count()
    }

    /// Count unseen real group articles in this snapshot using live
    /// `mflags`.
    #[must_use]
    pub fn unseen_count(&self) -> usize {
        self.entries
            .iter()
            .enumerate()
            .filter(|&(i, e)| {
                e.artnum > 0
                    && (self.mflags_at(i) & MFLAG_UNSEEN) != 0
            })
            .count()
    }

    /// Collect all real group `aid`s in the subthread rooted at
    /// `anchor_aid` (matching Gnus `gnus-uu-mark-thread`).
    #[must_use]
    pub fn subthread_aids(&self, anchor_aid: u32) -> Vec<u32> {
        let Some(&idx_u32) = self.aid_to_index.get(&anchor_aid)
        else {
            return Vec::new();
        };
        let idx = idx_u32 as usize;
        let base_depth = self.entries[idx].depth;
        let mut out = Vec::new();
        if self.entries[idx].artnum > 0 {
            out.push(self.entries[idx].aid);
        }
        for e in &self.entries[idx + 1..] {
            if e.depth <= base_depth {
                break;
            }
            if e.artnum > 0 {
                out.push(e.aid);
            }
        }
        out
    }

    /// Collect all `aid`s (including sparse placeholders) in the
    /// subthread rooted at `anchor_aid`.
    #[must_use]
    pub fn subthread_all_aids(&self, anchor_aid: u32) -> Vec<u32> {
        let Some(&idx_u32) = self.aid_to_index.get(&anchor_aid)
        else {
            return Vec::new();
        };
        let idx = idx_u32 as usize;
        let base_depth = self.entries[idx].depth;
        let mut out = vec![self.entries[idx].aid];
        for e in &self.entries[idx + 1..] {
            if e.depth <= base_depth {
                break;
            }
            out.push(e.aid);
        }
        out
    }

    /// Collect real group `aid`s from `anchor_aid` (inclusive) to the
    /// end of the snapshot (`M h`).  When `unread_only` is `true`,
    /// selects only unticked, non-dormant unread articles.
    #[must_use]
    pub fn range_aids_from(
        &self,
        anchor_aid: u32,
        unread_only: bool,
    ) -> Vec<u32> {
        let Some(&idx_u32) = self.aid_to_index.get(&anchor_aid)
        else {
            return Vec::new();
        };
        let start = idx_u32 as usize;
        self.collect_slice_aids(
            start,
            self.entries.len(),
            unread_only,
        )
    }

    /// Collect real group `aid`s strictly before `anchor_aid`
    /// (`M H`).  When `unread_only` is `true`, selects only unticked,
    /// non-dormant unread articles.
    #[must_use]
    pub fn range_aids_to(
        &self,
        anchor_aid: u32,
        unread_only: bool,
    ) -> Vec<u32> {
        let Some(&idx_u32) = self.aid_to_index.get(&anchor_aid)
        else {
            return Vec::new();
        };
        self.collect_slice_aids(0, idx_u32 as usize, unread_only)
    }

    /// Collect all real group `aid`s in the snapshot (`M C`, `M C-c`,
    /// `M P b`).  When `unread_only` is `true`, selects unticked,
    /// non-dormant unread articles only.
    #[must_use]
    pub fn all_aids(&self, unread_only: bool) -> Vec<u32> {
        self.collect_slice_aids(0, self.entries.len(), unread_only)
    }

    /// Collect real group `aid`s in the inclusive snapshot index span
    /// `[lo..=hi]`.  When `unread_only` is `true`, skips read,
    /// ticked, and dormant articles (`C-w`).
    #[must_use]
    pub fn span_aids(
        &self,
        start_idx: usize,
        end_idx: usize,
        unread_only: bool,
    ) -> Vec<u32> {
        if self.entries.is_empty() {
            return Vec::new();
        }
        let lo = start_idx.min(end_idx);
        let hi = start_idx.max(end_idx).min(self.entries.len() - 1);
        if lo > hi {
            return Vec::new();
        }
        self.collect_slice_aids(lo, hi + 1, unread_only)
    }

    fn collect_slice_aids(
        &self,
        start: usize,
        end: usize,
        unread_only: bool,
    ) -> Vec<u32> {
        let mut out = Vec::new();
        for (idx, e) in self.entries[start..end].iter().enumerate() {
            if e.artnum == 0 {
                continue;
            }
            if unread_only {
                let mf = self.mflags_at(start + idx);
                let is_unread = (mf & MFLAG_UNREAD) != 0;
                let protected =
                    (mf & (MFLAG_TICKED | MFLAG_DORMANT)) != 0;
                if !is_unread || protected {
                    continue;
                }
            }
            out.push(e.aid);
        }
        out
    }

    /// Return all real group `aid`s in this snapshot whose selected
    /// header field matches case-insensitive `pattern` (`M P R`,
    /// `M P G`, `&`).
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError::InvalidArg`] on invalid regex syntax
    /// or [`ThreadError::Store`] on SQLite query failure.
    pub fn match_field_regex(
        &self,
        reader: &StoreReader,
        field: SnapshotMatchField,
        pattern: &str,
    ) -> Result<Vec<u32>, ThreadError> {
        self.match_field_regex_with_slab(
            reader, None, field, pattern, true,
        )
    }

    /// Return all real group `aid`s in this snapshot whose selected
    /// header field matches `pattern`, accelerating `Subject` and
    /// `Author` lookups via `slab` when available.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError::InvalidArg`] on invalid regex syntax
    /// or [`ThreadError::Store`] on SQLite query failure.
    pub fn match_field_regex_with_slab(
        &self,
        reader: &StoreReader,
        slab: Option<&HeaderSlab>,
        field: SnapshotMatchField,
        pattern: &str,
        case_fold: bool,
    ) -> Result<Vec<u32>, ThreadError> {
        let re = RegexBuilder::new(pattern)
            .case_insensitive(case_fold)
            .size_limit(4 * 1024 * 1024)
            .build()
            .map_err(|e| {
                ThreadError::InvalidArg(format!(
                    "invalid regexp '{pattern}': {e}"
                ))
            })?;

        if field == SnapshotMatchField::Artnum {
            let mut hits = Vec::new();
            for e in &self.entries {
                if e.artnum > 0 && re.is_match(&e.artnum.to_string())
                {
                    hits.push(e.aid);
                }
            }
            return Ok(hits);
        }
        if field == SnapshotMatchField::Date {
            let mut hits = Vec::new();
            for e in &self.entries {
                if e.artnum > 0 && re.is_match(&e.date.to_string()) {
                    hits.push(e.aid);
                }
            }
            return Ok(hits);
        }

        if let Some(sb) = slab
            && matches!(
                field,
                SnapshotMatchField::Subject
                    | SnapshotMatchField::Author
            )
        {
            let mut hits = Vec::new();
            for e in &self.entries {
                if e.artnum == 0 {
                    continue;
                }
                let text = match field {
                    SnapshotMatchField::Subject => {
                        sb.subject(e.aid).unwrap_or("")
                    }
                    SnapshotMatchField::Author => {
                        sb.author(e.aid).unwrap_or("")
                    }
                    _ => "",
                };
                if re.is_match(text) {
                    hits.push(e.aid);
                }
            }
            return Ok(hits);
        }

        let real_aids: Vec<u32> = self
            .entries
            .iter()
            .filter(|e| e.artnum != 0)
            .map(|e| e.aid)
            .collect();
        let mut matching = Vec::new();
        reader.for_each_article_match_fields(
            &real_aids,
            |aid, subj, auth, lines, mid| {
                let matched = match field {
                    SnapshotMatchField::Subject => re.is_match(subj),
                    SnapshotMatchField::Author => re.is_match(auth),
                    SnapshotMatchField::Lines => {
                        re.is_match(&lines.to_string())
                    }
                    SnapshotMatchField::Mid => re.is_match(mid),
                    SnapshotMatchField::Any => {
                        re.is_match(subj)
                            || re.is_match(auth)
                            || re.is_match(mid)
                    }
                    SnapshotMatchField::Artnum
                    | SnapshotMatchField::Date => false,
                };
                if matched {
                    matching.push(aid);
                }
            },
        )?;
        Ok(matching)
    }

    /// Return all real group `aid`s in this snapshot sharing the same
    /// normalized series key as `seed_aids` (`M P s`, `M P S`).
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] on SQLite query failure.
    pub fn series_aids(
        &self,
        reader: &StoreReader,
        seed_aids: &[u32],
    ) -> Result<Vec<u32>, ThreadError> {
        if seed_aids.is_empty() {
            return Ok(Vec::new());
        }
        let mut keys: HashSet<String> = HashSet::new();
        reader.for_each_article_subject(
            seed_aids,
            |_aid, subj| {
                let key = crate::view::normalize_series_key(subj);
                if !key.is_empty() {
                    keys.insert(key);
                }
            },
        )?;
        if keys.is_empty() {
            return Ok(Vec::new());
        }

        let real_aids: Vec<u32> = self
            .entries
            .iter()
            .filter(|e| e.artnum != 0)
            .map(|e| e.aid)
            .collect();
        let mut matched = Vec::new();
        reader.for_each_article_subject(
            &real_aids,
            |aid, subj| {
                let key = crate::view::normalize_series_key(subj);
                if keys.contains(&key) {
                    matched.push(aid);
                }
            },
        )?;
        Ok(matched)
    }

    /// Return all real group `aid`s in this snapshot grouped in
    /// series order (`M P a`).
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] on SQLite query failure.
    pub fn all_series_ordered_aids(
        &self,
        reader: &StoreReader,
    ) -> Result<Vec<u32>, ThreadError> {
        let mut order: Vec<String> = Vec::new();
        let mut buckets: HashMap<String, Vec<u32>> = HashMap::new();
        let real_aids: Vec<u32> = self
            .entries
            .iter()
            .filter(|e| e.artnum != 0)
            .map(|e| e.aid)
            .collect();
        let mut subjects: HashMap<u32, String> =
            HashMap::with_capacity(real_aids.len());
        reader.for_each_article_subject(
            &real_aids,
            |aid, subj| {
                subjects.insert(aid, subj.to_owned());
            },
        )?;
        for aid in real_aids {
            let subj = subjects.get(&aid).map_or("", String::as_str);
            let key = crate::view::normalize_series_key(subj);
            if !buckets.contains_key(&key) {
                order.push(key.clone());
            }
            buckets.entry(key).or_default().push(aid);
        }
        let mut out = Vec::with_capacity(self.entries.len());
        for key in order {
            if let Some(mut v) = buckets.remove(&key) {
                out.append(&mut v);
            }
        }
        Ok(out)
    }

    /// Look up the [`Aid`] of a group article number (`artnum`) in
    /// this snapshot, if visible.
    #[must_use]
    pub fn aid_for_artnum(&self, artnum: u32) -> Option<Aid> {
        if artnum == 0 {
            return None;
        }
        self.entries
            .iter()
            .find(|e| e.artnum == artnum)
            .map(|e| Aid::new(i64::from(e.aid)))
    }

    /// Collect every real group article number (`artnum > 0`) in
    /// this snapshot into a [`RoaringBitmap`] for `view.close`
    /// `mark[seen]` merging.
    #[must_use]
    pub fn seen_artnums_bitmap(&self) -> RoaringBitmap {
        let mut bm = RoaringBitmap::new();
        for e in &self.entries {
            if e.artnum > 0 {
                bm.insert(e.artnum);
            }
        }
        bm
    }

    /// Look up the zero-based snapshot index of `aid`.
    #[must_use]
    pub fn index_of(&self, aid: Aid) -> Option<usize> {
        let a = u32::try_from(aid.get()).ok()?;
        self.aid_to_index.get(&a).map(|&i| i as usize)
    }

    /// Approximate heap bytes occupied by this snapshot's internal
    /// vectors and maps (for memory budget telemetry).
    #[must_use]
    pub fn estimated_heap_bytes(&self) -> usize {
        let entries_bytes =
            self.entries.capacity() * size_of::<SnapshotEntry>();
        let map_bytes =
            self.aid_to_index.capacity() * (size_of::<u32>() * 2 + 1);
        let hidden_bytes = self.hidden_parents.capacity()
            * (size_of::<u32>() * 2 + 1);
        entries_bytes + map_bytes + hidden_bytes
    }

    /// Resolve `anchor` (with `anchor_fallback`) and
    /// hydrate `[index - before ..= index + after]` from SQLite.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] if hydrating display columns fails.
    pub fn slice_window(
        &self,
        reader: &StoreReader,
        anchor: Option<Aid>,
        at: WindowAnchorPos,
        prev_index: Option<usize>,
        before: usize,
        after: usize,
    ) -> Result<WindowSlice, ThreadError> {
        self.slice_window_with_spec(
            reader,
            &WindowSliceSpec {
                snap_ver: self.snap,
                anchor,
                at,
                prev_index,
                before,
                after,
                process: None,
            },
        )
    }

    /// Resolve `spec.anchor` and hydrate the requested window slice,
    /// stamping `spec.snap_ver` and optional session `process` marks.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] if hydrating display columns fails.
    pub fn slice_window_with_spec(
        &self,
        reader: &StoreReader,
        spec: &WindowSliceSpec<'_>,
    ) -> Result<WindowSlice, ThreadError> {
        let snap_ver = spec.snap_ver;
        let anchor = spec.anchor;
        let at = spec.at;
        let prev_index = spec.prev_index;
        let before = spec.before;
        let after = spec.after;
        let process = spec.process;
        if self.entries.is_empty() {
            return Ok(WindowSlice {
                snap: snap_ver,
                anchor: 0,
                index: 0,
                total: 0,
                fallback: false,
                start_index: 0,
                rows: Vec::new(),
            });
        }

        let (index, fallback) =
            self.resolve_anchor(reader, anchor, at, prev_index)?;
        let start = index.saturating_sub(before);
        let end = index
            .saturating_add(1)
            .saturating_add(after)
            .min(self.entries.len());

        let slice = &self.entries[start..end];
        let slice_aids: Vec<u32> =
            slice.iter().map(|e| e.aid).collect();
        let loaded = reader.load_hydrated_articles(&slice_aids)?;

        let mut subj_hashes: HashMap<u32, i64> =
            HashMap::with_capacity(slice.len());
        for (&base_entry, row_opt) in slice.iter().zip(loaded.iter())
        {
            if let Some(row) = row_opt
                && row.state != 0
                && let Some(sh) = row
                    .subj_h
                    .or_else(|| nnus_store::subj_hash(&row.subject))
            {
                subj_hashes.insert(base_entry.aid, sh);
            }
        }
        let mut missing_parents: Vec<u32> = Vec::new();
        for &base_entry in slice {
            if base_entry.depth > 0
                && base_entry.parent != 0
                && !subj_hashes.contains_key(&base_entry.parent)
                && !missing_parents.contains(&base_entry.parent)
            {
                missing_parents.push(base_entry.parent);
            }
        }
        if !missing_parents.is_empty() {
            let parent_hashes =
                reader.load_article_subj_hashes(&missing_parents)?;
            subj_hashes.extend(parent_hashes);
        }

        let mut hydrated = Vec::with_capacity(slice.len());

        for (offset, (&base_entry, row_opt)) in
            slice.iter().zip(loaded).enumerate()
        {
            let mut entry = base_entry;
            let mut mf = self.mflags_at(start + offset);
            if process.is_some_and(|bm| bm.contains(entry.aid)) {
                mf |= MFLAG_PROCESSABLE;
            } else {
                mf &= !MFLAG_PROCESSABLE;
            }
            entry.mflags = mf;
            let (
                lines,
                disp_author,
                disp_subject,
                mime_class,
                bytes,
                bytes_missing,
                mut xflags,
                extra,
            ) = match row_opt {
                Some(row) if row.state == 0 => (
                    row.lines,
                    "<sparse>".to_owned(),
                    format!("[missing <{}>]", row.mid),
                    0,
                    0,
                    false,
                    (row.xflags & 0x00FF) as u16,
                    None,
                ),
                Some(row) => (
                    row.lines,
                    row.author,
                    row.subject,
                    row.mime_class,
                    row.bytes
                        .and_then(|b| u64::try_from(b).ok())
                        .unwrap_or(0),
                    row.bytes.is_none(),
                    (row.xflags & 0x00FF) as u16,
                    row.extra,
                ),
                None => (
                    0,
                    "<sparse>".to_owned(),
                    "[missing <>]".to_owned(),
                    0,
                    0,
                    false,
                    0,
                    None,
                ),
            };
            if entry.depth > 0
                && entry.parent != 0
                && let (Some(&cur_sh), Some(&par_sh)) = (
                    subj_hashes.get(&entry.aid),
                    subj_hashes.get(&entry.parent),
                )
                && cur_sh != par_sh
            {
                xflags |= XFLAG_SUBJECT_CHANGED;
            }

            let guide = self.compute_guide_prefix(start + offset);
            hydrated.push(HydratedRow {
                entry,
                lines,
                author: disp_author,
                subject: disp_subject,
                score: 0,
                mime_class,
                bytes,
                bytes_missing,
                xflags,
                extra,
                guide_prefix: guide,
            });
        }

        Ok(WindowSlice {
            snap: snap_ver,
            anchor: self.entries[index].aid,
            index,
            total: self.entries.len(),
            fallback,
            start_index: start,
            rows: hydrated,
        })
    }

    /// Compute sparse `[unread, total, has_ticked]` subthread counts
    /// for each root (`depth == 0`) or collapsed row in
    /// `slice_entries` using this uncollapsed snapshot's live
    /// `mflags`.
    ///
    /// Returns `None` in flat mode or when no entry in
    /// `slice_entries` needs a thread count badge.
    #[must_use]
    pub fn thread_meta_for_slice(
        &self,
        slice_entries: &[SnapshotEntry],
    ) -> Option<Vec<Option<[u32; 3]>>> {
        if self.mode != ViewMode::Threaded || slice_entries.is_empty()
        {
            return None;
        }
        let mut out = Vec::with_capacity(slice_entries.len());
        let mut any = false;
        for entry in slice_entries {
            if entry.depth != 0 && !entry.is_collapsed() {
                out.push(None);
                continue;
            }
            let Some(&u_idx_u32) = self.aid_to_index.get(&entry.aid)
            else {
                out.push(None);
                continue;
            };
            let u_idx = u_idx_u32 as usize;
            let base_depth = self.entries[u_idx].depth;
            let mut unread = 0u32;
            let mut total = 0u32;
            let mut has_ticked = 0u32;
            for j in u_idx..self.entries.len() {
                if j > u_idx && self.entries[j].depth <= base_depth {
                    break;
                }
                total = total.saturating_add(1);
                let mf = self.mflags_at(j);
                if (mf & MFLAG_UNREAD) != 0 {
                    unread = unread.saturating_add(1);
                }
                if (mf & MFLAG_TICKED) != 0 {
                    has_ticked = 1;
                }
            }
            any = true;
            out.push(Some([unread, total, has_ticked]));
        }
        any.then_some(out)
    }

    fn resolve_anchor(
        &self,
        reader: &StoreReader,
        anchor: Option<Aid>,
        at: WindowAnchorPos,
        prev_index: Option<usize>,
    ) -> Result<(usize, bool), ThreadError> {
        if let Some(target_aid) = anchor {
            if let Ok(a32) = u32::try_from(target_aid.get()) {
                if let Some(&idx) = self.aid_to_index.get(&a32) {
                    return Ok((idx as usize, false));
                }
                // Fallback 1: walk hidden collapsed parents.
                let mut cur = a32;
                let mut visited_hidden: HashSet<u32> = HashSet::new();
                while visited_hidden.insert(cur) {
                    let Some(&p) = self.hidden_parents.get(&cur)
                    else {
                        break;
                    };
                    if p == 0 || p == cur {
                        break;
                    }
                    if let Some(&idx) = self.aid_to_index.get(&p) {
                        return Ok((idx as usize, true));
                    }
                    cur = p;
                }
                // Fallback 2: walk SQLite article.parent chain for
                // nearest visible ancestor in the same thread.
                if let Some(p32) = reader.find_visible_ancestor(
                    target_aid.get(),
                    65_536,
                    |p| self.aid_to_index.contains_key(&p),
                )? && let Some(&idx) = self.aid_to_index.get(&p32)
                {
                    return Ok((idx as usize, true));
                }
            }
            // Fallback 3: nearest +/- 1 neighbor around prev_index.
            let last = self.entries.len() - 1;
            let idx = prev_index.map_or(0, |p| p.min(last));
            return Ok((idx, true));
        }

        let idx = match at {
            WindowAnchorPos::First => 0,
            WindowAnchorPos::Last => self.entries.len() - 1,
            WindowAnchorPos::UnreadFirst => self
                .entries
                .iter()
                .enumerate()
                .position(|(i, _)| {
                    (self.mflags_at(i) & MFLAG_UNREAD) != 0
                })
                .unwrap_or(0),
        };
        Ok((idx, false))
    }

    fn compute_guide_prefix(&self, idx: usize) -> String {
        let entry = self.entries[idx];
        let depth = usize::from(entry.depth);
        if depth == 0 {
            return String::new();
        }
        // Walk ancestors up to root to determine which vertical bars
        // continue down past this row.
        let mut bars = vec![false; depth];
        let mut cur_parent = entry.parent;
        let mut level = depth - 1;
        while level > 0 && cur_parent != 0 {
            level -= 1;
            if let Some(&pidx) = self.aid_to_index.get(&cur_parent) {
                let pe = self.entries[pidx as usize];
                bars[level] = !pe.is_last_child();
                cur_parent = pe.parent;
            } else {
                break;
            }
        }
        let mut out = String::with_capacity(depth * 4);
        for &cont in &bars[..depth - 1] {
            if cont {
                out.push_str("│ ");
            } else {
                out.push_str("  ");
            }
        }
        if entry.is_last_child() {
            out.push_str("└─");
        } else {
            out.push_str("├─");
        }
        out
    }
}

/// Render a [`WindowSlice`] as a readable ASCII/UTF-8 discussion tree
/// for `nnusctl thread dump`.
#[must_use]
pub fn render_ascii_tree(slice: &WindowSlice) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "snap={} total={} anchor={} index={} fallback={}",
        slice.snap,
        slice.total,
        slice.anchor,
        slice.index,
        slice.fallback
    );

    for row in &slice.rows {
        let e = row.entry;
        let mark = if (e.mflags & MFLAG_SPARSE) != 0 {
            '?'
        } else if (e.mflags & MFLAG_TICKED) != 0 {
            '!'
        } else if (e.mflags & MFLAG_UNREAD) != 0 {
            'U'
        } else {
            'R'
        };
        let pin = if (e.mflags & MFLAG_PERSISTENT) != 0 {
            '*'
        } else {
            ' '
        };
        let marker = if e.aid == slice.anchor { '>' } else { ' ' };
        let collapsed = if e.is_collapsed() { "[+] " } else { "" };
        let date_str = format_ymd(e.date);
        let author = truncate_chars(&row.author, 20);
        let subj = truncate_chars(&row.subject, 64);

        let _ = writeln!(
            out,
            concat!(
                "{marker}{mark}{pin} {:>7} {date_str} ",
                "{:<20} {}{collapsed}{subj}"
            ),
            e.aid,
            author,
            row.guide_prefix,
            marker = marker,
            mark = mark,
            pin = pin,
            date_str = date_str,
            collapsed = collapsed,
            subj = subj
        );
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let clean: String = s
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max_chars)
        .collect();
    clean
}

// Howard Hinnant's days-to-civil algorithm for YYYY-MM-DD display.
fn format_ymd(unix_secs: i64) -> String {
    if unix_secs == 0 {
        return "---- -- --".to_owned();
    }
    let z = unix_secs.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}-{m:02}-{d:02}")
}
