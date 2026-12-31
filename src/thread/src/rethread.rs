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

//! Deterministic full or per-group rethreading in strict
//! `(COALESCE(date, 0), mid)` total order while preserving `aid`
//! (`nnusctl fsck --rethread`).

use std::collections::{HashMap, HashSet};

use nnus_core::GroupId;
use nnus_store::{
    RethreadArticleRow, StoreError, StoreReader, StoreWriter,
    ThreadWriteTx, XFLAG_FORGOTTEN, is_reply_subject,
};
use roaring::RoaringBitmap;
use serde::Serialize;

use crate::ThreadError;
use crate::flags::{
    SUBJECT_FALLBACK_WINDOW_SECS, THREAD_FLAG_CYCLE_BROKEN,
    THREAD_FLAG_PROVISIONAL_PARENT, THREAD_FLAG_REFS_INCONSISTENT,
    THREAD_FLAG_REFS_MALFORMED, THREAD_FLAG_SUBJECT_FALLBACK,
    decode_refs_hashes, group_allows_subject_fallback,
};
use crate::stitch::{
    InvariantReport, verify_thread_invariants_in_tx,
};

const NONE_IDX: u32 = u32::MAX;
const BIT_REPLY_SUBJ: u8 = 1 << 0;
const BIT_REPLAYED: u8 = 1 << 1;
const BIT_SYNTHETIC: u8 = 1 << 2;
const BIT_HAS_GROUP_ARTICLE: u8 = 1 << 3;
const BIT_FORGOTTEN: u8 = 1 << 4;
const MAX_COMPONENT_NODES: usize = 8_192;

/// Logical topology 4-tuple used for order-independence verification
/// (`(mid, parent_mid, root_mid, thread_flags)`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct LogicalTuple {
    /// Message `Message-ID`.
    pub mid: String,
    /// Parent `Message-ID` (`None` for thread roots).
    pub parent_mid: Option<String>,
    /// Thread root `Message-ID`.
    pub root_mid: String,
    /// `article.thread_flags` bitmask.
    pub thread_flags: i64,
}

/// Summary produced by [`rethread`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RethreadReport {
    /// Scope group (`None` for whole database).
    pub group_id: Option<i64>,
    /// Number of `state > 0` messages replayed.
    pub replayed_messages: usize,
    /// Number of `article` rows updated in SQLite.
    pub rows_updated: usize,
    /// Number of synthesized sparse rows inserted (only when missing
    /// from pre-stitched databases).
    pub sparse_inserted: usize,
    /// Number of orphaned sparse rows deleted after replay.
    pub orphans_deleted: usize,
    /// Count of distinct missing endpoint references (`refs[0]` and
    /// `refs[last]`) across replayed messages.
    pub endpoint_sparse: usize,
    /// Post-rethread invariant verification report.
    pub invariants: InvariantReport,
}

struct MemNode {
    aid: i64,
    mid_h: i64,
    date: i64,
    subj_h: i64,
    old_parent: i64,
    old_root: i64,
    mid_start: u32,
    mid_len: u32,
    refs_start: u32,
    refs_len: u32,
    parent: u32,
    root: u32,
    first_child: u32,
    next_sibling: u32,
    prev_sibling: u32,
    old_flags: u16,
    flags: u16,
    state: i8,
    bits: u8,
    has_date: bool,
    has_subj_h: bool,
}

impl MemNode {
    fn is_reply_subj(&self) -> bool {
        (self.bits & BIT_REPLY_SUBJ) != 0
    }

    fn is_replayed(&self) -> bool {
        (self.bits & BIT_REPLAYED) != 0
    }

    fn set_replayed(&mut self) {
        self.bits |= BIT_REPLAYED;
    }

    fn is_synthetic(&self) -> bool {
        (self.bits & BIT_SYNTHETIC) != 0
    }

    fn has_group_article(&self) -> bool {
        (self.bits & BIT_HAS_GROUP_ARTICLE) != 0
    }

    fn is_forgotten(&self) -> bool {
        (self.bits & BIT_FORGOTTEN) != 0
    }

    fn is_orphan_sparse(&self) -> bool {
        self.state == 0
            && self.first_child == NONE_IDX
            && !self.has_group_article()
    }
}

struct FlushCounts {
    sparse_inserted: usize,
    rows_updated: usize,
    orphans_deleted: usize,
}

struct Graph {
    nodes: Vec<MemNode>,
    mid_arena: String,
    refs_pool: Vec<i64>,
    hash_first: HashMap<i64, u32>,
    hash_extra: HashMap<i64, Vec<u32>>,
    stack: Vec<u32>,
    next_aid: i64,
}

