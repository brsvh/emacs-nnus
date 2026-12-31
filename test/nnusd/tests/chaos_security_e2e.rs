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

//! Chaos, HOL isolation, malformed-IPC fuzz, zero-`/tmp` fallback,
//! `RUST_LOG=trace` secret redaction, and RSS/FD convergence tests.

use std::collections::BTreeSet;
use std::env;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use nnus_proto::{FrameKind, RawFrame};
use nnus_test_support::daemon_guard::{DaemonGuard, make_temp_dir};
use nnus_test_support::harness::find_bin;
use nnus_test_support::mock_tls_nntp::{
    MockTlsMode, MockTlsNntpServer, MockTlsState,
};

fn run_ctl_json(
    nnusctl: &Path,
    sock: &Path,
    args: &[&str],
    state_dir: &Path,
    runtime_dir: Option<&Path>,
) -> Result<serde_json::Value, String> {
    let mut cmd = Command::new(nnusctl);
    cmd.args(args)
        .arg("--socket")
        .arg(sock)
        .arg("--json")
        .env("XDG_CONFIG_HOME", state_dir)
        .env("XDG_DATA_HOME", state_dir)
        .env("XDG_STATE_HOME", state_dir)
        .env("XDG_CACHE_HOME", state_dir);
    if let Some(rt) = runtime_dir {
        cmd.env("XDG_RUNTIME_DIR", rt);
    } else {
        cmd.env_remove("XDG_RUNTIME_DIR");
    }
    let out = cmd.output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "nnusctl {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
}

fn spawn_raw_daemon(
    nnusd: &Path,
    sock: &Path,
    db: &Path,
    cfg: Option<&Path>,
    state_dir: &Path,
    runtime_dir: Option<&Path>,
    log_path: Option<&Path>,
) -> Result<Child, String> {
    let mut cmd = Command::new(nnusd);
    cmd.arg("--foreground")
        .arg("--socket")
        .arg(sock)
        .arg("--db")
        .arg(db)
        .env("XDG_CONFIG_HOME", state_dir)
        .env("XDG_DATA_HOME", state_dir)
        .env("XDG_STATE_HOME", state_dir)
        .env("XDG_CACHE_HOME", state_dir);
    if let Some(c) = cfg {
        cmd.arg("--config").arg(c);
    }
    if let Some(rt) = runtime_dir {
        cmd.env("XDG_RUNTIME_DIR", rt);
    } else {
        cmd.env_remove("XDG_RUNTIME_DIR");
    }
    if let Some(lp) = log_path {
        let out_f = File::create(lp).map_err(|e| e.to_string())?;
        let err_f = out_f.try_clone().map_err(|e| e.to_string())?;
        cmd.env("RUST_LOG", "trace")
            .stdout(Stdio::from(out_f))
            .stderr(Stdio::from(err_f));
    } else {
        cmd.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(st) =
            child.try_wait().map_err(|e| e.to_string())?
        {
            return Err(format!("nnusd exited early: {st}"));
        }
        if UnixStream::connect(sock).is_ok() {
            return Ok(child);
        }
        thread::sleep(Duration::from_millis(15));
    }
    let _ = child.kill();
    let _ = child.wait();
    Err(format!("timed out waiting for {}", sock.display()))
}

fn connect_hello(sock: &Path) -> Result<UnixStream, String> {
    let mut stream =
        UnixStream::connect(sock).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    let resp = send_rpc_on_stream(
        &mut stream,
        0,
        "hello",
        serde_json::json!({
            "proto": 1,
            "client": "chaos-e2e",
            "session": "chaos-sess"
        }),
    )?;
    if resp.get("e").is_some() {
        return Err(format!("hello failed: {resp}"));
    }
    Ok(stream)
}

