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

//! Live `nnusd` runtime combinatorial tests verifying configuration
//! interactions across Maildir, IMAP, NNTP, Feed, `body_storage`,
//! `read_only`, `delete_mode`, `mail_expiry_action`,
//! `background_auth`, and pre-0.3.0 SQLite `'rss' -> 'feed'` upgrade.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use nnus_maildir::{MaildirFlags, MaildirSubdir, deliver_atomic};
use nnus_proto::FrameKind;
use nnus_store::{StoreReader, StoreWriter};
use nnus_test_support::harness::{
    RpcClient, TestDaemon, find_bin_or_err, secure_temp_dir,
};
use nnus_test_support::mock_imap::{
    MockImapConfig, MockImapMessage, MockImapServer,
};
use nnus_test_support::mock_nntp::{
    MockArticle, MockGroup, MockNntpServer, MockNntpState,
};
use serde_json::{Value, json};

fn wait_for_file_condition<F>(timeout: Duration, mut pred: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    pred()
}

fn find_server_id(
    cli: &mut RpcClient,
    name: &str,
) -> Result<i64, String> {
    let srvs = cli.call("server.list", json!({}))?;
    srvs["rows"]
        .as_array()
        .and_then(|rows| {
            rows.iter().find(|r| r[2].as_str() == Some(name))
        })
        .and_then(|r| r[0].as_i64())
        .ok_or_else(|| format!("server '{name}' missing"))
}

fn find_group_id(
    cli: &mut RpcClient,
    name: &str,
) -> Result<i64, String> {
    let gl = cli.call(
        "group.list",
        json!({ "min_level": 1, "max_level": 9 }),
    )?;
    gl["rows"]
        .as_array()
        .and_then(|rows| {
            rows.iter().find(|r| r[5].as_str() == Some(name))
        })
        .and_then(|r| r[0].as_i64())
        .ok_or_else(|| format!("group '{name}' missing"))
}

fn list_dir_names(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .collect()
}

