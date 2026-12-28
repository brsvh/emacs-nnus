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

//! Compact versioned DFS thread snapshots, 2-version view ring,
//! `aid`-anchored window slicing with `anchor_fallback`, and ASCII
//! tree rendering.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU16, Ordering};

use nnus_core::{Aid, GroupId};
use nnus_store::{
    ArticleMark, ArticleOrigin, GlobalMarkKind, MarkAction,
    StoreReader, deserialize_bitmap,
};
use regex::RegexBuilder;
use roaring::RoaringBitmap;
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

use crate::ThreadError;

/// Canonical Summary window column names (`view.window`).
pub const SUMMARY_COLS: [&str; 9] = [
    "aid", "depth", "tflags", "mflags", "date", "lines", "from",
    "subject", "score",
];

/// `mflags` bit 0: article is unread in this group.
pub const MFLAG_UNREAD: u16 = 1 << 0;
/// `mflags` bit 1: article is ticked/starred in this group.
pub const MFLAG_TICKED: u16 = 1 << 1;
/// `mflags` bit 2: article is dormant in this group.
pub const MFLAG_DORMANT: u16 = 1 << 2;
/// `mflags` bit 3: article is a sparse placeholder
/// (`ArticleState::Sparse`).
pub const MFLAG_SPARSE: u16 = 1 << 3;
/// `mflags` bit 4: article is persistent
/// (`ArticleState::Persistent`).
pub const MFLAG_PERSISTENT: u16 = 1 << 4;
/// `mflags` bit 5: article is marked expirable in this group.
pub const MFLAG_EXPIRABLE: u16 = 1 << 5;
/// `mflags` bit 6: user replied to article in this group.
pub const MFLAG_REPLIED: u16 = 1 << 6;
/// `mflags` bit 7: article was forwarded in this group.
pub const MFLAG_FORWARDED: u16 = 1 << 7;
/// `mflags` bit 8: article or part was saved to disk.
pub const MFLAG_SAVED: u16 = 1 << 8;
/// `mflags` bit 9: article is not yet in `mark[seen]`.
pub const MFLAG_UNSEEN: u16 = 1 << 9;
/// `mflags` bit 10: session-state process mark (`#` / `M P`).
pub const MFLAG_PROCESSABLE: u16 = 1 << 10;
/// `mflags` bit 11: article was killed in this group.
pub const MFLAG_KILLED: u16 = 1 << 11;
/// `mflags` bit 12: article is marked downloadable for offline fetch.
pub const MFLAG_DOWNLOADABLE: u16 = 1 << 12;
/// `mflags` bit 13: article body is stored locally (`Fetched` or
/// `Persistent`).
pub const MFLAG_FETCHED: u16 = 1 << 13;

/// `tflags` high-byte bit 8: entry is the last sibling under its
/// parent.
pub const TFLAG_TREE_LAST_CHILD: u16 = 1 << 8;
/// `tflags` high-byte bit 9: entry has children in the thread tree.
pub const TFLAG_TREE_HAS_CHILDREN: u16 = 1 << 9;
/// `tflags` high-byte bit 10: thread root is currently collapsed.
pub const TFLAG_TREE_COLLAPSED: u16 = 1 << 10;

const TREE_BIT_LAST_CHILD: u16 = 1 << 0;
const TREE_BIT_HAS_CHILDREN: u16 = 1 << 1;
const TREE_BIT_COLLAPSED: u16 = 1 << 2;

pub(crate) const SNAP_TREE_BIT_LAST_CHILD: u16 = TREE_BIT_LAST_CHILD;
pub(crate) const SNAP_TREE_BIT_HAS_CHILDREN: u16 =
    TREE_BIT_HAS_CHILDREN;

/// Summary view layout mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ViewMode {
    /// Hierarchical DFS thread order.
    #[default]
    Threaded,
    /// Flat list without thread grouping.
    Flat,
}

/// Summary view sort order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortOrder {
    /// Sort threads by most recent message date (ascending).
    #[default]
    Activity,
    /// Sort by root/message date (ascending).
    Date,
    /// Sort by group article number (ascending).
    Artnum,
}

/// Default landing position when `anchor` is `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WindowAnchorPos {
    /// First unread message (falling back to first row).
    #[default]
    UnreadFirst,
    /// First row in the snapshot.
    First,
    /// Last row in the snapshot.
    Last,
}

/// Article selection filter applied when building a
/// [`ThreadSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SnapshotFilter {
    /// When `true`, include already-read articles.  When `false`,
    /// retain unread and ticked articles plus dormant articles in
    /// threads that have unread followups (matching Gnus defaults).
    pub include_read: bool,
    /// Optional article count cap applied before threading:
    /// positive `N` selects the `N` latest articles (highest
    /// `artnum`); negative `-N` selects the `N` oldest articles
    /// (lowest `artnum`); `0` produces an empty snapshot.
    pub limit_count: Option<i64>,
    /// Always include all ticked articles in the group even if
    /// `limit_count` would otherwise omit older entries (`Y t`).
    pub include_all_ticked: bool,
    /// Always include all dormant articles in the group even when
    /// they have no unread followups or fall outside `limit_count`
    /// (`Y d`).
    pub include_all_dormant: bool,
}

impl SnapshotFilter {
    /// Unfiltered selection covering every article in the group.
    #[must_use]
    pub const fn all() -> Self {
        Self {
            include_read: true,
            limit_count: None,
            include_all_ticked: false,
            include_all_dormant: false,
        }
    }

    /// Return whether any subset filter or count cap is active.
    #[must_use]
    pub const fn is_filtered(self) -> bool {
        !self.include_read || self.limit_count.is_some()
    }
}

/// Compact 32-byte entry stored per visible row in a
/// [`ThreadSnapshot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotEntry {
    /// Global article identifier (`article.id`).
    pub aid: u32,
    /// Group article number (`0` for sparse ancestors outside the
    /// group).
    pub artnum: u32,
    /// Thread root `aid`.
    pub root: u32,
    /// Direct parent `aid` (`0` for roots).
    pub parent: u32,
    /// Message UTC timestamp (`0` for sparse).
    pub date: i64,
    /// Nesting depth (`0` for thread roots).
    pub depth: u16,
    /// Low 16 bits of `article.thread_flags`.
    pub tflags: u16,
    /// Display/mark flags (`MFLAG_*`).
    pub mflags: u16,
    /// Tree-drawing helper bits (`last_child`, `has_children`,
    /// `collapsed`).
    pub tree_bits: u16,
}

impl SnapshotEntry {
    /// Whether this entry is the last sibling under its parent.
    #[must_use]
    pub const fn is_last_child(self) -> bool {
        (self.tree_bits & TREE_BIT_LAST_CHILD) != 0
    }

    /// Whether this entry has children in the thread tree.
    #[must_use]
    pub const fn has_children(self) -> bool {
        (self.tree_bits & TREE_BIT_HAS_CHILDREN) != 0
    }

    /// Whether this thread root is currently collapsed.
    #[must_use]
    pub const fn is_collapsed(self) -> bool {
        (self.tree_bits & TREE_BIT_COLLAPSED) != 0
    }
}

/// Immutable versioned DFS snapshot of one group with lock-free live
/// `mflags` overlay slots so mark mutations reflect immediately
/// without cloning or bumping `snap`.
#[derive(Debug)]
pub struct ThreadSnapshot {
    /// Monotonic snapshot version number.
    pub snap: u64,
    /// Target group identifier.
    pub group_id: GroupId,
    /// Active group epoch when built.
    pub epoch: i64,
    /// Layout mode (`Threaded` or `Flat`).
    pub mode: ViewMode,
    /// Sort order (`Activity`, `Date`, or `Num`).
    pub sort: SortOrder,
    entries: Vec<SnapshotEntry>,
    live_mflags: Vec<AtomicU16>,
    aid_to_index: HashMap<u32, u32>,
    hidden_parents: HashMap<u32, u32>,
}

impl Clone for ThreadSnapshot {
    fn clone(&self) -> Self {
        let live_mflags = self
            .live_mflags
            .iter()
            .map(|a| AtomicU16::new(a.load(Ordering::Relaxed)))
            .collect();
        Self {
            snap: self.snap,
            group_id: self.group_id,
            epoch: self.epoch,
            mode: self.mode,
            sort: self.sort,
            entries: self.entries.clone(),
            live_mflags,
            aid_to_index: self.aid_to_index.clone(),
            hidden_parents: self.hidden_parents.clone(),
        }
    }
}

/// Header field selector for regex matching over snapshot rows
/// (`M P R`, `M P G`, `&`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotMatchField {
    /// Decoded `Subject` header.
    Subject,
    /// Decoded `From` / author header.
    Author,
    /// Unix timestamp formatted as decimal or RFC date string.
    Date,
    /// Line count formatted as decimal integer.
    Lines,
    /// Group article number formatted as decimal integer.
    Artnum,
    /// RFC 5322 `Message-ID` header.
    Mid,
    /// Match against subject, author, or Message-ID.
    Any,
}

/// Hydrated row inside a [`WindowSlice`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HydratedRow {
    /// Compact snapshot entry.
    pub entry: SnapshotEntry,
    /// Message line count (`0` if unknown).
    pub lines: i64,
    /// Decoded author display string.
    pub author: String,
    /// Decoded subject display string.
    pub subject: String,
    /// Declarative score (`0` when scoring is disabled).
    pub score: i64,
    /// Ancestor vertical-bar continuation prefix for ASCII trees.
    pub guide_prefix: String,
}

/// Slice returned by [`ThreadSnapshot::slice_window`], serializable
/// directly to the `view.window` JSON wire schema.
#[derive(Debug, Clone)]
pub struct WindowSlice {
    /// Snapshot version serving this slice.
    pub snap: u64,
    /// Effective anchor `aid` (`0` if snapshot is empty).
    pub anchor: u32,
    /// Zero-based index of `anchor` in the snapshot.
    pub index: usize,
    /// Total rows in the snapshot.
    pub total: usize,
    /// True if the requested anchor was absent and resolved via
    /// `anchor_fallback`.
    pub fallback: bool,
    /// Zero-based snapshot index of `rows[0]`.
    pub start_index: usize,
    /// Hydrated display rows in order.
    pub rows: Vec<HydratedRow>,
}

/// Single positional wire row tuple matching [`SUMMARY_COLS`].
pub type WireSummaryRow<'a> =
    (u32, u16, u16, u16, i64, i64, &'a str, &'a str, i64);

/// Wire-format JSON view of [`WindowSlice`] matching the
/// `view.window`.
#[derive(Debug, Serialize)]
pub struct WindowSliceJson<'a> {
    /// Snapshot version number.
    pub snap: u64,
    /// Effective anchor `aid`.
    pub anchor: u32,
    /// Zero-based index of `anchor`.
    pub index: usize,
    /// Zero-based snapshot index of `rows[0]`.
    pub start_index: usize,
    /// Total rows in snapshot.
    pub total: usize,
    /// Whether `anchor_fallback` triggered.
    pub fallback: bool,
    /// Positional column names.
    pub cols: [&'static str; 9],
    /// Positional row tuples matching `cols`.
    pub rows: Vec<WireSummaryRow<'a>>,
    /// Tree-drawing guide prefixes aligned 1-to-1 with `rows`.
    pub guides: Vec<&'a str>,
    /// Optional per-row origin `[gid, group_name, artnum]` for search
    /// views (`A W` warp).  Omitted on ordinary group views.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origins: Option<Vec<Option<(i64, String, u32)>>>,
}

