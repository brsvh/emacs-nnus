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

//! CLI process tests for `nnusctl feed add|list|opml-import|
//! opml-export` and `nnusctl sync --server feeds`.

use std::fs;
use std::process::Command;

use nnus_test_support::harness::{
    TestDaemon, find_bin_or_err, secure_temp_dir,
};
use serde_json::Value;

#[test]
fn cli_feed_add_list_sync_opml_roundtrip_and_socket_mode()
-> Result<(), String> {
    let ctl = find_bin_or_err("nnusctl")?;
    let dir = secure_temp_dir("ctl-feed", "full")?;
    let db = dir.join("meta.sqlite");
    let cache_dir = dir.join("cache");
    let atom_file = dir.join("blog.atom");
    let opml_in = dir.join("subs.opml");
    let opml_out = dir.join("exported.opml");

    let atom_v1 = concat!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
        "<feed xmlns=\"http://www.w3.org/2005/Atom\">\n",
        "  <title>CLI Atom Blog</title>\n",
        "  <id>urn:uuid:cli-atom</id>\n",
        "  <updated>2026-01-01T00:00:00Z</updated>\n",
        "  <entry>\n",
        "    <title>CLI Entry 1</title>\n",
        "    <id>cli-guid-1</id>\n",
        "    <updated>2026-01-01T01:00:00Z</updated>\n",
        "    <content type=\"html\">",
        "&lt;p&gt;Body 1&lt;/p&gt;</content>\n",
        "  </entry>\n",
        "</feed>\n"
    );
    fs::write(&atom_file, atom_v1).map_err(|e| e.to_string())?;

    // 1. Offline `nnusctl feed add` against local file:// Atom feed.
    let add = Command::new(&ctl)
        .args(["feed", "add"])
        .arg(format!("file://{}", atom_file.display()))
        .args(["--topic", "Tech/Emacs", "--db"])
        .arg(&db)
        .arg("--cache-dir")
        .arg(&cache_dir)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        add.status.success(),
        "feed add failed: {}",
        String::from_utf8_lossy(&add.stderr)
    );
    let add_j: Value = serde_json::from_slice(&add.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(add_j["name"].as_str(), Some("CLI Atom Blog"));
    assert_eq!(add_j["added"].as_u64(), Some(1));
    assert_eq!(add_j["unread"].as_i64(), Some(1));

    // 2. `nnusctl feed list --json` reports URL, topic path, unread.
    let lst = Command::new(&ctl)
        .args(["feed", "list", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(lst.status.success());
    let lst_j: Value = serde_json::from_slice(&lst.stdout)
        .map_err(|e| e.to_string())?;
    let arr = lst_j.as_array().ok_or("feed list not array")?;
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["topic_path"][0].as_str(), Some("Tech"));
    assert_eq!(arr[0]["topic_path"][1].as_str(), Some("Emacs"));

    // 3. Edit local file and run `nnusctl sync --server feeds`.
    let atom_v2 = concat!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
        "<feed xmlns=\"http://www.w3.org/2005/Atom\">\n",
        "  <title>CLI Atom Blog</title>\n",
        "  <id>urn:uuid:cli-atom</id>\n",
        "  <updated>2026-01-02T00:00:00Z</updated>\n",
        "  <entry>\n",
        "    <title>CLI Entry 1</title>\n",
        "    <id>cli-guid-1</id>\n",
        "    <updated>2026-01-01T01:00:00Z</updated>\n",
        "    <content type=\"html\">",
        "&lt;p&gt;Body 1&lt;/p&gt;</content>\n",
        "  </entry>\n",
        "  <entry>\n",
        "    <title>CLI Entry 2</title>\n",
        "    <id>cli-guid-2</id>\n",
        "    <updated>2026-01-02T01:00:00Z</updated>\n",
        "    <content type=\"html\">",
        "&lt;p&gt;Body 2&lt;/p&gt;</content>\n",
        "  </entry>\n",
        "</feed>\n"
    );
    fs::write(&atom_file, atom_v2).map_err(|e| e.to_string())?;

    let syn = Command::new(&ctl)
        .args(["sync", "--server", "feeds", "--db"])
        .arg(&db)
        .arg("--cache-dir")
        .arg(&cache_dir)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        syn.status.success(),
        "sync feeds failed: {}",
        String::from_utf8_lossy(&syn.stderr)
    );
    let syn_j: Value = serde_json::from_slice(&syn.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(syn_j["added"].as_u64(), Some(1));

    // 4. OPML import with nested folder -> Topic + export roundtrip.
    let opml_doc = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<opml version=\"2.0\">\n",
        "  <head><title>Imported</title></head>\n",
        "  <body>\n",
        "    <outline text=\"Science\">\n",
        "      <outline text=\"Planet\" title=\"Science Daily\" ",
        "xmlUrl=\"https://science.example.org/atom.xml\"/>\n",
        "    </outline>\n",
        "  </body>\n",
        "</opml>\n"
    );
    fs::write(&opml_in, opml_doc).map_err(|e| e.to_string())?;

    let imp = Command::new(&ctl)
        .args(["feed", "opml-import"])
        .arg(&opml_in)
        .args(["--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        imp.status.success(),
        "opml-import failed: {}",
        String::from_utf8_lossy(&imp.stderr)
    );
    let imp_j: Value = serde_json::from_slice(&imp.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(imp_j["added"].as_u64(), Some(1));

    let exp = Command::new(&ctl)
        .args(["feed", "opml-export", "--out"])
        .arg(&opml_out)
        .args(["--title", "Exported Feeds", "--db"])
        .arg(&db)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(exp.status.success());
    let exported =
        fs::read_to_string(&opml_out).map_err(|e| e.to_string())?;
    assert!(exported.contains("Exported Feeds"));
    assert!(exported.contains("Science"));
    assert!(
        exported.contains("https://science.example.org/atom.xml")
    );
    assert!(exported.contains("Tech"));
    assert!(exported.contains("Emacs"));

    // 5. `--no-topics` flag skips creating topics for new OPML feeds.
    let opml_nt = dir.join("notopics.opml");
    let opml_nt_doc = concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<opml version=\"2.0\"><body>\n",
        "  <outline text=\"IgnoredFolder\">\n",
        "    <outline text=\"Flat\" ",
        "xmlUrl=\"https://flat.example.org/rss.xml\"/>\n",
        "  </outline>\n",
        "</body></opml>\n"
    );
    fs::write(&opml_nt, opml_nt_doc).map_err(|e| e.to_string())?;
    let imp2 = Command::new(&ctl)
        .args(["feed", "opml-import"])
        .arg(&opml_nt)
        .args(["--no-topics", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(imp2.status.success());
    let lst2 = Command::new(&ctl)
        .args(["feed", "list", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    let lst2_j: Value = serde_json::from_slice(&lst2.stdout)
        .map_err(|e| e.to_string())?;
    let flat = lst2_j
        .as_array()
        .and_then(|a| {
            a.iter().find(|it| {
                it["url"].as_str()
                    == Some("https://flat.example.org/rss.xml")
            })
        })
        .ok_or("missing flat feed")?;
    assert!(
        flat["topic_path"].as_array().is_some_and(Vec::is_empty),
        "expected empty topic_path under --no-topics: {flat}"
    );

    // 6. Live daemon `--socket` mode invokes `feed.add`
    //    synchronously.
    let sock = dir.join("nnusd.sock");
    let daemon = TestDaemon::start(&dir, &db, None, &sock, false)?;
    let add_live = Command::new(&ctl)
        .args(["feed", "add"])
        .arg(format!("file://{}", atom_file.display()))
        .args(["--socket"])
        .arg(&sock)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        add_live.status.success(),
        "feed add --socket failed: {}",
        String::from_utf8_lossy(&add_live.stderr)
    );
    let live_j: Value = serde_json::from_slice(&add_live.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(live_j["name"].as_str(), Some("CLI Atom Blog"));
    drop(daemon);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
