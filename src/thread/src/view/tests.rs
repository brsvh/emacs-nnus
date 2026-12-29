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

//! White-box unit tests for Summary navigation, Process/Prefix
//! target resolution, and composable limit evaluation.

use std::collections::HashSet;

use nnus_store::StoreReader;
use roaring::RoaringBitmap;

use super::*;
use crate::{
    MFLAG_UNREAD, MFLAG_UNSEEN, SnapshotEntry, ThreadSnapshot,
    ViewMode,
};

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
    let starts: Vec<Option<usize>> =
        vec![None, Some(0), Some(1), Some(42), Some(198), Some(199)];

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
                    let unread =
                        e.artnum > 0 && !read_bm.contains(e.artnum);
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
fn process_prefix_targets_and_undo_stack_follow_gnus_precedence() {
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
    assert_eq!(stack.visible_indices().as_ref(), &[0, 1, 2, 3, 4]);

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
    assert_eq!(stack.visible_indices().as_ref(), &[0, 1, 2, 3, 4]);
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
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let empty = HashSet::new();
    let (base, slab) = ThreadSnapshot::build_with_headers(
        &reader,
        &crate::SnapshotSpec {
            group_id: gid,
            snap: 1,
            mode: ViewMode::Threaded,
            sort: crate::SortOrder::Artnum,
            collapsed_roots: &empty,
            filter: crate::SnapshotFilter::all(),
            extra_aids: &empty,
        },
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

    let (snap, slab) = ThreadSnapshot::build_with_headers(
        &reader,
        &crate::SnapshotSpec {
            group_id: gid,
            snap: 2,
            mode: ViewMode::Threaded,
            sort: crate::SortOrder::Artnum,
            collapsed_roots: &empty,
            filter: crate::SnapshotFilter::all(),
            extra_aids: &empty,
        },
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
    let sub = snap.derive_subset(3, &out.keep_mask, &HashSet::new());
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
