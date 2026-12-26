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

use roaring::RoaringBitmap;

use crate::{
    MFLAG_UNREAD, MFLAG_UNSEEN, SnapshotEntry, ThreadSnapshot,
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
}
