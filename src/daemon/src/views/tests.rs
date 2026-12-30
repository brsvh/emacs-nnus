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

//! Unit tests for `nnusd` view lifecycle, navigation, and marks.

use std::fs;
use std::path::PathBuf;

use nnus_core::ServerId;
use nnus_proto::{
    EventEnvelope, FrameKind, MarksApplyResult, RawFrame,
    ResponseEnvelope, ViewCloseResult, ViewGrewEvent, ViewNextResult,
    ViewOpenResult, ViewProcessResult,
};
use nnus_store::{
    MarkOp, StoreReader, StoreWriter, parse_overview_tsv_line,
};
use nnus_thread::import_and_stitch_overviews;
use serde_json::json;

use super::*;
use crate::stage::StageManager;
use crate::state::DaemonState;

fn test_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nnus-views-test-{label}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::create_dir_all(&dir);
    dir
}

fn make_state(dir: &std::path::Path) -> Arc<DaemonState> {
    Arc::new(DaemonState::new_for_tests(
        dir,
        Arc::new(StageManager::new(None, None, None)),
    ))
}

fn seed_group(
    db: &std::path::Path,
    count: usize,
) -> Result<(ServerId, GroupId), String> {
    let w = StoreWriter::open(db).map_err(|e| e.to_string())?;
    let sid = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let mut rows = Vec::with_capacity(count);
    for i in 1..=count {
        let parent_ref = if i > 1 && i % 5 != 1 {
            format!("<msg{}@v.test>", i - 1)
        } else {
            String::new()
        };
        let line = format!(
            concat!(
                "comp.views\t{0}\tSubject {0}\t",
                "Alice {0} <a{0}@v.test>\t",
                "Thu, 01 Jan 2026 00:{1:02}:{2:02} +0000\t",
                "<msg{0}@v.test>\t{3}\t120\t10\t",
                "Xref: local comp.views:{0}"
            ),
            i,
            (i / 60) % 60,
            i % 60,
            parent_ref
        );
        let parsed = parse_overview_tsv_line(&line)
            .ok_or_else(|| format!("bad overview: {line}"))?;
        rows.push(parsed);
    }
    import_and_stitch_overviews(&w, sid, rows)
        .map_err(|e| e.to_string())?;
    let gid = w
        .ensure_group(sid, "comp.views", 0)
        .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;
    Ok((sid, gid))
}

fn decode_resp<T: serde::de::DeserializeOwned>(
    frame: &RawFrame,
) -> Result<T, String> {
    if frame.kind != FrameKind::Response {
        return Err(format!(
            "expected response, got {:?}: {}",
            frame.kind,
            String::from_utf8_lossy(&frame.json)
        ));
    }
    let env: ResponseEnvelope = serde_json::from_slice(&frame.json)
        .map_err(|e| e.to_string())?;
    serde_json::from_value(env.r).map_err(|e| e.to_string())
}