impl Graph {
    fn with_capacity(row_hint: usize, next_aid: i64) -> Self {
        Self {
            nodes: Vec::with_capacity(row_hint),
            mid_arena: String::with_capacity(row_hint * 36),
            refs_pool: Vec::with_capacity(row_hint * 2),
            hash_first: HashMap::with_capacity(row_hint),
            hash_extra: HashMap::new(),
            stack: Vec::with_capacity(128),
            next_aid,
        }
    }

    fn push_row(
        &mut self,
        row: &RethreadArticleRow<'_>,
        has_mem: bool,
    ) {
        let idx = self.nodes.len() as u32;
        let mut bits = 0u8;
        if row.subject.is_some_and(is_reply_subject) {
            bits |= BIT_REPLY_SUBJ;
        }
        if row.state == 1 && (row.xflags & XFLAG_FORGOTTEN) != 0 {
            bits |= BIT_FORGOTTEN;
        }
        if has_mem {
            bits |= BIT_HAS_GROUP_ARTICLE;
        }

        let mid_start = self.mid_arena.len() as u32;
        let mid_len = row.mid.len() as u32;
        self.mid_arena.push_str(row.mid);

        let refs_start = self.refs_pool.len() as u32;
        let decoded = decode_refs_hashes(row.refs_blob);
        let refs_len = decoded.len() as u32;
        self.refs_pool.extend_from_slice(&decoded);

        let old_fl_u16 = (row.old_flags & 0xffff) as u16;
        self.nodes.push(MemNode {
            aid: row.aid,
            mid_h: row.mid_h,
            date: row.date.unwrap_or(0),
            subj_h: row.subj_h.unwrap_or(0),
            old_parent: row.old_parent.unwrap_or(0),
            old_root: row.old_root.unwrap_or(0),
            mid_start,
            mid_len,
            refs_start,
            refs_len,
            parent: NONE_IDX,
            root: idx,
            first_child: NONE_IDX,
            next_sibling: NONE_IDX,
            prev_sibling: NONE_IDX,
            old_flags: old_fl_u16,
            flags: old_fl_u16 & (THREAD_FLAG_REFS_MALFORMED as u16),
            state: row.state.clamp(-128, 127) as i8,
            bits,
            has_date: row.date.is_some(),
            has_subj_h: row.subj_h.is_some(),
        });
        self.insert_hash(row.mid_h, idx);
    }

    fn mid_str(&self, idx: u32) -> &str {
        let n = &self.nodes[idx as usize];
        let s = n.mid_start as usize;
        &self.mid_arena[s..s + n.mid_len as usize]
    }

    fn refs_slice(&self, idx: u32) -> &[i64] {
        let n = &self.nodes[idx as usize];
        let s = n.refs_start as usize;
        &self.refs_pool[s..s + n.refs_len as usize]
    }

    fn insert_hash(&mut self, mh: i64, idx: u32) {
        if let Some(&first) = self.hash_first.get(&mh) {
            self.hash_extra
                .entry(mh)
                .or_insert_with(|| vec![first])
                .push(idx);
        } else {
            self.hash_first.insert(mh, idx);
        }
    }

    fn has_real_for_hash(&self, mh: i64) -> bool {
        if let Some(extra) = self.hash_extra.get(&mh) {
            extra.iter().any(|&ni| self.nodes[ni as usize].state > 0)
        } else if let Some(&ni) = self.hash_first.get(&mh) {
            self.nodes[ni as usize].state > 0
        } else {
            false
        }
    }

    fn resolve_or_create_sparse(&mut self, mh: i64) -> u32 {
        if let Some(extra) = self.hash_extra.get(&mh)
            && !extra.is_empty()
        {
            // Deterministic tie-break on synthetic 64-bit collision:
            // prefer real message, then smallest mid.
            let mut best = extra[0];
            for &idx in &extra[1..] {
                let a = &self.nodes[idx as usize];
                let b = &self.nodes[best as usize];
                let a_key = (a.state == 0, self.mid_str(idx));
                let b_key = (b.state == 0, self.mid_str(best));
                if a_key < b_key {
                    best = idx;
                }
            }
            return best;
        }
        if let Some(&idx) = self.hash_first.get(&mh) {
            return idx;
        }
        let aid = self.next_aid;
        self.next_aid += 1;
        let idx = self.nodes.len() as u32;
        let mid =
            format!("unknown-{:016x}@sparse.nnus.invalid", mh as u64);
        let mid_start = self.mid_arena.len() as u32;
        let mid_len = mid.len() as u32;
        self.mid_arena.push_str(&mid);
        self.nodes.push(MemNode {
            aid,
            mid_h: mh,
            date: 0,
            subj_h: 0,
            old_parent: 0,
            old_root: 0,
            mid_start,
            mid_len,
            refs_start: 0,
            refs_len: 0,
            parent: NONE_IDX,
            root: idx,
            first_child: NONE_IDX,
            next_sibling: NONE_IDX,
            prev_sibling: NONE_IDX,
            old_flags: 0,
            flags: 0,
            state: 0,
            bits: BIT_SYNTHETIC,
            has_date: false,
            has_subj_h: false,
        });
        self.insert_hash(mh, idx);
        idx
    }