fn send_rpc_on_stream(
    stream: &mut UnixStream,
    id: u64,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    let body = serde_json::json!({
        "i": id,
        "m": method,
        "p": params,
    });
    let frame =
        RawFrame::from_json(FrameKind::Request, &body, Vec::new())
            .map_err(|e| e.to_string())?;
    frame.write_to(stream).map_err(|e| e.to_string())?;
    loop {
        let resp = RawFrame::read_from(stream)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "unexpected EOF on UDS".to_owned())?;
        if resp.kind == FrameKind::Event {
            continue;
        }
        return serde_json::from_slice(&resp.json)
            .map_err(|e| e.to_string());
    }
}

fn seed_maildir_messages(
    dir: &Path,
    count: usize,
) -> Result<(), String> {
    let cur = dir.join("INBOX").join("cur");
    let new = dir.join("INBOX").join("new");
    let tmp = dir.join("INBOX").join("tmp");
    fs::create_dir_all(&cur).map_err(|e| e.to_string())?;
    fs::create_dir_all(&new).map_err(|e| e.to_string())?;
    fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    for i in 1..=count {
        let fname = format!("17670000{i:02}.M{i}P1.host,U={i}:2,");
        let body = format!(
            concat!(
                "From: Alice <alice@chaos.test>\r\n",
                "To: Team <team@chaos.test>\r\n",
                "Subject: Chaos Test 中文主题 #{i}\r\n",
                "Date: Thu, 01 Jan 2026 00:{min:02}:00 +0000\r\n",
                "Message-ID: <chaos-{i}@chaos.test>\r\n",
                "Content-Type: text/plain; charset=UTF-8\r\n",
                "\r\n",
                "Chaos body {i} with searchable token ",
                "chaosneedle{i} and CJK 检索词.\r\n"
            ),
            i = i,
            min = i % 60
        );
        fs::write(cur.join(fname), body)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn verify_store_and_pack(
    nnusctl: &Path,
    db: &Path,
    state_dir: &Path,
) -> Result<(), String> {
    let db_out = Command::new(nnusctl)
        .args(["db", "verify", "--db"])
        .arg(db)
        .arg("--json")
        .env("XDG_CONFIG_HOME", state_dir)
        .env("XDG_DATA_HOME", state_dir)
        .env("XDG_STATE_HOME", state_dir)
        .env("XDG_CACHE_HOME", state_dir)
        .output()
        .map_err(|e| e.to_string())?;
    if !db_out.status.success() {
        return Err(format!(
            "db verify failed: {}",
            String::from_utf8_lossy(&db_out.stderr)
        ));
    }
    let pk_out = Command::new(nnusctl)
        .args(["pack", "fsck", "--json"])
        .env("XDG_CONFIG_HOME", state_dir)
        .env("XDG_DATA_HOME", state_dir)
        .env("XDG_STATE_HOME", state_dir)
        .env("XDG_CACHE_HOME", state_dir)
        .output()
        .map_err(|e| e.to_string())?;
    if !pk_out.status.success() {
        return Err(format!(
            "pack fsck failed: {}",
            String::from_utf8_lossy(&pk_out.stderr)
        ));
    }
    Ok(())
}

fn subscribe_and_sync_inbox(
    stream: &mut UnixStream,
    next_id: &mut u64,
) -> Result<i64, String> {
    let sid = *next_id;
    *next_id += 1;
    let sub = send_rpc_on_stream(
        stream,
        sid,
        "group.subscribe",
        serde_json::json!({
            "server": "chaos-md",
            "names": ["INBOX"],
            "level": 3
        }),
    )?;
    let gid = sub["r"]["rows"][0][0]
        .as_i64()
        .ok_or_else(|| format!("missing INBOX gid: {sub}"))?;
    let jid = *next_id;
    *next_id += 1;
    let sync = send_rpc_on_stream(
        stream,
        jid,
        "sync.now",
        serde_json::json!({"groups": [gid]}),
    )?;
    if sync.get("e").is_some() {
        return Err(format!("sync.now error: {sync}"));
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let vid_req = *next_id;
        *next_id += 1;
        let v = send_rpc_on_stream(
            stream,
            vid_req,
            "view.open",
            serde_json::json!({"group_id": gid}),
        )?;
        if v["r"]["total"].as_u64().unwrap_or(0) >= 12 {
            if let Some(vid) = v["r"]["view"].as_u64() {
                let cid = *next_id;
                *next_id += 1;
                let _ = send_rpc_on_stream(
                    stream,
                    cid,
                    "view.close",
                    serde_json::json!({"view": vid}),
                );
            }
            return Ok(gid);
        }
        thread::sleep(Duration::from_millis(40));
    }
    Err("timed out waiting for Maildir INBOX sync".to_owned())
}

#[test]
fn four_layer_sigkill_chaos_preserves_pack_sqlite_stage_and_search()
-> Result<(), String> {
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    let root = make_temp_dir(&env::temp_dir(), "chaos4")?;
    let rt_base = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .unwrap_or_else(|| root.clone());
    let rt_dir = make_temp_dir(&rt_base, "chaos-rt")?;
    let sock = rt_dir.join("n.sock");
    let db = root.join("meta.sqlite");
    let cfg = root.join("config.toml");
    let md_dir = root.join("maildir");
    seed_maildir_messages(&md_dir, 12)?;

    fs::write(
        &cfg,
        format!(
            concat!(
                "[servers.chaos-md]\n",
                "kind = \"maildir\"\n",
                "path = {:?}\n",
                "body_storage = \"maildir\"\n"
            ),
            md_dir.to_string_lossy()
        ),
    )
    .map_err(|e| e.to_string())?;

    // Layer 1: Sync + persist (.nnpk write) -> SIGKILL -> restart.
    let mut d1 = spawn_raw_daemon(
        &nnusd,
        &sock,
        &db,
        Some(&cfg),
        &root,
        Some(&rt_dir),
        None,
    )?;
    let mut s1 = connect_hello(&sock)?;
    let mut rid = 1u64;
    let _gid = subscribe_and_sync_inbox(&mut s1, &mut rid)?;
    let _ = send_rpc_on_stream(
        &mut s1,
        rid,
        "article.persist",
        serde_json::json!({"article_ids": [1, 2, 3], "sync": true}),
    )?;
    drop(s1);
    let _ = d1.kill();
    let _ = d1.wait();

    // Layer 2: SQLite WAL marks.apply -> SIGKILL -> restart.
    let mut d2 = spawn_raw_daemon(
        &nnusd,
        &sock,
        &db,
        Some(&cfg),
        &root,
        Some(&rt_dir),
        None,
    )?;
    let mut s2 = connect_hello(&sock)?;
    let _ = send_rpc_on_stream(
        &mut s2,
        2,
        "marks.apply",
        serde_json::json!({"aids": [1, 2], "set": ["ticked"]}),
    )?;
    drop(s2);
    let _ = d2.kill();
    let _ = d2.wait();

    // Layer 3: Stage write -> SIGKILL -> restart sweeps stale stage.
    let mut d3 = spawn_raw_daemon(
        &nnusd,
        &sock,
        &db,
        Some(&cfg),
        &root,
        Some(&rt_dir),
        None,
    )?;
    let _ = run_ctl_json(
        &nnusctl,
        &sock,
        &["ping", "--bytes", "40960"],
        &root,
        Some(&rt_dir),
    )?;
    let _ = d3.kill();
    let _ = d3.wait();

    // Layer 4: Tantivy search query -> SIGKILL -> clean reboot.
    let mut d4 = spawn_raw_daemon(
        &nnusd,
        &sock,
        &db,
        Some(&cfg),
        &root,
        Some(&rt_dir),
        None,
    )?;
    let mut s4 = connect_hello(&sock)?;
    let _ = send_rpc_on_stream(
        &mut s4,
        4,
        "search.query",
        serde_json::json!({
            "q": "body:chaosneedle5",
            "scope": "all"
        }),
    )?;
    drop(s4);
    let _ = d4.kill();
    let _ = d4.wait();

    // Final restart: all 4 storage layers must verify cleanly.
    let mut d5 = spawn_raw_daemon(
        &nnusd,
        &sock,
        &db,
        Some(&cfg),
        &root,
        Some(&rt_dir),
        None,
    )?;
    let mut s5 = connect_hello(&sock)?;
    let st = send_rpc_on_stream(
        &mut s5,
        5,
        "stage.stats",
        serde_json::json!({}),
    )?;
    assert_eq!(
        st["r"]["files"].as_u64().unwrap_or(0),
        0,
        "stale stage files must be swept: {st}"
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut hits = 0u64;
    let mut qid = 6u64;
    while Instant::now() < deadline {
        let srch = send_rpc_on_stream(
            &mut s5,
            qid,
            "search.query",
            serde_json::json!({
                "q": "body:chaosneedle7",
                "scope": "all"
            }),
        )?;
        qid += 1;
        hits = srch["r"]["total"].as_u64().unwrap_or(0);
        if hits >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        hits >= 1,
        "search index must survive 4-layer SIGKILL chaos"
    );
    drop(s5);
    let _ = d5.kill();
    let _ = d5.wait();

    verify_store_and_pack(&nnusctl, &db, &root)?;
    let _ = fs::remove_dir_all(&rt_dir);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn uds_hol_p99_and_slow_server_parallel_isolation()
-> Result<(), String> {
    use tokio::net::TcpListener;

    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let root = make_temp_dir(&env::temp_dir(), "hol-p99")?;
    let sock = root.join("n.sock");
    let db = root.join("meta.sqlite");
    let cfg = root.join("config.toml");

    // Stalled server: accepts TCP and never sends NNTP banner.
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let port =
        listener.local_addr().map_err(|e| e.to_string())?.port();
    let stall_task = tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((conn, _)) = listener.accept().await {
            held.push(conn);
        }
    });

    fs::write(
        &cfg,
        format!(
            concat!(
                "[general]\n",
                "io_timeout_secs = 5\n",
                "[servers.stalled]\n",
                "kind = \"nntp\"\n",
                "host = \"127.0.0.1\"\n",
                "port = {port}\n",
                "tls = \"none\"\n",
                "read_only = true\n"
            ),
            port = port
        ),
    )
    .map_err(|e| e.to_string())?;

    let _daemon = DaemonGuard::spawn_with_config(
        &nnusd,
        &sock,
        Some(&db),
        Some(&cfg),
        None,
        &root,
        root.clone(),
    )?;

    let mut stream = connect_hello(&sock)?;
    // Kick off slow remote sync in the background.
    let _ = send_rpc_on_stream(
        &mut stream,
        1,
        "sync.now",
        serde_json::json!({"groups": "all"}),
    )?;

    // Measure 100 rapid fast-path pings while stalled server hangs.
    let mut latencies_ms = Vec::with_capacity(100);
    for i in 2..=101u64 {
        let t0 = Instant::now();
        let resp = send_rpc_on_stream(
            &mut stream,
            i,
            "ping",
            serde_json::json!({"bytes": 64, "mode": "inband"}),
        )?;
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(resp["r"]["ok"], true);
        latencies_ms.push(elapsed);
    }
    latencies_ms.sort_by(|a, b| a.total_cmp(b));
    let p99 = latencies_ms[98];
    assert!(
        p99 <= 10.0,
        "UDS fast-path P99 under slow server was {p99:.2}ms (> 10ms)"
    );
    stall_task.abort();
    Ok(())
}

#[test]
fn malformed_ipc_frame_fuzz_keeps_daemon_healthy()
-> Result<(), String> {
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let root = make_temp_dir(&env::temp_dir(), "fuzz-ipc")?;
    let sock = root.join("n.sock");
    let _daemon =
        DaemonGuard::spawn(&nnusd, &sock, None, &root, root.clone())?;

    let bad_payloads: &[&[u8]] = &[
        b"NNU",
        b"XXXX\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        b"NNUS\x99\x01\x00\x00\x00\x00\x00\x00\x00\x02\x00\x00{}",
        b"NNUS\x01\x01\x00\x00\xff\xff\xff\xff\x00\x00\x00\x00\x00",
        concat!(
            "NNUS\x01\x01\x00\x00\x00\x00\x00\x05",
            "\x00\x00\x00\x00\x00\x00bad{!"
        )
        .as_bytes(),
        concat!(
            "NNUS\x01\x01\x00\x00\x00\x00\x00\x40",
            "\x00\x00\x00\x00\x00\x00{\"trunc\":"
        )
        .as_bytes(),
    ];
    for payload in bad_payloads {
        let mut s =
            UnixStream::connect(&sock).map_err(|e| e.to_string())?;
        let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
        let _ = s.write_all(payload);
        let _ = s.shutdown(std::net::Shutdown::Write);
        let mut sink = [0u8; 256];
        let _ = s.read(&mut sink);
    }

    // Valid connection with unknown RPC returns structured error,
    // followed by clean ping success on the same daemon.
    let mut good = connect_hello(&sock)?;
    let bad_m = send_rpc_on_stream(
        &mut good,
        10,
        "nonexistent.method",
        serde_json::json!({}),
    )?;
    assert!(bad_m.get("e").is_some(), "expected error: {bad_m}");
    let ok = send_rpc_on_stream(
        &mut good,
        11,
        "ping",
        serde_json::json!({"bytes": 32, "mode": "inband"}),
    )?;
    assert_eq!(ok["r"]["ok"], true);
    Ok(())
}

#[test]
fn unset_xdg_runtime_dir_uses_inband_blob_with_zero_tmp_stage()
-> Result<(), String> {
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    let root = make_temp_dir(&env::temp_dir(), "no-rt")?;
    let sock = root.join("n.sock");
    let before: BTreeSet<String> = fs::read_dir("/tmp")
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.contains("nnus") && n.contains("stage"))
        .collect();

    let _daemon =
        DaemonGuard::spawn(&nnusd, &sock, None, &root, root.clone())?;

    let res = run_ctl_json(
        &nnusctl,
        &sock,
        &["ping", "--bytes", "131072"],
        &root,
        None,
    )?;
    assert_eq!(res["ok"], true);
    assert_eq!(res["mode"], "inband");
    assert_eq!(res["stage_enabled"], false);
    assert!(res["stage_dir"].is_null());

    let after: BTreeSet<String> = fs::read_dir("/tmp")
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|n| n.contains("nnus") && n.contains("stage"))
        .collect();
    assert_eq!(
        before, after,
        "unset XDG_RUNTIME_DIR must never create /tmp stage entries"
    );
    Ok(())
}

