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

//! Integration tests for Summary limit stack RPCs (`view.limit.push`,
//! `view.limit.pop`), excluded-article catch-up (`marks.apply`
//! `scope = "excluded"`), live mark preservation across pop,
//! `extra IS NULL` unknown reporting, and non-blocking `/ o` + `/ N`.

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
    MarkAction, StoreReader, StoreWriter, parse_overview_tsv_line,
};
use nnus_testkit::harness::find_bin;
use nnus_thread::import_and_stitch_overviews;
use serde_json::{Value, json};
use std::net::TcpListener;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> Result<PathBuf, String> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "nnus-limit-it-{label}-{}-{n}",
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
            .env("XDG_STATE_HOME", &state_dir)
            .env("XDG_CONFIG_HOME", &state_dir)
            .env("XDG_CACHE_HOME", dir.join("cache-home"))
            .env_remove("XDG_RUNTIME_DIR")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("spawn nnusd failed: {e}"))?;

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if UnixStream::connect(sock).is_ok() {
                return Ok(Self {
                    child,
                    cleanup_dir: dir.to_path_buf(),
                });
            }
            if let Ok(Some(st)) = child.try_wait() {
                return Err(format!("nnusd exited early: {st}"));
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        Err("timed out waiting for nnusd socket".to_owned())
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
        let stream =
            UnixStream::connect(sock).map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        let mut client = Self { stream, next_id: 1 };
        let _ = client.call(
            "hello",
            json!({
                "proto": PROTOCOL_VERSION,
                "client": "nnus-limit-test",
                "session": session
            }),
        )?;
        Ok(client)
    }

    fn call(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let (kind, body) = self.call_raw(method, params)?;
        if kind != FrameKind::Response {
            return Err(format!("RPC {method} error: {body}"));
        }
        Ok(body["r"].clone())
    }

    fn call_raw(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<(FrameKind, Value), String> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = serde_json::to_vec(&json!({
            "i": id,
            "m": method,
            "p": params,
        }))
        .map_err(|e| e.to_string())?;
        let raw = RawFrame {
            kind: FrameKind::Request,
            json: payload,
            blob: Vec::new(),
        };
        let mut wire = Vec::new();
        raw.encode_into(&mut wire).map_err(|e| e.to_string())?;
        self.stream.write_all(&wire).map_err(|e| e.to_string())?;

        loop {
            let mut hdr_buf = [0u8; HEADER_LEN];
            self.stream
                .read_exact(&mut hdr_buf)
                .map_err(|e| e.to_string())?;
            let hdr = FrameHeader::decode(&hdr_buf)
                .map_err(|e| e.to_string())?;
            let mut json_buf = vec![0u8; hdr.json_len];
            self.stream
                .read_exact(&mut json_buf)
                .map_err(|e| e.to_string())?;
            let mut blob_buf = vec![0u8; hdr.blob_len];
            if hdr.blob_len > 0 {
                self.stream
                    .read_exact(&mut blob_buf)
                    .map_err(|e| e.to_string())?;
            }
            if hdr.kind == FrameKind::Event {
                continue;
            }
            let val: Value = serde_json::from_slice(&json_buf)
                .map_err(|e| e.to_string())?;
            if val["i"].as_u64() == Some(id) {
                return Ok((hdr.kind, val));
            }
        }
    }
}