    fn link_parent(
        &mut self,
        child: u32,
        parent: u32,
        provisional: bool,
    ) -> bool {
        if self.nodes[child as usize].parent != NONE_IDX {
            return false;
        }
        let parent_root = self.nodes[parent as usize].root;
        if parent_root == child {
            self.nodes[child as usize].flags |=
                THREAD_FLAG_CYCLE_BROKEN as u16;
            return false;
        }
        self.nodes[child as usize].parent = parent;
        if provisional {
            self.nodes[child as usize].flags |=
                THREAD_FLAG_PROVISIONAL_PARENT as u16;
        }
        let old_head = self.nodes[parent as usize].first_child;
        self.nodes[child as usize].prev_sibling = NONE_IDX;
        self.nodes[child as usize].next_sibling = old_head;
        if old_head != NONE_IDX {
            self.nodes[old_head as usize].prev_sibling = child;
        }
        self.nodes[parent as usize].first_child = child;

        // Update root across child's entire subtree (I1/I2).
        self.stack.clear();
        self.stack.push(child);
        while let Some(u) = self.stack.pop() {
            self.nodes[u as usize].root = parent_root;
            let mut ch = self.nodes[u as usize].first_child;
            while ch != NONE_IDX {
                self.stack.push(ch);
                ch = self.nodes[ch as usize].next_sibling;
            }
        }
        true
    }

    fn unlink_parent(&mut self, child: u32) {
        let prev_par = self.nodes[child as usize].parent;
        if prev_par != NONE_IDX {
            let prev_sib = self.nodes[child as usize].prev_sibling;
            let next_sib = self.nodes[child as usize].next_sibling;
            if prev_sib != NONE_IDX {
                self.nodes[prev_sib as usize].next_sibling = next_sib;
            } else {
                self.nodes[prev_par as usize].first_child = next_sib;
            }
            if next_sib != NONE_IDX {
                self.nodes[next_sib as usize].prev_sibling = prev_sib;
            }
            self.nodes[child as usize].parent = NONE_IDX;
            self.nodes[child as usize].prev_sibling = NONE_IDX;
            self.nodes[child as usize].next_sibling = NONE_IDX;
        }
        self.stack.clear();
        self.stack.push(child);
        while let Some(u) = self.stack.pop() {
            self.nodes[u as usize].root = child;
            let mut ch = self.nodes[u as usize].first_child;
            while ch != NONE_IDX {
                self.stack.push(ch);
                ch = self.nodes[ch as usize].next_sibling;
            }
        }
    }

    fn is_in_subtree(&self, cand: u32, ancestor: u32) -> bool {
        let mut cur = cand;
        while cur != NONE_IDX {
            if cur == ancestor {
                return true;
            }
            cur = self.nodes[cur as usize].parent;
        }
        false
    }

    fn sorted_replay_order(
        &self,
        in_scope: Option<&HashSet<u32>>,
    ) -> Vec<u32> {
        let mut order: Vec<u32> = (0..self.nodes.len() as u32)
            .filter(|&i| {
                self.nodes[i as usize].state > 0
                    && in_scope.is_none_or(|s| s.contains(&i))
            })
            .collect();
        order.sort_unstable_by(|&a, &b| {
            let na = &self.nodes[a as usize];
            let nb = &self.nodes[b as usize];
            (na.date, self.mid_str(a))
                .cmp(&(nb.date, self.mid_str(b)))
        });
        order
    }

    fn replay_all(
        &mut self,
        replay_order: &[u32],
        aid_groups: &GroupMap,
        group_params: &HashMap<i64, bool>,
        mut endpoint_missing: Option<&mut HashSet<i64>>,
    ) {
        let mut subj_index: HashMap<(i64, i64), Vec<(i64, u32)>> =
            HashMap::new();
        let mut ref_nodes: Vec<u32> = Vec::with_capacity(64);
        let mut refs_scratch: Vec<i64> = Vec::with_capacity(64);

        for &idx in replay_order {
            self.nodes[idx as usize].set_replayed();
            refs_scratch.clear();
            refs_scratch.extend_from_slice(self.refs_slice(idx));

            if let Some(ref mut ep) = endpoint_missing
                && let (Some(&first_h), Some(&last_h)) =
                    (refs_scratch.first(), refs_scratch.last())
            {
                for h in [first_h, last_h] {
                    if !self.has_real_for_hash(h) {
                        ep.insert(h);
                    }
                }
            }

            ref_nodes.clear();
            for &rh in &refs_scratch {
                let ra = self.resolve_or_create_sparse(rh);
                if ra != idx {
                    ref_nodes.push(ra);
                }
            }

            self.replay_attach_refs(idx, &ref_nodes);
            if ref_nodes.is_empty() {
                self.replay_subject_fallback(
                    idx,
                    aid_groups,
                    group_params,
                    &subj_index,
                );
            }
            if refs_scratch.is_empty()
                && self.nodes[idx as usize].has_subj_h
                && self.nodes[idx as usize].has_date
            {
                let sh = self.nodes[idx as usize].subj_h;
                let dt = self.nodes[idx as usize].date;
                let aid = self.nodes[idx as usize].aid;
                aid_groups.for_each(aid, |gid| {
                    subj_index
                        .entry((gid, sh))
                        .or_default()
                        .push((dt, idx));
                });
            }
            self.replay_check_refs_consistency(idx, &refs_scratch);
        }
    }

