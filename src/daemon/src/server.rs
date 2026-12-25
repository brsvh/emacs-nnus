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

//! Async Unix domain socket IPC server for `nnusd`.

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use nnus_proto::{
    ErrorBody, ErrorEnvelope, FrameHeader, FrameKind, HEADER_LEN,
    HelloParams, HelloResult, MAX_BLOB_BYTES, PROTOCOL_VERSION,
    PingMode, PingParams, PingResult, ProtoError, RawFrame,
    RequestEnvelope, ResponseEnvelope, STAGE_THRESHOLD_BYTES,
    is_valid_session_id,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::runtime::{DaemonPaths, InstanceLock, SessionStage};

const MAX_CONCURRENT_SESSIONS: usize = 64;

#[derive(Debug)]
struct ServerState {
    stage_root: Option<PathBuf>,
}

/// Bind the Unix domain socket, accept sessions, and shut down
/// gracefully when `shutdown_rx` signals `true`.
pub(crate) async fn serve(
    paths: DaemonPaths,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let _lock = InstanceLock::acquire(&paths)?;
    let listener = UnixListener::bind(&paths.socket_file)?;
    fs::set_permissions(
        &paths.socket_file,
        fs::Permissions::from_mode(0o600),
    )?;

    info!(
        socket = %paths.socket_file.display(),
        stage = ?paths.stage_root,
        quota = ?paths.stage_quota_bytes,
        "nnusd listening"
    );

    let state = Arc::new(ServerState {
        stage_root: paths.stage_root.clone(),
    });
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_SESSIONS));
    let mut tasks = JoinSet::new();

    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        let Ok(permit) =
                            Arc::clone(&permits).try_acquire_owned()
                        else {
                            warn!("session limit reached; rejecting");
                            drop(stream);
                            continue;
                        };
                        let st = Arc::clone(&state);
                        let rx = shutdown_rx.clone();
                        tasks.spawn(async move {
                            let _permit = permit;
                            handle_connection(stream, st, rx).await;
                        });
                    }
                    Err(err) => {
                        warn!(error = %err, "UDS accept failed");
                    }
                }
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }

    info!("nnusd shutting down");
    tasks.abort_all();
    let drain = async { while tasks.join_next().await.is_some() {} };
    let _ = tokio::time::timeout(Duration::from_secs(2), drain).await;
    Ok(())
}

async fn handle_connection(
    mut stream: UnixStream,
    state: Arc<ServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut session_stage: Option<Arc<SessionStage>> = None;

    loop {
        let frame_res = tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            res = read_frame(&mut stream) => res,
        };

        let frame = match frame_res {
            Ok(Some(f)) => f,
            Ok(None) => {
                debug!("client disconnected cleanly");
                break;
            }
            Err(err) => {
                warn!(error = %err, "protocol error; closing stream");
                let code = match err {
                    ProtoError::JsonTooLarge(_) => "json_too_large",
                    ProtoError::BlobTooLarge(_) => "blob_too_large",
                    _ => "protocol_error",
                };
                let _ = write_error(
                    &mut stream,
                    None,
                    code,
                    &err.to_string(),
                )
                .await;
                break;
            }
        };

        if frame.kind != FrameKind::Request {
            let _ = write_error(
                &mut stream,
                None,
                "invalid_kind",
                "expected request frame ('q')",
            )
            .await;
            break;
        }

        let req: RequestEnvelope =
            match serde_json::from_slice(&frame.json) {
                Ok(r) => r,
                Err(err) => {
                    let _ = write_error(
                        &mut stream,
                        None,
                        "invalid_json",
                        &err.to_string(),
                    )
                    .await;
                    break;
                }
            };

        let reply =
            dispatch(req, frame.blob, &state, &mut session_stage)
                .await;

        if let Err(err) = write_frame(&mut stream, &reply).await {
            debug!(error = %err, "failed writing reply frame");
            break;
        }
    }

    if let Some(stage) = session_stage.take() {
        let _ =
            tokio::task::spawn_blocking(move || drop(stage)).await;
    }
}

