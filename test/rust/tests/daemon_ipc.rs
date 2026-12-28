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

//! Integration and fault-injection tests for `nnusd`/`nnusctl` IPC.

use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nnus_proto::{FrameKind, RawFrame};
use nnus_testkit::harness::find_bin;

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn make_temp_dir(
    base: &Path,
    label: &str,
) -> Result<PathBuf, String> {
    let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = base.join(format!(
        "nnus-ipc-{label}-{}-{seq}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| e.to_string())?;
    Ok(dir)
}

struct DaemonGuard {
    child: Child,
    cleanup_dir: PathBuf,
}

impl DaemonGuard {
    fn spawn(
        nnusd: &Path,
        sock: &Path,
        runtime_dir: Option<&Path>,
        state_dir: &Path,
        cleanup_dir: PathBuf,
    ) -> Result<Self, String> {
        Self::spawn_with_db(
            nnusd,
            sock,
            None,
            runtime_dir,
            state_dir,
            cleanup_dir,
        )
    }

    fn spawn_with_db(
        nnusd: &Path,
        sock: &Path,
        db: Option<&Path>,
        runtime_dir: Option<&Path>,
        state_dir: &Path,
        cleanup_dir: PathBuf,
    ) -> Result<Self, String> {
        Self::spawn_with_config(
            nnusd,
            sock,
            db,
            None,
            runtime_dir,
            state_dir,
            cleanup_dir,
        )
    }

    fn spawn_with_config(
        nnusd: &Path,
        sock: &Path,
        db: Option<&Path>,
        config: Option<&Path>,
        runtime_dir: Option<&Path>,
        state_dir: &Path,
        cleanup_dir: PathBuf,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(nnusd);
        cmd.arg("--foreground").arg("--socket").arg(sock);
        if let Some(db_path) = db {
            cmd.arg("--db").arg(db_path);
        }
        if let Some(cfg_path) = config {
            cmd.arg("--config").arg(cfg_path);
        }
        cmd.env("XDG_STATE_HOME", state_dir)
            .env("XDG_CONFIG_HOME", state_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        match runtime_dir {
            Some(rt) => {
                cmd.env("XDG_RUNTIME_DIR", rt);
            }
            None => {
                cmd.env_remove("XDG_RUNTIME_DIR");
            }
        }
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;

        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if sock.exists() && UnixStream::connect(sock).is_ok() {
                return Ok(Self { child, cleanup_dir });
            }
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!(
                    "nnusd exited early with {status}"
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = child.kill();
        let _ = child.wait();
        Err(format!("timed out waiting for {}", sock.display()))
    }

    fn stop_gracefully(&mut self) -> Result<i32, String> {
        #[cfg(unix)]
        {
            let pid = i32::try_from(self.child.id())
                .map_err(|e| e.to_string())?;
            #[expect(
                unsafe_code,
                reason = "Send SIGTERM to test child process"
            )]
            let _ = unsafe {
                // SAFETY: `pid` is the live child process owned by
                // this test harness.
                libc::kill(pid, libc::SIGTERM)
            };
        }
        let status = self.child.wait().map_err(|e| e.to_string())?;
        Ok(status.code().unwrap_or(-1))
    }
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = fs::remove_dir_all(&self.cleanup_dir);
    }
}

#[test]
fn ping_inband_stage_degrade_and_flock_work_end_to_end()
-> Result<(), String> {
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    // 1. Degraded mode: XDG_RUNTIME_DIR unset -> 40 KiB goes inband.
    let degraded_root = make_temp_dir(&env::temp_dir(), "degraded")?;
    let degraded_sock = degraded_root.join("nnusd.sock");
    let mut daemon = DaemonGuard::spawn(
        &nnusd,
        &degraded_sock,
        None,
        &degraded_root,
        degraded_root.clone(),
    )?;

    let mode = fs::metadata(&degraded_sock)
        .map_err(|e| e.to_string())?
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "socket permissions must be 0600");

    let out = Command::new(&nnusctl)
        .args(["ping", "--bytes", "40960", "--json", "--socket"])
        .arg(&degraded_sock)
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        out.status.success(),
        "degraded ping failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stderr.is_empty());
    let val: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(val["ok"], true);
    assert_eq!(val["bytes"], 40960);
    assert_eq!(val["mode"], "inband");
    assert_eq!(val["stage_enabled"], false);
    assert!(val["stage_dir"].is_null());

    // Requesting --stage when staging is disabled must fail.
    let stage_err = Command::new(&nnusctl)
        .args(["ping", "--bytes", "64", "--stage", "--socket"])
        .arg(&degraded_sock)
        .env_remove("XDG_RUNTIME_DIR")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(!stage_err.status.success());

    // Duplicate nnusd instance on the same lock file must fail.
    let dup = Command::new(&nnusd)
        .arg("--foreground")
        .arg("--socket")
        .arg(&degraded_sock)
        .env_remove("XDG_RUNTIME_DIR")
        .env("XDG_STATE_HOME", &degraded_root)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        !dup.status.success(),
        "second nnusd instance must be rejected by flock"
    );

    // Oversized JSON (> 4 MiB) and blob (> 64 MiB) headers must be
    // rejected immediately without sending any payload bytes.
    for hdr in [
        b"0040000100000000q\n",
        b"0000000204000001q\n",
        b"zzzzzzzzzzzzzzzzq\n",
    ] {
        let mut s = UnixStream::connect(&degraded_sock)
            .map_err(|e| e.to_string())?;
        let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
        s.write_all(hdr).map_err(|e| e.to_string())?;
        s.flush().map_err(|e| e.to_string())?;
        let reply = RawFrame::read_from(&mut s);
        if let Ok(Some(frame)) = reply {
            assert_eq!(frame.kind, FrameKind::Error);
        }
    }

    // Graceful SIGTERM cleans up socket and pidfile.
    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);
    assert!(!degraded_sock.exists(), "socket removed on SIGTERM");
    assert!(
        !degraded_root.join("nnusd.pid").exists(),
        "pidfile removed on SIGTERM"
    );

    // 2. Real tmpfs stage/ mode when XDG_RUNTIME_DIR is available.
    if let Ok(host_rt) = env::var("XDG_RUNTIME_DIR")
        && !host_rt.is_empty()
        && Path::new(&host_rt).is_dir()
    {
        let rt_sandbox =
            make_temp_dir(Path::new(&host_rt), "tmpfs-rt")?;
        let stage_sock = rt_sandbox.join("nnus").join("nnusd.sock");
        let mut stage_daemon = DaemonGuard::spawn(
            &nnusd,
            &stage_sock,
            Some(&rt_sandbox),
            &rt_sandbox,
            rt_sandbox.clone(),
        )?;

        let out = Command::new(&nnusctl)
            .args(["ping", "--bytes", "40960", "--json", "--socket"])
            .arg(&stage_sock)
            .env("XDG_RUNTIME_DIR", &rt_sandbox)
            .output()
            .map_err(|e| e.to_string())?;
        assert!(
            out.status.success(),
            "stage ping failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let val: serde_json::Value =
            serde_json::from_slice(&out.stdout)
                .map_err(|e| e.to_string())?;
        assert_eq!(val["ok"], true);
        assert_eq!(val["bytes"], 40960);
        if val["stage_enabled"] == true {
            assert_eq!(val["mode"], "stage");
            if let Some(stage_dir) = val["stage_dir"].as_str() {
                // Allow brief async Drop cleanup after disconnect.
                let deadline =
                    Instant::now() + Duration::from_secs(2);
                while Path::new(stage_dir).exists()
                    && Instant::now() < deadline
                {
                    thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    !Path::new(stage_dir).exists(),
                    "session stage dir {stage_dir} not cleaned up"
                );
            }
        }

        let code = stage_daemon.stop_gracefully()?;
        assert_eq!(code, 0);
    }

    Ok(())
}