    fn replay_attach_refs(&mut self, idx: u32, ref_nodes: &[u32]) {
        for pair in ref_nodes.windows(2) {
            let (par_i, child_i) = (pair[0], pair[1]);
            let child = &self.nodes[child_i as usize];
            let provisional =
                !child.is_replayed() || child.is_forgotten();
            let _ = self.link_parent(child_i, par_i, provisional);
        }

        let cur_par = self.nodes[idx as usize].parent;
        let cur_tf = self.nodes[idx as usize].flags;
        if (cur_tf & (THREAD_FLAG_PROVISIONAL_PARENT as u16)) != 0
            && cur_par != NONE_IDX
        {
            let mut auth_par = None;
            for &cand in ref_nodes.iter().rev() {
                if !self.is_in_subtree(cand, idx) {
                    auth_par = Some(cand);
                    break;
                }
                self.nodes[idx as usize].flags |=
                    THREAD_FLAG_CYCLE_BROKEN as u16;
            }
            if let Some(target) = auth_par {
                self.nodes[idx as usize].flags &=
                    !(THREAD_FLAG_PROVISIONAL_PARENT as u16);
                if target != cur_par {
                    self.unlink_parent(idx);
                    let _ = self.link_parent(idx, target, false);
                }
            }
        } else if cur_par == NONE_IDX {
            for &cand in ref_nodes.iter().rev() {
                if self.link_parent(idx, cand, false) {
                    break;
                }
            }
        }
    }

    fn replay_subject_fallback(
        &mut self,
        idx: u32,
        aid_groups: &GroupMap,
        group_params: &HashMap<i64, bool>,
        subj_index: &HashMap<(i64, i64), Vec<(i64, u32)>>,
    ) {
        let node = &self.nodes[idx as usize];
        if node.parent != NONE_IDX
            || !node.is_reply_subj()
            || !node.has_subj_h
            || !node.has_date
        {
            return;
        }
        let (sh, dt, aid) = (node.subj_h, node.date, node.aid);
        let min_dt = dt.saturating_sub(SUBJECT_FALLBACK_WINDOW_SECS);
        let mut best: Option<(i64, u32)> = None;
        aid_groups.for_each(aid, |gid| {
            if !group_params.get(&gid).copied().unwrap_or(true) {
                return;
            }
            let Some(entries) = subj_index.get(&(gid, sh)) else {
                return;
            };
            for &(ed, eidx) in entries.iter().rev() {
                if ed >= dt {
                    continue;
                }
                if ed < min_dt {
                    break;
                }
                if eidx == idx {
                    continue;
                }
                let better = match best {
                    None => true,
                    Some((bd, bidx)) => {
                        (ed, self.mid_str(eidx))
                            > (bd, self.mid_str(bidx))
                    }
                };
                if better {
                    best = Some((ed, eidx));
                }
                break;
            }
        });
        if let Some((_, par_idx)) = best
            && self.link_parent(idx, par_idx, false)
        {
            self.nodes[idx as usize].flags |=
                THREAD_FLAG_SUBJECT_FALLBACK as u16;
        }
    }

    fn replay_check_refs_consistency(
        &mut self,
        idx: u32,
        refs_scratch: &[i64],
    ) {
        if refs_scratch.is_empty() {
            return;
        }
        let par_idx = self.nodes[idx as usize].parent;
        if par_idx == NONE_IDX
            || !self.nodes[par_idx as usize].is_replayed()
        {
            return;
        }
        let par_refs = self.refs_slice(par_idx);
        if !par_refs.is_empty()
            && par_refs != &refs_scratch[..refs_scratch.len() - 1]
        {
            self.nodes[idx as usize].flags |=
                THREAD_FLAG_REFS_INCONSISTENT as u16;
        }
    }