async fn dispatch(
    req: RequestEnvelope,
    blob: Vec<u8>,
    state: &ServerState,
    session_stage: &mut Option<Arc<SessionStage>>,
) -> RawFrame {
    match req.m.as_str() {
        "hello" => {
            handle_hello(req.i, req.p, state, session_stage).await
        }
        "ping" => {
            handle_ping(req.i, req.p, blob, session_stage.as_ref())
                .await
        }
        other => error_frame(
            Some(req.i),
            "unknown_method",
            format!("unknown method '{other}'"),
        ),
    }
}

async fn handle_hello(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
    session_stage: &mut Option<Arc<SessionStage>>,
) -> RawFrame {
    let params: HelloParams = match serde_json::from_value(params_val)
    {
        Ok(p) => p,
        Err(err) => {
            return error_frame(
                Some(id),
                "invalid_params",
                format!("invalid hello params: {err}"),
            );
        }
    };

    if params.proto != PROTOCOL_VERSION {
        return error_frame(
            Some(id),
            "unsupported_proto",
            format!(
                "unsupported protocol version {} (expected {})",
                params.proto, PROTOCOL_VERSION
            ),
        );
    }

    if !is_valid_session_id(&params.session) {
        return error_frame(
            Some(id),
            "invalid_session",
            "session id must be 1..=64 ASCII [A-Za-z0-9_-]"
                .to_owned(),
        );
    }

    if let Some(prev) = session_stage.take() {
        let _ = tokio::task::spawn_blocking(move || drop(prev)).await;
    }

    let mut stage_path = None;
    let mut caps = vec!["ping".to_owned()];

    if let Some(root) = state.stage_root.clone() {
        let sess = params.session.clone();
        match tokio::task::spawn_blocking(move || {
            SessionStage::create(&root, &sess)
        })
        .await
        {
            Ok(Ok(stage)) => {
                stage_path =
                    Some(stage.dir().to_string_lossy().into_owned());
                *session_stage = Some(Arc::new(stage));
                caps.push("stage".to_owned());
            }
            Ok(Err(err)) => {
                warn!(error = %err, "failed to create session stage");
            }
            Err(err) => {
                warn!(error = %err, "stage init task failed");
            }
        }
    }

    let result = HelloResult {
        server: format!("nnusd/{}", nnus_core::PACKAGE_VERSION),
        proto: PROTOCOL_VERSION,
        stage: stage_path,
        stage_threshold: STAGE_THRESHOLD_BYTES,
        max_blob: MAX_BLOB_BYTES,
        caps,
    };
    response_frame(id, &result, Vec::new())
}

async fn handle_ping(
    id: u64,
    params_val: serde_json::Value,
    blob: Vec<u8>,
    session_stage: Option<&Arc<SessionStage>>,
) -> RawFrame {
    let params: PingParams = match serde_json::from_value(params_val)
    {
        Ok(p) => p,
        Err(err) => {
            return error_frame(
                Some(id),
                "invalid_params",
                format!("invalid ping params: {err}"),
            );
        }
    };

    if params.bytes > MAX_BLOB_BYTES {
        return error_frame(
            Some(id),
            "payload_too_large",
            format!(
                "requested {} bytes exceeds max {}",
                params.bytes, MAX_BLOB_BYTES
            ),
        );
    }

    let payload = if let Some(file_str) = params.file {
        let Some(stage) = session_stage.cloned() else {
            return error_frame(
                Some(id),
                "stage_unavailable",
                "staging bypass is disabled for this session"
                    .to_owned(),
            );
        };
        let path = PathBuf::from(file_str);
        match tokio::task::spawn_blocking(move || {
            stage.read_and_remove(&path)
        })
        .await
        {
            Ok(Ok(data)) => data,
            Ok(Err(err)) => {
                return error_frame(
                    Some(id),
                    "stage_read_error",
                    format!("failed reading stage file: {err}"),
                );
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    "internal_error",
                    format!("stage read task failed: {err}"),
                );
            }
        }
    } else if !blob.is_empty() || params.bytes == 0 {
        blob
    } else {
        vec![0u8; params.bytes]
    };

    let len = payload.len();
    let use_stage = match params.mode {
        PingMode::Stage => {
            if session_stage.is_none() {
                return error_frame(
                    Some(id),
                    "stage_unavailable",
                    "staging bypass is disabled for this session"
                        .to_owned(),
                );
            }
            true
        }
        PingMode::Inband => false,
        PingMode::Auto => {
            session_stage.is_some() && len > STAGE_THRESHOLD_BYTES
        }
    };

    if use_stage {
        let Some(stage) = session_stage.cloned() else {
            return error_frame(
                Some(id),
                "stage_unavailable",
                "staging bypass is disabled for this session"
                    .to_owned(),
            );
        };
        let fname = format!("ping-reply-{id}");
        match tokio::task::spawn_blocking(move || {
            stage.write_file(&fname, &payload)
        })
        .await
        {
            Ok(Ok(path)) => {
                let res = PingResult {
                    ok: true,
                    bytes: len,
                    mode: "stage".to_owned(),
                    file: Some(path.to_string_lossy().into_owned()),
                    pid: std::process::id(),
                };
                response_frame(id, &res, Vec::new())
            }
            Ok(Err(err)) => error_frame(
                Some(id),
                "stage_write_error",
                format!("failed writing stage reply: {err}"),
            ),
            Err(err) => error_frame(
                Some(id),
                "internal_error",
                format!("stage write task failed: {err}"),
            ),
        }
    } else {
        let res = PingResult {
            ok: true,
            bytes: len,
            mode: "inband".to_owned(),
            file: None,
            pid: std::process::id(),
        };
        response_frame(id, &res, payload)
    }
}

