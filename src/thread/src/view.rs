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

//! Pure Summary view algorithms: relative navigation (`view_next`),
//! session-local Gnus `Process/Prefix` target resolution, and
//! push/pop limit predicate stacks (`/` and `/ w`).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use nnus_core::Aid;
use nnus_store::StoreReader;
use regex::RegexBuilder;
use roaring::RoaringBitmap;
use rusqlite::OptionalExtension;
use serde_json::Value;

use crate::{
    HeaderSlab, MFLAG_DORMANT, MFLAG_EXPIRABLE, MFLAG_FORWARDED,
    MFLAG_KILLED, MFLAG_PERSISTENT, MFLAG_REPLIED, MFLAG_SAVED,
    MFLAG_SPARSE, MFLAG_TICKED, MFLAG_UNREAD, MFLAG_UNSEEN,
    SnapshotEntry, ThreadError, ThreadSnapshot, ViewMode,
};

/// Traversal direction for [`view_next`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavDir {
    /// Scan toward higher indices in DFS order (`n`, `N`, `M-n`).
    Forward,
    /// Scan toward lower indices in DFS order (`p`, `P`, `M-p`).
    Backward,
}

/// Matching predicate for [`view_next`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavPred {
    /// Match any visible row (`N` / `P`).
    Any,
    /// Match an unread group article (`n` / `p`).
    Unread,
    /// Match an article with the given normalized subject hash
    /// (`M-n` / `M-p`).
    SameSubject(i64),
    /// Match an unread article with the given subject hash.
    UnreadSubject(i64),
    /// Match a thread root row (`depth == 0`, `T n` / `T p`).
    ThreadRoot,
    /// Match an unread article belonging to a different thread than
    /// the current anchor's `root`.
    UnreadOtherThread,
}

/// Find the next visible snapshot index from `from_idx` matching
/// `pred` in direction `dir`.
///
/// `read_bm` is the group's active-epoch `ArticleMark::Read` bitmap
/// keyed by `entry.artnum`.  `subj_hashes`, when supplied, must align
/// 1-to-1 with `entries`.
#[must_use]
pub fn view_next(
    entries: &[SnapshotEntry],
    from_idx: Option<usize>,
    dir: NavDir,
    pred: NavPred,
    read_bm: &RoaringBitmap,
    subj_hashes: Option<&[Option<i64>]>,
) -> Option<usize> {
    let len = entries.len();
    if len == 0 {
        return None;
    }
    let from_root =
        from_idx.and_then(|idx| entries.get(idx)).map(|e| e.root);

    let matches = |idx: usize| -> bool {
        let e = entries[idx];
        let is_unread = e.artnum > 0 && !read_bm.contains(e.artnum);
        match pred {
            NavPred::Any => true,
            NavPred::Unread => is_unread,
            NavPred::SameSubject(h) => subj_hashes
                .and_then(|s| s.get(idx))
                .is_some_and(|sh| *sh == Some(h)),
            NavPred::UnreadSubject(h) => {
                is_unread
                    && subj_hashes
                        .and_then(|s| s.get(idx))
                        .is_some_and(|sh| *sh == Some(h))
            }
            NavPred::ThreadRoot => e.depth == 0,
            NavPred::UnreadOtherThread => {
                is_unread && from_root != Some(e.root)
            }
        }
    };

    match dir {
        NavDir::Forward => {
            let start = match from_idx {
                Some(i) => i.saturating_add(1),
                None => 0,
            };
            (start..len).find(|&idx| matches(idx))
        }
        NavDir::Backward => {
            let end = match from_idx {
                Some(i) => i.min(len),
                None => len,
            };
            (0..end).rev().find(|&idx| matches(idx))
        }
    }
}

/// Matching predicate for [`view_step`] operating directly on
/// [`SnapshotEntry::mflags`] in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotNavPred {
    /// Match any visible row (`N` / `P`).
    Any,
    /// Match an unread group article (`n` / `p` / `M-n` / `M-p`).
    Unread,
    /// Match an unseen group article (`G u` / `G U` / `[` / `]`).
    Unseen,
    /// Match an article with the given normalized subject hash.
    SameSubject(i64),
    /// Match the best unread article (highest score, falling back to
    /// first unread when scores are tied).
    Best,
    /// Match the first unread article from index 0.
    FirstUnread,
}

