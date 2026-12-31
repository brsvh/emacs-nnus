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

//! End-to-end integration tests for Tantivy full-text search, saved
//! search groups, cross-group mark routing, body/header view limits,
//! and `nnusctl search` / `nnusctl index` against a live `nnusd`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use nnus_core::Aid;
use nnus_mime::classify_raw;
use nnus_pack::{PackWriter, Pool, RecordKind};
use nnus_store::{
    FetchedBodyUpdate, GroupKind, MarkOp, OverviewFields,
    OverviewRow, PackMetaUpdate, StoreReader, StoreWriter,
};
use nnus_test_support::harness::{
    RpcClient, TestDaemon, find_bin, secure_temp_dir,
};
use nnus_thread::import_and_stitch_overviews;
use serde_json::{Value, json};

fn temp_dir(label: &str) -> Result<PathBuf, String> {
    secure_temp_dir("search-it", label)
}

struct SeededCorpus {
    db: PathBuf,
    cfg: PathBuf,
    sid: i64,
    g1: i64,
    g2: i64,
    aid1: i64,
    aid3: i64,
}

fn seed_search_corpus(dir: &Path) -> Result<SeededCorpus, String> {
    let db = dir.join("meta.sqlite");
    let cfg = dir.join("config.toml");
    let cache = dir.join("cache");
    fs::create_dir_all(&cache).map_err(|e| e.to_string())?;
    fs::write(&cfg, "").map_err(|e| e.to_string())?;

    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let sid = writer
        .ensure_server("nntp", "lab-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let g1 = writer
        .ensure_group(sid, "comp.search.rust", 0)
        .map_err(|e| e.to_string())?;
    let g2 = writer
        .ensure_group(sid, "comp.search.cjk", 0)
        .map_err(|e| e.to_string())?;

    let rows: Vec<OverviewRow> = [
        OverviewRow::from_fields(OverviewFields {
            group_name: "comp.search.rust",
            num: 1,
            subject: "Patch json_parse_buffer optimization"
                .to_owned(),
            author: "Alice <alice@gnu.org>".to_owned(),
            date_raw: "Mon, 12 Jan 2026 10:00:00 +0000",
            mid_raw: "<s1@lab.org>",
            refs_raw: "",
            bytes: Some(420),
            lines: Some(14),
        }),
        OverviewRow::from_fields(OverviewFields {
            group_name: "comp.search.rust",
            num: 2,
            subject: "Re: Patch json_parse_buffer optimization"
                .to_owned(),
            author: "Bob <bob@gnu.org>".to_owned(),
            date_raw: "Mon, 12 Jan 2026 12:00:00 +0000",
            mid_raw: "<s2@lab.org>",
            refs_raw: "<s1@lab.org>",
            bytes: Some(250),
            lines: Some(8),
        }),
        OverviewRow::from_fields(OverviewFields {
            group_name: "comp.search.cjk",
            num: 1,
            subject: "中文全文搜索与主题归档".to_owned(),
            author: "Wei <wei@example.org>".to_owned(),
            date_raw: "Tue, 13 Jan 2026 09:00:00 +0000",
            mid_raw: "<s3@lab.org>",
            refs_raw: "",
            bytes: Some(260),
            lines: Some(7),
        }),
        // Crossposted article in g1 and g2.
        OverviewRow::from_fields(OverviewFields {
            group_name: "comp.search.rust",
            num: 3,
            subject: "Crosspost allocator RFC".to_owned(),
            author: "Carol <carol@example.org>".to_owned(),
            date_raw: "Wed, 14 Jan 2026 08:00:00 +0000",
            mid_raw: "<s4@lab.org>",
            refs_raw: "",
            bytes: Some(300),
            lines: Some(9),
        }),
        OverviewRow::from_fields(OverviewFields {
            group_name: "comp.search.cjk",
            num: 2,
            subject: "Crosspost allocator RFC".to_owned(),
            author: "Carol <carol@example.org>".to_owned(),
            date_raw: "Wed, 14 Jan 2026 08:00:00 +0000",
            mid_raw: "<s4@lab.org>",
            refs_raw: "",
            bytes: Some(300),
            lines: Some(9),
        }),
    ]
    .into_iter()
    .flatten()
    .collect();

    import_and_stitch_overviews(&writer, sid, rows)
        .map_err(|e| e.to_string())?;

    let aid1 = reader
        .lookup_by_mid("<s1@lab.org>")
        .map_err(|e| e.to_string())?
        .map_or(0, |m| m.aid);
    let aid2 = reader
        .lookup_by_mid("<s2@lab.org>")
        .map_err(|e| e.to_string())?
        .map_or(0, |m| m.aid);
    let aid3 = reader
        .lookup_by_mid("<s3@lab.org>")
        .map_err(|e| e.to_string())?
        .map_or(0, |m| m.aid);
    assert!(aid1 > 0 && aid2 > 0 && aid3 > 0);

    // Store raw body only for aid1 (so aid2/aid3/aid4 remain
    // header-only tier=0, exercising `/ b` partial/unindexed!).
    let raw_body = concat!(
        "From: Alice <alice@gnu.org>\r\n",
        "To: Maintainers <maint@gnu.org>\r\n",
        "Subject: Patch json_parse_buffer optimization\r\n",
        "Message-ID: <s1@lab.org>\r\n",
        "\r\n",
        "> quoted_secret_word should be stripped\r\n",
        "\r\n",
        "We replaced slow_scan with engine::fast_decoder:\r\n",
        "diff --git a/src/dec.rs b/src/dec.rs\r\n",
        "--- a/src/dec.rs\r\n",
        "+++ b/src/dec.rs\r\n",
        "@@ -1,2 +1,2 @@\r\n",
        "-slow_scan();\r\n",
        "+engine::fast_decoder();\r\n"
    );
    writer
        .ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
        .map_err(|e| e.to_string())?;
    let pack_id =
        writer.allocate_next_pack_id().map_err(|e| e.to_string())?;
    let pack_path = cache.join("c1.nnpk");
    let mut pw =
        PackWriter::create(&pack_path, Pool::Cache, pack_id, None)
            .map_err(|e| e.to_string())?;
    let rec = pw
        .append(
            Aid::new(aid1),
            RecordKind::ArticleRaw,
            raw_body.as_bytes(),
        )
        .map_err(|e| e.to_string())?;
    pw.sync().map_err(|e| e.to_string())?;
    let mc = classify_raw(raw_body.as_bytes());
    let pack_meta = PackMetaUpdate {
        pack_id,
        pool: 1,
        generation: 1,
        path: pack_path.to_string_lossy().into_owned(),
        dict_id: 0,
        level: 3,
        state: 0,
        frames: 1,
        bytes: i64::try_from(pw.current_offset()).unwrap_or(0),
        live_frames: 1,
        live_bytes: i64::from(rec.comp_len),
        sealed: None,
    };
    writer
        .record_fetched_bodies(
            vec![FetchedBodyUpdate {
                aid: Aid::new(aid1),
                loc: rec.loc,
                body_h: [7u8; 16],
                bytes: i64::try_from(raw_body.len()).unwrap_or(0),
                mime_class: Some(i64::from(mc.bits())),
                extra: Some(
                    r#"{"to":"Maintainers <maint@gnu.org>"}"#
                        .to_owned(),
                ),
            }],
            Some(pack_meta),
        )
        .map_err(|e| e.to_string())?;

    // Tick aid2 in g1 so `is:ticked` has a clear target.
    writer
        .apply_marks(g1, vec![2], MarkOp::Tick)
        .map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    Ok(SeededCorpus {
        db,
        cfg,
        sid: sid.get(),
        g1: g1.get(),
        g2: g2.get(),
        aid1,
        aid3,
    })
}

#[test]
fn search_query_save_restart_marks_warp_limits_and_cli()
-> Result<(), String> {
    let dir = temp_dir("e2e")?;
    let SeededCorpus {
        db,
        cfg,
        sid,
        g1,
        g2,
        aid1,
        aid3,
    } = seed_search_corpus(&dir)?;
    let sock = dir.join("nnusd.sock");
    let daemon =
        TestDaemon::start(&dir, &db, Some(&cfg), &sock, false)?;
    let mut cli =
        RpcClient::connect(&sock, "search-it", "search-sess-1")?;

    // 1. Ephemeral search query (`G G`) with code ident + has:patch.
    let q1 = cli.call(
        "search.query",
        json!({
            "q": "ident:engine::fast_decoder has:patch",
            "scope": "all"
        }),
    )?;
    let view1 = q1["view"].as_u64().unwrap_or(0);
    assert!(view1 > 0);
    assert_eq!(q1["total"].as_u64(), Some(1));
    assert_eq!(q1["ephemeral"].as_bool(), Some(true));
    assert_eq!(q1["partial"].as_bool(), Some(true));
    assert_eq!(q1["unindexed"].as_u64(), Some(3));

    // `view.window` on a search view includes `origins` for `A W`!
    let w1 = cli.call(
        "view.window",
        json!({ "view": view1, "snap": 1, "at": "first" }),
    )?;
    let origins = w1["origins"]
        .as_array()
        .ok_or_else(|| "missing origins on search view".to_owned())?;
    assert_eq!(origins.len(), 1);
    assert_eq!(origins[0][0].as_i64(), Some(g1));
    assert_eq!(origins[0][1].as_str(), Some("comp.search.rust"));
    assert_eq!(origins[0][2].as_u64(), Some(1));

    // Selecting article in search view marks it read in origin group!
    let got = cli.call(
        "article.get",
        json!({ "article_id": aid1, "view": view1, "select": true }),
    )?;
    assert_eq!(got["article_id"].as_i64(), Some(aid1));
    let _ = cli.call("view.close", json!({ "view": view1 }))?;

    // Verify origin group unread dropped from 3 -> 2!
    let gl = cli.call("group.list", json!({ "max_level": 5 }))?;
    let g1_unread = gl["rows"]
        .as_array()
        .and_then(|rows| {
            rows.iter()
                .find(|r| r[0].as_i64() == Some(g1))
                .and_then(|r| r[2].as_i64())
        })
        .unwrap_or(-1);
    assert_eq!(g1_unread, 2);

    // 2. CJK bigram search + server-scoped search (`Server G`).
    let q_cjk = cli.call(
        "search.query",
        json!({
            "q": "全文搜索",
            "scope": { "server": sid }
        }),
    )?;
    assert_eq!(q_cjk["total"].as_u64(), Some(1));
    let v_cjk = q_cjk["view"].as_u64().unwrap_or(0);
    let w_cjk = cli.call(
        "view.window",
        json!({ "view": v_cjk, "snap": 1, "at": "first" }),
    )?;
    assert_eq!(w_cjk["rows"][0][0].as_i64(), Some(aid3));
    assert_eq!(w_cjk["origins"][0][0].as_i64(), Some(g2));

    // Marking read in search view propagates to g2!
    let mk = cli.call(
        "marks.apply",
        json!({
            "view": v_cjk,
            "targets": { "current": aid3 },
            "op": "read"
        }),
    )?;
    assert_eq!(mk["resolved"].as_array().map(Vec::len), Some(1));
    let _ = cli.call("view.close", json!({ "view": v_cjk }))?;

    // 3. `search.save` (`G g` / `C-c C-p`) persists `kind = 3` under
    //    `local`, survives daemon restart, and opens via `view.open`.
    let saved = cli.call(
        "search.save",
        json!({
            "name": "nnsearch:rust-unread",
            "q": "is:unread",
            "scope": { "groups": [g1] }
        }),
    )?;
    let saved_gid = saved["group_id"].as_i64().unwrap_or(0);
    assert!(saved_gid > 0);
    assert_eq!(saved["server"].as_str(), Some("local"));

    // Saved search group appears in `group.list` unread-only mode.
    let gl_u = cli.call(
        "group.list",
        json!({ "max_level": 5, "unread_only": true }),
    )?;
    let saved_row = gl_u["rows"].as_array().and_then(|rows| {
        rows.iter().find(|r| r[0].as_i64() == Some(saved_gid))
    });
    assert!(saved_row.is_some());
    assert_eq!(
        saved_row.and_then(|r| r[7].as_i64()),
        Some(GroupKind::Search.as_i64())
    );

    // Restart daemon to prove persistence + crash-safe index reopen!
    drop(cli);
    daemon.stop();
    let daemon2 =
        TestDaemon::start(&dir, &db, Some(&cfg), &sock, false)?;
    let mut cli2 =
        RpcClient::connect(&sock, "search-it", "search-sess-2")?;

    let opened_saved = cli2.call(
        "view.open",
        json!({ "group_id": saved_gid, "all": true }),
    )?;
    let sv_id = opened_saved["view"].as_u64().unwrap_or(0);
    assert!(sv_id > 0);
    assert_eq!(
        opened_saved["search_query"].as_str(),
        Some("is:unread")
    );
    // In g1: aid1 was marked read above; aid2 (ticked, unread) and
    // aid4 (crosspost, unread) remain unread -> 2 rows!
    assert_eq!(opened_saved["total"].as_u64(), Some(2));
    let _ = cli2.call("view.close", json!({ "view": sv_id }))?;

    // 4. Ordinary group view `/ b` and `/ h` limits + `C-u` exclude
    //    + `partial`/`unindexed` + `/ w` pop!
    let gv = cli2
        .call("view.open", json!({ "group_id": g1, "all": true }))?;
    let gvid = gv["view"].as_u64().unwrap_or(0);
    assert_eq!(gv["total"].as_u64(), Some(3));
    // Ordinary group view omits `origins`.
    let gw = cli2.call(
        "view.window",
        json!({ "view": gvid, "snap": 1, "at": "first" }),
    )?;
    assert!(gw.get("origins").is_none());

    // `/ b` finds aid1 (body indexed) and reports 2 unindexed!
    let blim = cli2.call(
        "view.limit.push",
        json!({
            "view": gvid,
            "op": "body",
            "pattern": "fast_decoder"
        }),
    )?;
    assert_eq!(blim["total"].as_u64(), Some(1));
    assert_eq!(blim["partial"].as_bool(), Some(true));
    assert_eq!(blim["unindexed"].as_u64(), Some(2));

    // Pop `/ w` restores all 3 rows!
    let popped = cli2.call(
        "view.limit.pop",
        json!({ "view": gvid, "all": false }),
    )?;
    assert_eq!(popped["total"].as_u64(), Some(3));

    // `C-u / b` exclude keeps the 2 non-matching articles!
    let blim_exc = cli2.call(
        "view.limit.push",
        json!({
            "view": gvid,
            "op": "body",
            "pattern": "fast_decoder",
            "exclude": true
        }),
    )?;
    assert_eq!(blim_exc["total"].as_u64(), Some(2));
    assert_eq!(blim_exc["partial"].as_bool(), Some(true));
    assert_eq!(blim_exc["unindexed"].as_u64(), Some(2));
    let _ = cli2.call(
        "view.limit.pop",
        json!({ "view": gvid, "all": true }),
    )?;

    // `/ h` matches header subject with 0 unindexed!
    let hlim = cli2.call(
        "view.limit.push",
        json!({
            "view": gvid,
            "op": "headers",
            "pattern": "allocator"
        }),
    )?;
    assert_eq!(hlim["total"].as_u64(), Some(1));
    assert_eq!(hlim["partial"].as_bool(), Some(false));
    assert_eq!(hlim["unindexed"].as_u64(), Some(0));

    // `search.query { within_view }` also returns matched aids +
    // partial/unindexed cleanly!
    let _ = cli2.call(
        "view.limit.pop",
        json!({ "view": gvid, "all": true }),
    )?;
    let wv = cli2.call(
        "search.query",
        json!({
            "q": "fast_decoder",
            "within_view": gvid,
            "field_mode": "body"
        }),
    )?;
    assert_eq!(wv["article_ids"], json!([aid1]));
    assert_eq!(wv["partial"].as_bool(), Some(true));
    assert_eq!(wv["unindexed"].as_u64(), Some(2));
    let _ = cli2.call("view.close", json!({ "view": gvid }))?;

    drop(cli2);
    daemon2.stop();

    // 5. Store integrity check (`db verify`) passes 100%!
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let vrep = reader.verify().map_err(|e| e.to_string())?;
    assert!(vrep.ok, "verify failed: {:?}", vrep.errors);
    drop(reader);

    // 6. `nnusctl index status|sync|rebuild` and `nnusctl search`!
    let nnusctl = find_bin("NNUSCTL", "nnusctl")
        .ok_or_else(|| "missing nnusctl binary".to_owned())?;
    let st_out = Command::new(&nnusctl)
        .args(["index", "status", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(st_out.status.success());
    let st_json: Value = serde_json::from_slice(&st_out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(st_json["docs"].as_u64(), Some(4));
    assert_eq!(st_json["body_docs"].as_u64(), Some(1));

    let s_out = Command::new(&nnusctl)
        .args(["search", "全文搜索", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(s_out.status.success());
    let s_json: Value = serde_json::from_slice(&s_out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(s_json["total_matches"].as_u64(), Some(1));
    assert_eq!(s_json["hits"][0]["aid"].as_i64(), Some(aid3));

    let rb_out = Command::new(&nnusctl)
        .args(["index", "rebuild", "--db"])
        .arg(&db)
        .args(["--force-merge", "--json"])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(rb_out.status.success());
    let rb_json: Value = serde_json::from_slice(&rb_out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(rb_json["docs_indexed"].as_u64(), Some(4));
    assert_eq!(rb_json["bodies_indexed"].as_u64(), Some(1));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
