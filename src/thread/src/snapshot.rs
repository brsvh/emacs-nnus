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
    StoreError, StoreReader,
};
use regex::RegexBuilder;
use roaring::RoaringBitmap;
use serde::Serialize;

use crate::ThreadError;

/// Canonical Summary window column names (`view.window`).
pub const SUMMARY_COLS: [&str; 10] = [
    "aid",
    "depth",
    "tflags",
    "mflags",
    "date",
    "lines",
    "from",
    "subject",
    "score",
    "mime_class",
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

// Keep `SnapshotEntry` strictly 32 bytes so 347k-row snapshots stay
// well inside the 18 MiB heap budget.
const _: () = assert!(size_of::<SnapshotEntry>() == 32);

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
    /// Stored 8-bit `article.mime_class` bitmask (`0` when unknown).
    pub mime_class: u32,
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
    (u32, u16, u16, u16, i64, i64, &'a str, &'a str, i64, u32);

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
    pub cols: [&'static str; 10],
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
                r.mime_class,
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
        for row in reader.load_article_snapshot_rows(&missing)? {
            self.push_raw(
                row.aid,
                &row.author,
                &row.subject,
                row.lines,
                row.bytes,
                row.extra.as_deref(),
            );
            added = true;
        }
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

/// Parameters for building a group [`ThreadSnapshot`] with optional
/// filtering and session-referred extra articles.
#[derive(Debug, Clone, Copy)]
pub struct SnapshotSpec<'a> {
    /// Target group ID.
    pub group_id: GroupId,
    /// Snapshot version number.
    pub snap: u64,
    /// Threaded vs. flat presentation mode.
    pub mode: ViewMode,
    /// Root/article ordering.
    pub sort: SortOrder,
    /// Collapsed thread root AIDs.
    pub collapsed_roots: &'a HashSet<u32>,
    /// Read/dormant/count filter.
    pub filter: SnapshotFilter,
    /// Session-referred AIDs injected even if read or cross-group.
    pub extra_aids: &'a HashSet<u32>,
}

/// Parameters for building a virtual search [`ThreadSnapshot`] and
/// [`HeaderSlab`].
#[derive(Debug, Clone, Copy)]
pub struct SearchSnapshotSpec<'a> {
    /// Virtual search group ID (or `GroupId::new(0)` for ephemeral).
    pub group_id: GroupId,
    /// Snapshot version number.
    pub snap: u64,
    /// Threaded vs. flat presentation mode.
    pub mode: ViewMode,
    /// Root/article ordering.
    pub sort: SortOrder,
    /// Collapsed thread root AIDs.
    pub collapsed_roots: &'a HashSet<u32>,
    /// Matched candidate article IDs.
    pub aids: &'a [u32],
    /// Origin group memberships per matched article.
    pub origins_by_aid: &'a HashMap<u32, Vec<ArticleOrigin>>,
    /// When `true`, compute marks strictly from origin groups rather
    /// than global marks.
    pub scoped_groups: bool,
}

