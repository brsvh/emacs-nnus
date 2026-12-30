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

//! White-box unit tests for thread snapshots, filtering, atomic
//! mark overlays, and hydrated wire slices.

use std::collections::HashSet;
use std::sync::Arc;

use nnus_core::{PackLoc, ServerId};
use nnus_store::{
    ArticleMark, FetchedBodyUpdate, MarkOp, PackMetaUpdate,
    StoreWriter, parse_overview_tsv_line,
};

use super::*;
use crate::import_and_stitch_overviews;
use nnus_store::{MarkAction, StoreReader};

fn test_db_path(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nnus-snap-flags-{label}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::create_dir_all(&dir);
    dir.join("meta.sqlite")
}

#[test]
fn snapshot_sets_extended_mflags_and_high_byte_tflags()
-> Result<(), String> {
    let db = test_db_path("all-bits");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let sid: ServerId = writer
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;

    let rows: Vec<_> = [
        concat!(
            "gmane.flags\t1\tRoot\tAlice <a@ex.org>\t",
            "Thu, 01 Jan 2026 00:01:00 +0000\t",
            "<root@flags.test>\t\t100\t5\t",
            "Xref: local gmane.flags:1"
        ),
        concat!(
            "gmane.flags\t2\tRe: Root\tBob <b@ex.org>\t",
            "Thu, 01 Jan 2026 00:02:00 +0000\t",
            "<child@flags.test>\t<root@flags.test>\t120\t6\t",
            "Xref: local gmane.flags:2"
        ),
        concat!(
            "gmane.flags\t3\tOrphan\tCarol <c@ex.org>\t",
            "Thu, 01 Jan 2026 00:03:00 +0000\t",
            "<orphan@flags.test>\t<missing@flags.test>\t80\t4\t",
            "Xref: local gmane.flags:3"
        ),
    ]
    .iter()
    .map(|l| {
        parse_overview_tsv_line(l)
            .ok_or_else(|| format!("bad tsv: {l}"))
    })
    .collect::<Result<Vec<_>, _>>()?;

    import_and_stitch_overviews(&writer, sid, rows)
        .map_err(|e| e.to_string())?;
    let gid = writer
        .ensure_group(sid, "gmane.flags", 0)
        .map_err(|e| e.to_string())?;

    // Fetch child body so state == 2 (Fetched).
    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;
    let child_aid = reader
        .lookup_by_mid("<child@flags.test>")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing child aid".to_owned())?
        .aid;
    drop(reader);

    writer
        .ensure_zdict_row(0, "none", &[], "", 0)
        .map_err(|e| e.to_string())?;
    let pid =
        writer.allocate_next_pack_id().map_err(|e| e.to_string())?;
    let pack_meta = PackMetaUpdate {
        pack_id: pid,
        pool: 1,
        generation: 1,
        path: "/tmp/cache-test.nnpk".to_owned(),
        dict_id: 0,
        level: 3,
        state: 0,
        frames: 1,
        bytes: 120,
        live_frames: 1,
        live_bytes: 120,
        sealed: None,
    };
    let loc = PackLoc::new(pid, 0).map_err(|e| e.to_string())?;
    writer
        .record_fetched_bodies(
            vec![FetchedBodyUpdate {
                aid: Aid::new(child_aid),
                loc,
                body_h: [0u8; 16],
                bytes: 120,
                mime_class: None,
                extra: None,
            }],
            Some(pack_meta),
        )
        .map_err(|e| e.to_string())?;

    // Set all extended marks on article #2 (child).
    for op in [
        MarkOp::Read,
        MarkOp::Tick,
        MarkOp::Dormant,
        MarkOp::Expirable,
        MarkOp::Kill,
        MarkOp::Replied,
        MarkOp::Seen,
        MarkOp::Forwarded,
        MarkOp::Saved,
        MarkOp::Downloadable,
    ] {
        writer
            .apply_marks(gid, vec![2], op)
            .map_err(|e| e.to_string())?;
    }
    writer.shutdown().map_err(|e| e.to_string())?;

    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;
    let snap = ThreadSnapshot::build(
        &reader,
        gid,
        1,
        ViewMode::Threaded,
        SortOrder::Date,
        &HashSet::new(),
    )
    .map_err(|e| e.to_string())?;

    let root_entry = snap
        .entries()
        .iter()
        .find(|e| e.artnum == 1)
        .ok_or_else(|| "missing root entry".to_owned())?;
    // Unread & unseen (not in read or seen bitmaps), has child.
    assert_ne!(root_entry.mflags & MFLAG_UNREAD, 0);
    assert_ne!(root_entry.mflags & MFLAG_UNSEEN, 0);
    assert_eq!(root_entry.mflags & MFLAG_FETCHED, 0);
    assert_ne!(root_entry.tflags & TFLAG_TREE_HAS_CHILDREN, 0);
    assert_ne!(root_entry.tflags & TFLAG_TREE_LAST_CHILD, 0);
    assert_eq!(root_entry.tflags & TFLAG_TREE_COLLAPSED, 0);

    let child_entry =
        snap.entries()
            .iter()
            .find(|e| e.artnum == 2)
            .ok_or_else(|| "missing child entry".to_owned())?;
    assert_eq!(child_entry.mflags & MFLAG_UNREAD, 0);
    assert_eq!(child_entry.mflags & MFLAG_UNSEEN, 0);
    assert_ne!(child_entry.mflags & MFLAG_TICKED, 0);
    assert_ne!(child_entry.mflags & MFLAG_DORMANT, 0);
    assert_ne!(child_entry.mflags & MFLAG_EXPIRABLE, 0);
    assert_ne!(child_entry.mflags & MFLAG_REPLIED, 0);
    assert_ne!(child_entry.mflags & MFLAG_FORWARDED, 0);
    assert_ne!(child_entry.mflags & MFLAG_SAVED, 0);
    assert_ne!(child_entry.mflags & MFLAG_KILLED, 0);
    assert_ne!(child_entry.mflags & MFLAG_DOWNLOADABLE, 0);
    assert_ne!(child_entry.mflags & MFLAG_FETCHED, 0);
    assert_eq!(child_entry.mflags & MFLAG_PROCESSABLE, 0);
    assert_ne!(child_entry.tflags & TFLAG_TREE_LAST_CHILD, 0);

    let sparse_entry = snap
        .entries()
        .iter()
        .find(|e| (e.mflags & MFLAG_SPARSE) != 0)
        .ok_or_else(|| "missing sparse entry".to_owned())?;
    assert_ne!(sparse_entry.tflags & TFLAG_TREE_HAS_CHILDREN, 0);

    // Collapse root thread and check TFLAG_TREE_COLLAPSED bit.
    let mut collapsed = HashSet::new();
    collapsed.insert(root_entry.aid);
    let snap_c = ThreadSnapshot::build(
        &reader,
        gid,
        2,
        ViewMode::Threaded,
        SortOrder::Date,
        &collapsed,
    )
    .map_err(|e| e.to_string())?;
    let collapsed_root = snap_c
        .entries()
        .iter()
        .find(|e| e.artnum == 1)
        .ok_or_else(|| "missing collapsed root".to_owned())?;
    assert_ne!(collapsed_root.tflags & TFLAG_TREE_COLLAPSED, 0);

    // Verify wire JSON carries packed tflags and mflags cleanly.
    let slice = snap_c
        .slice_window(
            &reader,
            Some(Aid::new(i64::from(collapsed_root.aid))),
            WindowAnchorPos::First,
            None,
            0,
            10,
        )
        .map_err(|e| e.to_string())?;
    let wire = slice.to_wire_json();
    assert_eq!(wire.rows[0].2, collapsed_root.tflags);
    assert_eq!(wire.rows[0].3, collapsed_root.mflags);
    assert_eq!(wire.start_index, slice.start_index);
    assert_eq!(wire.start_index, wire.index);
    assert_eq!(wire.guides.len(), wire.rows.len());

    // Confirm ArticleMark count matches extended bit array.
    assert_eq!(ArticleMark::ALL.len(), 10);

    if let Some(parent) = db.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
    Ok(())
}

