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

//! Deterministic full or per-folder rethreading in strict
//! `(COALESCE(date, 0), mid)` total order while preserving `aid`
//! (§4.2 `nnusctl fsck --rethread`).

use std::collections::{HashMap, HashSet};

use nnus_core::FolderId;
use nnus_store::{StoreError, StoreWriter, is_reply_subject};
use rusqlite::{Connection, Transaction};
use serde::Serialize;

use crate::ThreadError;
use crate::flags::{
    SUBJECT_FALLBACK_WINDOW_SECS, THREAD_FLAG_CYCLE_BROKEN,
    THREAD_FLAG_PROVISIONAL_PARENT, THREAD_FLAG_REFS_INCONSISTENT,
    THREAD_FLAG_REFS_MALFORMED, THREAD_FLAG_SUBJECT_FALLBACK,
    decode_refs_hashes, folder_allows_subject_fallback,
};
use crate::stitch::{InvariantReport, verify_thread_invariants};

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
    /// `message.thread_flags` bitmask.
    pub thread_flags: i64,
}

/// Summary produced by [`rethread`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RethreadReport {
    /// Scope folder (`None` for whole database).
    pub folder_id: Option<i64>,
    /// Number of `state > 0` messages replayed.
    pub replayed_messages: usize,
    /// Number of `message` rows updated in SQLite.
    pub rows_updated: usize,
    /// Number of synthesized phantom rows inserted (only when missing
    /// from pre-stitched databases).
    pub phantoms_inserted: usize,
    /// Number of orphaned `state = 0` phantoms deleted after replay.
    pub orphans_deleted: usize,
    /// Count of distinct missing endpoint references (`refs[0]` and
    /// `refs[last]`) across replayed messages.
    pub endpoint_phantoms: usize,
    /// Post-rethread invariant verification report.
    pub invariants: InvariantReport,
}

struct MemNode {
    aid: i64,
    mid_h: i64,
    state: i64,
    date: Option<i64>,
    subj_h: Option<i64>,
    mid: String,
    is_reply_subj: bool,
    refs: Vec<i64>,
    old_parent: Option<i64>,
    old_root: Option<i64>,
    old_flags: i64,
    parent: Option<usize>,
    root: usize,
    flags: i64,
    replayed: bool,
    synthetic: bool,
    has_membership: bool,
    children: Vec<usize>,
}

struct Graph {
    nodes: Vec<MemNode>,
    hash_to_idx: HashMap<i64, Vec<usize>>,
    stack: Vec<usize>,
    next_aid: i64,
}

impl Graph {
    fn resolve_or_create_phantom(&mut self, mh: i64) -> usize {
        if let Some(cands) = self.hash_to_idx.get(&mh)
            && !cands.is_empty()
        {
            if cands.len() == 1 {
                return cands[0];
            }
            // Deterministic tie-break on synthetic 64-bit collision:
            // prefer real message, then smallest mid.
            let mut best = cands[0];
            for &idx in &cands[1..] {
                let a = &self.nodes[idx];
                let b = &self.nodes[best];
                let a_key = (a.state == 0, a.mid.as_str());
                let b_key = (b.state == 0, b.mid.as_str());
                if a_key < b_key {
                    best = idx;
                }
            }
            return best;
        }
        let aid = self.next_aid;
        self.next_aid += 1;
        let idx = self.nodes.len();
        let mid = format!(
            "unknown-{:016x}@phantom.nnus.invalid",
            mh as u64
        );
        self.nodes.push(MemNode {
            aid,
            mid_h: mh,
            state: 0,
            date: None,
            subj_h: None,
            mid,
            is_reply_subj: false,
            refs: Vec::new(),
            old_parent: None,
            old_root: None,
            old_flags: 0,
            parent: None,
            root: idx,
            flags: 0,
            replayed: false,
            synthetic: true,
            has_membership: false,
            children: Vec::new(),
        });
        self.hash_to_idx.entry(mh).or_default().push(idx);
        idx
    }