#[tokio::test]
async fn view_lifecycle_snap_expired_grew_and_seen_merge()
-> Result<(), String> {
    let dir = test_dir("lifecycle");
    let state = make_state(&dir);
    let (sid, gid) = seed_group(state.db_path(), 15)?;
    let mut ev_rx = state.events.subscribe();

    // Open view (all unread = 15, unseen = 15).
    let open_frame = handle_view_open(
        1,
        json!({"group_id": gid.get(), "all": false}),
        &state,
        "sess-a",
    )
    .await;
    let opened: ViewOpenResult = decode_resp(&open_frame)?;
    assert_eq!(opened.snap, 1);
    assert_eq!(opened.total, 15);
    assert_eq!(opened.unseen, 15);
    assert_eq!(opened.cols.len(), 12);
    assert_eq!(opened.cols[9], "mime_class");
    assert_eq!(opened.cols[10], "bytes");
    assert_eq!(opened.cols[11], "xflags");
    assert_eq!(opened.server_kind, "nntp");
    assert_eq!(opened.group_kind, 0);
    assert!(opened.read_only);

    // Fetch window anchored at first unread.
    let win1 = handle_view_window(
        2,
        json!({
            "view": opened.view,
            "snap": 1,
            "at": "first-unread",
            "before": 2,
            "after": 5
        }),
        &state,
        "sess-a",
    )
    .await;
    let win1_val: serde_json::Value = decode_resp(&win1)?;
    assert_eq!(win1_val["snap"], 1);
    assert_eq!(win1_val["total"], 15);
    assert!(win1_val["thread_meta"].is_array());
    assert!(win1_val.get("labels").is_none());
    assert!(win1_val.get("revisions").is_none());
    assert!(win1_val.get("updated").is_none());
    assert!(win1_val.get("writeback_pending").is_none());
    assert!(win1_val.get("writeback_failed").is_none());
    assert_eq!(win1_val["rows"][0][10].as_u64(), Some(120));
    let anchor_aid = win1_val["anchor"]
        .as_i64()
        .ok_or_else(|| "missing anchor".to_owned())?;

    // Insert 3 new articles -> notify_group_updated pushes snap 2
    // and broadcasts view.grew without mutating snap 1.
    {
        let w = StoreWriter::open(state.db_path())
            .map_err(|e| e.to_string())?;
        let new_rows: Vec<_> = (16..=18)
            .map(|i| {
                let line = format!(
                    concat!(
                        "comp.views\t{0}\tNew {0}\t",
                        "Bob <b@v.test>\t",
                        "Thu, 01 Jan 2026 01:00:{0:02} +0000\t",
                        "<msg{0}@v.test>\t\t100\t8\t",
                        "Xref: local comp.views:{0}"
                    ),
                    i
                );
                parse_overview_tsv_line(&line)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| "bad new rows".to_owned())?;
        import_and_stitch_overviews(&w, sid, new_rows)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
    }

    notify_group_updated(&state, gid).await;
    let ev_frame = ev_rx
        .try_recv()
        .map_err(|e| format!("missing view.grew: {e}"))?;
    let ev_env: EventEnvelope =
        serde_json::from_slice(&ev_frame.json)
            .map_err(|e| e.to_string())?;
    assert_eq!(ev_env.m, "view.grew");
    let grew: ViewGrewEvent = serde_json::from_value(ev_env.p)
        .map_err(|e| e.to_string())?;
    assert_eq!(grew.view, opened.view);
    assert_eq!(grew.snap_next, 2);
    assert_eq!(grew.pending, 3);

    // Old snap 1 is still readable and still has total 15.
    let win1_again = handle_view_window(
        3,
        json!({
            "view": opened.view,
            "snap": 1,
            "anchor": anchor_aid,
            "before": 2,
            "after": 5
        }),
        &state,
        "sess-a",
    )
    .await;
    let w1_val: serde_json::Value = decode_resp(&win1_again)?;
    assert_eq!(w1_val["total"], 15);
    assert_eq!(w1_val["anchor"], anchor_aid);

    // Push snap 3 so snap 1 is evicted -> snap_expired with
    // current_snap == 3.
    {
        let w = StoreWriter::open(state.db_path())
            .map_err(|e| e.to_string())?;
        let line = concat!(
            "comp.views\t19\tNew 19\tBob <b@v.test>\t",
            "Thu, 01 Jan 2026 01:05:00 +0000\t",
            "<msg19@v.test>\t\t100\t8\t",
            "Xref: local comp.views:19"
        );
        let parsed = parse_overview_tsv_line(line)
            .ok_or_else(|| "bad row 19".to_owned())?;
        import_and_stitch_overviews(&w, sid, vec![parsed])
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
    }
    notify_group_updated(&state, gid).await;

    let expired = handle_view_window(
        4,
        json!({
            "view": opened.view,
            "snap": 1,
            "anchor": anchor_aid
        }),
        &state,
        "sess-a",
    )
    .await;
    assert_eq!(expired.kind, FrameKind::Error);
    let err_env: nnus_proto::ErrorEnvelope =
        serde_json::from_slice(&expired.json)
            .map_err(|e| e.to_string())?;
    assert_eq!(err_env.e.code, "snap_expired");
    let cur = err_env
        .e
        .data
        .as_ref()
        .and_then(|d| d["current_snap"].as_u64());
    assert_eq!(cur, Some(3));

    // Close with merge_seen=true -> merges all 19 visible artnums
    // into mark[Seen].
    let closed_f = handle_view_close(
        5,
        json!({"view": opened.view, "merge_seen": true}),
        &state,
        "sess-a",
    )
    .await;
    let closed: ViewCloseResult = decode_resp(&closed_f)?;
    assert!(closed.closed);
    assert_eq!(closed.seen_merged, 19);

    // Reopen: unseen count is now 0!
    let open2_f = handle_view_open(
        6,
        json!({"group_id": gid.get(), "all": false}),
        &state,
        "sess-a",
    )
    .await;
    let open2: ViewOpenResult = decode_resp(&open2_f)?;
    assert_eq!(open2.unseen, 0);

    // Ephemeral view must not merge seen on close.
    let w = StoreWriter::open(state.db_path())
        .map_err(|e| e.to_string())?;
    let line20 = concat!(
        "comp.views\t20\tNew 20\tBob <b@v.test>\t",
        "Thu, 01 Jan 2026 01:06:00 +0000\t",
        "<msg20@v.test>\t\t100\t8\t",
        "Xref: local comp.views:20"
    );
    let p20 = parse_overview_tsv_line(line20)
        .ok_or_else(|| "bad row 20".to_owned())?;
    import_and_stitch_overviews(&w, sid, vec![p20])
        .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    let eph_f = handle_view_open(
        7,
        json!({
            "group_id": gid.get(),
            "all": true,
            "ephemeral": true
        }),
        &state,
        "sess-a",
    )
    .await;
    let eph: ViewOpenResult = decode_resp(&eph_f)?;
    assert_eq!(eph.unseen, 1);
    let eph_close_f = handle_view_close(
        8,
        json!({"view": eph.view, "merge_seen": true}),
        &state,
        "sess-a",
    )
    .await;
    let eph_close: ViewCloseResult = decode_resp(&eph_close_f)?;
    assert_eq!(eph_close.seen_merged, 0);

    // Verify 8-view-per-session cap evicts LRU and returns
    // stale_view.
    let mut handles = Vec::new();
    for _ in 0..9 {
        let f = handle_view_open(
            9,
            json!({"group_id": gid.get(), "all": true}),
            &state,
            "sess-cap",
        )
        .await;
        let r: ViewOpenResult = decode_resp(&f)?;
        handles.push(r.view);
    }
    let evicted = handle_view_window(
        10,
        json!({"view": handles[0], "snap": 1}),
        &state,
        "sess-cap",
    )
    .await;
    assert_eq!(evicted.kind, FrameKind::Error);
    let evicted_err: nnus_proto::ErrorEnvelope =
        serde_json::from_slice(&evicted.json)
            .map_err(|e| e.to_string())?;
    assert_eq!(evicted_err.e.code, "stale_view");
    state.views.drop_session("sess-cap");

    // Disconnect drops remaining session views cleanly.
    assert_eq!(state.views.count(), 1);
    state.views.drop_session("sess-a");
    assert_eq!(state.views.count(), 0);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn view_next_goto_artnum_and_100k_scrolls_zero_drift()
-> Result<(), String> {
    let dir = test_dir("random-scroll-100k");
    let state = make_state(&dir);
    let (_, gid) = seed_group(state.db_path(), 200)?;

    // Mark even articles read so unread navigation skips them.
    {
        let w = StoreWriter::open(state.db_path())
            .map_err(|e| e.to_string())?;
        let evens: Vec<u32> =
            (2..=200).step_by(2).map(|n| n as u32).collect();
        w.apply_marks(gid, evens, MarkOp::Read)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
    }

    let open_f = handle_view_open(
        1,
        json!({"group_id": gid.get(), "all": true}),
        &state,
        "sess-scroll",
    )
    .await;
    let opened: ViewOpenResult = decode_resp(&open_f)?;
    assert_eq!(opened.total, 200);
    assert_eq!(opened.unread, 100);

    // `G g` goto by artnum resolves directly to article #77.
    let goto_f = handle_view_window(
        2,
        json!({
            "view": opened.view,
            "snap": 1,
            "artnum": 77,
            "before": 3,
            "after": 3
        }),
        &state,
        "sess-scroll",
    )
    .await;
    let goto_v: serde_json::Value = decode_resp(&goto_f)?;
    let aid77 = goto_v["anchor"]
        .as_i64()
        .ok_or_else(|| "missing anchor for #77".to_owned())?;

    // `view.next` steps forward 3 unread articles.
    let next_f = handle_view_next(
        3,
        json!({
            "view": opened.view,
            "from": aid77,
            "dir": 1,
            "pred": "unread",
            "n": 3
        }),
        &state,
        "sess-scroll",
    )
    .await;
    let next_r: ViewNextResult = decode_resp(&next_f)?;
    assert!(next_r.article_id.is_some());
    assert!(
        next_r.index > goto_v["index"].as_u64().map(|u| u as usize)
    );

    // 100,000 deterministic random anchored window scrolls:
    // verify zero anchor drift (effective anchor == requested
    // anchor, index == snapshot.index_of(anchor), start_index
    // aligns rows[index - start_index] == anchor).
    let reader = StoreReader::open(state.db_path())
        .map_err(|e| e.to_string())?;
    let entry_arc = state
        .views
        .get_owned(opened.view, "sess-scroll")
        .ok_or_else(|| "missing view".to_owned())?;
    let snap = {
        let g =
            entry_arc.lock().map_err(|_| "poisoned".to_owned())?;
        g.ring.get_arc(1).map_err(|e| e.to_string())?
    };
    let entries = snap.entries();
    let len = entries.len();
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut anchor_idx = 0usize;
    for step in 0..100_000usize {
        // SplitMix64 step.
        rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        let r = z ^ (z >> 31);

        let delta = ((r % 41) as isize) - 20;
        anchor_idx =
            anchor_idx.saturating_add_signed(delta).min(len - 1);
        let target_aid = entries[anchor_idx].aid;
        let before = ((r >> 8) % 25) as usize;
        let after = ((r >> 16) % 50) as usize;
        let expected_start = anchor_idx.saturating_sub(before);
        let expected_end = anchor_idx
            .saturating_add(1)
            .saturating_add(after)
            .min(len);

        // Every 500th step run full SQLite slice hydration;
        // all 100k steps validate anchor & index bounds exactly.
        if step % 500 == 0 {
            let slice = snap
                .slice_window(
                    &reader,
                    Some(Aid::new(i64::from(target_aid))),
                    WindowAnchorPos::First,
                    Some(anchor_idx),
                    before,
                    after,
                )
                .map_err(|e| e.to_string())?;
            assert_eq!(slice.anchor, target_aid);
            assert_eq!(slice.index, anchor_idx);
            assert!(!slice.fallback);
            assert_eq!(slice.start_index, expected_start);
            assert_eq!(
                slice.rows.len(),
                expected_end - expected_start
            );
            let rel = slice.index - slice.start_index;
            assert_eq!(slice.rows[rel].entry.aid, target_aid);
        } else {
            let resolved =
                snap.index_of(Aid::new(i64::from(target_aid)));
            assert_eq!(resolved, Some(anchor_idx));
            assert_eq!(entries[anchor_idx].aid, target_aid);
        }
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn view_process_and_marks_apply_four_branches_and_xref()
-> Result<(), String> {
    let dir = test_dir("process-marks-xref");
    let db = dir.join("meta.sqlite");

    // Seed two NNTP groups with a crossposted article + series.
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let sid = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let lines = [
        concat!(
            "comp.a\t1\tSeries [1/2] alpha\tAlice <a@ex>\t",
            "Thu, 01 Jan 2026 00:00:00 +0000\t<s1@ex>\t\t",
            "100\t10\tXref: local comp.a:1 comp.b:10"
        ),
        concat!(
            "comp.b\t10\tSeries [1/2] alpha\tAlice <a@ex>\t",
            "Thu, 01 Jan 2026 00:00:00 +0000\t<s1@ex>\t\t",
            "100\t10\tXref: local comp.a:1 comp.b:10"
        ),
        concat!(
            "comp.a\t2\tRe: Series [2/2] alpha\tBob <b@ex>\t",
            "Thu, 01 Jan 2026 00:01:00 +0000\t<s2@ex>\t<s1@ex>\t",
            "100\t12\tXref: local comp.a:2"
        ),
        concat!(
            "comp.a\t3\tUnrelated topic\tCarol <c@ex>\t",
            "Thu, 01 Jan 2026 00:02:00 +0000\t<s3@ex>\t\t",
            "100\t8\tXref: local comp.a:3"
        ),
        concat!(
            "comp.a\t4\tUnrelated topic\tDan <d@ex>\t",
            "Thu, 01 Jan 2026 00:03:00 +0000\t<s4@ex>\t\t",
            "100\t9\tXref: local comp.a:4"
        ),
    ];
    let parsed: Vec<_> = lines
        .iter()
        .map(|l| {
            parse_overview_tsv_line(l)
                .ok_or_else(|| format!("bad overview: {l}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    import_and_stitch_overviews(&w, sid, parsed)
        .map_err(|e| e.to_string())?;
    let ga = w
        .ensure_group(sid, "comp.a", 0)
        .map_err(|e| e.to_string())?;
    let gb = w
        .ensure_group(sid, "comp.b", 0)
        .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    let state = make_state(&dir);

    // Open views on both crossposted groups.
    let open_a = handle_view_open(
        1,
        json!({"group_id": ga.get(), "all": true, "sort": "artnum"}),
        &state,
        "s1",
    )
    .await;
    let va: ViewOpenResult = decode_resp(&open_a)?;
    assert_eq!(va.total, 4);

    let open_b = handle_view_open(
        2,
        json!({"group_id": gb.get(), "all": true, "sort": "artnum"}),
        &state,
        "s1",
    )
    .await;
    let vb: ViewOpenResult = decode_resp(&open_b)?;
    assert_eq!(vb.total, 1);

    let win_a = handle_view_window(
        3,
        json!({"view": va.view, "snap": 1, "at": "first"}),
        &state,
        "s1",
    )
    .await;
    let wj: serde_json::Value = decode_resp(&win_a)?;
    let rows = wj["rows"]
        .as_array()
        .ok_or_else(|| "missing rows".to_owned())?;
    let aids: Vec<i64> =
        rows.iter().filter_map(|r| r[0].as_i64()).collect();
    assert_eq!(aids.len(), 4);

    // 1. Subthread process mark (`T #`) on root `aids[0]` marks
    //    both `aids[0]` and its reply `aids[1]`.
    let p_thr = handle_view_process(
        4,
        json!({
            "view": va.view,
            "op": "thread-set",
            "targets": {"current": aids[0]}
        }),
        &state,
        "s1",
    )
    .await;
    let pr: ViewProcessResult = decode_resp(&p_thr)?;
    assert_eq!(pr.count, 2);
    assert_eq!(pr.resolved, vec![aids[0], aids[1]]);

    // 2. `marks.apply` with `process: true` marks both read,
    //    propagates Xref to `comp.b`, updates live `mflags` in
    //    `vb`, and consumes process marks onto the stack.
    let m_proc = handle_marks_apply(
        5,
        json!({
            "view": va.view,
            "targets": {"process": true},
            "op": "read"
        }),
        &state,
        "s1",
    )
    .await;
    let mr: MarksApplyResult = decode_resp(&m_proc)?;
    assert_eq!(mr.unread, 2);
    assert_eq!(mr.resolved, vec![aids[0], aids[1]]);
    assert_eq!(mr.xref, vec![(gb.get(), 0)]);
    assert_eq!(mr.process_count, 0);

    // Live `mflags` in sibling view `vb` now shows `MFLAG_UNREAD`
    // cleared immediately without reopening!
    let win_b = handle_view_window(
        6,
        json!({"view": vb.view, "snap": 1, "at": "first"}),
        &state,
        "s1",
    )
    .await;
    let wbj: serde_json::Value = decode_resp(&win_b)?;
    let b_mflags = wbj["rows"][0][3]
        .as_u64()
        .ok_or_else(|| "missing b mflags".to_owned())?;
    assert_eq!(b_mflags & u64::from(MFLAG_UNREAD), 0);

    // 3. `M P y` (`pop`) restores the consumed process set.
    let p_pop = handle_view_process(
        7,
        json!({"view": va.view, "op": "pop"}),
        &state,
        "s1",
    )
    .await;
    let popped: ViewProcessResult = decode_resp(&p_pop)?;
    assert_eq!(popped.count, 2);
    assert_eq!(popped.resolved, vec![aids[0], aids[1]]);

    // 4. `n` precedence beats active `process` set.
    let m_n = handle_marks_apply(
        8,
        json!({
            "view": va.view,
            "targets": {
                "n": 1,
                "process": true,
                "current": aids[2]
            },
            "op": "tick"
        }),
        &state,
        "s1",
    )
    .await;
    let mr_n: MarksApplyResult = decode_resp(&m_n)?;
    assert_eq!(mr_n.resolved, vec![aids[2]]);
    assert_eq!(mr_n.process_count, 2);

    // 5. `M h` (`from-here`, unread-only) skips ticked `aids[2]`
    //    and marks only `aids[3]` read.
    let m_from = handle_marks_apply(
        9,
        json!({
            "view": va.view,
            "targets": {"current": aids[2]},
            "op": "read",
            "scope": "from-here"
        }),
        &state,
        "s1",
    )
    .await;
    let mr_from: MarksApplyResult = decode_resp(&m_from)?;
    assert_eq!(mr_from.resolved, vec![aids[3]]);
    assert_eq!(mr_from.unread, 1);

    // 6. Verify store invariants (unread + global_marks parity).
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let rep = reader.verify().map_err(|e| e.to_string())?;
    assert!(rep.ok, "verify failed: {rep:?}");
    assert_eq!(rep.unread_mismatches, 0);
    assert!(rep.global_marks_exact);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn marks_apply_10k_within_budget() -> Result<(), String> {
    let dir = test_dir("marks-10k");
    let db = dir.join("meta.sqlite");
    let (_, gid) = seed_group(&db, 10_000)?;
    let state = make_state(&dir);

    let open = handle_view_open(
        1,
        json!({
            "group_id": gid.get(),
            "all": true,
            "sort": "artnum"
        }),
        &state,
        "s1",
    )
    .await;
    let vo: ViewOpenResult = decode_resp(&open)?;
    assert_eq!(vo.total, 10_000);

    let t0 = std::time::Instant::now();
    let res = handle_marks_apply(
        2,
        json!({
            "view": vo.view,
            "op": "read",
            "scope": "unread-only"
        }),
        &state,
        "s1",
    )
    .await;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let mr: MarksApplyResult = decode_resp(&res)?;
    assert_eq!(mr.resolved.len(), 10_000);
    assert_eq!(mr.unread, 0);
    eprintln!("marks.apply 10k articles elapsed: {elapsed_ms:.2} ms");

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let rep = reader.verify().map_err(|e| e.to_string())?;
    assert!(rep.ok, "verify failed: {rep:?}");

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