#[test]
fn filtered_snapshot_supports_unread_and_signed_limits()
-> Result<(), String> {
    let db = test_db_path("filtered-limits");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let sid: ServerId = writer
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;

    let rows: Vec<_> = [
        concat!(
            "gmane.filt\t1\tRoot\tAlice <a@ex.org>\t",
            "Thu, 01 Jan 2026 00:01:00 +0000\t",
            "<r1@f.test>\t\t100\t5\tXref: local gmane.filt:1"
        ),
        concat!(
            "gmane.filt\t2\tRe: Root\tBob <b@ex.org>\t",
            "Thu, 01 Jan 2026 00:02:00 +0000\t",
            "<r2@f.test>\t<r1@f.test>\t100\t5\t",
            "Xref: local gmane.filt:2"
        ),
        concat!(
            "gmane.filt\t3\tRe: Root\tCarol <c@ex.org>\t",
            "Thu, 01 Jan 2026 00:03:00 +0000\t",
            "<r3@f.test>\t<r1@f.test> <r2@f.test>\t100\t5\t",
            "Xref: local gmane.filt:3"
        ),
        concat!(
            "gmane.filt\t4\tOther\tDave <d@ex.org>\t",
            "Thu, 01 Jan 2026 00:04:00 +0000\t",
            "<r4@f.test>\t\t100\t5\tXref: local gmane.filt:4"
        ),
    ]
    .iter()
    .map(|l| {
        parse_overview_tsv_line(l)
            .ok_or_else(|| format!("bad tsv: {l}"))
    })
    .collect::<Result<Vec<_>, _>>()?;

    import_and_stitch_overviews(&writer, sid, rows)
        .map_err(|e| e.to_string())?;
    let gid = writer
        .ensure_group(sid, "gmane.filt", 0)
        .map_err(|e| e.to_string())?;

    // Mark #2 read (middle of thread 1 -> 2 -> 3) and #4
    // read+ticked.
    writer
        .apply_marks(gid, vec![2, 4], MarkOp::Read)
        .map_err(|e| e.to_string())?;
    writer
        .apply_marks(gid, vec![4], MarkOp::Tick)
        .map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;

    // Unread/ticked-only omits read #2 and reparents #3 under #1.
    let unread_snap = ThreadSnapshot::build_filtered(
        &reader,
        gid,
        1,
        ViewMode::Threaded,
        SortOrder::Date,
        &HashSet::new(),
        SnapshotFilter {
            include_read: false,
            ..SnapshotFilter::default()
        },
    )
    .map_err(|e| e.to_string())?;
    let nums: Vec<u32> =
        unread_snap.entries().iter().map(|e| e.artnum).collect();
    assert_eq!(nums, vec![1, 3, 4]);
    let e1 = unread_snap
        .entries()
        .iter()
        .find(|e| e.artnum == 1)
        .ok_or_else(|| "missing #1".to_owned())?;
    let e3 = unread_snap
        .entries()
        .iter()
        .find(|e| e.artnum == 3)
        .ok_or_else(|| "missing #3".to_owned())?;
    assert_eq!(e3.parent, e1.aid);
    assert_eq!(e3.depth, 1);
    assert_eq!(unread_snap.unread_count(), 2);
    assert_eq!(unread_snap.unseen_count(), 3);
    assert_eq!(
        unread_snap.aid_for_artnum(3),
        Some(Aid::new(i64::from(e3.aid)))
    );
    let seen_bm = unread_snap.seen_artnums_bitmap();
    assert_eq!(seen_bm.len(), 3);
    assert!(seen_bm.contains(1) && seen_bm.contains(3));

    // Positive limit (+2): latest 2 articles of all (#3, #4).
    let latest = ThreadSnapshot::build_filtered(
        &reader,
        gid,
        2,
        ViewMode::Threaded,
        SortOrder::Artnum,
        &HashSet::new(),
        SnapshotFilter {
            include_read: true,
            limit_count: Some(2),
            ..SnapshotFilter::default()
        },
    )
    .map_err(|e| e.to_string())?;
    let latest_nums: Vec<u32> =
        latest.entries().iter().map(|e| e.artnum).collect();
    assert_eq!(latest_nums, vec![3, 4]);

    // Negative limit (-2): oldest 2 articles of all (#1, #2).
    let oldest = ThreadSnapshot::build_filtered(
        &reader,
        gid,
        3,
        ViewMode::Threaded,
        SortOrder::Artnum,
        &HashSet::new(),
        SnapshotFilter {
            include_read: true,
            limit_count: Some(-2),
            ..SnapshotFilter::default()
        },
    )
    .map_err(|e| e.to_string())?;
    let oldest_nums: Vec<u32> =
        oldest.entries().iter().map(|e| e.artnum).collect();
    assert_eq!(oldest_nums, vec![1, 2]);

    if let Some(parent) = db.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
    Ok(())
}