fn seed_limit_corpus(
    db: &Path,
) -> Result<(i64, i64, Vec<u32>), String> {
    let w = StoreWriter::open(db).map_err(|e| e.to_string())?;
    let sid = w
        .ensure_server("nntp", "mock-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let rows = [
        // 1-3: Thread 1 ("Alpha release"), 1 & 3 by Alice, 2 by Bob
        concat!(
            "comp.lim.a\t1\t[dev] Alpha release\t",
            "Alice <alice@ex.test>\t",
            "Thu, 01 Jan 2026 10:00:00 +0000\t<m1@lim.test>\t\t",
            "120\t6\tXref: mock comp.lim.a:1 comp.lim.b:1"
        ),
        concat!(
            "comp.lim.a\t2\tRe: [dev] Alpha release\t",
            "Bob <bob@ex.test>\t",
            "Fri, 02 Jan 2026 10:00:00 +0000\t<m2@lim.test>\t",
            "<m1@lim.test>\t130\t7\t",
            "Xref: mock comp.lim.a:2 comp.lim.b:2"
        ),
        concat!(
            "comp.lim.a\t3\tRe: Alpha release\t",
            "Alice <alice@ex.test>\t",
            "Sat, 03 Jan 2026 10:00:00 +0000\t<m3@lim.test>\t",
            "<m1@lim.test> <m2@lim.test>\t140\t8\t",
            "Xref: mock comp.lim.a:3"
        ),
        // 4: Singleton with matching simplified subject (no Refs)
        concat!(
            "comp.lim.a\t4\tAlpha release\tCarol <carol@ex.test>\t",
            "Sun, 04 Jan 2026 10:00:00 +0000\t<m4@lim.test>\t\t",
            "100\t5\tXref: mock comp.lim.a:4"
        ),
        // 5: Singleton, ticked, will have extra JSON
        concat!(
            "comp.lim.a\t5\tBeta patch\tDave <dave@ex.test>\t",
            "Mon, 05 Jan 2026 10:00:00 +0000\t<m5@lim.test>\t\t",
            "110\t5\tXref: mock comp.lim.a:5"
        ),
        // 6-7: Dormant parent -> dormant child (childless chain)
        concat!(
            "comp.lim.a\t6\tGamma dormant\tEve <eve@ex.test>\t",
            "Tue, 06 Jan 2026 10:00:00 +0000\t<m6@lim.test>\t\t",
            "90\t4\tXref: mock comp.lim.a:6"
        ),
        concat!(
            "comp.lim.a\t7\tRe: Gamma dormant\t",
            "Frank <frank@ex.test>\t",
            "Wed, 07 Jan 2026 10:00:00 +0000\t<m7@lim.test>\t",
            "<m6@lim.test>\t95\t4\tXref: mock comp.lim.a:7"
        ),
        // 8-9: Dormant parent -> active unread child (kept by / c)
        concat!(
            "comp.lim.a\t8\tDelta dormant\tGrace <grace@ex.test>\t",
            "Thu, 08 Jan 2026 10:00:00 +0000\t<m8@lim.test>\t\t",
            "90\t4\tXref: mock comp.lim.a:8"
        ),
        concat!(
            "comp.lim.a\t9\tRe: Delta dormant\t",
            "Heidi <heidi@ex.test>\t",
            "Fri, 09 Jan 2026 10:00:00 +0000\t<m9@lim.test>\t",
            "<m8@lim.test>\t95\t4\tXref: mock comp.lim.a:9"
        ),
        // Cross-posted sibling mount in `comp.lim.b`.
        concat!(
            "comp.lim.b\t1\t[dev] Alpha release\t",
            "Alice <alice@ex.test>\t",
            "Thu, 01 Jan 2026 10:00:00 +0000\t<m1@lim.test>\t\t",
            "120\t6\tXref: mock comp.lim.a:1 comp.lim.b:1"
        ),
    ];
    let parsed: Vec<_> = rows
        .iter()
        .map(|l| {
            parse_overview_tsv_line(l)
                .ok_or_else(|| format!("bad overview: {l}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    import_and_stitch_overviews(&w, sid, parsed)
        .map_err(|e| e.to_string())?;
    let gid_a = w
        .ensure_group(sid, "comp.lim.a", 0)
        .map_err(|e| e.to_string())?;
    let gid_b = w
        .ensure_group(sid, "comp.lim.b", 0)
        .map_err(|e| e.to_string())?;
    w.set_group_params(
        gid_a,
        Some(r#"{"display":["or","ticked","replied"]}"#),
    )
    .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    // Populate `article.extra` on #5 only (leaving 8 rows with NULL)
    // and collect `aid`s in artnum order.
    let conn =
        rusqlite::Connection::open(db).map_err(|e| e.to_string())?;
    let mut aids = Vec::new();
    {
        let mut stmt = conn
            .prepare(concat!(
                "SELECT aid FROM group_article ",
                "WHERE grp = ?1 ORDER BY artnum ASC"
            ))
            .map_err(|e| e.to_string())?;
        let iter = stmt
            .query_map([gid_a.get()], |r| r.get::<_, i64>(0))
            .map_err(|e| e.to_string())?;
        for r in iter {
            let v = r.map_err(|e| e.to_string())?;
            aids.push(u32::try_from(v).map_err(|e| e.to_string())?);
        }
    }
    conn.execute(
        "UPDATE article SET extra = ?1 WHERE id = ?2",
        (
            concat!(
                r#"{"to":"maintainers@gnu.org","#,
                r#""cc":"review@ex.test","#,
                r#""keywords":"rfc,patch"}"#,
            ),
            i64::from(aids[4]),
        ),
    )
    .map_err(|e| e.to_string())?;
    drop(conn);

    // Apply initial marks: #2 read+seen, #3 replied, #5 ticked,
    // #6/#7/#8 dormant.
    let w = StoreWriter::open(db).map_err(|e| e.to_string())?;
    w.apply_mark_batch(gid_a, vec![aids[1]], MarkAction::Read)
        .map_err(|e| e.to_string())?;
    w.apply_mark_batch(gid_a, vec![aids[1]], MarkAction::Seen)
        .map_err(|e| e.to_string())?;
    w.apply_mark_batch(gid_a, vec![aids[2]], MarkAction::Replied)
        .map_err(|e| e.to_string())?;
    w.apply_mark_batch(gid_a, vec![aids[4]], MarkAction::Tick)
        .map_err(|e| e.to_string())?;
    w.apply_mark_batch(
        gid_a,
        vec![aids[5], aids[6], aids[7]],
        MarkAction::Dormant,
    )
    .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    Ok((gid_a.get(), gid_b.get(), aids))
}

#[test]
fn limit_stack_narrowing_extra_unknown_pop_and_live_marks()
-> Result<(), String> {
    let dir = temp_dir("stack")?;
    let db = dir.join("meta.sqlite");
    let sock = dir.join("nnusd.sock");
    let (gid_a, _gid_b, aids) = seed_limit_corpus(&db)?;
    let _daemon = DaemonProc::start(&dir, &db, &sock)?;
    let mut rpc = RpcClient::connect(&sock, "sess-limit")?;

    let opened = rpc
        .call("view.open", json!({ "group": gid_a, "all": true }))?;
    let vid = opened["view"].as_u64().ok_or("missing view")?;
    assert_eq!(opened["total"], 9);

    // Empty stack `/ w` must fail with NotFound.
    let (kind, err) =
        rpc.call_raw("view.limit.pop", json!({ "view": vid }))?;
    assert_eq!(kind, FrameKind::Error);
    assert_eq!(err["e"]["code"], "not_found");

    // `/ R` matching `To` finds #5 and reports `unknown == 8`.
    let r_rec = rpc.call(
        "view.limit.push",
        json!({
            "view": vid,
            "op": "recipient",
            "pattern": "maintainers@gnu\\.org"
        }),
    )?;
    assert_eq!(r_rec["total"], 1);
    assert_eq!(r_rec["unknown"], 8);
    assert_eq!(r_rec["depth"], 1);

    // Pop back to 9.
    let popped =
        rpc.call("view.limit.pop", json!({ "view": vid }))?;
    assert_eq!(popped["total"], 9);
    assert_eq!(popped["depth"], 0);
    let pop_snap = popped["snap"].as_u64().ok_or("missing snap")?;
    // Verify `view.window` serves the popped snapshot under its new
    // monotonic `snap` version.
    let win = rpc.call(
        "view.window",
        json!({
            "view": vid,
            "snap": pop_snap,
            "at": "first",
            "before": 0,
            "after": 20
        }),
    )?;
    assert_eq!(win["snap"], pop_snap);
    assert_eq!(win["total"], 9);

    // `/ R` with 0 matches returns `not_found` with `data.unknown`
    // and does NOT push a frame onto the stack.
    let (kind, err) = rpc.call_raw(
        "view.limit.push",
        json!({
            "view": vid,
            "op": "recipient",
            "pattern": "nobody@nowhere"
        }),
    )?;
    assert_eq!(kind, FrameKind::Error);
    assert_eq!(err["e"]["code"], "not_found");
    assert_eq!(err["e"]["data"]["unknown"], 8);

    // `/ A` matches From ("alice") + To/Cc ("review") => 3 rows.
    let r_addr = rpc.call(
        "view.limit.push",
        json!({
            "view": vid,
            "op": "address",
            "pattern": "alice|review"
        }),
    )?;
    assert_eq!(r_addr["total"], 3);
    assert_eq!(r_addr["unknown"], 8);
    assert_eq!(r_addr["depth"], 1);

    // Nested `/ x` Keywords matching "rfc" => narrows to #5 only.
    let r_ext = rpc.call(
        "view.limit.push",
        json!({
            "view": vid,
            "op": "extra",
            "header": "Keywords",
            "pattern": "rfc"
        }),
    )?;
    assert_eq!(r_ext["total"], 1);
    assert_eq!(r_ext["unknown"], 2);
    assert_eq!(r_ext["depth"], 2);

    // Mark #5 read WHILE limited; then pop all (`C-u / w`) and verify
    // the live read mark persisted in the restored base snapshot!
    let _ = rpc.call(
        "marks.apply",
        json!({
            "view": vid,
            "op": "read",
            "targets": { "aids": [aids[4]] }
        }),
    )?;
    let pop_all = rpc.call(
        "view.limit.pop",
        json!({ "view": vid, "all": true }),
    )?;
    assert_eq!(pop_all["total"], 9);
    assert_eq!(pop_all["depth"], 0);
    let snap_all = pop_all["snap"].as_u64().ok_or("missing snap")?;
    let win_all = rpc.call(
        "view.window",
        json!({
            "view": vid,
            "snap": snap_all,
            "anchor": aids[4],
            "before": 0,
            "after": 0
        }),
    )?;
    let mf5 =
        win_all["rows"][0][3].as_u64().ok_or("missing mflags")?;
    assert_eq!(
        mf5 & 1,
        0,
        "read mark made while limited must survive pop"
    );

    Ok(())
}

#[test]
fn limit_marks_age_singletons_dormant_thread_display_and_catchup()
-> Result<(), String> {
    let dir = temp_dir("ops")?;
    let db = dir.join("meta.sqlite");
    let sock = dir.join("nnusd.sock");
    let (gid_a, gid_b, aids) = seed_limit_corpus(&db)?;
    let _daemon = DaemonProc::start(&dir, &db, &sock)?;
    let mut rpc = RpcClient::connect(&sock, "sess-ops")?;

    let opened = rpc
        .call("view.open", json!({ "group": gid_a, "all": true }))?;
    let vid = opened["view"].as_u64().ok_or("missing view")?;

    // `/ u` keeps unread, ticked, dormant (8 of 9; skips #2 read).
    let r_u = rpc.call(
        "view.limit.push",
        json!({ "view": vid, "op": "unread", "strict": false }),
    )?;
    assert_eq!(r_u["total"], 8);
    let _ = rpc.call("view.limit.pop", json!({ "view": vid }))?;

    // `C-u / u` strict keeps pure unread only (#1, #3, #4, #9 => 4).
    let r_us = rpc.call(
        "view.limit.push",
        json!({ "view": vid, "op": "unread", "strict": true }),
    )?;
    assert_eq!(r_us["total"], 4);
    let _ = rpc.call("view.limit.pop", json!({ "view": vid }))?;

    // `/ m "!?"` keeps ticked (#5) + dormant (#6,#7,#8) => 4.
    let r_m = rpc.call(
        "view.limit.push",
        json!({ "view": vid, "op": "marks", "marks": "!?" }),
    )?;
    assert_eq!(r_m["total"], 4);
    let _ = rpc.call("view.limit.pop", json!({ "view": vid }))?;

    // `/ c` hides childless dormants (#6,#7) but keeps #8 (child #9).
    let r_c = rpc.call(
        "view.limit.push",
        json!({ "view": vid, "op": "exclude-childless-dormant" }),
    )?;
    assert_eq!(r_c["total"], 7);
    let _ = rpc.call("view.limit.pop", json!({ "view": vid }))?;

    // `/ d` hides dormants (#6,#7,#8 => 6), `/ D` widens back to 9.
    let r_d = rpc.call(
        "view.limit.push",
        json!({ "view": vid, "op": "exclude-dormant" }),
    )?;
    assert_eq!(r_d["total"], 6);
    let r_inc_d = rpc.call(
        "view.limit.push",
        json!({ "view": vid, "op": "include-dormant" }),
    )?;
    assert_eq!(r_inc_d["total"], 9);
    let _ = rpc.call(
        "view.limit.pop",
        json!({ "view": vid, "all": true }),
    )?;

    // `/ S` singletons (#4, #5 => 2) vs `C-u / S` threads (7).
    let r_sing = rpc.call(
        "view.limit.push",
        json!({ "view": vid, "op": "singletons", "exclude": false }),
    )?;
    assert_eq!(r_sing["total"], 2);
    let _ = rpc.call("view.limit.pop", json!({ "view": vid }))?;
    let r_multi = rpc.call(
        "view.limit.push",
        json!({ "view": vid, "op": "singletons", "exclude": true }),
    )?;
    assert_eq!(r_multi["total"], 7);
    let _ = rpc.call("view.limit.pop", json!({ "view": vid }))?;

    // `/ t`: cutoff Jan 4 10:00 UTC -> older = 4, younger = 5.
    let cutoff = 1_767_520_800i64; // 2026-01-04 10:00:00 UTC
    let r_old = rpc.call(
        "view.limit.push",
        json!({
            "view": vid,
            "op": "age",
            "days": 1,
            "cutoff": cutoff,
            "younger": false
        }),
    )?;
    assert_eq!(r_old["total"], 4);
    let _ = rpc.call("view.limit.pop", json!({ "view": vid }))?;
    let r_yng = rpc.call(
        "view.limit.push",
        json!({
            "view": vid,
            "op": "age",
            "days": 1,
            "cutoff": cutoff,
            "younger": true
        }),
    )?;
    assert_eq!(r_yng["total"], 5);
    let _ = rpc.call("view.limit.pop", json!({ "view": vid }))?;

    // `/ .` unseen (8 of 9; #2 is seen), `/ r` replied (1; #3).
    let r_unseen = rpc.call(
        "view.limit.push",
        json!({ "view": vid, "op": "unseen" }),
    )?;
    assert_eq!(r_unseen["total"], 8);
    let _ = rpc.call("view.limit.pop", json!({ "view": vid }))?;
    let r_rep = rpc.call(
        "view.limit.push",
        json!({ "view": vid, "op": "replied" }),
    )?;
    assert_eq!(r_rep["total"], 1);
    let _ = rpc.call("view.limit.pop", json!({ "view": vid }))?;

    // `/ p` reads `group_info.params.display` (#3 & #5).
    let r_p = rpc.call(
        "view.limit.push",
        json!({ "view": vid, "op": "display-predicate" }),
    )?;
    assert_eq!(r_p["total"], 2);
    let _ = rpc.call("view.limit.pop", json!({ "view": vid }))?;

    // `/ n` consumes process marks (`#`).
    let _ = rpc.call(
        "view.process",
        json!({
            "view": vid,
            "op": "set",
            "targets": { "aids": [aids[0], aids[4]] }
        }),
    )?;
    let r_n = rpc.call(
        "view.limit.push",
        json!({
            "view": vid,
            "op": "articles",
            "targets": { "process": true }
        }),
    )?;
    assert_eq!(r_n["total"], 2);
    assert_eq!(r_n["process_count"], 0);

    // `/ T` from #1 widens to include full Thread 1 (#1,#2,#3) +
    // simplified-subject match #4 + existing #5 => 5 rows in 1 frame!
    let r_t = rpc.call(
        "view.limit.push",
        json!({
            "view": vid,
            "op": "include-thread",
            "targets": { "current": aids[0] },
            "thread_only": false
        }),
    )?;
    assert_eq!(r_t["total"], 5);
    assert_eq!(r_t["depth"], 2);
    // Single `/ w` pops back cleanly to the 2-row `/ n` view!
    let pop_t = rpc.call("view.limit.pop", json!({ "view": vid }))?;
    assert_eq!(pop_t["total"], 2);
    assert_eq!(pop_t["depth"], 1);

    // `C-u / T` thread-only from #1 -> #1,#2,#3,#4 (4 rows).
    let r_to = rpc.call(
        "view.limit.push",
        json!({
            "view": vid,
            "op": "include-thread",
            "targets": { "current": aids[0] },
            "thread_only": true
        }),
    )?;
    assert_eq!(r_to["total"], 4);
    let _ = rpc.call(
        "view.limit.pop",
        json!({ "view": vid, "all": true }),
    )?;

    // `/ C`: limit to author "bob" (only #2 visible); excluded unread
    // articles include #1 (cross-posted to comp.lim.b!), #3, #4, #9,
    // while #5 (ticked) and #6/#7/#8 (dormant) stay skipped!
    let _ = rpc.call(
        "view.limit.push",
        json!({ "view": vid, "op": "author", "pattern": "bob" }),
    )?;
    let c_def = rpc.call(
        "marks.apply",
        json!({
            "view": vid,
            "op": "read",
            "scope": "excluded",
            "include_protected": false
        }),
    )?;
    let resolved_def =
        c_def["resolved"].as_array().ok_or("missing resolved")?;
    assert_eq!(resolved_def.len(), 4);
    // Xref propagation should have updated `comp.lim.b` (article #1).
    let xref_arr = c_def["xref"].as_array().ok_or("missing xref")?;
    assert!(
        xref_arr.iter().any(|p| p[0].as_i64() == Some(gid_b)),
        "expected Xref propagation to comp.lim.b: {xref_arr:?}"
    );
    // `C-u / C` (`include_protected`) marks excluded ticked/dormant.
    let c_all = rpc.call(
        "marks.apply",
        json!({
            "view": vid,
            "op": "read",
            "scope": "excluded",
            "include_protected": true
        }),
    )?;
    assert_eq!(c_all["unread"], 0);

    Ok(())
}

#[test]
fn limit_insert_old_prompt_and_insert_new_nonblocking()
-> Result<(), String> {
    let dir = temp_dir("oldnew")?;
    let db = dir.join("meta.sqlite");
    let sock = dir.join("nnusd.sock");

    // Start a slow stub TCP listener to prove `/ N` never blocks!
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    let _slow_srv = thread::spawn(move || {
        if let Ok((mut s, _)) = listener.accept() {
            thread::sleep(Duration::from_millis(600));
            let _ = s.write_all(b"400 bye\r\n");
        }
    });
    let cfg = format!(r#"{{"endpoint":"{addr}"}}"#);

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let sid = w
        .ensure_server("nntp", "slow-mock", &cfg)
        .map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    for i in 1..=10 {
        let line = format!(
            concat!(
                "comp.oldnew\t{i}\tOldNew {i}\t",
                "User{i} <u{i}@ex.test>\t",
                "Thu, 01 Jan 2026 00:{i:02}:00 +0000\t",
                "<on{i}@ex.test>\t\t100\t5\t",
                "Xref: mock comp.oldnew:{i}"
            ),
            i = i
        );
        rows.push(
            parse_overview_tsv_line(&line)
                .ok_or_else(|| "bad overview".to_owned())?,
        );
    }
    import_and_stitch_overviews(&w, sid, rows)
        .map_err(|e| e.to_string())?;
    let gid = w
        .ensure_group(sid, "comp.oldnew", 0)
        .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let all_aids: Vec<u32> = reader
        .group_absent_aids_desc(
            gid,
            0,
            &std::collections::HashSet::new(),
        )
        .map_err(|e| e.to_string())?;
    drop(reader);
    assert_eq!(all_aids.len(), 10);

    // Mark 7 oldest articles read so unread view opens with 3 rows.
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    w.apply_mark_batch(gid, all_aids[3..].to_vec(), MarkAction::Read)
        .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    let _daemon = DaemonProc::start(&dir, &db, &sock)?;
    let mut rpc = RpcClient::connect(&sock, "sess-oldnew")?;

    let opened = rpc.call(
        "view.open",
        json!({ "group": gid.get(), "all": false }),
    )?;
    let vid = opened["view"].as_u64().ok_or("missing view")?;
    assert_eq!(opened["total"], 3);

    // `/ o` with `max_auto = 5` prompts because 7 older exist.
    let p_old = rpc.call(
        "view.limit.push",
        json!({
            "view": vid,
            "op": "insert-old",
            "max_auto": 5
        }),
    )?;
    assert_eq!(p_old["prompt_needed"], true);
    assert_eq!(p_old["available"], 7);
    assert_eq!(p_old["changed"], false);
    assert_eq!(p_old["depth"], 0);

    // `/ o` with `count = 3` inserts 3 newest older articles.
    let ins3 = rpc.call(
        "view.limit.push",
        json!({
            "view": vid,
            "op": "insert-old",
            "count": 3
        }),
    )?;
    assert_eq!(ins3["changed"], true);
    assert_eq!(ins3["available"], 3);
    assert_eq!(ins3["total"], 6);
    assert_eq!(ins3["depth"], 1);

    // `/ w` restores back to 3 rows cleanly!
    let pop1 = rpc.call("view.limit.pop", json!({ "view": vid }))?;
    assert_eq!(pop1["total"], 3);
    assert_eq!(pop1["depth"], 0);

    // `/ N` against slow mock returns quickly (< 250 ms) with a
    // background `job` instead of blocking on the 600 ms delay.
    let t0 = Instant::now();
    let ins_new = rpc.call(
        "view.limit.push",
        json!({
            "view": vid,
            "op": "insert-new",
            "sync_remote": true
        }),
    )?;
    let elapsed_ms = t0.elapsed().as_millis();
    assert!(
        elapsed_ms < 250,
        "/ N blocked for {elapsed_ms} ms on slow NNTP server"
    );
    assert!(
        ins_new["job"].as_u64().is_some(),
        "expected non-blocking background job from / N: {ins_new}"
    );

    Ok(())
}
