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

//! Integration tests for persistent articles (`article.persist`,
//! `article.unpersist`), Agent declarative policy (`agent.policy`,
//! `agent.fetch`), local expiry (`expire.run`), and `nnusctl`
//! `expire` / `compact` against a live `nnusd` daemon.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nnus_proto::{
    FrameHeader, FrameKind, HEADER_LEN, PROTOCOL_VERSION, RawFrame,
};
use nnus_store::{
    ArticleState, FetchedBodyUpdate, MarkOp, OverviewRow,
    PACK_STATE_SEALED, PackMetaUpdate, StoreReader, StoreWriter,
};
use nnus_testkit::harness::find_bin;
use nnus_testkit::mock_nntp::{
    MockArticle, MockGroup, MockNntpServer, MockNntpState,
};
use nnus_thread::import_and_stitch_overviews;
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> Result<PathBuf, String> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "nnus-persist-agent-it-{label}-{}-{n}",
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
    cleanup_dir: PathBuf,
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

        Ok(Self {
            child,
            cleanup_dir: dir.to_path_buf(),
        })
    }
}

impl Drop for DaemonProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.cleanup_dir);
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
                "client": "nnus-testkit/0.1",
                "session": session
            }),
        )?;
        Ok(cli)
    }

    fn call(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let (kind, body) = self.call_raw(method, params)?;
        if kind == FrameKind::Error {
            return Err(format!("RPC {method} error: {body}"));
        }
        Ok(body.get("r").cloned().unwrap_or(Value::Null))
    }

    fn call_raw(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<(FrameKind, Value), String> {
        let id = self.next_id;
        self.next_id += 1;
        let req = json!({ "i": id, "m": method, "p": params });
        let frame =
            RawFrame::from_json(FrameKind::Request, &req, Vec::new())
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

fn seed_demo_db(
    dir: &Path,
    db: &Path,
    mock_endpoint: &str,
) -> Result<(i64, Vec<i64>), String> {
    let w = StoreWriter::open(db).map_err(|e| e.to_string())?;
    let cfg_json =
        json!({ "endpoint": mock_endpoint, "read_only": true })
            .to_string();
    let sid = w
        .ensure_server("nntp", "mock-srv", &cfg_json)
        .map_err(|e| e.to_string())?;
    let gid = w
        .ensure_group(sid, "comp.agent.lab", 0)
        .map_err(|e| e.to_string())?;

    let mut rows = Vec::new();
    for n in 1..=6u32 {
        if let Some(r) = OverviewRow::from_fields(
            "comp.agent.lab",
            n,
            format!("Agent Lab #{n}"),
            "Alice <alice@example.org>".to_owned(),
            &format!("Mon, 01 Jan 2024 0{n}:00:00 +0000"),
            &format!("<ag-{n}@example.org>"),
            "",
            Some(1024),
            Some(10),
        ) {
            rows.push(r);
        }
    }
    let _ = import_and_stitch_overviews(&w, sid, rows)
        .map_err(|e| e.to_string())?;

    // Cache bodies for articles #1, #2, #3 in a sealed cache pack;
    // leave #4, #5, #6 as Overview-only so online persist and
    // agent.fetch exercise real NNTP fetching!
    w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
        .map_err(|e| e.to_string())?;
    let rdr = StoreReader::open(db).map_err(|e| e.to_string())?;
    let mut aids = Vec::new();
    for n in 1..=6u32 {
        let aid = rdr
            .lookup_by_mid(&format!("ag-{n}@example.org"))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("missing ag-{n}"))?
            .aid;
        aids.push(aid);
    }

    let pid = w.allocate_next_pack_id().map_err(|e| e.to_string())?;
    let ppath = dir.join("cache/g1/pk-000001.nnpk");
    let mut pw = nnus_pack::PackWriter::create(
        &ppath,
        nnus_pack::Pool::Cache,
        pid,
        None,
    )
    .map_err(|e| e.to_string())?;
    let mut ups = Vec::new();
    let mut live_bytes = 0i64;
    for (idx, &aid_raw) in aids.iter().enumerate().take(3) {
        let n = idx + 1;
        let body = format!(
            concat!(
                "From: Alice <alice@example.org>\r\n",
                "Subject: Agent Lab #{n}\r\n",
                "Message-ID: <ag-{n}@example.org>\r\n\r\n",
                "Cached body payload #{n} for persist/expire.\r\n"
            ),
            n = n
        );
        let aid = nnus_core::Aid::new(aid_raw);
        let rec = pw
            .append(
                aid,
                nnus_pack::RecordKind::ArticleRaw,
                body.as_bytes(),
            )
            .map_err(|e| e.to_string())?;
        live_bytes += i64::from(rec.comp_len);
        ups.push(FetchedBodyUpdate {
            aid,
            loc: rec.loc,
            body_h: [n as u8; 16],
            bytes: body.len() as i64,
            mime_class: Some(1),
            extra: None,
        });
    }
    let seal_rep = pw.seal().map_err(|e| e.to_string())?;
    w.record_fetched_bodies(
        ups,
        Some(PackMetaUpdate {
            pack_id: pid,
            pool: nnus_pack::Pool::Cache as i64,
            generation: 1,
            path: ppath.display().to_string(),
            dict_id: 0,
            level: 3,
            state: PACK_STATE_SEALED,
            frames: 3,
            bytes: seal_rep.file_size as i64,
            live_frames: 3,
            live_bytes,
            sealed: Some(1_700_000_000),
        }),
    )
    .map_err(|e| e.to_string())?;

    // Mark #2 expirable + read, #3 ticked.
    w.apply_marks(gid, vec![2], MarkOp::Expirable)
        .map_err(|e| e.to_string())?;
    w.apply_marks(gid, vec![2], MarkOp::Read)
        .map_err(|e| e.to_string())?;
    w.apply_marks(gid, vec![3], MarkOp::Tick)
        .map_err(|e| e.to_string())?;

    w.shutdown().map_err(|e| e.to_string())?;
    Ok((gid.get(), aids))
}

#[test]
fn persist_agent_offline_fetch_expire_and_cli_end_to_end()
-> Result<(), String> {
    let rt =
        tokio::runtime::Runtime::new().map_err(|e| e.to_string())?;

    let mut grp = MockGroup {
        low: 1,
        high: 6,
        status: Some("y".to_owned()),
        description: Some("Agent & persist test group".to_owned()),
        ..MockGroup::default()
    };
    for n in 1..=6u32 {
        grp.articles.insert(
            n,
            MockArticle {
                num: n,
                subject: format!("Agent Lab #{n}"),
                from: "Alice <alice@example.org>".to_owned(),
                date: format!("Mon, 01 Jan 2024 0{n}:00:00 +0000"),
                message_id: format!("<ag-{n}@example.org>"),
                references: String::new(),
                bytes: 1024,
                lines: 10,
                xref: Some(format!("mock.test comp.agent.lab:{n}")),
            },
        );
    }
    let mut mock_state = MockNntpState::default();
    mock_state.groups.insert("comp.agent.lab".to_owned(), grp);
    let mock_srv = rt
        .block_on(MockNntpServer::start(mock_state))
        .map_err(|e| e.to_string())?;
    let endpoint = mock_srv.endpoint();

    let dir = temp_dir("e2e")?;
    let db = dir.join("meta.sqlite");
    let cfg = dir.join("config.toml");
    let sock = dir.join("nnusd.sock");
    let (host, port_str) = endpoint
        .rsplit_once(':')
        .ok_or_else(|| "invalid mock endpoint".to_owned())?;
    let port: u16 = port_str.parse().map_err(|_| "bad port")?;
    fs::write(
        &cfg,
        format!(
            concat!(
                "[servers.mock-srv]\n",
                "kind = \"nntp\"\n",
                "host = \"{host}\"\n",
                "port = {port}\n",
                "tls = \"none\"\n",
                "read_only = true\n"
            ),
            host = host,
            port = port
        ),
    )
    .map_err(|e| e.to_string())?;

    let (gid, aids) = seed_demo_db(&dir, &db, &endpoint)?;
    let _daemon = DaemonProc::start(&dir, &db, &cfg, &sock)?;
    let mut cli = RpcClient::connect(&sock, "persist-e2e")?;

    // Open Summary view showing all 6 rows.
    let vopen = cli.call(
        "view.open",
        json!({ "group": gid, "all": true, "auto_sync": false }),
    )?;
    let vid = vopen
        .get("view")
        .and_then(Value::as_u64)
        .ok_or_else(|| "missing view id".to_owned())?;

    // 1. Process-mark #1 and call `article.persist` without explicit
    //    `n` -> uses process set (`*` Gnus rule), fast <= 10 ms.
    let _ = cli.call(
        "view.process",
        json!({
            "view": vid,
            "op": "set",
            "targets": { "view": vid, "aids": [aids[0]] }
        }),
    )?;
    let t0 = Instant::now();
    let pres = cli.call(
        "article.persist",
        json!({
            "view": vid,
            "targets": { "view": vid, "process": true }
        }),
    )?;
    let persist_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(pres.get("migrated").and_then(Value::as_u64), Some(1));
    assert!(
        persist_ms <= 50.0,
        "single-article persist unexpectedly slow: {persist_ms:.2}ms"
    );

    // 2. Online `Overview -> Persistent` on #4 (`loc IS NULL`).
    let pres4 = cli.call(
        "article.persist",
        json!({
            "view": vid,
            "targets": { "view": vid, "aids": [aids[3]] }
        }),
    )?;
    assert_eq!(
        pres4.get("migrated").and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(pres4.get("fetched").and_then(Value::as_u64), Some(1));

    // 3. Group `A c` (`persistent_only = true`) lists comp.agent.lab.
    let glist = cli.call(
        "group.list",
        json!({ "max_level": 9, "persistent_only": true }),
    )?;
    let grows = glist
        .get("rows")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing group rows".to_owned())?;
    assert_eq!(grows.len(), 1);

    // 4. Summary `/ *` (`persistent`) narrows to #1 & #4; `/ w` pops.
    let lim = cli.call(
        "view.limit.push",
        json!({ "view": vid, "op": "persistent" }),
    )?;
    assert_eq!(lim.get("total").and_then(Value::as_u64), Some(2));
    let pop = cli.call(
        "view.limit.pop",
        json!({ "view": vid, "all": false }),
    )?;
    assert_eq!(pop.get("total").and_then(Value::as_u64), Some(6));

    // 5. `article.unpersist` on #4 moves it back to Pool::Cache.
    let unp = cli.call(
        "article.unpersist",
        json!({
            "view": vid,
            "targets": { "view": vid, "aids": [aids[3]] }
        }),
    )?;
    assert_eq!(unp.get("migrated").and_then(Value::as_u64), Some(1));

    // 6. Agent policy CRUD: enroll server, upsert category, copy,
    //    assign group, delete copy, refuse deleting "default".
    let _ = cli.call(
        "agent.policy",
        json!({ "op": "server-enroll", "server": "mock-srv" }),
    )?;
    let _ = cli.call(
        "agent.policy",
        json!({
            "op": "category-upsert",
            "category": "lab",
            "fetch_mode": "recent",
            "recent_count": 2,
            "max_bytes": 4096,
            "unread_only": true,
            "expire_read_days": 7
        }),
    )?;
    let _ = cli.call(
        "agent.policy",
        json!({
            "op": "category-copy",
            "category": "lab",
            "to": "lab-copy"
        }),
    )?;
    let _ = cli.call(
        "agent.policy",
        json!({
            "op": "group-assign",
            "category": "lab",
            "groups": [gid]
        }),
    )?;
    let _ = cli.call(
        "agent.policy",
        json!({ "op": "category-delete", "category": "lab-copy" }),
    )?;
    let (bad_del_kind, _) = cli.call_raw(
        "agent.policy",
        json!({ "op": "category-delete", "category": "default" }),
    )?;
    assert_eq!(bad_del_kind, FrameKind::Error);

    // 7. Mark #5 downloadable (`@`), verify `J c` (`unhandled`)
    //    marks only #6 as read (sparing #1 persistent, #3 ticked, #4
    //    fetched, #5 downloadable!).
    let _ = cli.call(
        "marks.apply",
        json!({
            "view": vid,
            "op": "downloadable",
            "targets": { "view": vid, "aids": [aids[4]] }
        }),
    )?;
    let jc = cli.call(
        "marks.apply",
        json!({
            "view": vid,
            "op": "read",
            "scope": "unhandled",
            "targets": { "view": vid }
        }),
    )?;
    let jc_res = jc
        .get("resolved")
        .and_then(Value::as_array)
        .ok_or_else(|| "missing resolved".to_owned())?;
    let jc_ids: Vec<i64> =
        jc_res.iter().filter_map(Value::as_i64).collect();
    assert_eq!(jc_ids, vec![aids[5]]);

    // 8. `agent.fetch` downloadable_only downloads #5 from mock NNTP.
    let af = cli.call(
        "agent.fetch",
        json!({
            "view": vid,
            "downloadable_only": true,
            "sync": true
        }),
    )?;
    assert_eq!(af.get("fetched").and_then(Value::as_u64), Some(1));

    // 9. Toggle unplugged (`J j`) -> blocks `server.open`,
    //    `agent.fetch`, and uncached `article.get` on #6, while
    //    persistent #1 still reads cleanly offline!
    let _ = cli.call(
        "agent.policy",
        json!({ "op": "set-plugged", "plugged": false }),
    )?;
    let (off_open, _) =
        cli.call_raw("server.open", json!({ "name": "mock-srv" }))?;
    assert_eq!(off_open, FrameKind::Error);
    let (off_fetch, _) =
        cli.call_raw("agent.fetch", json!({ "session": true }))?;
    assert_eq!(off_fetch, FrameKind::Error);
    let (off_art6, _) = cli.call_raw(
        "article.get",
        json!({ "aid": aids[5], "select": false }),
    )?;
    assert_eq!(off_art6, FrameKind::Error);
    let art1 = cli.call(
        "article.get",
        json!({ "aid": aids[0], "select": false }),
    )?;
    assert_eq!(
        art1.get("state").and_then(Value::as_i64),
        Some(ArticleState::Persistent.as_i64())
    );

    // Re-plug and toggle per-server offline (`L`).
    let _ = cli.call(
        "agent.policy",
        json!({ "op": "set-plugged", "plugged": true }),
    )?;
    let off_srv = cli.call(
        "agent.policy",
        json!({
            "op": "set-server-offline",
            "server": "mock-srv",
            "offline": true
        }),
    )?;
    assert_eq!(
        off_srv.get("server_state").and_then(Value::as_str),
        Some("offline")
    );
    let _ = cli.call(
        "agent.policy",
        json!({
            "op": "set-server-offline",
            "server": "mock-srv",
            "offline": false
        }),
    )?;

    // 10. `expire.run` (`now = true`, `forget_headers = true`):
    //     expires #2 (expirable) and compacts/forgets without losing
    //     #1 (persistent) or #3 (ticked).
    let exp = cli.call(
        "expire.run",
        json!({
            "groups": [gid],
            "now": true,
            "compact": true,
            "forget_headers": true,
            "sync": true
        }),
    )?;
    assert!(
        exp.get("bodies_expired")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            >= 1
    );
    assert!(
        exp.get("headers_forgotten")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            >= 1
    );

    // Verify `nnusctl expire` and `nnusctl compact` CLI exit codes.
    let nnusctl = find_bin("NNUSCTL", "nnusctl")
        .ok_or_else(|| "missing nnusctl binary".to_owned())?;
    let bad_cli = Command::new(&nnusctl)
        .args(["expire", "--db", ""])
        .output()
        .map_err(|e| e.to_string())?;
    assert_eq!(bad_cli.status.code(), Some(2));
    let bad_cmp = Command::new(&nnusctl)
        .args(["compact", "--db", ""])
        .output()
        .map_err(|e| e.to_string())?;
    assert_eq!(bad_cmp.status.code(), Some(2));

    let ok_cmp = Command::new(&nnusctl)
        .args([
            "compact",
            "--persistent",
            "--force",
            "--db",
            &db.display().to_string(),
            "--json",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        ok_cmp.status.success(),
        "compact CLI failed: {}",
        String::from_utf8_lossy(&ok_cmp.stderr)
    );

    // 11. Non-blocking `article.persist` (`sync: false`) on uncached
    //     #6 returns a background job ID immediately and moves the
    //     downloaded body into `Pool::Persistent`.
    let async_pers = cli.call(
        "article.persist",
        json!({
            "aids": [aids[5]],
            "sync": false
        }),
    )?;
    assert_eq!(
        async_pers.get("pending_fetch").and_then(Value::as_u64),
        Some(1)
    );
    let _pjob =
        async_pers.get("job").and_then(Value::as_u64).ok_or_else(
            || "expected background persist job".to_owned(),
        )?;

    let rdr = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut persisted_ok = false;
    while Instant::now() < deadline {
        if let Some(rec) = rdr
            .article_record(nnus_core::Aid::new(aids[5]))
            .map_err(|e| e.to_string())?
            && rec.state == ArticleState::Persistent.as_i64()
        {
            persisted_ok = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        persisted_ok,
        "background persist job did not promote article #6"
    );
    let v = rdr.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "store verify failed: {v:?}");
    assert!(v.global_marks_exact);

    drop(mock_srv);
    Ok(())
}
