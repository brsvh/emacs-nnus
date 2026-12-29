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

//! Daemon integration tests for UDS IPC framing, concurrency,
//! singleflight policies, timers, flock, and single-writer integrity.

use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nnus_proto::{FrameKind, RawFrame};
use nnus_test_support::daemon_guard::{DaemonGuard, make_temp_dir};
use nnus_test_support::harness::find_bin;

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
        serde_json::json!({"server": "slow-hol"}),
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
    fs::write(&cfg_file, write_cfg(0, "no-prompt"))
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
        r#"{"server":"anon-srv","refresh":true}"#,
    )?;
    let j2 = rpc_ok(
        "server.browse",
        r#"{"server":"anon-srv","refresh":true}"#,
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
    let manual = rpc_ok("server.browse", r#"{"server":"anon-srv"}"#)?;
    assert!(manual["job"].is_null());

    // 2. Cold interactive auth under no-prompt MUST skip
    //    silent revalidation without invoking the helper script.
    let skipped =
        rpc_ok("server.browse", r#"{"server":"auth-srv"}"#)?;
    assert!(skipped["job"].is_null());
    assert_eq!(skipped["refresh_skipped"], "cold_auth");
    assert!(
        !helper_log.exists(),
        "cold helper must not run under no-prompt"
    );

    // Explicit refresh bypasses background_auth, warms cache, and
    // subsequent silent always-revalidation succeeds.
    active_delay_ms.store(10, Ordering::Relaxed);
    let warmed = rpc_ok(
        "server.browse",
        r#"{"server":"auth-srv","refresh":true}"#,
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
        rpc_ok("server.browse", r#"{"server":"auth-srv"}"#)?;
    assert!(
        warm_silent["job"].as_u64().is_some(),
        "warm credentials must allow silent revalidation"
    );
    assert!(warm_silent["refresh_skipped"].is_null());

    // Switching to anonymous blocks even warm auth-srv!
    fs::write(&cfg_file, write_cfg(0, "anonymous"))
        .map_err(|e| e.to_string())?;
    let _ = rpc_ok("server.reload", "{}")?;
    let anon_only =
        rpc_ok("server.browse", r#"{"server":"auth-srv"}"#)?;
    assert!(anon_only["job"].is_null());
    assert_eq!(anon_only["refresh_skipped"], "cold_auth");

    // 3. Periodic auto_active_interval_secs = 1 fires automatically
    //    after hot reload, and stops once reloaded back to 0.
    let before_timer = active_hits.load(Ordering::Relaxed);
    fs::write(&cfg_file, write_cfg(1, "no-prompt"))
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
    fs::write(&cfg_file, write_cfg(0, "no-prompt"))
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
    let eph_sid = eph["server_id"].as_i64().ok_or("eph sid")?;
    assert_eq!(eph["ephemeral"], true);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let rm1 = rpc_ok(
        "server.remove",
        &format!(r#"{{"server_id":{eph_sid},"if_ephemeral":true}}"#),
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
    let eph2_sid = eph2["server_id"].as_i64().ok_or("eph2 sid")?;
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
        &format!(r#"{{"server_id":{eph2_sid},"if_ephemeral":true}}"#),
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
        nnus_test_support::mock_nntp::MockNntpState::default();
    let mut articles = BTreeMap::new();
    for n in 1..=60u32 {
        let mid = format!("<conc-{n}@sync.test>");
        articles.insert(
            n,
            nnus_test_support::mock_nntp::MockArticle {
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
        nnus_test_support::mock_nntp::MockGroup {
            low: 1,
            high: 60,
            status: Some("y".to_owned()),
            description: Some("Concurrent test group".to_owned()),
            articles,
        },
    );
    let mock = nnus_test_support::mock_nntp::MockNntpServer::start(
        mock_state,
    )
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
        format!(r#"{{"group_id":{gid},"all":true}}"#),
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
            "group_id": gid,
            "op": op,
            "targets": {"article_ids": [a1, a2, a3]}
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

#[test]
fn sigkill_crash_sweeps_stale_stage_and_restarts_cleanly()
-> Result<(), String> {
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    let has_host_runtime_dir = env::var("XDG_RUNTIME_DIR")
        .ok()
        .is_some_and(|s| !s.is_empty() && Path::new(&s).is_dir());
    let base = env::var("XDG_RUNTIME_DIR")
        .ok()
        .filter(|s| !s.is_empty() && Path::new(s).is_dir())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    let root = make_temp_dir(&base, "sigkill-rec")?;
    let sock = root.join("nnus").join("nnusd.sock");
    let db = root.join("meta.sqlite");

    // 1. Spawn nnusd, plant a staged session directory, then SIGKILL.
    let mut first = Command::new(&nnusd)
        .args(["--foreground", "--socket"])
        .arg(&sock)
        .arg("--db")
        .arg(&db)
        .env("XDG_RUNTIME_DIR", &root)
        .env("XDG_STATE_HOME", &root)
        .env("XDG_CONFIG_HOME", &root)
        .env("XDG_DATA_HOME", &root)
        .env("XDG_CACHE_HOME", &root)
        .spawn()
        .map_err(|e| e.to_string())?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline
        && !(sock.exists() && UnixStream::connect(&sock).is_ok())
    {
        thread::sleep(Duration::from_millis(15));
    }
    assert!(sock.exists(), "first nnusd failed to bind socket");

    // Touch SQLite WAL before SIGKILL to test crash recovery.
    let pre = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["server.list", "{}"])
        .env("XDG_RUNTIME_DIR", &root)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        pre.status.success(),
        "pre-SIGKILL server.list failed: {}",
        String::from_utf8_lossy(&pre.stderr)
    );
    assert!(db.exists(), "meta.sqlite should exist before SIGKILL");

    let stale_session = root.join("nnus/stage/crashed-session-99");
    fs::create_dir_all(&stale_session).map_err(|e| e.to_string())?;
    fs::write(stale_session.join("orphan.bin"), b"stale-data")
        .map_err(|e| e.to_string())?;

    // Hard crash with SIGKILL (`kill -9`).
    first.kill().map_err(|e| e.to_string())?;
    let _ = first.wait();
    assert!(
        stale_session.exists(),
        "SIGKILL leaves stale stage dir behind"
    );

    // 2. Restart nnusd on the same socket + runtime dir; startup must
    //    rebind the socket, sweep stale tmpfs stage/ dirs, and reply.
    let mut second = DaemonGuard::spawn_with_db(
        &nnusd,
        &sock,
        Some(&db),
        Some(&root),
        &root,
        root.join("guard-noop"),
    )?;

    let out = Command::new(&nnusctl)
        .args(["ping", "--bytes", "1024", "--json", "--socket"])
        .arg(&sock)
        .env("XDG_RUNTIME_DIR", &root)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        out.status.success(),
        "ping after SIGKILL restart failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(val["ok"], true);
    assert_eq!(val["bytes"], 1024);
    if has_host_runtime_dir {
        assert_eq!(
            val["stage_enabled"], true,
            "tmpfs XDG_RUNTIME_DIR must enable staging"
        );
    }
    if val["stage_enabled"] == true {
        assert!(
            !stale_session.exists(),
            "restarted nnusd must sweep crashed stage/ session dir"
        );
    }

    let code = second.stop_gracefully()?;
    assert_eq!(code, 0);

    let reader = nnus_store::StoreReader::open(&db)
        .map_err(|e| e.to_string())?;
    let report = reader.verify().map_err(|e| e.to_string())?;
    assert!(
        report.ok,
        "store verify after SIGKILL: {:?}",
        report.errors
    );
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
