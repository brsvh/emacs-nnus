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

//! `nnusctl ping` IPC handshake and payload echo client.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use nnus_core::XdgPaths;
use nnus_proto::{
    ErrorEnvelope, FrameKind, HelloParams, HelloResult,
    MAX_BLOB_BYTES, PROTOCOL_VERSION, PingMode, PingParams,
    PingResult, RawFrame, RequestEnvelope, ResponseEnvelope,
    STAGE_THRESHOLD_BYTES,
};
use serde::Serialize;

static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

/// Options parsed for `nnusctl ping`.
#[derive(Debug, Clone)]
pub(crate) struct PingOptions {
    pub(crate) socket: Option<PathBuf>,
    pub(crate) bytes: usize,
    pub(crate) mode: PingMode,
    pub(crate) json: bool,
}

/// Structured output emitted by `nnusctl ping --json`.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct PingReport {
    pub(crate) ok: bool,
    pub(crate) server: String,
    pub(crate) proto: u32,
    pub(crate) pid: u32,
    pub(crate) bytes: usize,
    pub(crate) mode: String,
    pub(crate) stage_enabled: bool,
    pub(crate) stage_dir: Option<String>,
    pub(crate) rtt_us: u64,
}

/// Resolve default `nnusd` Unix socket path when `--socket` is
/// omitted (never falls back to `/tmp`).
pub(crate) fn resolve_socket_path(
    explicit: Option<&Path>,
) -> io::Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    let xdg = XdgPaths::from_env()
        .map_err(|e| io::Error::other(e.to_string()))?;
    if let Some(rt) = xdg.runtime {
        Ok(rt.socket_file)
    } else {
        Ok(xdg.state_dir.join("run").join("nnusd.sock"))
    }
}

/// IPC client error distinguishing daemon-not-running (exit code 3)
/// from other runtime or protocol errors (exit code 1).
#[derive(Debug)]
pub(crate) enum IpcError {
    DaemonNotRunning(String),
    Other(String),
}

impl IpcError {
    /// Map this IPC error to the CLI exit code (`3` if daemon is not
    /// running, `1` for other runtime errors).
    pub(crate) fn exit_code(&self) -> ExitCode {
        match self {
            Self::DaemonNotRunning(_) => ExitCode::from(3),
            Self::Other(_) => ExitCode::FAILURE,
        }
    }

    /// Return the human-readable error message for `stderr`.
    pub(crate) fn message(&self) -> &str {
        match self {
            Self::DaemonNotRunning(m) | Self::Other(m) => m,
        }
    }
}

impl From<String> for IpcError {
    fn from(value: String) -> Self {
        Self::Other(value)
    }
}

/// Connect to the `nnusd` Unix socket, mapping `NotFound` and
/// `ConnectionRefused` to [`IpcError::DaemonNotRunning`] (exit 3).
pub(crate) fn connect_socket(
    explicit: Option<&Path>,
) -> Result<UnixStream, IpcError> {
    let sock_path = resolve_socket_path(explicit)
        .map_err(|e| IpcError::Other(e.to_string()))?;
    let stream = UnixStream::connect(&sock_path).map_err(|e| {
        let msg = format!(
            "failed connecting to {}: {e}",
            sock_path.display()
        );
        match e.kind() {
            io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused => {
                IpcError::DaemonNotRunning(msg)
            }
            _ => IpcError::Other(msg),
        }
    })?;
    let timeout = Some(Duration::from_secs(10));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);
    Ok(stream)
}