    /// Iteratively peel multi-hop orphan sparse chains so a single
    /// pass leaves zero childless `state == 0` sparse rows behind.
    fn peel_orphan_sparse(&mut self) {
        let mut orphan_stack: Vec<u32> = (0..self.nodes.len())
            .filter(|&i| self.nodes[i].is_orphan_sparse())
            .map(|i| i as u32)
            .collect();
        while let Some(idx) = orphan_stack.pop() {
            let par = self.nodes[idx as usize].parent;
            if par != NONE_IDX {
                self.unlink_parent(idx);
                if self.nodes[par as usize].is_orphan_sparse() {
                    orphan_stack.push(par);
                }
            }
        }
    }

    fn flush_to_tx(
        &self,
        tx: &ThreadWriteTx<'_>,
    ) -> Result<FlushCounts, StoreError> {
        let mut counts = FlushCounts {
            sparse_inserted: 0,
            rows_updated: 0,
            orphans_deleted: 0,
        };
        for i in 0..self.nodes.len() {
            let n = &self.nodes[i];
            let orphan = n.is_orphan_sparse();
            if n.is_synthetic() {
                if orphan {
                    continue;
                }
                let par_aid = (n.parent != NONE_IDX)
                    .then(|| self.nodes[n.parent as usize].aid);
                let root_aid = self.nodes[n.root as usize].aid;
                tx.insert_synthetic_sparse(
                    n.aid,
                    n.mid_h,
                    i64::from(n.flags),
                    par_aid,
                    root_aid,
                    self.mid_str(i as u32),
                )?;
                counts.sparse_inserted += 1;
            } else if orphan {
                counts.orphans_deleted +=
                    tx.delete_orphan_sparse(n.aid)?;
            } else {
                let par_aid = (n.parent != NONE_IDX)
                    .then(|| self.nodes[n.parent as usize].aid);
                let root_aid = self.nodes[n.root as usize].aid;
                let old_par =
                    (n.old_parent != 0).then_some(n.old_parent);
                let old_rt = (n.old_root != 0).then_some(n.old_root);
                if par_aid != old_par
                    || Some(root_aid) != old_rt
                    || n.flags != n.old_flags
                {
                    tx.update_article_topology(
                        n.aid,
                        par_aid,
                        root_aid,
                        i64::from(n.flags),
                    )?;
                    counts.rows_updated += 1;
                }
            }
        }
        Ok(counts)
    }
}

/// Compact map from `aid` to active group IDs: stores the single
/// group inline for non-crossposted articles (~98.3%) and spills
/// only crossposted extras into `extra`.
struct GroupMap {
    first: HashMap<i64, i64>,
    extra: HashMap<i64, Vec<i64>>,
}

impl GroupMap {
    fn new() -> Self {
        Self {
            first: HashMap::new(),
            extra: HashMap::new(),
        }
    }

    fn insert(&mut self, aid: i64, gid: i64) {
        if let Some(&prev) = self.first.get(&aid) {
            if prev != gid {
                let v = self.extra.entry(aid).or_default();
                if !v.contains(&gid) {
                    v.push(gid);
                }
            }
        } else {
            self.first.insert(aid, gid);
        }
    }

    fn contains(&self, aid: i64, gid: i64) -> bool {
        if self.first.get(&aid) == Some(&gid) {
            return true;
        }
        self.extra.get(&aid).is_some_and(|v| v.contains(&gid))
    }

    fn for_each<F: FnMut(i64)>(&self, aid: i64, mut f: F) {
        if let Some(&first) = self.first.get(&aid) {
            f(first);
            if let Some(ex) = self.extra.get(&aid) {
                for &gid in ex {
                    f(gid);
                }
            }
        }
    }
}

/// Deterministically recompute thread topology in strict
/// `(COALESCE(date, 0), mid)` total order while preserving `aid`
/// (`nnusctl fsck --rethread`).
///
/// # Errors
///
/// Returns [`ThreadError`] if store execution fails or invariants
/// cannot be verified.
pub fn rethread(
    writer: &StoreWriter,
    group: Option<GroupId>,
) -> Result<RethreadReport, ThreadError> {
    let fid_opt = group.map(GroupId::get);
    Ok(writer
        .with_thread_tx(move |tx| rethread_in_tx(tx, fid_opt))?)
}

/// Deterministically re-stitch the single connected thread component
/// containing `aid` within `group` (`T t` /
/// `nnus-summary-rethread-current`), returning the number of updated
/// `article` rows.
///
/// Only loads articles belonging to roots/references/subjects
/// reachable from `aid`, keeping latency under a few milliseconds
/// even on 300k+ article groups.
///
/// # Errors
///
/// Returns [`ThreadError`] on store failure.
pub fn rethread_thread(
    writer: &StoreWriter,
    group: GroupId,
    aid: nnus_core::Aid,
) -> Result<usize, ThreadError> {
    let gid = group.get();
    let aid_val = aid.get();
    Ok(writer.with_thread_tx(move |tx| {
        rethread_thread_in_tx(tx, gid, aid_val)
    })?)
}

