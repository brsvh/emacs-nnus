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

//! Shared process, socket, temp-directory, and IPC roundtrip helpers
//! for integration tests under `test/`.

use std::env;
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
    RequestEnvelope, ResponseEnvelope,
};
use nnus_store::{StoreReaderPool, StoreWriter};
use serde_json::{Value, json};

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Return the workspace root directory derived from
/// `CARGO_MANIFEST_DIR`.
#[must_use]
pub fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}

/// Locate a compiled workspace binary by environment override or
/// sibling/workspace `target/{debug,release}` directory.
#[must_use]
pub fn find_bin(env_var: &str, name: &str) -> Option<PathBuf> {
    let root = workspace_root();
    if !env_var.is_empty()
        && let Ok(explicit) = env::var(env_var)
    {
        let path = PathBuf::from(explicit);
        if path.is_file() {
            return Some(path);
        }
        let joined = root.join(&path);
        if joined.is_file() {
            return Some(joined);
        }
    }
    if let Ok(exe) = env::current_exe()
        && let Some(profile_dir) = exe.parent().and_then(Path::parent)
    {
        let sibling = profile_dir.join(name);
        if sibling.is_file() {
            return Some(sibling);
        }
        if let Some(target_dir) = profile_dir.parent() {
            for profile in ["release", "debug"] {
                let cand = target_dir.join(profile).join(name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    for profile in ["debug", "release"] {
        let candidate = root.join("target").join(profile).join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Locate `nnusd` or `nnusctl`, returning a descriptive error string
/// when missing.
///
/// # Errors
///
/// Returns an error string if the binary cannot be found.
pub fn find_bin_or_err(name: &str) -> Result<PathBuf, String> {
    let env_key = match name {
        "nnusd" => "NNUSD_BIN",
        "nnusctl" => "NNUSCTL_BIN",
        _ => "",
    };
    find_bin(env_key, name).ok_or_else(|| {
        format!("could not locate built binary '{name}'")
    })
}

/// Locate the built `nnusctl` binary.
#[must_use]
pub fn find_nnusctl() -> Option<PathBuf> {
    find_bin("NNUSCTL_BIN", "nnusctl")
}

/// Create a clean unique test directory under the system temporary
/// directory.
///
/// # Errors
///
/// Returns an error string if directory creation fails.
pub fn temp_dir(
    prefix: &str,
    label: &str,
) -> Result<PathBuf, String> {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = env::temp_dir().join(format!(
        "nnus-{prefix}-{label}-{}-{seq}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

/// RAII guard that kills and reaps a spawned child process on drop.
#[derive(Debug)]
pub struct ChildGuard(pub Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Poll until Unix domain socket `sock` accepts connections or
/// `timeout` expires.
#[must_use]
pub fn wait_for_socket(sock: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if sock.exists() && UnixStream::connect(sock).is_ok() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    false
}

/// Create a clean unique test directory with `0700` permissions.
///
/// # Errors
///
/// Returns an error string if directory creation or chmod fails.
pub fn secure_temp_dir(
    prefix: &str,
    label: &str,
) -> Result<PathBuf, String> {
    let dir = temp_dir(prefix, label)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
        .map_err(|e| e.to_string())?;
    Ok(dir)
}

/// Managed foreground `nnusd` test process with optional directory
/// cleanup on drop.
#[derive(Debug)]
pub struct TestDaemon {
    child: Child,
    cleanup_dir: Option<PathBuf>,
}

impl TestDaemon {
    /// Spawn `nnusd --foreground` isolated inside `dir` and wait for
    /// `sock` to accept connections.
    ///
    /// # Errors
    ///
    /// Returns an error string if `nnusd` cannot be located, exits
    /// early, or fails to bind `sock` within 5 seconds.
    pub fn start(
        dir: &Path,
        db: &Path,
        config: Option<&Path>,
        sock: &Path,
        cleanup_on_drop: bool,
    ) -> Result<Self, String> {
        let nnusd = find_bin("NNUSD", "nnusd")
            .ok_or_else(|| "missing nnusd binary".to_owned())?;
        let state_dir = dir.join("state");
        fs::create_dir_all(&state_dir).map_err(|e| e.to_string())?;
        let _ = fs::remove_file(sock);

        let mut cmd = Command::new(nnusd);
        cmd.arg("--foreground")
            .arg("--socket")
            .arg(sock)
            .arg("--db")
            .arg(db);
        if let Some(cfg) = config {
            cmd.arg("--config").arg(cfg);
        }
        let mut child = cmd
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
        while Instant::now() < deadline {
            if sock.exists() && UnixStream::connect(sock).is_ok() {
                return Ok(Self {
                    child,
                    cleanup_dir: cleanup_on_drop
                        .then(|| dir.to_path_buf()),
                });
            }
            if let Some(st) =
                child.try_wait().map_err(|e| e.to_string())?
            {
                return Err(format!("nnusd exited early: {st}"));
            }
            thread::sleep(Duration::from_millis(15));
        }
        let _ = child.kill();
        let _ = child.wait();
        Err("timed out waiting for nnusd socket".to_owned())
    }

    /// Terminate and reap the daemon child process immediately.
    pub fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for TestDaemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(dir) = &self.cleanup_dir {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// Synchronous UDS JSON-RPC client for `nnusd` integration tests that
/// buffers unsolicited event frames for later inspection.
#[derive(Debug)]
pub struct RpcClient {
    stream: UnixStream,
    next_id: u64,
    pending_events: Vec<(String, Value)>,
}

impl RpcClient {
    /// Connect to `sock`, configure I/O timeouts, and complete the
    /// `hello` handshake.
    ///
    /// # Errors
    ///
    /// Returns an error string on connect or `hello` failure.
    pub fn connect(
        sock: &Path,
        client_name: &str,
        session: &str,
    ) -> Result<Self, String> {
        let stream = UnixStream::connect(sock)
            .map_err(|e| format!("connect {sock:?}: {e}"))?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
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
                "client": client_name,
                "session": session,
                "stage": false,
            }),
        )?;
        Ok(cli)
    }

    fn read_frame(&mut self) -> Result<RawFrame, String> {
        let mut hbuf = [0u8; HEADER_LEN];
        self.stream
            .read_exact(&mut hbuf)
            .map_err(|e| e.to_string())?;
        let hdr =
            FrameHeader::decode(&hbuf).map_err(|e| e.to_string())?;
        let mut jbuf = vec![0u8; hdr.json_len];
        self.stream
            .read_exact(&mut jbuf)
            .map_err(|e| e.to_string())?;
        let mut bbuf = vec![0u8; hdr.blob_len];
        if hdr.blob_len > 0 {
            self.stream
                .read_exact(&mut bbuf)
                .map_err(|e| e.to_string())?;
        }
        Ok(RawFrame {
            kind: hdr.kind,
            json: jbuf,
            blob: bbuf,
        })
    }

    /// Invoke `method` with `params` and return the result value `r`.
    ///
    /// # Errors
    ///
    /// Returns an error string if the daemon replies with an error
    /// frame or an I/O failure occurs.
    pub fn call(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<Value, String> {
        let (kind, val) = self.call_raw(method, params)?;
        if kind != FrameKind::Response {
            return Err(format!("RPC {method} error: {val}"));
        }
        Ok(val.get("r").cloned().unwrap_or(Value::Null))
    }

    /// Invoke `method` with `params` and return the raw reply frame
    /// kind and decoded JSON envelope.
    ///
    /// # Errors
    ///
    /// Returns an error string on I/O or decoding failure.
    pub fn call_raw(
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
            let f = self.read_frame()?;
            let val: Value = serde_json::from_slice(&f.json)
                .map_err(|e| e.to_string())?;
            if f.kind == FrameKind::Event {
                let topic =
                    val["m"].as_str().unwrap_or_default().to_owned();
                self.pending_events.push((topic, val["p"].clone()));
                continue;
            }
            if val.get("i").and_then(Value::as_u64) == Some(id) {
                return Ok((f.kind, val));
            }
        }
    }

    /// Invoke `method` with `params` and return both the JSON
    /// result object and any trailing binary blob bytes.
    ///
    /// # Errors
    ///
    /// Returns an error string if the daemon replies with an error
    /// frame or an I/O failure occurs.
    pub fn call_with_blob(
        &mut self,
        method: &str,
        params: Value,
    ) -> Result<(Value, Vec<u8>), String> {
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
            let f = self.read_frame()?;
            let val: Value = serde_json::from_slice(&f.json)
                .map_err(|e| e.to_string())?;
            if f.kind == FrameKind::Event {
                let topic =
                    val["m"].as_str().unwrap_or_default().to_owned();
                self.pending_events.push((topic, val["p"].clone()));
                continue;
            }
            if val.get("i").and_then(Value::as_u64) == Some(id) {
                if f.kind != FrameKind::Response {
                    return Err(format!("RPC {method} error: {val}"));
                }
                return Ok((
                    val.get("r").cloned().unwrap_or(Value::Null),
                    f.blob,
                ));
            }
        }
    }

    /// Invoke `method` with `params` and an outgoing binary `blob`,
    /// returning both the JSON result object and any reply blob.
    ///
    /// # Errors
    ///
    /// Returns an error string if the daemon replies with an error
    /// frame or an I/O failure occurs.
    pub fn call_sending_blob(
        &mut self,
        method: &str,
        params: Value,
        blob: &[u8],
    ) -> Result<(Value, Vec<u8>), String> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({ "i": id, "m": method, "p": params });
        let frame = RawFrame::from_json(
            FrameKind::Request,
            &payload,
            blob.to_vec(),
        )
        .map_err(|e| e.to_string())?;
        let mut wire = Vec::new();
        frame.encode_into(&mut wire).map_err(|e| e.to_string())?;
        self.stream.write_all(&wire).map_err(|e| e.to_string())?;
        self.stream.flush().map_err(|e| e.to_string())?;

        loop {
            let f = self.read_frame()?;
            let val: Value = serde_json::from_slice(&f.json)
                .map_err(|e| e.to_string())?;
            if f.kind == FrameKind::Event {
                let topic =
                    val["m"].as_str().unwrap_or_default().to_owned();
                self.pending_events.push((topic, val["p"].clone()));
                continue;
            }
            if val.get("i").and_then(Value::as_u64) == Some(id) {
                if f.kind != FrameKind::Response {
                    return Err(format!("RPC {method} error: {val}"));
                }
                return Ok((
                    val.get("r").cloned().unwrap_or(Value::Null),
                    f.blob,
                ));
            }
        }
    }

    /// Wait up to `timeout` for a buffered or incoming event with
    /// matching `topic` satisfying `pred`.
    ///
    /// # Errors
    ///
    /// Returns an error string on timeout or I/O failure.
    pub fn wait_event<F>(
        &mut self,
        topic: &str,
        mut pred: F,
        timeout: Duration,
    ) -> Result<Value, String>
    where
        F: FnMut(&Value) -> bool,
    {
        if let Some(pos) = self
            .pending_events
            .iter()
            .position(|(t, p)| t == topic && pred(p))
        {
            return Ok(self.pending_events.remove(pos).1);
        }
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let f = self.read_frame()?;
            let val: Value = serde_json::from_slice(&f.json)
                .map_err(|e| e.to_string())?;
            if f.kind == FrameKind::Event {
                let ev_topic =
                    val["m"].as_str().unwrap_or_default().to_owned();
                let payload = val["p"].clone();
                if ev_topic == topic && pred(&payload) {
                    return Ok(payload);
                }
                self.pending_events.push((ev_topic, payload));
            }
        }
        Err(format!("timed out waiting for event '{topic}'"))
    }

    /// Wait up to `timeout` for background `job` to reach terminal
    /// `"done"` state via `job.state` push events.
    ///
    /// # Errors
    ///
    /// Returns an error string on timeout, I/O error, or `"failed"`
    /// job terminal state.
    pub fn wait_job_done(
        &mut self,
        job: u64,
        timeout: Duration,
    ) -> Result<(), String> {
        let ev = self.wait_event(
            "job.state",
            |p| {
                p["job"].as_u64() == Some(job)
                    && matches!(
                        p["state"].as_str(),
                        Some("done" | "failed")
                    )
            },
            timeout,
        )?;
        if ev["state"].as_str() != Some("done") {
            return Err(format!("job {job} failed: {ev}"));
        }
        Ok(())
    }
}

/// Perform one synchronous JSON-RPC request/response roundtrip over
/// `stream`, skipping any unsolicited event frames.
///
/// # Errors
///
/// Returns an error string on I/O, framing, or non-response frames.
pub fn rpc_roundtrip(
    stream: &mut UnixStream,
    id: u64,
    method: &str,
    params: Value,
) -> Result<(Value, Vec<u8>), String> {
    let env = RequestEnvelope {
        i: id,
        m: method.to_owned(),
        p: params,
    };
    let frame = RawFrame::from_json(FrameKind::Request, &env, vec![])
        .map_err(|e| e.to_string())?;
    frame.write_to(stream).map_err(|e| e.to_string())?;
    let reply = loop {
        let f = RawFrame::read_from(stream)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "EOF from nnusd".to_owned())?;
        if f.kind == FrameKind::Event {
            continue;
        }
        break f;
    };
    if reply.kind != FrameKind::Response {
        return Err(format!(
            "unexpected frame kind {:?}: {}",
            reply.kind,
            String::from_utf8_lossy(&reply.json)
        ));
    }
    let resp: ResponseEnvelope = serde_json::from_slice(&reply.json)
        .map_err(|e| e.to_string())?;
    Ok((resp.r, reply.blob))
}

/// Async helper that opens a shared `(StoreWriter, StoreReaderPool)`
/// for `db`, executes `f`, and cleanly shuts down the writer.
///
/// # Errors
///
/// Propagates store open, callback, or shutdown errors.
pub async fn with_test_store<F, Fut, T>(
    db: &Path,
    f: F,
) -> Result<T, nnus_sync::SyncError>
where
    F: FnOnce(StoreWriter, StoreReaderPool) -> Fut,
    Fut:
        std::future::Future<Output = Result<T, nnus_sync::SyncError>>,
{
    let db_owned = db.to_path_buf();
    let writer = tokio::task::spawn_blocking(move || {
        StoreWriter::open(&db_owned)
    })
    .await
    .map_err(|e| nnus_sync::SyncError::Task(e.to_string()))??;
    let readers = StoreReaderPool::new(db.to_path_buf(), 4);
    let res = f(writer.clone(), readers).await;
    let shutdown_res =
        tokio::task::spawn_blocking(move || writer.shutdown())
            .await
            .map_err(|e| nnus_sync::SyncError::Task(e.to_string()))?;
    let val = res?;
    shutdown_res?;
    Ok(val)
}
