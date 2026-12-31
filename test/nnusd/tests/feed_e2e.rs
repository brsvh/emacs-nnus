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

//! End-to-end `nnusd` IPC tests for RSS / Atom / JSON Feed groups:
//! strict SSRF loopback block, declarative `[[feeds]]` startup sync,
//! non-blocking `feed.add` `{job}`, `sync.now` incremental poll and
//! `article_rev` revisions, sanitized HTML rendering, Tantivy body
//! search, and offline `unplugged` local `file://` feed support.

use std::fs;
use std::time::{Duration, Instant};

use nnus_store::{StoreReader, XFLAG_HAS_REVISIONS};
use nnus_test_support::harness::{
    RpcClient, TestDaemon, secure_temp_dir,
};
use serde_json::{Value, json};

#[test]
fn daemon_feed_add_poll_revisions_ssrf_sanitize_and_search()
-> Result<(), String> {
    let dir = secure_temp_dir("feed-e2e", "daemon")?;
    let atom_file = dir.join("sample.atom");
    let json_file = dir.join("sample.json");

    let atom_v1 = concat!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
        "<feed xmlns=\"http://www.w3.org/2005/Atom\">\n",
        "  <title>Local Atom Feed</title>\n",
        "  <subtitle>Sanitized feed fixture</subtitle>\n",
        "  <id>urn:uuid:local-atom</id>\n",
        "  <updated>2026-01-01T00:00:00Z</updated>\n",
        "  <entry>\n",
        "    <title>First Feed Post</title>\n",
        "    <id>atom-item-1</id>\n",
        "    <author><name>Alice</name></author>\n",
        "    <link href=\"https://example.org/posts/1\"/>\n",
        "    <updated>2026-01-01T01:00:00Z</updated>\n",
        "    <content type=\"html\">",
        "&lt;script&gt;alert(1)&lt;/script&gt;",
        "&lt;img src=\"https://track.example/p.gif\"/&gt;",
        "&lt;p&gt;Body with FeedNeedleAlpha_771.&lt;/p&gt;",
        "</content>\n",
        "  </entry>\n",
        "  <entry>\n",
        "    <title>Second Feed Post</title>\n",
        "    <id>atom-item-2</id>\n",
        "    <updated>2026-01-01T02:00:00Z</updated>\n",
        "    <content type=\"html\">",
        "&lt;p&gt;Retained locally.&lt;/p&gt;</content>\n",
        "  </entry>\n",
        "</feed>\n"
    );
    fs::write(&atom_file, atom_v1).map_err(|e| e.to_string())?;

    let json_doc = concat!(
        "{\n",
        "  \"version\": \"https://jsonfeed.org/version/1.1\",\n",
        "  \"title\": \"Declarative JSON Feed\",\n",
        "  \"items\": [{\n",
        "    \"id\": \"jf-1\",\n",
        "    \"title\": \"JSON Entry\",\n",
        "    \"content_html\": \"<p>DeclarativeNeedle_552</p>\"\n",
        "  }]\n",
        "}\n"
    );
    fs::write(&json_file, json_doc).map_err(|e| e.to_string())?;

    let db = dir.join("meta.sqlite");
    let cfg = dir.join("config.toml");
    let cfg_text = format!(
        concat!(
            "[[feeds]]\n",
            "url = \"file://{}\"\n",
            "name = \"decl.json\"\n",
            "topic = \"News\"\n",
            "interval_secs = 60\n"
        ),
        json_file.display()
    );
    fs::write(&cfg, cfg_text).map_err(|e| e.to_string())?;

    let sock = dir.join("nnusd.sock");
    let daemon =
        TestDaemon::start(&dir, &db, Some(&cfg), &sock, false)?;
    let mut cli =
        RpcClient::connect(&sock, "feed-e2e", "feed-e2e-sess")?;

    // 1. Declarative [[feeds]] entry is synced at startup.
    let glist: Value = cli
        .call("group.list", json!({"max_level": 5, "kinds": [2]}))?;
    let rows =
        glist["rows"].as_array().ok_or("group.list missing rows")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][5].as_str(), Some("decl.json"));

    // 2. Production nnusd strictly blocks loopback http://127.0.0.1
    //    under SSRF policy.
    let ssrf_res = cli.call(
        "feed.add",
        json!({
            "url": "http://127.0.0.1:9/rss.xml",
            "sync": true
        }),
    );
    let err_msg = match ssrf_res {
        Ok(v) => return Err(format!("expected SSRF block, got {v}")),
        Err(msg) => msg,
    };
    assert!(
        err_msg.contains("SSRF")
            || err_msg.contains("not publicly routable"),
        "unexpected SSRF error: {err_msg}"
    );

    // 3. Non-blocking feed.add (sync: false) for file:// Atom feed
    //    must return quickly with a background job handle.
    let t0 = Instant::now();
    let add_res: Value = cli.call(
        "feed.add",
        json!({
            "url": format!("file://{}", atom_file.display()),
            "topic": "News/Atom"
        }),
    )?;
    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "feed.add took {:?}",
        t0.elapsed()
    );
    let atom_gid = add_res["group_id"]
        .as_i64()
        .ok_or("feed.add missing group_id")?;
    let job = add_res["job"]
        .as_u64()
        .ok_or("feed.add missing async job")?;
    cli.wait_job_done(job, Duration::from_secs(10))?;

    // 4. Open view and fetch article 1: verify HTML sanitization
    //    stripped <script> and tracking <img>.
    let view: Value = cli.call(
        "view.open",
        json!({"group_id": atom_gid, "all": true}),
    )?;
    let vid =
        view["view"].as_u64().ok_or("view.open missing view")?;
    assert_eq!(view["total"].as_u64(), Some(2));
    assert_eq!(view["group"].as_str(), Some("Local Atom Feed"));
    assert_eq!(view["server_kind"].as_str(), Some("feed"));
    assert_eq!(view["group_kind"].as_i64(), Some(2));
    assert_eq!(view["read_only"].as_bool(), Some(true));
    assert!(view["last_sync"].as_i64().unwrap_or(0) > 0);

    let win: Value = cli.call(
        "view.window",
        json!({
            "view": vid,
            "snap": view["snap"],
            "after": 10
        }),
    )?;
    assert_eq!(
        win["recipients"][0]["url"].as_str(),
        Some("https://example.org/posts/1")
    );
    assert!(win["updated"][0].as_i64().unwrap_or(0) > 0);
    let aid1 =
        win["rows"][0][0].as_i64().ok_or("window missing aid1")?;
    let (art, blob) = cli
        .call_with_blob("article.get", json!({"article_id": aid1}))?;
    assert_eq!(art["parts"][0]["kind"].as_str(), Some("html-text"));
    assert!(art["revisions"].is_null());
    assert!(
        art["headers"].as_array().is_some_and(|hdrs| hdrs
            .iter()
            .any(|h| {
                h[0].as_str() == Some("X-Nnus-Feed-Link")
                    && h[1].as_str()
                        == Some("https://example.org/posts/1")
            })),
        "missing X-Nnus-Feed-Link in standard headers: {}",
        art["headers"]
    );
    let rendered = String::from_utf8_lossy(&blob);
    assert!(
        rendered.contains("FeedNeedleAlpha_771"),
        "missing body text: {rendered}"
    );
    assert!(!rendered.contains("alert(1)"));
    assert!(!rendered.contains("track.example"));

    // Mark aid1 as read.
    let _ = cli.call(
        "marks.apply",
        json!({
            "view": vid,
            "targets": { "article_ids": [aid1] },
            "op": "read"
        }),
    )?;

    // 5. Update local Atom file: edit atom-item-1, remove item-2,
    //    add item-3; trigger sync.now and verify revisions + read
    //    mark preservation + vanished item retention.
    let atom_v2 = concat!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n",
        "<feed xmlns=\"http://www.w3.org/2005/Atom\">\n",
        "  <title>Local Atom Feed</title>\n",
        "  <id>urn:uuid:local-atom</id>\n",
        "  <updated>2026-01-02T00:00:00Z</updated>\n",
        "  <entry>\n",
        "    <title>First Feed Post Edited</title>\n",
        "    <id>atom-item-1</id>\n",
        "    <author><name>Alice</name></author>\n",
        "    <updated>2026-01-02T01:00:00Z</updated>\n",
        "    <content type=\"html\">",
        "&lt;p&gt;Updated FeedNeedleBeta_882.&lt;/p&gt;",
        "</content>\n",
        "  </entry>\n",
        "  <entry>\n",
        "    <title>Third Feed Post</title>\n",
        "    <id>atom-item-3</id>\n",
        "    <updated>2026-01-02T02:00:00Z</updated>\n",
        "    <content type=\"html\">",
        "&lt;p&gt;Third body.&lt;/p&gt;</content>\n",
        "  </entry>\n",
        "</feed>\n"
    );
    fs::write(&atom_file, atom_v2).map_err(|e| e.to_string())?;

    // Test unplugged mode: file:// feed MUST remain pollable!
    let _ = cli.call(
        "agent.policy",
        json!({"op": "set-plugged", "plugged": false}),
    )?;
    let sync_res: Value =
        cli.call("sync.now", json!({"groups": [atom_gid]}))?;
    let sjob =
        sync_res["job"].as_u64().ok_or("sync.now missing job")?;
    cli.wait_job_done(sjob, Duration::from_secs(10))?;

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let revs = reader
        .article_revisions(nnus_core::Aid::new(aid1))
        .map_err(|e| e.to_string())?;
    assert_eq!(revs.len(), 2);
    let locs = reader
        .article_locs(&[nnus_core::Aid::new(aid1)])
        .map_err(|e| e.to_string())?;
    assert_ne!(locs[0].xflags & XFLAG_HAS_REVISIONS, 0);
    let feeds =
        reader.list_feed_groups().map_err(|e| e.to_string())?;
    let atom_row = feeds
        .iter()
        .find(|f| f.group_id.get() == atom_gid)
        .ok_or("missing atom feed group")?;
    // item-1 stayed Read, item-2 retained unread, item-3 new unread
    assert_eq!(atom_row.unread, 2);

    // article.get on revised aid1 projects `revisions: 2`.
    let (art_rev, _) = cli
        .call_with_blob("article.get", json!({"article_id": aid1}))?;
    assert_eq!(art_rev["revisions"].as_u64(), Some(2));

    // Reopen feed view to verify revisions `[count, unseen]` and
    // updated timestamp projection on edited item-1.
    let view2: Value = cli.call(
        "view.open",
        json!({"group_id": atom_gid, "all": true}),
    )?;
    let win2: Value = cli.call(
        "view.window",
        json!({
            "view": view2["view"],
            "snap": view2["snap"],
            "after": 10
        }),
    )?;
    let rev_row = win2["rows"]
        .as_array()
        .and_then(|rows| {
            rows.iter().position(|r| r[0].as_i64() == Some(aid1))
        })
        .ok_or("aid1 missing in reopened feed window")?;
    assert_ne!(
        win2["rows"][rev_row][11].as_u64().unwrap_or(0)
            & (XFLAG_HAS_REVISIONS as u64),
        0
    );
    assert_eq!(win2["revisions"][rev_row], json!([2, 0]));
    assert!(win2["updated"][rev_row].as_i64().unwrap_or(0) > 0);

    // 6. Tantivy body search indexes synthesized feed HTML and
    //    projects normalized BM25 `rsv` + search view metadata.
    let mut found_body = false;
    for _ in 0..30 {
        let sres: Value = cli.call(
            "search.query",
            json!({"q": "body:FeedNeedleBeta_882", "limit": 10}),
        )?;
        if sres["total"].as_u64().unwrap_or(0) >= 1 {
            assert_eq!(sres["server_kind"].as_str(), Some("search"));
            assert_eq!(sres["group_kind"].as_i64(), Some(3));
            assert_eq!(sres["read_only"].as_bool(), Some(false));
            let swin: Value = cli.call(
                "view.window",
                json!({
                    "view": sres["view"],
                    "snap": sres["snap"],
                    "after": 10
                }),
            )?;
            assert_eq!(swin["rsv"][0].as_u64(), Some(100));
            assert!(swin["origins"][0].is_array());
            found_body = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        found_body,
        "Tantivy did not index updated feed body text"
    );

    let verify = reader.verify().map_err(|e| e.to_string())?;
    assert!(verify.ok, "verify errors: {:?}", verify.errors);
    drop(reader);
    drop(cli);
    drop(daemon);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
