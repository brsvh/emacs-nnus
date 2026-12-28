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

//! End-to-end `nnusd` IPC tests for read-only IMAP incremental sync:
//! `server.open`, `server.browse`, `view.open` auto-sync, on-demand
//! `article.get` (`BODY.PEEK[]`), live RFC 2177 `IDLE` push events
//! (`group.counts` / `view.grew`), `article.persist`, `agent.fetch`,
//! Tantivy body search, and `J j` unplugged gating.

use std::fs;
use std::time::{Duration, Instant};

use nnus_test_support::harness::{
    RpcClient, TestDaemon, secure_temp_dir,
};
use nnus_test_support::mock_imap::{
    MockImapConfig, MockImapMessage, MockImapServer,
};
use serde_json::{Value, json};

fn imap_msg(
    uid: u32,
    mid: &str,
    subject: &str,
    body_token: &str,
) -> MockImapMessage {
    let raw = format!(
        concat!(
            "From: Alice <alice@example.org>\r\n",
            "To: Bob <bob@example.org>\r\n",
            "Date: Mon, 01 Jan 2026 12:00:00 +0000\r\n",
            "Subject: {subject}\r\n",
            "Message-ID: {mid}\r\n",
            "\r\n",
            "Hello IMAP {body_token}\r\n"
        ),
        subject = subject,
        mid = mid,
        body_token = body_token,
    );
    MockImapMessage {
        uid,
        date: "Mon, 01 Jan 2026 12:00:00 +0000".to_owned(),
        internaldate: "01-Jan-2026 12:00:00 +0000".to_owned(),
        subject: subject.to_owned(),
        from_name: "Alice".to_owned(),
        from_mailbox: "alice".to_owned(),
        from_host: "example.org".to_owned(),
        to: vec![(
            "Bob".to_owned(),
            "bob".to_owned(),
            "example.org".to_owned(),
        )],
        cc: Vec::new(),
        message_id: mid.to_owned(),
        in_reply_to: None,
        references: None,
        raw_body: raw.into_bytes(),
        flags: Vec::new(),
        modseq: 1,
        gm_msgid: None,
        gm_labels: Vec::new(),
    }
}

fn wait_job_done(
    cli: &mut RpcClient,
    job: u64,
) -> Result<(), String> {
    let ev = cli.wait_event(
        "job.state",
        |p| {
            p["job"].as_u64() == Some(job)
                && matches!(
                    p["state"].as_str(),
                    Some("done" | "failed")
                )
        },
        Duration::from_secs(10),
    )?;
    if ev["state"].as_str() != Some("done") {
        return Err(format!("job {job} failed: {ev}"));
    }
    Ok(())
}