/// Step `count` matches (1-indexed; `0` returns `None`) from
/// `from_idx` in `dir` matching `pred` directly against
/// [`SnapshotEntry::mflags`].
///
/// For [`SnapshotNavPred::FirstUnread`] and
/// [`SnapshotNavPred::Best`], scans from the start of `entries`
/// regardless of `from_idx`.
#[must_use]
pub fn view_step(
    entries: &[SnapshotEntry],
    from_idx: Option<usize>,
    dir: NavDir,
    pred: SnapshotNavPred,
    count: usize,
    subj_hashes: Option<&[Option<i64>]>,
) -> Option<usize> {
    let len = entries.len();
    if len == 0 || count == 0 {
        return None;
    }

    match pred {
        SnapshotNavPred::FirstUnread | SnapshotNavPred::Best => {
            return entries.iter().position(|e| {
                e.artnum > 0 && (e.mflags & MFLAG_UNREAD) != 0
            });
        }
        _ => {}
    }

    let matches = |idx: usize| -> bool {
        let e = entries[idx];
        match pred {
            SnapshotNavPred::Any => true,
            SnapshotNavPred::Unread => {
                e.artnum > 0 && (e.mflags & MFLAG_UNREAD) != 0
            }
            SnapshotNavPred::Unseen => {
                e.artnum > 0 && (e.mflags & MFLAG_UNSEEN) != 0
            }
            SnapshotNavPred::SameSubject(h) => subj_hashes
                .and_then(|s| s.get(idx))
                .is_some_and(|sh| *sh == Some(h)),
            SnapshotNavPred::Best | SnapshotNavPred::FirstUnread => {
                false
            }
        }
    };

    let mut remaining = count;
    let mut last_hit = None;
    match dir {
        NavDir::Forward => {
            let start = match from_idx {
                Some(i) => i.saturating_add(1),
                None => 0,
            };
            for idx in start..len {
                if matches(idx) {
                    last_hit = Some(idx);
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
        }
        NavDir::Backward => {
            let end = match from_idx {
                Some(i) => i.min(len),
                None => len,
            };
            for idx in (0..end).rev() {
                if matches(idx) {
                    last_hit = Some(idx);
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
        }
    }
    last_hit
}

/// Step `count` matches from `from_idx` in `dir` reading live
/// `mflags` directly from [`ThreadSnapshot`].
#[must_use]
pub fn view_step_snapshot(
    snap: &ThreadSnapshot,
    from_idx: Option<usize>,
    dir: NavDir,
    pred: SnapshotNavPred,
    count: usize,
    subj_hashes: Option<&[Option<i64>]>,
) -> Option<usize> {
    let entries = snap.entries();
    let len = entries.len();
    if len == 0 || count == 0 {
        return None;
    }
    match pred {
        SnapshotNavPred::FirstUnread | SnapshotNavPred::Best => {
            return (0..len).find(|&i| {
                entries[i].artnum > 0
                    && (snap.mflags_at(i) & MFLAG_UNREAD) != 0
            });
        }
        _ => {}
    }

    let matches = |idx: usize| -> bool {
        let e = entries[idx];
        let mf = snap.mflags_at(idx);
        match pred {
            SnapshotNavPred::Any => true,
            SnapshotNavPred::Unread => {
                e.artnum > 0 && (mf & MFLAG_UNREAD) != 0
            }
            SnapshotNavPred::Unseen => {
                e.artnum > 0 && (mf & MFLAG_UNSEEN) != 0
            }
            SnapshotNavPred::SameSubject(h) => subj_hashes
                .and_then(|s| s.get(idx))
                .is_some_and(|sh| *sh == Some(h)),
            SnapshotNavPred::Best | SnapshotNavPred::FirstUnread => {
                false
            }
        }
    };

    let mut remaining = count;
    let mut last_hit = None;
    match dir {
        NavDir::Forward => {
            let start = match from_idx {
                Some(i) => i.saturating_add(1),
                None => 0,
            };
            for idx in start..len {
                if matches(idx) {
                    last_hit = Some(idx);
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
        }
        NavDir::Backward => {
            let end = match from_idx {
                Some(i) => i.min(len),
                None => len,
            };
            for idx in (0..end).rev() {
                if matches(idx) {
                    last_hit = Some(idx);
                    remaining -= 1;
                    if remaining == 0 {
                        break;
                    }
                }
            }
        }
    }
    last_hit
}

/// Session-local process-mark bitmap and undo/yank stack (`#`,
/// `M-#`, `M P w`, `M P y`).  Strictly in-memory; never persisted to
/// SQLite.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessMarkState {
    marked: RoaringBitmap,
    stack: Vec<RoaringBitmap>,
}

impl ProcessMarkState {
    /// Create an empty session process-mark state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add `aid` to the process-marked set (`#`).
    pub fn mark(&mut self, aid: u32) {
        self.marked.insert(aid);
    }

    /// Remove `aid` from the process-marked set (`M-#`).
    pub fn unmark(&mut self, aid: u32) {
        self.marked.remove(aid);
    }

    /// Toggle `aid` in the process-marked set.
    pub fn toggle(&mut self, aid: u32) {
        if !self.marked.remove(aid) {
            self.marked.insert(aid);
        }
    }

    /// Add all `aids` to the process-marked set.
    pub fn set_many(&mut self, aids: &[u32]) {
        for &aid in aids {
            self.marked.insert(aid);
        }
    }

    /// Remove all `aids` from the process-marked set.
    pub fn clear_many(&mut self, aids: &[u32]) {
        for &aid in aids {
            self.marked.remove(aid);
        }
    }

    /// Toggle each `aid` in `aids` in the process-marked set.
    pub fn toggle_many(&mut self, aids: &[u32]) {
        for &aid in aids {
            self.toggle(aid);
        }
    }

    /// Replace the process-marked set with `aids`.
    pub fn replace(&mut self, aids: &[u32]) {
        self.marked.clear();
        for &aid in aids {
            self.marked.insert(aid);
        }
    }

    /// Return all process-marked `aid`s present in `entries` in
    /// snapshot display order.
    #[must_use]
    pub fn ordered_in_entries(
        &self,
        entries: &[SnapshotEntry],
    ) -> Vec<u32> {
        if self.marked.is_empty() {
            return Vec::new();
        }
        entries
            .iter()
            .filter(|e| self.marked.contains(e.aid))
            .map(|e| e.aid)
            .collect()
    }

    /// Push the current process-marked set onto the stack and clear
    /// it (`M P k`, `gnus-summary-kill-process-mark`).
    pub fn kill_stack(&mut self) {
        let prev = std::mem::take(&mut self.marked);
        self.stack.push(prev);
    }

    /// Clear all current process marks (`M P U`).
    pub fn clear(&mut self) {
        self.marked.clear();
    }

    /// Invert process marks across `visible_aids` (`M P i`).
    pub fn invert(&mut self, visible_aids: &[u32]) {
        let mut next = RoaringBitmap::new();
        for &aid in visible_aids {
            if !self.marked.contains(aid) {
                next.insert(aid);
            }
        }
        self.marked = next;
    }

    /// Push a snapshot of the current process set onto the stack
    /// (`M P w`).
    pub fn push_stack(&mut self) {
        self.stack.push(self.marked.clone());
    }

    /// Pop the top saved process set from the stack into `marked`
    /// (`M P y`), returning `true` if the stack was non-empty.
    pub fn pop_stack(&mut self) -> bool {
        if let Some(prev) = self.stack.pop() {
            self.marked = prev;
            true
        } else {
            false
        }
    }

    /// Consume current process marks after a batch command: pushes
    /// the non-empty set onto the undo stack and clears `marked`.
    pub fn consume(&mut self) {
        if !self.marked.is_empty() {
            let prev = std::mem::take(&mut self.marked);
            self.stack.push(prev);
        }
    }

    /// Return whether `aid` is currently process-marked.
    #[must_use]
    pub fn is_marked(&self, aid: u32) -> bool {
        self.marked.contains(aid)
    }

    /// Return the number of currently process-marked articles.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.marked.len()
    }

    /// Return whether no articles are currently process-marked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.marked.is_empty()
    }

    /// Borrow the underlying process-marked `aid` bitmap.
    #[must_use]
    pub const fn bitmap(&self) -> &RoaringBitmap {
        &self.marked
    }

    /// Return the current undo/yank stack depth.
    #[must_use]
    pub fn stack_depth(&self) -> usize {
        self.stack.len()
    }
}

/// Normalize a subject into a multi-part series key matching Gnus
/// `gnus-uu-reginize-string` heuristics (`M P s`, `M P S`, `M P a`).
///
/// Strips `Re:` / `Fwd:` prefixes, replaces multi-part counters such
/// as `(1/5)`, `[02/10]`, `part 3 of 5`, and runs of digits with a
/// canonical placeholder, and collapses ASCII whitespace lowercase.
#[must_use]
pub fn normalize_series_key(subject: &str) -> String {
    let mut s = subject.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("re:") {
            s = s[s.len() - rest.len()..].trim_start();
        } else if let Some(rest) = lower.strip_prefix("fwd:") {
            s = s[s.len() - rest.len()..].trim_start();
        } else if let Some(rest) = lower.strip_prefix("fw:") {
            s = s[s.len() - rest.len()..].trim_start();
        } else {
            break;
        }
    }

    let mut out = String::with_capacity(s.len());
    let mut in_digits = false;
    let mut last_space = true;
    for ch in s.chars() {
        if ch.is_ascii_digit() {
            if !in_digits {
                out.push('#');
                in_digits = true;
                last_space = false;
            }
        } else {
            in_digits = false;
            if ch.is_whitespace() {
                if !last_space {
                    out.push(' ');
                    last_space = true;
                }
            } else {
                for lc in ch.to_lowercase() {
                    out.push(lc);
                }
                last_space = false;
            }
        }
    }
    out.trim().to_owned()
}

/// Caller intent following the Gnus `Process/Prefix` convention
/// (`gnus-summary-work-articles`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetIntent {
    /// Explicit numeric prefix `N` (`> 0` forward from cursor
    /// inclusive, `< 0` backward from cursor inclusive, `0` empty).
    Count(isize),
    /// Active region between two snapshot indices (inclusive).
    Region {
        /// Region start index.
        start_idx: usize,
        /// Region end index.
        end_idx: usize,
    },
    /// No explicit prefix/region: use process-marked articles if
    /// non-empty, otherwise fall back to the single article at
    /// `cursor_idx`.
    Default,
}

/// Resolve target `aid`s in snapshot order according to the Gnus
/// `Process/Prefix` convention.
#[must_use]
pub fn resolve_targets(
    entries: &[SnapshotEntry],
    cursor_idx: Option<usize>,
    intent: TargetIntent,
    process: &ProcessMarkState,
) -> Vec<u32> {
    let len = entries.len();
    if len == 0 {
        return Vec::new();
    }

    match intent {
        TargetIntent::Count(n) => {
            if n == 0 {
                return Vec::new();
            }
            let Some(cur) = cursor_idx.filter(|&i| i < len) else {
                return Vec::new();
            };
            if n > 0 {
                let take = usize::try_from(n).unwrap_or(0);
                let end = cur.saturating_add(take).min(len);
                entries[cur..end].iter().map(|e| e.aid).collect()
            } else {
                let take = n.unsigned_abs();
                let start =
                    cur.saturating_add(1).saturating_sub(take);
                entries[start..=cur]
                    .iter()
                    .rev()
                    .map(|e| e.aid)
                    .collect()
            }
        }
        TargetIntent::Region { start_idx, end_idx } => {
            let lo = start_idx.min(end_idx);
            let hi = start_idx.max(end_idx);
            if lo >= len {
                return Vec::new();
            }
            let end = hi.min(len - 1);
            entries[lo..=end].iter().map(|e| e.aid).collect()
        }
        TargetIntent::Default => {
            if !process.is_empty() {
                entries
                    .iter()
                    .filter(|e| process.is_marked(e.aid))
                    .map(|e| e.aid)
                    .collect()
            } else if let Some(cur) = cursor_idx.filter(|&i| i < len)
            {
                vec![entries[cur].aid]
            } else {
                Vec::new()
            }
        }
    }
}

/// Per-row attributes evaluated by [`LimitPred`].
#[derive(Debug, Clone, Copy)]
pub struct LimitRowMeta<'a> {
    /// Snapshot entry for this row.
    pub entry: SnapshotEntry,
    /// Decoded `Subject` string.
    pub subject: &'a str,
    /// Decoded `From` / author display string.
    pub author: &'a str,
    /// Whether this article is read.
    pub read: bool,
    /// Whether this article is ticked (`!`).
    pub ticked: bool,
    /// Whether this article is dormant (`?`).
    pub dormant: bool,
    /// Whether this article is persistent (`*`).
    pub persistent: bool,
    /// Optional article score.
    pub score: i32,
}