impl WindowSlice {
    /// Convert this slice into the positional JSON wire shape.
    #[must_use]
    pub fn to_wire_json(&self) -> WindowSliceJson<'_> {
        let mut rows = Vec::with_capacity(self.rows.len());
        let mut guides = Vec::with_capacity(self.rows.len());
        for r in &self.rows {
            rows.push((
                r.entry.aid,
                r.entry.depth,
                r.entry.tflags,
                r.entry.mflags,
                r.entry.date,
                r.lines,
                r.author.as_str(),
                r.subject.as_str(),
                r.score,
            ));
            guides.push(r.guide_prefix.as_str());
        }
        WindowSliceJson {
            snap: self.snap,
            anchor: self.anchor,
            index: self.index,
            start_index: self.start_index,
            total: self.total,
            fallback: self.fallback,
            cols: SUMMARY_COLS,
            rows,
            guides,
            origins: None,
        }
    }
}

/// Two-version snapshot ring per open Summary view.
#[derive(Debug, Default)]
pub struct ViewSnapRing {
    current: Option<RingSlot>,
    previous: Option<RingSlot>,
}

#[derive(Debug)]
struct RingSlot {
    snap: u64,
    snapshot: Arc<ThreadSnapshot>,
}

impl ViewSnapRing {
    /// Create an empty snapshot ring.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            current: None,
            previous: None,
        }
    }

    /// Push a newly built snapshot, evicting any version older than
    /// the previous snapshot.
    pub fn push(&mut self, snap: ThreadSnapshot) {
        let ver = snap.snap;
        self.push_with_version(ver, Arc::new(snap));
    }

    /// Push a shared snapshot using its internal version number,
    /// evicting any version older than the previous snapshot.
    pub fn push_arc(&mut self, snap: Arc<ThreadSnapshot>) {
        let ver = snap.snap;
        self.push_with_version(ver, snap);
    }

    /// Push a shared snapshot under an explicit monotonic `snap_ver`
    /// without cloning the underlying entry array (O(1) limit pop).
    pub fn push_with_version(
        &mut self,
        snap_ver: u64,
        snapshot: Arc<ThreadSnapshot>,
    ) {
        self.previous = self.current.take();
        self.current = Some(RingSlot {
            snap: snap_ver,
            snapshot,
        });
    }

    /// Return the latest snapshot version, or `0` if empty.
    #[must_use]
    pub fn current_version(&self) -> u64 {
        self.current.as_ref().map_or(0, |s| s.snap)
    }

    /// Borrow the latest retained snapshot, if any.
    #[must_use]
    pub fn current_snapshot(&self) -> Option<&ThreadSnapshot> {
        self.current.as_ref().map(|s| s.snapshot.as_ref())
    }

    /// Clone a shared reference to the latest retained snapshot.
    #[must_use]
    pub fn current_arc(&self) -> Option<Arc<ThreadSnapshot>> {
        self.current.as_ref().map(|s| Arc::clone(&s.snapshot))
    }

    /// Update live `mflags` across every retained snapshot in the
    /// ring for `action`.
    pub fn apply_mflags_action(
        &self,
        aids: &[u32],
        action: MarkAction,
    ) {
        if let Some(ref cur) = self.current {
            cur.snapshot.apply_mflags_action(aids, action);
        }
        if let Some(ref prev) = self.previous
            && !self.current.as_ref().is_some_and(|c| {
                Arc::ptr_eq(&c.snapshot, &prev.snapshot)
            })
        {
            prev.snapshot.apply_mflags_action(aids, action);
        }
    }

    /// Update live `mflags` across every retained snapshot in the
    /// ring using raw bit masks.
    pub fn apply_mflags_bits(
        &self,
        aids: &[u32],
        set_bits: u16,
        clear_bits: u16,
    ) {
        if let Some(ref cur) = self.current {
            cur.snapshot
                .apply_mflags_bits(aids, set_bits, clear_bits);
        }
        if let Some(ref prev) = self.previous
            && !self.current.as_ref().is_some_and(|c| {
                Arc::ptr_eq(&c.snapshot, &prev.snapshot)
            })
        {
            prev.snapshot
                .apply_mflags_bits(aids, set_bits, clear_bits);
        }
    }

    /// Apply ephemeral article selection marks across every retained
    /// snapshot in the ring, returning the current snapshot's new
    /// `mflags` if `aid` is present.
    pub fn apply_selected_ephemeral(&self, aid: u32) -> Option<u16> {
        if let Some(ref prev) = self.previous
            && !self.current.as_ref().is_some_and(|c| {
                Arc::ptr_eq(&c.snapshot, &prev.snapshot)
            })
        {
            let _ = prev.snapshot.apply_selected_ephemeral(aid);
        }
        self.current.as_ref().and_then(|cur| {
            cur.snapshot.apply_selected_ephemeral(aid)
        })
    }

    /// Fetch snapshot version `snap`, returning
    /// [`ThreadError::SnapExpired`] if evicted.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError::SnapExpired`] when `snap` is neither
    /// the current nor previous retained version.
    pub fn get(
        &self,
        snap: u64,
    ) -> Result<&ThreadSnapshot, ThreadError> {
        if let Some(ref cur) = self.current
            && cur.snap == snap
        {
            return Ok(cur.snapshot.as_ref());
        }
        if let Some(ref prev) = self.previous
            && prev.snap == snap
        {
            return Ok(prev.snapshot.as_ref());
        }
        Err(ThreadError::SnapExpired {
            requested: snap,
            current: self.current_version(),
        })
    }

    /// Clone a shared reference to snapshot version `snap`, returning
    /// [`ThreadError::SnapExpired`] if evicted.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError::SnapExpired`] when `snap` is neither
    /// the current nor previous retained version.
    pub fn get_arc(
        &self,
        snap: u64,
    ) -> Result<Arc<ThreadSnapshot>, ThreadError> {
        if let Some(ref cur) = self.current
            && cur.snap == snap
        {
            return Ok(Arc::clone(&cur.snapshot));
        }
        if let Some(ref prev) = self.previous
            && prev.snap == snap
        {
            return Ok(Arc::clone(&prev.snapshot));
        }
        Err(ThreadError::SnapExpired {
            requested: snap,
            current: self.current_version(),
        })
    }
}

/// Compact read-only arena of decoded `author`, `subject`, `lines`,
/// `bytes`, and sparse `extra` header JSON keyed by `aid` for fast
/// in-memory limit, sort, and process-mark operations on large
/// groups.
#[derive(Debug, Default, Clone)]
pub struct HeaderSlab {
    aids: Vec<u32>,
    slots_by_aid: Vec<(u32, u32)>,
    author_bytes: Vec<u8>,
    author_offs: Vec<u32>,
    subject_bytes: Vec<u8>,
    subject_offs: Vec<u32>,
    lines: Vec<u32>,
    bytes: Vec<u32>,
    extra_json: HashMap<u32, String>,
}