#[test]
fn runtime_maildir_readonly_writable_delete_and_expiry_matrix()
-> Result<(), String> {
    // Case 1: read_only = true + mail_expiry_action = "delete".
    // External Maildir must reject article.delete and leave unread
    // files in new/ untouched across expire.run.
    {
        let dir = secure_temp_dir("cfg-rt", "md-ro")?;
        let md_root = dir.join("maildir");
        let inbox = md_root.join("INBOX");
        let raw = concat!(
            "From: Alice <a@ex.org>\r\n",
            "Subject: Keep Me Safe\r\n",
            "Message-ID: <rt-md-ro-1@ex.org>\r\n",
            "Date: Mon, 01 Jan 2024 10:00:00 +0000\r\n\r\n",
            "Protected read-only body.\r\n"
        );
        let new_file = deliver_atomic(
            &inbox,
            MaildirSubdir::New,
            "1700000001.M1,U=10",
            &MaildirFlags::default(),
            raw.as_bytes(),
        )
        .map_err(|e| e.to_string())?;

        let db = dir.join("meta.sqlite");
        let sock = dir.join("nnusd.sock");
        let cfg = dir.join("config.toml");
        fs::write(
            &cfg,
            format!(
                concat!(
                    "[agent.categories.default]\n",
                    "expirable_wait_days = 0\n",
                    "mail_expiry_action = \"delete\"\n\n",
                    "[servers.md]\n",
                    "kind = \"maildir\"\n",
                    "path = \"{}\"\n",
                    "read_only = true\n"
                ),
                md_root.display()
            ),
        )
        .map_err(|e| e.to_string())?;

        let _daemon =
            TestDaemon::start(&dir, &db, Some(&cfg), &sock, true)?;
        let mut cli = RpcClient::connect(&sock, "rt", "md-ro")?;
        let sid = find_server_id(&mut cli, "md")?;
        let br = cli.call(
            "server.browse",
            json!({ "server_id": sid, "refresh": true }),
        )?;
        if let Some(j) = br["job"].as_u64() {
            cli.wait_job_done(j, Duration::from_secs(10))?;
        }
        cli.call(
            "group.subscribe",
            json!({ "server": "md", "names": ["INBOX"], "level": 3 }),
        )?;
        let gid = find_group_id(&mut cli, "INBOX")?;
        let sn = cli.call("sync.now", json!({ "groups": [gid] }))?;
        if let Some(j) = sn["job"].as_u64() {
            cli.wait_job_done(j, Duration::from_secs(10))?;
        }
        let vo = cli.call(
            "view.open",
            json!({
                "group_id": gid,
                "all": true,
                "auto_sync": false
            }),
        )?;
        let vid = vo["view"].as_u64().ok_or("view")?;
        let snap = vo["snap"].as_u64().ok_or("snap")?;
        let win = cli.call(
            "view.window",
            json!({ "view": vid, "snap": snap, "at": "first" }),
        )?;
        let aid = win["rows"][0][0].as_i64().ok_or("aid")?;

        let (k, err) = cli.call_raw(
            "article.delete",
            json!({ "view": vid, "article_ids": [aid] }),
        )?;
        assert_eq!(k, FrameKind::Error);
        assert_eq!(err["e"]["code"], "read_only_server");

        cli.call(
            "marks.apply",
            json!({
                "view": vid,
                "targets": { "article_ids": [aid] },
                "op": "expirable"
            }),
        )?;
        let ex = cli.call(
            "expire.run",
            json!({
                "groups": [gid],
                "now": true,
                "sync": true
            }),
        )?;
        assert_eq!(ex["bodies_expired"].as_u64().unwrap_or(9), 0);
        assert!(
            inbox.join("new").join(&new_file).exists(),
            "read-only Maildir file in new/ must stay intact"
        );
    }

    // Case 2: read_only = false + delete_mode = "trash-flag" +
    // mail_expiry_action = "delete".  Expired E-marked message gets
    // ':2,ST' trash flag preserving ',U=101'; unread new/ stays put.
    {
        let dir = secure_temp_dir("cfg-rt", "md-trash")?;
        let md_root = dir.join("maildir");
        let inbox = md_root.join("INBOX");
        let unread_file = deliver_atomic(
            &inbox,
            MaildirSubdir::New,
            "1700000010.M1,U=100",
            &MaildirFlags::default(),
            concat!(
                "From: Alice <a@ex.org>\r\n",
                "Subject: Keep Unread\r\n",
                "Message-ID: <rt-md-tr-1@ex.org>\r\n",
                "Date: Mon, 01 Jan 2024 10:00:00 +0000\r\n\r\n",
                "Unread body.\r\n"
            )
            .as_bytes(),
        )
        .map_err(|e| e.to_string())?;
        let seen_flags = MaildirFlags {
            seen: true,
            ..MaildirFlags::default()
        };
        let _exp_file = deliver_atomic(
            &inbox,
            MaildirSubdir::Cur,
            "1700000011.M2,U=101",
            &seen_flags,
            concat!(
                "From: Bob <b@ex.org>\r\n",
                "Subject: Trash Me\r\n",
                "Message-ID: <rt-md-tr-2@ex.org>\r\n",
                "Date: Mon, 01 Jan 2024 11:00:00 +0000\r\n\r\n",
                "Expirable body.\r\n"
            )
            .as_bytes(),
        )
        .map_err(|e| e.to_string())?;

        let db = dir.join("meta.sqlite");
        let sock = dir.join("nnusd.sock");
        let cfg = dir.join("config.toml");
        fs::write(
            &cfg,
            format!(
                concat!(
                    "[agent.categories.default]\n",
                    "expirable_wait_days = 0\n",
                    "mail_expiry_action = \"delete\"\n\n",
                    "[servers.md]\n",
                    "kind = \"maildir\"\n",
                    "path = \"{}\"\n",
                    "read_only = false\n",
                    "delete_mode = \"trash-flag\"\n"
                ),
                md_root.display()
            ),
        )
        .map_err(|e| e.to_string())?;

        let _daemon =
            TestDaemon::start(&dir, &db, Some(&cfg), &sock, true)?;
        let mut cli = RpcClient::connect(&sock, "rt", "md-trash")?;
        let sid = find_server_id(&mut cli, "md")?;
        let br = cli.call(
            "server.browse",
            json!({ "server_id": sid, "refresh": true }),
        )?;
        if let Some(j) = br["job"].as_u64() {
            cli.wait_job_done(j, Duration::from_secs(10))?;
        }
        cli.call(
            "group.subscribe",
            json!({ "server": "md", "names": ["INBOX"], "level": 3 }),
        )?;
        let gid = find_group_id(&mut cli, "INBOX")?;
        let sn = cli.call("sync.now", json!({ "groups": [gid] }))?;
        if let Some(j) = sn["job"].as_u64() {
            cli.wait_job_done(j, Duration::from_secs(10))?;
        }
        let rdr =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let exp_aid = rdr
            .lookup_by_mid("rt-md-tr-2@ex.org")
            .map_err(|e| e.to_string())?
            .ok_or("missing rt-md-tr-2")?
            .aid;

        cli.call(
            "marks.apply",
            json!({
                "group_id": gid,
                "targets": { "article_ids": [exp_aid] },
                "op": "expirable"
            }),
        )?;
        cli.call(
            "expire.run",
            json!({
                "groups": [gid],
                "now": true,
                "sync": true
            }),
        )?;
        let _ =
            cli.call("agent.policy", json!({ "op": "sync-flags" }))?;
        let trashed =
            wait_for_file_condition(Duration::from_secs(5), || {
                list_dir_names(&inbox.join("cur")).iter().any(|n| {
                    n.starts_with("1700000011.M2,U=101:2,")
                        && n.contains('T')
                })
            });
        assert!(
            trashed,
            "trash-flag expiry must keep ,U=101 and T flag: {:?}",
            list_dir_names(&inbox.join("cur"))
        );
        assert!(
            inbox.join("new").join(&unread_file).exists(),
            "unread file must stay in new/"
        );
    }

    // Case 3: read_only = false + delete_mode = "unlink" +
    // mail_expiry_action = "move" -> archives durably into
    // local:archive.2026 before unlinking the Maildir source file.
    {
        let dir = secure_temp_dir("cfg-rt", "md-move")?;
        let md_root = dir.join("maildir");
        let inbox = md_root.join("INBOX");
        let src_file = deliver_atomic(
            &inbox,
            MaildirSubdir::Cur,
            "1700000020.M1,U=201",
            &MaildirFlags::default(),
            concat!(
                "From: Carol <c@ex.org>\r\n",
                "Subject: Archive Me\r\n",
                "Message-ID: <rt-md-mv-1@ex.org>\r\n",
                "Date: Mon, 01 Jan 2024 12:00:00 +0000\r\n\r\n",
                "Archived payload marker 7742.\r\n"
            )
            .as_bytes(),
        )
        .map_err(|e| e.to_string())?;

        let db = dir.join("meta.sqlite");
        let sock = dir.join("nnusd.sock");
        let cfg = dir.join("config.toml");
        fs::write(
            &cfg,
            format!(
                concat!(
                    "[agent.categories.default]\n",
                    "expirable_wait_days = 0\n",
                    "mail_expiry_action = \"move\"\n",
                    "mail_expiry_group = \"local:archive.2026\"\n\n",
                    "[servers.md]\n",
                    "kind = \"maildir\"\n",
                    "path = \"{}\"\n",
                    "read_only = false\n",
                    "delete_mode = \"unlink\"\n"
                ),
                md_root.display()
            ),
        )
        .map_err(|e| e.to_string())?;

        let _daemon =
            TestDaemon::start(&dir, &db, Some(&cfg), &sock, true)?;
        let mut cli = RpcClient::connect(&sock, "rt", "md-move")?;
        let sid = find_server_id(&mut cli, "md")?;
        let br = cli.call(
            "server.browse",
            json!({ "server_id": sid, "refresh": true }),
        )?;
        if let Some(j) = br["job"].as_u64() {
            cli.wait_job_done(j, Duration::from_secs(10))?;
        }
        cli.call(
            "group.subscribe",
            json!({ "server": "md", "names": ["INBOX"], "level": 3 }),
        )?;
        let gid = find_group_id(&mut cli, "INBOX")?;
        let sn = cli.call("sync.now", json!({ "groups": [gid] }))?;
        if let Some(j) = sn["job"].as_u64() {
            cli.wait_job_done(j, Duration::from_secs(10))?;
        }
        let rdr =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let aid = rdr
            .lookup_by_mid("rt-md-mv-1@ex.org")
            .map_err(|e| e.to_string())?
            .ok_or("missing rt-md-mv-1")?
            .aid;

        cli.call(
            "marks.apply",
            json!({
                "group_id": gid,
                "targets": { "article_ids": [aid] },
                "op": "expirable"
            }),
        )?;
        cli.call(
            "expire.run",
            json!({
                "groups": [gid],
                "now": true,
                "sync": true
            }),
        )?;
        let _ =
            cli.call("agent.policy", json!({ "op": "sync-flags" }))?;
        let src_path = inbox.join("cur").join(&src_file);
        assert!(
            wait_for_file_condition(Duration::from_secs(5), || {
                !src_path.exists()
            }),
            "unlink delete_mode must remove source after archive"
        );
        let arch_gid = find_group_id(&mut cli, "archive.2026")?;
        let arch_open = cli.call(
            "view.open",
            json!({
                "group_id": arch_gid,
                "all": true,
                "auto_sync": false
            }),
        )?;
        assert_eq!(arch_open["total"].as_u64(), Some(1));
    }

    Ok(())
}