#[tokio::test]
async fn rust_log_trace_redacts_secrets_and_auth_credentials()
-> Result<(), String> {
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };

    let secret = "NnusAuditSecret7719!";
    let mock = MockTlsNntpServer::start(MockTlsState {
        tls_mode: MockTlsMode::Plain,
        expected_auth: Some((
            "audit-user".to_owned(),
            secret.to_owned(),
        )),
        require_auth: true,
        ..MockTlsState::default()
    })
    .await
    .map_err(|e| e.to_string())?;
    let ep = mock.endpoint();
    let port: u16 = ep
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse().ok())
        .ok_or_else(|| format!("bad mock endpoint: {ep}"))?;

    let root = make_temp_dir(&env::temp_dir(), "trace-redact")?;
    let sock = root.join("n.sock");
    let db = root.join("meta.sqlite");
    let cfg = root.join("config.toml");
    let log_file = root.join("trace.log");

    fs::write(
        &cfg,
        format!(
            concat!(
                "[servers.trace-auth]\n",
                "kind = \"nntp\"\n",
                "host = \"127.0.0.1\"\n",
                "port = {port}\n",
                "tls = \"none\"\n",
                "read_only = true\n",
                "allow_insecure_auth = true\n",
                "[servers.trace-auth.auth]\n",
                "provider = \"command\"\n",
                "argv = [\"echo\", \"{secret}\"]\n",
                "username = \"audit-user\"\n",
                "mode = \"proactive\"\n"
            ),
            port = port,
            secret = secret
        ),
    )
    .map_err(|e| e.to_string())?;

    let mut child = spawn_raw_daemon(
        &nnusd,
        &sock,
        &db,
        Some(&cfg),
        &root,
        None,
        Some(&log_file),
    )?;
    let mut s = connect_hello(&sock)?;
    let srvs = send_rpc_on_stream(
        &mut s,
        1,
        "server.list",
        serde_json::json!({}),
    )?;
    let sid = srvs["r"]["rows"]
        .as_array()
        .and_then(|rows| {
            rows.iter().find(|r| r[2].as_str() == Some("trace-auth"))
        })
        .and_then(|r| r[0].as_i64())
        .ok_or_else(|| {
            format!("missing trace-auth server: {srvs}")
        })?;
    let _ = send_rpc_on_stream(
        &mut s,
        2,
        "server.browse",
        serde_json::json!({"server_id": sid, "refresh": true}),
    )?;
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let snap = mock.snapshot();
        if snap.total_connections >= 1
            && snap
                .received_commands
                .iter()
                .any(|c| c.starts_with("AUTHINFO"))
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    drop(s);
    let _ = child.kill();
    let _ = child.wait();

    let snap = mock.snapshot();
    assert!(
        snap.total_connections >= 1,
        "expected authenticated connection to mock NNTP"
    );
    let trace_txt =
        fs::read_to_string(&log_file).map_err(|e| e.to_string())?;
    assert!(
        !trace_txt.contains(secret),
        "RUST_LOG=trace leaked plaintext credential!"
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

fn read_fd_and_rss_kib(pid: u32) -> Result<(usize, u64), String> {
    let fds = fs::read_dir(format!("/proc/{pid}/fd"))
        .map_err(|e| e.to_string())?
        .count();
    let status = fs::read_to_string(format!("/proc/{pid}/status"))
        .map_err(|e| e.to_string())?;
    let rss = status
        .lines()
        .find_map(|ln| {
            ln.strip_prefix("VmRSS:")
                .and_then(|rest| rest.split_whitespace().next())
                .and_then(|n| n.parse::<u64>().ok())
        })
        .unwrap_or(0);
    Ok((fds, rss))
}

#[test]
fn rss_and_fd_count_converge_under_repeated_rpc_load()
-> Result<(), String> {
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let root = make_temp_dir(&env::temp_dir(), "rss-fd")?;
    let sock = root.join("n.sock");
    let db = root.join("meta.sqlite");
    let mut child = spawn_raw_daemon(
        &nnusd, &sock, &db, None, &root, None, None,
    )?;
    let pid = child.id();

    let mut stream = connect_hello(&sock)?;
    for i in 1..=20u64 {
        let _ = send_rpc_on_stream(
            &mut stream,
            i,
            "ping",
            serde_json::json!({"bytes": 512, "mode": "inband"}),
        )?;
    }
    let (fd_before, rss_before) = read_fd_and_rss_kib(pid)?;

    for i in 21..=220u64 {
        let method = match i % 4 {
            0 => "ping",
            1 => "group.list",
            2 => "server.list",
            _ => "stage.stats",
        };
        let params = if method == "ping" {
            serde_json::json!({"bytes": 1024, "mode": "inband"})
        } else {
            serde_json::json!({})
        };
        let _ = send_rpc_on_stream(&mut stream, i, method, params)?;
    }
    drop(stream);
    thread::sleep(Duration::from_millis(50));
    let (fd_after, rss_after) = read_fd_and_rss_kib(pid)?;
    let _ = child.kill();
    let _ = child.wait();
    let _ = fs::remove_dir_all(&root);

    let fd_delta = fd_after.saturating_sub(fd_before);
    let rss_delta = rss_after.saturating_sub(rss_before);
    assert!(
        fd_delta <= 4,
        "FD leak: before={fd_before} after={fd_after}"
    );
    assert!(
        rss_delta <= 32_768,
        "RSS spike: before={rss_before}KiB after={rss_after}KiB"
    );
    Ok(())
}