/// Perform `hello` + `ping` against `nnusd` and verify byte-exact
/// echo fidelity.
pub(crate) fn execute(
    opts: &PingOptions,
) -> Result<PingReport, IpcError> {
    if opts.bytes > MAX_BLOB_BYTES {
        return Err(IpcError::Other(format!(
            "--bytes {} exceeds wire limit ({MAX_BLOB_BYTES})",
            opts.bytes
        )));
    }

    let mut stream = connect_socket(opts.socket.as_deref())?;

    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let session = format!("nnusctl-{}-{seq}", std::process::id());
    let hello_params = HelloParams {
        proto: PROTOCOL_VERSION,
        client: format!("nnusctl/{}", nnus_core::PACKAGE_VERSION),
        emacs: None,
        session,
    };

    let started = Instant::now();
    let (hello_val, _) =
        rpc_call(&mut stream, 1, "hello", &hello_params, Vec::new())?;
    let hello: HelloResult = serde_json::from_value(hello_val)
        .map_err(|e| format!("invalid hello response: {e}"))?;

    let payload = make_pattern(opts.bytes);
    let use_stage_req = match opts.mode {
        PingMode::Stage => {
            if hello.stage.is_none() {
                return Err(IpcError::Other(
                    "daemon disabled staging bypass (stage=null)"
                        .to_owned(),
                ));
            }
            true
        }
        PingMode::Inband => false,
        PingMode::Auto => {
            hello.stage.is_some()
                && opts.bytes > STAGE_THRESHOLD_BYTES
        }
    };

    let (req_file, req_blob) = if use_stage_req {
        let Some(stage_dir) = &hello.stage else {
            return Err(IpcError::Other(
                "missing stage directory".to_owned(),
            ));
        };
        let path = PathBuf::from(stage_dir).join("ping-req-2");
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| format!("failed creating stage req: {e}"))?;
        f.write_all(&payload)
            .map_err(|e| format!("failed writing stage req: {e}"))?;
        (Some(path.to_string_lossy().into_owned()), Vec::new())
    } else {
        (None, payload.clone())
    };

    let ping_params = PingParams {
        bytes: opts.bytes,
        mode: opts.mode,
        file: req_file,
    };
    let (ping_val, reply_blob) =
        rpc_call(&mut stream, 2, "ping", &ping_params, req_blob)?;
    let ping: PingResult = serde_json::from_value(ping_val)
        .map_err(|e| format!("invalid ping response: {e}"))?;

    let echoed = if let Some(reply_file) = &ping.file {
        let data = fs::read(reply_file).map_err(|e| {
            format!("failed reading stage reply {reply_file}: {e}")
        })?;
        let _ = fs::remove_file(reply_file);
        data
    } else {
        reply_blob
    };

    if echoed != payload {
        return Err(IpcError::Other(format!(
            "echo mismatch: sent {} bytes, received {} bytes",
            payload.len(),
            echoed.len()
        )));
    }

    let rtt_us = u64::try_from(started.elapsed().as_micros())
        .unwrap_or(u64::MAX);

    Ok(PingReport {
        ok: ping.ok,
        server: hello.server,
        proto: hello.proto,
        pid: ping.pid,
        bytes: ping.bytes,
        mode: ping.mode,
        stage_enabled: hello.stage.is_some(),
        stage_dir: hello.stage,
        rtt_us,
    })
}

/// Perform `hello` (unless `method == "hello"`) and invoke an
/// arbitrary RPC method, returning its decoded JSON result payload.
pub(crate) fn execute_rpc(
    socket: Option<&Path>,
    method: &str,
    params: &serde_json::Value,
) -> Result<serde_json::Value, IpcError> {
    let mut stream = connect_socket(socket)?;
    let req_id = if method == "hello" {
        1
    } else {
        let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let session =
            format!("nnusctl-rpc-{}-{seq}", std::process::id());
        let hello_params = HelloParams {
            proto: PROTOCOL_VERSION,
            client: format!("nnusctl/{}", nnus_core::PACKAGE_VERSION),
            emacs: None,
            session,
        };
        let _ = rpc_call(
            &mut stream,
            1,
            "hello",
            &hello_params,
            Vec::new(),
        )?;
        2
    };
    let (val, _blob) =
        rpc_call(&mut stream, req_id, method, params, Vec::new())?;
    Ok(val)
}

/// Format a human-readable summary line for `nnusctl ping`.
pub(crate) fn write_human(report: &PingReport, out: &mut impl Write) {
    let stage = if report.stage_enabled {
        "tmpfs"
    } else {
        "inband"
    };
    let _ = writeln!(
        out,
        "pong {} proto={} pid={} bytes={} mode={} stage={} rtt={}us",
        report.server,
        report.proto,
        report.pid,
        report.bytes,
        report.mode,
        stage,
        report.rtt_us
    );
}

fn make_pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i & 0xff) as u8).collect()
}

/// Send one framed JSON-RPC request over a connected UDS `stream`
/// and decode its response frame (ignoring intervening events).
pub(crate) fn rpc_call<T: Serialize>(
    stream: &mut UnixStream,
    id: u64,
    method: &str,
    params: &T,
    blob: Vec<u8>,
) -> Result<(serde_json::Value, Vec<u8>), String> {
    let p = serde_json::to_value(params)
        .map_err(|e| format!("failed encoding params: {e}"))?;
    let env = RequestEnvelope {
        i: id,
        m: method.to_owned(),
        p,
    };
    let frame = RawFrame::from_json(FrameKind::Request, &env, blob)
        .map_err(|e| e.to_string())?;
    frame.write_to(stream).map_err(|e| e.to_string())?;

    loop {
        let reply = RawFrame::read_from(stream)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                "daemon closed connection unexpectedly".to_owned()
            })?;

        match reply.kind {
            FrameKind::Event => continue,
            FrameKind::Response => {
                let env: ResponseEnvelope = serde_json::from_slice(
                    &reply.json,
                )
                .map_err(|e| format!("invalid response JSON: {e}"))?;
                if env.i != id {
                    return Err(format!(
                        "mismatched reply id {} (expected {id})",
                        env.i
                    ));
                }
                return Ok((env.r, reply.blob));
            }
            FrameKind::Error => {
                let env: ErrorEnvelope = serde_json::from_slice(
                    &reply.json,
                )
                .map_err(|e| format!("invalid error JSON: {e}"))?;
                return Err(format!("{}: {}", env.e.code, env.e.msg));
            }
            other => {
                return Err(format!(
                    "unexpected reply frame kind {other:?}"
                ));
            }
        }
    }
}