#[test]
fn runtime_imap_readonly_vs_writable_and_expiry_matrix()
-> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;

    // Cases 4, 5, 6: IMAP read_only=true, read_only=false + keep,
    // read_only=false + delete.
    let cases = [
        ("im-ro", true, "delete", false),
        ("im-keep", false, "keep", false),
        ("im-del", false, "delete", true),
    ];

    for (label, read_only, expiry_action, expect_removed) in cases {
        let mock = rt
            .block_on(
                MockImapServer::spawn(MockImapConfig::default()),
            )
            .map_err(|e| e.to_string())?;
        mock.push_message(
            "INBOX",
            MockImapMessage::simple(
                1,
                "<rt-imap-1@ex.org>",
                "IMAP Policy Test",
                "Body content",
                &[],
            ),
        );

        let dir = secure_temp_dir("cfg-rt", label)?;
        let db = dir.join("meta.sqlite");
        let sock = dir.join("nnusd.sock");
        let cfg = dir.join("config.toml");
        fs::write(
            &cfg,
            format!(
                concat!(
                    "[agent.categories.default]\n",
                    "expirable_wait_days = 0\n",
                    "mail_expiry_action = \"{expiry}\"\n\n",
                    "[servers.im]\n",
                    "kind = \"imap\"\n",
                    "host = \"127.0.0.1\"\n",
                    "port = {port}\n",
                    "tls = \"none\"\n",
                    "idle = false\n",
                    "read_only = {ro}\n"
                ),
                expiry = expiry_action,
                port = mock.addr().port(),
                ro = read_only
            ),
        )
        .map_err(|e| e.to_string())?;

        let _daemon =
            TestDaemon::start(&dir, &db, Some(&cfg), &sock, true)?;
        let mut cli = RpcClient::connect(&sock, "rt", label)?;
        let sid = find_server_id(&mut cli, "im")?;
        let br = cli.call(
            "server.browse",
            json!({ "server_id": sid, "refresh": true }),
        )?;
        if let Some(j) = br["job"].as_u64() {
            cli.wait_job_done(j, Duration::from_secs(10))?;
        }
        cli.call(
            "group.subscribe",
            json!({ "server": "im", "names": ["INBOX"], "level": 3 }),
        )?;
        let gid = find_group_id(&mut cli, "INBOX")?;
        let sn = cli.call("sync.now", json!({ "groups": [gid] }))?;
        if let Some(j) = sn["job"].as_u64() {
            cli.wait_job_done(j, Duration::from_secs(10))?;
        }
        let vo = cli.call(
            "view.open",
            json!({
                "group_id": gid,
                "all": true,
                "auto_sync": false
            }),
        )?;
        let vid = vo["view"].as_u64().ok_or("view")?;
        let snap = vo["snap"].as_u64().ok_or("snap")?;
        let win = cli.call(
            "view.window",
            json!({ "view": vid, "snap": snap, "at": "first" }),
        )?;
        let aid = win["rows"][0][0].as_i64().ok_or("aid")?;

        if read_only {
            let (k, err) = cli.call_raw(
                "article.delete",
                json!({ "view": vid, "article_ids": [aid] }),
            )?;
            assert_eq!(k, FrameKind::Error);
            assert_eq!(err["e"]["code"], "read_only_server");
        }

        cli.call(
            "marks.apply",
            json!({
                "view": vid,
                "targets": { "article_ids": [aid] },
                "op": "expirable"
            }),
        )?;
        cli.call(
            "expire.run",
            json!({
                "groups": [gid],
                "now": true,
                "sync": true
            }),
        )?;
        let _ =
            cli.call("agent.policy", json!({ "op": "sync-flags" }))?;
        let removed_ok =
            wait_for_file_condition(Duration::from_secs(3), || {
                mock.message_flags("INBOX", 1).is_none()
            });
        assert_eq!(
            removed_ok, expect_removed,
            "case {label} IMAP remote removal mismatch"
        );
    }

    Ok(())
}