    fn link_parent(
        &mut self,
        child: usize,
        parent: usize,
        provisional: bool,
    ) -> bool {
        if self.nodes[child].parent.is_some() {
            return false;
        }
        let parent_root = self.nodes[parent].root;
        if parent_root == child {
            self.nodes[child].flags |= THREAD_FLAG_CYCLE_BROKEN;
            return false;
        }
        self.nodes[child].parent = Some(parent);
        if provisional {
            self.nodes[child].flags |= THREAD_FLAG_PROVISIONAL_PARENT;
        }
        self.nodes[parent].children.push(child);

        // Update root across child's entire subtree (I1/I2).
        self.stack.clear();
        self.stack.push(child);
        while let Some(u) = self.stack.pop() {
            self.nodes[u].root = parent_root;
            for &ch in &self.nodes[u].children {
                self.stack.push(ch);
            }
        }
        true
    }

    fn unlink_parent(&mut self, child: usize) {
        if let Some(prev_par) = self.nodes[child].parent.take() {
            let siblings = &mut self.nodes[prev_par].children;
            if let Some(pos) =
                siblings.iter().position(|&x| x == child)
            {
                siblings.swap_remove(pos);
            }
        }
        self.stack.clear();
        self.stack.push(child);
        while let Some(u) = self.stack.pop() {
            self.nodes[u].root = child;
            for &ch in &self.nodes[u].children {
                self.stack.push(ch);
            }
        }
    }

    fn is_in_subtree(&self, cand: usize, ancestor: usize) -> bool {
        let mut cur = Some(cand);
        while let Some(u) = cur {
            if u == ancestor {
                return true;
            }
            cur = self.nodes[u].parent;
        }
        false
    }
}

/// Deterministically recompute thread topology in strict
/// `(COALESCE(date, 0), mid)` total order while preserving `aid`
/// (§4.2 `nnusctl fsck --rethread`).
///
/// # Errors
///
/// Returns [`ThreadError`] if SQLite execution fails or invariants
/// cannot be verified.
pub fn rethread(
    writer: &StoreWriter,
    folder: Option<FolderId>,
) -> Result<RethreadReport, ThreadError> {
    let fid_opt = folder.map(FolderId::get);
    let report = writer
        .with_write_tx(move |tx| rethread_in_tx(tx, fid_opt))?;
    Ok(report)
}

