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
use nnus_store::{StoreError, StoreWriter, is_reply_subject};
use roaring::RoaringBitmap;
use rusqlite::{Connection, Transaction};
use serde::Serialize;

use crate::ThreadError;
use crate::flags::{
    SUBJECT_FALLBACK_WINDOW_SECS, THREAD_FLAG_CYCLE_BROKEN,
    THREAD_FLAG_PROVISIONAL_PARENT, THREAD_FLAG_REFS_INCONSISTENT,
    THREAD_FLAG_REFS_MALFORMED, THREAD_FLAG_SUBJECT_FALLBACK,
    decode_refs_hashes, group_allows_subject_fallback,
};
use crate::stitch::{InvariantReport, verify_thread_invariants};

const NONE_IDX: u32 = u32::MAX;
const BIT_REPLY_SUBJ: u8 = 1 << 0;
const BIT_REPLAYED: u8 = 1 << 1;
const BIT_SYNTHETIC: u8 = 1 << 2;
const BIT_HAS_GROUP_ARTICLE: u8 = 1 << 3;
const BIT_FORGOTTEN: u8 = 1 << 4;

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
/// Returns [`ThreadError`] if SQLite execution fails or invariants
/// cannot be verified.
pub fn rethread(
    writer: &StoreWriter,
    group: Option<GroupId>,
) -> Result<RethreadReport, ThreadError> {
    let fid_opt = group.map(GroupId::get);
    let report = writer
        .with_write_tx(move |tx| rethread_in_tx(tx, fid_opt))?;
    Ok(report)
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
/// Returns [`ThreadError`] on SQLite failure.
pub fn rethread_thread(
    writer: &StoreWriter,
    group: GroupId,
    aid: nnus_core::Aid,
) -> Result<usize, ThreadError> {
    let gid = group.get();
    let aid_val = aid.get();
    let updated = writer.with_write_tx(move |tx| {
        rethread_thread_in_tx(tx, gid, aid_val)
    })?;
    Ok(updated)
}

fn rethread_thread_in_tx(
    tx: &Transaction<'_>,
    group_id: i64,
    anchor_aid: i64,
) -> Result<usize, StoreError> {
    use rusqlite::OptionalExtension;

    let seed: Option<(i64, Option<i64>)> = tx
        .query_row(
            concat!(
                "SELECT COALESCE(root, id), subj_h ",
                "FROM article WHERE id = ?1"
            ),
            [anchor_aid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((seed_root, seed_subj_h)) = seed else {
        return Ok(0);
    };

    let mut group_params: HashMap<i64, bool> = HashMap::new();
    let epoch: i64 = tx
        .query_row(
            "SELECT epoch, params FROM group_info WHERE id = ?1",
            [group_id],
            |r| {
                let ep: i64 = r.get(0)?;
                let pol: Option<String> = r.get(1)?;
                group_params.insert(
                    group_id,
                    group_allows_subject_fallback(pol.as_deref()),
                );
                Ok(ep)
            },
        )
        .optional()?
        .unwrap_or(0);
    let allow_subj_fb =
        group_params.get(&group_id).copied().unwrap_or(true);

    // Collect closed set of connected roots (bounded for safety).
    const MAX_COMPONENT_NODES: usize = 8_192;
    let mut seen_roots: HashSet<i64> = HashSet::new();
    let mut root_queue: Vec<i64> = vec![seed_root];

    if allow_subj_fb && let Some(sh) = seed_subj_h {
        let mut stmt = tx.prepare_cached(concat!(
            "SELECT DISTINCT COALESCE(a.root, a.id) ",
            "FROM group_article ga ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND ga.epoch = ?2 ",
            "AND a.subj_h = ?3 AND a.refs IS NULL"
        ))?;
        let rows = stmt.query_map((group_id, epoch, sh), |r| {
            r.get::<_, i64>(0)
        })?;
        for r in rows {
            root_queue.push(r?);
        }
    }

    let mut comp_aids: HashSet<i64> = HashSet::new();
    let mut sel_root = tx.prepare_cached(
        "SELECT id, refs FROM article WHERE root = ?1 OR id = ?1",
    )?;
    let mut sel_by_hash = tx.prepare_cached(
        "SELECT COALESCE(root, id) FROM article WHERE mid_h = ?1",
    )?;

    while let Some(r_id) = root_queue.pop() {
        if !seen_roots.insert(r_id) {
            continue;
        }
        if comp_aids.len() >= MAX_COMPONENT_NODES {
            break;
        }
        let rows = sel_root.query_map([r_id], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<Vec<u8>>>(1)?))
        })?;
        for row in rows {
            let (id, refs_blob) = row?;
            if comp_aids.insert(id) {
                for rh in decode_refs_hashes(refs_blob.as_deref()) {
                    let hits = sel_by_hash
                        .query_map([rh], |r| r.get::<_, i64>(0))?;
                    for h in hits {
                        let hr = h?;
                        if !seen_roots.contains(&hr) {
                            root_queue.push(hr);
                        }
                    }
                }
            }
        }
    }
    drop(sel_root);
    drop(sel_by_hash);

    if comp_aids.is_empty() {
        return Ok(0);
    }

    let mut ordered_aids: Vec<i64> = comp_aids.into_iter().collect();
    ordered_aids.sort_unstable();

    let mut aid_groups = GroupMap::new();
    let mut has_mem_set: HashSet<i64> = HashSet::new();
    {
        let mut sel_ga = tx.prepare_cached(concat!(
            "SELECT ga.grp, (g.epoch = ga.epoch) ",
            "FROM group_article ga ",
            "JOIN group_info g ON g.id = ga.grp ",
            "WHERE ga.aid = ?1"
        ))?;
        for &aid in &ordered_aids {
            let rows = sel_ga.query_map([aid], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?;
            for r in rows {
                let (gid, is_active) = r?;
                has_mem_set.insert(aid);
                if is_active != 0 {
                    aid_groups.insert(aid, gid);
                }
            }
        }
    }

    let max_aid: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(id), 0) FROM article",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let mut nodes: Vec<MemNode> =
        Vec::with_capacity(ordered_aids.len());
    let mut mid_arena =
        String::with_capacity(ordered_aids.len() * 36);
    let mut refs_pool: Vec<i64> =
        Vec::with_capacity(ordered_aids.len() * 2);
    let mut hash_first: HashMap<i64, u32> =
        HashMap::with_capacity(ordered_aids.len());
    let mut hash_extra: HashMap<i64, Vec<u32>> = HashMap::new();

    {
        let mut sel = tx.prepare_cached(concat!(
            "SELECT id, mid_h, state, xflags, date, subj_h, mid, ",
            "subject, refs, parent, root, thread_flags ",
            "FROM article WHERE id = ?1"
        ))?;
        for &aid in &ordered_aids {
            let row = sel
                .query_row([aid], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, Option<i64>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, Option<Vec<u8>>>(8)?,
                        r.get::<_, Option<i64>>(9)?,
                        r.get::<_, Option<i64>>(10)?,
                        r.get::<_, i64>(11)?,
                    ))
                })
                .optional()?;
            let Some((
                id,
                mid_h,
                state,
                xflags,
                date,
                subj_h,
                mid,
                subject,
                refs_blob,
                old_parent,
                old_root,
                old_flags,
            )) = row
            else {
                continue;
            };
            let idx = nodes.len() as u32;
            let mut bits = 0u8;
            if subject.as_deref().is_some_and(is_reply_subject) {
                bits |= BIT_REPLY_SUBJ;
            }
            if state == 1 && (xflags & (1 << 2)) != 0 {
                bits |= BIT_FORGOTTEN;
            }
            if has_mem_set.contains(&id) {
                bits |= BIT_HAS_GROUP_ARTICLE;
            }
            let mid_start = mid_arena.len() as u32;
            let mid_len = mid.len() as u32;
            mid_arena.push_str(&mid);
            let refs_start = refs_pool.len() as u32;
            let decoded = decode_refs_hashes(refs_blob.as_deref());
            let refs_len = decoded.len() as u32;
            refs_pool.extend_from_slice(&decoded);
            let old_fl_u16 = (old_flags & 0xffff) as u16;
            nodes.push(MemNode {
                aid: id,
                mid_h,
                date: date.unwrap_or(0),
                subj_h: subj_h.unwrap_or(0),
                old_parent: old_parent.unwrap_or(0),
                old_root: old_root.unwrap_or(0),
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
                flags: old_fl_u16
                    & (THREAD_FLAG_REFS_MALFORMED as u16),
                state: state.clamp(-128, 127) as i8,
                bits,
                has_date: date.is_some(),
                has_subj_h: subj_h.is_some(),
            });
            if let Some(&first) = hash_first.get(&mid_h) {
                hash_extra
                    .entry(mid_h)
                    .or_insert_with(|| vec![first])
                    .push(idx);
            } else {
                hash_first.insert(mid_h, idx);
            }
        }
    }

    let mut replay_order: Vec<u32> = (0..nodes.len() as u32)
        .filter(|&i| nodes[i as usize].state > 0)
        .collect();
    replay_order.sort_unstable_by(|&a, &b| {
        let na = &nodes[a as usize];
        let nb = &nodes[b as usize];
        let ma = &mid_arena[na.mid_start as usize
            ..(na.mid_start + na.mid_len) as usize];
        let mb = &mid_arena[nb.mid_start as usize
            ..(nb.mid_start + nb.mid_len) as usize];
        (na.date, ma).cmp(&(nb.date, mb))
    });

    let mut graph = Graph {
        nodes,
        mid_arena,
        refs_pool,
        hash_first,
        hash_extra,
        stack: Vec::with_capacity(64),
        next_aid: max_aid + 1,
    };

    let mut subj_index: HashMap<(i64, i64), Vec<(i64, u32)>> =
        HashMap::new();
    let mut ref_nodes: Vec<u32> = Vec::with_capacity(64);
    let mut refs_scratch: Vec<i64> = Vec::with_capacity(64);

    for &idx in &replay_order {
        graph.nodes[idx as usize].set_replayed();
        refs_scratch.clear();
        refs_scratch.extend_from_slice(graph.refs_slice(idx));
        ref_nodes.clear();
        for &rh in &refs_scratch {
            let ra = graph.resolve_or_create_sparse(rh);
            if ra != idx {
                ref_nodes.push(ra);
            }
        }
        for pair in ref_nodes.windows(2) {
            let par_i = pair[0];
            let child_i = pair[1];
            let child = &graph.nodes[child_i as usize];
            let provisional =
                !child.is_replayed() || child.is_forgotten();
            let _ = graph.link_parent(child_i, par_i, provisional);
        }
        let cur_par = graph.nodes[idx as usize].parent;
        let cur_tf = graph.nodes[idx as usize].flags;
        if (cur_tf & (THREAD_FLAG_PROVISIONAL_PARENT as u16)) != 0
            && cur_par != NONE_IDX
        {
            let mut auth_par = None;
            for &cand in ref_nodes.iter().rev() {
                if !graph.is_in_subtree(cand, idx) {
                    auth_par = Some(cand);
                    break;
                }
                graph.nodes[idx as usize].flags |=
                    THREAD_FLAG_CYCLE_BROKEN as u16;
            }
            if let Some(target) = auth_par {
                graph.nodes[idx as usize].flags &=
                    !(THREAD_FLAG_PROVISIONAL_PARENT as u16);
                if target != cur_par {
                    graph.unlink_parent(idx);
                    let _ = graph.link_parent(idx, target, false);
                }
            }
        } else if cur_par == NONE_IDX {
            for &cand in ref_nodes.iter().rev() {
                if graph.link_parent(idx, cand, false) {
                    break;
                }
            }
        }
        if ref_nodes.is_empty()
            && graph.nodes[idx as usize].parent == NONE_IDX
            && graph.nodes[idx as usize].is_reply_subj()
            && graph.nodes[idx as usize].has_subj_h
            && graph.nodes[idx as usize].has_date
        {
            let sh = graph.nodes[idx as usize].subj_h;
            let dt = graph.nodes[idx as usize].date;
            let aid = graph.nodes[idx as usize].aid;
            let min_dt =
                dt.saturating_sub(SUBJECT_FALLBACK_WINDOW_SECS);
            let mut best: Option<(i64, u32)> = None;
            aid_groups.for_each(aid, |gid| {
                if !group_params.get(&gid).copied().unwrap_or(true) {
                    return;
                }
                if let Some(entries) = subj_index.get(&(gid, sh)) {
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
                                (ed, graph.mid_str(eidx))
                                    > (bd, graph.mid_str(bidx))
                            }
                        };
                        if better {
                            best = Some((ed, eidx));
                        }
                        break;
                    }
                }
            });
            if let Some((_, par_idx)) = best
                && graph.link_parent(idx, par_idx, false)
            {
                graph.nodes[idx as usize].flags |=
                    THREAD_FLAG_SUBJECT_FALLBACK as u16;
            }
        }
        if refs_scratch.is_empty()
            && graph.nodes[idx as usize].has_subj_h
            && graph.nodes[idx as usize].has_date
        {
            let sh = graph.nodes[idx as usize].subj_h;
            let dt = graph.nodes[idx as usize].date;
            let aid = graph.nodes[idx as usize].aid;
            aid_groups.for_each(aid, |gid| {
                subj_index
                    .entry((gid, sh))
                    .or_default()
                    .push((dt, idx));
            });
        }
        if !refs_scratch.is_empty() {
            let par_idx = graph.nodes[idx as usize].parent;
            if par_idx != NONE_IDX
                && graph.nodes[par_idx as usize].is_replayed()
            {
                let par_refs = graph.refs_slice(par_idx);
                if !par_refs.is_empty() {
                    let expected =
                        &refs_scratch[..refs_scratch.len() - 1];
                    if par_refs != expected {
                        graph.nodes[idx as usize].flags |=
                            THREAD_FLAG_REFS_INCONSISTENT as u16;
                    }
                }
            }
        }
    }

    let mut orphan_stack: Vec<u32> = Vec::new();
    for i in 0..graph.nodes.len() {
        let n = &graph.nodes[i];
        if n.state == 0
            && n.first_child == NONE_IDX
            && !n.has_group_article()
        {
            orphan_stack.push(i as u32);
        }
    }
    while let Some(idx) = orphan_stack.pop() {
        let par = graph.nodes[idx as usize].parent;
        if par != NONE_IDX {
            graph.unlink_parent(idx);
            let pn = &graph.nodes[par as usize];
            if pn.state == 0
                && pn.first_child == NONE_IDX
                && !pn.has_group_article()
            {
                orphan_stack.push(par);
            }
        }
    }

    let mut rows_updated = 0usize;
    let mut ins_ph = tx.prepare_cached(concat!(
        "INSERT INTO article(",
        "id, mid_h, state, xflags, thread_flags, ",
        "parent, root, mid",
        ") VALUES (?1, ?2, 0, 0, ?3, ?4, ?5, ?6)"
    ))?;
    let mut upd_msg = tx.prepare_cached(concat!(
        "UPDATE article ",
        "SET parent = ?1, root = ?2, thread_flags = ?3 ",
        "WHERE id = ?4"
    ))?;
    let mut del_ph = tx.prepare_cached(
        "DELETE FROM article WHERE id = ?1 AND state = ?2",
    )?;

    for i in 0..graph.nodes.len() {
        let n = &graph.nodes[i];
        let is_orphan_sparse = n.state == 0
            && n.first_child == NONE_IDX
            && !n.has_group_article();
        if n.is_synthetic() {
            if is_orphan_sparse {
                continue;
            }
            let par_aid = (n.parent != NONE_IDX)
                .then(|| graph.nodes[n.parent as usize].aid);
            let root_aid = graph.nodes[n.root as usize].aid;
            let mid = graph.mid_str(i as u32);
            ins_ph.execute((
                n.aid,
                n.mid_h,
                i64::from(n.flags),
                par_aid,
                root_aid,
                mid,
            ))?;
            rows_updated += 1;
        } else if is_orphan_sparse {
            rows_updated += del_ph.execute((
                n.aid,
                nnus_store::ArticleState::Sparse.as_i64(),
            ))?;
        } else {
            let par_aid = (n.parent != NONE_IDX)
                .then(|| graph.nodes[n.parent as usize].aid);
            let root_aid = graph.nodes[n.root as usize].aid;
            let old_par = (n.old_parent != 0).then_some(n.old_parent);
            let old_rt = (n.old_root != 0).then_some(n.old_root);
            if par_aid != old_par
                || Some(root_aid) != old_rt
                || n.flags != n.old_flags
            {
                upd_msg.execute((
                    par_aid,
                    root_aid,
                    i64::from(n.flags),
                    n.aid,
                ))?;
                rows_updated += 1;
            }
        }
    }
    Ok(rows_updated)
}