#[test]
fn runtime_nntp_body_storage_and_manual_background_auth_matrix()
-> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;

    let mut articles = BTreeMap::new();
    articles.insert(
        1,
        MockArticle {
            num: 1,
            subject: "NNTP Maildir Storage".to_owned(),
            from: "Alice <a@ex.org>".to_owned(),
            date: "Mon, 01 Jan 2026 10:00:00 +0000".to_owned(),
            message_id: "<rt-nntp-md-1@ex.org>".to_owned(),
            references: String::new(),
            bytes: 180,
            lines: 4,
            xref: Some("mock comp.storage.lab:1".to_owned()),
        },
    );
    let mut state = MockNntpState::default();
    state.groups.insert(
        "comp.storage.lab".to_owned(),
        MockGroup {
            low: 1,
            high: 1,
            status: Some("y".to_owned()),
            description: Some("Storage lab".to_owned()),
            articles,
        },
    );
    let mock = rt
        .block_on(MockNntpServer::start(state))
        .map_err(|e| e.to_string())?;
    let endpoint = mock.endpoint();
    let (host, port) = endpoint.rsplit_once(':').ok_or("endpoint")?;

    // Case 7: general.body_storage = "maildir" + NNTP read_only=true.
    // Copying an NNTP article into local:archive.2026 writes into
    // managed Maildir; article.delete on NNTP returns
    // read_only_server.
    {
        let dir = secure_temp_dir("cfg-rt", "nntp-md")?;
        let db = dir.join("meta.sqlite");
        let sock = dir.join("nnusd.sock");
        let cfg = dir.join("config.toml");
        fs::write(
            &cfg,
            format!(
                concat!(
                    "[general]\n",
                    "body_storage = \"maildir\"\n\n",
                    "[servers.news]\n",
                    "kind = \"nntp\"\n",
                    "host = \"{host}\"\n",
                    "port = {port}\n",
                    "tls = \"none\"\n",
                    "compress = \"off\"\n",
                    "read_only = true\n"
                ),
                host = host,
                port = port
            ),
        )
        .map_err(|e| e.to_string())?;

        let _daemon =
            TestDaemon::start(&dir, &db, Some(&cfg), &sock, true)?;
        let mut cli = RpcClient::connect(&sock, "rt", "nntp-md")?;
        cli.call(
            "group.subscribe",
            json!({
                "server": "news",
                "names": ["comp.storage.lab"],
                "level": 3
            }),
        )?;
        let gid = find_group_id(&mut cli, "comp.storage.lab")?;
        let sn = cli.call("sync.now", json!({ "groups": [gid] }))?;
        if let Some(j) = sn["job"].as_u64() {
            cli.wait_job_done(j, Duration::from_secs(10))?;
        }
        let vo = cli.call(
            "view.open",
            json!({
                "group_id": gid,
                "all": true,
                "auto_sync": false
            }),
        )?;
        let vid = vo["view"].as_u64().ok_or("view")?;
        let snap = vo["snap"].as_u64().ok_or("snap")?;
        let win = cli.call(
            "view.window",
            json!({ "view": vid, "snap": snap, "at": "first" }),
        )?;
        let aid = win["rows"][0][0].as_i64().ok_or("aid")?;

        let art = cli.call(
            "article.get",
            json!({ "article_id": aid, "fetch": true }),
        )?;
        assert_eq!(art["article_id"].as_i64(), Some(aid));

        let cp = cli.call(
            "article.copy",
            json!({
                "view": vid,
                "article_ids": [aid],
                "to_group": "local:archive.2026",
                "create_target": true,
                "sync": true
            }),
        )?;
        assert_eq!(cp["copied"].as_u64(), Some(1));

        let managed_cur = dir.join("maildir/local/archive.2026/cur");
        assert!(
            !list_dir_names(&managed_cur).is_empty(),
            "local archive missing in managed Maildir {managed_cur:?}"
        );

        let (k, err) = cli.call_raw(
            "article.delete",
            json!({ "view": vid, "article_ids": [aid] }),
        )?;
        assert_eq!(k, FrameKind::Error);
        assert_eq!(err["e"]["code"], "read_only_server");
    }

    // Case 8: cached server with active_refresh = "always" +
    // background_auth = "no-prompt" + cold command auth helper
    // returns refresh_skipped = "cold_auth" without running helper;
    // active_refresh = "manual" suppresses revalidation completely.
    for (label, refresh_mode, expect_skip) in [
        ("nntp-cold-auth", "always", Some("cold_auth")),
        ("nntp-manual", "manual", None),
    ] {
        let dir = secure_temp_dir("cfg-rt", label)?;
        let db = dir.join("meta.sqlite");
        let sock = dir.join("nnusd.sock");
        let cfg = dir.join("config.toml");
        fs::write(
            &cfg,
            format!(
                concat!(
                    "[general]\n",
                    "active_refresh = \"{refresh}\"\n",
                    "background_auth = \"no-prompt\"\n\n",
                    "[servers.auth-news]\n",
                    "kind = \"nntp\"\n",
                    "host = \"{host}\"\n",
                    "port = {port}\n",
                    "tls = \"none\"\n",
                    "allow_insecure_auth = true\n",
                    "[servers.auth-news.auth]\n",
                    "provider = \"command\"\n",
                    "argv = [\"/usr/bin/env\", \"false\"]\n",
                    "username = \"alice\"\n"
                ),
                refresh = refresh_mode,
                host = host,
                port = port
            ),
        )
        .map_err(|e| e.to_string())?;

        let _daemon =
            TestDaemon::start(&dir, &db, Some(&cfg), &sock, true)?;
        let mut cli = RpcClient::connect(&sock, "rt", label)?;
        cli.call(
            "group.subscribe",
            json!({
                "server": "auth-news",
                "names": ["comp.storage.lab"],
                "level": 3
            }),
        )?;
        let sid = find_server_id(&mut cli, "auth-news")?;
        let br = cli.call(
            "server.browse",
            json!({ "server_id": sid, "refresh": false }),
        )?;
        assert!(
            br["job"].is_null(),
            "{label} must not spawn silent browse job: {br}"
        );
        assert_eq!(
            br["refresh_skipped"].as_str(),
            expect_skip,
            "{label} refresh_skipped mismatch: {br}"
        );
    }

    Ok(())
}