fn collect_component_aids(
    tx: &ThreadWriteTx<'_>,
    group_id: i64,
    epoch: i64,
    allow_subj_fb: bool,
    seed_root: i64,
    seed_subj_h: Option<i64>,
) -> Result<Vec<i64>, StoreError> {
    let mut seen_roots: HashSet<i64> = HashSet::new();
    let mut root_queue: Vec<i64> = vec![seed_root];

    if allow_subj_fb && let Some(sh) = seed_subj_h {
        root_queue
            .extend(tx.roots_with_subject_hash(group_id, epoch, sh)?);
    }

    let mut comp_aids: HashSet<i64> = HashSet::new();
    while let Some(r_id) = root_queue.pop() {
        if !seen_roots.insert(r_id) {
            continue;
        }
        if comp_aids.len() >= MAX_COMPONENT_NODES {
            break;
        }
        for item in tx.articles_in_root(r_id)? {
            if comp_aids.insert(item.aid) {
                for rh in
                    decode_refs_hashes(item.refs_blob.as_deref())
                {
                    for hr in tx.roots_by_mid_hash(rh)? {
                        if !seen_roots.contains(&hr) {
                            root_queue.push(hr);
                        }
                    }
                }
            }
        }
    }

    let mut ordered: Vec<i64> = comp_aids.into_iter().collect();
    ordered.sort_unstable();
    Ok(ordered)
}

fn rethread_thread_in_tx(
    tx: &ThreadWriteTx<'_>,
    group_id: i64,
    anchor_aid: i64,
) -> Result<usize, StoreError> {
    let Some((seed_root, seed_subj_h)) =
        tx.article_root_and_subj_h(anchor_aid)?
    else {
        return Ok(0);
    };

    let mut group_params: HashMap<i64, bool> = HashMap::new();
    let epoch = match tx.group_epoch_and_params(group_id)? {
        Some((ep, pol)) => {
            group_params.insert(
                group_id,
                group_allows_subject_fallback(pol.as_deref()),
            );
            ep
        }
        None => 0,
    };
    let allow_subj_fb =
        group_params.get(&group_id).copied().unwrap_or(true);

    let ordered_aids = collect_component_aids(
        tx,
        group_id,
        epoch,
        allow_subj_fb,
        seed_root,
        seed_subj_h,
    )?;
    if ordered_aids.is_empty() {
        return Ok(0);
    }

    let mut aid_groups = GroupMap::new();
    let mut has_mem_set: HashSet<i64> = HashSet::new();
    tx.for_each_article_membership(
        &ordered_aids,
        |aid, gid, is_active| {
            has_mem_set.insert(aid);
            if is_active {
                aid_groups.insert(aid, gid);
            }
        },
    )?;

    let max_aid = tx.max_aid().unwrap_or(0);
    let mut graph =
        Graph::with_capacity(ordered_aids.len(), max_aid + 1);
    tx.for_each_rethread_article_by_ids(&ordered_aids, |row| {
        graph.push_row(row, has_mem_set.contains(&row.aid));
    })?;

    let replay_order = graph.sorted_replay_order(None);
    graph.replay_all(&replay_order, &aid_groups, &group_params, None);
    graph.peel_orphan_sparse();
    let counts = graph.flush_to_tx(tx)?;
    Ok(counts.sparse_inserted
        + counts.rows_updated
        + counts.orphans_deleted)
}

fn expand_group_scope(
    nodes: &[MemNode],
    aid_groups: &GroupMap,
    gid: i64,
) -> HashSet<u32> {
    let mut aid_to_idx: HashMap<i64, u32> =
        HashMap::with_capacity(nodes.len());
    for (i, n) in nodes.iter().enumerate() {
        aid_to_idx.insert(n.aid, i as u32);
    }
    let mut by_root: HashMap<i64, Vec<u32>> = HashMap::new();
    let mut adj: Vec<Vec<u32>> = vec![Vec::new(); nodes.len()];
    for (i, n) in nodes.iter().enumerate() {
        let r = if n.old_root != 0 { n.old_root } else { n.aid };
        by_root.entry(r).or_default().push(i as u32);
        if n.old_parent != 0
            && let Some(&p_idx) = aid_to_idx.get(&n.old_parent)
        {
            adj[i].push(p_idx);
            adj[p_idx as usize].push(i as u32);
        }
    }
    let mut scope: HashSet<u32> = HashSet::new();
    let mut queue: Vec<u32> = Vec::new();
    for (i, n) in nodes.iter().enumerate() {
        if aid_groups.contains(n.aid, gid) && scope.insert(i as u32) {
            queue.push(i as u32);
        }
    }
    while let Some(u) = queue.pop() {
        let nu = &nodes[u as usize];
        let r = if nu.old_root != 0 {
            nu.old_root
        } else {
            nu.aid
        };
        if let Some(group) = by_root.get(&r) {
            for &v in group {
                if scope.insert(v) {
                    queue.push(v);
                }
            }
        }
        for &v in &adj[u as usize] {
            if scope.insert(v) {
                queue.push(v);
            }
        }
    }
    scope
}