fn rethread_in_tx(
    tx: &Transaction<'_>,
    group_filter: Option<i64>,
) -> Result<RethreadReport, StoreError> {
    // 1. Load group subject_fallback policies and group_articles.
    let mut group_params: HashMap<i64, bool> = HashMap::new();
    {
        let mut stmt =
            tx.prepare("SELECT id, params FROM group_info")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        for row in rows {
            let (gid, pol) = row?;
            group_params.insert(
                gid,
                group_allows_subject_fallback(pol.as_deref()),
            );
        }
    }

    let mut aid_groups = GroupMap::new();
    let mut member_bm = RoaringBitmap::new();
    let mut member_hi: HashSet<i64> = HashSet::new();
    {
        let mut stmt = tx.prepare(concat!(
            "SELECT m.aid, m.grp FROM group_article m ",
            "JOIN group_info f ON f.id = m.grp AND f.epoch = m.epoch"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (aid, gid) = row?;
            if let Ok(a32) = u32::try_from(aid) {
                member_bm.insert(a32);
            } else {
                member_hi.insert(aid);
            }
            aid_groups.insert(aid, gid);
        }
    }

    // Also mark any aid that appears in any epoch's group_article so
    // orphan-sparse cleanup never drops a referenced aid.
    {
        let mut stmt =
            tx.prepare("SELECT DISTINCT aid FROM group_article")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        for r in rows {
            let aid = r?;
            if let Ok(a32) = u32::try_from(aid) {
                member_bm.insert(a32);
            } else {
                member_hi.insert(aid);
            }
        }
    }

    // 2. Load all message rows into compact flat arenas (zero
    //    per-node String/Vec heap allocations).
    let row_hint: usize = tx
        .query_row("SELECT COUNT(*) FROM article", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_or(0)
        .max(0) as usize;
    let mut nodes: Vec<MemNode> = Vec::with_capacity(row_hint);
    let mut mid_arena = String::with_capacity(row_hint * 36);
    let mut refs_pool: Vec<i64> = Vec::with_capacity(row_hint * 2);
    let mut hash_first: HashMap<i64, u32> =
        HashMap::with_capacity(row_hint);
    let mut hash_extra: HashMap<i64, Vec<u32>> = HashMap::new();
    let mut max_aid = 0i64;
    {
        let mut stmt = tx.prepare(concat!(
            "SELECT id, mid_h, state, xflags, date, subj_h, mid, ",
            "subject, refs, parent, root, thread_flags ",
            "FROM article ORDER BY id"
        ))?;
        let rows = stmt.query_map([], |r| {
            let aid: i64 = r.get(0)?;
            let mid_h: i64 = r.get(1)?;
            let state: i64 = r.get(2)?;
            let xflags: i64 = r.get(3)?;
            let date: Option<i64> = r.get(4)?;
            let subj_h: Option<i64> = r.get(5)?;
            let mid: String = r.get(6)?;
            let subject: Option<String> = r.get(7)?;
            let refs_blob: Option<Vec<u8>> = r.get(8)?;
            let old_parent: Option<i64> = r.get(9)?;
            let old_root: Option<i64> = r.get(10)?;
            let old_flags: i64 = r.get(11)?;
            Ok((
                aid, mid_h, state, xflags, date, subj_h, mid,
                subject, refs_blob, old_parent, old_root, old_flags,
            ))
        })?;

        for row in rows {
            let (
                aid,
                mid_h,
                state,
                xflags,
                date,
                subj_h,
                mid,
                subject,
                refs_blob,
                old_parent,
                old_root,
                old_flags,
            ) = row?;
            max_aid = max_aid.max(aid);
            let idx = nodes.len() as u32;
            let mut bits = 0u8;
            if subject.as_deref().is_some_and(is_reply_subject) {
                bits |= BIT_REPLY_SUBJ;
            }
            if state == 1 && (xflags & (1 << 2)) != 0 {
                bits |= BIT_FORGOTTEN;
            }
            let has_mem = u32::try_from(aid).map_or_else(
                |_| member_hi.contains(&aid),
                |a| member_bm.contains(a),
            );
            if has_mem {
                bits |= BIT_HAS_GROUP_ARTICLE;
            }
            let mid_start = mid_arena.len() as u32;
            let mid_len = mid.len() as u32;
            mid_arena.push_str(&mid);

            let refs_start = refs_pool.len() as u32;
            let decoded = decode_refs_hashes(refs_blob.as_deref());
            let refs_len = decoded.len() as u32;
            refs_pool.extend_from_slice(&decoded);

            let old_fl_u16 = (old_flags & 0xffff) as u16;
            nodes.push(MemNode {
                aid,
                mid_h,
                date: date.unwrap_or(0),
                subj_h: subj_h.unwrap_or(0),
                old_parent: old_parent.unwrap_or(0),
                old_root: old_root.unwrap_or(0),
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
                flags: old_fl_u16
                    & (THREAD_FLAG_REFS_MALFORMED as u16),
                state: state.clamp(-128, 127) as i8,
                bits,
                has_date: date.is_some(),
                has_subj_h: subj_h.is_some(),
            });
            if let Some(&first) = hash_first.get(&mid_h) {
                hash_extra
                    .entry(mid_h)
                    .or_insert_with(|| vec![first])
                    .push(idx);
            } else {
                hash_first.insert(mid_h, idx);
            }
        }
    }
    drop(member_bm);
    drop(member_hi);

    // Determine which nodes are in replay scope.  For single-group
    // rethread, expand the scope to full connected components
    // (sharing old_root or old_parent edges) intersecting the group
    // so cross-group children are never detached.
    let in_scope_set: Option<HashSet<u32>> =
        group_filter.map(|gid| {
            let mut aid_to_idx: HashMap<i64, u32> =
                HashMap::with_capacity(nodes.len());
            for (i, n) in nodes.iter().enumerate() {
                aid_to_idx.insert(n.aid, i as u32);
            }
            let mut by_root: HashMap<i64, Vec<u32>> = HashMap::new();
            let mut adj: Vec<Vec<u32>> =
                vec![Vec::new(); nodes.len()];
            for (i, n) in nodes.iter().enumerate() {
                let r =
                    if n.old_root != 0 { n.old_root } else { n.aid };
                by_root.entry(r).or_default().push(i as u32);
                if n.old_parent != 0
                    && let Some(&p_idx) =
                        aid_to_idx.get(&n.old_parent)
                {
                    adj[i].push(p_idx);
                    adj[p_idx as usize].push(i as u32);
                }
            }
            let mut scope: HashSet<u32> = HashSet::new();
            let mut queue: Vec<u32> = Vec::new();
            for (i, n) in nodes.iter().enumerate() {
                if aid_groups.contains(n.aid, gid)
                    && scope.insert(i as u32)
                {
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
        });

    let mut replay_order: Vec<u32> = (0..nodes.len() as u32)
        .filter(|&i| {
            if nodes[i as usize].state <= 0 {
                return false;
            }
            match in_scope_set {
                None => true,
                Some(ref scope) => scope.contains(&i),
            }
        })
        .collect();

    // Strict total order: (COALESCE(date, 0), mid) ascending.
    replay_order.sort_unstable_by(|&a, &b| {
        let na = &nodes[a as usize];
        let nb = &nodes[b as usize];
        let ma = &mid_arena[na.mid_start as usize
            ..(na.mid_start + na.mid_len) as usize];
        let mb = &mid_arena[nb.mid_start as usize
            ..(nb.mid_start + nb.mid_len) as usize];
        (na.date, ma).cmp(&(nb.date, mb))
    });

    let mut graph = Graph {
        nodes,
        mid_arena,
        refs_pool,
        hash_first,
        hash_extra,
        stack: Vec::with_capacity(128),
        next_aid: max_aid + 1,
    };

    if let Some(ref scope) = in_scope_set {
        let mut aid_to_idx: HashMap<i64, u32> =
            HashMap::with_capacity(graph.nodes.len());
        for (i, n) in graph.nodes.iter().enumerate() {
            aid_to_idx.insert(n.aid, i as u32);
        }
        // Keep links and flags for out-of-scope nodes intact.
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

    // Track endpoint sparse (toks[0] and toks[last]) for baseline
    // parity diagnostics alongside full JWZ sparse.
    let mut endpoint_missing_hashes: HashSet<i64> = HashSet::new();

    // Per-(group_id, subj_h) index of already-replayed refs-empty
    // messages: Vec<(date, node_idx)>.
    let mut subj_index: HashMap<(i64, i64), Vec<(i64, u32)>> =
        HashMap::new();

    // 3. Replay all real messages in strict total order.
    let mut ref_nodes: Vec<u32> = Vec::with_capacity(64);
    let mut refs_scratch: Vec<i64> = Vec::with_capacity(64);
    for &idx in &replay_order {
        graph.nodes[idx as usize].set_replayed();
        refs_scratch.clear();
        refs_scratch.extend_from_slice(graph.refs_slice(idx));

        // Step 1: resolve or create sparse for every ref hash.
        ref_nodes.clear();
        if let (Some(&first_h), Some(&last_h)) =
            (refs_scratch.first(), refs_scratch.last())
        {
            for h in [first_h, last_h] {
                if !graph.has_real_for_hash(h) {
                    endpoint_missing_hashes.insert(h);
                }
            }
        }
        for &rh in &refs_scratch {
            let ra = graph.resolve_or_create_sparse(rh);
            if ra != idx {
                ref_nodes.push(ra);
            }
        }

        // Step 2: chain completion with provisional flag on any node
        // lacking authoritative headers (sparse, forgotten rows, or
        // not-yet-replayed nodes).
        for pair in ref_nodes.windows(2) {
            let par_i = pair[0];
            let child_i = pair[1];
            let child = &graph.nodes[child_i as usize];
            let provisional =
                !child.is_replayed() || child.is_forgotten();
            let _ = graph.link_parent(child_i, par_i, provisional);
        }

        // Step 3: authoritative parent attachment + v1.2 override.
        let cur_par = graph.nodes[idx as usize].parent;
        let cur_tf = graph.nodes[idx as usize].flags;
        if (cur_tf & (THREAD_FLAG_PROVISIONAL_PARENT as u16)) != 0
            && cur_par != NONE_IDX
        {
            let mut auth_par = None;
            for &cand in ref_nodes.iter().rev() {
                if !graph.is_in_subtree(cand, idx) {
                    auth_par = Some(cand);
                    break;
                }
                graph.nodes[idx as usize].flags |=
                    THREAD_FLAG_CYCLE_BROKEN as u16;
            }
            if let Some(target) = auth_par {
                graph.nodes[idx as usize].flags &=
                    !(THREAD_FLAG_PROVISIONAL_PARENT as u16);
                if target != cur_par {
                    graph.unlink_parent(idx);
                    let _ = graph.link_parent(idx, target, false);
                }
            }
        } else if cur_par == NONE_IDX {
            for &cand in ref_nodes.iter().rev() {
                if graph.link_parent(idx, cand, false) {
                    break;
                }
            }
        }

        // Step 4: bounded 30-day subject fallback.
        if ref_nodes.is_empty()
            && graph.nodes[idx as usize].parent == NONE_IDX
            && graph.nodes[idx as usize].is_reply_subj()
            && graph.nodes[idx as usize].has_subj_h
            && graph.nodes[idx as usize].has_date
        {
            let sh = graph.nodes[idx as usize].subj_h;
            let dt = graph.nodes[idx as usize].date;
            let aid = graph.nodes[idx as usize].aid;
            let min_dt =
                dt.saturating_sub(SUBJECT_FALLBACK_WINDOW_SECS);
            let mut best: Option<(i64, u32)> = None;
            aid_groups.for_each(aid, |gid| {
                if !group_params.get(&gid).copied().unwrap_or(true) {
                    return;
                }
                if let Some(entries) = subj_index.get(&(gid, sh)) {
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
                                (ed, graph.mid_str(eidx))
                                    > (bd, graph.mid_str(bidx))
                            }
                        };
                        if better {
                            best = Some((ed, eidx));
                        }
                        break;
                    }
                }
            });
            if let Some((_, par_idx)) = best
                && graph.link_parent(idx, par_idx, false)
            {
                graph.nodes[idx as usize].flags |=
                    THREAD_FLAG_SUBJECT_FALLBACK as u16;
            }
        }

        // Register this node in subject index when refs are empty.
        if refs_scratch.is_empty()
            && graph.nodes[idx as usize].has_subj_h
            && graph.nodes[idx as usize].has_date
        {
            let sh = graph.nodes[idx as usize].subj_h;
            let dt = graph.nodes[idx as usize].date;
            let aid = graph.nodes[idx as usize].aid;
            aid_groups.for_each(aid, |gid| {
                subj_index
                    .entry((gid, sh))
                    .or_default()
                    .push((dt, idx));
            });
        }

        // Step 7: non-blocking References chain consistency check.
        if !refs_scratch.is_empty() {
            let par_idx = graph.nodes[idx as usize].parent;
            if par_idx != NONE_IDX
                && graph.nodes[par_idx as usize].is_replayed()
            {
                let par_refs = graph.refs_slice(par_idx);
                if !par_refs.is_empty() {
                    let expected =
                        &refs_scratch[..refs_scratch.len() - 1];
                    if par_refs != expected {
                        graph.nodes[idx as usize].flags |=
                            THREAD_FLAG_REFS_INCONSISTENT as u16;
                    }
                }
            }
        }
    }
    drop(subj_index);
    drop(aid_groups);
    drop(group_params);

    // 3b. Iteratively peel multi-hop orphan sparse chains
    //     (e.g., P1 <- P2 <- A after A detaches via provisional
    //     override) so a single pass leaves zero childless state=0
    //     sparse behind.
    let mut orphan_stack: Vec<u32> = Vec::new();
    for i in 0..graph.nodes.len() {
        let n = &graph.nodes[i];
        if n.state == 0
            && n.first_child == NONE_IDX
            && !n.has_group_article()
        {
            orphan_stack.push(i as u32);
        }
    }
    while let Some(idx) = orphan_stack.pop() {
        let par = graph.nodes[idx as usize].parent;
        if par != NONE_IDX {
            graph.unlink_parent(idx);
            let pn = &graph.nodes[par as usize];
            if pn.state == 0
                && pn.first_child == NONE_IDX
                && !pn.has_group_article()
            {
                orphan_stack.push(par);
            }
        }
    }

    // 4. Flush synthesized sparse, changed topology rows, and
    //    delete orphaned state=0 sparse.
    let mut sparse_inserted = 0usize;
    let mut rows_updated = 0usize;
    let mut orphans_deleted = 0usize;

    {
        let mut ins_ph = tx.prepare_cached(concat!(
            "INSERT INTO article(",
            "id, mid_h, state, xflags, thread_flags, ",
            "parent, root, mid",
            ") VALUES (?1, ?2, 0, 0, ?3, ?4, ?5, ?6)"
        ))?;
        let mut upd_msg = tx.prepare_cached(concat!(
            "UPDATE article ",
            "SET parent = ?1, root = ?2, thread_flags = ?3 ",
            "WHERE id = ?4"
        ))?;
        let mut del_ph = tx.prepare_cached(
            "DELETE FROM article WHERE id = ?1 AND state = ?2",
        )?;

        for i in 0..graph.nodes.len() {
            let n = &graph.nodes[i];
            let is_orphan_sparse = n.state == 0
                && n.first_child == NONE_IDX
                && !n.has_group_article();

            if n.is_synthetic() {
                if is_orphan_sparse {
                    continue;
                }
                let par_aid = (n.parent != NONE_IDX)
                    .then(|| graph.nodes[n.parent as usize].aid);
                let root_aid = graph.nodes[n.root as usize].aid;
                let mid = graph.mid_str(i as u32);
                ins_ph.execute((
                    n.aid,
                    n.mid_h,
                    i64::from(n.flags),
                    par_aid,
                    root_aid,
                    mid,
                ))?;
                sparse_inserted += 1;
            } else if is_orphan_sparse {
                orphans_deleted += del_ph.execute((
                    n.aid,
                    nnus_store::ArticleState::Sparse.as_i64(),
                ))?;
            } else {
                let par_aid = (n.parent != NONE_IDX)
                    .then(|| graph.nodes[n.parent as usize].aid);
                let root_aid = graph.nodes[n.root as usize].aid;
                let old_par =
                    (n.old_parent != 0).then_some(n.old_parent);
                let old_rt = (n.old_root != 0).then_some(n.old_root);
                if par_aid != old_par
                    || Some(root_aid) != old_rt
                    || n.flags != n.old_flags
                {
                    upd_msg.execute((
                        par_aid,
                        root_aid,
                        i64::from(n.flags),
                        n.aid,
                    ))?;
                    rows_updated += 1;
                }
            }
        }
    }

    let invariants = verify_thread_invariants(tx)
        .map_err(|e| StoreError::InvalidInput(e.to_string()))?;

    Ok(RethreadReport {
        group_id: group_filter,
        replayed_messages: replay_order.len(),
        rows_updated,
        sparse_inserted,
        orphans_deleted,
        endpoint_sparse: endpoint_missing_hashes.len(),
        invariants,
    })
}

/// Export canonical logical topology 4-tuples ordered by `mid` for
/// order-independence verification.
///
/// # Errors
///
/// Returns [`ThreadError::Sqlite`] on query failure.
pub fn logical_topology_tuples(
    conn: &Connection,
) -> Result<Vec<LogicalTuple>, ThreadError> {
    let mut stmt = conn.prepare(concat!(
        "SELECT m.mid, p.mid, r.mid, m.thread_flags ",
        "FROM article m ",
        "LEFT JOIN article p ON m.parent = p.id ",
        "JOIN article r ON m.root = r.id ",
        "ORDER BY m.mid"
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok(LogicalTuple {
            mid: r.get(0)?,
            parent_mid: r.get(1)?,
            root_mid: r.get(2)?,
            thread_flags: r.get(3)?,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stitch::{
        ReferredStitchItem, import_and_stitch_overviews,
        stitch_referred_articles,
    };
    use nnus_core::Aid;
    use nnus_store::OverviewRow;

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
            OverviewRow::from_fields(
                "g.t",
                1,
                "Root".to_owned(),
                "A <a@ex>".to_owned(),
                "Fri, 26 Dec 2026 01:00:00 +0000",
                "<g@ex>",
                "",
                Some(100),
                Some(4),
            )
            .ok_or_else(|| "bad G".to_owned())?,
            OverviewRow::from_fields(
                "g.t",
                2,
                "Re: Root".to_owned(),
                "B <b@ex>".to_owned(),
                "Fri, 26 Dec 2026 02:00:00 +0000",
                "<p@ex>",
                "<g@ex>",
                Some(100),
                Some(4),
            )
            .ok_or_else(|| "bad P".to_owned())?,
            OverviewRow::from_fields(
                "g.t",
                3,
                "Re: Root".to_owned(),
                "C <c@ex>".to_owned(),
                "Fri, 26 Dec 2026 03:00:00 +0000",
                "<f@ex>",
                "<g@ex> <p@ex>",
                Some(100),
                Some(4),
            )
            .ok_or_else(|| "bad F".to_owned())?,
            OverviewRow::from_fields(
                "g.t",
                4,
                "Re: Root".to_owned(),
                "D <d@ex>".to_owned(),
                "Fri, 26 Dec 2026 04:00:00 +0000",
                "<c@ex>",
                "<g@ex> <f@ex>",
                Some(100),
                Some(4),
            )
            .ok_or_else(|| "bad C".to_owned())?,
        ];
        let _ = import_and_stitch_overviews(&w, acct, rows)
            .map_err(|e| e.to_string())?;

        let (aid_g, aid_p, aid_f): (i64, i64, i64) = w
            .with_write_tx(|tx| {
                let g: i64 = tx.query_row(
                    "SELECT id FROM article WHERE mid = 'g@ex'",
                    [],
                    |r| r.get(0),
                )?;
                let p: i64 = tx.query_row(
                    "SELECT id FROM article WHERE mid = 'p@ex'",
                    [],
                    |r| r.get(0),
                )?;
                let f: i64 = tx.query_row(
                    "SELECT id FROM article WHERE mid = 'f@ex'",
                    [],
                    |r| r.get(0),
                )?;
                tx.execute(
                    concat!(
                        "UPDATE article SET xflags = xflags | 4, ",
                        "subject = NULL, author = NULL, refs = NULL ",
                        "WHERE id = ?1"
                    ),
                    [f],
                )?;
                Ok((g, p, f))
            })
            .map_err(|e| e.to_string())?;

        // Rethread: C links F -> G as provisional because F is
        // Forgotten.
        let rr = rethread(&w, None).map_err(|e| e.to_string())?;
        assert!(rr.invariants.ok);
        let (f_par, f_tf): (Option<i64>, i64) = w
            .with_write_tx(move |tx| {
                Ok(tx.query_row(
                    concat!(
                        "SELECT parent, thread_flags FROM article ",
                        "WHERE id = ?1"
                    ),
                    [aid_f],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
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
            .with_write_tx(move |tx| {
                Ok(tx.query_row(
                    concat!(
                        "SELECT parent, thread_flags FROM article ",
                        "WHERE id = ?1"
                    ),
                    [aid_f],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(f_par2, Some(aid_p));
        assert_eq!(f_tf2 & THREAD_FLAG_PROVISIONAL_PARENT, 0);

        w.shutdown().map_err(|e| e.to_string())?;
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