impl HeaderSlab {
    /// Create an empty [`HeaderSlab`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            aids: Vec::new(),
            slots_by_aid: Vec::new(),
            author_bytes: Vec::new(),
            author_offs: vec![0],
            subject_bytes: Vec::new(),
            subject_offs: vec![0],
            lines: Vec::new(),
            bytes: Vec::new(),
            extra_json: HashMap::new(),
        }
    }

    /// Number of indexed articles in this slab.
    #[must_use]
    pub fn len(&self) -> usize {
        self.aids.len()
    }

    /// Whether this slab is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.aids.is_empty()
    }

    /// Approximate heap bytes occupied by this slab.
    #[must_use]
    pub fn approx_bytes(&self) -> usize {
        let fixed = self.aids.capacity() * size_of::<u32>()
            + self.slots_by_aid.capacity() * size_of::<(u32, u32)>()
            + self.author_offs.capacity() * size_of::<u32>()
            + self.subject_offs.capacity() * size_of::<u32>()
            + self.lines.capacity() * size_of::<u32>()
            + self.bytes.capacity() * size_of::<u32>()
            + self.author_bytes.capacity()
            + self.subject_bytes.capacity();
        let extra: usize = self
            .extra_json
            .values()
            .map(|v| {
                size_of::<u32>() + size_of::<String>() + v.capacity()
            })
            .sum();
        fixed + extra
    }

    /// Borrow all `aid`s in linear slab slot order.
    #[must_use]
    pub fn aids(&self) -> &[u32] {
        &self.aids
    }

    /// Look up the linear slot index for `aid` in O(log N).
    #[must_use]
    pub fn slot_of(&self, aid: u32) -> Option<usize> {
        self.slots_by_aid
            .binary_search_by_key(&aid, |&(k, _)| k)
            .ok()
            .map(|pos| self.slots_by_aid[pos].1 as usize)
    }

    /// Return the author string at linear `slot`.
    #[must_use]
    pub fn author_at(&self, slot: usize) -> &str {
        let Some(&lo) = self.author_offs.get(slot) else {
            return "";
        };
        let Some(&hi) = self.author_offs.get(slot + 1) else {
            return "";
        };
        let slice = self
            .author_bytes
            .get(lo as usize..hi as usize)
            .unwrap_or(&[]);
        std::str::from_utf8(slice).unwrap_or("")
    }

    /// Return the subject string at linear `slot`.
    #[must_use]
    pub fn subject_at(&self, slot: usize) -> &str {
        let Some(&lo) = self.subject_offs.get(slot) else {
            return "";
        };
        let Some(&hi) = self.subject_offs.get(slot + 1) else {
            return "";
        };
        let slice = self
            .subject_bytes
            .get(lo as usize..hi as usize)
            .unwrap_or(&[]);
        std::str::from_utf8(slice).unwrap_or("")
    }

    /// Return the line count at linear `slot`.
    #[must_use]
    pub fn lines_at(&self, slot: usize) -> u32 {
        self.lines.get(slot).copied().unwrap_or(0)
    }

    /// Return the byte length at linear `slot`.
    #[must_use]
    pub fn bytes_at(&self, slot: usize) -> u32 {
        self.bytes.get(slot).copied().unwrap_or(0)
    }

    /// Look up the decoded `author` for `aid`.
    #[must_use]
    pub fn author(&self, aid: u32) -> Option<&str> {
        self.slot_of(aid).map(|s| self.author_at(s))
    }

    /// Look up the decoded `subject` for `aid`.
    #[must_use]
    pub fn subject(&self, aid: u32) -> Option<&str> {
        self.slot_of(aid).map(|s| self.subject_at(s))
    }

    /// Look up the article line count for `aid`.
    #[must_use]
    pub fn lines(&self, aid: u32) -> Option<u32> {
        self.slot_of(aid).map(|s| self.lines_at(s))
    }

    /// Look up the article byte length for `aid`.
    #[must_use]
    pub fn bytes(&self, aid: u32) -> Option<u32> {
        self.slot_of(aid).map(|s| self.bytes_at(s))
    }

    /// Look up the optional raw `article.extra` JSON for `aid`.
    #[must_use]
    pub fn extra(&self, aid: u32) -> Option<&str> {
        self.extra_json.get(&aid).map(String::as_str)
    }

    /// Number of indexed articles carrying non-empty `article.extra`.
    #[must_use]
    pub fn extra_len(&self) -> usize {
        self.extra_json.len()
    }

    fn push_raw(
        &mut self,
        aid: u32,
        author: &str,
        subject: &str,
        lines: u32,
        bytes: u32,
        extra: Option<&str>,
    ) {
        let next_a =
            self.author_bytes.len().saturating_add(author.len());
        let next_s =
            self.subject_bytes.len().saturating_add(subject.len());
        let (Ok(end_a), Ok(end_s), Ok(slot)) = (
            u32::try_from(next_a),
            u32::try_from(next_s),
            u32::try_from(self.aids.len()),
        ) else {
            return;
        };
        self.aids.push(aid);
        self.slots_by_aid.push((aid, slot));
        self.author_bytes.extend_from_slice(author.as_bytes());
        self.author_offs.push(end_a);
        self.subject_bytes.extend_from_slice(subject.as_bytes());
        self.subject_offs.push(end_s);
        self.lines.push(lines);
        self.bytes.push(bytes);
        if let Some(ex) = extra
            && !ex.is_empty()
        {
            self.extra_json.insert(aid, ex.to_owned());
        }
    }

    fn finalize_index(&mut self) {
        self.slots_by_aid.sort_unstable_by_key(|&(aid, _)| aid);
    }

    fn compact_to(&self, keep: &HashSet<u32>) -> Self {
        let mut out = Self::new();
        out.aids.reserve(keep.len());
        out.slots_by_aid.reserve(keep.len());
        out.author_offs.reserve(keep.len());
        out.subject_offs.reserve(keep.len());
        out.lines.reserve(keep.len());
        out.bytes.reserve(keep.len());
        for (slot, &aid) in self.aids.iter().enumerate() {
            if keep.contains(&aid) {
                out.push_raw(
                    aid,
                    self.author_at(slot),
                    self.subject_at(slot),
                    self.lines_at(slot),
                    self.bytes_at(slot),
                    self.extra(aid),
                );
            }
        }
        out.finalize_index();
        out
    }

    /// Append header metadata for any `aid` in `aids` that is not yet
    /// present in this slab.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] on SQLite query failure.
    pub fn extend_from_db(
        &mut self,
        reader: &StoreReader,
        aids: &[u32],
    ) -> Result<(), ThreadError> {
        let missing: Vec<u32> = aids
            .iter()
            .copied()
            .filter(|&a| self.slot_of(a).is_none())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let mut added = false;
        reader.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(concat!(
                "SELECT COALESCE(author, ''), ",
                "COALESCE(subject, ''), ",
                "COALESCE(lines, 0), COALESCE(bytes, 0), ",
                "extra FROM article WHERE id = ?1"
            ))?;
            for aid in missing {
                let row: Option<(
                    String,
                    String,
                    i64,
                    i64,
                    Option<String>,
                )> = stmt
                    .query_row([i64::from(aid)], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                        ))
                    })
                    .optional()?;
                if let Some((auth, subj, lines, bytes, ex)) = row {
                    self.push_raw(
                        aid,
                        &auth,
                        &subj,
                        u32::try_from(lines).unwrap_or(0),
                        u32::try_from(bytes).unwrap_or(0),
                        ex.as_deref(),
                    );
                    added = true;
                }
            }
            Ok(())
        })?;
        if added {
            self.finalize_index();
        }
        Ok(())
    }
}

struct RawRow {
    aid: u32,
    num: u32,
    parent: u32,
    root: u32,
    date: i64,
    tflags: u16,
    mflags: u16,
}

impl ThreadSnapshot {
    /// Build a versioned DFS or flat snapshot for `group_id` using
    /// a read-only WAL [`StoreReader`].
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
        Self::build_filtered_with_extras(
            reader,
            group_id,
            snap,
            mode,
            sort,
            collapsed_roots,
            filter,
            &HashSet::new(),
        )
    }

    /// Build a versioned DFS or flat snapshot for `group_id` with an
    /// explicit [`SnapshotFilter`] and session-referred `extra_aids`
    /// injected even if read, outside `limit_count`, or cross-group.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] if the group does not exist or any
    /// SQLite query fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "snapshot build accepts mode, sort, filter, extras"
    )]
    pub fn build_filtered_with_extras(
        reader: &StoreReader,
        group_id: GroupId,
        snap: u64,
        mode: ViewMode,
        sort: SortOrder,
        collapsed_roots: &HashSet<u32>,
        filter: SnapshotFilter,
        extra_aids: &HashSet<u32>,
    ) -> Result<Self, ThreadError> {
        reader
            .with_conn(|conn| {
                let (s, _) = build_snapshot_in_conn(
                    conn,
                    group_id,
                    snap,
                    mode,
                    sort,
                    collapsed_roots,
                    filter,
                    extra_aids,
                    false,
                )?;
                Ok(s)
            })
            .map_err(ThreadError::from)
    }

    /// Build a versioned snapshot together with a compact
    /// [`HeaderSlab`] in a single SQLite pass for sub-10ms regex
    /// limit filtering on large groups.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] if the group does not exist or any
    /// SQLite query fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "snapshot build accepts mode, sort, filter, extras"
    )]
    pub fn build_filtered_with_headers(
        reader: &StoreReader,
        group_id: GroupId,
        snap: u64,
        mode: ViewMode,
        sort: SortOrder,
        collapsed_roots: &HashSet<u32>,
        filter: SnapshotFilter,
        extra_aids: &HashSet<u32>,
    ) -> Result<(Self, HeaderSlab), ThreadError> {
        reader
            .with_conn(|conn| {
                let (s, slab) = build_snapshot_in_conn(
                    conn,
                    group_id,
                    snap,
                    mode,
                    sort,
                    collapsed_roots,
                    filter,
                    extra_aids,
                    true,
                )?;
                Ok((s, slab.unwrap_or_default()))
            })
            .map_err(ThreadError::from)
    }

    /// Build a versioned snapshot and [`HeaderSlab`] over an explicit
    /// list of search-matched `aids`, stitching parent/child threads
    /// among the matched set and computing accurate global or
    /// group-scoped `mflags`.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] on SQLite query failure.
    #[expect(
        clippy::too_many_arguments,
        reason = "search snapshot builder takes mode, sort, and scope"
    )]
    pub fn build_search_with_headers(
        reader: &StoreReader,
        group_id: GroupId,
        snap: u64,
        mode: ViewMode,
        sort: SortOrder,
        collapsed_roots: &HashSet<u32>,
        aids: &[u32],
        origins_by_aid: &HashMap<u32, Vec<ArticleOrigin>>,
        scoped_groups: bool,
    ) -> Result<(Self, HeaderSlab), ThreadError> {
        let global_marks = if scoped_groups {
            None
        } else {
            Some(reader.load_global_marks()?)
        };
        reader
            .with_conn(|conn| {
                build_search_snapshot_in_conn(
                    conn,
                    group_id,
                    snap,
                    mode,
                    sort,
                    collapsed_roots,
                    aids,
                    origins_by_aid,
                    global_marks.as_ref(),
                )
            })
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

        let mut matching = Vec::new();
        reader.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(concat!(
                "SELECT COALESCE(subject, ''), ",
                "COALESCE(author, ''), ",
                "COALESCE(lines, 0), mid ",
                "FROM article WHERE id = ?1"
            ))?;
            for e in &self.entries {
                if e.artnum == 0 {
                    continue;
                }
                let row: Option<(String, String, i64, String)> = stmt
                    .query_row([i64::from(e.aid)], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                        ))
                    })
                    .optional()?;
                let Some((subj, auth, lines, mid)) = row else {
                    continue;
                };
                let matched = match field {
                    SnapshotMatchField::Subject => re.is_match(&subj),
                    SnapshotMatchField::Author => re.is_match(&auth),
                    SnapshotMatchField::Lines => {
                        re.is_match(&lines.to_string())
                    }
                    SnapshotMatchField::Mid => re.is_match(&mid),
                    SnapshotMatchField::Any => {
                        re.is_match(&subj)
                            || re.is_match(&auth)
                            || re.is_match(&mid)
                    }
                    SnapshotMatchField::Artnum
                    | SnapshotMatchField::Date => false,
                };
                if matched {
                    matching.push(e.aid);
                }
            }
            Ok(())
        })?;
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
        reader.with_conn(|conn| {
            let mut sel = conn.prepare_cached(concat!(
                "SELECT COALESCE(subject, '') ",
                "FROM article WHERE id = ?1"
            ))?;
            for &aid in seed_aids {
                if let Some(subj) = sel
                    .query_row([i64::from(aid)], |r| {
                        r.get::<_, String>(0)
                    })
                    .optional()?
                {
                    let key =
                        crate::view::normalize_series_key(&subj);
                    if !key.is_empty() {
                        keys.insert(key);
                    }
                }
            }
            Ok(())
        })?;
        if keys.is_empty() {
            return Ok(Vec::new());
        }

        let mut matched = Vec::new();
        reader.with_conn(|conn| {
            let mut sel = conn.prepare_cached(concat!(
                "SELECT COALESCE(subject, '') ",
                "FROM article WHERE id = ?1"
            ))?;
            for e in &self.entries {
                if e.artnum == 0 {
                    continue;
                }
                if let Some(subj) = sel
                    .query_row([i64::from(e.aid)], |r| {
                        r.get::<_, String>(0)
                    })
                    .optional()?
                {
                    let key =
                        crate::view::normalize_series_key(&subj);
                    if keys.contains(&key) {
                        matched.push(e.aid);
                    }
                }
            }
            Ok(())
        })?;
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
        reader.with_conn(|conn| {
            let mut sel = conn.prepare_cached(concat!(
                "SELECT COALESCE(subject, '') ",
                "FROM article WHERE id = ?1"
            ))?;
            for e in &self.entries {
                if e.artnum == 0 {
                    continue;
                }
                let subj = sel
                    .query_row([i64::from(e.aid)], |r| {
                        r.get::<_, String>(0)
                    })
                    .optional()?
                    .unwrap_or_default();
                let key = crate::view::normalize_series_key(&subj);
                if !buckets.contains_key(&key) {
                    order.push(key.clone());
                }
                buckets.entry(key).or_default().push(e.aid);
            }
            Ok(())
        })?;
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
        self.slice_window_with_process(
            reader, anchor, at, prev_index, before, after, None,
        )
    }

    /// Resolve `anchor` and hydrate the requested window slice with
    /// live `mflags` and optional session `process` marks.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] if hydrating display columns fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "slicing takes anchor, span, and process overlay"
    )]
    pub fn slice_window_with_process(
        &self,
        reader: &StoreReader,
        anchor: Option<Aid>,
        at: WindowAnchorPos,
        prev_index: Option<usize>,
        before: usize,
        after: usize,
        process: Option<&RoaringBitmap>,
    ) -> Result<WindowSlice, ThreadError> {
        self.slice_window_versioned(
            self.snap, reader, anchor, at, prev_index, before, after,
            process,
        )
    }

    /// Resolve `anchor` and hydrate the requested window slice,
    /// stamping `snap_ver` into the returned [`WindowSlice`].
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] if hydrating display columns fails.
    #[expect(
        clippy::too_many_arguments,
        reason = "slicing takes version, anchor, span, and process"
    )]
    pub fn slice_window_versioned(
        &self,
        snap_ver: u64,
        reader: &StoreReader,
        anchor: Option<Aid>,
        at: WindowAnchorPos,
        prev_index: Option<usize>,
        before: usize,
        after: usize,
        process: Option<&RoaringBitmap>,
    ) -> Result<WindowSlice, ThreadError> {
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
        let mut hydrated = Vec::with_capacity(slice.len());

        reader.with_conn(|conn| {
            let mut stmt = conn.prepare_cached(concat!(
                "SELECT COALESCE(lines, 0), COALESCE(author, ''), ",
                "COALESCE(subject, ''), mid, state ",
                "FROM article WHERE id = ?1"
            ))?;
            for (offset, &base_entry) in slice.iter().enumerate() {
                let mut entry = base_entry;
                let mut mf = self.mflags_at(start + offset);
                if process.is_some_and(|bm| bm.contains(entry.aid)) {
                    mf |= MFLAG_PROCESSABLE;
                } else {
                    mf &= !MFLAG_PROCESSABLE;
                }
                entry.mflags = mf;
                let (lines, author, subject, mid, state): (
                    i64,
                    String,
                    String,
                    String,
                    i64,
                ) = stmt
                    .query_row([i64::from(entry.aid)], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                        ))
                    })
                    .optional()?
                    .unwrap_or_else(|| {
                        (
                            0,
                            String::new(),
                            String::new(),
                            String::new(),
                            0,
                        )
                    });

                let (disp_author, disp_subject) = if state == 0 {
                    (
                        "<sparse>".to_owned(),
                        format!("[missing <{mid}>]"),
                    )
                } else {
                    (author, subject)
                };

                let guide = self.compute_guide_prefix(start + offset);
                hydrated.push(HydratedRow {
                    entry,
                    lines,
                    author: disp_author,
                    subject: disp_subject,
                    score: 0,
                    guide_prefix: guide,
                });
            }
            Ok(())
        })?;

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
                let db_anc: Option<usize> =
                    reader.with_conn(|conn| {
                        let mut sel =
                            conn.prepare_cached(concat!(
                                "SELECT parent FROM article ",
                                "WHERE id = ?1"
                            ))?;
                        let mut visited_db: HashSet<i64> =
                            HashSet::new();
                        let mut node = Some(target_aid.get());
                        for _ in 0..65_536 {
                            let Some(id) = node else {
                                break;
                            };
                            if !visited_db.insert(id) {
                                break;
                            }
                            let par: Option<i64> = sel
                                .query_row([id], |r| r.get(0))
                                .optional()?
                                .flatten();
                            if let Some(p_id) = par
                                && let Ok(p32) = u32::try_from(p_id)
                                && let Some(&idx) =
                                    self.aid_to_index.get(&p32)
                            {
                                return Ok(Some(idx as usize));
                            }
                            node = par;
                        }
                        Ok(None)
                    })?;
                if let Some(idx) = db_anc {
                    return Ok((idx, true));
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

fn load_all_group_marks(
    conn: &Connection,
    group_id: i64,
    epoch: i64,
) -> Result<[RoaringBitmap; 10], nnus_store::StoreError> {
    let mut bms: [RoaringBitmap; 10] =
        std::array::from_fn(|_| RoaringBitmap::new());
    let mut stmt = conn.prepare(concat!(
        "SELECT kind, bitmap FROM mark ",
        "WHERE grp = ?1 AND epoch = ?2"
    ))?;
    let rows = stmt.query_map((group_id, epoch), |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
    })?;
    for row in rows {
        let (kind_raw, blob) = row?;
        if let Some(kind) = ArticleMark::from_i64(kind_raw) {
            bms[kind as usize] = deserialize_bitmap(&blob)?;
        }
    }
    Ok(bms)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal snapshot builder receives view configuration"
)]
fn build_snapshot_in_conn(
    conn: &Connection,
    group_id: GroupId,
    snap: u64,
    mode: ViewMode,
    sort: SortOrder,
    collapsed_roots: &HashSet<u32>,
    filter: SnapshotFilter,
    extra_aids: &HashSet<u32>,
    collect_headers: bool,
) -> Result<
    (ThreadSnapshot, Option<HeaderSlab>),
    nnus_store::StoreError,