fn preserve_out_of_scope_nodes(
    graph: &mut Graph,
    scope: &HashSet<u32>,
) {
    let mut aid_to_idx: HashMap<i64, u32> =
        HashMap::with_capacity(graph.nodes.len());
    for (i, n) in graph.nodes.iter().enumerate() {
        aid_to_idx.insert(n.aid, i as u32);
    }
    for i in 0..graph.nodes.len() as u32 {
        if scope.contains(&i) {
            continue;
        }
        graph.nodes[i as usize].flags =
            graph.nodes[i as usize].old_flags;
        let p_aid = graph.nodes[i as usize].old_parent;
        if p_aid != 0
            && let Some(&p_idx) = aid_to_idx.get(&p_aid)
            && !scope.contains(&p_idx)
        {
            let prov = (graph.nodes[i as usize].old_flags
                & (THREAD_FLAG_PROVISIONAL_PARENT as u16))
                != 0;
            let _ = graph.link_parent(i, p_idx, prov);
            graph.nodes[i as usize].flags =
                graph.nodes[i as usize].old_flags;
        }
        if graph.nodes[i as usize].state > 0 {
            graph.nodes[i as usize].set_replayed();
        }
    }
}

fn rethread_in_tx(
    tx: &ThreadWriteTx<'_>,
    group_filter: Option<i64>,
) -> Result<RethreadReport, StoreError> {
    let mut group_params: HashMap<i64, bool> = HashMap::new();
    tx.for_each_group_params(|gid, pol| {
        group_params.insert(gid, group_allows_subject_fallback(pol));
    })?;

    let mut aid_groups = GroupMap::new();
    let mut member_bm = RoaringBitmap::new();
    let mut member_hi: HashSet<i64> = HashSet::new();
    tx.for_each_active_group_article(|aid, gid| {
        if let Ok(a32) = u32::try_from(aid) {
            member_bm.insert(a32);
        } else {
            member_hi.insert(aid);
        }
        aid_groups.insert(aid, gid);
    })?;
    tx.for_each_distinct_member_aid(|aid| {
        if let Ok(a32) = u32::try_from(aid) {
            member_bm.insert(a32);
        } else {
            member_hi.insert(aid);
        }
    })?;

    let row_hint = tx.article_count().unwrap_or(0);
    let mut graph = Graph::with_capacity(row_hint, 1);
    let mut max_aid = 0i64;
    tx.for_each_rethread_article_all(|row| {
        max_aid = max_aid.max(row.aid);
        let has_mem = u32::try_from(row.aid).map_or_else(
            |_| member_hi.contains(&row.aid),
            |a| member_bm.contains(a),
        );
        graph.push_row(row, has_mem);
    })?;
    graph.next_aid = max_aid + 1;
    drop(member_bm);
    drop(member_hi);

    let in_scope_set = group_filter.map(|gid| {
        expand_group_scope(&graph.nodes, &aid_groups, gid)
    });
    let replay_order =
        graph.sorted_replay_order(in_scope_set.as_ref());
    if let Some(ref scope) = in_scope_set {
        preserve_out_of_scope_nodes(&mut graph, scope);
    }

    let mut endpoint_missing_hashes: HashSet<i64> = HashSet::new();
    graph.replay_all(
        &replay_order,
        &aid_groups,
        &group_params,
        Some(&mut endpoint_missing_hashes),
    );
    drop(aid_groups);
    drop(group_params);

    graph.peel_orphan_sparse();
    let counts = graph.flush_to_tx(tx)?;
    let invariants = verify_thread_invariants_in_tx(tx)?;

    Ok(RethreadReport {
        group_id: group_filter,
        replayed_messages: replay_order.len(),
        rows_updated: counts.rows_updated,
        sparse_inserted: counts.sparse_inserted,
        orphans_deleted: counts.orphans_deleted,
        endpoint_sparse: endpoint_missing_hashes.len(),
        invariants,
    })
}