#[test]
fn daemon_imap_browse_sync_fetch_idle_persist_search_and_unplugged()
-> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let mock = rt
        .block_on(MockImapServer::spawn(MockImapConfig {
            qresync: true,
            condstore: true,
            idle: true,
            compress_deflate: true,
            ..Default::default()
        }))
        .map_err(|e| e.to_string())?;
    mock.add_mailbox("Work", 101, None, false);
    mock.push_message(
        "INBOX",
        imap_msg(1, "<im1@e2e.test>", "First IMAP", "NeedleImap_101"),
    );
    mock.push_message(
        "INBOX",
        imap_msg(
            2,
            "<im2@e2e.test>",
            "Second IMAP",
            "NeedleImap_202",
        ),
    );

    let dir = secure_temp_dir("imap-e2e", "daemon")?;
    let db = dir.join("meta.sqlite");
    let cfg = dir.join("config.toml");
    let sock = dir.join("nnusd.sock");
    let cfg_text = format!(
        concat!(
            "[agent.categories.default]\n",
            "fetch_mode = \"all\"\n\n",
            "[servers.mock-imap]\n",
            "kind = \"imap\"\n",
            "host = \"127.0.0.1\"\n",
            "port = {}\n",
            "tls = \"none\"\n",
            "compress = \"auto\"\n",
            "idle = true\n",
            "idle_mailboxes = [\"INBOX\"]\n",
            "idle_renew_secs = 60\n",
        ),
        mock.addr().port()
    );
    fs::write(&cfg, cfg_text).map_err(|e| e.to_string())?;

    let daemon =
        TestDaemon::start(&dir, &db, Some(&cfg), &sock, false)?;
    let mut cli =
        RpcClient::connect(&sock, "imap-e2e", "imap-e2e-sess")?;

    // 1. server.open probes IMAP server non-blockingly.
    let open_res: Value =
        cli.call("server.open", json!({"name": "mock-imap"}))?;
    let open_job = open_res["jobs"][0]
        .as_u64()
        .ok_or("server.open missing job")?;
    wait_job_done(&mut cli, open_job)
        .map_err(|e| format!("step 1 server.open: {e}"))?;

    // 2. server.browse discovers INBOX and Work at zombie level 8.
    let br: Value = cli.call(
        "server.browse",
        json!({"name": "mock-imap", "refresh": true}),
    )?;
    if let Some(j) = br["job"].as_u64() {
        wait_job_done(&mut cli, j)
            .map_err(|e| format!("step 2 server.browse: {e}"))?;
    }
    let br2: Value =
        cli.call("server.browse", json!({"name": "mock-imap"}))?;
    let browsed =
        br2["rows"].as_array().ok_or("browse missing rows")?;
    assert!(
        browsed.len() >= 2,
        "expected INBOX + Work in browse: {browsed:?}"
    );
    assert!(browsed.iter().any(|r| r[0].as_str() == Some("INBOX")));
    assert!(browsed.iter().any(|r| r[0].as_str() == Some("Work")));

    let gl: Value =
        cli.call("group.list", json!({"max_level": 8}))?;
    let grows =
        gl["rows"].as_array().ok_or("group.list missing rows")?;
    let inbox_gid = grows
        .iter()
        .find(|r| r[5].as_str() == Some("INBOX"))
        .and_then(|r| r[0].as_i64())
        .ok_or("INBOX gid not found")?;

    // Subscribe INBOX to level 3.
    let lv: Value = cli.call(
        "group.level",
        json!({"targets": [inbox_gid], "level": 3}),
    )?;
    assert_eq!(
        lv["rows"].as_array().map(Vec::len),
        Some(1),
        "group.level must subscribe INBOX: {lv}"
    );

    // 3. Open empty subscribed INBOX: auto-triggers non-blocking
    //    IMAP sync job, then view.open returns 2 messages.
    let t0 = Instant::now();
    let v0: Value = cli.call(
        "view.open",
        json!({"group": inbox_gid, "all": true}),
    )?;
    assert!(t0.elapsed() < Duration::from_millis(500));
    let j = v0["job"]
        .as_u64()
        .ok_or("view.open missing auto-sync job")?;
    wait_job_done(&mut cli, j)
        .map_err(|e| format!("step 3 view.open auto-sync: {e}"))?;
    let v1: Value = cli.call(
        "view.open",
        json!({"group": inbox_gid, "all": true}),
    )?;
    let vid = v1["view"].as_u64().ok_or("view missing id")?;
    assert_eq!(v1["total"].as_u64(), Some(2));

    let win: Value = cli.call(
        "view.window",
        json!({
            "view": vid,
            "snap": v1["snap"],
            "offset": 0,
            "limit": 10
        }),
    )?;
    let aid1 = win["rows"][0][0].as_i64().ok_or("missing aid1")?;
    let aid2 = win["rows"][1][0].as_i64().ok_or("missing aid2")?;

    // 4. On-demand article.get downloads UID 1 via BODY.PEEK[].
    let (_art, blob) =
        cli.call_with_blob("article.get", json!({"aid": aid1}))?;
    let text = String::from_utf8_lossy(&blob);
    assert!(
        text.contains("NeedleImap_101"),
        "expected fetched IMAP body, got: {text}"
    );

    // 5. article.persist (*) downloads uncached UID 2 directly into
    //    Pool::Persistent.
    let pers: Value = cli.call(
        "article.persist",
        json!({"aids": [aid2], "sync": true}),
    )?;
    assert_eq!(pers["migrated"].as_u64(), Some(1));
    assert_eq!(pers["fetched"].as_u64(), Some(1));

    // 6. Live RFC 2177 IDLE push: inject UID 3 on the mock server
    //    and wait for nnusd ImapIdleSupervisor to push view.grew /
    //    group.counts automatically!
    // Give supervisor a brief moment after subscribe/open to settle
    // into IDLE before injecting the live message.
    std::thread::sleep(Duration::from_millis(250));
    mock.push_message(
        "INBOX",
        imap_msg(
            3,
            "<im3@e2e.test>",
            "Live IDLE Arrival",
            "NeedleIdle_303",
        ),
    );
    let ev = cli
        .wait_event(
            "group.counts",
            |p| {
                p["rows"].as_array().is_some_and(|rows| {
                    rows.iter().any(|r| {
                        r[0].as_i64() == Some(inbox_gid)
                            && r[1].as_i64().unwrap_or(0) >= 3
                    })
                })
            },
            Duration::from_secs(10),
        )
        .map_err(|e| {
            format!(
                "step 6 IDLE group.counts (verbs={:?}): {e}",
                mock.recorded_verbs()
            )
        })?;
    assert!(ev["rows"].as_array().is_some_and(|rows| {
        rows.iter().any(|r| {
            r[0].as_i64() == Some(inbox_gid)
                && r[1].as_i64() == Some(3)
        })
    }));

    // 7. Agent fetch prefetches UID 3 body, then Tantivy search
    //    finds NeedleIdle_303 in the indexed IMAP body!
    let ag: Value = cli.call(
        "agent.fetch",
        json!({
            "groups": [inbox_gid],
            "all": true,
            "sync": true
        }),
    )?;
    assert!(
        ag["fetched"].as_u64().unwrap_or(0) >= 1,
        "agent.fetch returned {ag}"
    );

    let mut found_idle_body = false;
    for _ in 0..30 {
        let sr: Value = cli.call(
            "search.query",
            json!({"q": "NeedleIdle_303", "limit": 10}),
        )?;
        if sr["total"].as_u64().unwrap_or(0) >= 1 {
            found_idle_body = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        found_idle_body,
        "Tantivy did not index fetched IMAP body NeedleIdle_303"
    );

    // 8. Global unplugged mode blocks new IMAP body fetch while
    //    already cached bodies remain readable.
    mock.push_message(
        "INBOX",
        imap_msg(
            4,
            "<im4@e2e.test>",
            "Offline Check",
            "NeedleOffline_404",
        ),
    );
    let syn: Value =
        cli.call("sync.now", json!({"groups": [inbox_gid]}))?;
    if let Some(j) = syn["job"].as_u64() {
        wait_job_done(&mut cli, j)?;
    } else if let Some(j) = syn["jobs"][0].as_u64() {
        wait_job_done(&mut cli, j)?;
    }
    let _: Value = cli.call(
        "agent.policy",
        json!({"op": "set-plugged", "plugged": false}),
    )?;
    let v2: Value = cli.call(
        "view.open",
        json!({"group": inbox_gid, "all": true}),
    )?;
    let win2: Value = cli.call(
        "view.window",
        json!({
            "view": v2["view"],
            "snap": v2["snap"],
            "offset": 0,
            "limit": 10
        }),
    )?;
    let aid4 = win2["rows"][3][0].as_i64().ok_or("missing aid4")?;
    assert!(
        cli.call_with_blob("article.get", json!({"aid": aid4}))
            .is_err(),
        "uncached IMAP fetch must fail while unplugged"
    );
    let (_cached, blob1) =
        cli.call_with_blob("article.get", json!({"aid": aid1}))?;
    assert!(
        String::from_utf8_lossy(&blob1).contains("NeedleImap_101")
    );

    // 9. Strict read-only wire audit.
    for v in mock.recorded_verbs() {
        let up = v.to_ascii_uppercase();
        assert!(
            !matches!(
                up.as_str(),
                "SELECT"
                    | "STORE"
                    | "COPY"
                    | "MOVE"
                    | "APPEND"
                    | "EXPUNGE"
                    | "CREATE"
                    | "DELETE"
                    | "RENAME"
            ),
            "forbidden mutating verb sent by nnusd: {v}"
        );
    }

    drop(cli);
    drop(daemon);
    drop(mock);
    Ok(())
}