> {
    let epoch: i64 = conn
        .query_row(
            "SELECT epoch FROM group_info WHERE id = ?1",
            [group_id.get()],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| {
            nnus_store::StoreError::NotFound(format!(
                "group {}",
                group_id.get()
            ))
        })?;

    let marks = load_all_group_marks(conn, group_id.get(), epoch)?;
    let read_bm = &marks[ArticleMark::Read as usize];
    let ticked_bm = &marks[ArticleMark::Ticked as usize];
    let dormant_bm = &marks[ArticleMark::Dormant as usize];
    let expirable_bm = &marks[ArticleMark::Expirable as usize];
    let killed_bm = &marks[ArticleMark::Killed as usize];
    let replied_bm = &marks[ArticleMark::Replied as usize];
    let seen_bm = &marks[ArticleMark::Seen as usize];
    let forwarded_bm = &marks[ArticleMark::Forwarded as usize];
    let saved_bm = &marks[ArticleMark::Saved as usize];
    let downloadable_bm = &marks[ArticleMark::Downloadable as usize];

    let mut raw: Vec<RawRow> = Vec::new();
    let mut aid_to_raw: HashMap<u32, usize> = HashMap::new();
    let mut slab = collect_headers.then(HeaderSlab::new);
    if collect_headers {
        let mut stmt = conn.prepare(concat!(
            "SELECT mb.artnum, m.id, COALESCE(m.parent, 0), ",
            "COALESCE(m.root, m.id), COALESCE(m.date, 0), ",
            "m.thread_flags, m.state, ",
            "COALESCE(m.author, ''), COALESCE(m.subject, ''), ",
            "COALESCE(m.lines, 0), COALESCE(m.bytes, 0), ",
            "m.extra ",
            "FROM group_article mb ",
            "JOIN article m ON m.id = mb.aid ",
            "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
            "ORDER BY mb.artnum ASC"
        ))?;
        let mut rows = stmt.query((group_id.get(), epoch))?;
        while let Some(r) = rows.next()? {
            let num: i64 = r.get(0)?;
            let aid: i64 = r.get(1)?;
            let parent: i64 = r.get(2)?;
            let root: i64 = r.get(3)?;
            let date: i64 = r.get(4)?;
            let tflags: i64 = r.get(5)?;
            let state: i64 = r.get(6)?;
            let Ok(aid32) = u32::try_from(aid) else {
                continue;
            };
            if aid_to_raw.contains_key(&aid32) {
                continue;
            }
            let num32 = u32::try_from(num).unwrap_or(0);
            let par32 = u32::try_from(parent).unwrap_or(0);
            let root32 = u32::try_from(root).unwrap_or(aid32);
            let mut mflags = 0u16;
            if !read_bm.contains(num32) {
                mflags |= MFLAG_UNREAD;
            }
            if ticked_bm.contains(num32) {
                mflags |= MFLAG_TICKED;
            }
            if dormant_bm.contains(num32) {
                mflags |= MFLAG_DORMANT;
            }
            if state == 0 {
                mflags |= MFLAG_SPARSE;
            } else if state == 2 {
                mflags |= MFLAG_FETCHED;
            } else if state == 3 {
                mflags |= MFLAG_PERSISTENT | MFLAG_FETCHED;
            }
            if expirable_bm.contains(num32) {
                mflags |= MFLAG_EXPIRABLE;
            }
            if replied_bm.contains(num32) {
                mflags |= MFLAG_REPLIED;
            }
            if forwarded_bm.contains(num32) {
                mflags |= MFLAG_FORWARDED;
            }
            if saved_bm.contains(num32) {
                mflags |= MFLAG_SAVED;
            }
            if !seen_bm.contains(num32) {
                mflags |= MFLAG_UNSEEN;
            }
            if killed_bm.contains(num32) {
                mflags |= MFLAG_KILLED;
            }
            if downloadable_bm.contains(num32) {
                mflags |= MFLAG_DOWNLOADABLE;
            }
            if let Some(ref mut sb) = slab {
                let auth = r.get_ref(7)?.as_str().unwrap_or("");
                let subj = r.get_ref(8)?.as_str().unwrap_or("");
                let lines = r.get::<_, i64>(9).unwrap_or(0);
                let bytes = r.get::<_, i64>(10).unwrap_or(0);
                let ex =
                    r.get_ref(11)?.as_str_or_null().ok().flatten();
                sb.push_raw(
                    aid32,
                    auth,
                    subj,
                    u32::try_from(lines).unwrap_or(0),
                    u32::try_from(bytes).unwrap_or(0),
                    ex,
                );
            }
            let idx = raw.len();
            aid_to_raw.insert(aid32, idx);
            raw.push(RawRow {
                aid: aid32,
                num: num32,
                parent: par32,
                root: root32,
                date,
                tflags: (tflags & 0x00ff) as u16,
                mflags,
            });
        }
    } else {
        let mut stmt = conn.prepare(concat!(
            "SELECT mb.artnum, m.id, COALESCE(m.parent, 0), ",
            "COALESCE(m.root, m.id), COALESCE(m.date, 0), ",
            "m.thread_flags, m.state ",
            "FROM group_article mb ",
            "JOIN article m ON m.id = mb.aid ",
            "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
            "ORDER BY mb.artnum ASC"
        ))?;
        let rows = stmt.query_map((group_id.get(), epoch), |r| {
            let num: i64 = r.get(0)?;
            let aid: i64 = r.get(1)?;
            let parent: i64 = r.get(2)?;
            let root: i64 = r.get(3)?;
            let date: i64 = r.get(4)?;
            let tflags: i64 = r.get(5)?;
            let state: i64 = r.get(6)?;
            Ok((num, aid, parent, root, date, tflags, state))
        })?;
        for row in rows {
            let (num, aid, parent, root, date, tflags, state) = row?;
            let Ok(aid32) = u32::try_from(aid) else {
                continue;
            };
            let num32 = u32::try_from(num).unwrap_or(0);
            let par32 = u32::try_from(parent).unwrap_or(0);
            let root32 = u32::try_from(root).unwrap_or(aid32);
            let mut mflags = 0u16;
            if !read_bm.contains(num32) {
                mflags |= MFLAG_UNREAD;
            }
            if ticked_bm.contains(num32) {
                mflags |= MFLAG_TICKED;
            }
            if dormant_bm.contains(num32) {
                mflags |= MFLAG_DORMANT;
            }
            if state == 0 {
                mflags |= MFLAG_SPARSE;
            } else if state == 2 {
                mflags |= MFLAG_FETCHED;
            } else if state == 3 {
                mflags |= MFLAG_PERSISTENT | MFLAG_FETCHED;
            }
            if expirable_bm.contains(num32) {
                mflags |= MFLAG_EXPIRABLE;
            }
            if replied_bm.contains(num32) {
                mflags |= MFLAG_REPLIED;
            }
            if forwarded_bm.contains(num32) {
                mflags |= MFLAG_FORWARDED;
            }
            if saved_bm.contains(num32) {
                mflags |= MFLAG_SAVED;
            }
            if !seen_bm.contains(num32) {
                mflags |= MFLAG_UNSEEN;
            }
            if killed_bm.contains(num32) {
                mflags |= MFLAG_KILLED;
            }
            if downloadable_bm.contains(num32) {
                mflags |= MFLAG_DOWNLOADABLE;
            }

            if aid_to_raw.contains_key(&aid32) {
                continue;
            }
            let idx = raw.len();
            aid_to_raw.insert(aid32, idx);
            raw.push(RawRow {
                aid: aid32,
                num: num32,
                parent: par32,
                root: root32,
                date,
                tflags: (tflags & 0x00ff) as u16,
                mflags,
            });
        }
    }

    // Preserve extra ticked / dormant / referred rows when `Y t`,
    // `Y d`, or `article.refer` pulls them into a capped or
    // unread-only view.
    let mut forced_extra: Vec<RawRow> = Vec::new();
    if filter.include_all_ticked
        || filter.include_all_dormant
        || !extra_aids.is_empty()
    {
        for r in &raw {
            let want_t = filter.include_all_ticked
                && (r.mflags & MFLAG_TICKED) != 0;
            let want_d = filter.include_all_dormant
                && (r.mflags & MFLAG_DORMANT) != 0;
            let want_e = extra_aids.contains(&r.aid);
            if want_t || want_d || want_e {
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
        // Strict Gnus dormant rule: dormant articles stay hidden on
        // unread-only entry unless their thread contains an unread
        // non-dormant article or `include_all_dormant` is set.
        let mut unread_roots: HashSet<u32> = HashSet::new();
        if !filter.include_all_dormant {
            for r in &raw {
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
    if let Some(ref mut sb) = slab {
        if raw.len().saturating_mul(2) < sb.len() {
            let keep: HashSet<u32> =
                raw.iter().map(|r| r.aid).collect();
            *sb = sb.compact_to(&keep);
        } else {
            sb.finalize_index();
        }
    }
    // Pull in cross-group or external referred articles (`artnum=0`)
    // that are not members of this group's `group_article` table.
    if !extra_aids.is_empty() {
        let mut ext_ids: Vec<u32> = extra_aids
            .iter()
            .copied()
            .filter(|id| !aid_to_raw.contains_key(id))
            .collect();
        ext_ids.sort_unstable();
        if !ext_ids.is_empty() {
            let mut sel = conn.prepare_cached(concat!(
                "SELECT id, COALESCE(parent, 0), ",
                "COALESCE(root, id), COALESCE(date, 0), ",
                "thread_flags, state, ",
                "COALESCE(author, ''), COALESCE(subject, ''), ",
                "COALESCE(lines, 0), COALESCE(bytes, 0), extra ",
                "FROM article WHERE id = ?1"
            ))?;
            struct ExtArticleRow {
                aid: i64,
                par: i64,
                root: i64,
                date: i64,
                tflags: i64,
                state: i64,
                auth: String,
                subj: String,
                lines: i64,
                bytes: i64,
                extra: Option<String>,
            }
            let mut slab_dirty = false;
            for need in ext_ids {
                let fetched: Option<ExtArticleRow> = sel
                    .query_row([i64::from(need)], |r| {
                        Ok(ExtArticleRow {
                            aid: r.get(0)?,
                            par: r.get(1)?,
                            root: r.get(2)?,
                            date: r.get(3)?,
                            tflags: r.get(4)?,
                            state: r.get(5)?,
                            auth: r.get(6)?,
                            subj: r.get(7)?,
                            lines: r.get(8)?,
                            bytes: r.get(9)?,
                            extra: r.get(10)?,
                        })
                    })
                    .optional()?;
                if let Some(ext) = fetched
                    && let Ok(aid32) = u32::try_from(ext.aid)
                    && !aid_to_raw.contains_key(&aid32)
                {
                    let par32 = u32::try_from(ext.par).unwrap_or(0);
                    let root32 =
                        u32::try_from(ext.root).unwrap_or(aid32);
                    let mut mflags = 0u16;
                    if ext.state == 0 {
                        mflags |= MFLAG_SPARSE;
                    } else if ext.state == 2 {
                        mflags |= MFLAG_FETCHED;
                    } else if ext.state == 3 {
                        mflags |= MFLAG_PERSISTENT | MFLAG_FETCHED;
                    }
                    if let Some(ref mut sb) = slab
                        && sb.slot_of(aid32).is_none()
                    {
                        sb.push_raw(
                            aid32,
                            &ext.auth,
                            &ext.subj,
                            u32::try_from(ext.lines).unwrap_or(0),
                            u32::try_from(ext.bytes).unwrap_or(0),
                            ext.extra.as_deref(),
                        );
                        slab_dirty = true;
                    }
                    let idx = raw.len();
                    aid_to_raw.insert(aid32, idx);
                    raw.push(RawRow {
                        aid: aid32,
                        num: 0,
                        parent: par32,
                        root: root32,
                        date: ext.date,
                        tflags: (ext.tflags & 0x00ff) as u16,
                        mflags,
                    });
                }
            }
            if slab_dirty && let Some(ref mut sb) = slab {
                sb.finalize_index();
            }
        }
    }

    if mode == ViewMode::Flat {
        return Ok((
            build_flat_snapshot(group_id, epoch, snap, sort, raw),
            slab,
        ));
    }

    // For unfiltered group snapshots, pull in missing ancestor nodes
    // (state=0 sparse or cross-posted parents) so DFS stays intact.
    // For filtered snapshots (`!include_read` or `limit_count`), keep
    // the exact filtered article set and re-parent through excluded
    // ancestors to the nearest included ancestor.
    if !filter.is_filtered() {
        let mut missing: Vec<u32> = Vec::new();
        for r in &raw {
            if r.parent != 0 && !aid_to_raw.contains_key(&r.parent) {
                missing.push(r.parent);
            }
        }
        if !missing.is_empty() {
            let mut sel = conn.prepare_cached(concat!(
                "SELECT id, COALESCE(parent, 0), ",
                "COALESCE(root, id), ",
                "COALESCE(date, 0), thread_flags, state ",
                "FROM article WHERE id = ?1"
            ))?;
            let mut cursor = 0usize;
            while cursor < missing.len() {
                let need = missing[cursor];
                cursor += 1;
                if aid_to_raw.contains_key(&need) {
                    continue;
                }
                let fetched: Option<(i64, i64, i64, i64, i64, i64)> =
                    sel.query_row([i64::from(need)], |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    })
                    .optional()?;
                if let Some((aid, par, root, date, tflags, state)) =
                    fetched
                    && let Ok(aid32) = u32::try_from(aid)
                {
                    let par32 = u32::try_from(par).unwrap_or(0);
                    let root32 = u32::try_from(root).unwrap_or(aid32);
                    let mut mflags = 0u16;
                    if state == 0 {
                        mflags |= MFLAG_SPARSE;
                    } else if state == 2 {
                        mflags |= MFLAG_FETCHED;
                    } else if state == 3 {
                        mflags |= MFLAG_PERSISTENT | MFLAG_FETCHED;
                    }
                    let idx = raw.len();
                    aid_to_raw.insert(aid32, idx);
                    raw.push(RawRow {
                        aid: aid32,
                        num: 0,
                        parent: par32,
                        root: root32,
                        date,
                        tflags: (tflags & 0x00ff) as u16,
                        mflags,
                    });
                    if par32 != 0 && !aid_to_raw.contains_key(&par32)
                    {
                        missing.push(par32);
                    }
                }
            }
        }
    } else if !raw.is_empty() {
        let mut sel = conn.prepare_cached(
            "SELECT COALESCE(parent, 0) FROM article WHERE id = ?1",
        )?;
        let mut resolved: HashMap<u32, u32> = HashMap::new();
        for r in &mut raw {
            if r.parent == 0 || aid_to_raw.contains_key(&r.parent) {
                continue;
            }
            let mut chain: Vec<u32> = Vec::new();
            let mut cur = r.parent;
            let mut target = 0u32;
            for _ in 0..1024 {
                if cur == 0 {
                    break;
                }
                if cur == r.aid {
                    target = 0;
                    break;
                }
                if aid_to_raw.contains_key(&cur) {
                    target = cur;
                    break;
                }
                if let Some(&cached) = resolved.get(&cur) {
                    target = if cached == r.aid { 0 } else { cached };
                    break;
                }
                if chain.contains(&cur) {
                    break;
                }
                chain.push(cur);
                let next: Option<i64> = sel
                    .query_row([i64::from(cur)], |row| row.get(0))
                    .optional()?;
                cur = next
                    .and_then(|v| u32::try_from(v).ok())
                    .unwrap_or(0);
            }
            for node in chain {
                resolved.insert(node, target);
            }
            r.parent = target;
        }
    }

    let (ts, _) = assemble_threaded_snapshot(
        group_id,
        epoch,
        snap,
        mode,
        sort,
        collapsed_roots,
        raw,
        &aid_to_raw,
    );
    Ok((ts, slab))
}

#[expect(
    clippy::too_many_arguments,
    reason = "search snapshot builder aggregates marks and headers"
)]
fn build_search_snapshot_in_conn(
    conn: &Connection,
    group_id: GroupId,
    snap: u64,
    mode: ViewMode,
    sort: SortOrder,
    collapsed_roots: &HashSet<u32>,
    aids: &[u32],
    origins_by_aid: &HashMap<u32, Vec<ArticleOrigin>>,
    global_marks: Option<&nnus_store::GlobalMarks>,
) -> Result<(ThreadSnapshot, HeaderSlab), nnus_store::StoreError> {
    let mut slab = HeaderSlab::new();
    if aids.is_empty() {
        return Ok((
            ThreadSnapshot::from_entries(
                snap,
                group_id,
                1,
                mode,
                sort,
                Vec::new(),
                HashMap::new(),
            ),
            slab,
        ));
    }

    // Cache per-group mark bitmaps lazily for all origin groups
    // referenced by matched articles.
    let mut group_marks_cache: HashMap<i64, [RoaringBitmap; 10]> =
        HashMap::new();
    let mut epoch_stmt = conn.prepare_cached(
        "SELECT epoch FROM group_info WHERE id = ?1",
    )?;
    for origins in origins_by_aid.values() {
        for orig in origins {
            let gid_i64 = orig.group_id.get();
            if group_marks_cache.contains_key(&gid_i64) {
                continue;
            }
            if let Some(ep) = epoch_stmt
                .query_row([gid_i64], |r| r.get::<_, i64>(0))
                .optional()?
            {
                let bms = load_all_group_marks(conn, gid_i64, ep)?;
                group_marks_cache.insert(gid_i64, bms);
            }
        }
    }

    let mut raw: Vec<RawRow> = Vec::with_capacity(aids.len());
    let mut aid_to_raw: HashMap<u32, usize> =
        HashMap::with_capacity(aids.len());
    let mut art_stmt = conn.prepare_cached(concat!(
        "SELECT id, COALESCE(parent, 0), COALESCE(root, id), ",
        "COALESCE(date, 0), thread_flags, state, ",
        "COALESCE(author, ''), COALESCE(subject, ''), ",
        "COALESCE(lines, 0), COALESCE(bytes, 0), extra ",
        "FROM article WHERE id = ?1"
    ))?;

    for &aid32 in aids {
        if aid_to_raw.contains_key(&aid32) {
            continue;
        }
        let fetched = art_stmt
            .query_row([i64::from(aid32)], |r| {
                Ok((
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, Option<String>>(10)?,
                ))
            })
            .optional()?;
        let Some((
            parent,
            root,
            date,
            tflags,
            state,
            auth,
            subj,
            lines,
            bytes,
            extra,
        )) = fetched
        else {
            continue;
        };

        let origins = origins_by_aid
            .get(&aid32)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        // Use the primary origin artnum (or non-zero `aid32`) so
        // Summary operations treat matched search rows as real.
        let num32 =
            origins.first().map_or(aid32.max(1), |o| o.artnum.max(1));

        let mut mflags = 0u16;
        if state == 0 {
            mflags |= MFLAG_SPARSE;
        } else if state == 2 {
            mflags |= MFLAG_FETCHED;
        } else if state == 3 {
            mflags |= MFLAG_PERSISTENT | MFLAG_FETCHED;
        }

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
                    if bms[ArticleMark::Expirable as usize]
                        .contains(n)
                    {
                        mflags |= MFLAG_EXPIRABLE;
                    }
                    if bms[ArticleMark::Replied as usize].contains(n)
                    {
                        mflags |= MFLAG_REPLIED;
                    }
                    if bms[ArticleMark::Forwarded as usize]
                        .contains(n)
                    {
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
                    if bms[ArticleMark::Downloadable as usize]
                        .contains(n)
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
                    let n = orig.artnum;
                    if !bms[ArticleMark::Read as usize].contains(n) {
                        mflags |= MFLAG_UNREAD;
                    }
                    if bms[ArticleMark::Ticked as usize].contains(n) {
                        mflags |= MFLAG_TICKED;
                    }
                    if bms[ArticleMark::Dormant as usize].contains(n)
                    {
                        mflags |= MFLAG_DORMANT;
                    }
                    if bms[ArticleMark::Expirable as usize]
                        .contains(n)
                    {
                        mflags |= MFLAG_EXPIRABLE;
                    }
                    if bms[ArticleMark::Replied as usize].contains(n)
                    {
                        mflags |= MFLAG_REPLIED;
                    }
                    if bms[ArticleMark::Forwarded as usize]
                        .contains(n)
                    {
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
                    if bms[ArticleMark::Downloadable as usize]
                        .contains(n)
                    {
                        mflags |= MFLAG_DOWNLOADABLE;
                    }
                }
            }
        }

        slab.push_raw(
            aid32,
            &auth,
            &subj,
            u32::try_from(lines).unwrap_or(0),
            u32::try_from(bytes).unwrap_or(0),
            extra.as_deref(),
        );
        let idx = raw.len();
        aid_to_raw.insert(aid32, idx);
        raw.push(RawRow {
            aid: aid32,
            num: num32,
            parent: u32::try_from(parent).unwrap_or(0),
            root: u32::try_from(root).unwrap_or(aid32),
            date,
            tflags: (tflags & 0x00ff) as u16,
            mflags,
        });
    }
    slab.finalize_index();

    if mode == ViewMode::Flat {
        return Ok((
            build_flat_snapshot(group_id, 1, snap, sort, raw),
            slab,
        ));
    }

    // Reparent through non-matched ancestors to the nearest matched
    // ancestor so search-hit replies thread neatly together.
    let mut par_stmt = conn.prepare_cached(
        "SELECT COALESCE(parent, 0) FROM article WHERE id = ?1",
    )?;
    let mut resolved: HashMap<u32, u32> = HashMap::new();
    for r in &mut raw {
        if r.parent == 0 || aid_to_raw.contains_key(&r.parent) {
            continue;
        }
        let mut chain: Vec<u32> = Vec::new();
        let mut cur = r.parent;
        let mut target = 0u32;
        for _ in 0..1024 {
            if cur == 0 || cur == r.aid {
                target = 0;
                break;
            }
            if aid_to_raw.contains_key(&cur) {
                target = cur;
                break;
            }
            if let Some(&cached) = resolved.get(&cur) {
                target = if cached == r.aid { 0 } else { cached };
                break;
            }
            if chain.contains(&cur) {
                break;
            }
            chain.push(cur);
            let next: Option<i64> = par_stmt
                .query_row([i64::from(cur)], |row| row.get(0))
                .optional()?;
            cur =
                next.and_then(|v| u32::try_from(v).ok()).unwrap_or(0);
        }
        for node in chain {
            resolved.insert(node, target);
        }
        r.parent = target;
    }

    let (ts, _) = assemble_threaded_snapshot(
        group_id,
        1,
        snap,
        mode,
        sort,
        collapsed_roots,
        raw,
        &aid_to_raw,
    );
    Ok((ts, slab))
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared CSR DFS threaded snapshot assembly"
)]
fn assemble_threaded_snapshot(
    group_id: GroupId,
    epoch: i64,
    snap: u64,
    mode: ViewMode,
    sort: SortOrder,
    collapsed_roots: &HashSet<u32>,
    raw: Vec<RawRow>,
    aid_to_raw: &HashMap<u32, usize>,
) -> (ThreadSnapshot, ()) {
    let n = raw.len();
    let mut parent_idx: Vec<u32> = vec![u32::MAX; n];
    let mut child_counts: Vec<u32> = vec![0; n];
    let mut roots: Vec<u32> = Vec::new();

    for (i, r) in raw.iter().enumerate() {
        if r.parent != 0
            && let Some(&p) = aid_to_raw.get(&r.parent)
            && p != i
        {
            parent_idx[i] = p as u32;
            child_counts[p] += 1;
        } else {
            roots.push(i as u32);
        }
    }

    let mut offsets: Vec<u32> = Vec::with_capacity(n + 1);
    let mut total_edges = 0u32;
    for &c in &child_counts {
        offsets.push(total_edges);
        total_edges += c;
    }
    offsets.push(total_edges);

    let mut children: Vec<u32> = vec![0; total_edges as usize];
    let mut write_pos = offsets[..n].to_vec();
    for (i, &p) in parent_idx.iter().enumerate() {
        if p != u32::MAX {
            let slot = write_pos[p as usize] as usize;
            children[slot] = i as u32;
            write_pos[p as usize] += 1;
        }
    }
    drop(write_pos);
    drop(child_counts);

    for i in 0..n {
        let start = offsets[i] as usize;
        let end = offsets[i + 1] as usize;
        if end - start > 1 {
            children[start..end].sort_unstable_by(|&a, &b| {
                let ra = &raw[a as usize];
                let rb = &raw[b as usize];
                (ra.date, ra.num, ra.aid)
                    .cmp(&(rb.date, rb.num, rb.aid))
            });
        }
    }

    let mut root_max_date: HashMap<u32, i64> =
        HashMap::with_capacity(roots.len());
    let mut root_max_num: HashMap<u32, u32> =
        HashMap::with_capacity(roots.len());
    let mut walk: Vec<u32> = Vec::with_capacity(128);
    for &root_i in &roots {
        let root_aid = raw[root_i as usize].aid;
        let mut max_d = i64::MIN;
        let mut max_n = 0u32;
        walk.push(root_i);
        while let Some(u) = walk.pop() {
            let r = &raw[u as usize];
            if r.date > max_d {
                max_d = r.date;
            }
            if r.num > max_n {
                max_n = r.num;
            }
            let c_start = offsets[u as usize] as usize;
            let c_end = offsets[u as usize + 1] as usize;
            for &ch in &children[c_start..c_end] {
                walk.push(ch);
            }
        }
        root_max_date.insert(root_aid, max_d);
        root_max_num.insert(root_aid, max_n);
    }
    drop(walk);

    roots.sort_unstable_by(|&a, &b| {
        let ra = &raw[a as usize];
        let rb = &raw[b as usize];
        match sort {
            SortOrder::Activity => {
                let ka = (
                    root_max_date
                        .get(&ra.aid)
                        .copied()
                        .unwrap_or(ra.date),
                    ra.date,
                    ra.num,
                    ra.aid,
                );
                let kb = (
                    root_max_date
                        .get(&rb.aid)
                        .copied()
                        .unwrap_or(rb.date),
                    rb.date,
                    rb.num,
                    rb.aid,
                );
                ka.cmp(&kb)
            }
            SortOrder::Date => (ra.date, ra.num, ra.aid)
                .cmp(&(rb.date, rb.num, rb.aid)),
            SortOrder::Artnum => {
                let na = root_max_num
                    .get(&ra.aid)
                    .copied()
                    .unwrap_or(ra.num);
                let nb = root_max_num
                    .get(&rb.aid)
                    .copied()
                    .unwrap_or(rb.num);
                (na, ra.date, ra.aid).cmp(&(nb, rb.date, rb.aid))
            }
        }
    });
    drop(root_max_date);
    drop(root_max_num);

    let mut entries: Vec<SnapshotEntry> = Vec::with_capacity(n);
    let mut aid_to_index: HashMap<u32, u32> =
        HashMap::with_capacity(n);
    let mut hidden_parents: HashMap<u32, u32> = HashMap::new();
    let mut stack: Vec<(u32, u16, bool, bool)> =
        Vec::with_capacity(128);

    for &root_i in &roots {
        let root_aid = raw[root_i as usize].aid;
        stack.push((root_i, 0, true, false));

        while let Some((u, depth, is_last, hidden)) = stack.pop() {
            let r = &raw[u as usize];
            let c_start = offsets[u as usize] as usize;
            let c_end = offsets[u as usize + 1] as usize;
            let has_children = c_end > c_start;
            let node_collapsed = !hidden
                && collapsed_roots.contains(&r.aid)
                && has_children;

            if hidden {
                if r.parent != 0 {
                    hidden_parents.insert(r.aid, r.parent);
                }
            } else {
                let mut tree_bits = 0u16;
                let mut wire_tflags = r.tflags & 0x00ff;
                if is_last {
                    tree_bits |= TREE_BIT_LAST_CHILD;
                    wire_tflags |= TFLAG_TREE_LAST_CHILD;
                }
                if has_children {
                    tree_bits |= TREE_BIT_HAS_CHILDREN;
                    wire_tflags |= TFLAG_TREE_HAS_CHILDREN;
                }
                if node_collapsed {
                    tree_bits |= TREE_BIT_COLLAPSED;
                    wire_tflags |= TFLAG_TREE_COLLAPSED;
                }
                let pos = entries.len() as u32;
                aid_to_index.insert(r.aid, pos);
                entries.push(SnapshotEntry {
                    aid: r.aid,
                    artnum: r.num,
                    root: root_aid,
                    parent: r.parent,
                    date: r.date,
                    depth,
                    tflags: wire_tflags,
                    mflags: r.mflags,
                    tree_bits,
                });
            }

            let child_hidden = hidden || node_collapsed;
            let child_depth = depth.saturating_add(1);
            for pos in (c_start..c_end).rev() {
                let ch = children[pos];
                let ch_last = pos + 1 == c_end;
                stack.push((ch, child_depth, ch_last, child_hidden));
            }
        }
    }

    let live_mflags =
        entries.iter().map(|e| AtomicU16::new(e.mflags)).collect();
    (
        ThreadSnapshot {
            snap,
            group_id,
            epoch,
            mode,
            sort,
            entries,
            live_mflags,
            aid_to_index,
            hidden_parents,
        },
        (),
    )
}

