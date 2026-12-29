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

//! Integration tests for Summary threading (`view.thread`) and
//! sorting (`view.sort`) RPCs against a live `nnusd` daemon.

use std::path::{Path, PathBuf};

use nnus_core::{Aid, PackLoc};
use nnus_proto::FrameKind;
use nnus_store::{
    FetchedBodyUpdate, MarkOp, PackMetaUpdate, StoreReader,
    StoreWriter, parse_overview_tsv_line,
};
use nnus_test_support::harness::{
    RpcClient, TestDaemon, secure_temp_dir,
};
use nnus_thread::{
    MFLAG_EXPIRABLE, MFLAG_KILLED, MFLAG_TICKED, MFLAG_UNREAD,
    TFLAG_TREE_COLLAPSED, import_and_stitch_overviews,
};
use serde_json::{Value, json};

fn temp_dir(label: &str) -> Result<PathBuf, String> {
    secure_temp_dir("thread-sort-it", label)
}

fn window_aids(
    cli: &mut RpcClient,
    view: u64,
    snap: u64,
) -> Result<Vec<i64>, String> {
    let w = cli.call(
        "view.window",
        json!({
            "view": view,
            "snap": snap,
            "at": "first",
            "before": 0,
            "after": 100
        }),
    )?;
    let rows = w["rows"]
        .as_array()
        .ok_or_else(|| "missing rows".to_owned())?;
    Ok(rows.iter().filter_map(|r| r[0].as_i64()).collect())
}

