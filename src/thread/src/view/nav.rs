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

//! Relative predicate stepping (`view_next`, `view_step`) and
//! structural thread navigation (`T n`, `T p`, `T u`, `T d`, `T o`).

use nnus_core::Aid;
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
