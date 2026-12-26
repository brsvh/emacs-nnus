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

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}

fn find_bin(env_var: &str, name: &str) -> Option<PathBuf> {
    if let Ok(explicit) = env::var(env_var) {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
    }
    let root = workspace_root();
    for profile in ["debug", "release"] {
        let candidate = root.join("target").join(profile).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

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
        let mut cmd = Command::new(nnusd);
        cmd.arg("--foreground")
            .arg("--socket")
            .arg(sock)
            .env("XDG_STATE_HOME", state_dir)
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