fn seed_thread_lab(
    db: &Path,
) -> Result<(i64, i64, Vec<i64>), String> {
    let w = StoreWriter::open(db).map_err(|e| e.to_string())?;
    let sid = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;

    // Thread 1 (depth 0 -> 1 -> 2, plus sibling at depth 1):
    //   #1 root Charlie (t=100, 500 B, 100 L)
    //   #2 child of #1 Eve (t=120, 150 B, 20 L)
    //   #3 grandchild of #2 Frank (t=500, 100 B, 10 L) -> latest!
    //   #4 child of #1 Grace (t=140, 220 B, 25 L)
    // Thread 2 (singleton, crossposted to comp.xpost):
    //   #5 Alice (t=200, 900 B, 30 L), extra To: Zed, Keywords: zeta
    // Thread 3 (singleton):
    //   #6 Bob (t=300, 200 B, 80 L), extra To: Aaron, Keywords: alpha
    let lines = [
        concat!(
            "comp.lab\t1\tZebra root\tCharlie <c@ex>\t",
            "Thu, 01 Jan 2026 00:01:00 +0000\t<t1@ex>\t\t",
            "500\t100\tXref: local comp.lab:1 comp.xpost:1"
        ),
        concat!(
            "comp.xpost\t1\tZebra root\tCharlie <c@ex>\t",
            "Thu, 01 Jan 2026 00:01:00 +0000\t<t1@ex>\t\t",
            "500\t100\tXref: local comp.lab:1 comp.xpost:1"
        ),
        concat!(
            "comp.lab\t2\tRe: Zebra root\tEve <e@ex>\t",
            "Thu, 01 Jan 2026 00:02:00 +0000\t<t2@ex>\t<t1@ex>\t",
            "150\t20\tXref: local comp.lab:2"
        ),
        concat!(
            "comp.lab\t3\tRe: Zebra root\tFrank <f@ex>\t",
            "Thu, 01 Jan 2026 00:09:00 +0000\t<t3@ex>\t",
            "<t1@ex> <t2@ex>\t100\t10\tXref: local comp.lab:3"
        ),
        concat!(
            "comp.lab\t4\tRe: Zebra root\tGrace <g@ex>\t",
            "Thu, 01 Jan 2026 00:03:00 +0000\t<t4@ex>\t<t1@ex>\t",
            "220\t25\tXref: local comp.lab:4"
        ),
        concat!(
            "comp.lab\t5\tAlpha solo\tAlice <a@ex>\t",
            "Thu, 01 Jan 2026 00:04:00 +0000\t<t5@ex>\t\t",
            "900\t30\tXref: local comp.lab:5 comp.xpost:2"
        ),
        concat!(
            "comp.xpost\t2\tAlpha solo\tAlice <a@ex>\t",
            "Thu, 01 Jan 2026 00:04:00 +0000\t<t5@ex>\t\t",
            "900\t30\tXref: local comp.lab:5 comp.xpost:2"
        ),
        concat!(
            "comp.lab\t6\tRe: Beta solo\tBob <b@ex>\t",
            "Thu, 01 Jan 2026 00:05:00 +0000\t<t6@ex>\t\t",
            "200\t80\tXref: local comp.lab:6"
        ),
    ];
    let parsed: Vec<_> = lines
        .iter()
        .map(|l| {
            parse_overview_tsv_line(l)
                .ok_or_else(|| format!("bad tsv: {l}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    import_and_stitch_overviews(&w, sid, parsed)
        .map_err(|e| e.to_string())?;
    let gid = w
        .ensure_group(sid, "comp.lab", 0)
        .map_err(|e| e.to_string())?;
    let xgid = w
        .ensure_group(sid, "comp.xpost", 0)
        .map_err(|e| e.to_string())?;

    let r0 = StoreReader::open(db).map_err(|e| e.to_string())?;
    let mut aids = Vec::new();
    for mid in [
        "<t1@ex>", "<t2@ex>", "<t3@ex>", "<t4@ex>", "<t5@ex>",
        "<t6@ex>",
    ] {
        let a = r0
            .lookup_by_mid(mid)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("missing {mid}"))?
            .aid;
        aids.push(a);
    }
    drop(r0);

    w.ensure_zdict_row(0, "none", &[], "", 0)
        .map_err(|e| e.to_string())?;
    let pid = w.allocate_next_pack_id().map_err(|e| e.to_string())?;
    let pm = PackMetaUpdate {
        pack_id: pid,
        pool: 1,
        generation: 1,
        path: "/tmp/ts-extra.nnpk".to_owned(),
        dict_id: 0,
        level: 3,
        state: 0,
        frames: 2,
        bytes: 1100,
        live_frames: 2,
        live_bytes: 1100,
        sealed: None,
    };
    let loc1 = PackLoc::new(pid, 0).map_err(|e| e.to_string())?;
    let loc2 = PackLoc::new(pid, 8).map_err(|e| e.to_string())?;
    w.record_fetched_bodies(
        vec![
            FetchedBodyUpdate {
                aid: Aid::new(aids[4]),
                loc: loc1,
                body_h: [1u8; 16],
                bytes: 900,
                mime_class: None,
                extra: Some(
                    r#"{"to":"Zed <z@ex>","keywords":"zeta"}"#
                        .to_owned(),
                ),
            },
            FetchedBodyUpdate {
                aid: Aid::new(aids[5]),
                loc: loc2,
                body_h: [2u8; 16],
                bytes: 200,
                mime_class: None,
                extra: Some(
                    r#"{"to":"Aaron <aa@ex>","keywords":"alpha"}"#
                        .to_owned(),
                ),
            },
        ],
        Some(pm),
    )
    .map_err(|e| e.to_string())?;

    // Tick #5 ('!'), read #6 ('R').
    w.apply_marks(gid, vec![5], MarkOp::Tick)
        .map_err(|e| e.to_string())?;
    w.apply_marks(gid, vec![6], MarkOp::Read)
        .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;
    Ok((gid.get(), xgid.get(), aids))
}

#[test]
fn view_thread_collapse_nav_kill_toggle_and_rethread()
-> Result<(), String> {
    let dir = temp_dir("thread-ops")?;
    let db = dir.join("meta.sqlite");
    let sock = dir.join("nnusd.sock");
    let (gid, xgid, aids) = seed_thread_lab(&db)?;
    let _daemon = TestDaemon::start(&dir, &db, None, &sock, true)?;
    let mut cli = RpcClient::connect(
        &sock,
        "nnus-thread-sort-test",
        "thread-sess",
    )?;

    let open = cli.call(
        "view.open",
        json!({"group_id": gid, "all": true, "sort": "date"}),
    )?;
    let view = open["view"]
        .as_u64()
        .ok_or_else(|| "missing view".to_owned())?;
    assert_eq!(open["total"], 6);
    assert_eq!(
        window_aids(&mut cli, view, 1)?,
        vec![aids[0], aids[1], aids[2], aids[3], aids[4], aids[5]]
    );

    // 1. Arbitrary-depth collapse on depth-1 node #2 hides only #3!
    let c2 = cli.call(
        "view.thread",
        json!({
            "view": view,
            "op": "collapse",
            "article_id": aids[1]
        }),
    )?;
    assert_eq!(c2["changed"], true);
    assert_eq!(c2["total"], 5);
    let snap = c2["snap"]
        .as_u64()
        .ok_or_else(|| "missing snap".to_owned())?;
    assert_eq!(
        window_aids(&mut cli, view, snap)?,
        vec![aids[0], aids[1], aids[3], aids[4], aids[5]]
    );
    let win_c2 = cli.call(
        "view.window",
        json!({"view": view, "snap": snap, "anchor": aids[1]}),
    )?;
    let row_c2 = &win_c2["rows"][1];
    assert_ne!(
        row_c2[2].as_u64().unwrap_or(0)
            & u64::from(TFLAG_TREE_COLLAPSED),
        0
    );

    // 2. `T d` on collapsed node #2 auto-expands and enters #3!
    let d_exp = cli.call(
        "view.thread",
        json!({"view": view, "op": "down", "article_id": aids[1]}),
    )?;
    assert_eq!(d_exp["changed"], true);
    assert_eq!(d_exp["total"], 6);
    assert_eq!(d_exp["article_id"], aids[2]);
    assert_eq!(d_exp["remaining"], 0);

    // 3. Structural navigation: `T u` (#3 -> #2), `T n` (#2 -> #4),
    //    `T p` (#4 -> #2), `T o` (#4 -> #1), `T n` (#1 -> #5),
    //    boundary `T n` from #6 gives remaining == 1.
    let up = cli.call(
        "view.thread",
        json!({"view": view, "op": "up", "article_id": aids[2]}),
    )?;
    assert_eq!(up["article_id"], aids[1]);
    assert_eq!(up["remaining"], 0);

    let sib_n = cli.call(
        "view.thread",
        json!({"view": view, "op": "next", "article_id": aids[1]}),
    )?;
    assert_eq!(sib_n["article_id"], aids[3]);
    assert_eq!(sib_n["remaining"], 0);

    let sib_p = cli.call(
        "view.thread",
        json!({"view": view, "op": "prev", "article_id": aids[3]}),
    )?;
    assert_eq!(sib_p["article_id"], aids[1]);

    let top = cli.call(
        "view.thread",
        json!({"view": view, "op": "top", "article_id": aids[2]}),
    )?;
    assert_eq!(top["article_id"], aids[0]);

    let next_root = cli.call(
        "view.thread",
        json!({"view": view, "op": "next", "article_id": aids[0]}),
    )?;
    assert_eq!(next_root["article_id"], aids[4]);

    let end_n = cli.call(
        "view.thread",
        json!({"view": view, "op": "next", "article_id": aids[5]}),
    )?;
    assert_eq!(end_n["article_id"], aids[5]);
    assert_eq!(end_n["remaining"], 1);

    // 4. `T H` collapses all top-level threads (total 6 -> 3);
    //    `T S` expands all in O(1) (total 3 -> 6).
    let ha = cli.call(
        "view.thread",
        json!({
            "view": view,
            "op": "collapse-all",
            "article_id": aids[2]
        }),
    )?;
    assert_eq!(ha["total"], 3);
    assert_eq!(ha["article_id"], aids[0]);
    let sa = cli.call(
        "view.thread",
        json!({
            "view": view,
            "op": "expand-all",
            "article_id": aids[0]
        }),
    )?;
    assert_eq!(sa["total"], 6);

    // 5. `T k` 4-way marks:
    //    5a) default killed + hide_killed=true collapses subthread
    //        of #1, marks #1..#4 killed, propagates Xref to
    //        comp.xpost, and advances to next unread (#5).
    let k_def = cli.call(
        "view.thread",
        json!({
            "view": view,
            "op": "kill",
            "article_id": aids[0],
            "mark": "killed",
            "hide_killed": true
        }),
    )?;
    assert_eq!(k_def["total"], 3);
    assert_eq!(k_def["article_id"], aids[4]);
    let aff: Vec<i64> = k_def["affected"]
        .as_array()
        .ok_or_else(|| "missing affected".to_owned())?
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    assert_eq!(aff, vec![aids[0], aids[1], aids[2], aids[3]]);
    let xref = k_def["xref"]
        .as_array()
        .ok_or_else(|| "missing xref".to_owned())?;
    assert!(xref.iter().any(|p| p[0] == xgid && p[1] == 1));
    let ksnap = k_def["snap"].as_u64().unwrap_or(0);
    let w_k = cli.call(
        "view.window",
        json!({"view": view, "snap": ksnap, "anchor": aids[0]}),
    )?;
    assert_ne!(
        w_k["rows"][0][3].as_u64().unwrap_or(0)
            & u64::from(MFLAG_KILLED),
        0
    );

    //    5b) `C-u T k` (unread) expands #1 and clears marks on all
    //        4 articles (including previously hidden children!).
    let k_un = cli.call(
        "view.thread",
        json!({
            "view": view,
            "op": "kill",
            "article_id": aids[0],
            "mark": "unread"
        }),
    )?;
    assert_eq!(k_un["total"], 6);
    assert_eq!(k_un["article_id"], aids[0]);
    let usnap = k_un["snap"].as_u64().unwrap_or(0);
    let w_u = cli.call(
        "view.window",
        json!({"view": view, "snap": usnap, "anchor": aids[0]}),
    )?;
    for row_idx in 0..4 {
        assert_ne!(
            w_u["rows"][row_idx][3].as_u64().unwrap_or(0)
                & u64::from(MFLAG_UNREAD),
            0
        );
    }

    //    5c) `0 T k` (expirable) marks #2..#3 expirable, advances.
    let k_exp = cli.call(
        "view.thread",
        json!({
            "view": view,
            "op": "kill",
            "article_id": aids[1],
            "mark": "expirable",
            "hide_killed": false
        }),
    )?;
    assert_eq!(k_exp["article_id"], aids[3]);
    let esnap = k_exp["snap"].as_u64().unwrap_or(0);
    let w_e = cli.call(
        "view.window",
        json!({"view": view, "snap": esnap, "anchor": aids[1]}),
    )?;
    assert_ne!(
        w_e["rows"][1][3].as_u64().unwrap_or(0)
            & u64::from(MFLAG_EXPIRABLE),
        0
    );

    //    5d) `-1 T k` (ticked) ticks #2..#3 and stays on #2.
    let k_t = cli.call(
        "view.thread",
        json!({
            "view": view,
            "op": "kill",
            "article_id": aids[1],
            "mark": "ticked"
        }),
    )?;
    assert_eq!(k_t["article_id"], aids[1]);
    let tsnap = k_t["snap"].as_u64().unwrap_or(0);
    let w_t = cli.call(
        "view.window",
        json!({"view": view, "snap": tsnap, "anchor": aids[1]}),
    )?;
    assert_ne!(
        w_t["rows"][1][3].as_u64().unwrap_or(0)
            & u64::from(MFLAG_TICKED),
        0
    );

    // 6. Limit + `T T` toggle threading preserves active limit!
    let lim = cli.call(
        "view.limit.push",
        json!({"view": view, "op": "subject", "pattern": "Zebra"}),
    )?;
    assert_eq!(lim["total"], 4);

    let flat = cli.call(
        "view.thread",
        json!({
            "view": view,
            "op": "toggle-threading",
            "article_id": aids[0]
        }),
    )?;
    assert_eq!(flat["mode"], "flat");
    assert_eq!(flat["total"], 4);

    // `T t` forces threaded mode back on and rethreads the thread.
    let reth = cli.call(
        "view.thread",
        json!({
            "view": view,
            "op": "rethread",
            "article_id": aids[0]
        }),
    )?;
    assert_eq!(reth["mode"], "threaded");
    assert_eq!(reth["total"], 4);

    // Popping limit still works cleanly after `T T` + `T t`.
    let pop = cli.call("view.limit.pop", json!({"view": view}))?;
    assert_eq!(pop["total"], 6);
    Ok(())
}

fn sort_order(
    cli: &mut RpcClient,
    view: u64,
    params: Value,
) -> Result<Vec<i64>, String> {
    let r = cli.call("view.sort", params)?;
    let snap = r["snap"]
        .as_u64()
        .ok_or_else(|| "missing snap".to_owned())?;
    window_aids(cli, view, snap)
}

#[test]
fn view_sort_all_modes_limit_pop_and_score_unsupported()
-> Result<(), String> {
    let dir = temp_dir("sort-ops")?;
    let db = dir.join("meta.sqlite");
    let sock = dir.join("nnusd.sock");
    let (gid, _xgid, aids) = seed_thread_lab(&db)?;
    let _daemon = TestDaemon::start(&dir, &db, None, &sock, true)?;
    let mut cli = RpcClient::connect(
        &sock,
        "nnus-thread-sort-test",
        "sort-sess",
    )?;

    let open = cli.call(
        "view.open",
        json!({"group_id": gid, "all": true, "sort": "date"}),
    )?;
    let view = open["view"]
        .as_u64()
        .ok_or_else(|| "missing view".to_owned())?;

    // 1. MostRecentDate descending (Thread1 max t=09:00, Bob 05:00,
    //    Alice 04:00; within Thread1 children: #2 (subtree max 09:00)
    //    before #4 (03:00)).
    assert_eq!(
        sort_order(
            &mut cli,
            view,
            json!({
                "view": view,
                "by": "most-recent-date"
            })
        )?,
        vec![aids[0], aids[1], aids[2], aids[3], aids[5], aids[4]]
    );

    // 2. MostRecentNumber descending (#6 max=6, #5 max=5, T1 max=4).
    assert_eq!(
        sort_order(
            &mut cli,
            view,
            json!({
                "view": view,
                "by": "most-recent-number"
            })
        )?,
        vec![aids[5], aids[4], aids[0], aids[3], aids[1], aids[2]]
    );

    // 3. Author asc: Alice (#5), Bob (#6), Charlie (#1->#2->#3,#4).
    assert_eq!(
        sort_order(
            &mut cli,
            view,
            json!({"view": view, "by": "author"})
        )?,
        vec![aids[4], aids[5], aids[0], aids[1], aids[2], aids[3]]
    );

    // 4. Subject asc (`Re:` stripped): Alpha (#5), Beta (#6), Zebra.
    assert_eq!(
        sort_order(
            &mut cli,
            view,
            json!({"view": view, "by": "subject"})
        )?,
        vec![aids[4], aids[5], aids[0], aids[1], aids[2], aids[3]]
    );

    // 5. Lines asc: #5 (30), #6 (80), #1 (100; kids #2=20, #4=25).
    assert_eq!(
        sort_order(
            &mut cli,
            view,
            json!({"view": view, "by": "lines"})
        )?,
        vec![aids[4], aids[5], aids[0], aids[1], aids[2], aids[3]]
    );

    // 6. Chars ascending: #6 (200), #1 (500), #5 (900).
    assert_eq!(
        sort_order(
            &mut cli,
            view,
            json!({"view": view, "by": "chars"})
        )?,
        vec![aids[5], aids[0], aids[1], aids[2], aids[3], aids[4]]
    );

    // 7. Newsgroups: "comp.lab" (#6) < "comp.lab,comp.xpost" (#1,#5).
    let ng = sort_order(
        &mut cli,
        view,
        json!({"view": view, "by": "newsgroups"}),
    )?;
    assert_eq!(ng[0], aids[5]);

    // 8. Recipient (`extra.to`): Aaron (#6), Zed (#5), NULL last.
    let rcpt = cli.call(
        "view.sort",
        json!({"view": view, "by": "recipient"}),
    )?;
    assert_eq!(rcpt["unknown"], 4);
    assert_eq!(
        window_aids(
            &mut cli,
            view,
            rcpt["snap"].as_u64().unwrap_or(0)
        )?,
        vec![aids[5], aids[4], aids[0], aids[1], aids[2], aids[3]]
    );

    // 8b. Recipient reversed: Zed (#5), Aaron (#6), NULL still last.
    assert_eq!(
        sort_order(
            &mut cli,
            view,
            json!({
                "view": view,
                "by": "recipient",
                "reverse": true
            })
        )?,
        vec![aids[4], aids[5], aids[0], aids[1], aids[2], aids[3]]
    );

    // 9. Extra header (`Keywords`): alpha (#6), zeta (#5), NULL LAST!
    assert_eq!(
        sort_order(
            &mut cli,
            view,
            json!({
                "view": view,
                "by": "extra",
                "header": "Keywords"
            })
        )?,
        vec![aids[5], aids[4], aids[0], aids[1], aids[2], aids[3]]
    );

    // 10. Marks: ' ' (#1..#4) < '!' (#5) < 'R' (#6).
    assert_eq!(
        sort_order(
            &mut cli,
            view,
            json!({"view": view, "by": "marks"})
        )?,
        vec![aids[0], aids[1], aids[2], aids[3], aids[4], aids[5]]
    );

    // 11. Random deterministic with seed, reversed flips order.
    let r1 = sort_order(
        &mut cli,
        view,
        json!({
            "view": view,
            "by": "random",
            "seed": 42
        }),
    )?;
    let r2 = sort_order(
        &mut cli,
        view,
        json!({
            "view": view,
            "by": "random",
            "seed": 42
        }),
    )?;
    assert_eq!(r1, r2);
    assert_eq!(r1.len(), 6);

    // 12. Original restores initial `date` ascending order.
    assert_eq!(
        sort_order(
            &mut cli,
            view,
            json!({"view": view, "by": "original"})
        )?,
        vec![aids[0], aids[1], aids[2], aids[3], aids[4], aids[5]]
    );

    // 13. Sort while limited, then pop limit keeps active sort!
    let _ = cli.call(
        "view.limit.push",
        json!({"view": view, "op": "author", "pattern": "Alice|Bob"}),
    )?;
    let s_lim = cli.call(
        "view.sort",
        json!({"view": view, "by": "author", "reverse": true}),
    )?;
    assert_eq!(
        window_aids(
            &mut cli,
            view,
            s_lim["snap"].as_u64().unwrap_or(0)
        )?,
        vec![aids[5], aids[4]]
    );
    let popped = cli.call("view.limit.pop", json!({"view": view}))?;
    assert_eq!(
        window_aids(
            &mut cli,
            view,
            popped["snap"].as_u64().unwrap_or(0)
        )?,
        // Reversed author: Charlie (#1..), Bob (#6), Alice (#5).
        vec![aids[0], aids[3], aids[1], aids[2], aids[5], aids[4]]
    );

    // 14. Score returns `unsupported`.
    let (kind, body) = cli.call_raw(
        "view.sort",
        json!({"view": view, "by": "score"}),
    )?;
    assert_eq!(kind, FrameKind::Error);
    assert_eq!(body["e"]["code"], "unsupported");

    Ok(())
}