/// Composable Summary limit predicate (`/` family).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitPred {
    /// Unread articles (`/ u`).
    Unread,
    /// Ticked articles (`/ !`).
    Ticked,
    /// Dormant articles (`/ ?`).
    Dormant,
    /// Persistent articles (`/ *`).
    Persistent,
    /// Case-insensitive substring match on `subject` (`/ s`, `/ /`).
    SubjectContains(String),
    /// Case-insensitive substring match on `author` (`/ a`).
    AuthorContains(String),
    /// Articles whose timestamp is at most `max_age_secs` older than
    /// `now` (`/ t`).
    AgeMaxSecs {
        /// Reference Unix timestamp in seconds.
        now: i64,
        /// Maximum age window in seconds.
        max_age_secs: i64,
    },
    /// Articles with `score >= min_score` (`/ v`).
    MinScore(i32),
    /// Explicit set of matching `aid`s (`/ m`, `/ p`, `/ b`).
    AidSet(RoaringBitmap),
    /// Logical negation (`C-u` exclusion prefix).
    Not(Box<LimitPred>),
}

impl LimitPred {
    /// Evaluate whether `row` satisfies this predicate.
    #[must_use]
    pub fn matches(&self, row: &LimitRowMeta<'_>) -> bool {
        match self {
            Self::Unread => !row.read,
            Self::Ticked => row.ticked,
            Self::Dormant => row.dormant,
            Self::Persistent => row.persistent,
            Self::SubjectContains(needle) => {
                contains_ascii_or_ci(row.subject, needle)
            }
            Self::AuthorContains(needle) => {
                contains_ascii_or_ci(row.author, needle)
            }
            Self::AgeMaxSecs { now, max_age_secs } => {
                row.entry.date > 0
                    && now.saturating_sub(row.entry.date)
                        <= *max_age_secs
            }
            Self::MinScore(min) => row.score >= *min,
            Self::AidSet(bm) => bm.contains(row.entry.aid),
            Self::Not(inner) => !inner.matches(row),
        }
    }
}

fn contains_ascii_or_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        let nb = needle.as_bytes();
        haystack
            .as_bytes()
            .windows(nb.len())
            .any(|w| w.eq_ignore_ascii_case(nb))
    } else {
        haystack.to_lowercase().contains(&needle.to_lowercase())
    }
}

/// Push/pop Summary limit stack (`/` pushes, `/ w` pops one frame,
/// `C-u / w` pops all frames).
#[derive(Debug, Clone)]
pub struct LimitStack {
    base_len: usize,
    frames: Vec<(LimitPred, Vec<usize>)>,
}

impl LimitStack {
    /// Create an empty limit stack over `base_len` snapshot entries.
    #[must_use]
    pub const fn new(base_len: usize) -> Self {
        Self {
            base_len,
            frames: Vec::new(),
        }
    }

    /// Return the number of active stacked limits.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.frames.len()
    }

    /// Return whether no limit is currently active.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Return the active predicate stack in push order.
    #[must_use]
    pub fn predicates(&self) -> Vec<&LimitPred> {
        self.frames.iter().map(|(p, _)| p).collect()
    }

    /// Return the currently visible base indices.
    #[must_use]
    pub fn visible_indices(&self) -> Cow<'_, [usize]> {
        match self.frames.last() {
            Some((_, indices)) => Cow::Borrowed(indices.as_slice()),
            None => Cow::Owned((0..self.base_len).collect()),
        }
    }

    /// Push a new limit predicate, monotonically narrowing the
    /// currently visible indices using `meta_at`.
    pub fn push<'a, F>(
        &mut self,
        pred: LimitPred,
        mut meta_at: F,
    ) -> &[usize]
    where
        F: FnMut(usize) -> LimitRowMeta<'a>,
    {
        let next: Vec<usize> = match self.frames.last() {
            Some((_, prev)) => prev
                .iter()
                .copied()
                .filter(|&idx| pred.matches(&meta_at(idx)))
                .collect(),
            None => (0..self.base_len)
                .filter(|&idx| pred.matches(&meta_at(idx)))
                .collect(),
        };
        self.frames.push((pred, next));
        match self.frames.last() {
            Some((_, v)) => v.as_slice(),
            None => &[],
        }
    }

    /// Pop the most recently pushed limit (`/ w`), restoring the
    /// exact previous visible index set in O(1).
    pub fn pop(&mut self) -> Option<LimitPred> {
        self.frames.pop().map(|(p, _)| p)
    }

    /// Pop all limits (`C-u / w`), restoring all `0..base_len` rows.
    pub fn pop_all(&mut self) {
        self.frames.clear();
    }
}

/// Target header field for regexp Summary limits (`/ s`, `/ a`,
/// `/ A`, `/ R`, `/ x`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderLimitField {
    /// Decoded `Subject` header (`/ /`, `/ s`).
    Subject,
    /// Decoded `From` / author header (`/ a`).
    Author,
    /// `From`, `To`, or `Cc` (`/ A`).
    Address,
    /// `To` or `Cc` only (`/ R`).
    Recipient,
    /// Named extra header in `article.extra` JSON (`/ x`).
    Extra(String),
}

/// Evaluation outcome of a regexp header limit pass.
#[derive(Debug, Clone)]
pub struct LimitEvalOutcome {
    /// Mask aligned 1-to-1 with `snap.entries()`.
    pub keep_mask: Vec<bool>,
    /// Positive match count before any `exclude` inversion.
    pub matched: usize,
    /// Candidate rows with `article.extra IS NULL` (`Address`,
    /// `Recipient`, `Extra`).
    pub unknown: usize,
}

/// Simplify an article subject for thread-matching (`/ T`),
/// stripping leading reply/forward markers and `[list-tag]` prefixes
/// and collapsing ASCII whitespace lowercase.
#[must_use]
pub fn simplify_subject(subject: &str) -> String {
    let mut s = subject.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("re:") {
            s = s[s.len() - rest.len()..].trim_start();
        } else if let Some(rest) = lower.strip_prefix("fwd:") {
            s = s[s.len() - rest.len()..].trim_start();
        } else if let Some(rest) = lower.strip_prefix("fw:") {
            s = s[s.len() - rest.len()..].trim_start();
        } else if s.starts_with('[')
            && let Some(end) = s.find(']')
            && end > 1
            && end < 48
            && end + 1 < s.len()
        {
            let after = s[end + 1..].trim_start();
            if after.is_empty() {
                break;
            }
            s = after;
        } else {
            break;
        }
    }
    let mut out = String::with_capacity(s.len());
    let mut last_space = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_space = false;
        }
    }
    out.trim().to_owned()
}

fn match_extra_json(
    raw: &str,
    field: &HeaderLimitField,
    re: &regex::Regex,
) -> bool {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw)
    else {
        return false;
    };
    match field {
        HeaderLimitField::Address | HeaderLimitField::Recipient => {
            map.iter().any(|(k, v)| {
                (k.eq_ignore_ascii_case("to")
                    || k.eq_ignore_ascii_case("cc"))
                    && v.as_str().is_some_and(|s| re.is_match(s))
            })
        }
        HeaderLimitField::Extra(target) => {
            map.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case(target)
                    && v.as_str().is_some_and(|s| re.is_match(s))
            })
        }
        HeaderLimitField::Subject | HeaderLimitField::Author => false,
    }
}

