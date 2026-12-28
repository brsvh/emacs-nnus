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
//!
//! # Concurrency and Anti-HOL Architecture
//!
//! - Enforces single-instance exclusivity via [`InstanceLock`]
//!   (`flock`) and creates the Unix socket with mode `0600`.
//! - Accepts up to `MAX_CONCURRENT_SESSIONS` (64) concurrent clients
//!   via a global semaphore.
//! - After the mandatory `hello` handshake, each connection spawns
//!   per-request tasks bounded by `MAX_IN_FLIGHT_PER_CONN` (16) and
//!   routes responses plus rate-limited server events through a
//!   dedicated writer task so slow network/maintenance RPCs never
//!   head-of-line block local queries (`ping`, `group.list`,
//!   `view.window`, `marks.apply`).
//! - On `SIGINT`/`SIGTERM`, signals the index and maintenance
//!   workers, drains active connections with bounded timeouts,
//!   evicts idle NNTP sockets, shuts down `StoreWriter`, and removes
//!   all per-session `tmpfs` staging directories.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use nnus_proto::{
    FrameHeader, FrameKind, HEADER_LEN, HelloParams, HelloResult,
    MAX_BLOB_BYTES, PROTOCOL_VERSION, PingMode, PingParams,
    PingResult, ProtoError, RawFrame, RequestEnvelope, RpcErrorCode,
    STAGE_THRESHOLD_BYTES, is_valid_session_id,
};
use nnus_sync::{
    BackendHub, FeedHttpClient, NntpRuntime,
    sync_declarative_feeds_to_store,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{
    Mutex as AsyncMutex, Semaphore, broadcast, mpsc, watch,
};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::errors::{error_frame, response_frame};
use crate::events::EventHub;
use crate::jobs::{JobCoordinator, spawn_periodic_scheduler};
use crate::rpc::{MethodRegistry, RequestContext};
use crate::runtime::{DaemonPaths, InstanceLock};
use crate::search::spawn_index_worker;
use crate::stage::StageManager;
use crate::state::{
    DaemonState, MaintTask, RuntimePolicyState, StoreHandles,
    WorkerHub,
};
use crate::views::ViewManager;

const MAX_CONCURRENT_SESSIONS: usize = 64;
const MAX_IN_FLIGHT_PER_CONN: usize = 16;

/// Bind the Unix domain socket, accept sessions, and shut down
/// gracefully when `shutdown_rx` signals `true`.
pub(crate) async fn serve(
    paths: DaemonPaths,
    mut shutdown_rx: watch::Receiver<bool>,
) -> io::Result<()> {
    let nntp = Arc::new(
        NntpRuntime::load_from_path(&paths.config_file).map_err(
            |err| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "failed loading {}: {err}",
                        paths.config_file.display()
                    ),
                )
            },
        )?,
    );

    let _lock = InstanceLock::acquire(&paths)?;

    // Sync config.toml server definitions and sweep unpromoted
    // ephemeral foreign browse servers from prior crashes before
    // binding the UDS listener so clients observe a clean state.
    let store = StoreHandles::new(paths.meta_db_file.clone(), None);
    let has_cfg_servers = !nntp.config().servers.is_empty();
    let has_cfg_feeds = !nntp.config().feeds.is_empty();
    if has_cfg_servers || has_cfg_feeds || paths.meta_db_file.exists()
    {
        let store_init = store.clone();
        let rt_for_sync = Arc::clone(&nntp);
        let (synced, synced_feeds, swept) =
            tokio::task::spawn_blocking(
                move || -> Result<(usize, usize, usize), io::Error> {
                let w = store_init
                    .writer()
                    .map_err(|(_, m)| io::Error::other(m))?;
                let n = if has_cfg_servers {
                    rt_for_sync.sync_servers_to_store(&w).map_err(
                        |e| io::Error::other(e.to_string()),
                    )?
                } else {
                    0
                };
                let f = if has_cfg_feeds {
                    let feeds_cfg = rt_for_sync.config().feeds;
                    store_init
                        .with_reader(|r| {
                            sync_declarative_feeds_to_store(
                                &w, r, &feeds_cfg,
                            )
                            .map_err(|e| {
                                (
                                    RpcErrorCode::InternalError,
                                    e.to_string(),
                                )
                            })
                        })
                        .map_err(|(_, m)| io::Error::other(m))?
                } else {
                    0
                };
                let swept = w
                    .sweep_ephemeral_servers()
                    .map_err(|e| io::Error::other(e.to_string()))?;
                Ok((n, f, swept))
            },
        )
        .await
        .map_err(|e| io::Error::other(e.to_string()))??;
        if synced > 0 || synced_feeds > 0 || swept > 0 {
            info!(
                servers = synced,
                feeds = synced_feeds,
                swept_ephemeral = swept,
                config = %paths.config_file.display(),
                "synced server and feed definitions to store"
            );
        }
    }

    let listener = UnixListener::bind(&paths.socket_file)?;
    fs::set_permissions(
        &paths.socket_file,
        fs::Permissions::from_mode(0o600),
    )?;

    let stage = Arc::new(StageManager::new(
        paths.stage_root.clone(),
        paths.stage_global_quota_bytes,
        paths.stage_session_quota_override,
    ));
    stage.sweep_stale_sessions();

    info!(
        socket = %paths.socket_file.display(),
        db = %paths.meta_db_file.display(),
        stage = ?paths.stage_root,
        global_quota = ?paths.stage_global_quota_bytes,
        "nnusd listening"
    );

    // Isolate low-priority background maintenance (pack compaction,
    // heavy expiry sweeps) on a single dedicated OS thread so it
    // never starves tokio's general `spawn_blocking` read pool.
    let (maint_tx, maint_rx) =
        std::sync::mpsc::sync_channel::<MaintTask>(32);
    let maint_join = std::thread::Builder::new()
        .name("nnus-maint-worker".to_owned())
        .spawn(move || {
            for task in maint_rx {
                (task.0)();
            }
        })
        .ok();

    let initial_plugged = nntp.config().agent.plugged;
    let (config_reload_tx, config_reload_rx) = watch::channel(0u64);
    let state = Arc::new(DaemonState {
        store,
        backends: BackendHub::with_nntp(nntp),
        feed_client: FeedHttpClient::new(),
        workers: WorkerHub::new(Some(maint_tx)),
        policy: RuntimePolicyState::new(
            config_reload_tx,
            initial_plugged,
        ),
        cache_pack_dir: paths.cache_pack_dir.clone(),
        persistent_dir: paths.persistent_dir.clone(),
        index_dir: paths.index_dir.clone(),
        config_file: paths.config_file.clone(),
        stage,
        restore_lock: Arc::new(AsyncMutex::new(())),
        article_fetch_locks: Arc::new(StdMutex::new(HashMap::new())),
        jobs: Arc::new(JobCoordinator::new()),
        events: Arc::new(EventHub::new()),
        views: Arc::new(ViewManager::new()),
        registry: MethodRegistry::default_registry(),
    });
    let scheduler_task = spawn_periodic_scheduler(
        Arc::clone(&state),
        config_reload_rx.clone(),
        shutdown_rx.clone(),
    );
    let imap_idle_task = crate::imap_idle::spawn_imap_idle_supervisor(
        Arc::clone(&state),
        config_reload_rx,
        shutdown_rx.clone(),
    );
    let oplog_task = crate::oplog::spawn_oplog_worker(
        Arc::clone(&state),
        shutdown_rx.clone(),
    );
    let index_worker_join = spawn_index_worker(Arc::clone(&state));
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

    // Shutdown order: (1) flip atomic shutdown flag and drop the
    // maintenance channel so workers exit cleanly, (2) drain live
    // UDS tasks with a 2 s cap, (3) evict idle NNTP sockets, and
    // (4) join OS threads, flush StoreWriter, and sweep stage/.
    info!("nnusd shutting down");
    state.workers.shutdown_flag.store(true, Ordering::Release);
    state.notify_index_dirty();
    state.notify_oplog_dirty();
    if let Ok(mut guard) = state.workers.maint_tx.lock() {
        let _ = guard.take();
    }
    let _ =
        tokio::time::timeout(Duration::from_secs(1), scheduler_task)
            .await;
    let _ =
        tokio::time::timeout(Duration::from_secs(2), imap_idle_task)
            .await;
    let _ = tokio::time::timeout(Duration::from_secs(2), oplog_task)
        .await;
    let drain = async { while tasks.join_next().await.is_some() {} };
    if tokio::time::timeout(Duration::from_secs(2), drain)
        .await
        .is_err()
    {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
    state.nntp().evict_all_idle();
    let stage_cleanup = Arc::clone(&state.stage);
    let store_cleanup = state.store.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(h) = index_worker_join {
            let _ = h.join();
        }
        if let Some(h) = maint_join {
            let _ = h.join();
        }
        store_cleanup.shutdown();
        stage_cleanup.drop_all_sessions();
    })
    .await;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActiveSession {
    id: String,
    stage_owned: bool,
}

