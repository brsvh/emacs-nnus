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
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nnus_core::Aid;
use nnus_mime::classify_raw;
use nnus_pack::{PackWriter, Pool, RecordKind};
use nnus_proto::{
    FrameHeader, FrameKind, HEADER_LEN, PROTOCOL_VERSION, RawFrame,
};
use nnus_store::{
    FetchedBodyUpdate, GroupKind, MarkOp, OverviewRow,
    PackMetaUpdate, StoreReader, StoreWriter,
};
use nnus_testkit::harness::find_bin;
use nnus_thread::import_and_stitch_overviews;
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> Result<PathBuf, String> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "nnus-search-it-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| e.to_string())?;
    Ok(dir)
}

struct DaemonProc {
    child: Child,
}

impl DaemonProc {
    fn start(
        dir: &Path,
        db: &Path,
        cfg: &Path,
        sock: &Path,
    ) -> Result<Self, String> {
        let nnusd = find_bin("NNUSD", "nnusd")
            .ok_or_else(|| "missing nnusd binary".to_owned())?;
        let state_dir = dir.join("state");
        fs::create_dir_all(&state_dir).map_err(|e| e.to_string())?;
        let _ = fs::remove_file(sock);
        let mut child = Command::new(nnusd)
            .arg("--foreground")
            .arg("--socket")
            .arg(sock)
            .arg("--db")
            .arg(db)
            .arg("--config")
            .arg(cfg)
            .env("XDG_STATE_HOME", &state_dir)
            .env("XDG_CONFIG_HOME", &state_dir)
            .env("XDG_CACHE_HOME", dir.join("cache-home"))
            .env("XDG_DATA_HOME", dir.join("data-home"))
            .env_remove("XDG_RUNTIME_DIR")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn nnusd failed: {e}"))?;

        let deadline = Instant::now() + Duration::from_secs(5);
        while !sock.exists() {
            if let Some(st) =
                child.try_wait().map_err(|e| e.to_string())?
            {
                return Err(format!("nnusd exited early: {st}"));
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                return Err(
                    "timed out waiting for nnusd sock".to_owned()
                );
            }
            thread::sleep(Duration::from_millis(20));
        }

        Ok(Self { child })
    }

    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for DaemonProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct RpcClient {
    stream: UnixStream,
    next_id: u64,
}

impl RpcClient {
    fn connect(sock: &Path, session: &str) -> Result<Self, String> {
        let stream = UnixStream::connect(sock)
            .map_err(|e| format!("connect {sock:?}: {e}"))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .map_err(|e| e.to_string())?;
        let mut cli = Self { stream, next_id: 1 };
        let _ = cli.call(
            "hello",
            json!({
                "proto": PROTOCOL_VERSION,
                "client": "search-it",
                "session": session,
            }),
        )?;
        Ok(cli)
    }

    fn call(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let (kind, val) = self.call_raw(method, params)?;
        if kind != FrameKind::Response {
            return Err(format!(
                "RPC {method} returned {kind:?}: {val}"
            ));
        }
        Ok(val.get("r").cloned().unwrap_or(Value::Null))
    }

    fn call_raw(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<(FrameKind, Value), String> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({ "i": id, "m": method, "p": params });
        let frame = RawFrame::from_json(
            FrameKind::Request,
            &payload,
            Vec::new(),
        )
        .map_err(|e| e.to_string())?;
        let mut wire = Vec::new();
        frame.encode_into(&mut wire).map_err(|e| e.to_string())?;
        self.stream.write_all(&wire).map_err(|e| e.to_string())?;
        self.stream.flush().map_err(|e| e.to_string())?;

        loop {
            let mut hdr_buf = [0u8; HEADER_LEN];
            self.stream
                .read_exact(&mut hdr_buf)
                .map_err(|e| e.to_string())?;
            let hdr = FrameHeader::decode(&hdr_buf)
                .map_err(|e| e.to_string())?;
            let mut jbuf = vec![0u8; hdr.json_len];
            self.stream
                .read_exact(&mut jbuf)
                .map_err(|e| e.to_string())?;
            if hdr.blob_len > 0 {
                let mut bbuf = vec![0u8; hdr.blob_len];
                self.stream
                    .read_exact(&mut bbuf)
                    .map_err(|e| e.to_string())?;
            }
            if hdr.kind == FrameKind::Event {
                continue;
            }
            let val: Value = serde_json::from_slice(&jbuf)
                .map_err(|e| e.to_string())?;
            if val.get("i").and_then(Value::as_u64) == Some(id) {
                return Ok((hdr.kind, val));
            }
        }
    }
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
        OverviewRow::from_fields(
            "comp.search.rust",
            1,
            "Patch json_parse_buffer optimization".to_owned(),
            "Alice <alice@gnu.org>".to_owned(),
            "Mon, 12 Jan 2026 10:00:00 +0000",
            "<s1@lab.org>",
            "",
            Some(420),
            Some(14),
        ),
        OverviewRow::from_fields(
            "comp.search.rust",
            2,
            "Re: Patch json_parse_buffer optimization".to_owned(),
            "Bob <bob@gnu.org>".to_owned(),
            "Mon, 12 Jan 2026 12:00:00 +0000",
            "<s2@lab.org>",
            "<s1@lab.org>",
            Some(250),
            Some(8),
        ),
        OverviewRow::from_fields(
            "comp.search.cjk",
            1,
            "中文全文搜索与主题归档".to_owned(),
            "Wei <wei@example.org>".to_owned(),
            "Tue, 13 Jan 2026 09:00:00 +0000",
            "<s3@lab.org>",
            "",
            Some(260),
            Some(7),
        ),
        // Crossposted article in g1 and g2.
        OverviewRow::from_fields(
            "comp.search.rust",
            3,
            "Crosspost allocator RFC".to_owned(),
            "Carol <carol@example.org>".to_owned(),
            "Wed, 14 Jan 2026 08:00:00 +0000",
            "<s4@lab.org>",
            "",
            Some(300),
            Some(9),
        ),
        OverviewRow::from_fields(
            "comp.search.cjk",
            2,
            "Crosspost allocator RFC".to_owned(),
            "Carol <carol@example.org>".to_owned(),
            "Wed, 14 Jan 2026 08:00:00 +0000",
            "<s4@lab.org>",
            "",
            Some(300),
            Some(9),
        ),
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
    let daemon = DaemonProc::start(&dir, &db, &cfg, &sock)?;
    let mut cli = RpcClient::connect(&sock, "search-sess-1")?;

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
        json!({ "aid": aid1, "view": view1, "select": true }),
    )?;
    assert_eq!(got["aid"].as_i64(), Some(aid1));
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
    let saved_gid = saved["gid"].as_i64().unwrap_or(0);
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
    let daemon2 = DaemonProc::start(&dir, &db, &cfg, &sock)?;
    let mut cli2 = RpcClient::connect(&sock, "search-sess-2")?;

    let opened_saved = cli2.call(
        "view.open",
        json!({ "group": saved_gid, "all": true }),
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
    let gv =
        cli2.call("view.open", json!({ "group": g1, "all": true }))?;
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
    assert_eq!(wv["aids"], json!([aid1]));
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
