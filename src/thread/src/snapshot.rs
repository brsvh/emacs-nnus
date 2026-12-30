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
//!
//! Submodules divide responsibilities across focused units:
//!
//! - [`ring`]: 2-version [`ViewSnapRing`] and live atomic mark
//!   overlays.
//! - [`slab`]: read-only [`HeaderSlab`] arena for in-memory
//!   filtering and sorting on large groups.
//! - [`build`]: SQLite snapshot loading, search snapshots, filtering,
//!   and `derive_subset` reparenting.
//! - [`assemble`]: threaded DFS assembly, flat ordering, and
//!   mark-flag bitmask derivation.
//! - [`query`]: row accessors, regex/series selection, anchored
//!   window hydration, and ASCII discussion tree rendering.

mod assemble;
mod build;
mod query;
mod ring;
mod slab;
#[cfg(test)]
mod tests;

pub use query::render_ascii_tree;
pub use ring::{SnapshotPair, ViewSnapRing};
pub use slab::HeaderSlab;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU16, Ordering};

use nnus_core::{Aid, GroupId};
use nnus_store::ArticleOrigin;
use roaring::RoaringBitmap;
use serde::Serialize;

/// Canonical Summary window column names (`view.window`).
pub const SUMMARY_COLS: [&str; 12] = [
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
    "bytes",
    "xflags",
];

/// Derived `xflags` high-byte bit 8: article has pending/in-flight
/// `sync_oplog` write-back.
pub const XFLAG_SYNC_PENDING: u16 = 1 << 8;
/// Derived `xflags` high-byte bit 9: article has failed or conflicted
/// `sync_oplog` write-back.
pub const XFLAG_SYNC_FAILED: u16 = 1 << 9;
/// Derived `xflags` high-byte bit 10: child normalized subject
/// differs from its visible parent's normalized subject.
pub const XFLAG_SUBJECT_CHANGED: u16 = 1 << 10;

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

pub(super) const TREE_BIT_LAST_CHILD: u16 = 1 << 0;
pub(super) const TREE_BIT_HAS_CHILDREN: u16 = 1 << 1;
pub(super) const TREE_BIT_COLLAPSED: u16 = 1 << 2;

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

/// Optional decoded recipient, mailing-list, newsgroup, and feed URL
/// metadata projected from `article.extra` for one Summary row.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RowRecipients {
    /// Decoded `To` header value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Decoded `Cc` header value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cc: Option<String>,
    /// Decoded `List-Id` mailing list header value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub list_id: Option<String>,
    /// Decoded `Newsgroups` header value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub newsgroups: Option<String>,
    /// Synthesized feed item permalink (`X-Nnus-Feed-Link`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl RowRecipients {
    /// Return whether all optional metadata fields are absent.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.to.is_none()
            && self.cc.is_none()
            && self.list_id.is_none()
            && self.newsgroups.is_none()
            && self.url.is_none()
    }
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
    /// Raw byte size (`0` when unknown).
    pub bytes: u64,
    /// True when `article.bytes` was `NULL` (eligible for Maildir
    /// size fallback).
    pub bytes_missing: bool,
    /// 16-bit extended flags (low byte from `article.xflags`, high
    /// byte derived in window hydration).
    pub xflags: u16,
    /// Raw `article.extra` JSON string when present.
    pub extra: Option<String>,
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
pub type WireSummaryRow<'a> = (
    u32,
    u16,
    u16,
    u16,
    i64,
    i64,
    &'a str,
    &'a str,
    i64,
    u32,
    u64,
    u16,
);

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
    pub cols: [&'static str; 12],
    /// Positional row tuples matching `cols`.
    pub rows: Vec<WireSummaryRow<'a>>,
    /// Tree-drawing guide prefixes aligned 1-to-1 with `rows`.
    pub guides: Vec<&'a str>,
    /// Optional per-row origin `[gid, group_name, artnum]` for search
    /// views (`A W` warp).  Omitted on ordinary group views.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origins: Option<Vec<Option<(i64, String, u32)>>>,
    /// Sparse per-row `[unread, total, has_ticked]` counts populated
    /// on thread roots and collapsed rows in threaded views.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_meta: Option<Vec<Option<[u32; 3]>>>,
    /// Sparse per-row sorted IMAP keyword / Gmail label lists.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub labels: Option<Vec<Option<Vec<String>>>>,
    /// Sparse per-row recipient, list, newsgroup, and feed URL hints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipients: Option<Vec<Option<RowRecipients>>>,
    /// Sparse per-row `[rev_count, rev_unseen]` revision summaries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revisions: Option<Vec<Option<[u32; 2]>>>,
    /// Sparse per-row `feed_item.updated` Unix timestamps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated: Option<Vec<Option<i64>>>,
    /// Sparse per-row normalized `1..=100` BM25 search scores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rsv: Option<Vec<Option<u8>>>,
    /// True when the search view used SQLite `LIKE` fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub like_fallback: Option<bool>,
    /// View-level pending/in-flight `sync_oplog` count (writable
    /// `imap`/`maildir` views only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writeback_pending: Option<usize>,
    /// View-level failed/conflicted `sync_oplog` count (writable
    /// `imap`/`maildir` views only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writeback_failed: Option<usize>,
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
                r.bytes,
                r.xflags,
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
            thread_meta: None,
            labels: None,
            recipients: None,
            revisions: None,
            updated: None,
            rsv: None,
            like_fallback: None,
            writeback_pending: None,
            writeback_failed: None,
        }
    }
}

pub(super) struct RawRow {
    pub(super) aid: u32,
    pub(super) num: u32,
    pub(super) parent: u32,
    pub(super) root: u32,
    pub(super) date: i64,
    pub(super) tflags: u16,
    pub(super) mflags: u16,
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
