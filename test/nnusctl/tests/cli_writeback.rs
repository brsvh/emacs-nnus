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

//! Black-box CLI process tests for `nnusctl oplog status`, `nnusctl
//! oplog flush` (offline & live `--socket`), and writable server
//! configuration checks.

use std::fs;
use std::process::Command;
use std::time::Duration;

use nnus_test_support::harness::{
    RpcClient, TestDaemon, find_bin_or_err, secure_temp_dir,
};
use nnus_test_support::mock_imap::{
    MockImapConfig, MockImapMessage, MockImapServer,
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
fn cli_oplog_status_and_flush_offline_and_live_socket()
-> Result<(), String> {
    let ctl = find_bin_or_err("nnusctl")?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let mock = rt
        .block_on(MockImapServer::spawn(MockImapConfig::default()))
        .map_err(|e| e.to_string())?;
    mock.push_message(
        "INBOX",
        MockImapMessage {
            uid: 1,
            date: "Mon, 01 Jan 2026 12:00:00 +0000".to_owned(),
            internaldate: "01-Jan-2026 12:00:00 +0000".to_owned(),
            subject: "Oplog CLI".to_owned(),
            from_name: "Alice".to_owned(),
            from_mailbox: "alice".to_owned(),
            from_host: "example.org".to_owned(),
            to: Vec::new(),
            cc: Vec::new(),
            message_id: "<ctl-op-1@t>".to_owned(),
            in_reply_to: None,
            references: None,
            raw_body: concat!(
                "From: Alice <alice@example.org>\r\n",
                "Date: Mon, 01 Jan 2026 12:00:00 +0000\r\n",
                "Subject: Oplog CLI\r\n",
                "Message-ID: <ctl-op-1@t>\r\n",
                "\r\n",
                "Body\r\n"
            )
            .as_bytes()
            .to_vec(),
            flags: Vec::new(),
            modseq: 1,
            gm_msgid: None,
            gm_labels: Vec::new(),
        },
    );

    let dir = secure_temp_dir("ctl-oplog", "cli")?;
    let db = dir.join("meta.sqlite");
    let sock = dir.join("nnusd.sock");
    let cfg = dir.join("config.toml");
    fs::write(
        &cfg,
        format!(
            concat!(
                "[agent.categories.default]\n",
                "mail_expiry_target = \"none\"\n\n",
                "[servers.imcli]\n",
                "kind = \"imap\"\n",
                "host = \"127.0.0.1\"\n",
                "port = {}\n",
                "tls = \"none\"\n",
                "idle = false\n",
                "read_only = false\n"
            ),
            mock.addr().port()
        ),
    )
    .map_err(|e| e.to_string())?;

    // 1. `config check` validates writable IMAP config cleanly.
    let chk = Command::new(&ctl)
        .args(["config", "check", "--config"])
        .arg(&cfg)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        chk.status.success(),
        "config check failed: {}",
        String::from_utf8_lossy(&chk.stderr)
    );

    // 2. Start daemon, sync INBOX, go unplugged (`J j`), catch-up so
    //    one pending `sync_oplog` row stays queued, then stop daemon
    //    to test offline `nnusctl oplog status` & `flush`.
    let daemon =
        TestDaemon::start(&dir, &db, Some(&cfg), &sock, false)?;
    {
        let mut cli = RpcClient::connect(&sock, "ctl-oplog", "seed")?;
        let srvs = cli.call("server.list", json!({}))?;
        let sid = srvs["rows"]
            .as_array()
            .and_then(|a| {
                a.iter().find(|r| r[2].as_str() == Some("imcli"))
            })
            .and_then(|r| r[0].as_i64())
            .ok_or("imcli missing")?;
        let br = cli.call(
            "server.browse",
            json!({ "sid": sid, "refresh": true }),
        )?;
        if let Some(j) = br["job"].as_u64() {
            wait_job_done(&mut cli, j)?;
        }
        cli.call(
            "group.subscribe",
            json!({
                "server": "imcli",
                "names": ["INBOX"],
                "level": 3
            }),
        )?;
        let gl = cli.call(
            "group.list",
            json!({ "min_level": 1, "max_level": 5 }),
        )?;
        let gid = gl["rows"]
            .as_array()
            .and_then(|a| {
                a.iter().find(|r| r[5].as_str() == Some("INBOX"))
            })
            .and_then(|r| r[0].as_i64())
            .ok_or("INBOX missing")?;
        let sn = cli.call("sync.now", json!({ "groups": [gid] }))?;
        if let Some(j) = sn["job"].as_u64() {
            wait_job_done(&mut cli, j)?;
        }
        cli.call(
            "agent.policy",
            json!({ "op": "set-plugged", "plugged": false }),
        )?;
        cli.call(
            "group.catchup",
            json!({ "targets": [gid], "all": false }),
        )?;
    }
    daemon.stop();

    // 3. Offline `nnusctl oplog status --state pending --json`
    let st_out = Command::new(&ctl)
        .args(["oplog", "status", "--db"])
        .arg(&db)
        .args(["--state", "pending", "--json"])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        st_out.status.success(),
        "oplog status failed: {}",
        String::from_utf8_lossy(&st_out.stderr)
    );
    let st_json: Value = serde_json::from_slice(&st_out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(st_json["stats"]["pending"].as_u64(), Some(1));
    assert_eq!(st_json["entries"].as_array().map(Vec::len), Some(1));

    // 4. Offline `nnusctl oplog flush --db ... --config ... --json`
    let fl_out = Command::new(&ctl)
        .args(["oplog", "flush", "--db"])
        .arg(&db)
        .args(["--config"])
        .arg(&cfg)
        .args(["--force-offline", "--json"])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        fl_out.status.success(),
        "oplog flush failed: {}",
        String::from_utf8_lossy(&fl_out.stderr)
    );
    let fl_json: Value = serde_json::from_slice(&fl_out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(fl_json["rows_completed"].as_u64(), Some(1));
    assert!(
        mock.message_flags("INBOX", 1)
            .unwrap_or_default()
            .iter()
            .any(|f| f.eq_ignore_ascii_case("\\Seen")),
        "offline oplog flush must push \\Seen to IMAP"
    );

    // 5. Live `--socket` flush path via running daemon: while still
    //    unplugged it refuses, then after plugging back in succeeds.
    let daemon2 =
        TestDaemon::start(&dir, &db, Some(&cfg), &sock, true)?;
    let unplugged_fl = Command::new(&ctl)
        .args(["oplog", "flush", "--socket"])
        .arg(&sock)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(!unplugged_fl.status.success());
    assert!(
        String::from_utf8_lossy(&unplugged_fl.stderr)
            .contains("unplugged")
    );
    {
        let mut cli2 =
            RpcClient::connect(&sock, "ctl-oplog", "plug")?;
        cli2.call(
            "agent.policy",
            json!({ "op": "set-plugged", "plugged": true }),
        )?;
    }
    let live_fl = Command::new(&ctl)
        .args(["oplog", "flush", "--socket"])
        .arg(&sock)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        live_fl.status.success(),
        "live oplog flush failed: {}",
        String::from_utf8_lossy(&live_fl.stderr)
    );
    let live_json: Value = serde_json::from_slice(&live_fl.stdout)
        .map_err(|e| e.to_string())?;
    assert!(live_json["synced_flags"].is_u64());

    daemon2.stop();
    Ok(())
}