#[test]
fn runtime_legacy_sqlite_rss_upgrade_and_doctor_e2e()
-> Result<(), String> {
    let nnusctl = find_bin_or_err("nnusctl")?;
    let dir = secure_temp_dir("cfg-rt", "rss-upgrade")?;
    let data_home = dir.join("data-home");
    let cfg_home = dir.join("state");
    let cache_home = dir.join("cache-home");
    let db_dir = data_home.join("nnus");
    fs::create_dir_all(&db_dir).map_err(|e| e.to_string())?;
    let db = db_dir.join("meta.sqlite");

    // Seed a genuine pre-0.3.0 schema carrying server kind 'rss'.
    {
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
    }
    let conn =
        rusqlite::Connection::open(&db).map_err(|e| e.to_string())?;
    conn.execute_batch(concat!(
        "PRAGMA foreign_keys = OFF;",
        "DROP TABLE server;",
        "CREATE TABLE server(",
        "  id INTEGER PRIMARY KEY,",
        "  kind TEXT NOT NULL CHECK (",
        "    kind IN ('nntp','imap','rss','smtp','local','maildir')",
        "  ),",
        "  name TEXT NOT NULL UNIQUE,",
        "  config TEXT NOT NULL,",
        "  caps TEXT,",
        "  state INTEGER NOT NULL DEFAULT 0,",
        "  active_fetched INTEGER,",
        "  ephemeral INTEGER NOT NULL DEFAULT 0",
        ") STRICT;",
        "INSERT INTO server(id, kind, name, config)",
        "  VALUES (1, 'rss', 'feeds', '{}');",
        "INSERT INTO group_info(server, name, kind)",
        "  VALUES (1, 'legacy-feed', 2);",
        "PRAGMA foreign_keys = ON;"
    ))
    .map_err(|e| e.to_string())?;
    drop(conn);

    // 1. `nnusctl doctor --json` must flag the legacy 'rss' schema.
    let before = Command::new(&nnusctl)
        .args(["doctor", "--json"])
        .env("HOME", &dir)
        .env("XDG_DATA_HOME", &data_home)
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("XDG_CACHE_HOME", &cache_home)
        .env("XDG_STATE_HOME", &cfg_home)
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(before.status.success());
    let bval: Value = serde_json::from_slice(&before.stdout)
        .map_err(|e| e.to_string())?;
    let bwarns = bval["warnings"]
        .as_array()
        .ok_or("expected legacy rss doctor warning")?;
    assert!(
        bwarns
            .iter()
            .filter_map(Value::as_str)
            .any(|w| w.contains("legacy server kind 'rss'")),
        "missing legacy rss warning: {bwarns:?}"
    );

    // 2. Starting `nnusd` upgrades the schema in place seamlessly.
    let sock = dir.join("nnusd.sock");
    let atom: PathBuf = dir.join("rt.atom");
    fs::write(
        &atom,
        concat!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
            "<feed xmlns=\"http://www.w3.org/2005/Atom\">\n",
            "  <title>Upgraded Feed</title>\n",
            "  <id>urn:uuid:rt-upg</id>\n",
            "  <updated>2026-01-01T00:00:00Z</updated>\n",
            "  <entry>\n",
            "    <title>Post 1</title>\n",
            "    <id>rt-upg-1</id>\n",
            "    <updated>2026-01-01T01:00:00Z</updated>\n",
            "    <content type=\"text\">ok</content>\n",
            "  </entry>\n",
            "</feed>\n"
        ),
    )
    .map_err(|e| e.to_string())?;

    let _daemon = TestDaemon::start(&dir, &db, None, &sock, true)?;
    let mut cli = RpcClient::connect(&sock, "rt", "rss-upg")?;
    let srvs = cli.call("server.list", json!({}))?;
    assert!(
        srvs["rows"].as_array().into_iter().flatten().any(|r| {
            r[1].as_str() == Some("feed")
                && r[2].as_str() == Some("feeds")
        }),
        "upgraded 'feeds' server must report kind='feed': {srvs}"
    );
    let added = cli.call(
        "feed.add",
        json!({
            "url": format!("file://{}", atom.display()),
            "sync": true
        }),
    )?;
    assert_eq!(added["name"].as_str(), Some("Upgraded Feed"));
    assert!(find_group_id(&mut cli, "legacy-feed").is_ok());

    // 3. `nnusctl doctor --json` reports zero legacy warnings after.
    let after = Command::new(&nnusctl)
        .args(["doctor", "--json"])
        .env("HOME", &dir)
        .env("XDG_DATA_HOME", &data_home)
        .env("XDG_CONFIG_HOME", &cfg_home)
        .env("XDG_CACHE_HOME", &cache_home)
        .env("XDG_STATE_HOME", &cfg_home)
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(after.status.success());
    let aval: Value = serde_json::from_slice(&after.stdout)
        .map_err(|e| e.to_string())?;
    assert!(
        aval.get("warnings").is_none(),
        "unexpected doctor warnings after upgrade: {aval}"
    );
    Ok(())
}