#[test]
fn cli_rpc_passthrough_handles_success_errors_and_exit_codes()
-> Result<(), String> {
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    let root = make_temp_dir(&env::temp_dir(), "rpc")?;
    let sock = root.join("nnusd.sock");

    // Daemon not running -> exit 3, empty stdout.
    let down = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["ping", r#"{"bytes":64}"#])
        .output()
        .map_err(|e| e.to_string())?;
    assert_eq!(down.status.code(), Some(3));
    assert!(down.stdout.is_empty());
    assert!(!down.stderr.is_empty());

    let mut daemon =
        DaemonGuard::spawn(&nnusd, &sock, None, &root, root.clone())?;

    // Valid ping with JSON params -> exit 0, pure JSON stdout.
    let ok_ping = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["ping", r#"{"bytes":64}"#])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        ok_ping.status.success(),
        "rpc ping failed: {}",
        String::from_utf8_lossy(&ok_ping.stderr)
    );
    assert!(ok_ping.stderr.is_empty());
    let val: serde_json::Value =
        serde_json::from_slice(&ok_ping.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(val["ok"], true);
    assert_eq!(val["bytes"], 64);

    // Omitted JSON params default to {}.
    let ok_stats = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .arg("stage.stats")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(ok_stats.status.success());
    assert!(ok_stats.stderr.is_empty());
    let stats: serde_json::Value =
        serde_json::from_slice(&ok_stats.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(stats["enabled"], false);

    // Unknown method -> exit 1, empty stdout, unknown_method stderr.
    let unk = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .arg("no.such.method")
        .output()
        .map_err(|e| e.to_string())?;
    assert_eq!(unk.status.code(), Some(1));
    assert!(unk.stdout.is_empty());
    let unk_err = String::from_utf8_lossy(&unk.stderr);
    assert!(
        unk_err.contains("unknown_method"),
        "expected unknown_method in stderr, got: {unk_err}"
    );

    // Invalid JSON -> exit 2, empty stdout.
    let bad = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["ping", "{bad"])
        .output()
        .map_err(|e| e.to_string())?;
    assert_eq!(bad.status.code(), Some(2));
    assert!(bad.stdout.is_empty());

    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);
    Ok(())
}

#[tokio::test]
async fn daemon_group_rpcs_and_duplex_events_work_end_to_end()
-> Result<(), String> {
    use nnus_proto::{
        EventEnvelope, HelloParams, PROTOCOL_VERSION,
        RequestEnvelope, ResponseEnvelope,
    };
    use nnus_store::{MarkOp, StoreWriter};
    use nnus_testkit::mock_nntp::{
        MockArticle, MockGroup, MockNntpServer, MockNntpState,
    };

    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    let mut st = MockNntpState::default();
    let mut g1 = MockGroup {
        low: 1,
        high: 3,
        status: Some("y".to_owned()),
        description: Some("Rust systems newsgroup".to_owned()),
        ..Default::default()
    };
    for n in 1..=3u32 {
        g1.articles.insert(
            n,
            MockArticle {
                num: n,
                subject: format!("Post {n}"),
                from: "Alice <a@ex>".to_owned(),
                date: "Fri, 26 Dec 2026 01:00:00 +0000".to_owned(),
                message_id: format!("<g1-{n}@ex>"),
                references: String::new(),
                bytes: 120,
                lines: 4,
                xref: None,
            },
        );
    }
    st.groups.insert("comp.lang.rust".to_owned(), g1);

    let mut g2 = MockGroup {
        low: 1,
        high: 1,
        status: Some("m".to_owned()),
        description: Some("Emacs development".to_owned()),
        ..Default::default()
    };
    g2.articles.insert(
        1,
        MockArticle {
            num: 1,
            subject: "Emacs 32".to_owned(),
            from: "Bob <b@ex>".to_owned(),
            date: "Fri, 26 Dec 2026 02:00:00 +0000".to_owned(),
            message_id: "<g2-1@ex>".to_owned(),
            references: String::new(),
            bytes: 100,
            lines: 3,
            xref: None,
        },
    );
    st.groups.insert("gmane.emacs.devel".to_owned(), g2);

    let mock =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;
    let endpoint = mock.endpoint();

    let root = make_temp_dir(&env::temp_dir(), "group-rpc")?;
    let db = root.join("meta.sqlite");
    let sock = root.join("nnusd.sock");

    let (gid1, gid2) = tokio::task::spawn_blocking({
        let db_p = db.clone();
        let ep = endpoint.clone();
        move || -> Result<(i64, i64), String> {
            let w = StoreWriter::open(&db_p)
                .map_err(|e| e.to_string())?;
            let cfg =
                serde_json::json!({ "endpoint": ep }).to_string();
            let sid = w
                .ensure_server("nntp", "mock", &cfg)
                .map_err(|e| e.to_string())?;
            let g1 = w
                .ensure_group(sid, "comp.lang.rust", 0)
                .map_err(|e| e.to_string())?;
            let g2 = w
                .ensure_group(sid, "gmane.emacs.devel", 0)
                .map_err(|e| e.to_string())?;
            w.apply_marks(g2, vec![1], MarkOp::Dormant)
                .map_err(|e| e.to_string())?;
            w.shutdown().map_err(|e| e.to_string())?;
            Ok((g1.get(), g2.get()))
        }
    })
    .await
    .map_err(|e| e.to_string())??;

    let mut daemon = DaemonGuard::spawn_with_db(
        &nnusd,
        &sock,
        Some(&db),
        None,
        &root,
        root.clone(),
    )?;

    // 1. group.list via nnusctl rpc
    let list_out = tokio::task::spawn_blocking({
        let ctl = nnusctl.clone();
        let sk = sock.clone();
        move || {
            Command::new(&ctl)
                .args(["rpc", "--socket"])
                .arg(&sk)
                .args(["group.list", r#"{"max_level":5}"#])
                .output()
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    assert!(
        list_out.status.success(),
        "group.list failed: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_json: serde_json::Value =
        serde_json::from_slice(&list_out.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(list_json["cols"].as_array().map(Vec::len), Some(11));
    assert_eq!(list_json["rows"].as_array().map(Vec::len), Some(2));

    // 2. group.describe --refresh via nnusctl rpc returns cached
    //    rows immediately plus background job IDs; wait briefly for
    //    the job to persist descriptions and re-query cached rows.
    let desc_out = tokio::task::spawn_blocking({
        let ctl = nnusctl.clone();
        let sk = sock.clone();
        move || {
            Command::new(&ctl)
                .args(["rpc", "--socket"])
                .arg(&sk)
                .args([
                    "group.describe",
                    r#"{"groups":"all","refresh":true}"#,
                ])
                .output()
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    assert!(
        desc_out.status.success(),
        "group.describe failed: {}",
        String::from_utf8_lossy(&desc_out.stderr)
    );
    let desc_json: serde_json::Value =
        serde_json::from_slice(&desc_out.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(desc_json["rows"].as_array().map(Vec::len), Some(2));
    assert!(
        !desc_json["jobs"].as_array().is_none_or(Vec::is_empty),
        "expected async describe job: {desc_json}"
    );
    let mut described = false;
    for _ in 0..40 {
        let check_out = tokio::task::spawn_blocking({
            let ctl = nnusctl.clone();
            let sk = sock.clone();
            move || {
                Command::new(&ctl)
                    .args(["rpc", "--socket"])
                    .arg(&sk)
                    .args([
                        "group.describe",
                        r#"{"groups":"all","refresh":false}"#,
                    ])
                    .output()
            }
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        let check_v: serde_json::Value =
            serde_json::from_slice(&check_out.stdout)
                .map_err(|e| e.to_string())?;
        if check_v["rows"][0][1] == "Rust systems newsgroup" {
            described = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(described, "background group.describe did not finish");

    // 3. Persistent UDS client invokes sync.now and receives
    //    unsolicited job.state + sync.progress + group.counts events.
    let (saw_done, saw_counts, saw_progress) =
        tokio::task::spawn_blocking({
            let sk = sock.clone();
            move || -> Result<(bool, bool, bool), String> {
                let mut stream = UnixStream::connect(&sk)
                    .map_err(|e| e.to_string())?;
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .map_err(|e| e.to_string())?;
                let hello = RequestEnvelope {
                    i: 1,
                    m: "hello".to_owned(),
                    p: serde_json::to_value(HelloParams {
                        proto: PROTOCOL_VERSION,
                        client: "test".to_owned(),
                        emacs: None,
                        session: "evt-test-1".to_owned(),
                    })
                    .map_err(|e| e.to_string())?,
                };
                RawFrame::from_json(
                    FrameKind::Request,
                    &hello,
                    Vec::new(),
                )
                .map_err(|e| e.to_string())?
                .write_to(&mut stream)
                .map_err(|e| e.to_string())?;
                let hr = RawFrame::read_from(&mut stream)
                    .map_err(|e| e.to_string())?
                    .ok_or("eof on hello")?;
                assert_eq!(hr.kind, FrameKind::Response);

                let sync_req = RequestEnvelope {
                    i: 2,
                    m: "sync.now".to_owned(),
                    p: serde_json::json!({"groups": [gid1, gid2]}),
                };
                RawFrame::from_json(
                    FrameKind::Request,
                    &sync_req,
                    Vec::new(),
                )
                .map_err(|e| e.to_string())?
                .write_to(&mut stream)
                .map_err(|e| e.to_string())?;

                let mut got_reply = false;
                let mut saw_done = false;
                let mut saw_counts = false;
                let mut saw_progress = false;
                let deadline =
                    Instant::now() + Duration::from_secs(5);
                while Instant::now() < deadline
                    && !(got_reply && saw_done && saw_counts)
                {
                    let f = RawFrame::read_from(&mut stream)
                        .map_err(|e| e.to_string())?
                        .ok_or("eof waiting events")?;
                    match f.kind {
                        FrameKind::Response => {
                            let r: ResponseEnvelope =
                                serde_json::from_slice(&f.json)
                                    .map_err(|e| e.to_string())?;
                            if r.i == 2 {
                                got_reply = true;
                            }
                        }
                        FrameKind::Event => {
                            let ev: EventEnvelope =
                                serde_json::from_slice(&f.json)
                                    .map_err(|e| e.to_string())?;
                            if ev.m == "job.state"
                                && ev.p["state"] == "done"
                            {
                                saw_done = true;
                            } else if ev.m == "group.counts" {
                                saw_counts = true;
                            } else if ev.m == "sync.progress" {
                                saw_progress = true;
                            }
                        }
                        other => {
                            return Err(format!(
                                "unexpected frame {other:?}"
                            ));
                        }
                    }
                }
                Ok((saw_done, saw_counts, saw_progress))
            }
        })
        .await
        .map_err(|e| e.to_string())??;
    assert!(saw_done, "expected job.state=done event");
    assert!(saw_counts, "expected group.counts event");
    assert!(saw_progress, "expected sync.progress event");

    // 4. Verify group.list reflects synced unread=3 and dormant_only
    let post_list = tokio::task::spawn_blocking({
        let ctl = nnusctl.clone();
        let sk = sock.clone();
        move || {
            Command::new(&ctl)
                .args(["rpc", "--socket"])
                .arg(&sk)
                .args([
                    "group.list",
                    r#"{"max_level":5,"with_desc":true}"#,
                ])
                .output()
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    assert!(post_list.status.success());
    let pj: serde_json::Value =
        serde_json::from_slice(&post_list.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(pj["rows"][0][2], 3);
    assert_eq!(pj["rows"][0][4], 3);
    assert_eq!(pj["rows"][0][10], "Rust systems newsgroup");

    // 5. group.backfill returns job handle cleanly
    let bf_out = tokio::task::spawn_blocking({
        let ctl = nnusctl.clone();
        let sk = sock.clone();
        move || {
            Command::new(&ctl)
                .args(["rpc", "--socket"])
                .arg(&sk)
                .args([
                    "group.backfill",
                    &format!(r#"{{"group":{gid1},"count":10}}"#),
                ])
                .output()
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    assert!(
        bf_out.status.success(),
        "group.backfill failed: {}",
        String::from_utf8_lossy(&bf_out.stderr)
    );
    let bfj: serde_json::Value =
        serde_json::from_slice(&bf_out.stdout)
            .map_err(|e| e.to_string())?;
    assert!(bfj["job"].as_u64().is_some());

    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);
    Ok(())
}

#[test]
fn daemon_group_management_rpcs_persist_and_verify()
-> Result<(), String> {
    let root = make_temp_dir(&env::temp_dir(), "daemon-group-mgt")?;
    let db = root.join("meta.sqlite");
    let sock = root.join("nnusd.sock");
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    // Seed groups and articles.
    let (g_z, g_a, g_m) = {
        let w = nnus_store::StoreWriter::open(&db)
            .map_err(|e| e.to_string())?;
        let srv = w
            .ensure_server("nntp", "local-mock", "{}")
            .map_err(|e| e.to_string())?;
        let gz = w
            .ensure_group_with_level(srv, "z.news", 0, 3)
            .map_err(|e| e.to_string())?;
        let ga = w
            .ensure_group_with_level(srv, "a.news", 0, 2)
            .map_err(|e| e.to_string())?;
        let gm = w
            .ensure_group_with_level(srv, "m.news", 0, 4)
            .map_err(|e| e.to_string())?;
        let rows = vec![
            nnus_store::OverviewRow::from_fields(
                "a.news",
                1,
                "First".to_owned(),
                "a@x".to_owned(),
                "",
                "<m1@x>",
                "",
                Some(20),
                Some(2),
            )
            .ok_or("row 1")?,
            nnus_store::OverviewRow::from_fields(
                "a.news",
                2,
                "Second".to_owned(),
                "b@x".to_owned(),
                "",
                "<m2@x>",
                "",
                Some(20),
                Some(2),
            )
            .ok_or("row 2")?,
        ];
        let _ = w
            .import_overviews(srv, rows)
            .map_err(|e| e.to_string())?;
        let _ = w
            .apply_marks(ga, vec![2], nnus_store::MarkOp::Tick)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
        (gz.get(), ga.get(), gm.get())
    };

    let mut daemon = DaemonGuard::spawn_with_db(
        &nnusd,
        &sock,
        Some(&db),
        None,
        &root,
        root.join("unused-cleanup-1"),
    )?;

    fn run_rpc(
        ctl: &std::path::Path,
        sock: &std::path::Path,
        method: &str,
        params: &str,
    ) -> Result<serde_json::Value, String> {
        let out = Command::new(ctl)
            .args(["rpc", "--socket"])
            .arg(sock)
            .args([method, params])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(
                String::from_utf8_lossy(&out.stderr).into_owned()
            );
        }
        serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())
    }
    let rpc = |m: &str, p: &str| run_rpc(&nnusctl, &sock, m, p);

    // 1. Toggle subscription 3 -> 6 -> 3 via group.level.
    let lv1 = rpc(
        "group.level",
        &format!(r#"{{"targets":[{g_z}],"toggle":true}}"#),
    )?;
    assert_eq!(lv1["rows"][0][1], 6);
    let lv2 = rpc(
        "group.level",
        &format!(r#"{{"targets":[{g_z}],"toggle":true}}"#),
    )?;
    assert_eq!(lv2["rows"][0][1], 3);

    // 2. Subscribe new group via group.subscribe.
    let sub = rpc(
        "group.subscribe",
        r#"{"server":"local-mock","names":["b.news"],"level":3}"#,
    )?;
    assert_eq!(sub["rows"][0][1], "b.news");
    assert_eq!(sub["rows"][0][2], 3);

    // 3. Sort alphabetically; score returns unsupported.
    let _ = rpc("group.sort", r#"{"by":"alphabet"}"#)?;
    let list1 =
        rpc("group.list", r#"{"min_level":1,"max_level":9}"#)?;
    let names1: Vec<&str> = list1["rows"]
        .as_array()
        .ok_or("rows")?
        .iter()
        .filter_map(|r| r[5].as_str())
        .collect();
    assert_eq!(names1, vec!["a.news", "b.news", "m.news", "z.news"]);

    let score_err = rpc("group.sort", r#"{"by":"score"}"#);
    assert!(
        score_err.as_ref().is_err_and(|e| e.contains("unsupported")),
        "expected unsupported error, got {score_err:?}"
    );

    // 4. Kill m.news and yank it back before a.news.
    let k = rpc("group.kill", &format!(r#"{{"targets":[{g_m}]}}"#))?;
    assert_eq!(k["killed"], serde_json::json!([g_m]));
    let y = rpc(
        "group.yank",
        &format!(r#"{{"before":{g_a},"count":1}}"#),
    )?;
    assert_eq!(y["rows"][0][0], g_m);
    assert_eq!(y["rows"][0][1], 4);
    assert_eq!(y["rows"][0][2], 1);

    // 5. Move z.news up by 1 via group.move.
    let _ =
        rpc("group.move", &format!(r#"{{"gid":{g_z},"delta":-1}}"#))?;

    // 6. Catchup c (keeps tick), C (clears tick), M-c (clears all).
    let c1 = rpc(
        "group.catchup",
        &format!(r#"{{"targets":[{g_a}],"all":false}}"#),
    )?;
    assert_eq!(c1["rows"][0][1], 1);
    let c2 = rpc(
        "group.catchup",
        &format!(r#"{{"targets":[{g_a}],"all":true}}"#),
    )?;
    assert_eq!(c2["rows"][0][1], 0);
    let cl = rpc(
        "group.catchup",
        &format!(r#"{{"targets":[{g_a}],"clear":true}}"#),
    )?;
    assert_eq!(cl["rows"][0][1], 2);

    // 7. Restart daemon and confirm persisted pos order survives.
    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);
    let mut daemon2 = DaemonGuard::spawn_with_db(
        &nnusd,
        &sock,
        Some(&db),
        None,
        &root,
        root.clone(),
    )?;
    let out2 = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["group.list", r#"{"min_level":1,"max_level":9}"#])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(out2.status.success());
    let list2: serde_json::Value =
        serde_json::from_slice(&out2.stdout)
            .map_err(|e| e.to_string())?;
    let names2: Vec<&str> = list2["rows"]
        .as_array()
        .ok_or("rows2")?
        .iter()
        .filter_map(|r| r[5].as_str())
        .collect();
    assert_eq!(names2, vec!["m.news", "a.news", "z.news", "b.news"]);

    let code2 = daemon2.stop_gracefully()?;
    assert_eq!(code2, 0);

    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;
    let vr = reader.verify().map_err(|e| e.to_string())?;
    assert!(vr.ok, "store verify failed: {vr:?}");
    Ok(())
}

#[test]
fn daemon_topic_rpcs_persist_and_enforce_invariants()
-> Result<(), String> {
    let root = make_temp_dir(&env::temp_dir(), "daemon-topic-rpcs")?;
    let db = root.join("meta.sqlite");
    let sock = root.join("nnusd.sock");
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    let (g1, g2, g3) = {
        let w = nnus_store::StoreWriter::open(&db)
            .map_err(|e| e.to_string())?;
        let srv = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let g1 = w
            .ensure_group(srv, "gmane.emacs.devel", 0)
            .map_err(|e| e.to_string())?;
        let g2 = w
            .ensure_group(srv, "gmane.emacs.orgmode", 0)
            .map_err(|e| e.to_string())?;
        let g3 = w
            .ensure_group(srv, "gmane.lang.rust", 0)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
        (g1.get(), g2.get(), g3.get())
    };

    let mut daemon = DaemonGuard::spawn_with_db(
        &nnusd,
        &sock,
        Some(&db),
        None,
        &root,
        root.clone(),
    )?;

    let rpc = |method: &str, params: &str| -> Result<_, String> {
        let out = Command::new(&nnusctl)
            .args(["rpc", "--socket"])
            .arg(&sock)
            .args([method, params])
            .output()
            .map_err(|e| format!("rpc {method}: {e}"))?;
        if !out.status.success() {
            return Err(format!(
                "rpc {method} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        let val: serde_json::Value =
            serde_json::from_slice(&out.stdout)
                .map_err(|e| format!("parse {method}: {e}"))?;
        Ok(val)
    };

    // 1. Create topics and verify indent / cycle rejection.
    let t_root = rpc("topic.create", r#"{"name":"Root"}"#)?["tid"]
        .as_i64()
        .ok_or("t_root")?;
    let t_dev = rpc("topic.create", r#"{"name":"Dev"}"#)?["tid"]
        .as_i64()
        .ok_or("t_dev")?;
    let t_sub = rpc(
        "topic.create",
        &format!(r#"{{"name":"Sub","parent":{t_dev}}}"#),
    )?["tid"]
        .as_i64()
        .ok_or("t_sub")?;

    // Indent Dev under Root (dir: 1), then reject cycle Root -> Sub.
    let ind = rpc(
        "topic.indent",
        &format!(r#"{{"tid":{t_dev},"dir":1}}"#),
    )?;
    assert_eq!(ind["parent"], serde_json::json!(t_root));
    let cyc = rpc(
        "topic.indent",
        &format!(r#"{{"tid":{t_root},"parent":{t_sub}}}"#),
    );
    assert!(
        cyc.as_ref().is_err_and(|e| e.contains("invalid_params")),
        "expected cycle rejection, got {cyc:?}"
    );

    // Rename Sub -> Emacs.
    let _ = rpc(
        "topic.rename",
        &format!(r#"{{"tid":{t_sub},"name":"Emacs"}}"#),
    )?;

    // 2. Pattern move emacs groups to Emacs, copy g1 to Root,
    // then remove g1 only from Emacs (T D).
    let mv = rpc(
        "topic.move",
        &format!(r#"{{"pattern":"*emacs*","to":{t_sub}}}"#),
    )?;
    assert_eq!(mv["moved"], serde_json::json!([g1, g2]));
    let _ = rpc(
        "topic.move",
        &format!(r#"{{"targets":[{g1}],"to":{t_root},"copy":true}}"#),
    )?;
    let _ = rpc(
        "topic.move",
        &format!(r#"{{"targets":[{g1}],"from":{t_sub},"to":null}}"#),
    )?;
    let _ = rpc(
        "topic.move",
        &format!(r#"{{"targets":[{g3}],"to":{t_dev}}}"#),
    )?;

    // 3. Delete Dev -> Emacs reparents to Root, g3 migrates to Root.
    let _ = rpc("topic.delete", &format!(r#"{{"tid":{t_dev}}}"#))?;

    // 4. Toggle hidden on Root and toggle show_empty.
    let hide_req = serde_json::json!({
        "tid": t_root,
        "hidden": "toggle",
        "show_empty": "toggle",
    })
    .to_string();
    let h1 = rpc("topic.hide", &hide_req)?;
    assert_eq!(h1["hidden"], serde_json::json!(true));
    assert_eq!(h1["show_empty"], serde_json::json!(false));

    // 5. Restart daemon and confirm hidden + reparenting persisted.
    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);
    let mut daemon2 = DaemonGuard::spawn_with_db(
        &nnusd,
        &sock,
        Some(&db),
        None,
        &root,
        root.clone(),
    )?;
    let out2 = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["topic.list", "{}"])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(out2.status.success());
    let list2: serde_json::Value =
        serde_json::from_slice(&out2.stdout)
            .map_err(|e| e.to_string())?;
    let rows = list2["rows"].as_array().ok_or("topic rows")?;
    assert_eq!(rows.len(), 2);
    let root_row = rows
        .iter()
        .find(|r| r[0].as_i64() == Some(t_root))
        .ok_or("root row")?;
    assert_eq!(root_row[4], serde_json::json!(true));
    let emacs_row = rows
        .iter()
        .find(|r| r[0].as_i64() == Some(t_sub))
        .ok_or("emacs row")?;
    assert_eq!(emacs_row[1], serde_json::json!(t_root));
    assert_eq!(emacs_row[2], serde_json::json!("Emacs"));

    let members = list2["members"].as_array().ok_or("members")?;
    let root_members: Vec<i64> = members
        .iter()
        .filter(|m| m[0].as_i64() == Some(t_root))
        .filter_map(|m| m[1].as_i64())
        .collect();
    assert_eq!(root_members, vec![g1, g3]);
    let emacs_members: Vec<i64> = members
        .iter()
        .filter(|m| m[0].as_i64() == Some(t_sub))
        .filter_map(|m| m[1].as_i64())
        .collect();
    assert_eq!(emacs_members, vec![g2]);

    let code2 = daemon2.stop_gracefully()?;
    assert_eq!(code2, 0);

    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;
    let vr = reader.verify().map_err(|e| e.to_string())?;
    assert!(vr.ok, "store verify failed: {vr:?}");
    Ok(())
}

#[test]
fn daemon_startup_syncs_config_and_maps_auth_failed()
-> Result<(), String> {
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };
    let root = make_temp_dir(&env::temp_dir(), "cfg-auth")?;
    let db = root.join("meta.sqlite");
    let sock = root.join("nnusd.sock");
    let cfg_file = root.join("config.toml");

    // Pre-create server "ext-ro" and one subscribed group to confirm
    // `ON CONFLICT(name) DO UPDATE` preserves `server.id` and FKs.
    let (orig_sid, orig_gid) = {
        let w = nnus_store::StoreWriter::open(&db)
            .map_err(|e| e.to_string())?;
        let sid = w
            .ensure_server(
                "nntp",
                "ext-ro",
                r#"{"endpoint":"old:1"}"#,
            )
            .map_err(|e| e.to_string())?;
        let gid = w
            .ensure_group(sid, "comp.test", 0)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
        (sid.get(), gid.get())
    };

    // Configure an external server with auth metadata so `server`
    // config syncs redacted JSON (without leaking the username).
    let cfg_toml = concat!(
        "[servers.ext-ro]\n",
        "kind = \"nntp\"\n",
        "host = \"news.example.invalid\"\n",
        "port = 563\n",
        "tls = \"implicit\"\n",
        "max_conns = 2\n",
        "overview_depth = 200\n",
        "[servers.ext-ro.auth]\n",
        "provider = \"command\"\n",
        "argv = [\"false\"]\n",
        "username = \"secret-user-should-not-leak\"\n"
    );
    fs::write(&cfg_file, cfg_toml).map_err(|e| e.to_string())?;

    let mut daemon = DaemonGuard::spawn_with_config(
        &nnusd,
        &sock,
        Some(&db),
        Some(&cfg_file),
        None,
        &root,
        root.clone(),
    )?;

    // Verify `server.id` was preserved and no username leaked to DB.
    {
        let reader = nnus_store::StoreReader::open(&db)
            .map_err(|e| e.to_string())?;
        let servers =
            reader.server_list().map_err(|e| e.to_string())?;
        let srv = servers
            .iter()
            .find(|s| s.name == "ext-ro")
            .ok_or("missing synced ext-ro server")?;
        assert_eq!(srv.id, orig_sid);
        assert_eq!(srv.group_count, 1);
        assert!(
            !srv.config.contains("secret-user-should-not-leak"),
            "username leaked into server.config: {}",
            srv.config
        );
        let parsed_cfg: nnus_core::RedactedServerConfig =
            serde_json::from_str(&srv.config)
                .map_err(|e| e.to_string())?;
        assert_eq!(parsed_cfg.host, "news.example.invalid");
        assert_eq!(parsed_cfg.port, 563);
        assert_eq!(
            parsed_cfg.auth.as_ref().map(|a| a.provider.as_str()),
            Some("command")
        );
        assert!(reader.verify().map_err(|e| e.to_string())?.ok);
    }

    // Also test direct auth_failed mapping when DB row requires auth
    // missing from config.toml (no network DNS dependency).
    let code1 = daemon.stop_gracefully()?;
    assert_eq!(code1, 0);

    let empty_cfg = root.join("empty.toml");
    fs::write(&empty_cfg, "").map_err(|e| e.to_string())?;
    let mut daemon2 = DaemonGuard::spawn_with_config(
        &nnusd,
        &sock,
        Some(&db),
        Some(&empty_cfg),
        None,
        &root,
        root.clone(),
    )?;

    let out = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args([
            "group.describe",
            &format!(r#"{{"groups":[{orig_gid}],"refresh":true}}"#),
        ])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("auth_failed"),
        "expected auth_failed error code, got: {stderr}"
    );

    let code2 = daemon2.stop_gracefully()?;
    assert_eq!(code2, 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_server_lifecycle_browse_pagination_and_config_edit()
-> Result<(), String> {
    use nnus_testkit::mock_nntp::{
        MockGroup, MockNntpServer, MockNntpState,
    };
    use std::collections::BTreeMap;

    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    let mut mock_state = MockNntpState::default();
    for (name, status) in [
        ("comp.emacs", "y"),
        ("comp.lang.rust", "m"),
        ("comp.readonly", "n"),
        ("comp.removed", "x"),
    ] {
        mock_state.groups.insert(
            name.to_owned(),
            MockGroup {
                low: 1,
                high: 42,
                status: Some(status.to_owned()),
                description: Some(format!("Desc for {name}")),
                articles: BTreeMap::new(),
            },
        );
    }
    let mock = MockNntpServer::start(mock_state)
        .await
        .map_err(|e| e.to_string())?;
    let port: u16 = mock
        .endpoint()
        .rsplit(':')
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or("bad mock port")?;

    let root = make_temp_dir(&env::temp_dir(), "srv-rpc")?;
    let db = root.join("meta.sqlite");
    let sock = root.join("nnusd.sock");
    let cfg_file = root.join("config.toml");

    fs::write(
        &cfg_file,
        format!(
            concat!(
                "[general]\n",
                "default_overview_depth = 200\n\n",
                "[servers.mock-nntp]\n",
                "kind = \"nntp\"\n",
                "host = \"127.0.0.1\"\n",
                "port = {port}\n",
                "tls = \"none\"\n",
                "compress = \"off\"\n",
                "read_only = true\n"
            ),
            port = port,
        ),
    )
    .map_err(|e| e.to_string())?;

    let mut daemon = DaemonGuard::spawn_with_config(
        &nnusd,
        &sock,
        Some(&db),
        Some(&cfg_file),
        None,
        &root,
        root.clone(),
    )?;

    let rpc_ok = |method: &str, params: &str| {
        let out = Command::new(&nnusctl)
            .args(["rpc", "--socket"])
            .arg(&sock)
            .args([method, params])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "rpc {method} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        serde_json::from_slice::<serde_json::Value>(&out.stdout)
            .map_err(|e| e.to_string())
    };

    // 1. server.list & server.status
    let list = rpc_ok("server.list", "{}")?;
    let rows = list["rows"].as_array().ok_or("server rows")?;
    let mock_row = rows
        .iter()
        .find(|r| r[2].as_str() == Some("mock-nntp"))
        .ok_or("missing mock-nntp")?;
    let sid = mock_row[0].as_i64().ok_or("mock sid")?;
    assert_eq!(mock_row[3].as_str(), Some("closed"));

    // Connect raw subscriber stream to verify `server.state` events.
    let read_frame =
        |stream: &mut UnixStream| -> Result<RawFrame, String> {
            use std::io::Read as _;
            let mut hdr = [0u8; nnus_proto::HEADER_LEN];
            stream.read_exact(&mut hdr).map_err(|e| e.to_string())?;
            let parsed = nnus_proto::FrameHeader::decode(&hdr)
                .map_err(|e| e.to_string())?;
            let mut json = vec![0u8; parsed.json_len];
            stream
                .read_exact(&mut json)
                .map_err(|e| e.to_string())?;
            let mut blob = vec![0u8; parsed.blob_len];
            stream
                .read_exact(&mut blob)
                .map_err(|e| e.to_string())?;
            Ok(RawFrame {
                kind: parsed.kind,
                json,
                blob,
            })
        };
    let mut sub =
        UnixStream::connect(&sock).map_err(|e| e.to_string())?;
    sub.set_read_timeout(Some(Duration::from_secs(3)))
        .map_err(|e| e.to_string())?;
    let hello = RawFrame::from_json(
        FrameKind::Request,
        &serde_json::json!({
            "i": 1,
            "m": "hello",
            "p": {"proto": 1, "client": "test", "session": "ev-srv"}
        }),
        Vec::new(),
    )
    .map_err(|e| e.to_string())?;
    let mut wire = Vec::new();
    hello.encode_into(&mut wire).map_err(|e| e.to_string())?;
    sub.write_all(&wire).map_err(|e| e.to_string())?;
    let _ = read_frame(&mut sub)?;

    fn wait_job_done(
        stream: &mut UnixStream,
        target_job: u64,
    ) -> Result<(), String> {
        use std::io::Read as _;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let mut hdr = [0u8; nnus_proto::HEADER_LEN];
            stream.read_exact(&mut hdr).map_err(|e| e.to_string())?;
            let parsed = nnus_proto::FrameHeader::decode(&hdr)
                .map_err(|e| e.to_string())?;
            let mut json = vec![0u8; parsed.json_len];
            stream
                .read_exact(&mut json)
                .map_err(|e| e.to_string())?;
            let mut blob = vec![0u8; parsed.blob_len];
            stream
                .read_exact(&mut blob)
                .map_err(|e| e.to_string())?;
            if parsed.kind != FrameKind::Event {
                continue;
            }
            let v: serde_json::Value = serde_json::from_slice(&json)
                .map_err(|e| e.to_string())?;
            if v["m"] == "job.state"
                && v["p"]["job"].as_u64() == Some(target_job)
            {
                match v["p"]["state"].as_str() {
                    Some("done") => return Ok(()),
                    Some("failed") => {
                        return Err(format!(
                            "job {target_job} failed: {}",
                            v["p"]["error"]
                        ));
                    }
                    _ => {}
                }
            }
        }
        Err(format!("timed out waiting for job {target_job}"))
    }

    // 2. server.open returns immediately with state=opening + jobs,
    //    then background job emits server.state=opened & job done.
    let opened =
        rpc_ok("server.open", &format!(r#"{{"sid":{sid}}}"#))?;
    assert_eq!(opened["state"], "opening");
    let open_job = opened["jobs"][0]
        .as_u64()
        .ok_or("missing server.open job id")?;
    let mut saw_opened_ev = false;
    let mut saw_open_done = false;
    while !(saw_opened_ev && saw_open_done) {
        let f = read_frame(&mut sub)?;
        if f.kind != FrameKind::Event {
            continue;
        }
        let v: serde_json::Value = serde_json::from_slice(&f.json)
            .map_err(|e| e.to_string())?;
        if v["m"] == "server.state"
            && v["p"]["sid"] == sid
            && v["p"]["state"] == "opened"
        {
            saw_opened_ev = true;
        } else if v["m"] == "job.state"
            && v["p"]["job"].as_u64() == Some(open_job)
            && v["p"]["state"] == "done"
        {
            saw_open_done = true;
        }
    }

    let st = rpc_ok("server.status", &format!(r#"{{"sid":{sid}}}"#))?;
    assert_eq!(st["state"], "opened");
    assert_eq!(st["name"], "mock-nntp");
    assert!(st["caps"].is_object());

    // 3. server.browse with refresh=true dispatches async job; after
    //    job completes, cached browse paginates, filters by pattern,
    //    and returns active_status & active_fetched.
    let br_init = rpc_ok(
        "server.browse",
        &format!(
            r#"{{"sid":{sid},"refresh":true,"offset":0,"limit":2}}"#
        ),
    )?;
    let browse_job =
        br_init["job"].as_u64().ok_or("missing server.browse job")?;
    wait_job_done(&mut sub, browse_job)?;

    let br = rpc_ok(
        "server.browse",
        &format!(r#"{{"sid":{sid},"offset":0,"limit":2}}"#),
    )?;
    assert_eq!(br["total"], 4);
    assert!(br["active_fetched"].as_i64().is_some());
    assert!(br["job"].is_null());
    assert_eq!(br["rows"].as_array().map(Vec::len), Some(2));
    assert_eq!(br["rows"][0][0], "comp.emacs");
    assert_eq!(br["rows"][0][1], "y");
    assert_eq!(br["rows"][0][5], 8);
    assert_eq!(br["rows"][1][0], "comp.lang.rust");
    assert_eq!(br["rows"][1][1], "m");

    let br_p2 = rpc_ok(
        "server.browse",
        &serde_json::json!({
            "sid": sid,
            "offset": 2,
            "limit": 2,
            "pattern": "comp.*"
        })
        .to_string(),
    )?;
    assert_eq!(br_p2["total"], 4);
    assert_eq!(br_p2["rows"][0][0], "comp.readonly");
    assert_eq!(br_p2["rows"][0][1], "n");
    assert_eq!(br_p2["rows"][1][0], "comp.removed");
    assert_eq!(br_p2["rows"][1][1], "x");

    // 4. Subscribe comp.emacs, comp.removed ('x'), and a nonexistent
    //    group, then run group.bogus {refresh:true}, wait for job,
    //    and verify fresh cache reuse with max_cache_age_secs=300.
    let _ = rpc_ok(
        "group.subscribe",
        &serde_json::json!({
            "server": "mock-nntp",
            "names": ["comp.emacs", "comp.removed", "comp.vanished"],
            "level": 3
        })
        .to_string(),
    )?;
    let bogus_refresh = rpc_ok(
        "group.bogus",
        &format!(r#"{{"sid":{sid},"refresh":true}}"#),
    )?;
    let bogus_job = bogus_refresh["jobs"][0]
        .as_u64()
        .ok_or("missing group.bogus job")?;
    wait_job_done(&mut sub, bogus_job)?;

    let bogus = rpc_ok(
        "group.bogus",
        &format!(
            concat!(
                r#"{{"sid":{sid},"max_cache_age_secs":300,"#,
                r#""kill":true}}"#
            ),
            sid = sid,
        ),
    )?;
    assert!(
        bogus["jobs"].is_null()
            || bogus["jobs"].as_array().is_some_and(Vec::is_empty),
        "cached group.bogus must not dispatch jobs: {bogus}"
    );
    let bogus_names: Vec<&str> = bogus["bogus"]
        .as_array()
        .ok_or("bogus array")?
        .iter()
        .filter_map(|v| v[2].as_str())
        .collect();
    assert!(bogus_names.contains(&"comp.removed"));
    assert!(bogus_names.contains(&"comp.vanished"));
    assert!(!bogus_names.contains(&"comp.emacs"));
    assert_eq!(bogus["killed"].as_array().map(Vec::len), Some(2));

    // 5. server.close {deny:true} blocks browse; remove_denials
    //    restores closed state.
    let denied = rpc_ok(
        "server.close",
        &format!(r#"{{"sid":{sid},"deny":true}}"#),
    )?;
    assert_eq!(denied["state"], "denied");
    let br_denied = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["server.browse", &format!(r#"{{"sid":{sid}}}"#)])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(!br_denied.status.success());

    let cleared =
        rpc_ok("server.close", r#"{"remove_denials":true}"#)?;
    assert_eq!(cleared["state"], "closed");
    let br_ok =
        rpc_ok("server.browse", &format!(r#"{{"sid":{sid}}}"#))?;
    assert_eq!(br_ok["total"], 5);

    // 6. Foreign ad-hoc browse (`B`) returns ephemeral=true + job.
    let foreign_init = rpc_ok(
        "server.browse",
        &serde_json::json!({
            "foreign_host": "127.0.0.1",
            "foreign_port": port,
            "foreign_tls": "none",
            "limit": 10
        })
        .to_string(),
    )?;
    assert_eq!(foreign_init["ephemeral"], true);
    let foreign_sid =
        foreign_init["sid"].as_i64().ok_or("foreign sid")?;
    let foreign_job = foreign_init["job"]
        .as_u64()
        .ok_or("missing foreign browse job")?;
    wait_job_done(&mut sub, foreign_job)?;
    let foreign = rpc_ok(
        "server.browse",
        &format!(r#"{{"sid":{foreign_sid},"limit":10}}"#),
    )?;
    assert_eq!(foreign["total"], 4);

    // 7. Declarative config.toml edits: upsert, copy, remove, yank,
    //    reload, and compact.
    let added = rpc_ok(
        "server.upsert",
        &serde_json::json!({
            "name": "extra-nntp",
            "host": "127.0.0.1",
            "port": port,
            "tls": "none",
            "compress": "off"
        })
        .to_string(),
    )?;
    let extra_sid = added["sid"].as_i64().ok_or("extra sid")?;
    let copied = rpc_ok(
        "server.copy",
        &format!(r#"{{"sid":{extra_sid},"to":"extra-copy"}}"#),
    )?;
    let copy_sid = copied["sid"].as_i64().ok_or("copy sid")?;
    let removed =
        rpc_ok("server.remove", &format!(r#"{{"sid":{copy_sid}}}"#))?;
    assert_eq!(removed["deleted_row"], true);
    let removed_toml = removed["removed_toml"]
        .as_str()
        .ok_or("missing removed_toml")?;
    let yanked = rpc_ok(
        "server.yank",
        &serde_json::json!({
            "name": "extra-copy",
            "toml": removed_toml
        })
        .to_string(),
    )?;
    assert_eq!(yanked["name"], "extra-copy");

    let reloaded = rpc_ok("server.reload", "{}")?;
    assert_eq!(reloaded["servers"], 3);

    let compacted =
        rpc_ok("server.compact", &format!(r#"{{"sid":{sid}}}"#))?;
    assert_eq!(compacted["ok"], true);

    // Confirm config.toml has zero secret/password keys.
    let raw_toml =
        fs::read_to_string(&cfg_file).map_err(|e| e.to_string())?;
    assert!(!raw_toml.contains("password"));

    // 8. 38,226-group cached browse first-page latency check.
    {
        let w = nnus_store::StoreWriter::open(&db)
            .map_err(|e| e.to_string())?;
        let big_sid = w
            .upsert_server_config("nntp", "big-cache", "{}")
            .map_err(|e| e.to_string())?;
        let entries: Vec<nnus_store::ActiveGroupEntry> = (0..38_226)
            .map(|i| nnus_store::ActiveGroupEntry {
                name: format!("gmane.group.{i:05}"),
                low: 1,
                high: 100,
                status: "m".to_owned(),
            })
            .collect();
        w.upsert_active_groups(big_sid, entries, 1_766_700_000)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;

        let t0 = Instant::now();
        let big_page = rpc_ok(
            "server.browse",
            &format!(
                r#"{{"sid":{},"offset":0,"limit":500}}"#,
                big_sid.get()
            ),
        )?;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(big_page["total"], 38_226);
        assert_eq!(
            big_page["rows"].as_array().map(Vec::len),
            Some(500)
        );
        assert!(
            elapsed_ms < 500.0,
            "38k browse page via CLI took {elapsed_ms:.1} ms"
        );
    }

    drop(sub);
    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);

    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;
    let vr = reader.verify().map_err(|e| e.to_string())?;
    assert!(vr.ok, "store verify failed: {vr:?}");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_connection_concurrent_dispatch_avoids_hol_blocking()
-> Result<(), String> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let root = make_temp_dir(&env::temp_dir(), "concurrent-hol")?;
    let sock = root.join("nnusd.sock");
    let db = root.join("meta.sqlite");
    let cfg_file = root.join("config.toml");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let nntp_port =
        listener.local_addr().map_err(|e| e.to_string())?.port();

    let slow_srv = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (rd, mut wr) = socket.into_split();
                let mut reader = BufReader::new(rd);
                let _ = wr.write_all(b"200 slow-hol ready\r\n").await;
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0)
                    > 0
                {
                    let cmd = line.trim().to_ascii_uppercase();
                    line.clear();
                    if cmd.starts_with("MODE READER") {
                        let _ = wr.write_all(b"200 ok\r\n").await;
                    } else if cmd.starts_with("CAPABILITIES") {
                        tokio::time::sleep(Duration::from_millis(
                            450,
                        ))
                        .await;
                        let _ = wr
                            .write_all(
                                concat!(
                                    "101 caps\r\nVERSION 2\r\n",
                                    "READER\r\nOVER\r\n",
                                    "LIST ACTIVE OVERVIEW.FMT\r\n",
                                    ".\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if cmd.starts_with("LIST OVERVIEW.FMT") {
                        let _ = wr
                            .write_all(
                                concat!(
                                    "215 fmt\r\nSubject:\r\n",
                                    "From:\r\nDate:\r\n",
                                    "Message-ID:\r\nReferences:\r\n",
                                    ":bytes\r\n:lines\r\n.\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if cmd.starts_with("QUIT") {
                        let _ = wr.write_all(b"205 bye\r\n").await;
                        break;
                    }
                }
            });
        }
    });

    fs::write(
        &cfg_file,
        format!(
            concat!(
                "[servers.slow-hol]\n",
                "kind = \"nntp\"\n",
                "host = \"127.0.0.1\"\n",
                "port = {port}\n",
                "tls = \"none\"\n",
                "compress = \"off\"\n",
                "read_only = true\n"
            ),
            port = nntp_port,
        ),
    )
    .map_err(|e| e.to_string())?;

    let mut daemon = DaemonGuard::spawn_with_config(
        &nnusd,
        &sock,
        Some(&db),
        Some(&cfg_file),
        None,
        &root,
        root.clone(),
    )?;

    let mut stream =
        UnixStream::connect(&sock).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;

    fn send_req(
        s: &mut UnixStream,
        id: u64,
        method: &str,
        params: serde_json::Value,
    ) -> Result<(), String> {
        let frame = RawFrame::from_json(
            FrameKind::Request,
            &serde_json::json!({ "i": id, "m": method, "p": params }),
            Vec::new(),
        )
        .map_err(|e| e.to_string())?;
        let mut wire = Vec::new();
        frame.encode_into(&mut wire).map_err(|e| e.to_string())?;
        s.write_all(&wire).map_err(|e| e.to_string())
    }
    let read_frame =
        |s: &mut UnixStream| -> Result<RawFrame, String> {
            use std::io::Read as _;
            let mut hdr = [0u8; nnus_proto::HEADER_LEN];
            s.read_exact(&mut hdr).map_err(|e| e.to_string())?;
            let parsed = nnus_proto::FrameHeader::decode(&hdr)
                .map_err(|e| e.to_string())?;
            let mut json = vec![0u8; parsed.json_len];
            s.read_exact(&mut json).map_err(|e| e.to_string())?;
            let mut blob = vec![0u8; parsed.blob_len];
            s.read_exact(&mut blob).map_err(|e| e.to_string())?;
            Ok(RawFrame {
                kind: parsed.kind,
                json,
                blob,
            })
        };

    send_req(
        &mut stream,
        1,
        "hello",
        serde_json::json!({
            "proto": 1,
            "client": "hol-test",
            "session": "hol-single"
        }),
    )?;
    assert_eq!(read_frame(&mut stream)?.kind, FrameKind::Response);

    let started = Instant::now();
    send_req(
        &mut stream,
        10,
        "server.open",
        serde_json::json!({"name": "slow-hol"}),
    )?;
    send_req(
        &mut stream,
        11,
        "ping",
        serde_json::json!({"bytes": 0}),
    )?;
    send_req(&mut stream, 12, "server.list", serde_json::json!({}))?;

    let mut order = Vec::new();
    let mut ping_ms = None;
    let mut list_ms = None;
    while order.len() < 3 {
        let frame = read_frame(&mut stream)?;
        if frame.kind == FrameKind::Event {
            continue;
        }
        let val: serde_json::Value =
            serde_json::from_slice(&frame.json)
                .map_err(|e| e.to_string())?;
        let rid = val["i"].as_u64().ok_or("missing reply id")?;
        let elapsed = started.elapsed().as_millis();
        if rid == 11 {
            ping_ms = Some(elapsed);
        } else if rid == 12 {
            list_ms = Some(elapsed);
        }
        order.push(rid);
    }

    assert!(
        ping_ms.is_some_and(|ms| ms < 250),
        "ping suffered HOL blocking: {ping_ms:?} ms (order={order:?})"
    );
    assert!(
        list_ms.is_some_and(|ms| ms < 250),
        "server.list suffered HOL blocking: {list_ms:?} ms"
    );

    slow_srv.abort();
    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn daemon_singleflight_policies_timers_and_ephemeral_gc()
-> Result<(), String> {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    // Custom read-only mock NNTP server that counts LIST ACTIVE calls
    // and optionally adds a small delay to exercise singleflight.
    let active_hits = Arc::new(AtomicUsize::new(0));
    let active_delay_ms = Arc::new(AtomicU64::new(180));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let port =
        listener.local_addr().map_err(|e| e.to_string())?.port();

    let hits_srv = Arc::clone(&active_hits);
    let delay_srv = Arc::clone(&active_delay_ms);
    let mock_task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            let hits = Arc::clone(&hits_srv);
            let delay = Arc::clone(&delay_srv);
            tokio::spawn(async move {
                let (rd, mut wr) = socket.into_split();
                let mut reader = BufReader::new(rd);
                let _ = wr.write_all(b"200 policy-mock\r\n").await;
                let mut line = String::new();
                while reader.read_line(&mut line).await.unwrap_or(0)
                    > 0
                {
                    let cmd = line.trim().to_ascii_uppercase();
                    line.clear();
                    if cmd.starts_with("MODE READER") {
                        let _ = wr.write_all(b"200 ok\r\n").await;
                    } else if cmd.starts_with("CAPABILITIES") {
                        let _ = wr
                            .write_all(
                                concat!(
                                    "101 caps\r\nVERSION 2\r\n",
                                    "READER\r\nOVER\r\n",
                                    "AUTHINFO USER\r\n",
                                    "LIST ACTIVE OVERVIEW.FMT\r\n",
                                    ".\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if cmd.starts_with("AUTHINFO USER") {
                        let _ = wr.write_all(b"381 pass\r\n").await;
                    } else if cmd.starts_with("AUTHINFO PASS") {
                        let _ = wr.write_all(b"281 ok\r\n").await;
                    } else if cmd.starts_with("LIST OVERVIEW.FMT") {
                        let _ = wr
                            .write_all(
                                concat!(
                                    "215 fmt\r\nSubject:\r\n",
                                    "From:\r\nDate:\r\n",
                                    "Message-ID:\r\nReferences:\r\n",
                                    ":bytes\r\n:lines\r\n.\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if cmd.starts_with("LIST ACTIVE") {
                        let d = delay.load(Ordering::Relaxed);
                        if d > 0 {
                            tokio::time::sleep(
                                Duration::from_millis(d),
                            )
                            .await;
                        }
                        hits.fetch_add(1, Ordering::Relaxed);
                        let _ = wr
                            .write_all(
                                concat!(
                                    "215 list\r\n",
                                    "comp.alpha 10 1 y\r\n",
                                    "comp.beta 20 1 y\r\n",
                                    ".\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if cmd.starts_with("QUIT") {
                        let _ = wr.write_all(b"205 bye\r\n").await;
                        break;
                    }
                }
            });
        }
    });

    let root = make_temp_dir(&env::temp_dir(), "pol-sf")?;
    let db = root.join("meta.sqlite");
    let sock = root.join("nnusd.sock");
    let cfg_file = root.join("config.toml");
    let helper_log = root.join("helper.calls");
    let helper_bin = root.join("cred-helper.sh");
    fs::write(
        &helper_bin,
        format!(
            "#!/bin/sh\necho called >> '{}'\necho dummy-pass\n",
            helper_log.display()
        ),
    )
    .map_err(|e| e.to_string())?;
    fs::set_permissions(
        &helper_bin,
        fs::Permissions::from_mode(0o700),
    )
    .map_err(|e| e.to_string())?;

    let write_cfg = |auto_active: u64, bg_auth: &str| -> String {
        format!(
            concat!(
                "[general]\n",
                "active_refresh = \"always\"\n",
                "background_auth = \"{bg_auth}\"\n\n",
                "[servers.anon-srv]\n",
                "kind = \"nntp\"\n",
                "host = \"127.0.0.1\"\n",
                "port = {port}\n",
                "tls = \"none\"\n",
                "compress = \"off\"\n",
                "active_refresh = \"manual\"\n",
                "auto_active_interval_secs = {auto_active}\n\n",
                "[servers.auth-srv]\n",
                "kind = \"nntp\"\n",
                "host = \"127.0.0.1\"\n",
                "port = {port}\n",
                "tls = \"none\"\n",
                "compress = \"off\"\n",
                "allow_insecure_auth = true\n",
                "active_refresh = \"always\"\n",
                "[servers.auth-srv.auth]\n",
                "provider = \"command\"\n",
                "argv = [\"{helper}\"]\n",
                "username = \"tester\"\n"
            ),
            bg_auth = bg_auth,
            port = port,
            auto_active = auto_active,
            helper = helper_bin.display(),
        )
    };
    fs::write(&cfg_file, write_cfg(0, "warm-or-noninteractive"))
        .map_err(|e| e.to_string())?;

    let mut daemon = DaemonGuard::spawn_with_config(
        &nnusd,
        &sock,
        Some(&db),
        Some(&cfg_file),
        None,
        &root,
        root.clone(),
    )?;

    let rpc_ok = |method: &str, params: &str| {
        let out = Command::new(&nnusctl)
            .args(["rpc", "--socket"])
            .arg(&sock)
            .args([method, params])
            .output()
            .map_err(|e| e.to_string())?;
        if !out.status.success() {
            return Err(format!(
                "rpc {method} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            ));
        }
        serde_json::from_slice::<serde_json::Value>(&out.stdout)
            .map_err(|e| e.to_string())
    };

    // Seed auth-srv with one cached group so normal browse is warm
    // cache (not cold_empty) and exercises background_auth gate.
    {
        let w = nnus_store::StoreWriter::open(&db)
            .map_err(|e| e.to_string())?;
        let r = nnus_store::StoreReader::open(&db)
            .map_err(|e| e.to_string())?;
        let auth_sid = r
            .server_by_name("auth-srv")
            .map_err(|e| e.to_string())?
            .ok_or("missing auth-srv")?
            .id;
        w.upsert_active_groups(
            nnus_core::ServerId::new(auth_sid),
            vec![nnus_store::ActiveGroupEntry {
                name: "comp.alpha".to_owned(),
                low: 1,
                high: 10,
                status: "y".to_owned(),
            }],
            1_700_000_000,
        )
        .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
    }

    // 1. Singleflight deduplication: two concurrent refresh calls on
    //    anon-srv return the same job ID and hit LIST ACTIVE once.
    let j1 = rpc_ok(
        "server.browse",
        r#"{"name":"anon-srv","refresh":true}"#,
    )?;
    let j2 = rpc_ok(
        "server.browse",
        r#"{"name":"anon-srv","refresh":true}"#,
    )?;
    let job_a = j1["job"].as_u64().ok_or("missing j1 job")?;
    let job_b = j2["job"].as_u64().ok_or("missing j2 job")?;
    assert_eq!(job_a, job_b, "singleflight must reuse job id");

    // Wait for singleflight job to finish.
    for _ in 0..40 {
        if active_hits.load(Ordering::Relaxed) >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(active_hits.load(Ordering::Relaxed), 1);

    // Manual policy on anon-srv must NOT trigger silent refresh.
    let manual = rpc_ok("server.browse", r#"{"name":"anon-srv"}"#)?;
    assert!(manual["job"].is_null());

    // 2. Cold interactive auth under warm-or-noninteractive MUST skip
    //    silent revalidation without invoking the helper script.
    let skipped = rpc_ok("server.browse", r#"{"name":"auth-srv"}"#)?;
    assert!(skipped["job"].is_null());
    assert_eq!(skipped["refresh_skipped"], "cold_auth");
    assert!(
        !helper_log.exists(),
        "cold helper must not run under warm-or-noninteractive"
    );

    // Explicit refresh bypasses background_auth, warms cache, and
    // subsequent silent always-revalidation succeeds.
    active_delay_ms.store(10, Ordering::Relaxed);
    let warmed = rpc_ok(
        "server.browse",
        r#"{"name":"auth-srv","refresh":true}"#,
    )?;
    assert!(warmed["job"].as_u64().is_some());
    for _ in 0..40 {
        if active_hits.load(Ordering::Relaxed) >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(helper_log.exists(), "explicit refresh must run helper");
    tokio::time::sleep(Duration::from_millis(60)).await;

    let warm_silent =
        rpc_ok("server.browse", r#"{"name":"auth-srv"}"#)?;
    assert!(
        warm_silent["job"].as_u64().is_some(),
        "warm credentials must allow silent revalidation"
    );
    assert!(warm_silent["refresh_skipped"].is_null());

    // Switching to anonymous-only blocks even warm auth-srv!
    fs::write(&cfg_file, write_cfg(0, "anonymous-only"))
        .map_err(|e| e.to_string())?;
    let _ = rpc_ok("server.reload", "{}")?;
    let anon_only =
        rpc_ok("server.browse", r#"{"name":"auth-srv"}"#)?;
    assert!(anon_only["job"].is_null());
    assert_eq!(anon_only["refresh_skipped"], "cold_auth");

    // 3. Periodic auto_active_interval_secs = 1 fires automatically
    //    after hot reload, and stops once reloaded back to 0.
    let before_timer = active_hits.load(Ordering::Relaxed);
    fs::write(&cfg_file, write_cfg(1, "warm-or-noninteractive"))
        .map_err(|e| e.to_string())?;
    let _ = rpc_ok("server.reload", "{}")?;
    for _ in 0..50 {
        if active_hits.load(Ordering::Relaxed) > before_timer {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        active_hits.load(Ordering::Relaxed) > before_timer,
        "periodic auto_active timer did not trigger"
    );
    fs::write(&cfg_file, write_cfg(0, "warm-or-noninteractive"))
        .map_err(|e| e.to_string())?;
    let _ = rpc_ok("server.reload", "{}")?;
    tokio::time::sleep(Duration::from_millis(120)).await;
    let after_disable = active_hits.load(Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(1_150)).await;
    assert_eq!(
        active_hits.load(Ordering::Relaxed),
        after_disable,
        "disabled periodic timer must not fire"
    );

    // 4. Ephemeral foreign server GC via server.remove(if_ephemeral)
    //    vs promotion upon subscribing a group.
    let eph = rpc_ok(
        "server.browse",
        &serde_json::json!({
            "foreign_host": "127.0.0.1",
            "foreign_port": port,
            "foreign_tls": "none",
            "ephemeral": true
        })
        .to_string(),
    )?;
    let eph_sid = eph["sid"].as_i64().ok_or("eph sid")?;
    assert_eq!(eph["ephemeral"], true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let rm1 = rpc_ok(
        "server.remove",
        &format!(r#"{{"sid":{eph_sid},"if_ephemeral":true}}"#),
    )?;
    assert_eq!(rm1["deleted_row"], true);

    // Browse again, subscribe a group -> auto-promotes ephemeral=0 ->
    // if_ephemeral removal preserves it.
    let eph2 = rpc_ok(
        "server.browse",
        &serde_json::json!({
            "foreign_host": "127.0.0.1",
            "foreign_port": port,
            "foreign_tls": "none",
            "ephemeral": true
        })
        .to_string(),
    )?;
    let eph2_sid = eph2["sid"].as_i64().ok_or("eph2 sid")?;
    let eph2_name =
        eph2["server"].as_str().ok_or("eph2 server")?.to_owned();
    let _ = rpc_ok(
        "group.subscribe",
        &serde_json::json!({
            "server": eph2_name,
            "names": ["comp.alpha"],
            "level": 3
        })
        .to_string(),
    )?;
    let rm2 = rpc_ok(
        "server.remove",
        &format!(r#"{{"sid":{eph2_sid},"if_ephemeral":true}}"#),
    )?;
    assert_eq!(rm2["deleted_row"], false);

    mock_task.abort();
    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);
    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;
    assert!(reader.verify().map_err(|e| e.to_string())?.ok);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_sync_now_and_marks_apply_preserve_store_verify()
-> Result<(), String> {
    use std::collections::BTreeMap;

    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    let mut mock_state =
        nnus_testkit::mock_nntp::MockNntpState::default();
    let mut articles = BTreeMap::new();
    for n in 1..=60u32 {
        let mid = format!("<conc-{n}@sync.test>");
        articles.insert(
            n,
            nnus_testkit::mock_nntp::MockArticle {
                num: n,
                subject: format!("Concurrent subject {n}"),
                from: "Alice <alice@sync.test>".to_owned(),
                date: "Mon, 01 Jun 2026 12:00:00 +0000".to_owned(),
                message_id: mid.clone(),
                references: String::new(),
                bytes: 256,
                lines: 4,
                xref: Some(format!("conc.test comp.conc:{n}")),
            },
        );
    }
    mock_state.groups.insert(
        "comp.conc".to_owned(),
        nnus_testkit::mock_nntp::MockGroup {
            low: 1,
            high: 60,
            status: Some("y".to_owned()),
            description: Some("Concurrent test group".to_owned()),
            articles,
        },
    );
    let mock =
        nnus_testkit::mock_nntp::MockNntpServer::start(mock_state)
            .await
            .map_err(|e| e.to_string())?;
    let endpoint = mock.endpoint();
    let (host, port) =
        endpoint.split_once(':').ok_or("mock endpoint")?;

    let root = make_temp_dir(&env::temp_dir(), "conc-sync-marks")?;
    let db = root.join("meta.sqlite");
    let sock = root.join("nnusd.sock");
    let cfg_file = root.join("config.toml");
    fs::write(
        &cfg_file,
        format!(
            concat!(
                "[servers.conc-srv]\n",
                "kind = \"nntp\"\n",
                "host = \"{host}\"\n",
                "port = {port}\n",
                "tls = \"none\"\n",
                "compress = \"off\"\n"
            ),
            host = host,
            port = port,
        ),
    )
    .map_err(|e| e.to_string())?;

    let mut daemon = DaemonGuard::spawn_with_config(
        &nnusd,
        &sock,
        Some(&db),
        Some(&cfg_file),
        None,
        &root,
        root.clone(),
    )?;

    let rpc_call = |method: String, params: String| {
        let ctl = nnusctl.clone();
        let sock_p = sock.clone();
        tokio::task::spawn_blocking(move || {
            let out = Command::new(&ctl)
                .args(["rpc", "--socket"])
                .arg(&sock_p)
                .args([&method, &params])
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(format!(
                    "rpc {method} failed: {}",
                    String::from_utf8_lossy(&out.stderr)
                ));
            }
            serde_json::from_slice::<serde_json::Value>(&out.stdout)
                .map_err(|e| e.to_string())
        })
    };

    // Subscribe & seed initial overviews so marks.apply has targets.
    let sub = rpc_call(
        "group.subscribe".to_owned(),
        r#"{"server":"conc-srv","names":["comp.conc"],"level":3}"#
            .to_owned(),
    )
    .await
    .map_err(|e| e.to_string())??;
    let gid = sub["rows"][0][0].as_i64().ok_or("missing gid")?;

    let _ = rpc_call(
        "sync.now".to_owned(),
        format!(r#"{{"groups":[{gid}]}}"#),
    )
    .await
    .map_err(|e| e.to_string())??;

    // Wait for initial sync so articles exist.
    for _ in 0..50 {
        let gl = rpc_call("group.list".to_owned(), "{}".to_owned())
            .await
            .map_err(|e| e.to_string())??;
        let rows = gl["rows"].as_array().ok_or("rows")?;
        if rows.iter().any(|r| {
            r[0].as_i64() == Some(gid)
                && r[5].as_i64().unwrap_or(0) >= 60
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let open = rpc_call(
        "view.open".to_owned(),
        format!(r#"{{"group":{gid},"all":true}}"#),
    )
    .await
    .map_err(|e| e.to_string())??;
    let total = open["total"].as_u64().unwrap_or(0);
    assert_eq!(total, 60);

    // Run concurrent sync.now and rapid marks.apply against the
    // single shared StoreWriter.
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..3 {
        set.spawn(rpc_call(
            "sync.now".to_owned(),
            format!(r#"{{"groups":[{gid}]}}"#),
        ));
    }
    for round in 0..12i64 {
        let op = if round % 2 == 0 { "read" } else { "tick" };
        let a1 = 1 + (round * 4) % 55;
        let a2 = a1 + 1;
        let a3 = a1 + 2;
        let payload = serde_json::json!({
            "group": gid,
            "op": op,
            "targets": {"aids": [a1, a2, a3]}
        })
        .to_string();
        set.spawn(rpc_call("marks.apply".to_owned(), payload));
    }
    while let Some(res) = set.join_next().await {
        let _ = res
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())??;
    }

    tokio::time::sleep(Duration::from_millis(120)).await;
    drop(mock);
    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);

    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;
    let report = reader.verify().map_err(|e| e.to_string())?;
    assert!(report.ok, "store verify drift: {:?}", report.errors);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