/// Parameters for slicing a hydrated Summary window around an anchor.
#[derive(Debug, Clone, Copy)]
pub struct WindowSliceSpec<'a> {
    /// Snapshot version stamped into the returned [`WindowSlice`].
    pub snap_ver: u64,
    /// Explicit anchor `aid`, if any.
    pub anchor: Option<Aid>,
    /// Fallback anchor position when `anchor` is absent or gone.
    pub at: WindowAnchorPos,
    /// Previous anchor index for clamp fallback.
    pub prev_index: Option<usize>,
    /// Number of rows to hydrate before the anchor.
    pub before: usize,
    /// Number of rows to hydrate after the anchor.
    pub after: usize,
    /// Optional session process-mark bitmap (`#`).
    pub process: Option<&'a RoaringBitmap>,
}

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
            let (lines, disp_author, disp_subject, mime_class) =
                match row_opt {
                    Some(row) if row.state == 0 => (
                        row.lines,
                        "<sparse>".to_owned(),
                        format!("[missing <{}>]", row.mid),
                        0,
                    ),
                    Some(row) => (
                        row.lines,
                        row.author,
                        row.subject,
                        row.mime_class,
                    ),
                    None => (
                        0,
                        "<sparse>".to_owned(),
                        "[missing <>]".to_owned(),
                        0,
                    ),
                };

            let guide = self.compute_guide_prefix(start + offset);
            hydrated.push(HydratedRow {
                entry,
                lines,
                author: disp_author,
                subject: disp_subject,
                score: 0,
                mime_class,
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

fn reparent_through_missing(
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

struct AssemblySpec<'a> {
    group_id: GroupId,
    epoch: i64,
    snap: u64,
    mode: ViewMode,
    sort: SortOrder,
    collapsed_roots: &'a HashSet<u32>,
}

fn assemble_threaded_snapshot(
    ctx: &AssemblySpec<'_>,
    raw: Vec<RawRow>,
    aid_to_raw: &HashMap<u32, usize>,
) -> (ThreadSnapshot, ()) {
    let group_id = ctx.group_id;
    let epoch = ctx.epoch;
    let snap = ctx.snap;
    let mode = ctx.mode;
    let sort = ctx.sort;
    let collapsed_roots = ctx.collapsed_roots;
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

    #[test]
    fn window_slice_hydrates_mime_class() -> Result<(), String> {
        assert_eq!(size_of::<SnapshotEntry>(), 32);
        assert_eq!(SUMMARY_COLS.len(), 10);
        assert_eq!(SUMMARY_COLS[9], "mime_class");

        let db = test_db_path("mime-class-wire");
        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sid: ServerId = writer
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let row = parse_overview_tsv_line(concat!(
            "gmane.mime\t1\t[PATCH] Attach\tAlice <a@ex.org>\t",
            "Thu, 01 Jan 2026 00:01:00 +0000\t",
            "<mc1@f.test>\t\t100\t5\tXref: local gmane.mime:1"
        ))
        .ok_or_else(|| "parse overview".to_owned())?;
        import_and_stitch_overviews(&writer, sid, vec![row])
            .map_err(|e| e.to_string())?;
        let gid = writer
            .ensure_group(sid, "gmane.mime", 0)
            .map_err(|e| e.to_string())?;

        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let snap = ThreadSnapshot::build(
            &reader,
            gid,
            1,
            ViewMode::Threaded,
            SortOrder::Artnum,
            &HashSet::new(),
        )
        .map_err(|e| e.to_string())?;
        let aid = snap.entries()[0].aid;

        // Unclassified article hydrates as 0.
        let s0 = snap
            .slice_window(
                &reader,
                Some(Aid::new(i64::from(aid))),
                WindowAnchorPos::First,
                None,
                0,
                5,
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(s0.to_wire_json().rows[0].9, 0);

        // Classified article hydrates 8-bit mime_class
        // (ATTACHMENT | PATCH).
        let pack_id =
            nnus_core::PackId::new(1).map_err(|e| e.to_string())?;
        let loc = nnus_core::PackLoc::new(pack_id, 64)
            .map_err(|e| e.to_string())?;
        writer
            .record_fetched_bodies(
                vec![nnus_store::FetchedBodyUpdate {
                    aid: Aid::new(i64::from(aid)),
                    loc,
                    body_h: [7u8; 16],
                    bytes: 128,
                    mime_class: Some(0x24),
                    extra: None,
                }],
                None,
            )
            .map_err(|e| e.to_string())?;
        writer.shutdown().map_err(|e| e.to_string())?;

        let s1 = snap
            .slice_window(
                &reader,
                Some(Aid::new(i64::from(aid))),
                WindowAnchorPos::First,
                None,
                0,
                5,
            )
            .map_err(|e| e.to_string())?;
        let wire = s1.to_wire_json();
        assert_eq!(wire.cols[9], "mime_class");
        assert_eq!(wire.rows[0].9, 0x24);

        if let Some(parent) = db.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
        Ok(())
    }
}