/// Export canonical logical topology 4-tuples ordered by `mid` for
/// order-independence verification.
///
/// # Errors
///
/// Returns [`ThreadError::Store`] on query failure.
pub fn logical_topology_tuples(
    reader: &StoreReader,
) -> Result<Vec<LogicalTuple>, ThreadError> {
    let rows = reader.logical_topology_tuples()?;
    Ok(rows
        .into_iter()
        .map(|r| LogicalTuple {
            mid: r.mid,
            parent_mid: r.parent_mid,
            root_mid: r.root_mid,
            thread_flags: r.thread_flags,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stitch::{
        ReferredStitchItem, import_and_stitch_overviews,
        stitch_referred_articles,
    };
    use nnus_core::Aid;
    use nnus_store::{OverviewFields, OverviewRow, mid_hash};

    #[test]
    fn forgotten_inferred_parent_is_provisional_and_overrides()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-forgotten-prov-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let acct = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;

        // G (100) <- P (200) <- F (300, Forgotten)
        // <- C (400, refs=[G, F])
        let rows = vec![
            OverviewRow::from_fields(OverviewFields {
                group_name: "g.t",
                num: 1,
                subject: "Root".to_owned(),
                author: "A <a@ex>".to_owned(),
                date_raw: "Fri, 26 Dec 2026 01:00:00 +0000",
                mid_raw: "<g@ex>",
                refs_raw: "",
                bytes: Some(100),
                lines: Some(4),
            })
            .ok_or_else(|| "bad G".to_owned())?,
            OverviewRow::from_fields(OverviewFields {
                group_name: "g.t",
                num: 2,
                subject: "Re: Root".to_owned(),
                author: "B <b@ex>".to_owned(),
                date_raw: "Fri, 26 Dec 2026 02:00:00 +0000",
                mid_raw: "<p@ex>",
                refs_raw: "<g@ex>",
                bytes: Some(100),
                lines: Some(4),
            })
            .ok_or_else(|| "bad P".to_owned())?,
            OverviewRow::from_fields(OverviewFields {
                group_name: "g.t",
                num: 3,
                subject: "Re: Root".to_owned(),
                author: "C <c@ex>".to_owned(),
                date_raw: "Fri, 26 Dec 2026 03:00:00 +0000",
                mid_raw: "<f@ex>",
                refs_raw: "<g@ex> <p@ex>",
                bytes: Some(100),
                lines: Some(4),
            })
            .ok_or_else(|| "bad F".to_owned())?,
            OverviewRow::from_fields(OverviewFields {
                group_name: "g.t",
                num: 4,
                subject: "Re: Root".to_owned(),
                author: "D <d@ex>".to_owned(),
                date_raw: "Fri, 26 Dec 2026 04:00:00 +0000",
                mid_raw: "<c@ex>",
                refs_raw: "<g@ex> <f@ex>",
                bytes: Some(100),
                lines: Some(4),
            })
            .ok_or_else(|| "bad C".to_owned())?,
        ];
        let _ = import_and_stitch_overviews(&w, acct, rows)
            .map_err(|e| e.to_string())?;

        let (aid_g, aid_p, aid_f): (i64, i64, i64) = w
            .with_thread_tx(|tx| {
                let g = tx
                    .find_aid_by_mid(mid_hash("g@ex"), "g@ex")?
                    .ok_or_else(|| {
                        StoreError::NotFound("g@ex".to_owned())
                    })?;
                let p = tx
                    .find_aid_by_mid(mid_hash("p@ex"), "p@ex")?
                    .ok_or_else(|| {
                        StoreError::NotFound("p@ex".to_owned())
                    })?;
                let f = tx
                    .find_aid_by_mid(mid_hash("f@ex"), "f@ex")?
                    .ok_or_else(|| {
                        StoreError::NotFound("f@ex".to_owned())
                    })?;
                Ok((g, p, f))
            })
            .map_err(|e| e.to_string())?;
        w.forget_article_headers(vec![Aid::new(aid_f)])
            .map_err(|e| e.to_string())?;

        // Rethread: C links F -> G as provisional because F is
        // Forgotten.
        let rr = rethread(&w, None).map_err(|e| e.to_string())?;
        assert!(rr.invariants.ok);
        let (f_par, f_tf): (Option<i64>, i64) = w
            .with_thread_tx(move |tx| {
                tx.article_parent_and_flags(aid_f)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(f_par, Some(aid_g));
        assert_ne!(f_tf & THREAD_FLAG_PROVISIONAL_PARENT, 0);

        // Restoring F overrides its provisional parent G with P.
        let sr = stitch_referred_articles(
            &w,
            &[ReferredStitchItem {
                aid: Aid::new(aid_f),
                ref_mids: vec!["g@ex".to_owned(), "p@ex".to_owned()],
                refs_malformed: false,
            }],
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(sr.provisional_overrides, 1);

        let (f_par2, f_tf2): (Option<i64>, i64) = w
            .with_thread_tx(move |tx| {
                tx.article_parent_and_flags(aid_f)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(f_par2, Some(aid_p));
        assert_eq!(f_tf2 & THREAD_FLAG_PROVISIONAL_PARENT, 0);

        w.shutdown().map_err(|e| e.to_string())?;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
