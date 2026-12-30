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

//! Incremental JWZ thread stitching, deterministic rethreading, and
//! versioned anchored DFS snapshots (L2).
//!
//! `nnus-thread` depends only on `nnus-core` and `nnus-store` (zero
//! direct `rusqlite` dependency).  It maintains three SQLite tree
//! invariants (`I1`: `parent(x) = y => root(x) = root(y)`; `I2`:
//! `parent(x) IS NULL => root(x) = x`; `I3`: every `root` is itself
//! a root, excluding disconnected cycles) via
//! [`stitch_overview_batch`] and [`rethread`], and builds compact
//! in-memory Summary views
//! ([`ThreadSnapshot`], [`ViewSnapRing`], [`LimitStack`],
//! [`ProcessMarkState`]) supporting O(1) anchored window slicing,
//! limit push/pop, arbitrary-depth subthread folding, and 14 sort
//! criteria.
//!
//! # Examples
//!
//! ```
//! use nnus_thread::simplify_subject_re;
//!
//! assert_eq!(
//!     simplify_subject_re("Re: Re: [PATCH] fix"),
//!     "[PATCH] fix"
//! );
//! ```

mod error;
mod flags;
mod rethread;
mod snapshot;
mod sort;
mod stitch;
mod view;

pub use error::ThreadError;
pub use flags::{
    SUBJECT_FALLBACK_WINDOW_SECS, THREAD_FLAG_CYCLE_BROKEN,
    THREAD_FLAG_PROVISIONAL_PARENT, THREAD_FLAG_REFS_INCONSISTENT,
    THREAD_FLAG_REFS_MALFORMED, THREAD_FLAG_SUBJECT_FALLBACK,
    decode_refs_hashes, group_allows_subject_fallback,
};
pub use rethread::{
    LogicalTuple, RethreadReport, logical_topology_tuples, rethread,
    rethread_thread,
};
pub use snapshot::{
    HeaderSlab, HydratedRow, MFLAG_DORMANT, MFLAG_DOWNLOADABLE,
    MFLAG_EXPIRABLE, MFLAG_FETCHED, MFLAG_FORWARDED, MFLAG_KILLED,
    MFLAG_PERSISTENT, MFLAG_PROCESSABLE, MFLAG_REPLIED, MFLAG_SAVED,
    MFLAG_SPARSE, MFLAG_TICKED, MFLAG_UNREAD, MFLAG_UNSEEN,
    RowRecipients, SUMMARY_COLS, SearchSnapshotSpec, SnapshotEntry,
    SnapshotFilter, SnapshotMatchField, SnapshotPair, SnapshotSpec,
    SortOrder, TFLAG_TREE_COLLAPSED, TFLAG_TREE_HAS_CHILDREN,
    TFLAG_TREE_LAST_CHILD, ThreadSnapshot, ViewMode, ViewSnapRing,
    WindowAnchorPos, WindowSlice, WindowSliceJson, WindowSliceSpec,
    WireSummaryRow, XFLAG_SUBJECT_CHANGED, XFLAG_SYNC_FAILED,
    XFLAG_SYNC_PENDING, render_ascii_tree,
};
pub use sort::{
    ResortOutcome, SortKey, SortSpec, extract_author_sort_key,
    simplify_subject_re,
};
pub use stitch::{
    InvariantReport, ReferredStitchItem, StitchReport,
    import_and_stitch_overviews, is_in_subtree, link_parent,
    stitch_overview_batch, stitch_referred_articles, unlink_parent,
    verify_thread_invariants,
};
pub use view::{
    HeaderLimitField, LimitEvalOutcome, LimitPred, LimitRowMeta,
    LimitStack, NavDir, NavPred, ProcessMarkState, SnapshotNavPred,
    TargetIntent, ThreadNavStep, eval_age_limit,
    eval_display_predicate, eval_exclude_childless_dormant,
    eval_header_regex_limit, eval_include_dormant,
    eval_include_thread, eval_marks_limit, eval_singletons_limit,
    eval_unread_limit, normalize_series_key, primary_mark_char,
    resolve_targets, simplify_subject, thread_step_down,
    thread_step_sibling, thread_step_up, thread_top_index, view_next,
    view_step, view_step_snapshot,
};
