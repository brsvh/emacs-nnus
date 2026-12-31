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

//! Daemon integration tests for Group, Topic, and Server lifecycle
//! RPCs, duplex events, browse pagination, and config sync.

use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::process::Command;
use std::time::{Duration, Instant};

use nnus_proto::{FrameKind, RawFrame};
use nnus_test_support::daemon_guard::{DaemonGuard, make_temp_dir};
use nnus_test_support::harness::find_bin;

#[tokio::test]
async fn daemon_group_rpcs_and_duplex_events_work_end_to_end()
-> Result<(), String> {
    use nnus_proto::{
        EventEnvelope, HelloParams, PROTOCOL_VERSION,
        RequestEnvelope, ResponseEnvelope,
    };
    use nnus_store::{MarkOp, StoreWriter};
    use nnus_test_support::mock_nntp::{
        MockArticle, MockGroup, MockNntpServer, MockNntpState,
    };

    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    let mut st = MockNntpState::default();
    let mut g1 = MockGroup {
        low: 1,
        high: 3,
        status: Some("y".to_owned()),
        description: Some("Rust systems newsgroup".to_owned()),
        ..Default::default()
    };
    for n in 1..=3u32 {
        g1.articles.insert(
            n,
            MockArticle {
                num: n,
                subject: format!("Post {n}"),
                from: "Alice <a@ex>".to_owned(),
                date: "Fri, 26 Dec 2026 01:00:00 +0000".to_owned(),
                message_id: format!("<g1-{n}@ex>"),
                references: String::new(),
                bytes: 120,
                lines: 4,
                xref: None,
            },
        );
    }
    st.groups.insert("comp.lang.rust".to_owned(), g1);

    let mut g2 = MockGroup {
        low: 1,
        high: 1,
        status: Some("m".to_owned()),
        description: Some("Emacs development".to_owned()),
        ..Default::default()
    };
    g2.articles.insert(
        1,
        MockArticle {
            num: 1,
            subject: "Emacs 32".to_owned(),
            from: "Bob <b@ex>".to_owned(),
            date: "Fri, 26 Dec 2026 02:00:00 +0000".to_owned(),
            message_id: "<g2-1@ex>".to_owned(),
            references: String::new(),
            bytes: 100,
            lines: 3,
            xref: None,
        },
    );
    st.groups.insert("gmane.emacs.devel".to_owned(), g2);

    let mock =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;
    let endpoint = mock.endpoint();

    let root = make_temp_dir(&env::temp_dir(), "group-rpc")?;
    let db = root.join("meta.sqlite");
    let sock = root.join("nnusd.sock");

    let (gid1, gid2) = tokio::task::spawn_blocking({
        let db_p = db.clone();
        let ep = endpoint.clone();
        move || -> Result<(i64, i64), String> {
            let w = StoreWriter::open(&db_p)
                .map_err(|e| e.to_string())?;
            let cfg =
                serde_json::json!({ "endpoint": ep }).to_string();
            let sid = w
                .ensure_server("nntp", "mock", &cfg)
                .map_err(|e| e.to_string())?;
            let g1 = w
                .ensure_group(sid, "comp.lang.rust", 0)
                .map_err(|e| e.to_string())?;
            let g2 = w
                .ensure_group(sid, "gmane.emacs.devel", 0)
                .map_err(|e| e.to_string())?;
            w.apply_marks(g2, vec![1], MarkOp::Dormant)
                .map_err(|e| e.to_string())?;
            w.shutdown().map_err(|e| e.to_string())?;
            Ok((g1.get(), g2.get()))
        }
    })
    .await
    .map_err(|e| e.to_string())??;

    let mut daemon = DaemonGuard::spawn_with_db(
        &nnusd,
        &sock,
        Some(&db),
        None,
        &root,
        root.clone(),
    )?;

    // 1. group.list via nnusctl rpc
    let list_out = tokio::task::spawn_blocking({
        let ctl = nnusctl.clone();
        let sk = sock.clone();
        move || {
            Command::new(&ctl)
                .args(["rpc", "--socket"])
                .arg(&sk)
                .args(["group.list", r#"{"max_level":5}"#])
                .output()
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    assert!(
        list_out.status.success(),
        "group.list failed: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_json: serde_json::Value =
        serde_json::from_slice(&list_out.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(list_json["cols"].as_array().map(Vec::len), Some(14));
    assert_eq!(list_json["rows"].as_array().map(Vec::len), Some(2));

    // 2. group.describe --refresh via nnusctl rpc returns cached
    //    rows immediately plus background job IDs; wait briefly for
    //    the job to persist descriptions and re-query cached rows.
    let desc_out = tokio::task::spawn_blocking({
        let ctl = nnusctl.clone();
        let sk = sock.clone();
        move || {
            Command::new(&ctl)
                .args(["rpc", "--socket"])
                .arg(&sk)
                .args([
                    "group.describe",
                    r#"{"groups":"all","refresh":true}"#,
                ])
                .output()
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    assert!(
        desc_out.status.success(),
        "group.describe failed: {}",
        String::from_utf8_lossy(&desc_out.stderr)
    );
    let desc_json: serde_json::Value =
        serde_json::from_slice(&desc_out.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(desc_json["rows"].as_array().map(Vec::len), Some(2));
    assert!(
        !desc_json["jobs"].as_array().is_none_or(Vec::is_empty),
        "expected async describe job: {desc_json}"
    );
    let mut described = false;
    for _ in 0..40 {
        let check_out = tokio::task::spawn_blocking({
            let ctl = nnusctl.clone();
            let sk = sock.clone();
            move || {
                Command::new(&ctl)
                    .args(["rpc", "--socket"])
                    .arg(&sk)
                    .args([
                        "group.describe",
                        r#"{"groups":"all","refresh":false}"#,
                    ])
                    .output()
            }
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        let check_v: serde_json::Value =
            serde_json::from_slice(&check_out.stdout)
                .map_err(|e| e.to_string())?;
        if check_v["rows"][0][1] == "Rust systems newsgroup" {
            described = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(described, "background group.describe did not finish");

    // 3. Persistent UDS client invokes sync.now and receives
    //    unsolicited job.state + sync.progress + group.counts events.
    let (saw_done, saw_counts, saw_progress) =
        tokio::task::spawn_blocking({
            let sk = sock.clone();
            move || -> Result<(bool, bool, bool), String> {
                let mut stream = UnixStream::connect(&sk)
                    .map_err(|e| e.to_string())?;
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .map_err(|e| e.to_string())?;
                let hello = RequestEnvelope {
                    i: 1,
                    m: "hello".to_owned(),
                    p: serde_json::to_value(HelloParams {
                        proto: PROTOCOL_VERSION,
                        client: "test".to_owned(),
                        emacs: None,
                        session: "evt-test-1".to_owned(),
                    })
                    .map_err(|e| e.to_string())?,
                };
                RawFrame::from_json(
                    FrameKind::Request,
                    &hello,
                    Vec::new(),
                )
                .map_err(|e| e.to_string())?
                .write_to(&mut stream)
                .map_err(|e| e.to_string())?;
                let hr = RawFrame::read_from(&mut stream)
                    .map_err(|e| e.to_string())?
                    .ok_or("eof on hello")?;
                assert_eq!(hr.kind, FrameKind::Response);

                let sync_req = RequestEnvelope {
                    i: 2,
                    m: "sync.now".to_owned(),
                    p: serde_json::json!({"groups": [gid1, gid2]}),
                };
                RawFrame::from_json(
                    FrameKind::Request,
                    &sync_req,
                    Vec::new(),
                )
                .map_err(|e| e.to_string())?
                .write_to(&mut stream)
                .map_err(|e| e.to_string())?;

                let mut got_reply = false;
                let mut saw_done = false;
                let mut saw_counts = false;
                let mut saw_progress = false;
                let deadline =
                    Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline
                    && !(got_reply && saw_done && saw_counts)
                {
                    let f = RawFrame::read_from(&mut stream)
                        .map_err(|e| e.to_string())?
                        .ok_or("eof waiting events")?;
                    match f.kind {
                        FrameKind::Response => {
                            let r: ResponseEnvelope =
                                serde_json::from_slice(&f.json)
                                    .map_err(|e| e.to_string())?;
                            if r.i == 2 {
                                got_reply = true;
                            }
                        }
                        FrameKind::Event => {
                            let ev: EventEnvelope =
                                serde_json::from_slice(&f.json)
                                    .map_err(|e| e.to_string())?;
                            if ev.m == "job.state"
                                && ev.p["state"] == "done"
                            {
                                saw_done = true;
                            } else if ev.m == "group.counts" {
                                saw_counts = true;
                            } else if ev.m == "sync.progress" {
                                saw_progress = true;
                            }
                        }
                        other => {
                            return Err(format!(
                                "unexpected frame {other:?}"
                            ));
                        }
                    }
                }
                Ok((saw_done, saw_counts, saw_progress))
            }
        })
        .await
        .map_err(|e| e.to_string())??;
    assert!(saw_done, "expected job.state=done event");
    assert!(saw_counts, "expected group.counts event");
    assert!(saw_progress, "expected sync.progress event");

    // 4. Verify group.list reflects synced unread=3 and dormant_only
    let post_list = tokio::task::spawn_blocking({
        let ctl = nnusctl.clone();
        let sk = sock.clone();
        move || {
            Command::new(&ctl)
                .args(["rpc", "--socket"])
                .arg(&sk)
                .args([
                    "group.list",
                    r#"{"max_level":5,"with_desc":true}"#,
                ])
                .output()
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    assert!(post_list.status.success());
    let pj: serde_json::Value =
        serde_json::from_slice(&post_list.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(pj["rows"][0][2], 3);
    assert_eq!(pj["rows"][0][4], 3);
    assert_eq!(pj["rows"][0][10], "Rust systems newsgroup");

    // 5. group.backfill returns job handle cleanly
    let bf_out = tokio::task::spawn_blocking({
        let ctl = nnusctl.clone();
        let sk = sock.clone();
        move || {
            Command::new(&ctl)
                .args(["rpc", "--socket"])
                .arg(&sk)
                .args([
                    "group.backfill",
                    &format!(r#"{{"group_id":{gid1},"count":10}}"#),
                ])
                .output()
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    assert!(
        bf_out.status.success(),
        "group.backfill failed: {}",
        String::from_utf8_lossy(&bf_out.stderr)
    );
    let bfj: serde_json::Value =
        serde_json::from_slice(&bf_out.stdout)
            .map_err(|e| e.to_string())?;
    assert!(bfj["job"].as_u64().is_some());

    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);
    Ok(())
}

#[test]
fn daemon_group_management_rpcs_persist_and_verify()
-> Result<(), String> {
    let root = make_temp_dir(&env::temp_dir(), "daemon-group-mgt")?;
    let db = root.join("meta.sqlite");
    let sock = root.join("nnusd.sock");
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    // Seed groups and articles.
    let (g_z, g_a, g_m) = {
        let w = nnus_store::StoreWriter::open(&db)
            .map_err(|e| e.to_string())?;
        let srv = w
            .ensure_server("nntp", "local-mock", "{}")
            .map_err(|e| e.to_string())?;
        let gz = w
            .ensure_group_with_level(srv, "z.news", 0, 3)
            .map_err(|e| e.to_string())?;
        let ga = w
            .ensure_group_with_level(srv, "a.news", 0, 2)
            .map_err(|e| e.to_string())?;
        let gm = w
            .ensure_group_with_level(srv, "m.news", 0, 4)
            .map_err(|e| e.to_string())?;
        let rows = vec![
            nnus_store::OverviewRow::from_fields(
                nnus_store::OverviewFields {
                    group_name: "a.news",
                    num: 1,
                    subject: "First".to_owned(),
                    author: "a@x".to_owned(),
                    date_raw: "",
                    mid_raw: "<m1@x>",
                    refs_raw: "",
                    bytes: Some(20),
                    lines: Some(2),
                },
            )
            .ok_or("row 1")?,
            nnus_store::OverviewRow::from_fields(
                nnus_store::OverviewFields {
                    group_name: "a.news",
                    num: 2,
                    subject: "Second".to_owned(),
                    author: "b@x".to_owned(),
                    date_raw: "",
                    mid_raw: "<m2@x>",
                    refs_raw: "",
                    bytes: Some(20),
                    lines: Some(2),
                },
            )
            .ok_or("row 2")?,
        ];
        let _ = w
            .import_overviews(srv, rows)
            .map_err(|e| e.to_string())?;
        let _ = w
            .apply_marks(ga, vec![2], nnus_store::MarkOp::Tick)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
        (gz.get(), ga.get(), gm.get())
    };

    let mut daemon = DaemonGuard::spawn_with_db(
        &nnusd,
        &sock,
        Some(&db),
        None,
        &root,
        root.join("unused-cleanup-1"),
    )?;

    fn run_rpc(
        ctl: &std::path::Path,
        sock: &std::path::Path,
        method: &str,
        params: &str,
    ) -> Result<serde_json::Value, String> {
        let out = Command::new(ctl)
            .args(["rpc", "--socket"])
            .arg(sock)
            .args([method, params])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(
                String::from_utf8_lossy(&out.stderr).into_owned()
            );
        }
        serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
    }
    let rpc = |m: &str, p: &str| run_rpc(&nnusctl, &sock, m, p);

    // 1. Toggle subscription 3 -> 6 -> 3 via group.level.
    let lv1 = rpc(
        "group.level",
        &format!(r#"{{"targets":[{g_z}],"toggle":true}}"#),
    )?;
    assert_eq!(lv1["rows"][0][1], 6);
    let lv2 = rpc(
        "group.level",
        &format!(r#"{{"targets":[{g_z}],"toggle":true}}"#),
    )?;
    assert_eq!(lv2["rows"][0][1], 3);

    // 2. Subscribe new group via group.subscribe.
    let sub = rpc(
        "group.subscribe",
        r#"{"server":"local-mock","names":["b.news"],"level":3}"#,
    )?;
    assert_eq!(sub["rows"][0][1], "b.news");
    assert_eq!(sub["rows"][0][2], 3);

    // 3. Sort alphabetically; score returns unsupported.
    let _ = rpc("group.sort", r#"{"by":"alphabet"}"#)?;
    let list1 =
        rpc("group.list", r#"{"min_level":1,"max_level":9}"#)?;
    let names1: Vec<&str> = list1["rows"]
        .as_array()
        .ok_or("rows")?
        .iter()
        .filter_map(|r| r[5].as_str())
        .collect();
    assert_eq!(names1, vec!["a.news", "b.news", "m.news", "z.news"]);

    let score_err = rpc("group.sort", r#"{"by":"score"}"#);
    assert!(
        score_err.as_ref().is_err_and(|e| e.contains("unsupported")),
        "expected unsupported error, got {score_err:?}"
    );

    // 4. Kill m.news and yank it back before a.news.
    let k = rpc("group.kill", &format!(r#"{{"targets":[{g_m}]}}"#))?;
    assert_eq!(k["killed"], serde_json::json!([g_m]));
    let y = rpc(
        "group.yank",
        &format!(r#"{{"before":{g_a},"count":1}}"#),
    )?;
    assert_eq!(y["rows"][0][0], g_m);
    assert_eq!(y["rows"][0][1], 4);
    assert_eq!(y["rows"][0][2], 1);

    // 5. Move z.news up by 1 via group.move.
    let _ = rpc(
        "group.move",
        &format!(r#"{{"group_id":{g_z},"delta":-1}}"#),
    )?;

    // 6. Catchup c (keeps tick), C (clears tick), M-c (clears all).
    let c1 = rpc(
        "group.catchup",
        &format!(r#"{{"targets":[{g_a}],"all":false}}"#),
    )?;
    assert_eq!(c1["rows"][0][1], 1);
    let c2 = rpc(
        "group.catchup",
        &format!(r#"{{"targets":[{g_a}],"all":true}}"#),
    )?;
    assert_eq!(c2["rows"][0][1], 0);
    let cl = rpc(
        "group.catchup",
        &format!(r#"{{"targets":[{g_a}],"clear":true}}"#),
    )?;
    assert_eq!(cl["rows"][0][1], 2);

    // 7. Restart daemon and confirm persisted pos order survives.
    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);
    let mut daemon2 = DaemonGuard::spawn_with_db(
        &nnusd,
        &sock,
        Some(&db),
        None,
        &root,
        root.clone(),
    )?;
    let out2 = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["group.list", r#"{"min_level":1,"max_level":9}"#])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(out2.status.success());
    let list2: serde_json::Value =
        serde_json::from_slice(&out2.stdout)
            .map_err(|e| e.to_string())?;
    let names2: Vec<&str> = list2["rows"]
        .as_array()
        .ok_or("rows2")?
        .iter()
        .filter_map(|r| r[5].as_str())
        .collect();
    assert_eq!(names2, vec!["m.news", "a.news", "z.news", "b.news"]);

    let code2 = daemon2.stop_gracefully()?;
    assert_eq!(code2, 0);

    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;
    let vr = reader.verify().map_err(|e| e.to_string())?;
    assert!(vr.ok, "store verify failed: {vr:?}");
    Ok(())
}

#[test]
fn daemon_topic_rpcs_persist_and_enforce_invariants()
-> Result<(), String> {
    let root = make_temp_dir(&env::temp_dir(), "daemon-topic-rpcs")?;
    let db = root.join("meta.sqlite");
    let sock = root.join("nnusd.sock");
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    let (g1, g2, g3) = {
        let w = nnus_store::StoreWriter::open(&db)
            .map_err(|e| e.to_string())?;
        let srv = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let g1 = w
            .ensure_group(srv, "gmane.emacs.devel", 0)
            .map_err(|e| e.to_string())?;
        let g2 = w
            .ensure_group(srv, "gmane.emacs.orgmode", 0)
            .map_err(|e| e.to_string())?;
        let g3 = w
            .ensure_group(srv, "gmane.lang.rust", 0)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
        (g1.get(), g2.get(), g3.get())
    };

    let mut daemon = DaemonGuard::spawn_with_db(
        &nnusd,
        &sock,
        Some(&db),
        None,
        &root,
        root.clone(),
    )?;

    let rpc = |method: &str, params: &str| -> Result<_, String> {
        let out = Command::new(&nnusctl)
            .args(["rpc", "--socket"])
            .arg(&sock)
            .args([method, params])
            .output()
            .map_err(|e| format!("rpc {method}: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "rpc {method} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        let val: serde_json::Value =
            serde_json::from_slice(&out.stdout)
                .map_err(|e| format!("parse {method}: {e}"))?;
        Ok(val)
    };

    // 1. Create topics and verify indent / cycle rejection.
    let t_root =
        rpc("topic.create", r#"{"name":"Root"}"#)?["topic_id"]
            .as_i64()
            .ok_or("t_root")?;
    let t_dev = rpc("topic.create", r#"{"name":"Dev"}"#)?["topic_id"]
        .as_i64()
        .ok_or("t_dev")?;
    let t_sub = rpc(
        "topic.create",
        &format!(r#"{{"name":"Sub","parent":{t_dev}}}"#),
    )?["topic_id"]
        .as_i64()
        .ok_or("t_sub")?;

    // Indent Dev under Root (dir: 1), then reject cycle Root -> Sub.
    let ind = rpc(
        "topic.indent",
        &format!(r#"{{"topic_id":{t_dev},"dir":1}}"#),
    )?;
    assert_eq!(ind["parent"], serde_json::json!(t_root));
    let cyc = rpc(
        "topic.indent",
        &format!(r#"{{"topic_id":{t_root},"parent":{t_sub}}}"#),
    );
    assert!(
        cyc.as_ref().is_err_and(|e| e.contains("invalid_params")),
        "expected cycle rejection, got {cyc:?}"
    );

    // Rename Sub -> Emacs.
    let _ = rpc(
        "topic.rename",
        &format!(r#"{{"topic_id":{t_sub},"name":"Emacs"}}"#),
    )?;

    // 2. Pattern move emacs groups to Emacs, copy g1 to Root,
    // then remove g1 only from Emacs (T D).
    let mv = rpc(
        "topic.move",
        &format!(r#"{{"pattern":"*emacs*","to":{t_sub}}}"#),
    )?;
    assert_eq!(mv["moved"], serde_json::json!([g1, g2]));
    let _ = rpc(
        "topic.move",
        &format!(r#"{{"targets":[{g1}],"to":{t_root},"copy":true}}"#),
    )?;
    let _ = rpc(
        "topic.move",
        &format!(r#"{{"targets":[{g1}],"from":{t_sub},"to":null}}"#),
    )?;
    let _ = rpc(
        "topic.move",
        &format!(r#"{{"targets":[{g3}],"to":{t_dev}}}"#),
    )?;

    // 3. Delete Dev -> Emacs reparents to Root, g3 migrates to Root.
    let _ =
        rpc("topic.delete", &format!(r#"{{"topic_id":{t_dev}}}"#))?;

    // 4. Toggle hidden on Root and toggle show_empty.
    let hide_req = serde_json::json!({
        "topic_id": t_root,
        "hidden": "toggle",
        "show_empty": "toggle",
    })
    .to_string();
    let h1 = rpc("topic.hide", &hide_req)?;
    assert_eq!(h1["hidden"], serde_json::json!(true));
    assert_eq!(h1["show_empty"], serde_json::json!(false));

    // 5. Restart daemon and confirm hidden + reparenting persisted.
    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);
    let mut daemon2 = DaemonGuard::spawn_with_db(
        &nnusd,
        &sock,
        Some(&db),
        None,
        &root,
        root.clone(),
    )?;
    let out2 = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["topic.list", "{}"])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(out2.status.success());
    let list2: serde_json::Value =
        serde_json::from_slice(&out2.stdout)
            .map_err(|e| e.to_string())?;
    let rows = list2["rows"].as_array().ok_or("topic rows")?;
    assert_eq!(rows.len(), 2);
    let root_row = rows
        .iter()
        .find(|r| r[0].as_i64() == Some(t_root))
        .ok_or("root row")?;
    assert_eq!(root_row[4], serde_json::json!(true));
    let emacs_row = rows
        .iter()
        .find(|r| r[0].as_i64() == Some(t_sub))
        .ok_or("emacs row")?;
    assert_eq!(emacs_row[1], serde_json::json!(t_root));
    assert_eq!(emacs_row[2], serde_json::json!("Emacs"));

    let members = list2["members"].as_array().ok_or("members")?;
    let root_members: Vec<i64> = members
        .iter()
        .filter(|m| m[0].as_i64() == Some(t_root))
        .filter_map(|m| m[1].as_i64())
        .collect();
    assert_eq!(root_members, vec![g1, g3]);
    let emacs_members: Vec<i64> = members
        .iter()
        .filter(|m| m[0].as_i64() == Some(t_sub))
        .filter_map(|m| m[1].as_i64())
        .collect();
    assert_eq!(emacs_members, vec![g2]);

    let code2 = daemon2.stop_gracefully()?;
    assert_eq!(code2, 0);

    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;
    let vr = reader.verify().map_err(|e| e.to_string())?;
    assert!(vr.ok, "store verify failed: {vr:?}");
    Ok(())
}

#[test]
fn daemon_startup_syncs_config_and_maps_auth_failed()
-> Result<(), String> {
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };
    let root = make_temp_dir(&env::temp_dir(), "cfg-auth")?;
    let db = root.join("meta.sqlite");
    let sock = root.join("nnusd.sock");
    let cfg_file = root.join("config.toml");

    // Pre-create server "ext-ro" and one subscribed group to confirm
    // `ON CONFLICT(name) DO UPDATE` preserves `server.id` and FKs.
    let (orig_sid, orig_gid) = {
        let w = nnus_store::StoreWriter::open(&db)
            .map_err(|e| e.to_string())?;
        let sid = w
            .ensure_server(
                "nntp",
                "ext-ro",
                r#"{"endpoint":"old:1"}"#,
            )
            .map_err(|e| e.to_string())?;
        let gid = w
            .ensure_group(sid, "comp.test", 0)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
        (sid.get(), gid.get())
    };

    // Configure an external server with auth metadata so `server`
    // config syncs redacted JSON (without leaking the username).
    let cfg_toml = concat!(
        "[servers.ext-ro]\n",
        "kind = \"nntp\"\n",
        "host = \"news.example.invalid\"\n",
        "port = 563\n",
        "tls = \"implicit\"\n",
        "max_conns = 2\n",
        "overview_depth = 200\n",
        "[servers.ext-ro.auth]\n",
        "provider = \"command\"\n",
        "argv = [\"false\"]\n",
        "username = \"secret-user-should-not-leak\"\n"
    );
    fs::write(&cfg_file, cfg_toml).map_err(|e| e.to_string())?;

    let mut daemon = DaemonGuard::spawn_with_config(
        &nnusd,
        &sock,
        Some(&db),
        Some(&cfg_file),
        None,
        &root,
        root.clone(),
    )?;

    // Verify `server.id` was preserved and no username leaked to DB.
    {
        let reader = nnus_store::StoreReader::open(&db)
            .map_err(|e| e.to_string())?;
        let servers =
            reader.server_list().map_err(|e| e.to_string())?;
        let srv = servers
            .iter()
            .find(|s| s.name == "ext-ro")
            .ok_or("missing synced ext-ro server")?;
        assert_eq!(srv.id, orig_sid);
        assert_eq!(srv.group_count, 1);
        assert!(
            !srv.config.contains("secret-user-should-not-leak"),
            "username leaked into server.config: {}",
            srv.config
        );
        let parsed_cfg: nnus_core::RedactedServerConfig =
            serde_json::from_str(&srv.config)
                .map_err(|e| e.to_string())?;
        assert_eq!(parsed_cfg.host, "news.example.invalid");
        assert_eq!(parsed_cfg.port, 563);
        assert_eq!(
            parsed_cfg.auth.as_ref().map(|a| a.provider.as_str()),
            Some("command")
        );
        assert!(reader.verify().map_err(|e| e.to_string())?.ok);
    }

    // Also test direct auth_failed mapping when DB row requires auth
    // missing from config.toml (no network DNS dependency).
    let code1 = daemon.stop_gracefully()?;
    assert_eq!(code1, 0);

    let empty_cfg = root.join("empty.toml");
    fs::write(&empty_cfg, "").map_err(|e| e.to_string())?;
    let mut daemon2 = DaemonGuard::spawn_with_config(
        &nnusd,
        &sock,
        Some(&db),
        Some(&empty_cfg),
        None,
        &root,
        root.clone(),
    )?;

    let out = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args([
            "group.describe",
            &format!(r#"{{"groups":[{orig_gid}],"refresh":true}}"#),
        ])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("auth_failed"),
        "expected auth_failed error code, got: {stderr}"
    );

    let code2 = daemon2.stop_gracefully()?;
    assert_eq!(code2, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_server_lifecycle_browse_pagination_and_config_edit()
-> Result<(), String> {
    use nnus_test_support::mock_nntp::{
        MockGroup, MockNntpServer, MockNntpState,
    };
    use std::collections::BTreeMap;

    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    let mut mock_state = MockNntpState::default();
    for (name, status) in [
        ("comp.emacs", "y"),
        ("comp.lang.rust", "m"),
        ("comp.readonly", "n"),
        ("comp.removed", "x"),
    ] {
        mock_state.groups.insert(
            name.to_owned(),
            MockGroup {
                low: 1,
                high: 42,
                status: Some(status.to_owned()),
                description: Some(format!("Desc for {name}")),
                articles: BTreeMap::new(),
            },
        );
    }
    let mock = MockNntpServer::start(mock_state)
        .await
        .map_err(|e| e.to_string())?;
    let port: u16 = mock
        .endpoint()
        .rsplit(':')
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or("bad mock port")?;

    let root = make_temp_dir(&env::temp_dir(), "srv-rpc")?;
    let db = root.join("meta.sqlite");
    let sock = root.join("nnusd.sock");
    let cfg_file = root.join("config.toml");

    fs::write(
        &cfg_file,
        format!(
            concat!(
                "[general]\n",
                "overview_depth = 200\n\n",
                "[servers.mock-nntp]\n",
                "kind = \"nntp\"\n",
                "host = \"127.0.0.1\"\n",
                "port = {port}\n",
                "tls = \"none\"\n",
                "compress = \"off\"\n",
                "read_only = true\n"
            ),
            port = port,
        ),
    )
    .map_err(|e| e.to_string())?;

    let mut daemon = DaemonGuard::spawn_with_config(
        &nnusd,
        &sock,
        Some(&db),
        Some(&cfg_file),
        None,
        &root,
        root.clone(),
    )?;

    let rpc_ok = |method: &str, params: &str| {
        let out = Command::new(&nnusctl)
            .args(["rpc", "--socket"])
            .arg(&sock)
            .args([method, params])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "rpc {method} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        serde_json::from_slice::<serde_json::Value>(&out.stdout)
            .map_err(|e| e.to_string())
    };

    // 1. server.list & server.status
    let list = rpc_ok("server.list", "{}")?;
    let rows = list["rows"].as_array().ok_or("server rows")?;
    let mock_row = rows
        .iter()
        .find(|r| r[2].as_str() == Some("mock-nntp"))
        .ok_or("missing mock-nntp")?;
    let sid = mock_row[0].as_i64().ok_or("mock sid")?;
    assert_eq!(mock_row[3].as_str(), Some("closed"));

    // Connect raw subscriber stream to verify `server.state` events.
    let read_frame =
        |stream: &mut UnixStream| -> Result<RawFrame, String> {
            use std::io::Read as _;
            let mut hdr = [0u8; nnus_proto::HEADER_LEN];
            stream.read_exact(&mut hdr).map_err(|e| e.to_string())?;
            let parsed = nnus_proto::FrameHeader::decode(&hdr)
                .map_err(|e| e.to_string())?;
            let mut json = vec![0u8; parsed.json_len];
            stream
                .read_exact(&mut json)
                .map_err(|e| e.to_string())?;
            let mut blob = vec![0u8; parsed.blob_len];
            stream
                .read_exact(&mut blob)
                .map_err(|e| e.to_string())?;
            Ok(RawFrame {
                kind: parsed.kind,
                json,
                blob,
            })
        };
    let mut sub =
        UnixStream::connect(&sock).map_err(|e| e.to_string())?;
    sub.set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| e.to_string())?;
    let hello = RawFrame::from_json(
        FrameKind::Request,
        &serde_json::json!({
            "i": 1,
            "m": "hello",
            "p": {"proto": 1, "client": "test", "session": "ev-srv"}
        }),
        Vec::new(),
    )
    .map_err(|e| e.to_string())?;
    let mut wire = Vec::new();
    hello.encode_into(&mut wire).map_err(|e| e.to_string())?;
    sub.write_all(&wire).map_err(|e| e.to_string())?;
    let _ = read_frame(&mut sub)?;

    fn wait_job_done(
        stream: &mut UnixStream,
        target_job: u64,
    ) -> Result<(), String> {
        use std::io::Read as _;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let mut hdr = [0u8; nnus_proto::HEADER_LEN];
            stream.read_exact(&mut hdr).map_err(|e| e.to_string())?;
            let parsed = nnus_proto::FrameHeader::decode(&hdr)
                .map_err(|e| e.to_string())?;
            let mut json = vec![0u8; parsed.json_len];
            stream
                .read_exact(&mut json)
                .map_err(|e| e.to_string())?;
            let mut blob = vec![0u8; parsed.blob_len];
            stream
                .read_exact(&mut blob)
                .map_err(|e| e.to_string())?;
            if parsed.kind != FrameKind::Event {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&json)
                .map_err(|e| e.to_string())?;
            if v["m"] == "job.state"
                && v["p"]["job"].as_u64() == Some(target_job)
            {
                match v["p"]["state"].as_str() {
                    Some("done") => return Ok(()),
                    Some("failed") => {
                        return Err(format!(
                            "job {target_job} failed: {}",
                            v["p"]["error"]
                        ));
                    }
                    _ => {}
                }
            }
        }
        Err(format!("timed out waiting for job {target_job}"))
    }

    // 2. server.open returns immediately with state=opening + jobs,
    //    then background job emits server.state=opened & job done.
    let opened =
        rpc_ok("server.open", &format!(r#"{{"server_id":{sid}}}"#))?;
    assert_eq!(opened["state"], "opening");
    let open_job = opened["jobs"][0]
        .as_u64()
        .ok_or("missing server.open job id")?;
    let mut saw_opened_ev = false;
    let mut saw_open_done = false;
    while !(saw_opened_ev && saw_open_done) {
        let f = read_frame(&mut sub)?;
        if f.kind != FrameKind::Event {
            continue;
        }
        let v: serde_json::Value = serde_json::from_slice(&f.json)
            .map_err(|e| e.to_string())?;
        if v["m"] == "server.state"
            && v["p"]["server_id"] == sid
            && v["p"]["state"] == "opened"
        {
            saw_opened_ev = true;
        } else if v["m"] == "job.state"
            && v["p"]["job"].as_u64() == Some(open_job)
            && v["p"]["state"] == "done"
        {
            saw_open_done = true;
        }
    }

    let st = rpc_ok(
        "server.status",
        &format!(r#"{{"server_id":{sid}}}"#),
    )?;
    assert_eq!(st["state"], "opened");
    assert_eq!(st["name"], "mock-nntp");
    assert!(st["caps"].is_object());

    // 3. server.browse with refresh=true dispatches async job; after
    //    job completes, cached browse paginates, filters by pattern,
    //    and returns active_status & active_fetched.
    let br_init = rpc_ok(
        "server.browse",
        &format!(
            concat!(
                "{{\"server_id\":{0},\"refresh\":true,",
                "\"offset\":0,\"limit\":2}}"
            ),
            sid
        ),
    )?;
    let browse_job =
        br_init["job"].as_u64().ok_or("missing server.browse job")?;
    wait_job_done(&mut sub, browse_job)?;

    let br = rpc_ok(
        "server.browse",
        &format!(r#"{{"server_id":{sid},"offset":0,"limit":2}}"#),
    )?;
    assert_eq!(br["total"], 4);
    assert!(br["active_fetched"].as_i64().is_some());
    assert!(br["job"].is_null());
    assert_eq!(br["rows"].as_array().map(Vec::len), Some(2));
    assert_eq!(br["rows"][0][0], "comp.emacs");
    assert_eq!(br["rows"][0][1], "y");
    assert_eq!(br["rows"][0][5], 8);
    assert_eq!(br["rows"][1][0], "comp.lang.rust");
    assert_eq!(br["rows"][1][1], "m");

    let br_p2 = rpc_ok(
        "server.browse",
        &serde_json::json!({
            "server_id": sid,
            "offset": 2,
            "limit": 2,
            "pattern": "comp.*"
        })
        .to_string(),
    )?;
    assert_eq!(br_p2["total"], 4);
    assert_eq!(br_p2["rows"][0][0], "comp.readonly");
    assert_eq!(br_p2["rows"][0][1], "n");
    assert_eq!(br_p2["rows"][1][0], "comp.removed");
    assert_eq!(br_p2["rows"][1][1], "x");

    // 4. Subscribe comp.emacs, comp.removed ('x'), and a nonexistent
    //    group, then run group.bogus {refresh:true}, wait for job,
    //    and verify fresh cache reuse with max_cache_age_secs=300.
    let _ = rpc_ok(
        "group.subscribe",
        &serde_json::json!({
            "server": "mock-nntp",
            "names": ["comp.emacs", "comp.removed", "comp.vanished"],
            "level": 3
        })
        .to_string(),
    )?;
    let bogus_refresh = rpc_ok(
        "group.bogus",
        &format!(r#"{{"server_id":{sid},"refresh":true}}"#),
    )?;
    let bogus_job = bogus_refresh["jobs"][0]
        .as_u64()
        .ok_or("missing group.bogus job")?;
    wait_job_done(&mut sub, bogus_job)?;

    let bogus = rpc_ok(
        "group.bogus",
        &format!(
            concat!(
                r#"{{"server_id":{sid},"max_cache_age_secs":300,"#,
                r#""kill":true}}"#
            ),
            sid = sid,
        ),
    )?;
    assert!(
        bogus["jobs"].is_null()
            || bogus["jobs"].as_array().is_some_and(Vec::is_empty),
        "cached group.bogus must not dispatch jobs: {bogus}"
    );
    let bogus_names: Vec<&str> = bogus["bogus"]
        .as_array()
        .ok_or("bogus array")?
        .iter()
        .filter_map(|v| v[2].as_str())
        .collect();
    assert!(bogus_names.contains(&"comp.removed"));
    assert!(bogus_names.contains(&"comp.vanished"));
    assert!(!bogus_names.contains(&"comp.emacs"));
    assert_eq!(bogus["killed"].as_array().map(Vec::len), Some(2));

    // 5. server.close {deny:true} blocks browse; remove_denials
    //    restores closed state.
    let denied = rpc_ok(
        "server.close",
        &format!(r#"{{"server_id":{sid},"deny":true}}"#),
    )?;
    assert_eq!(denied["state"], "denied");
    let br_denied = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["server.browse", &format!(r#"{{"server_id":{sid}}}"#)])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(!br_denied.status.success());

    let cleared =
        rpc_ok("server.close", r#"{"remove_denials":true}"#)?;
    assert_eq!(cleared["state"], "closed");
    let br_ok = rpc_ok(
        "server.browse",
        &format!(r#"{{"server_id":{sid}}}"#),
    )?;
    assert_eq!(br_ok["total"], 5);

    // 6. Foreign ad-hoc browse (`B`) returns ephemeral=true + job.
    let foreign_init = rpc_ok(
        "server.browse",
        &serde_json::json!({
            "foreign_host": "127.0.0.1",
            "foreign_port": port,
            "foreign_tls": "none",
            "limit": 10
        })
        .to_string(),
    )?;
    assert_eq!(foreign_init["ephemeral"], true);
    let foreign_sid =
        foreign_init["server_id"].as_i64().ok_or("foreign sid")?;
    let foreign_job = foreign_init["job"]
        .as_u64()
        .ok_or("missing foreign browse job")?;
    wait_job_done(&mut sub, foreign_job)?;
    let foreign = rpc_ok(
        "server.browse",
        &format!(r#"{{"server_id":{foreign_sid},"limit":10}}"#),
    )?;
    assert_eq!(foreign["total"], 4);

    // 7. Declarative config.toml edits: upsert, copy, remove, yank,
    //    reload, and compact.
    let added = rpc_ok(
        "server.upsert",
        &serde_json::json!({
            "name": "extra-nntp",
            "host": "127.0.0.1",
            "port": port,
            "tls": "none",
            "compress": "off"
        })
        .to_string(),
    )?;
    let extra_sid = added["server_id"].as_i64().ok_or("extra sid")?;
    let copied = rpc_ok(
        "server.copy",
        &format!(r#"{{"server_id":{extra_sid},"to":"extra-copy"}}"#),
    )?;
    let copy_sid = copied["server_id"].as_i64().ok_or("copy sid")?;
    let removed = rpc_ok(
        "server.remove",
        &format!(r#"{{"server_id":{copy_sid}}}"#),
    )?;
    assert_eq!(removed["deleted_row"], true);
    let removed_toml = removed["removed_toml"]
        .as_str()
        .ok_or("missing removed_toml")?;
    let yanked = rpc_ok(
        "server.yank",
        &serde_json::json!({
            "name": "extra-copy",
            "toml": removed_toml
        })
        .to_string(),
    )?;
    assert_eq!(yanked["name"], "extra-copy");

    let reloaded = rpc_ok("server.reload", "{}")?;
    assert_eq!(reloaded["servers"], 3);

    let compacted = rpc_ok(
        "server.compact",
        &format!(r#"{{"server_id":{sid}}}"#),
    )?;
    assert_eq!(compacted["ok"], true);

    // Confirm config.toml has zero secret/password keys.
    let raw_toml =
        fs::read_to_string(&cfg_file).map_err(|e| e.to_string())?;
    assert!(!raw_toml.contains("password"));

    // 8. 38,226-group cached browse first-page latency check.
    {
        let w = nnus_store::StoreWriter::open(&db)
            .map_err(|e| e.to_string())?;
        let big_sid = w
            .upsert_server_config("nntp", "big-cache", "{}")
            .map_err(|e| e.to_string())?;
        let entries: Vec<nnus_store::ActiveGroupEntry> = (0..38_226)
            .map(|i| nnus_store::ActiveGroupEntry {
                name: format!("gmane.group.{i:05}"),
                low: 1,
                high: 100,
                status: "m".to_owned(),
            })
            .collect();
        w.upsert_active_groups(big_sid, entries, 1_766_700_000)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;

        let t0 = Instant::now();
        let big_page = rpc_ok(
            "server.browse",
            &format!(
                r#"{{"server_id":{},"offset":0,"limit":500}}"#,
                big_sid.get()
            ),
        )?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(big_page["total"], 38_226);
        assert_eq!(
            big_page["rows"].as_array().map(Vec::len),
            Some(500)
        );
        assert!(
            elapsed_ms < 500.0,
            "38k browse page via CLI took {elapsed_ms:.1} ms"
        );
    }

    drop(sub);
    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);

    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;
    let vr = reader.verify().map_err(|e| e.to_string())?;
    assert!(vr.ok, "store verify failed: {vr:?}");
    Ok(())
}

#[tokio::test]
async fn group_list_14_cols_and_sparse_projections_e2e()
-> Result<(), String> {
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };
    let dir = make_temp_dir(&env::temp_dir(), "nnus-grp-proj-e2e")?;
    let db = dir.join("meta.sqlite");
    let sock = dir.join("nnusd.sock");
    let md_dir = dir.join("maildir");
    fs::create_dir_all(md_dir.join("INBOX/cur"))
        .map_err(|e| e.to_string())?;
    fs::create_dir_all(md_dir.join("INBOX/new"))
        .map_err(|e| e.to_string())?;
    fs::create_dir_all(md_dir.join("INBOX/tmp"))
        .map_err(|e| e.to_string())?;
    fs::write(
        md_dir.join("INBOX/cur/1700000001.P1Q1,U=1:2,S"),
        concat!(
            "From: Alice <alice@example.org>\r\n",
            "Subject: Maildir Projection\r\n",
            "Date: Fri, 26 Dec 2026 10:00:00 +0000\r\n",
            "Message-ID: <md-proj-1@example.org>\r\n\r\n",
            "Hello from external Maildir.\r\n"
        ),
    )
    .map_err(|e| e.to_string())?;

    let cfg_file = dir.join("config.toml");
    fs::write(
        &cfg_file,
        format!(
            concat!(
                "[servers.work-md]\n",
                "kind = \"maildir\"\n",
                "path = \"{}\"\n",
                "[servers.news]\n",
                "kind = \"nntp\"\n",
                "host = \"127.0.0.1\"\n",
                "body_storage = \"maildir\"\n"
            ),
            md_dir.display()
        ),
    )
    .map_err(|e| e.to_string())?;

    {
        let w = nnus_store::StoreWriter::open(&db)
            .map_err(|e| e.to_string())?;
        let imap_sid = w
            .ensure_server(
                "imap",
                "fastmail",
                r#"{"host":"imap.ex"}"#,
            )
            .map_err(|e| e.to_string())?;
        let inbox = w
            .ensure_group(
                imap_sid,
                "INBOX",
                nnus_store::GroupKind::Mailbox.as_i64(),
            )
            .map_err(|e| e.to_string())?;
        w.set_group_params(
            inbox,
            Some(concat!(
                r#"{"special_use":"\\Inbox","#,
                r#""subject_fallback":false,"visible":true}"#,
            )),
        )
        .map_err(|e| e.to_string())?;
        let feed_sid = w
            .ensure_server("feed", "feeds", "{}")
            .map_err(|e| e.to_string())?;
        let fg = w
            .ensure_group(
                feed_sid,
                "broken.rss",
                nnus_store::GroupKind::Feed.as_i64(),
            )
            .map_err(|e| e.to_string())?;
        w.upsert_feed_state(nnus_store::FeedStateUpdate {
            group_id: fg,
            etag: None,
            last_modified: None,
            last_fetch: 1_767_000_100,
            next_fetch: 1_767_001_000,
            http_status: Some(404),
            error: Some("HTTP 404".to_owned()),
        })
        .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
    }

    let mut daemon = DaemonGuard::spawn_with_config(
        &nnusd,
        &sock,
        Some(&db),
        Some(&cfg_file),
        None,
        &dir,
        dir.clone(),
    )?;

    let rpc = |method: &str, params: &str| {
        let out = Command::new(&nnusctl)
            .args(["rpc", "--socket"])
            .arg(&sock)
            .args([method, params])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "{method} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        serde_json::from_slice::<serde_json::Value>(&out.stdout)
            .map_err(|e| e.to_string())
    };

    let _ = rpc(
        "server.browse",
        r#"{"server":"work-md","refresh":true}"#,
    )?;
    let _ = rpc(
        "group.subscribe",
        r#"{"server":"work-md","names":["INBOX"],"level":2}"#,
    )?;
    let sn = rpc("sync.now", r#"{"groups":"all"}"#)?;
    assert!(sn["job"].as_u64().is_some());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let check = rpc(
            "group.list",
            r#"{"max_level":5,"with_detail":true}"#,
        )?;
        let has_bytes =
            check["detail"].as_array().into_iter().flatten().any(
                |d| {
                    d.get("maildir_bytes")
                        .and_then(serde_json::Value::as_u64)
                        .is_some_and(|b| b > 0)
                },
            );
        if has_bytes || Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let gl1 = rpc("group.list", r#"{"max_level":5}"#)?;
    assert_eq!(gl1["cols"].as_array().map(Vec::len), Some(14));
    assert!(gl1.get("detail").is_none());
    assert_eq!(gl1["plugged"], true);
    assert_eq!(gl1["config_warnings"], 1);
    let rows1 = gl1["rows"].as_array().ok_or("missing rows")?;
    let imap_i = rows1
        .iter()
        .position(|r| r[11] == "fastmail" && r[5] == "INBOX")
        .ok_or("fastmail INBOX missing")?;
    assert_eq!(rows1[imap_i][12], "imap");
    assert_eq!(gl1["special_use"][imap_i], "\\Inbox");

    let feed_i = rows1
        .iter()
        .position(|r| r[5] == "broken.rss")
        .ok_or("broken.rss missing")?;
    assert_eq!(gl1["health"][feed_i]["feed_http_status"], 404);
    assert_eq!(gl1["health"][feed_i]["feed_error"], "HTTP 404");

    let gl2 =
        rpc("group.list", r#"{"max_level":5,"with_detail":true}"#)?;
    let rows2 = gl2["rows"].as_array().ok_or("missing rows2")?;
    let imap_i2 = rows2
        .iter()
        .position(|r| r[11] == "fastmail" && r[5] == "INBOX")
        .ok_or("fastmail INBOX missing in detail")?;
    assert_eq!(
        gl2["detail"][imap_i2]["params_summary"],
        "[strict-refs] [pinned]"
    );
    let md_i = rows2
        .iter()
        .position(|r| r[11] == "work-md" && r[5] == "INBOX")
        .ok_or("work-md INBOX missing")?;
    assert_eq!(rows2[md_i][12], "maildir");
    assert_eq!(gl2["detail"][md_i]["body_storage"], "ext-maildir");
    assert!(
        gl2["detail"][md_i]["maildir_bytes"]
            .as_u64()
            .is_some_and(|b| b > 100)
    );

    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
