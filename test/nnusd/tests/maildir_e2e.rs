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

//! End-to-end daemon IPC tests for read-only local Maildir servers:
//! discovery, symlink-cycle protection, unplugged scanning, delta
//! flag sync, `ENOENT` relocation, `GroupLocal` marks, `*`/`M-*`
//! persistence, `Expiry` immunity, and native Tantivy body search.

use std::fs;
use std::os::unix::fs as unix_fs;
use std::time::Duration;

use nnus_maildir::{MaildirFlags, MaildirSubdir, deliver_atomic};
use nnus_store::StoreReader;
use nnus_test_support::harness::{
    RpcClient, TestDaemon, secure_temp_dir,
};
use serde_json::{Value, json};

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
fn maildir_server_browse_sync_relocate_persist_expire_and_search()
-> Result<(), String> {
    let dir = secure_temp_dir("maildir-e2e", "full")?;
    let md_root = dir.join("maildir");
    let inbox = md_root.join("INBOX");
    let work = md_root.join("Work").join("2026");

    let raw_shared = concat!(
        "From: Alice <alice@example.org>\r\n",
        "Subject: Maildir Shared Topic\r\n",
        "Message-ID: <shared-md@example.org>\r\n",
        "Date: Mon, 01 Jan 2026 10:00:00 +0000\r\n",
        "\r\n",
        "Body containing MaildirE2eNeedle_991.\r\n"
    )
    .as_bytes();
    let f_inbox = deliver_atomic(
        &inbox,
        MaildirSubdir::New,
        "1700000100.M1,U=11",
        &MaildirFlags::default(),
        raw_shared,
    )
    .map_err(|e| e.to_string())?;
    let _f_work = deliver_atomic(
        &work,
        MaildirSubdir::Cur,
        "1700000101.M2,U=22",
        &MaildirFlags::default(),
        raw_shared,
    )
    .map_err(|e| e.to_string())?;
    // Symlink loop must be broken safely by (dev, ino) tracking.
    unix_fs::symlink(&md_root, md_root.join("loop"))
        .map_err(|e| e.to_string())?;

    let db = dir.join("meta.sqlite");
    let cfg = dir.join("config.toml");
    let cfg_text = format!(
        concat!(
            "[servers.local-mail]\n",
            "kind = \"maildir\"\n",
            "path = \"{}\"\n",
            "layout = \"auto\"\n",
            "read_only = true\n"
        ),
        md_root.display()
    );
    fs::write(&cfg, cfg_text).map_err(|e| e.to_string())?;

    let sock = dir.join("nnusd.sock");
    let daemon =
        TestDaemon::start(&dir, &db, Some(&cfg), &sock, false)?;
    let mut cli = RpcClient::connect(&sock, "md-e2e", "md-e2e-sess")?;

    // 1. Unplug globally (J j): local Maildir must remain usable!
    let plug = cli.call(
        "agent.policy",
        json!({ "op": "set-plugged", "plugged": false }),
    )?;
    assert_eq!(plug["plugged"].as_bool(), Some(false));

    let slist = cli.call("server.list", json!({}))?;
    let md_sid = slist["rows"]
        .as_array()
        .and_then(|rows| {
            rows.iter().find(|r| {
                r[1].as_str() == Some("maildir")
                    && r[2].as_str() == Some("local-mail")
            })
        })
        .and_then(|r| r[0].as_i64())
        .ok_or("local-mail missing from server.list")?;

    // 2. server.open & server.browse work while unplugged.
    let open = cli.call("server.open", json!({ "sid": md_sid }))?;
    for j in open["jobs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
    {
        wait_job_done(&mut cli, j)?;
    }

    let browse = cli.call(
        "server.browse",
        json!({ "sid": md_sid, "refresh": true }),
    )?;
    if let Some(j) = browse["job"].as_u64() {
        wait_job_done(&mut cli, j)?;
    }
    let browse2 = cli.call(
        "server.browse",
        json!({ "sid": md_sid, "no_revalidate": true }),
    )?;
    let names: Vec<String> = browse2["rows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| r[0].as_str().map(str::to_owned))
        .collect();
    assert_eq!(names, vec!["INBOX", "Work/2026"]);

    // 3. Subscribe both folders and sync while unplugged.
    let sub = cli.call(
        "group.subscribe",
        json!({
            "server": "local-mail",
            "names": ["INBOX", "Work/2026"],
            "level": 3
        }),
    )?;
    let glist =
        sub["rows"].as_array().ok_or("missing subscribed rows")?;
    let inbox_gid = glist
        .iter()
        .find(|g| g[1].as_str() == Some("INBOX"))
        .and_then(|g| g[0].as_i64())
        .ok_or("missing INBOX gid")?;
    let work_gid = glist
        .iter()
        .find(|g| g[1].as_str() == Some("Work/2026"))
        .and_then(|g| g[0].as_i64())
        .ok_or("missing Work/2026 gid")?;

    let sync_r = cli.call(
        "sync.now",
        json!({ "groups": [inbox_gid, work_gid] }),
    )?;
    let sjob = sync_r["job"].as_u64().ok_or("missing sync job")?;
    wait_job_done(&mut cli, sjob)?;

    // Unread file in INBOX/new must NEVER be moved to cur/.
    assert!(inbox.join("new").join(&f_inbox).exists());

    // 4. Open view, verify GroupLocal Read mark isolation.
    let vopen =
        cli.call("view.open", json!({ "group": inbox_gid }))?;
    let vid = vopen["view"].as_u64().ok_or("missing view")?;
    assert_eq!(vopen["total"].as_u64(), Some(1));
    let win = cli.call(
        "view.window",
        json!({
            "view": vid,
            "snap": vopen["snap"],
            "offset": 0,
            "limit": 10
        }),
    )?;
    let aid = win["rows"][0][0].as_i64().ok_or("missing aid")?;

    let mk = cli.call(
        "marks.apply",
        json!({
            "view": vid,
            "op": "read",
            "targets": { "aids": [aid] }
        }),
    )?;
    assert_eq!(mk["unread"].as_i64(), Some(0));

    // Work/2026 has the same Message-ID and must remain unread!
    let vwork =
        cli.call("view.open", json!({ "group": work_gid }))?;
    assert_eq!(vwork["unread"].as_u64(), Some(1));

    // 5. External rename (new/ -> cur/:2,F) triggers ENOENT
    //    relocation inside article.get without failing!
    let renamed = "1700000100.M1,U=11:2,F";
    fs::rename(
        inbox.join("new").join(&f_inbox),
        inbox.join("cur").join(renamed),
    )
    .map_err(|e| e.to_string())?;

    let art = cli.call("article.get", json!({ "aid": aid }))?;
    assert_eq!(art["state"].as_i64(), Some(2));
    assert_eq!(art["parts"][0]["bytes"].as_u64(), Some(38));
    // Relocation must have refreshed maildir_entry to cur/<renamed>.
    let reader_mid =
        StoreReader::open(&db).map_err(|e| e.to_string())?;
    let md_rows = reader_mid
        .maildir_entries_for_group(
            nnus_core::GroupId::new(inbox_gid),
            nnus_core::Epoch::new(0),
        )
        .map_err(|e| e.to_string())?;
    assert_eq!(md_rows[0].subdir, "cur");
    assert_eq!(md_rows[0].filename, renamed);

    // 6. Persist (*) copies bytes into Pool::Persistent without
    //    deleting Maildir file; unpersist (M-*) releases back.
    let pers = cli.call(
        "article.persist",
        json!({ "aids": [aid], "sync": true }),
    )?;
    assert_eq!(pers["migrated"].as_u64(), Some(1));
    assert!(inbox.join("cur").join(renamed).exists());

    let unpers = cli.call(
        "article.unpersist",
        json!({ "aids": [aid], "sync": true }),
    )?;
    assert_eq!(unpers["migrated"].as_u64(), Some(1));
    assert!(inbox.join("cur").join(renamed).exists());

    // 7. Expire must never touch Maildir groups or files.
    let exp = cli.call(
        "expire.run",
        json!({
            "groups": [inbox_gid, work_gid],
            "now": true,
            "forget_headers": true,
            "compact": false,
            "sync": true
        }),
    )?;
    assert_eq!(exp["bodies_expired"].as_u64(), Some(0));
    assert_eq!(exp["headers_forgotten"].as_u64(), Some(0));
    assert!(inbox.join("cur").join(renamed).exists());

    // 8. Tantivy body search indexes the Maildir message natively!
    let sq = cli.call(
        "search.query",
        json!({
            "q": "body:MaildirE2eNeedle_991",
            "scope": "all"
        }),
    )?;
    assert_eq!(sq["total"].as_u64(), Some(1));

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let ver = reader.verify().map_err(|e| e.to_string())?;
    assert!(ver.ok, "verify errors: {:?}", ver.errors);
    assert_eq!(ver.strict_tables, 25);

    daemon.stop();
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