/// Evaluate a regexp header limit over `snap`, accelerating through
/// `slab` when present and falling back to a single SQLite scan when
/// evicted.
///
/// # Errors
///
/// Returns [`ThreadError::InvalidArg`] on invalid regex syntax or
/// [`ThreadError::Store`] on SQLite query failure.
pub fn eval_header_regex_limit(
    snap: &ThreadSnapshot,
    reader: &StoreReader,
    slab: Option<&HeaderSlab>,
    field: &HeaderLimitField,
    pattern: &str,
    exclude: bool,
    case_fold: bool,
) -> Result<LimitEvalOutcome, ThreadError> {
    let re = RegexBuilder::new(pattern)
        .case_insensitive(case_fold)
        .size_limit(4 * 1024 * 1024)
        .build()
        .map_err(|e| {
            ThreadError::InvalidArg(format!(
                "invalid regexp '{pattern}': {e}"
            ))
        })?;

    let n = snap.len();
    let mut keep_mask = vec![exclude; n];
    let mut matched = 0usize;
    let mut unknown = 0usize;

    if let Some(sb) = slab {
        match field {
            HeaderLimitField::Subject | HeaderLimitField::Author => {
                let is_subj =
                    matches!(field, HeaderLimitField::Subject);
                if n.saturating_mul(4) >= sb.len() {
                    // Linear contiguous scan over slab bytes: hits
                    // only perform O(1) HashMap lookups in `snap`.
                    for (slot, &aid) in sb.aids().iter().enumerate() {
                        let text = if is_subj {
                            sb.subject_at(slot)
                        } else {
                            sb.author_at(slot)
                        };
                        if re.is_match(text)
                            && let Some(idx) = snap
                                .index_of(Aid::new(i64::from(aid)))
                            && snap
                                .entry_at(idx)
                                .is_some_and(|e| e.artnum > 0)
                        {
                            keep_mask[idx] = !exclude;
                            matched += 1;
                        }
                    }
                } else {
                    for (idx, e) in snap.entries().iter().enumerate()
                    {
                        if e.artnum == 0 {
                            continue;
                        }
                        let text = if is_subj {
                            sb.subject(e.aid).unwrap_or("")
                        } else {
                            sb.author(e.aid).unwrap_or("")
                        };
                        if re.is_match(text) {
                            keep_mask[idx] = !exclude;
                            matched += 1;
                        }
                    }
                }
                return Ok(LimitEvalOutcome {
                    keep_mask,
                    matched,
                    unknown,
                });
            }
            HeaderLimitField::Address
            | HeaderLimitField::Recipient
            | HeaderLimitField::Extra(_) => {
                let check_from =
                    matches!(field, HeaderLimitField::Address);
                if check_from && n.saturating_mul(4) >= sb.len() {
                    // Fast linear scan for `From`, then check sparse
                    // `extra` entries.
                    for (slot, &aid) in sb.aids().iter().enumerate() {
                        let from_hit =
                            re.is_match(sb.author_at(slot));
                        let extra_opt = sb.extra(aid);
                        let extra_hit =
                            extra_opt.is_some_and(|raw| {
                                match_extra_json(raw, field, &re)
                            });
                        if let Some(idx) =
                            snap.index_of(Aid::new(i64::from(aid)))
                            && snap
                                .entry_at(idx)
                                .is_some_and(|e| e.artnum > 0)
                        {
                            if extra_opt.is_none() {
                                unknown += 1;
                            }
                            if from_hit || extra_hit {
                                keep_mask[idx] = !exclude;
                                matched += 1;
                            }
                        }
                    }
                } else {
                    for (idx, e) in snap.entries().iter().enumerate()
                    {
                        if e.artnum == 0 {
                            continue;
                        }
                        let extra_opt = sb.extra(e.aid);
                        if extra_opt.is_none() {
                            unknown += 1;
                        }
                        let from_hit = check_from
                            && sb
                                .author(e.aid)
                                .is_some_and(|a| re.is_match(a));
                        let extra_hit =
                            extra_opt.is_some_and(|raw| {
                                match_extra_json(raw, field, &re)
                            });
                        if from_hit || extra_hit {
                            keep_mask[idx] = !exclude;
                            matched += 1;
                        }
                    }
                }
                return Ok(LimitEvalOutcome {
                    keep_mask,
                    matched,
                    unknown,
                });
            }
        }
    }

    // Fallback: single SQLite scan over the group's active epoch.
    reader.with_conn(|conn| {
        let mut stmt = conn.prepare_cached(concat!(
            "SELECT mb.aid, COALESCE(m.subject, ''), ",
            "COALESCE(m.author, ''), m.extra ",
            "FROM group_article mb ",
            "JOIN article m ON m.id = mb.aid ",
            "WHERE mb.grp = ?1 AND mb.epoch = ?2"
        ))?;
        let mut rows =
            stmt.query((snap.group_id.get(), snap.epoch))?;
        while let Some(r) = rows.next()? {
            let aid_i64: i64 = r.get(0)?;
            let Ok(aid) = u32::try_from(aid_i64) else {
                continue;
            };
            let Some(idx) = snap.index_of(Aid::new(i64::from(aid)))
            else {
                continue;
            };
            if snap.entry_at(idx).is_none_or(|e| e.artnum == 0) {
                continue;
            }
            let subj = r.get_ref(1)?.as_str().unwrap_or("");
            let auth = r.get_ref(2)?.as_str().unwrap_or("");
            let extra = r.get_ref(3)?.as_str_or_null().ok().flatten();
            let hit = match field {
                HeaderLimitField::Subject => re.is_match(subj),
                HeaderLimitField::Author => re.is_match(auth),
                HeaderLimitField::Address => {
                    if extra.is_none() {
                        unknown += 1;
                    }
                    re.is_match(auth)
                        || extra.is_some_and(|raw| {
                            match_extra_json(raw, field, &re)
                        })
                }
                HeaderLimitField::Recipient
                | HeaderLimitField::Extra(_) => {
                    if extra.is_none() {
                        unknown += 1;
                    }
                    extra.is_some_and(|raw| {
                        match_extra_json(raw, field, &re)
                    })
                }
            };
            if hit {
                keep_mask[idx] = !exclude;
                matched += 1;
            }
        }
        Ok(())
    })?;

    Ok(LimitEvalOutcome {
        keep_mask,
        matched,
        unknown,
    })
}

/// Primary Gnus mark character for `(entry, mflags)`.
#[must_use]
pub const fn primary_mark_char(
    entry: SnapshotEntry,
    mflags: u16,
) -> char {
    if (mflags & MFLAG_SPARSE) != 0 || entry.artnum == 0 {
        'Q'
    } else if (mflags & MFLAG_TICKED) != 0 {
        '!'
    } else if (mflags & MFLAG_DORMANT) != 0 {
        '?'
    } else if (mflags & MFLAG_EXPIRABLE) != 0 {
        'E'
    } else if (mflags & MFLAG_KILLED) != 0 {
        'K'
    } else if (mflags & MFLAG_UNREAD) != 0 {
        ' '
    } else {
        'R'
    }
}

/// Evaluate `/ m` and `/ M` (Gnus mark character filter).
#[must_use]
pub fn eval_marks_limit(
    snap: &ThreadSnapshot,
    process: &ProcessMarkState,
    marks: &str,
    exclude: bool,
) -> Vec<bool> {
    let chars: Vec<char> = marks.chars().collect();
    let mut keep = Vec::with_capacity(snap.len());
    for (idx, &e) in snap.entries().iter().enumerate() {
        let mf = snap.mflags_at(idx);
        let prim = primary_mark_char(e, mf);
        let hit = chars.iter().any(|&c| match c {
            'R' | 'r' | 'O' | 'C' => prim == 'R',
            'A' => (mf & MFLAG_REPLIED) != 0,
            'F' => (mf & MFLAG_FORWARDED) != 0,
            'S' => (mf & MFLAG_SAVED) != 0,
            '.' => (mf & MFLAG_UNSEEN) != 0,
            '#' => process.is_marked(e.aid),
            '*' => (mf & MFLAG_PERSISTENT) != 0,
            other => prim == other,
        });
        keep.push(if exclude { !hit } else { hit });
    }
    keep
}

/// Evaluate `/ u` and `x` (`gnus-summary-limit-to-unread`).
///
/// When `strict` is `false`, excludes read/killed/expirable/sparse
/// articles (keeping unread, ticked `!`, and dormant `?`).  When
/// `strict` is `true` (`C-u`), keeps strictly pure unread (`' '`).
#[must_use]
pub fn eval_unread_limit(
    snap: &ThreadSnapshot,
    strict: bool,
) -> Vec<bool> {
    let mut keep = Vec::with_capacity(snap.len());
    for (idx, &e) in snap.entries().iter().enumerate() {
        let mf = snap.mflags_at(idx);
        let prim = primary_mark_char(e, mf);
        let hit = if strict {
            prim == ' '
        } else {
            matches!(prim, ' ' | '!' | '?')
        };
        keep.push(hit);
    }
    keep
}

/// Evaluate `/ t` (`gnus-summary-limit-to-age`).
///
/// Matches Emacs Gnus midnight-delimited semantics: when `younger` is
/// `false` (default), retains articles older than or equal to
/// `cutoff_ts` (`date <= cutoff_ts`); when `younger` is `true`
/// (`C-u`), retains articles strictly younger (`date > cutoff_ts`).
#[must_use]
pub fn eval_age_limit(
    snap: &ThreadSnapshot,
    cutoff_ts: i64,
    younger: bool,
) -> Vec<bool> {
    let mut keep = Vec::with_capacity(snap.len());
    for &e in snap.entries() {
        if e.artnum == 0 || e.date <= 0 {
            keep.push(false);
            continue;
        }
        let is_younger = e.date > cutoff_ts;
        keep.push(if younger { is_younger } else { !is_younger });
    }
    keep
}

