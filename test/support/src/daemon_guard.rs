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

//! Guarded `nnusd` child-process helper for integration tests.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

/// Create an isolated mode-`0700` temporary directory under `base`
/// tagged with `label`, PID, and a monotonic sequence number.
///
/// # Errors
///
/// Returns an error string if creating the directory or setting
/// permissions fails.
pub fn make_temp_dir(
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

/// RAII guard owning a spawned `nnusd` child process and its
/// temporary directory, terminating and cleaning up on drop.
#[derive(Debug)]
pub struct DaemonGuard {
    child: Child,
    cleanup_dir: PathBuf,
}

impl DaemonGuard {
    /// Spawn a foreground `nnusd` instance listening on `sock`
    /// without custom database or configuration overrides.
    ///
    /// # Errors
    ///
    /// Returns an error string if spawning fails or `sock` does not
    /// accept connections within 5 seconds.
    pub fn spawn(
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

    /// Spawn a foreground `nnusd` instance with an optional custom
    /// SQLite database path `db`.
    ///
    /// # Errors
    ///
    /// Returns an error string if spawning fails or `sock` does not
    /// accept connections within 5 seconds.
    pub fn spawn_with_db(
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

    /// Spawn a foreground `nnusd` instance with optional SQLite
    /// `db` and TOML `config` overrides, waiting until `sock` accepts
    /// connections.
    ///
    /// # Errors
    ///
    /// Returns an error string if spawning fails, the daemon exits
    /// early, or `sock` does not become reachable within 5 seconds.
    pub fn spawn_with_config(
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

    /// Send `SIGTERM` to the managed `nnusd` child process and return
    /// its exit status code.
    ///
    /// # Errors
    ///
    /// Returns an error string if converting the child PID or waiting
    /// on the child process fails.
    pub fn stop_gracefully(&mut self) -> Result<i32, String> {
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
