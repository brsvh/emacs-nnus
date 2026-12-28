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

//! CLI process tests for `nnusctl maildir export|import [--consume]`,
//! Maildir `nnusctl sync`, offline `show`/`index`/`search`, and
//! `config check` advisories.

use std::fs;
use std::process::Command;

use nnus_maildir::{
    MaildirFlags, MaildirSubdir, deliver_atomic, parse_filename,
};
use nnus_test_support::harness::{find_bin_or_err, secure_temp_dir};
use serde_json::Value;
use sha2::{Digest, Sha256};

fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().into()
}

#[test]
fn cli_maildir_sync_show_search_roundtrip_consume_and_warnings()
-> Result<(), String> {
    let ctl = find_bin_or_err("nnusctl")?;
    let dir = secure_temp_dir("ctl-maildir", "full")?;
    let md_root = dir.join("maildir");
    let inbox = md_root.join("INBOX");

    let raw_msg = concat!(
        "From: Carol <carol@example.org>\r\n",
        "Subject: Lossless Maildir Roundtrip\r\n",
        "Message-ID: <cli-md-rt@example.org>\r\n",
        "Date: Tue, 02 Jan 2026 09:00:00 +0000\r\n",
        "\r\n",
        "Payload with CliMaildirNeedle_777.\r\n"
    )
    .as_bytes();
    let expected_hash = sha256_bytes(raw_msg);

    let orig_fname = deliver_atomic(
        &inbox,
        MaildirSubdir::Cur,
        "1700000200.M1,U=42",
        &MaildirFlags {
            seen: true,
            flagged: true,
            replied: true,
            passed: true,
            ..MaildirFlags::default()
        },
        raw_msg,
    )
    .map_err(|e| e.to_string())?;

    let db = dir.join("meta.sqlite");
    let idx_dir = dir.join("index");
    let cfg = dir.join("config.toml");
    let cfg_text = format!(
        concat!(
            "[servers.local-mail]\n",
            "kind = \"maildir\"\n",
            "path = \"{}\"\n",
            "\n",
            "[servers.big-news]\n",
            "kind = \"nntp\"\n",
            "host = \"127.0.0.1\"\n",
            "port = 1119\n",
            "tls = \"none\"\n",
            "body_storage = \"maildir\"\n"
        ),
        md_root.display()
    );
    fs::write(&cfg, cfg_text).map_err(|e| e.to_string())?;

    // 1. config check warns on NNTP+maildir while exiting 0.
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
    let chk_j: Value = serde_json::from_slice(&chk.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(chk_j["ok"].as_bool(), Some(true));
    assert!(
        !chk_j["warnings"].as_array().is_none_or(Vec::is_empty),
        "expected NNTP+maildir warning: {chk_j}"
    );

    // 2. nnusctl sync discovers INBOX at level 3 and scans it.
    let syn = Command::new(&ctl)
        .args(["sync", "--server", "local-mail", "--config"])
        .arg(&cfg)
        .arg("--db")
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
    assert_eq!(syn_j["groups_scanned"].as_u64(), Some(1));
    assert_eq!(syn_j["added"].as_u64(), Some(1));

    // 3. Offline `nnusctl show --db` reads the Maildir article.
    let show = Command::new(&ctl)
        .args(["show", "1", "--raw", "--db"])
        .arg(&db)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        show.status.success(),
        "show failed: {}",
        String::from_utf8_lossy(&show.stderr)
    );
    assert_eq!(sha256_bytes(&show.stdout), expected_hash);

    // 4. Offline `index rebuild` + `search` finds Maildir body!
    let reb = Command::new(&ctl)
        .args(["index", "rebuild", "--db"])
        .arg(&db)
        .arg("--index-dir")
        .arg(&idx_dir)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        reb.status.success(),
        "index rebuild failed: {}",
        String::from_utf8_lossy(&reb.stderr)
    );
    let reb_j: Value = serde_json::from_slice(&reb.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(reb_j["bodies_indexed"].as_u64(), Some(1));

    let srch = Command::new(&ctl)
        .args(["search", "body:CliMaildirNeedle_777", "--db"])
        .arg(&db)
        .arg("--index-dir")
        .arg(&idx_dir)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        srch.status.success(),
        "search failed: {}",
        String::from_utf8_lossy(&srch.stderr)
    );
    let srch_j: Value = serde_json::from_slice(&srch.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(srch_j["total_matches"].as_u64(), Some(1));

    // 5. Non-destructive `maildir import` into local Persistent
    //    archive leaves source untouched!
    let db2 = dir.join("import.sqlite");
    let imp = Command::new(&ctl)
        .args(["maildir", "import", "--src"])
        .arg(&inbox)
        .args(["--group", "archive.2026", "--db"])
        .arg(&db2)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        imp.status.success(),
        "maildir import failed: {}",
        String::from_utf8_lossy(&imp.stderr)
    );
    let imp_j: Value = serde_json::from_slice(&imp.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(imp_j["imported"].as_u64(), Some(1));
    assert_eq!(imp_j["consumed_files"].as_u64(), Some(0));
    assert!(inbox.join("cur").join(&orig_fname).exists());

    // 6. `maildir export` roundtrips exact bytes and :2,FPRS flags!
    let exp_dir = dir.join("exported");
    let exp = Command::new(&ctl)
        .args([
            "maildir",
            "export",
            "--group",
            "archive.2026",
            "--dest",
        ])
        .arg(&exp_dir)
        .arg("--db")
        .arg(&db2)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        exp.status.success(),
        "maildir export failed: {}",
        String::from_utf8_lossy(&exp.stderr)
    );
    let exp_j: Value = serde_json::from_slice(&exp.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(exp_j["exported"].as_u64(), Some(1));

    let cur_entries: Vec<_> = fs::read_dir(exp_dir.join("cur"))
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    assert_eq!(cur_entries.len(), 1);
    let exp_name = cur_entries[0]
        .file_name()
        .to_str()
        .ok_or("non-utf8 export name")?
        .to_owned();
    let parsed =
        parse_filename(&exp_name).map_err(|e| e.to_string())?;
    assert_eq!(parsed.flags.canonical_string(), "FPRS");
    let exp_bytes =
        fs::read(cur_entries[0].path()).map_err(|e| e.to_string())?;
    assert_eq!(sha256_bytes(&exp_bytes), expected_hash);

    // 7. Explicit `--consume` unlinks source strictly after commit.
    let db3 = dir.join("consume.sqlite");
    let imp_c = Command::new(&ctl)
        .args(["maildir", "import", "--src"])
        .arg(&exp_dir)
        .args([
            "--group",
            "spool.in",
            "--pool",
            "cache",
            "--consume",
            "--db",
        ])
        .arg(&db3)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        imp_c.status.success(),
        "maildir import --consume failed: {}",
        String::from_utf8_lossy(&imp_c.stderr)
    );
    let imp_cj: Value = serde_json::from_slice(&imp_c.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(imp_cj["imported"].as_u64(), Some(1));
    assert_eq!(imp_cj["consumed_files"].as_u64(), Some(1));
    assert!(!cur_entries[0].path().exists());

    // 8. `db verify` confirms 25 STRICT tables & bit-exact marks.
    for target_db in [&db, &db2, &db3] {
        let ver = Command::new(&ctl)
            .args(["db", "verify", "--db"])
            .arg(target_db)
            .arg("--json")
            .output()
            .map_err(|e| e.to_string())?;
        assert!(ver.status.success());
        let vj: Value = serde_json::from_slice(&ver.stdout)
            .map_err(|e| e.to_string())?;
        assert_eq!(vj["ok"].as_bool(), Some(true));
        assert_eq!(vj["strict_tables"].as_u64(), Some(25));
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
