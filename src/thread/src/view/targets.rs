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

//! Session-local Gnus `Process/Prefix` mark bitmap state, series
//! key normalization, and target intent resolution.

use roaring::RoaringBitmap;

use crate::SnapshotEntry;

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
