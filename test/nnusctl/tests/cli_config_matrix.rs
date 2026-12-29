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

//! CLI end-to-end checks for `nnusctl config check` across valid,
//! advisory-producing, and conflicting configuration matrices.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use nnus_test_support::mock_nntp::{
    MockArticle, MockGroup, MockNntpServer, MockNntpState,
};

fn unique_temp_dir(prefix: &str) -> Result<PathBuf, std::io::Error> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = env::temp_dir()
        .join(format!("{prefix}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn find_nnusctl_bin() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("NNUSCTL_BIN")
        && !explicit.is_empty()
    {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    let exe = env::current_exe().ok()?;
    let profile_dir = exe.parent()?.parent()?;
    let direct = profile_dir.join("nnusctl");
    if direct.is_file() {
        return Some(direct);
    }
    let release =
        profile_dir.parent()?.join("release").join("nnusctl");
    release.is_file().then_some(release)
}

#[test]
fn cli_config_check_enforces_errors_warnings_and_redaction()
-> Result<(), String> {
    let ctl = find_nnusctl_bin().ok_or("missing nnusctl binary")?;
    let dir =
        unique_temp_dir("nnus-cfg-cli").map_err(|e| e.to_string())?;

    // 1. Clean canonical 0.3.0 config produces ok=true, 0 warnings,
    //    overview_depth in JSON, and zero secret path leakage.
    let clean_path = dir.join("clean.toml");
    fs::write(
        &clean_path,
        concat!(
            "[general]\n",
            "overview_depth = 321\n",
            "background_auth = \"no-prompt\"\n\n",
            "[agent.categories.default]\n",
            "mail_expiry_action = \"move\"\n",
            "mail_expiry_group = \"local:archive.2026\"\n\n",
            "[servers.work]\n",
            "kind = \"maildir\"\n",
            "path = \"/var/mail/work\"\n",
            "delete_mode = \"trash-flag\"\n\n",
            "[servers.news]\n",
            "kind = \"nntp\"\n",
            "host = \"news.example.org\"\n",
            "[servers.news.auth]\n",
            "provider = \"pass\"\n",
            "entry = \"nntp/super-secret-entry\"\n",
        ),
    )
    .map_err(|e| e.to_string())?;

    let out = Command::new(&ctl)
        .args(["config", "check", "--json", "--config"])
        .arg(&clean_path)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        out.status.success(),
        "clean config check failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        !stdout.contains("super-secret-entry"),
        "config check JSON leaked pass entry"
    );
    let v: serde_json::Value =
        serde_json::from_str(&stdout).map_err(|e| e.to_string())?;
    assert_eq!(v["ok"], true);
    assert_eq!(v["general"]["overview_depth"], 321);
    assert_eq!(v["warnings"].as_array().map(Vec::len), Some(0));

    // 2. Multi-advisory config succeeds with structured warnings.
    let warn_path = dir.join("warn.toml");
    fs::write(
        &warn_path,
        concat!(
            "[agent]\n",
            "covered_servers = [\"ghost\", \"md\"]\n",
            "[agent.categories.default]\n",
            "mail_expiry_action = \"delete\"\n\n",
            "[servers.news]\n",
            "kind = \"nntp\"\n",
            "host = \"news.example.org\"\n",
            "body_storage = \"maildir\"\n",
            "read_only = false\n",
            "background_auth = \"anonymous\"\n",
            "auto_sync_interval_secs = 60\n",
            "[servers.news.auth]\n",
            "provider = \"pass\"\n",
            "entry = \"nntp/secret\"\n\n",
            "[servers.md]\n",
            "kind = \"maildir\"\n",
            "path = \"/var/mail/ro\"\n",
            "read_only = true\n\n",
            "[[feeds]]\n",
            "url = \"https://example.org/rss.xml\"\n",
            "interval_secs = 60\n",
        ),
    )
    .map_err(|e| e.to_string())?;

    let wout = Command::new(&ctl)
        .args(["config", "check", "--json", "--config"])
        .arg(&warn_path)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(wout.status.success());
    let wv: serde_json::Value = serde_json::from_slice(&wout.stdout)
        .map_err(|e| e.to_string())?;
    let warns =
        wv["warnings"].as_array().ok_or("missing warnings array")?;
    assert!(
        warns.len() >= 6,
        "expected >= 6 advisories, got {warns:?}"
    );

    // 3. Conflicting configurations fail with exit status != 0.
    let bad_configs = [
        concat!(
            "[servers.md]\nkind = \"maildir\"\n",
            "path = \"/var/mail\"\nhost = \"x.example.org\"\n"
        ),
        concat!(
            "[servers.md]\nkind = \"maildir\"\n",
            "path = \"/var/mail\"\nbody_storage = \"nnpk\"\n"
        ),
        concat!(
            "[servers.im]\nkind = \"imap\"\n",
            "host = \"imap.example.org\"\ndelete_mode = \"unlink\"\n"
        ),
        concat!(
            "[servers.f]\nkind = \"feed\"\n",
            "host = \"example.org\"\nread_only = false\n"
        ),
        concat!(
            "[agent.categories.c]\n",
            "mail_expiry_action = \"move\"\n"
        ),
    ];
    for (idx, body) in bad_configs.iter().enumerate() {
        let p = dir.join(format!("bad-{idx}.toml"));
        fs::write(&p, body).map_err(|e| e.to_string())?;
        let res = Command::new(&ctl)
            .args(["config", "check", "--config"])
            .arg(&p)
            .output()
            .map_err(|e| e.to_string())?;
        assert!(
            !res.status.success(),
            "bad config #{idx} unexpectedly succeeded"
        );
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn cli_sync_nntp_works_without_overview_flag()
-> Result<(), String> {
    let ctl = find_nnusctl_bin().ok_or("missing nnusctl binary")?;
    let dir = unique_temp_dir("nnus-sync-cli")
        .map_err(|e| e.to_string())?;
    let db_path = dir.join("meta.sqlite");

    let mut state = MockNntpState::default();
    let mut articles = BTreeMap::new();
    articles.insert(
        1,
        MockArticle {
            num: 1,
            subject: "No overview flag required".to_owned(),
            from: "Alice <alice@example.org>".to_owned(),
            date: "Mon, 01 Dec 2025 10:00:00 +0000".to_owned(),
            message_id: "<no-ov-flag-1@example.org>".to_owned(),
            references: String::new(),
            bytes: 120,
            lines: 3,
            xref: None,
        },
    );
    state.groups.insert(
        "comp.test.sync".to_owned(),
        MockGroup {
            low: 1,
            high: 1,
            status: Some("y".to_owned()),
            description: None,
            articles,
        },
    );
    let mock = MockNntpServer::start(state)
        .await
        .map_err(|e| e.to_string())?;
    let endpoint = mock.endpoint();

    let out = tokio::process::Command::new(&ctl)
        .args([
            "sync",
            "--server",
            "local-mock",
            "--group",
            "comp.test.sync",
            "--endpoint",
            &endpoint,
            "--db",
        ])
        .arg(&db_path)
        .arg("--json")
        .output()
        .await
        .map_err(|e| e.to_string())?;
    assert!(
        out.status.success(),
        "nnusctl sync without --overview failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(v["messages_inserted"], 1);

    // Explicit --overview alias remains accepted.
    let alias_out = tokio::process::Command::new(&ctl)
        .args([
            "sync",
            "--overview",
            "--server",
            "local-mock",
            "--group",
            "comp.test.sync",
            "--endpoint",
            &endpoint,
            "--db",
        ])
        .arg(&db_path)
        .arg("--json")
        .output()
        .await
        .map_err(|e| e.to_string())?;
    assert!(
        alias_out.status.success(),
        "nnusctl sync --overview alias failed: {}",
        String::from_utf8_lossy(&alias_out.stderr)
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
