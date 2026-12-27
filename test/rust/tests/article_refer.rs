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

//! Integration tests for `article.refer` RPC (`parent`, `references`,
//! `thread`, `mid`), `article.referred` events, `430` cooldown, and
//! non-blocking singleflight NNTP referral.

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
    MarkOp, StoreReader, StoreWriter, XFLAG_REMOTE_ABSENT,
    parse_overview_tsv_line,
};
use nnus_testkit::harness::find_bin;
use nnus_testkit::mock_nntp::{MockNntpServer, MockNntpState};
use nnus_thread::{
    THREAD_FLAG_PROVISIONAL_PARENT, import_and_stitch_overviews,
    verify_thread_invariants,
};
use serde_json::{Value, json};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(label: &str) -> Result<PathBuf, String> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "nnus-refer-it-{label}-{}-{n}",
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
            .map_err(|e| e.to_string())?;

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if sock.exists() && UnixStream::connect(sock).is_ok() {
                return Ok(Self {
                    child,
                    cleanup_dir: dir.to_path_buf(),
                });
            }
            if let Ok(Some(st)) = child.try_wait() {
                return Err(format!("nnusd exited early: {st}"));
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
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

struct IpcClient {
    stream: UnixStream,
    next_id: u64,
    pending_events: Vec<(String, Value)>,
}

impl IpcClient {
    fn connect(sock: &Path, session: &str) -> Result<Self, String> {
        let stream =
            UnixStream::connect(sock).map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| e.to_string())?;
        let mut cli = Self {
            stream,
            next_id: 1,
            pending_events: Vec::new(),
        };
        let _ = cli.call(
            "hello",
            json!({
                "proto": PROTOCOL_VERSION,
                "client": "nnus-refer-test",
                "session": session,
                "stage": false,
            }),
        )?;
        Ok(cli)
    }

    fn send_req(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<u64, String> {
        let id = self.next_id;
        self.next_id += 1;
        let env = json!({ "i": id, "m": method, "p": params });
        let frame =
            RawFrame::from_json(FrameKind::Request, &env, Vec::new())
                .map_err(|e| e.to_string())?;
        let hdr = frame
            .header()
            .and_then(|h| h.encode())
            .map_err(|e| e.to_string())?;
        self.stream.write_all(&hdr).map_err(|e| e.to_string())?;
        self.stream
            .write_all(&frame.json)
            .map_err(|e| e.to_string())?;
        self.stream.flush().map_err(|e| e.to_string())?;
        Ok(id)
    }

    fn read_frame(&mut self) -> Result<RawFrame, String> {
        let mut hbuf = [0u8; HEADER_LEN];
        self.stream
            .read_exact(&mut hbuf)
            .map_err(|e| e.to_string())?;
        let hdr =
            FrameHeader::decode(&hbuf).map_err(|e| e.to_string())?;
        let mut json = vec![0u8; hdr.json_len];
        self.stream
            .read_exact(&mut json)
            .map_err(|e| e.to_string())?;
        let mut blob = vec![0u8; hdr.blob_len];
        self.stream
            .read_exact(&mut blob)
            .map_err(|e| e.to_string())?;
        Ok(RawFrame {
            kind: hdr.kind,
            json,
            blob,
        })
    }

    fn call(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let id = self.send_req(method, params)?;
        loop {
            let f = self.read_frame()?;
            let val: Value = serde_json::from_slice(&f.json)
                .map_err(|e| e.to_string())?;
            match f.kind {
                FrameKind::Event => {
                    let topic = val["m"]
                        .as_str()
                        .unwrap_or_default()
                        .to_owned();
                    self.pending_events
                        .push((topic, val["p"].clone()));
                }
                FrameKind::Response => {
                    if val["i"].as_u64() == Some(id) {
                        return Ok(val["r"].clone());
                    }
                }
                FrameKind::Error => {
                    return Err(format!("RPC error: {val}"));
                }
                FrameKind::Request => {
                    return Err("unexpected request frame".to_owned());
                }
            }
        }
    }

    fn wait_referred_event(
        &mut self,
        job_id: u64,
    ) -> Result<Value, String> {
        if let Some(pos) =
            self.pending_events.iter().position(|(t, p)| {
                t == "article.referred"
                    && p["job"].as_u64() == Some(job_id)
            })
        {
            return Ok(self.pending_events.remove(pos).1);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let f = self.read_frame()?;
            let val: Value = serde_json::from_slice(&f.json)
                .map_err(|e| e.to_string())?;
            if f.kind == FrameKind::Event {
                let topic =
                    val["m"].as_str().unwrap_or_default().to_owned();
                let payload = val["p"].clone();
                if topic == "article.referred"
                    && payload["job"].as_u64() == Some(job_id)
                {
                    return Ok(payload);
                }
                self.pending_events.push((topic, payload));
            }
        }
        Err(format!(
            "timed out waiting for article.referred job {job_id}"
        ))
    }
}

fn make_raw_article(
    mid: &str,
    subject: &str,
    from: &str,
    refs: &str,
    body: &str,
) -> Vec<u8> {
    let mut s = format!(
        concat!(
            "From: {from}\r\n",
            "Subject: {subject}\r\n",
            "Date: Mon, 01 Jun 2026 12:00:00 +0000\r\n",
            "Message-ID: {mid}\r\n"
        ),
        from = from,
        subject = subject,
        mid = mid,
    );
    if !refs.is_empty() {
        s.push_str(&format!("References: {refs}\r\n"));
    }
    s.push_str(&format!("\r\n{body}\r\n"));
    s.into_bytes()
}

fn overview_row(
    group: &str,
    num: u32,
    subject: &str,
    from: &str,
    date: &str,
    mid: &str,
    refs: &str,
) -> Result<nnus_store::OverviewRow, String> {
    let line = format!(
        concat!(
            "{group}\t{num}\t{subject}\t{from}\t{date}\t{mid}\t",
            "{refs}\t200\t10\tXref: mock {group}:{num}"
        ),
        group = group,
        num = num,
        subject = subject,
        from = from,
        date = date,
        mid = mid,
        refs = refs,
    );
    parse_overview_tsv_line(&line)
        .ok_or_else(|| format!("bad overview line: {line}"))
}

fn window_aids_and_depths(
    cli: &mut IpcClient,
    view: u64,
    snap: u64,
) -> Result<Vec<(i64, i64)>, String> {
    let w = cli.call(
        "view.window",
        json!({
            "view": view,
            "snap": snap,
            "at": "first",
            "before": 0,
            "after": 100,
        }),
    )?;
    let rows = w["rows"]
        .as_array()
        .ok_or_else(|| "missing rows".to_owned())?;
    let mut out = Vec::new();
    for r in rows {
        let aid = r[0].as_i64().unwrap_or(0);
        let depth = r[1].as_i64().unwrap_or(0);
        out.push((aid, depth));
    }
    Ok(out)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refer_local_read_parent_and_fast_path() -> Result<(), String>
{
    let dir = temp_dir("local-parent")?;
    let db = dir.join("meta.sqlite");
    let sock = dir.join("nnusd.sock");

    let (gid, root_aid, child_aid) = {
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sid = w
            .ensure_server("nntp", "mock-srv", "{}")
            .map_err(|e| e.to_string())?;
        let rows = vec![
            overview_row(
                "comp.refer.local",
                1,
                "Root topic",
                "Alice <a@lab.test>",
                "Mon, 01 Jun 2026 10:00:00 +0000",
                "<root@lab.test>",
                "",
            )?,
            overview_row(
                "comp.refer.local",
                2,
                "Re: Root topic",
                "Bob <b@lab.test>",
                "Mon, 01 Jun 2026 11:00:00 +0000",
                "<child@lab.test>",
                "<root@lab.test>",
            )?,
        ];
        import_and_stitch_overviews(&w, sid, rows)
            .map_err(|e| e.to_string())?;
        let gid = w
            .ensure_group(sid, "comp.refer.local", 0)
            .map_err(|e| e.to_string())?;
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let root_aid = r
            .refer_article_by_mid("root@lab.test")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing root".to_owned())?
            .aid;
        let child_aid = r
            .refer_article_by_mid("child@lab.test")
            .map_err(|e| e.to_string())?
            .aid_or_err()?;
        drop(r);
        let _ = w
            .apply_marks(gid, vec![1], MarkOp::Read)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
        (gid.get(), root_aid, child_aid)
    };

    let _daemon = DaemonProc::start(&dir, &db, &sock)?;
    let mut cli = IpcClient::connect(&sock, "refer-local-1")?;

    let opened = cli.call(
        "view.open",
        json!({ "group": gid, "include_read": false }),
    )?;
    let view = opened["view"].as_u64().ok_or("missing view")?;
    let snap1 = opened["snap"].as_u64().ok_or("missing snap")?;
    let initial = window_aids_and_depths(&mut cli, view, snap1)?;
    assert_eq!(initial, vec![(child_aid, 0)]);

    let t0 = Instant::now();
    let res = cli.call(
        "article.refer",
        json!({
            "mode": "parent",
            "aid": child_aid,
            "depth": 1,
            "view": view,
        }),
    )?;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1e3;
    assert_eq!(res["done"], json!(true));
    assert!(res["job"].is_null());
    assert_eq!(res["target_aid"], json!(root_aid));
    let snap2 = res["snap"].as_u64().ok_or("missing snap2")?;
    assert!(snap2 > snap1);
    assert!(
        elapsed_ms < 50.0,
        "local parent refer took {elapsed_ms:.2} ms"
    );

    let after = window_aids_and_depths(&mut cli, view, snap2)?;
    assert_eq!(after, vec![(root_aid, 0), (child_aid, 1)]);

    // Second call hits snapshot without rebuilding.
    let res2 = cli.call(
        "article.refer",
        json!({
            "mode": "parent",
            "aid": child_aid,
            "depth": 1,
            "view": view,
        }),
    )?;
    assert_eq!(res2["done"], json!(true));
    assert_eq!(res2["snap"].as_u64(), Some(snap2));
    Ok(())
}

trait AidOrErr {
    fn aid_or_err(self) -> Result<i64, String>;
}

impl AidOrErr for Option<nnus_store::ReferArticleInfo> {
    fn aid_or_err(self) -> Result<i64, String> {
        self.map(|a| a.aid)
            .ok_or_else(|| "missing article row".to_owned())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refer_parent_depths_refs_override_thread_mid_and_cooldown()
-> Result<(), String> {
    let mut mock_state = MockNntpState {
        article_delay_ms: 40,
        ..MockNntpState::default()
    };
    mock_state.by_mid.insert(
        "<grand@lab.test>".to_owned(),
        make_raw_article(
            "<grand@lab.test>",
            "Grandparent root",
            "Alice <a@lab.test>",
            "",
            "Grandparent body.",
        ),
    );
    mock_state.by_mid.insert(
        "<parent@lab.test>".to_owned(),
        make_raw_article(
            "<parent@lab.test>",
            "Re: Grandparent root",
            "Bob <b@lab.test>",
            "<grand@lab.test>",
            "Parent body.",
        ),
    );
    mock_state.by_mid.insert(
        "<true-root@lab.test>".to_owned(),
        make_raw_article(
            "<true-root@lab.test>",
            "True root",
            "Carol <c@lab.test>",
            "",
            "True root body.",
        ),
    );
    mock_state.by_mid.insert(
        "<mid-prov@lab.test>".to_owned(),
        make_raw_article(
            "<mid-prov@lab.test>",
            "Re: True root",
            "Dave <d@lab.test>",
            "<true-root@lab.test>",
            "Authoritative parent is true-root, not wrong-root.",
        ),
    );
    mock_state.by_mid.insert(
        "<ext-only@lab.test>".to_owned(),
        make_raw_article(
            "<ext-only@lab.test>",
            "External lookup",
            "Eve <e@lab.test>",
            "",
            "Fetched via M-^.",
        ),
    );
    let mock = MockNntpServer::start(mock_state)
        .await
        .map_err(|e| e.to_string())?;
    let endpoint = mock.endpoint();

    let dir = temp_dir("remote-full")?;
    let db = dir.join("meta.sqlite");
    let sock = dir.join("nnusd.sock");

    let (gid_lab, child_a, child_prov, reply1_aid, reply2_aid) = {
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let srv_cfg = json!({ "endpoint": endpoint }).to_string();
        let sid = w
            .ensure_server("nntp", "mock-srv", &srv_cfg)
            .map_err(|e| e.to_string())?;
        let rows = vec![
            // Chain 1: child_a -> Sparse(parent) -> Sparse(grand)
            overview_row(
                "comp.refer.lab",
                10,
                "Re: Grandparent root",
                "ChildA <ca@lab.test>",
                "Mon, 01 Jun 2026 12:00:00 +0000",
                "<child-a@lab.test>",
                "<grand@lab.test> <parent@lab.test>",
            )?,
            // Chain 2: provisional parent override test.
            // child_prov links mid-prov provisionally.
            overview_row(
                "comp.refer.lab",
                11,
                "Re: Provisional",
                "ChildP <cp@lab.test>",
                "Mon, 01 Jun 2026 12:05:00 +0000",
                "<child-prov@lab.test>",
                "<wrong-root@lab.test> <mid-prov@lab.test>",
            )?,
            // Chain 3: cross-group thread across two groups.
            overview_row(
                "comp.refer.lab",
                12,
                "Thread root",
                "RootT <rt@lab.test>",
                "Mon, 01 Jun 2026 13:00:00 +0000",
                "<t-root@lab.test>",
                "",
            )?,
            overview_row(
                "comp.refer.lab",
                13,
                "Re: Thread root",
                "Rep1 <r1@lab.test>",
                "Mon, 01 Jun 2026 13:05:00 +0000",
                "<t-rep1@lab.test>",
                "<t-root@lab.test>",
            )?,
            overview_row(
                "comp.refer.other",
                1,
                "Re: Thread root (cross-group)",
                "Rep2 <r2@lab.test>",
                "Mon, 01 Jun 2026 13:10:00 +0000",
                "<t-rep2@lab.test>",
                "<t-root@lab.test>",
            )?,
        ];
        import_and_stitch_overviews(&w, sid, rows)
            .map_err(|e| e.to_string())?;
        let gid_lab = w
            .ensure_group(sid, "comp.refer.lab", 0)
            .map_err(|e| e.to_string())?;
        // Mark t-root read in comp.refer.lab so unread view hides it.
        let _ = w
            .apply_marks(gid_lab, vec![12], MarkOp::Read)
            .map_err(|e| e.to_string())?;

        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let child_a = r
            .refer_article_by_mid("child-a@lab.test")
            .map_err(|e| e.to_string())?
            .aid_or_err()?;
        let child_prov = r
            .refer_article_by_mid("child-prov@lab.test")
            .map_err(|e| e.to_string())?
            .aid_or_err()?;
        let reply1 = r
            .refer_article_by_mid("t-rep1@lab.test")
            .map_err(|e| e.to_string())?
            .aid_or_err()?;
        let reply2 = r
            .refer_article_by_mid("t-rep2@lab.test")
            .map_err(|e| e.to_string())?
            .aid_or_err()?;
        drop(r);
        w.shutdown().map_err(|e| e.to_string())?;
        (gid_lab.get(), child_a, child_prov, reply1, reply2)
    };

    let _daemon = DaemonProc::start(&dir, &db, &sock)?;
    let mut cli = IpcClient::connect(&sock, "refer-remote-1")?;
    let opened = cli.call(
        "view.open",
        json!({ "group": gid_lab, "include_read": false }),
    )?;
    let view = opened["view"].as_u64().ok_or("missing view")?;

    // 1. Negative depth `-2 ^` fetches ONLY `<grand@lab.test>`
    //    (skips `<parent@lab.test>`) without blocking `ping`.
    let r_neg = cli.call(
        "article.refer",
        json!({
            "mode": "parent",
            "aid": child_a,
            "depth": -2,
            "view": view,
        }),
    )?;
    assert_eq!(r_neg["done"], json!(false));
    let job_neg = r_neg["job"].as_u64().ok_or("missing job_neg")?;

    let t_ping = Instant::now();
    let _ = cli.call("ping", json!({}))?;
    assert!(
        t_ping.elapsed() < Duration::from_millis(30),
        "ping suffered HOL behind remote article.refer"
    );

    let ev_neg = cli.wait_referred_event(job_neg)?;
    assert!(ev_neg["error"].is_null());
    assert_eq!(ev_neg["referred"], json!(1));
    let grand_aid =
        ev_neg["target_aid"].as_i64().ok_or("missing grand_aid")?;
    {
        let cmds = mock.commands();
        assert!(cmds.iter().any(|c| c.contains("<grand@lab.test>")));
        assert!(
            !cmds.iter().any(|c| c.contains("<parent@lab.test>")),
            "negative depth -2 must not fetch intermediate parent"
        );
    }

    // 2. Positive depth `+2 ^` fetches `<parent@lab.test>` (hop 1)
    //    and reuses already-local `<grand@lab.test>` (hop 2), landing
    //    on `grand_aid`.
    let r_pos = cli.call(
        "article.refer",
        json!({
            "mode": "parent",
            "aid": child_a,
            "depth": 2,
            "view": view,
        }),
    )?;
    assert_eq!(r_pos["done"], json!(false));
    let job_pos = r_pos["job"].as_u64().ok_or("missing job_pos")?;
    let ev_pos = cli.wait_referred_event(job_pos)?;
    assert_eq!(ev_pos["referred"], json!(1));
    assert_eq!(ev_pos["target_aid"], json!(grand_aid));
    assert_eq!(ev_pos["aids"].as_array().map(Vec::len), Some(2));

    // 3. `A R` (`references`) upgrades `mid-prov`, overrides its
    //    `provisional_parent` from `wrong-root` to `true-root`, and
    //    marks `wrong-root` `remote_absent` (430).
    let r_refs = cli.call(
        "article.refer",
        json!({
            "mode": "references",
            "aid": child_prov,
            "view": view,
        }),
    )?;
    assert_eq!(r_refs["done"], json!(false));
    let job_refs =
        r_refs["job"].as_u64().ok_or("missing job_refs")?;
    let ev_refs = cli.wait_referred_event(job_refs)?;
    assert!(ev_refs["error"].is_null());
    assert_eq!(ev_refs["referred"], json!(1));
    assert_eq!(ev_refs["marked_absent"], json!(1));
    {
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let mid_info = r
            .refer_article_by_mid("mid-prov@lab.test")
            .map_err(|e| e.to_string())?
            .ok_or("missing mid-prov")?;
        let true_root = r
            .refer_article_by_mid("true-root@lab.test")
            .map_err(|e| e.to_string())?
            .ok_or("missing true-root")?;
        let wrong_root = r
            .refer_article_by_mid("wrong-root@lab.test")
            .map_err(|e| e.to_string())?
            .ok_or("missing wrong-root")?;
        assert_eq!(mid_info.parent, Some(true_root.aid));
        assert_ne!(wrong_root.xflags & XFLAG_REMOTE_ABSENT, 0);
        let (tf, inv_ok): (i64, bool) = r
            .with_conn(|c| {
                let tf: i64 = c.query_row(
                    "SELECT thread_flags FROM article WHERE id = ?1",
                    [mid_info.aid],
                    |row| row.get(0),
                )?;
                let inv =
                    verify_thread_invariants(c).map_err(|e| {
                        nnus_store::StoreError::InvalidInput(
                            e.to_string(),
                        )
                    })?;
                Ok((tf, inv.ok))
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(tf & THREAD_FLAG_PROVISIONAL_PARENT, 0);
        assert!(inv_ok, "thread invariants must hold after override");
    }

    // 4. `A T` (`thread`) group-scoped vs `server_wide` + `limit`.
    let r_t_grp = cli.call(
        "article.refer",
        json!({
            "mode": "thread",
            "aid": reply1_aid,
            "server_wide": false,
            "view": view,
        }),
    )?;
    assert_eq!(r_t_grp["done"], json!(true));
    let grp_aids: Vec<i64> = r_t_grp["aids"]
        .as_array()
        .ok_or("missing aids")?
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    assert!(grp_aids.contains(&reply1_aid));
    assert!(
        !grp_aids.contains(&reply2_aid),
        "default A T must stay group-scoped"
    );

    let r_t_srv = cli.call(
        "article.refer",
        json!({
            "mode": "thread",
            "aid": reply1_aid,
            "server_wide": true,
            "view": view,
        }),
    )?;
    assert_eq!(r_t_srv["done"], json!(true));
    let srv_aids: Vec<i64> = r_t_srv["aids"]
        .as_array()
        .ok_or("missing srv aids")?
        .iter()
        .filter_map(Value::as_i64)
        .collect();
    assert!(
        srv_aids.contains(&reply2_aid),
        "server_wide A T must pull cross-group reply"
    );
    let snap_srv =
        r_t_srv["snap"].as_u64().ok_or("missing snap_srv")?;
    let rows_srv = window_aids_and_depths(&mut cli, view, snap_srv)?;
    assert!(
        rows_srv.iter().any(|&(a, d)| a == reply2_aid && d == 1),
        "cross-group reply must appear indented under thread root"
    );

    // Truncation when `limit` is smaller than thread size.
    let r_t_lim = cli.call(
        "article.refer",
        json!({
            "mode": "thread",
            "aid": reply1_aid,
            "server_wide": true,
            "limit": 2,
            "view": view,
        }),
    )?;
    assert_eq!(r_t_lim["truncated"], json!(true));
    assert_eq!(r_t_lim["aids"].as_array().map(Vec::len), Some(2));

    // 5. `M-^` (`mid`) fetches unknown article and enforces 30-day
    //    `430` cooldown on missing articles.
    let r_mid = cli.call(
        "article.refer",
        json!({
            "mode": "mid",
            "mid": "<ext-only@lab.test>",
            "view": view,
        }),
    )?;
    assert_eq!(r_mid["done"], json!(false));
    let job_mid = r_mid["job"].as_u64().ok_or("missing job_mid")?;
    let ev_mid = cli.wait_referred_event(job_mid)?;
    assert_eq!(ev_mid["referred"], json!(1));
    let ext_aid =
        ev_mid["target_aid"].as_i64().ok_or("missing ext_aid")?;
    let snap_mid =
        ev_mid["snap"].as_u64().ok_or("missing snap_mid")?;
    let rows_mid = window_aids_and_depths(&mut cli, view, snap_mid)?;
    assert!(rows_mid.iter().any(|&(a, _)| a == ext_aid));

    // Missing 430 article -> marks absent -> 2nd call hits 30d
    // cooldown with ZERO NNTP traffic.
    let r_430_a = cli.call(
        "article.refer",
        json!({
            "mode": "mid",
            "mid": "<missing-430@lab.test>",
            "view": view,
        }),
    )?;
    assert_eq!(r_430_a["done"], json!(false));
    let job_430 = r_430_a["job"].as_u64().ok_or("missing job_430")?;
    let ev_430 = cli.wait_referred_event(job_430)?;
    assert_eq!(ev_430["marked_absent"], json!(1));
    assert_eq!(ev_430["remote_absent"], json!(true));
    assert!(ev_430["target_aid"].is_null());

    let cmds_before = mock.commands().len();
    let r_430_b = cli.call(
        "article.refer",
        json!({
            "mode": "mid",
            "mid": "<missing-430@lab.test>",
            "view": view,
        }),
    )?;
    assert_eq!(r_430_b["done"], json!(true));
    assert!(r_430_b["job"].is_null());
    assert_eq!(r_430_b["remote_absent"], json!(true));
    assert_eq!(r_430_b["skipped_cooldown"], json!(1));
    let cmds_after = mock.commands().len();
    assert_eq!(
        cmds_before, cmds_after,
        "430 cooldown must prevent repeat NNTP ARTICLE calls"
    );

    drop(mock);
    Ok(())
}