impl ActiveSession {
    fn stage_id(&self) -> Option<&str> {
        self.stage_owned.then_some(self.id.as_str())
    }
}

async fn handle_connection(
    stream: UnixStream,
    state: Arc<DaemonState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let (mut rd, mut wr) = stream.into_split();
    let (reply_tx, mut reply_rx) = mpsc::channel::<RawFrame>(64);
    let handshaked = Arc::new(AtomicBool::new(false));
    let handshaked_wr = Arc::clone(&handshaked);
    let mut event_rx = state.events.subscribe();

    let writer_task = tokio::spawn(async move {
        use broadcast::error::RecvError;
        loop {
            tokio::select! {
                biased;
                maybe_reply = reply_rx.recv() => {
                    let Some(frame) = maybe_reply else {
                        break;
                    };
                    if write_frame(&mut wr, &frame).await.is_err() {
                        break;
                    }
                }
                ev = event_rx.recv(),
                    if handshaked_wr.load(Ordering::Acquire) =>
                {
                    match ev {
                        Ok(frame) => {
                            if write_frame(&mut wr, &frame)
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(RecvError::Lagged(_)) => {}
                        Err(RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    let mut active_session: Option<ActiveSession> = None;
    let req_permits =
        Arc::new(Semaphore::new(MAX_IN_FLIGHT_PER_CONN));
    let mut in_flight: JoinSet<()> = JoinSet::new();

    loop {
        let frame_res = tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
            Some(_) = in_flight.join_next(),
                if !in_flight.is_empty() =>
            {
                continue;
            }
            res = read_frame(&mut rd) => res,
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
                    ProtoError::JsonTooLarge(_) => {
                        RpcErrorCode::JsonTooLarge
                    }
                    ProtoError::BlobTooLarge(_) => {
                        RpcErrorCode::BlobTooLarge
                    }
                    _ => RpcErrorCode::ProtocolError,
                };
                let _ = reply_tx
                    .send(error_frame(None, code, err.to_string()))
                    .await;
                break;
            }
        };

        if frame.kind != FrameKind::Request {
            let _ = reply_tx
                .send(error_frame(
                    None,
                    RpcErrorCode::InvalidKind,
                    "expected request frame ('q')".to_owned(),
                ))
                .await;
            break;
        }

        let req: RequestEnvelope =
            match serde_json::from_slice(&frame.json) {
                Ok(r) => r,
                Err(err) => {
                    let _ = reply_tx
                        .send(error_frame(
                            None,
                            RpcErrorCode::InvalidJson,
                            err.to_string(),
                        ))
                        .await;
                    break;
                }
            };

        if req.m == "hello" {
            // Drain any in-flight handlers before mutating session
            // ownership on re-hello.
            while in_flight.join_next().await.is_some() {}
            let reply = handle_hello(
                req.i,
                req.p,
                &state,
                &mut active_session,
            )
            .await;
            let reply_ok = reply.kind == FrameKind::Response;
            if reply_tx.send(reply).await.is_err() {
                debug!("failed enqueueing hello reply frame");
                break;
            }
            if reply_ok {
                handshaked.store(true, Ordering::Release);
            }
            continue;
        }

        if active_session.is_none() {
            let err = error_frame(
                Some(req.i),
                RpcErrorCode::HelloRequired,
                format!(
                    "must complete hello handshake before '{}'",
                    req.m
                ),
            );
            if reply_tx.send(err).await.is_err() {
                break;
            }
            continue;
        }

        let Some(handler) = state.registry.get(&req.m) else {
            let err = error_frame(
                Some(req.i),
                RpcErrorCode::UnknownMethod,
                format!("unknown method '{}'", req.m),
            );
            if reply_tx.send(err).await.is_err() {
                break;
            }
            continue;
        };

        let Ok(permit) =
            Arc::clone(&req_permits).acquire_owned().await
        else {
            break;
        };
        let st = Arc::clone(&state);
        let tx = reply_tx.clone();
        let sess_id = active_session
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_default();
        let stage_sess = active_session
            .as_ref()
            .and_then(ActiveSession::stage_id)
            .map(str::to_owned);
        let blob = frame.blob;
        in_flight.spawn(async move {
            let _permit = permit;
            let ctx = RequestContext {
                id: req.i,
                state: &st,
                session_id: &sess_id,
                stage_session: stage_sess.as_deref(),
            };
            let reply = handler(ctx, req.p, blob).await;
            let _ = tx.send(reply).await;
        });
    }

    in_flight.abort_all();
    while in_flight.join_next().await.is_some() {}

    drop(reply_tx);
    let _ = writer_task.await;

    if let Some(sess) = active_session.take() {
        state.views.drop_session(&sess.id);
        if sess.stage_owned {
            let mgr = Arc::clone(&state.stage);
            let _ = tokio::task::spawn_blocking(move || {
                mgr.drop_session(&sess.id);
            })
            .await;
        }
    }
}

async fn handle_hello(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
    active_session: &mut Option<ActiveSession>,
) -> RawFrame {
    let params: HelloParams = match serde_json::from_value(params_val)
    {
        Ok(p) => p,
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InvalidParams,
                format!("invalid hello params: {err}"),
            );
        }
    };

    if params.proto != PROTOCOL_VERSION {
        return error_frame(
            Some(id),
            RpcErrorCode::UnsupportedProto,
            format!(
                "unsupported protocol version {} (expected {})",
                params.proto, PROTOCOL_VERSION
            ),
        );
    }

    if !is_valid_session_id(&params.session) {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidSession,
            "session id must be 1..=64 ASCII [A-Za-z0-9_-]"
                .to_owned(),
        );
    }

    let mut stage_path = None;
    let mut caps = vec![
        "ping".to_owned(),
        "article".to_owned(),
        "group".to_owned(),
        "sync".to_owned(),
        "events".to_owned(),
        "view".to_owned(),
    ];

    // Idempotent same-session re-hello: preserve live staged files
    // only when this connection actually owns the stage session,
    // avoiding cross-session access or drop/recreate hijack windows.
    if active_session
        .as_ref()
        .is_some_and(|s| s.id == params.session && s.stage_owned)
    {
        if let Some(dir) = state.stage.session_dir(&params.session) {
            stage_path = Some(dir.to_string_lossy().into_owned());
            caps.push("stage".to_owned());
        }
    } else {
        if state.stage.is_enabled() {
            let mgr = Arc::clone(&state.stage);
            let sess = params.session.clone();
            match tokio::task::spawn_blocking(move || {
                mgr.create_session(&sess)
            })
            .await
            {
                Ok(Ok(Some(dir))) => {
                    stage_path =
                        Some(dir.to_string_lossy().into_owned());
                    caps.push("stage".to_owned());
                }
                Ok(Ok(None)) => {}
                Ok(Err(err))
                    if err.kind() == io::ErrorKind::AlreadyExists =>
                {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::SessionInUse,
                        err.to_string(),
                    );
                }
                Ok(Err(err)) => {
                    warn!(
                        error = %err,
                        "failed to create session stage"
                    );
                }
                Err(err) => {
                    warn!(error = %err, "stage init task failed");
                }
            }
        }

        let next = ActiveSession {
            id: params.session,
            stage_owned: stage_path.is_some(),
        };
        if let Some(prev) = active_session.replace(next) {
            state.views.drop_session(&prev.id);
            if prev.stage_owned {
                let mgr = Arc::clone(&state.stage);
                let _ = tokio::task::spawn_blocking(move || {
                    mgr.drop_session(&prev.id);
                })
                .await;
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

/// Handle `ping`: echo an optional binary payload via `tmpfs`
/// staging or in-band blob to verify IPC framing and bypass mode.
pub(crate) async fn handle_ping(
    id: u64,
    params_val: serde_json::Value,
    blob: Vec<u8>,
    state: &DaemonState,
    session: Option<&str>,
) -> RawFrame {
    let params: PingParams = match serde_json::from_value(params_val)
    {
        Ok(p) => p,
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InvalidParams,
                format!("invalid ping params: {err}"),
            );
        }
    };

    if params.bytes > MAX_BLOB_BYTES {
        return error_frame(
            Some(id),
            RpcErrorCode::PayloadTooLarge,
            format!(
                "requested {} bytes exceeds max {}",
                params.bytes, MAX_BLOB_BYTES
            ),
        );
    }

    let stage_ready =
        session.is_some_and(|s| state.stage.has_session(s));

    let payload = if let Some(file_str) = params.file {
        let Some(sess) = session.filter(|_| stage_ready) else {
            return error_frame(
                Some(id),
                RpcErrorCode::StageUnavailable,
                "staging bypass is disabled for this session"
                    .to_owned(),
            );
        };
        let mgr = Arc::clone(&state.stage);
        let sess_owned = sess.to_owned();
        let path = PathBuf::from(file_str);
        match tokio::task::spawn_blocking(move || {
            mgr.read_and_remove(&sess_owned, &path)
        })
        .await
        {
            Ok(Ok(data)) => data,
            Ok(Err(err)) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StageReadError,
                    format!("failed reading stage file: {err}"),
                );
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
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
            if !stage_ready {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StageUnavailable,
                    "staging bypass is disabled for this session"
                        .to_owned(),
                );
            }
            true
        }
        PingMode::Inband => false,
        PingMode::Auto => stage_ready && len > STAGE_THRESHOLD_BYTES,
    };

    if use_stage {
        let Some(sess) = session else {
            return error_frame(
                Some(id),
                RpcErrorCode::StageUnavailable,
                "staging bypass is disabled for this session"
                    .to_owned(),
            );
        };
        let mgr = Arc::clone(&state.stage);
        let sess_owned = sess.to_owned();
        let fname = format!("ping-reply-{id}");
        match tokio::task::spawn_blocking(move || {
            mgr.write_file(&sess_owned, &fname, &payload)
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
                RpcErrorCode::StageWriteError,
                format!("failed writing stage reply: {err}"),
            ),
            Err(err) => error_frame(
                Some(id),
                RpcErrorCode::InternalError,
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
    stream: &mut OwnedReadHalf,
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
    stream: &mut OwnedWriteHalf,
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

#[cfg(test)]
mod tests {
    use std::path::Path;

    use nnus_proto::ErrorEnvelope;

    use super::*;
    use crate::rpc::HandlerFuture;

    fn test_state(
        dir: &Path,
        stage: Arc<StageManager>,
    ) -> Arc<DaemonState> {
        Arc::new(DaemonState::new_for_tests(dir, stage))
    }

    async fn dispatch(
        req: RequestEnvelope,
        blob: Vec<u8>,
        state: &Arc<DaemonState>,
        active_session: &mut Option<ActiveSession>,
    ) -> RawFrame {
        if req.m == "hello" {
            return handle_hello(req.i, req.p, state, active_session)
                .await;
        }
        if active_session.is_none() {
            return error_frame(
                Some(req.i),
                RpcErrorCode::HelloRequired,
                format!(
                    "must complete hello handshake before '{}'",
                    req.m
                ),
            );
        }
        let Some(handler) = state.registry.get(&req.m) else {
            return error_frame(
                Some(req.i),
                RpcErrorCode::UnknownMethod,
                format!("unknown method '{}'", req.m),
            );
        };
        let sess_id = active_session
            .as_ref()
            .map(|s| s.id.clone())
            .unwrap_or_default();
        let stage_sess = active_session
            .as_ref()
            .and_then(ActiveSession::stage_id)
            .map(str::to_owned);
        let ctx = RequestContext {
            id: req.i,
            state,
            session_id: &sess_id,
            stage_session: stage_sess.as_deref(),
        };
        handler(ctx, req.p, blob).await
    }

    #[tokio::test]
    async fn registry_enforces_handshake_and_routes_methods()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-registry-test-{}",
            std::process::id()
        ));
        let stage = Arc::new(StageManager::new(None, None, None));
        let state = test_state(&dir, stage);
        let mut sess: Option<ActiveSession> = None;

        // Calling any non-hello method before handshake fails.
        let unauth = dispatch(
            RequestEnvelope {
                i: 1,
                m: "ping".to_owned(),
                p: serde_json::json!({"bytes": 8}),
            },
            Vec::new(),
            &state,
            &mut sess,
        )
        .await;
        assert_eq!(unauth.kind, FrameKind::Error);
        let err_env: ErrorEnvelope =
            serde_json::from_slice(&unauth.json)
                .map_err(|e| e.to_string())?;
        assert_eq!(
            err_env.e.code,
            RpcErrorCode::HelloRequired.as_str()
        );

        // Complete handshake.
        let hello = dispatch(
            RequestEnvelope {
                i: 2,
                m: "hello".to_owned(),
                p: serde_json::json!({
                    "proto": PROTOCOL_VERSION,
                    "client": "test",
                    "session": "reg-1"
                }),
            },
            Vec::new(),
            &state,
            &mut sess,
        )
        .await;
        assert_eq!(hello.kind, FrameKind::Response);

        // Registered method succeeds.
        let stats = dispatch(
            RequestEnvelope {
                i: 3,
                m: "stage.stats".to_owned(),
                p: serde_json::json!({}),
            },
            Vec::new(),
            &state,
            &mut sess,
        )
        .await;
        assert_eq!(stats.kind, FrameKind::Response);

        // Unknown method yields unknown_method.
        let unknown = dispatch(
            RequestEnvelope {
                i: 4,
                m: "no.such.method".to_owned(),
                p: serde_json::json!({}),
            },
            Vec::new(),
            &state,
            &mut sess,
        )
        .await;
        assert_eq!(unknown.kind, FrameKind::Error);
        let unk_env: ErrorEnvelope =
            serde_json::from_slice(&unknown.json)
                .map_err(|e| e.to_string())?;
        assert_eq!(
            unk_env.e.code,
            RpcErrorCode::UnknownMethod.as_str()
        );
        Ok(())
    }

    #[tokio::test]
    async fn unowned_session_cannot_hijack_or_drop_other_stage()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-stage-owner-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

        let stage = Arc::new(StageManager::new(
            Some(dir.clone()),
            Some(1024 * 1024),
            Some(512 * 1024),
        ));
        // Client B owns stage session "S1".
        let b_dir = stage
            .create_session("S1")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing stage dir".to_owned())?;
        assert!(b_dir.is_dir());

        let state = test_state(&dir, Arc::clone(&stage));

        // Client A has unowned session "S1" (simulating prior
        // transient create_session failure).
        let mut a_sess = Some(ActiveSession {
            id: "S1".to_owned(),
            stage_owned: false,
        });
        assert_eq!(
            a_sess.as_ref().and_then(ActiveSession::stage_id),
            None
        );

        // Re-hello with "S1" must NOT reuse Client B's stage dir; it
        // must fail with session_in_use.
        let rehello = handle_hello(
            1,
            serde_json::json!({
                "proto": PROTOCOL_VERSION,
                "client": "test",
                "session": "S1"
            }),
            &state,
            &mut a_sess,
        )
        .await;
        assert_eq!(rehello.kind, FrameKind::Error);
        assert!(
            String::from_utf8_lossy(&rehello.json)
                .contains("session_in_use")
        );

        // Switching Client A to "S2" must NOT drop Client B's "S1".
        let sw = handle_hello(
            2,
            serde_json::json!({
                "proto": PROTOCOL_VERSION,
                "client": "test",
                "session": "S2"
            }),
            &state,
            &mut a_sess,
        )
        .await;
        assert_eq!(sw.kind, FrameKind::Response);
        assert!(stage.has_session("S1"));
        assert!(b_dir.is_dir());
        assert!(stage.has_session("S2"));

        stage.drop_all_sessions();
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    fn dispatch_test_slow<'a>(
        ctx: RequestContext<'a>,
        _params: serde_json::Value,
        _blob: Vec<u8>,
    ) -> HandlerFuture<'a> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            response_frame(
                ctx.id,
                &serde_json::json!({"slow": true}),
                Vec::new(),
            )
        })
    }

    #[tokio::test]
    async fn connection_dispatches_slow_and_fast_concurrently()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-conn-conc-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

        let stage = Arc::new(StageManager::new(None, None, None));
        let mut reg = MethodRegistry::default_registry();
        reg.register("test.slow", dispatch_test_slow);
        let state =
            Arc::new(DaemonState::new_for_tests_with_registry(
                &dir, stage, reg,
            ));
        let (server_sock, client_sock) =
            UnixStream::pair().map_err(|e| e.to_string())?;
        let (tx_shut, rx_shut) = watch::channel(false);
        let conn_task = tokio::spawn(handle_connection(
            server_sock,
            state,
            rx_shut,
        ));

        let (mut rd, mut wr) = client_sock.into_split();
        async fn send_req(
            w: &mut OwnedWriteHalf,
            id: u64,
            m: &str,
            p: serde_json::Value,
        ) -> Result<(), String> {
            let f = RawFrame::from_json(
                FrameKind::Request,
                &serde_json::json!({"i": id, "m": m, "p": p}),
                Vec::new(),
            )
            .map_err(|e| e.to_string())?;
            write_frame(w, &f).await.map_err(|e| e.to_string())
        }

        send_req(
            &mut wr,
            1,
            "hello",
            serde_json::json!({
                "proto": PROTOCOL_VERSION,
                "client": "unit",
                "session": "conc-1"
            }),
        )
        .await?;
        let _ =
            read_frame(&mut rd).await.map_err(|e| e.to_string())?;

        let started = std::time::Instant::now();
        send_req(&mut wr, 10, "test.slow", serde_json::json!({}))
            .await?;
        send_req(
            &mut wr,
            11,
            "ping",
            serde_json::json!({"bytes": 0}),
        )
        .await?;

        let first = read_frame(&mut rd)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("eof waiting for first reply")?;
        let first_v: serde_json::Value =
            serde_json::from_slice(&first.json)
                .map_err(|e| e.to_string())?;
        assert_eq!(
            first_v["i"].as_u64(),
            Some(11),
            "fast ping must overtake slow handler"
        );
        assert!(started.elapsed() < Duration::from_millis(150));

        let second = read_frame(&mut rd)
            .await
            .map_err(|e| e.to_string())?
            .ok_or("eof waiting for second reply")?;
        let second_v: serde_json::Value =
            serde_json::from_slice(&second.json)
                .map_err(|e| e.to_string())?;
        assert_eq!(second_v["i"].as_u64(), Some(10));

        drop(wr);
        drop(rd);
        let _ = tx_shut.send(true);
        let _ = conn_task.await;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
