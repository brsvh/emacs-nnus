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

//! End-to-end `nnusd` IPC tests for writable IMAP & Maildir
//! write-back RPCs (`article.{move,copy,delete}`,
//! `group.{create,rename,delete,expunge}`), offline `J j` oplog
//! deferral + `J Y` `sync-flags`, `expire.run` mail expiry, and
//! 10,000-message Maildir background rename drain verifying
//! concurrent UDS fast-query HOL P99 `<= 10 ms`.

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use nnus_proto::FrameKind;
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
    body: &str,
) -> MockImapMessage {
    let raw = format!(
        concat!(
            "From: Alice <alice@example.org>\r\n",
            "To: Bob <bob@example.org>\r\n",
            "Date: Mon, 01 Jan 2026 12:00:00 +0000\r\n",
            "Subject: {subject}\r\n",
            "Message-ID: {mid}\r\n",
            "\r\n",
            "{body}\r\n"
        ),
        subject = subject,
        mid = mid,
        body = body,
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

fn write_md(
    dir: &Path,
    fname: &str,
    mid: &str,
    subject: &str,
) -> Result<(), String> {
    let mut f = fs::File::create(dir.join("cur").join(fname))
        .map_err(|e| e.to_string())?;
    write!(
        f,
        concat!(
            "From: Bench <b@md.test>\r\n",
            "Date: Mon, 01 Jan 2026 12:00:00 +0000\r\n",
            "Subject: {subject}\r\n",
            "Message-ID: {mid}\r\n",
            "\r\n",
            "Hello {subject}\r\n"
        ),
        subject = subject,
        mid = mid
    )
    .map_err(|e| e.to_string())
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
fn daemon_writeback_seven_rpcs_unplugged_sync_flags_and_expiry()
-> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let mock = rt
        .block_on(MockImapServer::spawn(MockImapConfig::default()))
        .map_err(|e| e.to_string())?;
    mock.add_mailbox("Archive", 200, Some("\\Archive"), false);
    mock.push_message(
        "INBOX",
        imap_msg(1, "<e2e-wb-1@t>", "Msg One", "Body one"),
    );
    mock.push_message(
        "INBOX",
        imap_msg(2, "<e2e-wb-2@t>", "Msg Two", "Body two"),
    );
    mock.push_message(
        "INBOX",
        imap_msg(3, "<e2e-wb-3@t>", "Msg Three", "Body three"),
    );

    let dir = secure_temp_dir("nnusd-wb", "rpcs")?;
    let db = dir.join("meta.sqlite");
    let sock = dir.join("nnusd.sock");
    let cfg = dir.join("config.toml");
    let cfg_text = format!(
        concat!(
            "[agent.categories.default]\n",
            "mail_expiry_target = \"local:ExpiredMail\"\n\n",
            "[servers.im]\n",
            "kind = \"imap\"\n",
            "host = \"127.0.0.1\"\n",
            "port = {}\n",
            "tls = \"none\"\n",
            "idle = false\n",
        ),
        mock.addr().port()
    );
    fs::write(&cfg, cfg_text).map_err(|e| e.to_string())?;

    let daemon =
        TestDaemon::start(&dir, &db, Some(&cfg), &sock, true)?;
    let mut cli = RpcClient::connect(&sock, "wb-e2e", "s1")?;

    let srvs = cli.call("server.list", json!({}))?;
    let im_sid = srvs["rows"]
        .as_array()
        .and_then(|arr| {
            arr.iter().find(|r| r[2].as_str() == Some("im"))
        })
        .and_then(|r| r[0].as_i64())
        .ok_or("im server missing")?;
    let br = cli.call(
        "server.browse",
        json!({ "sid": im_sid, "refresh": true }),
    )?;
    if let Some(j) = br["job"].as_u64() {
        wait_job_done(&mut cli, j)?;
    }
    cli.call(
        "group.subscribe",
        json!({
            "server": "im",
            "names": ["INBOX", "Archive"],
            "level": 3
        }),
    )?;
    let gl = cli.call(
        "group.list",
        json!({ "min_level": 1, "max_level": 5 }),
    )?;
    let find_gid = |name: &str| -> Result<i64, String> {
        gl["rows"]
            .as_array()
            .and_then(|a| {
                a.iter().find(|r| r[5].as_str() == Some(name))
            })
            .and_then(|r| r[0].as_i64())
            .ok_or_else(|| format!("group {name} missing"))
    };
    let inbox_gid = find_gid("INBOX")?;
    let sn =
        cli.call("sync.now", json!({ "groups": [inbox_gid] }))?;
    if let Some(j) = sn["job"].as_u64() {
        wait_job_done(&mut cli, j)?;
    }

    // 1. Open view, go unplugged (`J j`), mark Msg One read -> oplog
    //    deferred while unplugged, then plug in and run `J Y`
    //    `agent.policy {"op":"sync-flags"}` -> flushed to IMAP!
    let vo = cli.call(
        "view.open",
        json!({ "group": inbox_gid, "all": true }),
    )?;
    let vid = vo["view"].as_u64().ok_or("view id missing")?;
    let snap = vo["snap"].as_u64().ok_or("snap missing")?;
    let win = cli.call(
        "view.window",
        json!({
            "view": vid,
            "snap": snap,
            "at": "first",
            "before": 0,
            "after": 10
        }),
    )?;
    let wrows = win["rows"].as_array().ok_or("rows missing")?;
    assert_eq!(wrows.len(), 3);
    let aid1 = wrows[0][0].as_i64().ok_or("aid1")?;
    let aid2 = wrows[1][0].as_i64().ok_or("aid2")?;
    let aid3 = wrows[2][0].as_i64().ok_or("aid3")?;

    cli.call(
        "agent.policy",
        json!({ "op": "set-plugged", "plugged": false }),
    )?;
    cli.call(
        "marks.apply",
        json!({
            "view": vid,
            "targets": { "aids": [aid1] },
            "op": "read"
        }),
    )?;
    std::thread::sleep(Duration::from_millis(120));
    let flags_unplugged =
        mock.message_flags("INBOX", 1).unwrap_or_default();
    assert!(
        !flags_unplugged
            .iter()
            .any(|f| f.eq_ignore_ascii_case("\\Seen")),
        "IMAP oplog must defer while unplugged"
    );

    cli.call(
        "agent.policy",
        json!({ "op": "set-plugged", "plugged": true }),
    )?;
    let sf =
        cli.call("agent.policy", json!({ "op": "sync-flags" }))?;
    assert!(
        sf["synced_flags"].as_u64().unwrap_or(0) >= 1
            || mock
                .message_flags("INBOX", 1)
                .unwrap_or_default()
                .iter()
                .any(|f| f.eq_ignore_ascii_case("\\Seen")),
        "expected sync-flags or background worker to push \\Seen"
    );

    // 2. `article.copy` (B c), `import_file` (B i), `blob` (B I).
    let cp = cli.call(
        "article.copy",
        json!({
            "view": vid,
            "aids": [aid1],
            "to_group": "local:SavedArc",
            "create_target": true,
            "sync": true
        }),
    )?;
    assert_eq!(cp["copied"].as_u64(), Some(1));
    assert_eq!(cp["created_target"].as_bool(), Some(true));

    let imp_file = dir.join("imported.eml");
    fs::write(
        &imp_file,
        concat!(
            "From: Imp <imp@t>\r\n",
            "Subject: Imported EML\r\n",
            "Message-ID: <imp-file-1@t>\r\n",
            "\r\n",
            "File body\r\n"
        ),
    )
    .map_err(|e| e.to_string())?;
    let bi = cli.call(
        "article.copy",
        json!({
            "view": vid,
            "import_file": imp_file.display().to_string(),
            "sync": true
        }),
    )?;
    assert_eq!(bi["copied"].as_u64(), Some(1));
    assert!(bi["imported_aid"].as_i64().is_some());

    let raw_blob = concat!(
        "From: Me <me@t>\r\n",
        "Subject: Created Blob\r\n",
        "Message-ID: <blob-create-1@t>\r\n",
        "\r\n",
        "Blob body\r\n"
    )
    .as_bytes();
    let (bi_blob, _) = cli.call_sending_blob(
        "article.copy",
        json!({ "view": vid, "sync": true }),
        raw_blob,
    )?;
    assert_eq!(bi_blob["copied"].as_u64(), Some(1));
    assert!(bi_blob["imported_aid"].as_i64().is_some());

    // 3. `article.move` (B m).
    let mv = cli.call(
        "article.move",
        json!({
            "view": vid,
            "aids": [aid2],
            "to_group": "im:Archive",
            "sync": true
        }),
    )?;
    assert_eq!(mv["moved"].as_u64(), Some(1));
    assert!(!mock.mailbox_uids("Archive").is_empty());

    // 4. `group.create`, `group.rename`, `group.delete` (empty &
    //    non-empty guard), and async `group.expunge`.
    let cr = cli.call(
        "group.create",
        json!({ "server": "im", "name": "TempBox", "level": 3 }),
    )?;
    let tmp_gid = cr["gid"].as_i64().ok_or("tmp_gid")?;
    assert!(mock.mailbox_names().contains(&"TempBox".to_owned()));

    let rn = cli.call(
        "group.rename",
        json!({ "gid": tmp_gid, "new_name": "TempBox2" }),
    )?;
    assert_eq!(rn["name"].as_str(), Some("TempBox2"));
    assert!(mock.mailbox_names().contains(&"TempBox2".to_owned()));

    let ex = cli.call(
        "group.expunge",
        json!({ "gid": inbox_gid, "sync": false }),
    )?;
    if let Some(j) = ex["job"].as_u64() {
        wait_job_done(&mut cli, j)?;
    }

    let arc_gid = cp["target_gid"].as_i64().ok_or("target_gid")?;
    let (deny_kind, deny_val) = cli.call_raw(
        "group.delete",
        json!({ "gid": arc_gid, "force": false }),
    )?;
    assert_eq!(deny_kind, FrameKind::Error);
    assert_eq!(
        deny_val["e"]["code"].as_str(),
        Some("invalid_params")
    );

    let del_ok = cli.call(
        "group.delete",
        json!({ "gid": arc_gid, "force": true }),
    )?;
    assert_eq!(del_ok["deleted"].as_bool(), Some(true));

    let del_imap = cli.call(
        "group.delete",
        json!({ "gid": tmp_gid, "force": false }),
    )?;
    assert_eq!(del_imap["deleted"].as_bool(), Some(true));
    assert!(!mock.mailbox_names().contains(&"TempBox2".to_owned()));

    // 5. `expire.run` archives `E`-marked non-persistent IMAP mail
    //    (`aid3`) to `local:ExpiredMail` (`mail_expiry_target`).
    cli.call(
        "marks.apply",
        json!({
            "view": vid,
            "targets": { "aids": [aid3] },
            "op": "expirable"
        }),
    )?;
    let ex_run = cli.call(
        "expire.run",
        json!({
            "groups": [inbox_gid],
            "now": true,
            "compact": false,
            "sync": true
        }),
    )?;
    assert!(
        ex_run["mail_archived"].as_u64().unwrap_or(0) >= 1,
        "expected mail_archived >= 1, got {ex_run}"
    );

    cli.call("view.close", json!({ "view": vid }))?;
    daemon.stop();
    Ok(())
}

#[test]
fn daemon_maildir_10k_background_drain_keeps_uds_hol_p99_under_10ms()
-> Result<(), String> {
    const N: usize = 10_000;
    let dir = secure_temp_dir("nnusd-md10k", "hol")?;
    let db = dir.join("meta.sqlite");
    let sock = dir.join("nnusd.sock");
    let mroot = dir.join("mail");
    for sub in ["cur", "new", "tmp"] {
        fs::create_dir_all(mroot.join(sub))
            .map_err(|e| e.to_string())?;
    }
    for i in 1..=N {
        let fname = format!("1700{i:06}.M{i}P1.hol:2,");
        write_md(
            &mroot,
            &fname,
            &format!("<hol-{i}@md.test>"),
            &format!("HOL #{i}"),
        )?;
    }

    let cfg = dir.join("config.toml");
    fs::write(
        &cfg,
        format!(
            concat!(
                "[servers.mdhol]\n",
                "kind = \"maildir\"\n",
                "path = \"{}\"\n",
                "read_only = false\n"
            ),
            mroot.display()
        ),
    )
    .map_err(|e| e.to_string())?;

    let daemon =
        TestDaemon::start(&dir, &db, Some(&cfg), &sock, true)?;
    let mut cli = RpcClient::connect(&sock, "hol-e2e", "s2")?;

    let srvs = cli.call("server.list", json!({}))?;
    let sid = srvs["rows"]
        .as_array()
        .and_then(|a| {
            a.iter().find(|r| r[2].as_str() == Some("mdhol"))
        })
        .and_then(|r| r[0].as_i64())
        .ok_or("mdhol server missing")?;
    let br = cli.call(
        "server.browse",
        json!({ "sid": sid, "refresh": true }),
    )?;
    if let Some(j) = br["job"].as_u64() {
        wait_job_done(&mut cli, j)?;
    }
    let gl = cli.call(
        "group.list",
        json!({ "min_level": 1, "max_level": 9 }),
    )?;
    let gid = gl["rows"]
        .as_array()
        .and_then(|a| {
            a.iter().find(|r| r[5].as_str() == Some("INBOX"))
        })
        .and_then(|r| r[0].as_i64())
        .ok_or("INBOX missing")?;
    cli.call("group.level", json!({ "targets": [gid], "level": 3 }))?;
    let sn = cli.call("sync.now", json!({ "groups": [gid] }))?;
    if let Some(j) = sn["job"].as_u64() {
        wait_job_done(&mut cli, j)?;
    }

    // Trigger 10,000-message foreground catch-up!
    let c0 = Instant::now();
    let cu = cli.call(
        "group.catchup",
        json!({ "targets": [gid], "all": false }),
    )?;
    let catchup_ms = c0.elapsed().as_secs_f64() * 1000.0;
    assert!(cu["rows"].is_array());

    // Immediately fire 100 interleaved fast UDS queries (`ping` &
    // `group.list`) while background oplog worker renames 10k files!
    let mut latencies_ms = Vec::with_capacity(100);
    for i in 0..100usize {
        let q0 = Instant::now();
        let _: Value = if i % 2 == 0 {
            cli.call("ping", json!({}))?
        } else {
            cli.call(
                "group.list",
                json!({ "min_level": 1, "max_level": 5 }),
            )?
        };
        latencies_ms.push(q0.elapsed().as_secs_f64() * 1000.0);
    }
    latencies_ms.sort_by(f64::total_cmp);
    let p50 = latencies_ms[latencies_ms.len() / 2];
    let p99 = latencies_ms[(latencies_ms.len() * 99) / 100];
    let max_ms = *latencies_ms.last().unwrap_or(&0.0);

    // Wait for background drain to finish renaming all 10k files.
    let wait_deadline = Instant::now() + Duration::from_secs(30);
    while !mroot.join("cur/1700010000.M10000P1.hol:2,S").is_file() {
        if Instant::now() > wait_deadline {
            return Err("timed out waiting for 10k background drain"
                .to_owned());
        }
        std::thread::sleep(Duration::from_millis(25));
    }

    eprintln!(
        concat!(
            "MAILDIR_10K_HOL_BENCH_JSON: ",
            "{{\"catchup_ms\":{:.2},\"hol_p50_ms\":{:.3},",
            "\"hol_p99_ms\":{:.3},\"hol_max_ms\":{:.3}}}"
        ),
        catchup_ms, p50, p99, max_ms
    );

    assert!(
        catchup_ms <= 50.0,
        "10k foreground catchup exceeded 50ms: {catchup_ms:.2}ms"
    );
    assert!(
        p99 <= 10.0,
        "UDS HOL P99 exceeded 10ms during 10k drain: {p99:.3}ms"
    );

    daemon.stop();
    Ok(())
}
