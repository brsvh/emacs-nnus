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

//! Threaded DFS snapshot assembly, flat snapshot ordering, and
//! atomic `mflags` mask derivation for live mark actions.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::AtomicU16;

use nnus_core::GroupId;
use nnus_store::{ArticleMark, MarkAction};

use super::{
    MFLAG_DORMANT, MFLAG_DOWNLOADABLE, MFLAG_EXPIRABLE,
    MFLAG_FORWARDED, MFLAG_KILLED, MFLAG_REPLIED, MFLAG_SAVED,
    MFLAG_TICKED, MFLAG_UNREAD, MFLAG_UNSEEN, RawRow, SnapshotEntry,
    SortOrder, TFLAG_TREE_COLLAPSED, TFLAG_TREE_HAS_CHILDREN,
    TFLAG_TREE_LAST_CHILD, TREE_BIT_COLLAPSED, TREE_BIT_HAS_CHILDREN,
    TREE_BIT_LAST_CHILD, ThreadSnapshot, ViewMode,
};

pub(super) struct AssemblySpec<'a> {
    pub(super) group_id: GroupId,
    pub(super) epoch: i64,
    pub(super) snap: u64,
    pub(super) mode: ViewMode,
    pub(super) sort: SortOrder,
    pub(super) collapsed_roots: &'a HashSet<u32>,
}

pub(super) fn assemble_threaded_snapshot(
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

pub(super) fn mflags_masks_for_action(
    action: MarkAction,
) -> (u16, u16) {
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

pub(super) fn build_flat_snapshot(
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