#[test]
fn live_mflags_dormant_filtering_subthread_and_series()
-> Result<(), String> {
    let dir = std::env::temp_dir().join(format!(
        "nnus-thread-live-mflags-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let writer = nnus_store::StoreWriter::open(&db)
        .map_err(|e| e.to_string())?;
    let sid = writer
        .ensure_server("nntp", "srv", "{}")
        .map_err(|e| e.to_string())?;
    let rows = [
        concat!(
            "comp.mark\t1\tPatch [1/2] core\tAlice <a@ex>\t",
            "Thu, 01 Jan 2026 00:00:00 +0000\t<p1@ex>\t\t",
            "100\t10\tXref: srv comp.mark:1"
        ),
        concat!(
            "comp.mark\t2\tRe: Patch [2/2] core\tBob <b@ex>\t",
            "Thu, 01 Jan 2026 00:01:00 +0000\t<p2@ex>\t<p1@ex>\t",
            "100\t12\tXref: srv comp.mark:2"
        ),
        concat!(
            "comp.mark\t3\tStandalone dormant\tCarol <c@ex>\t",
            "Thu, 01 Jan 2026 00:02:00 +0000\t<d1@ex>\t\t",
            "100\t8\tXref: srv comp.mark:3"
        ),
    ]
    .iter()
    .map(|l| {
        parse_overview_tsv_line(l)
            .ok_or_else(|| format!("bad tsv: {l}"))
    })
    .collect::<Result<Vec<_>, _>>()?;
    import_and_stitch_overviews(&writer, sid, rows)
        .map_err(|e| e.to_string())?;
    let gid = writer
        .ensure_group(sid, "comp.mark", 0)
        .map_err(|e| e.to_string())?;
    // Mark #3 dormant (standalone, no unread followups).
    writer
        .apply_marks(gid, vec![3], MarkOp::Dormant)
        .map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;

    // Strict Gnus unread-only hides standalone dormant #3.
    let s_default = ThreadSnapshot::build_filtered(
        &reader,
        gid,
        1,
        ViewMode::Threaded,
        SortOrder::Artnum,
        &HashSet::new(),
        SnapshotFilter {
            include_read: false,
            ..SnapshotFilter::default()
        },
    )
    .map_err(|e| e.to_string())?;
    let nums_default: Vec<u32> =
        s_default.entries().iter().map(|e| e.artnum).collect();
    assert_eq!(nums_default, vec![1, 2]);

    // `include_all_dormant: true` (`Y d`) pulls dormant #3 in.
    let s_dorm = ThreadSnapshot::build_filtered(
        &reader,
        gid,
        2,
        ViewMode::Threaded,
        SortOrder::Artnum,
        &HashSet::new(),
        SnapshotFilter {
            include_read: false,
            include_all_dormant: true,
            ..SnapshotFilter::default()
        },
    )
    .map_err(|e| e.to_string())?;
    let nums_dorm: Vec<u32> =
        s_dorm.entries().iter().map(|e| e.artnum).collect();
    assert_eq!(nums_dorm, vec![1, 2, 3]);

    // Live atomic mflags update + subthread + regex + series.
    let a1 = s_dorm.entries()[0].aid;
    let a2 = s_dorm.entries()[1].aid;
    assert_eq!(s_dorm.subthread_aids(a1), vec![a1, a2]);
    assert_eq!(s_dorm.unread_count(), 3);
    s_dorm.apply_mflags_action(&[a1], MarkAction::Read);
    assert_eq!(s_dorm.unread_count(), 2);
    assert_eq!(s_dorm.mflags_at(0) & MFLAG_UNREAD, 0);

    let rx_hits = s_dorm
        .match_field_regex(
            &reader,
            SnapshotMatchField::Subject,
            "patch.*core",
        )
        .map_err(|e| e.to_string())?;
    assert_eq!(rx_hits, vec![a1, a2]);

    let ser = s_dorm
        .series_aids(&reader, &[a1])
        .map_err(|e| e.to_string())?;
    assert_eq!(ser, vec![a1, a2]);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn window_slice_hydrates_mime_class() -> Result<(), String> {
    assert_eq!(size_of::<SnapshotEntry>(), 32);
    assert_eq!(SUMMARY_COLS.len(), 12);
    assert_eq!(SUMMARY_COLS[9], "mime_class");
    assert_eq!(SUMMARY_COLS[10], "bytes");
    assert_eq!(SUMMARY_COLS[11], "xflags");

    let db = test_db_path("mime-class-wire");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let sid: ServerId = writer
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let row = parse_overview_tsv_line(concat!(
        "gmane.mime\t1\t[PATCH] Attach\tAlice <a@ex.org>\t",
        "Thu, 01 Jan 2026 00:01:00 +0000\t",
        "<mc1@f.test>\t\t100\t5\tXref: local gmane.mime:1"
    ))
    .ok_or_else(|| "parse overview".to_owned())?;
    import_and_stitch_overviews(&writer, sid, vec![row])
        .map_err(|e| e.to_string())?;
    let gid = writer
        .ensure_group(sid, "gmane.mime", 0)
        .map_err(|e| e.to_string())?;

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let snap = ThreadSnapshot::build(
        &reader,
        gid,
        1,
        ViewMode::Threaded,
        SortOrder::Artnum,
        &HashSet::new(),
    )
    .map_err(|e| e.to_string())?;
    let aid = snap.entries()[0].aid;

    // Unclassified article hydrates as 0 with overview bytes=100.
    let s0 = snap
        .slice_window(
            &reader,
            Some(Aid::new(i64::from(aid))),
            WindowAnchorPos::First,
            None,
            0,
            5,
        )
        .map_err(|e| e.to_string())?;
    let w0 = s0.to_wire_json();
    assert_eq!(w0.rows[0].9, 0);
    assert_eq!(w0.rows[0].10, 100);
    assert_eq!(w0.rows[0].11, 0);

    // Classified article hydrates 8-bit mime_class
    // (ATTACHMENT | PATCH) and updated bytes=128.
    let pack_id =
        nnus_core::PackId::new(1).map_err(|e| e.to_string())?;
    let loc = nnus_core::PackLoc::new(pack_id, 64)
        .map_err(|e| e.to_string())?;
    writer
        .record_fetched_bodies(
            vec![nnus_store::FetchedBodyUpdate {
                aid: Aid::new(i64::from(aid)),
                loc,
                body_h: [7u8; 16],
                bytes: 128,
                mime_class: Some(0x24),
                extra: None,
            }],
            None,
        )
        .map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    let s1 = snap
        .slice_window(
            &reader,
            Some(Aid::new(i64::from(aid))),
            WindowAnchorPos::First,
            None,
            0,
            5,
        )
        .map_err(|e| e.to_string())?;
    let wire = s1.to_wire_json();
    assert_eq!(wire.cols[9], "mime_class");
    assert_eq!(wire.cols[10], "bytes");
    assert_eq!(wire.cols[11], "xflags");
    assert_eq!(wire.rows[0].9, 0x24);
    assert_eq!(wire.rows[0].10, 128);

    if let Some(parent) = db.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
    Ok(())
}

#[test]
fn subject_changed_and_ring_paired_thread_meta() -> Result<(), String>
{
    let db = test_db_path("subj-changed-ring-meta");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let sid: ServerId = writer
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let lines = [
        concat!(
            "comp.subj\t1\tPatch v1\tAlice <a@ex>\t",
            "Thu, 01 Jan 2026 00:00:00 +0000\t<s1@ex>\t\t",
            "200\t10\tXref: local comp.subj:1"
        ),
        concat!(
            "comp.subj\t2\tRe: Patch v1\tBob <b@ex>\t",
            "Thu, 01 Jan 2026 00:01:00 +0000\t<s2@ex>\t<s1@ex>\t",
            "210\t11\tXref: local comp.subj:2"
        ),
        concat!(
            "comp.subj\t3\tRenamed: New Topic\tCarol <c@ex>\t",
            "Thu, 01 Jan 2026 00:02:00 +0000\t<s3@ex>\t",
            "<s1@ex> <s2@ex>\t220\t12\tXref: local comp.subj:3"
        ),
        concat!(
            "comp.subj\t4\tRe: Renamed: New Topic\tDave <d@ex>\t",
            "Thu, 01 Jan 2026 00:03:00 +0000\t<s4@ex>\t",
            "<s1@ex> <s2@ex> <s3@ex>\t230\t13\t",
            "Xref: local comp.subj:4"
        ),
    ];
    let parsed: Vec<_> = lines
        .iter()
        .map(|l| {
            parse_overview_tsv_line(l)
                .ok_or_else(|| format!("bad tsv: {l}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    import_and_stitch_overviews(&writer, sid, parsed)
        .map_err(|e| e.to_string())?;
    let gid = writer
        .ensure_group(sid, "comp.subj", 0)
        .map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let full = Arc::new(
        ThreadSnapshot::build(
            &reader,
            gid,
            1,
            ViewMode::Threaded,
            SortOrder::Artnum,
            &HashSet::new(),
        )
        .map_err(|e| e.to_string())?,
    );
    assert_eq!(full.len(), 4);
    let a1 = full.entries()[0].aid;
    let a2 = full.entries()[1].aid;
    let a3 = full.entries()[2].aid;

    // Anchor at #3 with before=0 so parent #2 is outside the slice;
    // batch parent subj_h lookup must still set XFLAG_SUBJECT_CHANGED
    // on #3 and leave #4 clear.
    let sub = full
        .slice_window(
            &reader,
            Some(Aid::new(i64::from(a3))),
            WindowAnchorPos::First,
            None,
            0,
            2,
        )
        .map_err(|e| e.to_string())?;
    assert_eq!(sub.rows.len(), 2);
    assert_ne!(sub.rows[0].xflags & XFLAG_SUBJECT_CHANGED, 0);
    assert_eq!(sub.rows[1].xflags & XFLAG_SUBJECT_CHANGED, 0);

    // Pair collapsed snapshot with full uncollapsed snapshot in ring.
    let mut collapsed_set = HashSet::new();
    collapsed_set.insert(a1);
    let collapsed = Arc::new(
        ThreadSnapshot::build(
            &reader,
            gid,
            2,
            ViewMode::Threaded,
            SortOrder::Artnum,
            &collapsed_set,
        )
        .map_err(|e| e.to_string())?,
    );
    assert_eq!(collapsed.len(), 1);

    let mut ring = ViewSnapRing::new();
    ring.push_with_uncollapsed(
        1,
        Arc::clone(&full),
        Arc::clone(&full),
    );
    ring.push_with_uncollapsed(
        2,
        Arc::clone(&collapsed),
        Arc::clone(&full),
    );

    let (vis2, unc2) = ring.get_pair(2).map_err(|e| e.to_string())?;
    let meta0 = unc2
        .thread_meta_for_slice(vis2.entries())
        .ok_or("missing thread_meta")?;
    assert_eq!(meta0, vec![Some([4, 4, 0])]);

    // Mutate marks on hidden children #2 (Read) and #3 (Tick): ring
    // must propagate to paired uncollapsed snapshot atomically.
    ring.apply_mflags_action(&[a2], MarkAction::Read);
    ring.apply_mflags_action(&[a3], MarkAction::Tick);
    let meta1 = unc2
        .thread_meta_for_slice(vis2.entries())
        .ok_or("missing updated thread_meta")?;
    assert_eq!(meta1, vec![Some([3, 4, 1])]);

    // Previous slot (snap 1) remains intact and updated as well.
    let (vis1, unc1) = ring.get_pair(1).map_err(|e| e.to_string())?;
    let prev_meta = unc1
        .thread_meta_for_slice(&vis1.entries()[..1])
        .ok_or("missing prev thread_meta")?;
    assert_eq!(prev_meta, vec![Some([3, 4, 1])]);

    if let Some(parent) = db.parent() {
        let _ = std::fs::remove_dir_all(parent);
    }
    Ok(())
}
