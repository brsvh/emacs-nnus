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
//! for integration tests under `test/rust/tests/`.

use std::env;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use nnus_proto::{
    FrameKind, RawFrame, RequestEnvelope, ResponseEnvelope,
};
use serde_json::Value;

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