fn mflags_masks_for_action(action: MarkAction) -> (u16, u16) {
    let (set_marks, clear_marks) = action.transitions();
    let mut set_bits = 0u16;
    let mut clear_bits = 0u16;
    for &kind in set_marks {
        match kind {
            ArticleMark::Read => clear_bits |= MFLAG_UNREAD,
            ArticleMark::Seen => clear_bits |= MFLAG_UNSEEN,
            ArticleMark::Ticked => set_bits |= MFLAG_TICKED,
            ArticleMark::Dormant => set_bits |= MFLAG_DORMANT,
            ArticleMark::Expirable => set_bits |= MFLAG_EXPIRABLE,
            ArticleMark::Killed => set_bits |= MFLAG_KILLED,
            ArticleMark::Replied => set_bits |= MFLAG_REPLIED,
            ArticleMark::Forwarded => set_bits |= MFLAG_FORWARDED,
            ArticleMark::Saved => set_bits |= MFLAG_SAVED,
            ArticleMark::Downloadable => {
                set_bits |= MFLAG_DOWNLOADABLE;
            }
        }
    }
    for &kind in clear_marks {
        match kind {
            ArticleMark::Read => set_bits |= MFLAG_UNREAD,
            ArticleMark::Seen => set_bits |= MFLAG_UNSEEN,
            ArticleMark::Ticked => clear_bits |= MFLAG_TICKED,
            ArticleMark::Dormant => clear_bits |= MFLAG_DORMANT,
            ArticleMark::Expirable => clear_bits |= MFLAG_EXPIRABLE,
            ArticleMark::Killed => clear_bits |= MFLAG_KILLED,
            ArticleMark::Replied => clear_bits |= MFLAG_REPLIED,
            ArticleMark::Forwarded => clear_bits |= MFLAG_FORWARDED,
            ArticleMark::Saved => clear_bits |= MFLAG_SAVED,
            ArticleMark::Downloadable => {
                clear_bits |= MFLAG_DOWNLOADABLE;
            }
        }
    }
    (set_bits, clear_bits)
}

