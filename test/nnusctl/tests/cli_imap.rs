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

//! CLI process tests for IMAP support in `nnusctl config check`,
//! `server list`, `server test`, `server browse`, `sync`, `fetch`,
//! and `show`.

use std::fs;
use std::process::Command;

use nnus_test_support::harness::{find_bin_or_err, secure_temp_dir};
use nnus_test_support::mock_imap::{
    MockImapConfig, MockImapMessage, MockImapServer,
};
use serde_json::Value;

#[test]
fn cli_imap_test_browse_sync_fetch_and_show() -> Result<(), String> {
    let ctl = find_bin_or_err("nnusctl")?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    let mock = rt
        .block_on(MockImapServer::spawn(MockImapConfig {
            qresync: true,
            condstore: true,
            compress_deflate: true,
            ..Default::default()
        }))
        .map_err(|e| e.to_string())?;
    mock.add_mailbox("Archive", 200, Some("\\Archive"), false);
    mock.push_message(
        "INBOX",
        MockImapMessage {
            uid: 1,
            date: "Mon, 01 Jan 2026 12:00:00 +0000".to_owned(),
            internaldate: "01-Jan-2026 12:00:00 +0000".to_owned(),
            subject: "CLI IMAP Subject".to_owned(),
            from_name: "Alice".to_owned(),
            from_mailbox: "alice".to_owned(),
            from_host: "example.org".to_owned(),
            to: vec![(
                "Bob".to_owned(),
                "bob".to_owned(),
                "example.org".to_owned(),
            )],
            cc: Vec::new(),
            message_id: "<cli-imap-1@example.org>".to_owned(),
            in_reply_to: None,
            references: None,
            raw_body: concat!(
                "From: Alice <alice@example.org>\r\n",
                "Subject: CLI IMAP Subject\r\n",
                "Message-ID: <cli-imap-1@example.org>\r\n",
                "\r\n",
                "CLI_IMAP_BODY_TOKEN_889\r\n"
            )
            .as_bytes()
            .to_vec(),
            flags: Vec::new(),
            modseq: 1,
            gm_msgid: None,
            gm_labels: Vec::new(),
        },
    );

    let dir = secure_temp_dir("ctl-imap", "cli")?;
    let db = dir.join("meta.sqlite");
    let cache_dir = dir.join("cache");
    let cfg = dir.join("config.toml");
    let cfg_text = format!(
        concat!(
            "[servers.cli-imap]\n",
            "kind = \"imap\"\n",
            "host = \"127.0.0.1\"\n",
            "port = {}\n",
            "tls = \"none\"\n",
            "compress = \"auto\"\n",
            "idle = true\n",
            "idle_mailboxes = [\"INBOX\"]\n",
        ),
        mock.addr().port()
    );
    fs::write(&cfg, cfg_text).map_err(|e| e.to_string())?;

    // 1. config check accepts IMAP server config.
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

    // 2. server test probes IMAP capabilities and read-only audit.
    let tst = Command::new(&ctl)
        .args(["server", "test", "--server", "cli-imap", "--config"])
        .arg(&cfg)
        .args(["--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        tst.status.success(),
        "server test failed: {}",
        String::from_utf8_lossy(&tst.stderr)
    );
    let tst_j: Value = serde_json::from_slice(&tst.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(tst_j["strictly_readonly"].as_bool(), Some(true));
    assert_eq!(tst_j["compression_active"].as_bool(), Some(true));

    // 3. server browse discovers INBOX and Archive.
    let br = Command::new(&ctl)
        .args([
            "server",
            "browse",
            "--server",
            "cli-imap",
            "--refresh",
            "--config",
        ])
        .arg(&cfg)
        .args(["--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        br.status.success(),
        "server browse failed: {}",
        String::from_utf8_lossy(&br.stderr)
    );
    let br_j: Value = serde_json::from_slice(&br.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(br_j["refreshed"].as_bool(), Some(true));
    assert!(br_j["page"]["total"].as_u64().unwrap_or(0) >= 2);

    // 4. sync --server cli-imap --group INBOX syncs message 1.
    let syn = Command::new(&ctl)
        .args([
            "sync", "--server", "cli-imap", "--group", "INBOX",
            "--config",
        ])
        .arg(&cfg)
        .args(["--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        syn.status.success(),
        "sync failed: {}",
        String::from_utf8_lossy(&syn.stderr)
    );
    let syn_j: Value = serde_json::from_slice(&syn.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(syn_j["added"].as_u64(), Some(1));

    // 5. fetch --server cli-imap --group INBOX --all downloads body.
    let ft = Command::new(&ctl)
        .args([
            "fetch", "--server", "cli-imap", "--group", "INBOX",
            "--all", "--config",
        ])
        .arg(&cfg)
        .args(["--db"])
        .arg(&db)
        .args(["--cache-dir"])
        .arg(&cache_dir)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        ft.status.success(),
        "fetch failed: {}",
        String::from_utf8_lossy(&ft.stderr)
    );
    let ft_j: Value = serde_json::from_slice(&ft.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(ft_j["fetched"].as_u64(), Some(1));

    // 6. show 1 renders cached IMAP body offline.
    let sh = Command::new(&ctl)
        .args(["show", "1", "--db"])
        .arg(&db)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        sh.status.success(),
        "show failed: {}",
        String::from_utf8_lossy(&sh.stderr)
    );
    let rendered = String::from_utf8_lossy(&sh.stdout);
    assert!(
        rendered.contains("CLI_IMAP_BODY_TOKEN_889"),
        "missing IMAP body in show output: {rendered}"
    );

    drop(mock);
    Ok(())
}