/// Evaluate `/ S` (`gnus-summary-limit-to-singletons`).
#[must_use]
pub fn eval_singletons_limit(
    snap: &ThreadSnapshot,
    non_singletons: bool,
) -> Vec<bool> {
    let entries = snap.entries();
    let n = entries.len();
    let mut keep = vec![false; n];
    if snap.mode == ViewMode::Flat {
        let mut counts: HashMap<u32, usize> = HashMap::new();
        for e in entries {
            *counts.entry(e.root).or_insert(0) += 1;
        }
        for (i, e) in entries.iter().enumerate() {
            let sz = counts.get(&e.root).copied().unwrap_or(0);
            keep[i] = if non_singletons { sz > 1 } else { sz == 1 };
        }
        return keep;
    }

    let mut start = 0usize;
    while start < n {
        let mut end = start + 1;
        while end < n && entries[end].depth > 0 {
            end += 1;
        }
        let sz = end - start;
        let want = if non_singletons { sz > 1 } else { sz == 1 };
        if want {
            for slot in &mut keep[start..end] {
                *slot = true;
            }
        }
        start = end;
    }
    keep
}

/// Evaluate `/ c` (`gnus-summary-limit-exclude-childless-dormant`)
/// bottom-up so chains of childless dormant articles are also hidden.
#[must_use]
pub fn eval_exclude_childless_dormant(
    snap: &ThreadSnapshot,
) -> Vec<bool> {
    let entries = snap.entries();
    let n = entries.len();
    let mut keep = vec![false; n];
    let mut has_kept_child: HashSet<u32> = HashSet::new();
    for i in (0..n).rev() {
        let e = entries[i];
        let is_dormant = (snap.mflags_at(i) & MFLAG_DORMANT) != 0;
        if !is_dormant || has_kept_child.contains(&e.aid) {
            keep[i] = true;
            if e.parent != 0 {
                has_kept_child.insert(e.parent);
            }
        }
    }
    keep
}

/// Evaluate `/ D` (`gnus-summary-limit-include-dormant`) over
/// `base_snap`, returning `None` when `base_snap` contains no dormant
/// articles.
#[must_use]
pub fn eval_include_dormant(
    base_snap: &ThreadSnapshot,
    current_snap: &ThreadSnapshot,
) -> Option<Vec<bool>> {
    let mut any_dormant = false;
    let mut keep = Vec::with_capacity(base_snap.len());
    for (idx, &e) in base_snap.entries().iter().enumerate() {
        let is_dormant =
            (base_snap.mflags_at(idx) & MFLAG_DORMANT) != 0;
        if is_dormant {
            any_dormant = true;
        }
        let in_cur = current_snap
            .index_of(Aid::new(i64::from(e.aid)))
            .is_some();
        keep.push(in_cur || is_dormant);
    }
    any_dormant.then_some(keep)
}