fn rethread_in_tx(
    tx: &Transaction<'_>,
    folder_filter: Option<i64>,
) -> Result<RethreadReport, StoreError> {
    // 1. Load folder subject_fallback policies and memberships.
    let mut folder_policy: HashMap<i64, bool> = HashMap::new();
    {
        let mut stmt = tx.prepare("SELECT id, policy FROM folder")?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?))
        })?;
        for row in rows {
            let (fid, pol) = row?;
            folder_policy.insert(
                fid,
                folder_allows_subject_fallback(pol.as_deref()),
            );
        }
    }

    let mut aid_folders: HashMap<i64, Vec<i64>> = HashMap::new();
    let mut active_member_aids: HashSet<i64> = HashSet::new();
    {
        let mut stmt = tx.prepare(concat!(
            "SELECT m.aid, m.folder FROM membership m ",
            "JOIN folder f ON f.id = m.folder AND f.epoch = m.epoch"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (aid, fid) = row?;
            active_member_aids.insert(aid);
            aid_folders.entry(aid).or_default().push(fid);
        }
    }
    for fids in aid_folders.values_mut() {
        fids.sort_unstable();
        fids.dedup();
    }

    // Also mark any aid that appears in any epoch's membership so
    // orphan-phantom cleanup never drops a referenced aid.
    let mut any_member_aids: HashSet<i64> = active_member_aids;
    {
        let mut stmt =
            tx.prepare("SELECT DISTINCT aid FROM membership")?;
        let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
        for r in rows {
            any_member_aids.insert(r?);
        }
    }

    // 2. Load all message rows into compact in-memory nodes.
    let mut nodes: Vec<MemNode> = Vec::new();
    let mut hash_to_idx: HashMap<i64, Vec<usize>> = HashMap::new();
    let mut max_aid = 0i64;
    {
        let mut stmt = tx.prepare(concat!(
            "SELECT id, mid_h, state, date, subj_h, mid, subject, ",
            "refs, parent, root, thread_flags ",
            "FROM message ORDER BY id"
        ))?;
        let rows = stmt.query_map([], |r| {
            let aid: i64 = r.get(0)?;
            let mid_h: i64 = r.get(1)?;
            let state: i64 = r.get(2)?;
            let date: Option<i64> = r.get(3)?;
            let subj_h: Option<i64> = r.get(4)?;
            let mid: String = r.get(5)?;
            let subject: Option<String> = r.get(6)?;
            let refs_blob: Option<Vec<u8>> = r.get(7)?;
            let old_parent: Option<i64> = r.get(8)?;
            let old_root: Option<i64> = r.get(9)?;
            let old_flags: i64 = r.get(10)?;
            Ok((
                aid, mid_h, state, date, subj_h, mid, subject,
                refs_blob, old_parent, old_root, old_flags,
            ))
        })?;

        for row in rows {
            let (
                aid,
                mid_h,
                state,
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
            let idx = nodes.len();
            let is_reply_subj =
                subject.as_deref().is_some_and(is_reply_subject);
            let refs = decode_refs_hashes(refs_blob.as_deref());
            let has_membership = any_member_aids.contains(&aid);
            nodes.push(MemNode {
                aid,
                mid_h,
                state,
                date,
                subj_h,
                mid,
                is_reply_subj,
                refs,
                old_parent,
                old_root,
                old_flags,
                parent: None,
                root: idx,
                flags: old_flags & THREAD_FLAG_REFS_MALFORMED,
                replayed: false,
                synthetic: false,
                has_membership,
                children: Vec::new(),
            });
            hash_to_idx.entry(mid_h).or_default().push(idx);
        }
    }

    // Determine which nodes are in replay scope.  For single-folder
    // rethread, expand the scope to full connected components
    // (sharing old_root or old_parent edges) intersecting the folder
    // so cross-folder children are never detached.
    let in_scope_set: Option<HashSet<usize>> =
        folder_filter.map(|fid| {
            let mut aid_to_idx: HashMap<i64, usize> =
                HashMap::with_capacity(nodes.len());
            for (i, n) in nodes.iter().enumerate() {
                aid_to_idx.insert(n.aid, i);
            }
            let mut by_root: HashMap<i64, Vec<usize>> =
                HashMap::new();
            let mut adj: Vec<Vec<usize>> =
                vec![Vec::new(); nodes.len()];
            for (i, n) in nodes.iter().enumerate() {
                let r = n.old_root.unwrap_or(n.aid);
                by_root.entry(r).or_default().push(i);
                if let Some(p_aid) = n.old_parent
                    && let Some(&p_idx) = aid_to_idx.get(&p_aid)
                {
                    adj[i].push(p_idx);
                    adj[p_idx].push(i);
                }
            }
            let mut scope: HashSet<usize> = HashSet::new();
            let mut queue: Vec<usize> = Vec::new();
            for (i, n) in nodes.iter().enumerate() {
                if aid_folders
                    .get(&n.aid)
                    .is_some_and(|v| v.contains(&fid))
                    && scope.insert(i)
                {
                    queue.push(i);
                }
            }
            while let Some(u) = queue.pop() {
                let r = nodes[u].old_root.unwrap_or(nodes[u].aid);
                if let Some(group) = by_root.get(&r) {
                    for &v in group {
                        if scope.insert(v) {
                            queue.push(v);
                        }
                    }
                }
                for &v in &adj[u] {
                    if scope.insert(v) {
                        queue.push(v);
                    }
                }
            }
            scope
        });

    let mut replay_order: Vec<usize> = (0..nodes.len())
        .filter(|&i| {
            if nodes[i].state <= 0 {
                return false;
            }
            match in_scope_set {
                None => true,
                Some(ref scope) => scope.contains(&i),
            }
        })
        .collect();

    // Strict total order: (COALESCE(date, 0), mid) ascending (§4.2).
    replay_order.sort_unstable_by(|&a, &b| {
        let ka = (nodes[a].date.unwrap_or(0), nodes[a].mid.as_str());
        let kb = (nodes[b].date.unwrap_or(0), nodes[b].mid.as_str());
        ka.cmp(&kb)
    });

    let mut graph = Graph {
        nodes,
        hash_to_idx,
        stack: Vec::with_capacity(128),
        next_aid: max_aid + 1,
    };

    if let Some(ref scope) = in_scope_set {
        let mut aid_to_idx: HashMap<i64, usize> =
            HashMap::with_capacity(graph.nodes.len());
        for (i, n) in graph.nodes.iter().enumerate() {
            aid_to_idx.insert(n.aid, i);
        }
        // Keep links and flags for out-of-scope nodes intact.
        for i in 0..graph.nodes.len() {
            if scope.contains(&i) {
                continue;
            }
            graph.nodes[i].flags = graph.nodes[i].old_flags;
            if let Some(p_aid) = graph.nodes[i].old_parent
                && let Some(&p_idx) = aid_to_idx.get(&p_aid)
                && !scope.contains(&p_idx)
            {
                let prov = (graph.nodes[i].old_flags
                    & THREAD_FLAG_PROVISIONAL_PARENT)
                    != 0;
                let _ = graph.link_parent(i, p_idx, prov);
                graph.nodes[i].flags = graph.nodes[i].old_flags;
            }
            if graph.nodes[i].state > 0 {
                graph.nodes[i].replayed = true;
            }
        }
    }

    // Track endpoint phantoms (toks[0] and toks[last]) for baseline
    // parity diagnostics alongside full JWZ phantoms.
    let mut endpoint_missing_hashes: HashSet<i64> = HashSet::new();

    // Per-(folder_id, subj_h) index of already-replayed refs-empty
    // messages: Vec<(date, node_idx)>.
    let mut subj_index: HashMap<(i64, i64), Vec<(i64, usize)>> =
        HashMap::new();

    // 3. Replay all real messages in strict total order.
    let mut ref_nodes: Vec<usize> = Vec::with_capacity(64);
    for &idx in &replay_order {
        graph.nodes[idx].replayed = true;
        let refs_copy = graph.nodes[idx].refs.clone();

        // Step 1: resolve or create phantoms for every ref hash.
        ref_nodes.clear();
        if let (Some(&first_h), Some(&last_h)) =
            (refs_copy.first(), refs_copy.last())
        {
            for h in [first_h, last_h] {
                let is_real =
                    graph.hash_to_idx.get(&h).is_some_and(|v| {
                        v.iter().any(|&ni| graph.nodes[ni].state > 0)
                    });
                if !is_real {
                    endpoint_missing_hashes.insert(h);
                }
            }
        }
        for &rh in &refs_copy {
            let ra = graph.resolve_or_create_phantom(rh);
            if ra != idx {
                ref_nodes.push(ra);
            }
        }

        // Step 2: chain completion with provisional flag on any node
        // not yet replayed (true phantoms + not-yet-arrived nodes).
        for pair in ref_nodes.windows(2) {
            let par_i = pair[0];
            let child_i = pair[1];
            let provisional = !graph.nodes[child_i].replayed;
            let _ = graph.link_parent(child_i, par_i, provisional);
        }

        // Step 3: authoritative parent attachment + v1.2 override.
        let cur_par = graph.nodes[idx].parent;
        let cur_tf = graph.nodes[idx].flags;
        if (cur_tf & THREAD_FLAG_PROVISIONAL_PARENT) != 0
            && let Some(prev_par) = cur_par
        {
            let mut auth_par = None;
            for &cand in ref_nodes.iter().rev() {
                if !graph.is_in_subtree(cand, idx) {
                    auth_par = Some(cand);
                    break;
                }
                graph.nodes[idx].flags |= THREAD_FLAG_CYCLE_BROKEN;
            }
            if let Some(target) = auth_par {
                graph.nodes[idx].flags &=
                    !THREAD_FLAG_PROVISIONAL_PARENT;
                if target != prev_par {
                    graph.unlink_parent(idx);
                    let _ = graph.link_parent(idx, target, false);
                }
            }
        } else if cur_par.is_none() {
            for &cand in ref_nodes.iter().rev() {
                if graph.link_parent(idx, cand, false) {
                    break;
                }
            }
        }

        // Step 4: bounded 30-day subject fallback.
        if ref_nodes.is_empty()
            && graph.nodes[idx].parent.is_none()
            && graph.nodes[idx].is_reply_subj
            && let (Some(sh), Some(dt)) =
                (graph.nodes[idx].subj_h, graph.nodes[idx].date)
        {
            let min_dt =
                dt.saturating_sub(SUBJECT_FALLBACK_WINDOW_SECS);
            let mut best: Option<(i64, usize)> = None;
            if let Some(fids) = aid_folders.get(&graph.nodes[idx].aid)
            {
                for &fid in fids {
                    if !folder_policy
                        .get(&fid)
                        .copied()
                        .unwrap_or(true)
                    {
                        continue;
                    }
                    if let Some(entries) = subj_index.get(&(fid, sh))
                    {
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
                                    (
                                        ed,
                                        graph.nodes[eidx]
                                            .mid
                                            .as_str(),
                                    ) > (
                                        bd,
                                        graph.nodes[bidx]
                                            .mid
                                            .as_str(),
                                    )
                                }
                            };
                            if better {
                                best = Some((ed, eidx));
                            }
                            break;
                        }
                    }
                }
            }
            if let Some((_, par_idx)) = best
                && graph.link_parent(idx, par_idx, false)
            {
                graph.nodes[idx].flags |=
                    THREAD_FLAG_SUBJECT_FALLBACK;
            }
        }

        // Register this node in subject index when refs are empty.
        if refs_copy.is_empty()
            && let (Some(sh), Some(dt)) =
                (graph.nodes[idx].subj_h, graph.nodes[idx].date)
            && let Some(fids) = aid_folders.get(&graph.nodes[idx].aid)
        {
            for &fid in fids {
                subj_index
                    .entry((fid, sh))
                    .or_default()
                    .push((dt, idx));
            }
        }

        // Step 7: non-blocking References chain consistency check.
        if !refs_copy.is_empty()
            && let Some(par_idx) = graph.nodes[idx].parent
            && graph.nodes[par_idx].replayed
            && !graph.nodes[par_idx].refs.is_empty()
        {
            let expected = &refs_copy[..refs_copy.len() - 1];
            if graph.nodes[par_idx].refs.as_slice() != expected {
                graph.nodes[idx].flags |=
                    THREAD_FLAG_REFS_INCONSISTENT;
            }
        }
    }

    // 4. Flush synthesized phantoms, changed topology rows, and
    //    delete orphaned state=0 phantoms.
    let mut phantoms_inserted = 0usize;
    let mut rows_updated = 0usize;
    let mut orphans_deleted = 0usize;

    {
        let mut ins_ph = tx.prepare_cached(concat!(
            "INSERT INTO message(",
            "id, mid_h, state, xflags, thread_flags, ",
            "parent, root, mid",
            ") VALUES (?1, ?2, 0, 0, ?3, ?4, ?5, ?6)"
        ))?;
        let mut upd_msg = tx.prepare_cached(concat!(
            "UPDATE message ",
            "SET parent = ?1, root = ?2, thread_flags = ?3 ",
            "WHERE id = ?4"
        ))?;
        let mut del_ph = tx.prepare_cached(
            "DELETE FROM message WHERE id = ?1 AND state = 0",
        )?;

        for i in 0..graph.nodes.len() {
            let n = &graph.nodes[i];
            let is_orphan_phantom = n.state == 0
                && n.children.is_empty()
                && !n.has_membership;

            if n.synthetic {
                if is_orphan_phantom {
                    continue;
                }
                let par_aid = n.parent.map(|pi| graph.nodes[pi].aid);
                let root_aid = graph.nodes[n.root].aid;
                ins_ph.execute((
                    n.aid, n.mid_h, n.flags, par_aid, root_aid,
                    &n.mid,
                ))?;
                phantoms_inserted += 1;
            } else if is_orphan_phantom {
                orphans_deleted += del_ph.execute([n.aid])?;
            } else {
                let par_aid = n.parent.map(|pi| graph.nodes[pi].aid);
                let root_aid = graph.nodes[n.root].aid;
                if par_aid != n.old_parent
                    || Some(root_aid) != n.old_root
                    || n.flags != n.old_flags
                {
                    upd_msg.execute((
                        par_aid, root_aid, n.flags, n.aid,
                    ))?;
                    rows_updated += 1;
                }
            }
        }
    }

    let invariants = verify_thread_invariants(tx)
        .map_err(|e| StoreError::InvalidInput(e.to_string()))?;

    Ok(RethreadReport {
        folder_id: folder_filter,
        replayed_messages: replay_order.len(),
        rows_updated,
        phantoms_inserted,
        orphans_deleted,
        endpoint_phantoms: endpoint_missing_hashes.len(),
        invariants,
    })
}

/// Export canonical logical topology 4-tuples ordered by `mid` for
/// order-independence verification (§4.2).
///
/// # Errors
///
/// Returns [`ThreadError::Sqlite`] on query failure.
pub fn logical_topology_tuples(
    conn: &Connection,
) -> Result<Vec<LogicalTuple>, ThreadError> {
    let mut stmt = conn.prepare(concat!(
        "SELECT m.mid, p.mid, r.mid, m.thread_flags ",
        "FROM message m ",
        "LEFT JOIN message p ON m.parent = p.id ",
        "JOIN message r ON m.root = r.id ",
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