async fn read_frame(
    stream: &mut UnixStream,
) -> Result<Option<RawFrame>, ProtoError> {
    let mut hdr_buf = [0u8; HEADER_LEN];
    let mut read = 0usize;
    while read < HEADER_LEN {
        let n = stream.read(&mut hdr_buf[read..]).await?;
        if n == 0 {
            if read == 0 {
                return Ok(None);
            }
            return Err(ProtoError::UnexpectedEof);
        }
        read += n;
    }

    let header = FrameHeader::decode(&hdr_buf)?;
    let mut json = vec![0u8; header.json_len];
    stream.read_exact(&mut json).await.map_err(map_eof)?;
    let mut blob = vec![0u8; header.blob_len];
    stream.read_exact(&mut blob).await.map_err(map_eof)?;

    Ok(Some(RawFrame {
        kind: header.kind,
        json,
        blob,
    }))
}

fn map_eof(err: io::Error) -> ProtoError {
    if err.kind() == io::ErrorKind::UnexpectedEof {
        ProtoError::UnexpectedEof
    } else {
        ProtoError::Io(err)
    }
}

async fn write_frame(
    stream: &mut UnixStream,
    frame: &RawFrame,
) -> Result<(), ProtoError> {
    let hdr = frame.header()?.encode()?;
    stream.write_all(&hdr).await?;
    stream.write_all(&frame.json).await?;
    if !frame.blob.is_empty() {
        stream.write_all(&frame.blob).await?;
    }
    stream.flush().await?;
    Ok(())
}

async fn write_error(
    stream: &mut UnixStream,
    id: Option<u64>,
    code: &str,
    msg: &str,
) -> Result<(), ProtoError> {
    let frame = error_frame(id, code, msg.to_owned());
    write_frame(stream, &frame).await
}

fn response_frame<T: serde::Serialize>(
    id: u64,
    result: &T,
    blob: Vec<u8>,
) -> RawFrame {
    let r = match serde_json::to_value(result) {
        Ok(v) => v,
        Err(err) => {
            return error_frame(
                Some(id),
                "internal_error",
                format!("serialization failed: {err}"),
            );
        }
    };
    let env = ResponseEnvelope { i: id, r };
    RawFrame::from_json(FrameKind::Response, &env, blob)
        .unwrap_or_else(|err| {
            error_frame(
                Some(id),
                "internal_error",
                format!("frame encoding failed: {err}"),
            )
        })
}

fn error_frame(id: Option<u64>, code: &str, msg: String) -> RawFrame {
    let env = ErrorEnvelope {
        i: id,
        e: ErrorBody {
            code: code.to_owned(),
            msg,
            data: None,
        },
    };
    let json = serde_json::to_vec(&env).unwrap_or_else(|_| {
        br#"{"e":{"code":"internal_error","msg":"encode failed"}}"#
            .to_vec()
    });
    RawFrame {
        kind: FrameKind::Error,
        json,
        blob: Vec::new(),
    }
}