/// Evaluate `/ T` (`gnus-summary-limit-include-thread`) over
/// `base_snap`, uniting the current article's thread and any articles
/// in `base_snap` sharing its simplified subject (merged with
/// `current_snap` unless `thread_only` is `true`).
///
/// # Errors
///
/// Returns [`ThreadError`] if `current_aid` is not present or SQLite
/// subject lookup fails.
pub fn eval_include_thread(
    base_snap: &ThreadSnapshot,
    current_snap: &ThreadSnapshot,
    slab: Option<&HeaderSlab>,
    reader: &StoreReader,
    current_aid: u32,
    thread_only: bool,
) -> Result<Vec<bool>, ThreadError> {
    let Some(base_idx) =
        base_snap.index_of(Aid::new(i64::from(current_aid)))
    else {
        return Err(ThreadError::InvalidArg(format!(
            "article {current_aid} is not in this view"
        )));
    };
    let entries = base_snap.entries();
    let target_root = entries[base_idx].root;

    // Locate the contiguous top-level thread span in `base_snap`.
    let (span_lo, span_hi) = if base_snap.mode == ViewMode::Threaded {
        let mut lo = base_idx;
        while lo > 0 && entries[lo].depth > 0 {
            lo -= 1;
        }
        let mut hi = lo + 1;
        while hi < entries.len() && entries[hi].depth > 0 {
            hi += 1;
        }
        (lo, hi)
    } else {
        (0, 0)
    };

    // Determine simplified subject of `current_aid`.
    let cur_subj = if let Some(sb) = slab
        && let Some(s) = sb.subject(current_aid)
    {
        s.to_owned()
    } else {
        reader.with_conn(|conn| {
            let s: Option<String> = conn
                .query_row(
                    concat!(
                        "SELECT COALESCE(subject, '') ",
                        "FROM article WHERE id = ?1"
                    ),
                    [i64::from(current_aid)],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(s.unwrap_or_default())
        })?
    };
    let target_simple = simplify_subject(&cur_subj);

    let mut subj_matches: HashSet<u32> = HashSet::new();
    if !target_simple.is_empty() {
        if let Some(sb) = slab {
            for (slot, &aid) in sb.aids().iter().enumerate() {
                if simplify_subject(sb.subject_at(slot))
                    == target_simple
                {
                    subj_matches.insert(aid);
                }
            }
        } else {
            reader.with_conn(|conn| {
                let mut stmt = conn.prepare_cached(concat!(
                    "SELECT mb.aid, COALESCE(m.subject, '') ",
                    "FROM group_article mb ",
                    "JOIN article m ON m.id = mb.aid ",
                    "WHERE mb.grp = ?1 AND mb.epoch = ?2"
                ))?;
                let mut rows = stmt.query((
                    base_snap.group_id.get(),
                    base_snap.epoch,
                ))?;
                while let Some(r) = rows.next()? {
                    let aid_i64: i64 = r.get(0)?;
                    let Ok(aid) = u32::try_from(aid_i64) else {
                        continue;
                    };
                    let subj = r.get_ref(1)?.as_str().unwrap_or("");
                    if simplify_subject(subj) == target_simple {
                        subj_matches.insert(aid);
                    }
                }
                Ok(())
            })?;
        }
    }

    let mut keep = Vec::with_capacity(entries.len());
    for (idx, &e) in entries.iter().enumerate() {
        let in_span = base_snap.mode == ViewMode::Threaded
            && idx >= span_lo
            && idx < span_hi;
        let in_thread = in_span
            || e.root == target_root
            || subj_matches.contains(&e.aid);
        let in_cur = !thread_only
            && current_snap
                .index_of(Aid::new(i64::from(e.aid)))
                .is_some();
        keep.push(in_thread || in_cur);
    }
    Ok(keep)
}

/// Evaluate a declarative `display` group parameter predicate (`/ p`)
/// over `snap`.
///
/// Accepts `"all"`, `"default"`, integer `N` (last `N` rows if
/// positive, first `|N|` rows if negative), atomic mark names
/// (`"unread"`, `"read"`, `"ticked"`, `"dormant"`, `"unseen"`,
/// `"replied"`, `"forwarded"`, `"saved"`, `"expirable"`, `"killed"`,
/// `"persistent"`), and boolean combinators `["not", P]`,
/// `["and", P...]`, `["or", P...]` (or equivalent JSON objects).
///
/// # Errors
///
/// Returns [`ThreadError::InvalidArg`] for malformed predicates.
pub fn eval_display_predicate(
    snap: &ThreadSnapshot,
    pred: &Value,
) -> Result<Vec<bool>, ThreadError> {
    let entries = snap.entries();
    let n = entries.len();
    if let Some(num) = pred.as_i64() {
        let mut keep = vec![false; n];
        if num > 0 {
            let take = usize::try_from(num).unwrap_or(n).min(n);
            for slot in &mut keep[n - take..] {
                *slot = true;
            }
        } else if num < 0 {
            let take = usize::try_from(num.unsigned_abs())
                .unwrap_or(n)
                .min(n);
            for slot in &mut keep[..take] {
                *slot = true;
            }
        }
        return Ok(keep);
    }

    if let Some(s) = pred.as_str() {
        if s.eq_ignore_ascii_case("all") {
            return Ok(vec![true; n]);
        }
        if s.eq_ignore_ascii_case("default") {
            let mut unread_roots: HashSet<u32> = HashSet::new();
            for (idx, e) in entries.iter().enumerate() {
                let mf = snap.mflags_at(idx);
                if (mf & MFLAG_UNREAD) != 0
                    && (mf & MFLAG_DORMANT) == 0
                {
                    unread_roots.insert(e.root);
                }
            }
            let mut keep = Vec::with_capacity(n);
            for (idx, e) in entries.iter().enumerate() {
                let mf = snap.mflags_at(idx);
                let hit = if (mf & MFLAG_TICKED) != 0 {
                    true
                } else if (mf & MFLAG_DORMANT) != 0 {
                    unread_roots.contains(&e.root)
                } else {
                    (mf & MFLAG_UNREAD) != 0
                };
                keep.push(hit);
            }
            return Ok(keep);
        }
    }

    let mut keep = Vec::with_capacity(n);
    for (idx, &e) in entries.iter().enumerate() {
        let mf = snap.mflags_at(idx);
        keep.push(eval_display_pred_row(pred, e, mf)?);
    }
    Ok(keep)
}

fn eval_display_pred_row(
    pred: &Value,
    entry: SnapshotEntry,
    mflags: u16,
) -> Result<bool, ThreadError> {
    match pred {
        Value::Bool(b) => Ok(*b),
        Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "all" | "t" => Ok(true),
            "none" | "nil" => Ok(false),
            "unread" => Ok((mflags & MFLAG_UNREAD) != 0
                && (mflags & MFLAG_SPARSE) == 0),
            "read" => Ok(entry.artnum > 0
                && (mflags & MFLAG_UNREAD) == 0
                && (mflags & (MFLAG_TICKED | MFLAG_DORMANT)) == 0),
            "ticked" | "tick" => Ok((mflags & MFLAG_TICKED) != 0),
            "dormant" => Ok((mflags & MFLAG_DORMANT) != 0),
            "unseen" => Ok((mflags & MFLAG_UNSEEN) != 0),
            "seen" => Ok((mflags & MFLAG_UNSEEN) == 0),
            "replied" | "reply" => Ok((mflags & MFLAG_REPLIED) != 0),
            "forwarded" => Ok((mflags & MFLAG_FORWARDED) != 0),
            "saved" => Ok((mflags & MFLAG_SAVED) != 0),
            "expirable" | "expire" => {
                Ok((mflags & MFLAG_EXPIRABLE) != 0)
            }
            "killed" => Ok((mflags & MFLAG_KILLED) != 0),
            "persistent" | "cached" => {
                Ok((mflags & MFLAG_PERSISTENT) != 0)
            }
            other => Err(ThreadError::InvalidArg(format!(
                "unsupported display predicate '{other}'"
            ))),
        },
        Value::Array(items) => {
            let Some(op) = items.first().and_then(Value::as_str)
            else {
                return Err(ThreadError::InvalidArg(
                    "display predicate array must start with operator"
                        .to_owned(),
                ));
            };
            match op.to_ascii_lowercase().as_str() {
                "not" => {
                    if items.len() != 2 {
                        return Err(ThreadError::InvalidArg(
                            "display 'not' takes 1 argument"
                                .to_owned(),
                        ));
                    }
                    Ok(!eval_display_pred_row(
                        &items[1], entry, mflags,
                    )?)
                }
                "and" => {
                    for sub in &items[1..] {
                        if !eval_display_pred_row(sub, entry, mflags)?
                        {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                }
                "or" => {
                    for sub in &items[1..] {
                        if eval_display_pred_row(sub, entry, mflags)?
                        {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
                other => Err(ThreadError::InvalidArg(format!(
                    "unsupported display operator '{other}'"
                ))),
            }
        }
        Value::Object(map) if map.len() == 1 => {
            let Some((k, v)) = map.iter().next() else {
                return Ok(false);
            };
            match k.to_ascii_lowercase().as_str() {
                "not" => {
                    Ok(!eval_display_pred_row(v, entry, mflags)?)
                }
                "and" => {
                    let Some(arr) = v.as_array() else {
                        return Err(ThreadError::InvalidArg(
                            "display 'and' expects an array"
                                .to_owned(),
                        ));
                    };
                    for sub in arr {
                        if !eval_display_pred_row(sub, entry, mflags)?
                        {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                }
                "or" => {
                    let Some(arr) = v.as_array() else {
                        return Err(ThreadError::InvalidArg(
                            "display 'or' expects an array"
                                .to_owned(),
                        ));
                    };
                    for sub in arr {
                        if eval_display_pred_row(sub, entry, mflags)?
                        {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
                other => Err(ThreadError::InvalidArg(format!(
                    "unsupported display operator '{other}'"
                ))),
            }
        }
        _ => Err(ThreadError::InvalidArg(
            "invalid display predicate value".to_owned(),
        )),
    }
}

/// Outcome of a pure in-RAM structural thread navigation step (`T n`,
/// `T p`, `T u`, `T d`, `T o`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThreadNavStep {
    /// Resulting zero-based snapshot row index.
    pub index: usize,
    /// Resulting article identifier (`entries[index].aid`).
    pub aid: u32,
    /// Unfulfilled step count (`0` when all requested steps
    /// succeeded).
    pub remaining: usize,
}

/// Move `count` steps to the next (or previous, when `backward` is
/// `true`) row at the same or shallower depth (`T n`, `T p`,
/// `C-M-f`, `C-M-b`, `M-<down>`, `M-<up>`).
#[must_use]
pub fn thread_step_sibling(
    snap: &ThreadSnapshot,
    from_idx: usize,
    backward: bool,
    count: usize,
) -> Option<ThreadNavStep> {
    let entries = snap.entries();
    if entries.is_empty() {
        return None;
    }
    let mut cur = from_idx.min(entries.len() - 1);
    let mut remaining = count;
    while remaining > 0 {
        let level = entries[cur].depth;
        let next = if backward {
            if cur == 0 {
                None
            } else {
                (0..cur).rev().find(|&i| entries[i].depth <= level)
            }
        } else {
            (cur + 1..entries.len())
                .find(|&i| entries[i].depth <= level)
        };
        if let Some(target) = next {
            cur = target;
            remaining -= 1;
        } else {
            break;
        }
    }
    Some(ThreadNavStep {
        index: cur,
        aid: entries[cur].aid,
        remaining,
    })
}

/// Move up `count` parent levels in the thread tree (`T u`).
#[must_use]
pub fn thread_step_up(
    snap: &ThreadSnapshot,
    from_idx: usize,
    count: usize,
) -> Option<ThreadNavStep> {
    let entries = snap.entries();
    if entries.is_empty() {
        return None;
    }
    let mut cur = from_idx.min(entries.len() - 1);
    let mut remaining = count;
    while remaining > 0 {
        let depth = entries[cur].depth;
        if depth == 0 {
            break;
        }
        let parent = entries[cur].parent;
        let next = if parent != 0 {
            snap.index_of(Aid::new(i64::from(parent))).or_else(|| {
                (0..cur).rev().find(|&i| entries[i].depth < depth)
            })
        } else {
            (0..cur).rev().find(|&i| entries[i].depth < depth)
        };
        if let Some(target) = next {
            cur = target;
            remaining -= 1;
        } else {
            break;
        }
    }
    Some(ThreadNavStep {
        index: cur,
        aid: entries[cur].aid,
        remaining,
    })
}

/// Move down `count` first-child levels in the thread tree (`T d`).
#[must_use]
pub fn thread_step_down(
    snap: &ThreadSnapshot,
    from_idx: usize,
    count: usize,
) -> Option<ThreadNavStep> {
    let entries = snap.entries();
    if entries.is_empty() {
        return None;
    }
    let mut cur = from_idx.min(entries.len() - 1);
    let mut remaining = count;
    while remaining > 0 {
        let next = cur + 1;
        if next < entries.len()
            && entries[next].depth > entries[cur].depth
        {
            cur = next;
            remaining -= 1;
        } else {
            break;
        }
    }
    Some(ThreadNavStep {
        index: cur,
        aid: entries[cur].aid,
        remaining,
    })
}

/// Jump to the top-level (`depth == 0`) root of the thread
/// containing `from_idx` (`T o`).
#[must_use]
pub fn thread_top_index(
    snap: &ThreadSnapshot,
    from_idx: usize,
) -> Option<ThreadNavStep> {
    let entries = snap.entries();
    if entries.is_empty() {
        return None;
    }
    let mut cur = from_idx.min(entries.len() - 1);
    while cur > 0 && entries[cur].depth > 0 {
        cur -= 1;
    }
    Some(ThreadNavStep {
        index: cur,
        aid: entries[cur].aid,
        remaining: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_entry(
        aid: u32,
        artnum: u32,
        root: u32,
        depth: u16,
        date: i64,
    ) -> SnapshotEntry {
        SnapshotEntry {
            aid,
            artnum,
            root,
            parent: if depth == 0 { 0 } else { root },
            date,
            depth,
            tflags: 0,
            mflags: 0,
            tree_bits: 0,
        }
    }

    #[test]
    fn view_next_matches_naive_scan_across_all_predicates() {
        // 200-entry synthetic multi-thread snapshot with sparse rows
        // (artnum = 0), varied read state, and repeated subjects.
        let mut entries = Vec::with_capacity(200);
        let mut read_bm = RoaringBitmap::new();
        let mut subjs = Vec::with_capacity(200);

        for i in 0u32..200 {
            let root = (i / 5) * 5 + 1;
            let depth = if i % 5 == 0 { 0 } else { (i % 5) as u16 };
            let artnum = if i % 17 == 0 { 0 } else { i + 100 };
            if artnum > 0 && i % 3 == 0 {
                read_bm.insert(artnum);
            }
            entries.push(mk_entry(
                i + 1,
                artnum,
                root,
                depth,
                1_700_000_000 + i64::from(i) * 60,
            ));
            subjs.push(Some(i64::from(i % 7)));
        }

        let preds = [
            NavPred::Any,
            NavPred::Unread,
            NavPred::SameSubject(3),
            NavPred::UnreadSubject(3),
            NavPred::ThreadRoot,
            NavPred::UnreadOtherThread,
        ];
        let starts: Vec<Option<usize>> = vec![
            None,
            Some(0),
            Some(1),
            Some(42),
            Some(198),
            Some(199),
        ];

        for pred in preds {
            for &start in &starts {
                for dir in [NavDir::Forward, NavDir::Backward] {
                    let got = view_next(
                        &entries,
                        start,
                        dir,
                        pred,
                        &read_bm,
                        Some(&subjs),
                    );
                    // Independent naive oracle scan.
                    let from_root = start.map(|s| entries[s].root);
                    let idxs: Vec<usize> = match dir {
                        NavDir::Forward => {
                            let s = start.map_or(0, |x| x + 1);
                            (s..entries.len()).collect()
                        }
                        NavDir::Backward => {
                            let e = start.unwrap_or(entries.len());
                            (0..e).rev().collect()
                        }
                    };
                    let expected = idxs.into_iter().find(|&idx| {
                        let e = entries[idx];
                        let unread = e.artnum > 0
                            && !read_bm.contains(e.artnum);
                        match pred {
                            NavPred::Any => true,
                            NavPred::Unread => unread,
                            NavPred::SameSubject(h) => {
                                subjs[idx] == Some(h)
                            }
                            NavPred::UnreadSubject(h) => {
                                unread && subjs[idx] == Some(h)
                            }
                            NavPred::ThreadRoot => e.depth == 0,
                            NavPred::UnreadOtherThread => {
                                unread && from_root != Some(e.root)
                            }
                        }
                    });
                    assert_eq!(
                        got, expected,
                        "pred={pred:?} start={start:?} dir={dir:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn process_prefix_targets_and_undo_stack_follow_gnus_precedence()
    {
        let entries: Vec<SnapshotEntry> = (1u32..=6)
            .map(|i| mk_entry(i * 10, i, 10, 0, i64::from(i)))
            .collect();
        let mut proc_state = ProcessMarkState::new();

        // 1. Default without process marks -> cursor article only.
        assert_eq!(
            resolve_targets(
                &entries,
                Some(2),
                TargetIntent::Default,
                &proc_state
            ),
            vec![30]
        );

        // 2. Process marks take precedence over cursor in Default.
        proc_state.mark(50);
        proc_state.mark(20);
        assert_eq!(
            resolve_targets(
                &entries,
                Some(0),
                TargetIntent::Default,
                &proc_state
            ),
            vec![20, 50]
        );

        // 3. Explicit numeric prefix overrides process marks.
        assert_eq!(
            resolve_targets(
                &entries,
                Some(1),
                TargetIntent::Count(3),
                &proc_state
            ),
            vec![20, 30, 40]
        );
        assert_eq!(
            resolve_targets(
                &entries,
                Some(2),
                TargetIntent::Count(-2),
                &proc_state
            ),
            vec![30, 20]
        );
        assert_eq!(
            resolve_targets(
                &entries,
                Some(2),
                TargetIntent::Count(0),
                &proc_state
            ),
            Vec::<u32>::new()
        );

        // 4. Region overrides cursor and normalizes reversed bounds.
        assert_eq!(
            resolve_targets(
                &entries,
                Some(0),
                TargetIntent::Region {
                    start_idx: 4,
                    end_idx: 2,
                },
                &proc_state
            ),
            vec![30, 40, 50]
        );

        // 5. Invert & consume/yank stack (`M P i`, `M P y`).
        let vis: Vec<u32> = entries.iter().map(|e| e.aid).collect();
        proc_state.invert(&vis);
        assert_eq!(
            resolve_targets(
                &entries,
                Some(0),
                TargetIntent::Default,
                &proc_state
            ),
            vec![10, 30, 40, 60]
        );
        proc_state.consume();
        assert!(proc_state.is_empty());
        assert_eq!(proc_state.stack_depth(), 1);
        assert!(proc_state.pop_stack());
        assert_eq!(proc_state.len(), 4);
    }

    #[test]
    fn limit_stack_matches_conjunctive_oracle_and_restores_on_pop() {
        let now = 1_766_700_000i64;
        type RowSpec<'a> =
            (SnapshotEntry, &'a str, &'a str, bool, bool, i32);
        let rows: Vec<RowSpec<'_>> = vec![
            (
                mk_entry(1, 1, 1, 0, now - 100),
                "Patch Rust",
                "Alice",
                false,
                true,
                10,
            ),
            (
                mk_entry(2, 2, 1, 1, now - 500),
                "Re: Patch Rust",
                "Bob",
                true,
                false,
                0,
            ),
            (
                mk_entry(3, 3, 3, 0, now - 9000),
                "Emacs PGTK",
                "Alice",
                false,
                false,
                5,
            ),
            (
                mk_entry(4, 4, 4, 0, now - 200),
                "Patch Emacs",
                "Carol",
                false,
                false,
                -5,
            ),
            (
                mk_entry(5, 5, 5, 0, now - 300),
                "Patch Rust",
                "Dave",
                false,
                true,
                20,
            ),
        ];
        let meta = |idx: usize| -> LimitRowMeta<'_> {
            let (e, s, a, r, t, sc) = rows[idx];
            LimitRowMeta {
                entry: e,
                subject: s,
                author: a,
                read: r,
                ticked: t,
                dormant: false,
                persistent: false,
                score: sc,
            }
        };

        let mut stack = LimitStack::new(rows.len());
        assert_eq!(
            stack.visible_indices().as_ref(),
            &[0, 1, 2, 3, 4]
        );

        let p1 = LimitPred::SubjectContains("patch".to_owned());
        let p2 = LimitPred::Unread;
        let p3 = LimitPred::Not(Box::new(LimitPred::AuthorContains(
            "carol".to_owned(),
        )));

        let v1 = stack.push(p1.clone(), meta).to_vec();
        assert_eq!(v1, vec![0, 1, 3, 4]);

        let v2 = stack.push(p2.clone(), meta).to_vec();
        assert_eq!(v2, vec![0, 3, 4]);

        let v3 = stack.push(p3.clone(), meta).to_vec();
        // Conjunctive oracle across p1 && p2 && p3.
        let oracle: Vec<usize> = (0..rows.len())
            .filter(|&i| {
                let m = meta(i);
                p1.matches(&m) && p2.matches(&m) && p3.matches(&m)
            })
            .collect();
        assert_eq!(v3, oracle);
        assert_eq!(v3, vec![0, 4]);
        assert_eq!(stack.depth(), 3);

        // `/ w` pops one level -> restores exact v2.
        assert_eq!(stack.pop(), Some(p3));
        assert_eq!(stack.visible_indices().as_ref(), v2.as_slice());

        // `C-u / w` pops all -> restores full 0..5.
        stack.pop_all();
        assert!(stack.is_empty());
        assert_eq!(
            stack.visible_indices().as_ref(),
            &[0, 1, 2, 3, 4]
        );
    }

    #[test]
    fn view_step_handles_count_unseen_and_first_unread() {
        let mut entries = vec![
            mk_entry(1, 1, 1, 0, 10),
            mk_entry(2, 2, 1, 1, 20),
            mk_entry(3, 3, 3, 0, 30),
            mk_entry(4, 4, 3, 1, 40),
            mk_entry(5, 5, 5, 0, 50),
        ];
        // #1 read+seen, #2 unread+seen, #3 read+unseen,
        // #4 unread+unseen, #5 unread+unseen.
        entries[0].mflags = 0;
        entries[1].mflags = MFLAG_UNREAD;
        entries[2].mflags = MFLAG_UNSEEN;
        entries[3].mflags = MFLAG_UNREAD | MFLAG_UNSEEN;
        entries[4].mflags = MFLAG_UNREAD | MFLAG_UNSEEN;

        assert_eq!(
            view_step(
                &entries,
                Some(0),
                NavDir::Forward,
                SnapshotNavPred::Unread,
                2,
                None
            ),
            Some(3)
        );
        assert_eq!(
            view_step(
                &entries,
                Some(4),
                NavDir::Backward,
                SnapshotNavPred::Unread,
                2,
                None
            ),
            Some(1)
        );
        assert_eq!(
            view_step(
                &entries,
                Some(0),
                NavDir::Forward,
                SnapshotNavPred::Unseen,
                1,
                None
            ),
            Some(2)
        );
        assert_eq!(
            view_step(
                &entries,
                Some(4),
                NavDir::Forward,
                SnapshotNavPred::FirstUnread,
                1,
                None
            ),
            Some(1)
        );
    }

    #[test]
    fn derive_subset_reparents_and_evaluates_gnus_limits()
    -> Result<(), String> {
        use nnus_store::{
            MarkAction, StoreWriter, parse_overview_tsv_line,
        };
        use std::fs;

        let dir = std::env::temp_dir().join(format!(
            "nnus-thread-limit-unit-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::create_dir_all(&dir);
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sid = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        // Thread 1: A (root) -> B (child) -> C (grandchild)
        // Thread 2: D (singleton)
        // Thread 3: E (dormant) -> F (dormant childless)
        let lines = [
            concat!(
                "comp.lim\t1\t[list] Alpha topic\t",
                "Alice <alice@ex.test>\t",
                "Thu, 01 Jan 2026 10:00:00 +0000\t",
                "<a@ex.test>\t\t100\t5\tXref: local comp.lim:1"
            ),
            concat!(
                "comp.lim\t2\tRe: [list] Alpha topic\t",
                "Bob <bob@ex.test>\t",
                "Fri, 02 Jan 2026 10:00:00 +0000\t",
                "<b@ex.test>\t<a@ex.test>\t110\t6\t",
                "Xref: local comp.lim:2"
            ),
            concat!(
                "comp.lim\t3\tRe: Alpha topic\t",
                "Alice <alice@ex.test>\t",
                "Sat, 03 Jan 2026 10:00:00 +0000\t",
                "<c@ex.test>\t<a@ex.test> <b@ex.test>\t120\t7\t",
                "Xref: local comp.lim:3"
            ),
            concat!(
                "comp.lim\t4\tSolo item\tCarol <carol@ex.test>\t",
                "Sun, 04 Jan 2026 10:00:00 +0000\t",
                "<d@ex.test>\t\t90\t4\tXref: local comp.lim:4"
            ),
            concat!(
                "comp.lim\t5\tDormant root\tDave <dave@ex.test>\t",
                "Mon, 05 Jan 2026 10:00:00 +0000\t",
                "<e@ex.test>\t\t80\t3\tXref: local comp.lim:5"
            ),
            concat!(
                "comp.lim\t6\tRe: Dormant root\tEve <eve@ex.test>\t",
                "Tue, 06 Jan 2026 10:00:00 +0000\t",
                "<f@ex.test>\t<e@ex.test>\t85\t3\t",
                "Xref: local comp.lim:6"
            ),
        ];
        let parsed: Vec<_> = lines
            .iter()
            .map(|l| {
                parse_overview_tsv_line(l)
                    .ok_or_else(|| format!("bad overview: {l}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        crate::import_and_stitch_overviews(&w, sid, parsed)
            .map_err(|e| e.to_string())?;
        let gid = w
            .ensure_group(sid, "comp.lim", 0)
            .map_err(|e| e.to_string())?;
        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let (base, slab) =
            ThreadSnapshot::build_filtered_with_headers(
                &reader,
                gid,
                1,
                ViewMode::Threaded,
                crate::SortOrder::Artnum,
                &HashSet::new(),
                crate::SnapshotFilter::all(),
                &HashSet::new(),
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(base.len(), 6);
        assert_eq!(slab.len(), 6);
        let aids: Vec<u32> =
            base.entries().iter().map(|e| e.aid).collect();
        // Mark #2 read, #5 & #6 dormant, #4 ticked, #3 replied.
        w.apply_mark_batch(gid, vec![aids[1]], MarkAction::Read)
            .map_err(|e| e.to_string())?;
        w.apply_mark_batch(
            gid,
            vec![aids[4], aids[5]],
            MarkAction::Dormant,
        )
        .map_err(|e| e.to_string())?;
        w.apply_mark_batch(gid, vec![aids[3]], MarkAction::Tick)
            .map_err(|e| e.to_string())?;
        w.apply_mark_batch(gid, vec![aids[2]], MarkAction::Replied)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;

        let (snap, slab) =
            ThreadSnapshot::build_filtered_with_headers(
                &reader,
                gid,
                2,
                ViewMode::Threaded,
                crate::SortOrder::Artnum,
                &HashSet::new(),
                crate::SnapshotFilter::all(),
                &HashSet::new(),
            )
            .map_err(|e| e.to_string())?;

        // 1. Author limit ("alice") skips intermediate parent B and
        //    reparents C directly under A at depth 1.
        let out = eval_header_regex_limit(
            &snap,
            &reader,
            Some(&slab),
            &HeaderLimitField::Author,
            "alice",
            false,
            true,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(out.matched, 2);
        let sub =
            snap.derive_subset(3, &out.keep_mask, &HashSet::new());
        assert_eq!(sub.len(), 2);
        assert_eq!(sub.entries()[0].depth, 0);
        assert_eq!(sub.entries()[1].depth, 1);
        assert_eq!(sub.entries()[1].parent, sub.entries()[0].aid);
        assert!(sub.entries()[0].has_children());
        assert!(sub.entries()[1].is_last_child());

        // 2. Recipient limit with NULL extra reports unknown == 6.
        let rec = eval_header_regex_limit(
            &snap,
            &reader,
            Some(&slab),
            &HeaderLimitField::Recipient,
            "alice",
            false,
            true,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(rec.matched, 0);
        assert_eq!(rec.unknown, 6);

        // 3. Unread limit: non-strict keeps unread/ticked/dormant;
        //    strict keeps only pure unread (' ').
        let u_def = eval_unread_limit(&snap, false);
        assert_eq!(u_def.iter().filter(|&&b| b).count(), 5);
        let u_strict = eval_unread_limit(&snap, true);
        assert_eq!(u_strict.iter().filter(|&&b| b).count(), 2);

        // 4. Childless dormant chain: both #5 and #6 are hidden!
        let c_mask = eval_exclude_childless_dormant(&snap);
        assert_eq!(c_mask.iter().filter(|&&b| b).count(), 4);
        assert!(!c_mask[4]);
        assert!(!c_mask[5]);

        // 5. Singletons vs multi-article threads.
        let s_mask = eval_singletons_limit(&snap, false);
        assert_eq!(s_mask.iter().filter(|&&b| b).count(), 1);
        let m_mask = eval_singletons_limit(&snap, true);
        assert_eq!(m_mask.iter().filter(|&&b| b).count(), 5);

        // 6. Age: default older-than-or-equal vs younger-than.
        let cutoff = snap.entries()[2].date;
        let older = eval_age_limit(&snap, cutoff, false);
        assert_eq!(older.iter().filter(|&&b| b).count(), 3);
        let younger = eval_age_limit(&snap, cutoff, true);
        assert_eq!(younger.iter().filter(|&&b| b).count(), 3);

        // 7. Display predicate combinator.
        let pred = serde_json::json!(["or", "ticked", "replied"]);
        let d_mask = eval_display_predicate(&snap, &pred)
            .map_err(|e| e.to_string())?;
        assert_eq!(d_mask.iter().filter(|&&b| b).count(), 2);

        assert_eq!(
            simplify_subject("Re: [list] Alpha   topic"),
            "alpha topic"
        );

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