fn build_flat_snapshot(
    group_id: GroupId,
    epoch: i64,
    snap: u64,
    sort: SortOrder,
    mut raw: Vec<RawRow>,
) -> ThreadSnapshot {
    raw.sort_unstable_by(|a, b| match sort {
        SortOrder::Activity | SortOrder::Date => {
            (a.date, a.num, a.aid).cmp(&(b.date, b.num, b.aid))
        }
        SortOrder::Artnum => {
            (a.num, a.date, a.aid).cmp(&(b.num, b.date, b.aid))
        }
    });

    let mut entries = Vec::with_capacity(raw.len());
    let mut aid_to_index = HashMap::with_capacity(raw.len());
    for (i, r) in raw.into_iter().enumerate() {
        aid_to_index.insert(r.aid, i as u32);
        entries.push(SnapshotEntry {
            aid: r.aid,
            artnum: r.num,
            root: r.root,
            parent: r.parent,
            date: r.date,
            depth: 0,
            tflags: (r.tflags & 0x00ff) | TFLAG_TREE_LAST_CHILD,
            mflags: r.mflags,
            tree_bits: TREE_BIT_LAST_CHILD,
        });
    }

    let live_mflags =
        entries.iter().map(|e| AtomicU16::new(e.mflags)).collect();
    ThreadSnapshot {
        snap,
        group_id,
        epoch,
        mode: ViewMode::Flat,
        sort,
        entries,
        live_mflags,
        aid_to_index,
        hidden_parents: HashMap::new(),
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

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use nnus_core::{PackLoc, ServerId};
    use nnus_store::{
        ArticleMark, FetchedBodyUpdate, MarkOp, PackMetaUpdate,
        StoreWriter, parse_overview_tsv_line,
    };

    use super::*;
    use crate::import_and_stitch_overviews;

    fn test_db_path(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nnus-snap-flags-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        dir.join("meta.sqlite")
    }

    #[test]
    fn snapshot_sets_extended_mflags_and_high_byte_tflags()
    -> Result<(), String> {
        let db = test_db_path("all-bits");
        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sid: ServerId = writer
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;

        let rows: Vec<_> = [
            concat!(
                "gmane.flags\t1\tRoot\tAlice <a@ex.org>\t",
                "Thu, 01 Jan 2026 00:01:00 +0000\t",
                "<root@flags.test>\t\t100\t5\t",
                "Xref: local gmane.flags:1"
            ),
            concat!(
                "gmane.flags\t2\tRe: Root\tBob <b@ex.org>\t",
                "Thu, 01 Jan 2026 00:02:00 +0000\t",
                "<child@flags.test>\t<root@flags.test>\t120\t6\t",
                "Xref: local gmane.flags:2"
            ),
            concat!(
                "gmane.flags\t3\tOrphan\tCarol <c@ex.org>\t",
                "Thu, 01 Jan 2026 00:03:00 +0000\t",
                "<orphan@flags.test>\t<missing@flags.test>\t80\t4\t",
                "Xref: local gmane.flags:3"
            ),
        ]
        .iter()
        .map(|l| {
            parse_overview_tsv_line(l)
                .ok_or_else(|| format!("bad tsv: {l}"))
        })
        .collect::<Result<Vec<_>, _>>()?;

        import_and_stitch_overviews(&writer, sid, rows)
            .map_err(|e| e.to_string())?;
        let gid = writer
            .ensure_group(sid, "gmane.flags", 0)
            .map_err(|e| e.to_string())?;

        // Fetch child body so state == 2 (Fetched).
        let reader = nnus_store::StoreReader::open(&db)
            .map_err(|e| e.to_string())?;
        let child_aid = reader
            .lookup_by_mid("<child@flags.test>")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing child aid".to_owned())?
            .aid;
        drop(reader);

        writer
            .ensure_zdict_row(0, "none", &[], "", 0)
            .map_err(|e| e.to_string())?;
        let pid = writer
            .allocate_next_pack_id()
            .map_err(|e| e.to_string())?;
        let pack_meta = PackMetaUpdate {
            pack_id: pid,
            pool: 1,
            generation: 1,
            path: "/tmp/cache-test.nnpk".to_owned(),
            dict_id: 0,
            level: 3,
            state: 0,
            frames: 1,
            bytes: 120,
            live_frames: 1,
            live_bytes: 120,
            sealed: None,
        };
        let loc = PackLoc::new(pid, 0).map_err(|e| e.to_string())?;
        writer
            .record_fetched_bodies(
                vec![FetchedBodyUpdate {
                    aid: Aid::new(child_aid),
                    loc,
                    body_h: [0u8; 16],
                    bytes: 120,
                    mime_class: None,
                    extra: None,
                }],
                Some(pack_meta),
            )
            .map_err(|e| e.to_string())?;

        // Set all extended marks on article #2 (child).
        for op in [
            MarkOp::Read,
            MarkOp::Tick,
            MarkOp::Dormant,
            MarkOp::Expirable,
            MarkOp::Kill,
            MarkOp::Replied,
            MarkOp::Seen,
            MarkOp::Forwarded,
            MarkOp::Saved,
            MarkOp::Downloadable,
        ] {
            writer
                .apply_marks(gid, vec![2], op)
                .map_err(|e| e.to_string())?;
        }
        writer.shutdown().map_err(|e| e.to_string())?;

        let reader = nnus_store::StoreReader::open(&db)
            .map_err(|e| e.to_string())?;
        let snap = ThreadSnapshot::build(
            &reader,
            gid,
            1,
            ViewMode::Threaded,
            SortOrder::Date,
            &HashSet::new(),
        )
        .map_err(|e| e.to_string())?;

        let root_entry = snap
            .entries()
            .iter()
            .find(|e| e.artnum == 1)
            .ok_or_else(|| "missing root entry".to_owned())?;
        // Unread & unseen (not in read or seen bitmaps), has child.
        assert_ne!(root_entry.mflags & MFLAG_UNREAD, 0);
        assert_ne!(root_entry.mflags & MFLAG_UNSEEN, 0);
        assert_eq!(root_entry.mflags & MFLAG_FETCHED, 0);
        assert_ne!(root_entry.tflags & TFLAG_TREE_HAS_CHILDREN, 0);
        assert_ne!(root_entry.tflags & TFLAG_TREE_LAST_CHILD, 0);
        assert_eq!(root_entry.tflags & TFLAG_TREE_COLLAPSED, 0);

        let child_entry = snap
            .entries()
            .iter()
            .find(|e| e.artnum == 2)
            .ok_or_else(|| "missing child entry".to_owned())?;
        assert_eq!(child_entry.mflags & MFLAG_UNREAD, 0);
        assert_eq!(child_entry.mflags & MFLAG_UNSEEN, 0);
        assert_ne!(child_entry.mflags & MFLAG_TICKED, 0);
        assert_ne!(child_entry.mflags & MFLAG_DORMANT, 0);
        assert_ne!(child_entry.mflags & MFLAG_EXPIRABLE, 0);
        assert_ne!(child_entry.mflags & MFLAG_REPLIED, 0);
        assert_ne!(child_entry.mflags & MFLAG_FORWARDED, 0);
        assert_ne!(child_entry.mflags & MFLAG_SAVED, 0);
        assert_ne!(child_entry.mflags & MFLAG_KILLED, 0);
        assert_ne!(child_entry.mflags & MFLAG_DOWNLOADABLE, 0);
        assert_ne!(child_entry.mflags & MFLAG_FETCHED, 0);
        assert_eq!(child_entry.mflags & MFLAG_PROCESSABLE, 0);
        assert_ne!(child_entry.tflags & TFLAG_TREE_LAST_CHILD, 0);

        let sparse_entry = snap
            .entries()
            .iter()
            .find(|e| (e.mflags & MFLAG_SPARSE) != 0)
            .ok_or_else(|| "missing sparse entry".to_owned())?;
        assert_ne!(sparse_entry.tflags & TFLAG_TREE_HAS_CHILDREN, 0);

        // Collapse root thread and check TFLAG_TREE_COLLAPSED bit.
        let mut collapsed = HashSet::new();
        collapsed.insert(root_entry.aid);
        let snap_c = ThreadSnapshot::build(
            &reader,
            gid,
            2,
            ViewMode::Threaded,
            SortOrder::Date,
            &collapsed,
        )
        .map_err(|e| e.to_string())?;
        let collapsed_root = snap_c
            .entries()
            .iter()
            .find(|e| e.artnum == 1)
            .ok_or_else(|| "missing collapsed root".to_owned())?;
        assert_ne!(collapsed_root.tflags & TFLAG_TREE_COLLAPSED, 0);

        // Verify wire JSON carries packed tflags and mflags cleanly.
        let slice = snap_c
            .slice_window(
                &reader,
                Some(Aid::new(i64::from(collapsed_root.aid))),
                WindowAnchorPos::First,
                None,
                0,
                10,
            )
            .map_err(|e| e.to_string())?;
        let wire = slice.to_wire_json();
        assert_eq!(wire.rows[0].2, collapsed_root.tflags);
        assert_eq!(wire.rows[0].3, collapsed_root.mflags);
        assert_eq!(wire.start_index, slice.start_index);
        assert_eq!(wire.start_index, wire.index);
        assert_eq!(wire.guides.len(), wire.rows.len());

        // Confirm ArticleMark count matches extended bit array.
        assert_eq!(ArticleMark::ALL.len(), 10);

        if let Some(parent) = db.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
        Ok(())
    }

    #[test]
    fn filtered_snapshot_supports_unread_and_signed_limits()
    -> Result<(), String> {
        let db = test_db_path("filtered-limits");
        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sid: ServerId = writer
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;

        let rows: Vec<_> = [
            concat!(
                "gmane.filt\t1\tRoot\tAlice <a@ex.org>\t",
                "Thu, 01 Jan 2026 00:01:00 +0000\t",
                "<r1@f.test>\t\t100\t5\tXref: local gmane.filt:1"
            ),
            concat!(
                "gmane.filt\t2\tRe: Root\tBob <b@ex.org>\t",
                "Thu, 01 Jan 2026 00:02:00 +0000\t",
                "<r2@f.test>\t<r1@f.test>\t100\t5\t",
                "Xref: local gmane.filt:2"
            ),
            concat!(
                "gmane.filt\t3\tRe: Root\tCarol <c@ex.org>\t",
                "Thu, 01 Jan 2026 00:03:00 +0000\t",
                "<r3@f.test>\t<r1@f.test> <r2@f.test>\t100\t5\t",
                "Xref: local gmane.filt:3"
            ),
            concat!(
                "gmane.filt\t4\tOther\tDave <d@ex.org>\t",
                "Thu, 01 Jan 2026 00:04:00 +0000\t",
                "<r4@f.test>\t\t100\t5\tXref: local gmane.filt:4"
            ),
        ]
        .iter()
        .map(|l| {
            parse_overview_tsv_line(l)
                .ok_or_else(|| format!("bad tsv: {l}"))
        })
        .collect::<Result<Vec<_>, _>>()?;

        import_and_stitch_overviews(&writer, sid, rows)
            .map_err(|e| e.to_string())?;
        let gid = writer
            .ensure_group(sid, "gmane.filt", 0)
            .map_err(|e| e.to_string())?;

        // Mark #2 read (middle of thread 1 -> 2 -> 3) and #4
        // read+ticked.
        writer
            .apply_marks(gid, vec![2, 4], MarkOp::Read)
            .map_err(|e| e.to_string())?;
        writer
            .apply_marks(gid, vec![4], MarkOp::Tick)
            .map_err(|e| e.to_string())?;
        writer.shutdown().map_err(|e| e.to_string())?;

        let reader = nnus_store::StoreReader::open(&db)
            .map_err(|e| e.to_string())?;

        // Unread/ticked-only omits read #2 and reparents #3 under #1.
        let unread_snap = ThreadSnapshot::build_filtered(
            &reader,
            gid,
            1,
            ViewMode::Threaded,
            SortOrder::Date,
            &HashSet::new(),
            SnapshotFilter {
                include_read: false,
                ..SnapshotFilter::default()
            },
        )
        .map_err(|e| e.to_string())?;
        let nums: Vec<u32> =
            unread_snap.entries().iter().map(|e| e.artnum).collect();
        assert_eq!(nums, vec![1, 3, 4]);
        let e1 = unread_snap
            .entries()
            .iter()
            .find(|e| e.artnum == 1)
            .ok_or_else(|| "missing #1".to_owned())?;
        let e3 = unread_snap
            .entries()
            .iter()
            .find(|e| e.artnum == 3)
            .ok_or_else(|| "missing #3".to_owned())?;
        assert_eq!(e3.parent, e1.aid);
        assert_eq!(e3.depth, 1);
        assert_eq!(unread_snap.unread_count(), 2);
        assert_eq!(unread_snap.unseen_count(), 3);
        assert_eq!(
            unread_snap.aid_for_artnum(3),
            Some(Aid::new(i64::from(e3.aid)))
        );
        let seen_bm = unread_snap.seen_artnums_bitmap();
        assert_eq!(seen_bm.len(), 3);
        assert!(seen_bm.contains(1) && seen_bm.contains(3));

        // Positive limit (+2): latest 2 articles of all (#3, #4).
        let latest = ThreadSnapshot::build_filtered(
            &reader,
            gid,
            2,
            ViewMode::Threaded,
            SortOrder::Artnum,
            &HashSet::new(),
            SnapshotFilter {
                include_read: true,
                limit_count: Some(2),
                ..SnapshotFilter::default()
            },
        )
        .map_err(|e| e.to_string())?;
        let latest_nums: Vec<u32> =
            latest.entries().iter().map(|e| e.artnum).collect();
        assert_eq!(latest_nums, vec![3, 4]);

        // Negative limit (-2): oldest 2 articles of all (#1, #2).
        let oldest = ThreadSnapshot::build_filtered(
            &reader,
            gid,
            3,
            ViewMode::Threaded,
            SortOrder::Artnum,
            &HashSet::new(),
            SnapshotFilter {
                include_read: true,
                limit_count: Some(-2),
                ..SnapshotFilter::default()
            },
        )
        .map_err(|e| e.to_string())?;
        let oldest_nums: Vec<u32> =
            oldest.entries().iter().map(|e| e.artnum).collect();
        assert_eq!(oldest_nums, vec![1, 2]);

        if let Some(parent) = db.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
        Ok(())
    }

    #[test]
    fn live_mflags_dormant_filtering_subthread_and_series()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-thread-live-mflags-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let writer = nnus_store::StoreWriter::open(&db)
            .map_err(|e| e.to_string())?;
        let sid = writer
            .ensure_server("nntp", "srv", "{}")
            .map_err(|e| e.to_string())?;
        let rows = [
            concat!(
                "comp.mark\t1\tPatch [1/2] core\tAlice <a@ex>\t",
                "Thu, 01 Jan 2026 00:00:00 +0000\t<p1@ex>\t\t",
                "100\t10\tXref: srv comp.mark:1"
            ),
            concat!(
                "comp.mark\t2\tRe: Patch [2/2] core\tBob <b@ex>\t",
                "Thu, 01 Jan 2026 00:01:00 +0000\t<p2@ex>\t<p1@ex>\t",
                "100\t12\tXref: srv comp.mark:2"
            ),
            concat!(
                "comp.mark\t3\tStandalone dormant\tCarol <c@ex>\t",
                "Thu, 01 Jan 2026 00:02:00 +0000\t<d1@ex>\t\t",
                "100\t8\tXref: srv comp.mark:3"
            ),
        ]
        .iter()
        .map(|l| {
            parse_overview_tsv_line(l)
                .ok_or_else(|| format!("bad tsv: {l}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
        import_and_stitch_overviews(&writer, sid, rows)
            .map_err(|e| e.to_string())?;
        let gid = writer
            .ensure_group(sid, "comp.mark", 0)
            .map_err(|e| e.to_string())?;
        // Mark #3 dormant (standalone, no unread followups).
        writer
            .apply_marks(gid, vec![3], MarkOp::Dormant)
            .map_err(|e| e.to_string())?;
        writer.shutdown().map_err(|e| e.to_string())?;

        let reader = nnus_store::StoreReader::open(&db)
            .map_err(|e| e.to_string())?;

        // Strict Gnus unread-only hides standalone dormant #3.
        let s_default = ThreadSnapshot::build_filtered(
            &reader,
            gid,
            1,
            ViewMode::Threaded,
            SortOrder::Artnum,
            &HashSet::new(),
            SnapshotFilter {
                include_read: false,
                ..SnapshotFilter::default()
            },
        )
        .map_err(|e| e.to_string())?;
        let nums_default: Vec<u32> =
            s_default.entries().iter().map(|e| e.artnum).collect();
        assert_eq!(nums_default, vec![1, 2]);

        // `include_all_dormant: true` (`Y d`) pulls dormant #3 in.
        let s_dorm = ThreadSnapshot::build_filtered(
            &reader,
            gid,
            2,
            ViewMode::Threaded,
            SortOrder::Artnum,
            &HashSet::new(),
            SnapshotFilter {
                include_read: false,
                include_all_dormant: true,
                ..SnapshotFilter::default()
            },
        )
        .map_err(|e| e.to_string())?;
        let nums_dorm: Vec<u32> =
            s_dorm.entries().iter().map(|e| e.artnum).collect();
        assert_eq!(nums_dorm, vec![1, 2, 3]);

        // Live atomic mflags update + subthread + regex + series.
        let a1 = s_dorm.entries()[0].aid;
        let a2 = s_dorm.entries()[1].aid;
        assert_eq!(s_dorm.subthread_aids(a1), vec![a1, a2]);
        assert_eq!(s_dorm.unread_count(), 3);
        s_dorm.apply_mflags_action(&[a1], MarkAction::Read);
        assert_eq!(s_dorm.unread_count(), 2);
        assert_eq!(s_dorm.mflags_at(0) & MFLAG_UNREAD, 0);

        let rx_hits = s_dorm
            .match_field_regex(
                &reader,
                SnapshotMatchField::Subject,
                "patch.*core",
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(rx_hits, vec![a1, a2]);

        let ser = s_dorm
            .series_aids(&reader, &[a1])
            .map_err(|e| e.to_string())?;
        assert_eq!(ser, vec![a1, a2]);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
