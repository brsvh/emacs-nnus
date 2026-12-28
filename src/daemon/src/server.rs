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

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use nnus_core::{Aid, GroupId};
use nnus_mime::{
    DateFormatMode, DecodeOptions, HeaderDisplayMode, HeaderFoldMode,
    PartKind, QuoteHideMode, WashOptions, classify_raw,
    decode_article, extract_article_part, extract_browse_html_bundle,
    extract_raw_body_bytes, format_mbox_article,
};
use nnus_pack::{PackDict, PackReader};
use nnus_proto::{
    ArticleGetParams, ArticleGetResult, ArticleHeadersWire,
    ArticlePartOpWire, ArticlePartParams, ArticlePartResult,
    ArticlePartWire, ArticleRawParams, ArticleRawResult,
    ArticleSaveFormatWire, ArticleThreadWire, ArticleWashWire,
    FrameHeader, FrameKind, HEADER_LEN, HelloParams, HelloResult,
    MAX_BLOB_BYTES, PROTOCOL_VERSION, PingMode, PingParams,
    PingResult, ProtoError, RawFrame, RequestEnvelope, RpcErrorCode,
    STAGE_THRESHOLD_BYTES, WashDateModeWire, WashHeaderFoldWire,
    WashQuoteHideWire, is_valid_session_id,
};
use nnus_store::{
    MarkAction, SERVER_STATE_DISABLED, SERVER_STATE_OFFLINE,
    StoreReader,
};
use nnus_sync::{BackendHub, NntpRuntime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{
    Mutex as AsyncMutex, Semaphore, broadcast, mpsc, watch,
};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::errors::{error_frame, map_sync_err_code, response_frame};
use crate::events::EventHub;
use crate::jobs::{JobCoordinator, spawn_periodic_scheduler};
use crate::rpc::{MethodRegistry, RequestContext};
use crate::runtime::{DaemonPaths, InstanceLock};
use crate::search::{
    select_article_in_search_view, spawn_index_worker,
};
use crate::stage::{StageManager, StagePinGuard};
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

    let store = StoreHandles::new(paths.meta_db_file.clone(), None);
    let has_cfg_servers = !nntp.config().servers.is_empty();
    if has_cfg_servers || paths.meta_db_file.exists() {
        let store_init = store.clone();
        let rt_for_sync = Arc::clone(&nntp);
        let (synced, swept) = tokio::task::spawn_blocking(
            move || -> Result<(usize, usize), io::Error> {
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
                let swept = w
                    .sweep_ephemeral_servers()
                    .map_err(|e| io::Error::other(e.to_string()))?;
                Ok((n, swept))
            },
        )
        .await
        .map_err(|e| io::Error::other(e.to_string()))??;
        if synced > 0 || swept > 0 {
            info!(
                servers = synced,
                swept_ephemeral = swept,
                config = %paths.config_file.display(),
                "synced server definitions to store"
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
        config_reload_rx,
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

    info!("nnusd shutting down");
    state.workers.shutdown_flag.store(true, Ordering::Release);
    state.notify_index_dirty();
    if let Ok(mut guard) = state.workers.maint_tx.lock() {
        let _ = guard.take();
    }
    let _ =
        tokio::time::timeout(Duration::from_secs(1), scheduler_task)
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

pub(crate) async fn handle_article_raw(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
    session: Option<&str>,
) -> RawFrame {
    let params: ArticleRawParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid article.raw params: {err}"),
                );
            }
        };

    let mgr = Arc::clone(&state.stage);
    let sess = session.map(str::to_owned);
    let aid = params.aid;

    let (loaded, _) =
        match load_or_fetch_article(state, Aid::new(aid), true).await
        {
            Ok(art) => art,
            Err((code, msg)) => {
                return error_frame(Some(id), code, msg);
            }
        };

    let res = tokio::task::spawn_blocking(move || {
        let raw = loaded.raw;
        let len = raw.len();

        let stage_ready =
            sess.as_deref().is_some_and(|s| mgr.has_session(s));
        if stage_ready
            && len > STAGE_THRESHOLD_BYTES
            && let Some(ref s) = sess
        {
            let fname = format!("a{aid}-raw.eml");
            if let Ok(path) = mgr.write_file(s, &fname, &raw) {
                return Ok((
                    ArticleRawResult {
                        aid,
                        bytes: len,
                        mode: "stage".to_owned(),
                        file: Some(
                            path.to_string_lossy().into_owned(),
                        ),
                    },
                    Vec::new(),
                ));
            }
        }

        if len > MAX_BLOB_BYTES {
            return Err((
                RpcErrorCode::PayloadTooLarge,
                format!("article raw size {len} exceeds 64 MiB"),
            ));
        }

        Ok((
            ArticleRawResult {
                aid,
                bytes: len,
                mode: "inband".to_owned(),
                file: None,
            },
            raw,
        ))
    })
    .await;

    match res {
        Ok(Ok((body, blob))) => response_frame(id, &body, blob),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("article.raw task failed: {err}"),
        ),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "single cohesive RPC handler dispatching part ops"
)]
pub(crate) async fn handle_article_part(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session_id: &str,
    stage_session: Option<&str>,
) -> RawFrame {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrd};

    static SAVE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

    let params: ArticlePartParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid article.part params: {err}"),
                );
            }
        };

    let aid = params.aid;
    let op = params.op;
    let dest_opt = params.dest.clone();
    if op == ArticlePartOpWire::Save {
        let valid_dest =
            dest_opt.as_deref().is_some_and(|d| !d.trim().is_empty());
        if !valid_dest {
            return error_frame(
                Some(id),
                RpcErrorCode::InvalidParams,
                "article.part save requires non-empty dest"
                    .to_owned(),
            );
        }
    }

    let (loaded, _) = match load_or_fetch_article(
        state,
        Aid::new(aid),
        params.fetch,
    )
    .await
    {
        Ok(art) => art,
        Err((code, msg)) => {
            return error_frame(Some(id), code, msg);
        }
    };

    let mgr = Arc::clone(&state.stage);
    let sess = stage_session.map(str::to_owned);
    let view_opt = params.view;
    let group_opt = params.group;
    let mark_saved = params.mark_saved;

    let work = tokio::task::spawn_blocking(move || {
        let stage_ready =
            sess.as_deref().is_some_and(|s| mgr.has_session(s));

        if op == ArticlePartOpWire::BrowseHtml {
            if !stage_ready {
                return Err((
                    RpcErrorCode::StageUnavailable,
                    "tmpfs staging is required for browse-html"
                        .to_owned(),
                ));
            }
            let Some(bundle) = extract_browse_html_bundle(
                &loaded.raw,
                params.include_headers,
                params.repair_multipart,
            ) else {
                return Err((
                    RpcErrorCode::NotFound,
                    "article contains no text/html part".to_owned(),
                ));
            };
            let total_bytes: usize = bundle.html.len()
                + bundle
                    .resources
                    .iter()
                    .map(|(_, b)| b.len())
                    .sum::<usize>();
            let quota = mgr.session_quota_bytes();
            if quota > 0 && (total_bytes as u64) > quota {
                let notice = format!(
                    concat!(
                        "[HTML export omitted: {total_bytes} bytes ",
                        "exceeds session staging quota ",
                        "({quota} bytes)]"
                    ),
                    total_bytes = total_bytes,
                    quota = quota
                );
                let nb = notice.into_bytes();
                let nlen = nb.len();
                return Ok((
                    ArticlePartResult {
                        aid,
                        part: params.part,
                        mime: "text/html".to_owned(),
                        name: Some(format!("a{aid}-browse.html")),
                        bytes: total_bytes,
                        mode: "notice".to_owned(),
                        file: None,
                        blob: Some([0, nlen]),
                        saved_marked: false,
                        mflags: None,
                        degraded: true,
                    },
                    nb,
                ));
            }
            let Some(ref s) = sess else {
                return Err((
                    RpcErrorCode::StageUnavailable,
                    "missing stage session".to_owned(),
                ));
            };
            let mut pin =
                StagePinGuard::new(Arc::clone(&mgr), s.clone());
            for (rname, rbytes) in &bundle.resources {
                let _ = mgr.write_file_pinned(
                    s,
                    rname,
                    rbytes,
                    Some(&mut pin),
                );
            }
            let hname = format!("a{aid}-browse.html");
            match mgr.write_file_pinned(
                s,
                &hname,
                &bundle.html,
                Some(&mut pin),
            ) {
                Ok(path) => {
                    return Ok((
                        ArticlePartResult {
                            aid,
                            part: params.part,
                            mime: "text/html".to_owned(),
                            name: Some(hname),
                            bytes: bundle.html.len(),
                            mode: "stage".to_owned(),
                            file: Some(
                                path.to_string_lossy().into_owned(),
                            ),
                            blob: None,
                            saved_marked: false,
                            mflags: None,
                            degraded: false,
                        },
                        Vec::new(),
                    ));
                }
                Err(err)
                    if err.kind() == io::ErrorKind::FileTooLarge =>
                {
                    let notice = format!(
                        concat!(
                            "[HTML export omitted: {bytes} bytes ",
                            "exceeds staging quota]"
                        ),
                        bytes = bundle.html.len()
                    );
                    let nb = notice.into_bytes();
                    let nlen = nb.len();
                    return Ok((
                        ArticlePartResult {
                            aid,
                            part: params.part,
                            mime: "text/html".to_owned(),
                            name: Some(hname),
                            bytes: bundle.html.len(),
                            mode: "notice".to_owned(),
                            file: None,
                            blob: Some([0, nlen]),
                            saved_marked: false,
                            mflags: None,
                            degraded: true,
                        },
                        nb,
                    ));
                }
                Err(err) => {
                    return Err((
                        RpcErrorCode::StageWriteError,
                        format!("failed staging HTML export: {err}"),
                    ));
                }
            }
        }

        // Resolve payload bytes, MIME type, and suggested filename.
        let (part_out, mime, name, bytes) = if let Some(pid) =
            params.part
        {
            let mut opts = DecodeOptions {
                prefer: params.prefer,
                quote_fold: false,
                headers: HeaderDisplayMode::Standard,
                charset: None,
                wash: WashOptions {
                    view_all_parts: params.view_all_parts,
                    repair_multipart: params.repair_multipart,
                    ..WashOptions::default()
                },
            };
            if op == ArticlePartOpWire::AsType
                && params.mime.as_deref().is_some_and(|m| {
                    m.eq_ignore_ascii_case("text/html")
                })
            {
                opts.wash.html_source = true;
            }
            let render_inline = matches!(
                op,
                ArticlePartOpWire::Inline
                    | ArticlePartOpWire::AsType
                    | ArticlePartOpWire::Charset
            );
            let Some(ext) = extract_article_part(
                &loaded.raw,
                pid,
                &opts,
                params.mime.as_deref(),
                params.charset.as_deref(),
                render_inline,
            ) else {
                return Err((
                    RpcErrorCode::NotFound,
                    format!("article {aid} has no MIME part {pid}"),
                ));
            };
            (Some(ext.id), ext.mime, ext.name, ext.bytes)
        } else {
            match params.format {
                ArticleSaveFormatWire::Body => (
                    None,
                    "text/plain".to_owned(),
                    Some(format!("article-{aid}.txt")),
                    extract_raw_body_bytes(&loaded.raw).to_vec(),
                ),
                ArticleSaveFormatWire::Mbox => (
                    None,
                    "application/mbox".to_owned(),
                    Some(format!("article-{aid}.mbox")),
                    format_mbox_article(&loaded.raw),
                ),
                ArticleSaveFormatWire::Raw
                | ArticleSaveFormatWire::Part => (
                    None,
                    "message/rfc822".to_owned(),
                    Some(format!("article-{aid}.eml")),
                    loaded.raw,
                ),
            }
        };

        let byte_len = bytes.len();

        if op == ArticlePartOpWire::Save {
            let dest_str = dest_opt.unwrap_or_default();
            let dest_path = PathBuf::from(&dest_str);
            if dest_path.is_dir() {
                return Err((
                    RpcErrorCode::InvalidParams,
                    format!(
                        "destination '{}' is a directory",
                        dest_path.display()
                    ),
                ));
            }
            if let Some(parent) = dest_path.parent()
                && !parent.as_os_str().is_empty()
                && !parent.exists()
            {
                fs::create_dir_all(parent).map_err(|e| {
                    (
                        RpcErrorCode::InternalError,
                        format!(
                            "failed creating parent directory: {e}"
                        ),
                    )
                })?;
            }
            if params.append {
                let mut f = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&dest_path)
                    .map_err(|e| {
                        (
                            RpcErrorCode::InternalError,
                            format!(
                                "failed opening '{}': {e}",
                                dest_path.display()
                            ),
                        )
                    })?;
                f.write_all(&bytes).map_err(|e| {
                    (
                        RpcErrorCode::InternalError,
                        format!(
                            "failed appending '{}': {e}",
                            dest_path.display()
                        ),
                    )
                })?;
            } else {
                let parent = dest_path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
                let seq =
                    SAVE_TMP_SEQ.fetch_add(1, AtomicOrd::Relaxed);
                let tmp_path = parent.join(format!(
                    ".nnus-save-{}-{seq}.tmp",
                    std::process::id()
                ));
                let write_res = (|| -> io::Result<()> {
                    let mut f = fs::File::create(&tmp_path)?;
                    f.write_all(&bytes)?;
                    f.flush()?;
                    fs::rename(&tmp_path, &dest_path)?;
                    Ok(())
                })();
                if let Err(e) = write_res {
                    let _ = fs::remove_file(&tmp_path);
                    return Err((
                        RpcErrorCode::InternalError,
                        format!(
                            "failed saving '{}': {e}",
                            dest_path.display()
                        ),
                    ));
                }
            }
            return Ok((
                ArticlePartResult {
                    aid,
                    part: part_out,
                    mime,
                    name,
                    bytes: byte_len,
                    mode: "saved".to_owned(),
                    file: Some(
                        dest_path.to_string_lossy().into_owned(),
                    ),
                    blob: None,
                    saved_marked: false,
                    mflags: None,
                    degraded: false,
                },
                Vec::new(),
            ));
        }

        // Delivery for View / Inline / AsType / Charset / Pipe.
        if stage_ready {
            let quota = mgr.session_quota_bytes();
            if quota > 0 && (byte_len as u64) > quota {
                let notice = format!(
                    concat!(
                        "[Part omitted: {byte_len} bytes exceeds ",
                        "session staging quota ({quota} bytes); ",
                        "save directly to disk with K o]"
                    ),
                    byte_len = byte_len,
                    quota = quota
                );
                let nb = notice.into_bytes();
                let nlen = nb.len();
                return Ok((
                    ArticlePartResult {
                        aid,
                        part: part_out,
                        mime,
                        name,
                        bytes: byte_len,
                        mode: "notice".to_owned(),
                        file: None,
                        blob: Some([0, nlen]),
                        saved_marked: false,
                        mflags: None,
                        degraded: true,
                    },
                    nb,
                ));
            }
            let prefer_stage = byte_len > STAGE_THRESHOLD_BYTES
                || op == ArticlePartOpWire::View;
            if prefer_stage && let Some(ref s) = sess {
                let ext = part_file_extension(name.as_deref(), &mime);
                let pid_label = part_out.unwrap_or(0);
                let fname = format!("a{aid}-p{pid_label}{ext}");
                match mgr.write_file(s, &fname, &bytes) {
                    Ok(path) => {
                        return Ok((
                            ArticlePartResult {
                                aid,
                                part: part_out,
                                mime,
                                name,
                                bytes: byte_len,
                                mode: "stage".to_owned(),
                                file: Some(
                                    path.to_string_lossy()
                                        .into_owned(),
                                ),
                                blob: None,
                                saved_marked: false,
                                mflags: None,
                                degraded: false,
                            },
                            Vec::new(),
                        ));
                    }
                    Err(err)
                        if err.kind()
                            == io::ErrorKind::FileTooLarge =>
                    {
                        let notice = format!(
                            concat!(
                                "[Part omitted: {byte_len} bytes ",
                                "exceeds staging quota]"
                            ),
                            byte_len = byte_len
                        );
                        let nb = notice.into_bytes();
                        let nlen = nb.len();
                        return Ok((
                            ArticlePartResult {
                                aid,
                                part: part_out,
                                mime,
                                name,
                                bytes: byte_len,
                                mode: "notice".to_owned(),
                                file: None,
                                blob: Some([0, nlen]),
                                saved_marked: false,
                                mflags: None,
                                degraded: true,
                            },
                            nb,
                        ));
                    }
                    Err(_) => {}
                }
            }
        }

        if byte_len <= MAX_BLOB_BYTES {
            Ok((
                ArticlePartResult {
                    aid,
                    part: part_out,
                    mime,
                    name,
                    bytes: byte_len,
                    mode: "inband".to_owned(),
                    file: None,
                    blob: Some([0, byte_len]),
                    saved_marked: false,
                    mflags: None,
                    degraded: false,
                },
                bytes,
            ))
        } else {
            let notice = format!(
                concat!(
                    "[Part omitted: {byte_len} bytes exceeds 64 MiB ",
                    "in-band transfer limit; save directly with K o]"
                ),
                byte_len = byte_len
            );
            let nb = notice.into_bytes();
            let nlen = nb.len();
            Ok((
                ArticlePartResult {
                    aid,
                    part: part_out,
                    mime,
                    name,
                    bytes: byte_len,
                    mode: "notice".to_owned(),
                    file: None,
                    blob: Some([0, nlen]),
                    saved_marked: false,
                    mflags: None,
                    degraded: true,
                },
                nb,
            ))
        }
    })
    .await;

    let (mut result, blob) = match work {
        Ok(Ok(pair)) => pair,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("article.part task failed: {err}"),
            );
        }
    };

    // Persist `mark[saved]` after a successful `save` operation.
    if op == ArticlePartOpWire::Save
        && mark_saved
        && let Ok(a32) = u32::try_from(aid)
    {
        let view_info = view_opt.and_then(|vid| {
            state
                .views
                .view_group_and_ephemeral(vid, session_id)
                .map(|(gid, eph)| (vid, gid, eph))
        });
        if let Some((vid, _, true)) = view_info {
            state.views.apply_live_mflags_for_view_ephemeral(
                vid,
                session_id,
                &[a32],
                MarkAction::Saved,
            );
            result.saved_marked = true;
            result.mflags =
                state.views.mflags_for_aid(vid, session_id, a32);
        } else if let Some(gid) = view_info
            .map(|(_, gid, _)| gid)
            .or_else(|| group_opt.map(GroupId::new))
        {
            let st = Arc::clone(state);
            let mres = tokio::task::spawn_blocking(move || {
                st.store.with_writer(|w| {
                    w.apply_mark_batch(
                        gid,
                        vec![a32],
                        MarkAction::Saved,
                    )
                })
            })
            .await;
            if let Ok(Ok(batch)) = mres {
                state.views.apply_live_mflags_for_group(
                    gid,
                    &batch.affected_aids,
                    MarkAction::Saved,
                );
                result.saved_marked = true;
                if let Some(vid) = view_opt {
                    result.mflags = state
                        .views
                        .mflags_for_aid(vid, session_id, a32);
                }
            }
        }
    }

    response_frame(id, &result, blob)
}

fn part_file_extension(name: Option<&str>, mime: &str) -> String {
    if let Some(n) = name
        && let Some(ext) =
            Path::new(n).extension().and_then(|e| e.to_str())
        && !ext.is_empty()
        && ext.len() <= 12
        && ext.bytes().all(|b| b.is_ascii_alphanumeric())
    {
        return format!(".{}", ext.to_ascii_lowercase());
    }
    match mime.to_ascii_lowercase().as_str() {
        "text/plain" => ".txt",
        "text/html" => ".html",
        "text/x-diff" | "text/x-patch" => ".patch",
        "application/pdf" => ".pdf",
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/svg+xml" => ".svg",
        "application/mbox" => ".mbox",
        "message/rfc822" => ".eml",
        "application/json" => ".json",
        "application/zip" => ".zip",
        "application/gzip" => ".gz",
        _ => ".bin",
    }
    .to_owned()
}

pub(crate) async fn handle_article_get(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session_id: &str,
    stage_session: Option<&str>,
) -> RawFrame {
    let params: ArticleGetParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid article.get params: {err}"),
                );
            }
        };

    let mgr = Arc::clone(&state.stage);
    let sess = stage_session.map(str::to_owned);
    let aid = params.aid;
    let raw_mode = params.raw;
    let select = params.select;
    let view_opt = params.view;
    let group_opt = params.group;
    let headers_mode = match params.headers {
        ArticleHeadersWire::Standard => HeaderDisplayMode::Standard,
        ArticleHeadersWire::All => HeaderDisplayMode::All,
        ArticleHeadersWire::None => HeaderDisplayMode::None,
    };
    let wash_wire = params.wash;
    let prefer = params.prefer;
    let quote_fold = params.quote_fold;
    let charset = params.charset;

    let (loaded, fetched_remote) = match load_or_fetch_article(
        state,
        Aid::new(aid),
        params.fetch,
    )
    .await
    {
        Ok(art) => art,
        Err((code, msg)) => {
            return error_frame(Some(id), code, msg);
        }
    };

    let is_followup = loaded.depth > 0 || loaded.parent.is_some();
    let opts = DecodeOptions {
        prefer,
        quote_fold,
        headers: headers_mode,
        charset,
        wash: map_wash_options(wash_wire, is_followup),
    };

    let aid_u32 = u32::try_from(aid).ok();
    if fetched_remote && let Some(a32) = aid_u32 {
        state.views.set_fetched_bit_for_aid(a32);
        state.notify_index_dirty();
    }

    let mut sel_unread: Option<i64> = None;
    let mut sel_mflags: Option<u16> = None;
    let mut sel_xref: Vec<[i64; 2]> = Vec::new();

    if select && let Some(a32) = aid_u32 {
        let search_meta = view_opt.and_then(|vid| {
            state
                .views
                .search_meta_for_view(vid, session_id)
                .map(|m| (vid, m))
        });
        let view_info = view_opt.and_then(|vid| {
            state
                .views
                .view_group_and_ephemeral(vid, session_id)
                .map(|(gid, eph)| (vid, gid, eph))
        });
        if let Some((vid, meta)) = search_meta {
            match select_article_in_search_view(
                state, vid, &meta, a32,
            )
            .await
            {
                Ok((_marked, xref)) => {
                    sel_unread =
                        state.views.unread_count_for_view(vid);
                    sel_xref = xref;
                }
                Err((code, msg)) => {
                    return error_frame(Some(id), code, msg);
                }
            }
        } else if let Some((vid, _, true)) = view_info {
            if let Some((mf, unr)) =
                state.views.apply_article_selected_ephemeral(
                    vid, session_id, a32,
                )
            {
                sel_mflags = Some(mf);
                sel_unread = Some(unr);
            }
        } else if let Some(gid) = view_info
            .map(|(_, gid, _)| gid)
            .or_else(|| group_opt.map(GroupId::new))
        {
            let st = Arc::clone(state);
            let mark_res = tokio::task::spawn_blocking(move || {
                st.store.with_writer(|w| {
                    w.mark_article_selected(gid, a32)
                })
            })
            .await;
            match mark_res {
                Ok(Ok(sel)) => {
                    state.views.apply_article_selected_for_group(
                        gid,
                        a32,
                        sel.marked_read,
                    );
                    if sel.marked_read {
                        for (sg, saids) in &sel.xref_aids {
                            state.views.apply_read_bit_for_group(
                                GroupId::new(*sg),
                                saids,
                                true,
                            );
                        }
                    }
                    if sel.unread_changed {
                        let mut changed =
                            Vec::with_capacity(1 + sel.xref.len());
                        changed.push(gid.get());
                        for &(sg, _) in &sel.xref {
                            changed.push(sg);
                        }
                        state
                            .emit_counts_for_groups(&changed, true)
                            .await;
                    }
                    sel_unread = Some(sel.unread);
                    sel_xref = sel
                        .xref
                        .into_iter()
                        .map(|(g, u)| [g, u])
                        .collect();
                }
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("article.get select failed: {err}"),
                    );
                }
            }
        }
    }

    if sel_mflags.is_none()
        && let (Some(vid), Some(a32)) = (view_opt, aid_u32)
    {
        sel_mflags = state.views.mflags_for_aid(vid, session_id, a32);
    }

    let res = tokio::task::spawn_blocking(move || {
        let stage_ready =
            sess.as_deref().is_some_and(|s| mgr.has_session(s));

        if raw_mode {
            let mime_class = classify_raw(&loaded.raw).bits();
            let raw = loaded.raw;
            let byte_len = raw.len();
            let line_count =
                raw.iter().filter(|&&b| b == b'\n').count().max(1)
                    as u32;
            let mut blob_buf = Vec::new();
            let mut part_file = None;
            let mut part_blob = None;
            let mut part_kind = "text".to_owned();

            if stage_ready
                && byte_len > STAGE_THRESHOLD_BYTES
                && let Some(ref s) = sess
            {
                let fname = format!("a{aid}-raw.eml");
                if let Ok(path) = mgr.write_file(s, &fname, &raw) {
                    part_file =
                        Some(path.to_string_lossy().into_owned());
                }
            }
            if part_file.is_none() {
                if byte_len <= MAX_BLOB_BYTES {
                    blob_buf = raw;
                    part_blob = Some([0, byte_len]);
                } else {
                    part_kind = "notice".to_owned();
                    let notice = format!(
                        concat!(
                            "[Raw article omitted: {byte_len} bytes ",
                            "exceeds 64 MiB transfer limit]"
                        ),
                        byte_len = byte_len
                    );
                    let nb = notice.into_bytes();
                    let nlen = nb.len();
                    blob_buf = nb;
                    part_blob = Some([0, nlen]);
                }
            }
            let result = ArticleGetResult {
                aid,
                state: loaded.state,
                mime_class,
                headers: Vec::new(),
                parts: vec![ArticlePartWire {
                    id: 1,
                    kind: part_kind,
                    mime: "message/rfc822".to_owned(),
                    charset_orig: None,
                    name: None,
                    depth: None,
                    fold: false,
                    bytes: byte_len,
                    lines: Some(line_count),
                    w: None,
                    h: None,
                    blob: part_blob,
                    file: part_file,
                }],
                crypto: Vec::new(),
                thread: ArticleThreadWire {
                    parent: loaded.parent,
                    root: loaded.root,
                    depth: loaded.depth,
                },
                unread: sel_unread,
                mflags: sel_mflags,
                xref: sel_xref,
                fetched_remote,
                date_epoch: None,
            };
            return Ok((result, blob_buf));
        }

        let decoded = decode_article(&loaded.raw, &opts);

        let mut blob_buf: Vec<u8> = Vec::new();
        let mut wire_parts: Vec<ArticlePartWire> =
            Vec::with_capacity(decoded.parts.len());
        let mut pin_guard = sess
            .as_ref()
            .filter(|_| stage_ready)
            .map(|s| StagePinGuard::new(Arc::clone(&mgr), s.clone()));

        for part in decoded.parts {
            let bytes = part.payload.as_bytes();
            let byte_len = bytes.len();
            let mut part_kind = part.kind.as_str().to_owned();
            let mut part_file: Option<String> = None;
            let mut part_blob: Option<[usize; 2]> = None;

            match part.kind {
                PartKind::Attachment => {
                    // Metadata-only descriptor; attachments are
                    // fetched/saved explicitly on demand.
                }
                PartKind::Image => {
                    if stage_ready && let Some(ref s) = sess {
                        let ext = image_ext_for_mime(&part.mime);
                        let fname =
                            format!("a{aid}-p{}.{ext}", part.id);
                        if let Ok(path) = mgr.write_file_pinned(
                            s,
                            &fname,
                            bytes,
                            pin_guard.as_mut(),
                        ) {
                            part_file = Some(
                                path.to_string_lossy().into_owned(),
                            );
                        }
                    }
                    if part_file.is_none() {
                        if blob_buf.len().saturating_add(byte_len)
                            <= MAX_BLOB_BYTES
                        {
                            let off = blob_buf.len();
                            blob_buf.extend_from_slice(bytes);
                            part_blob = Some([off, byte_len]);
                        } else {
                            // Deterministic downgrade when image
                            // exceeds both stage quota and 64 MiB
                            // frame budget.
                            part_kind = "attachment".to_owned();
                        }
                    }
                }
                _ => {
                    if stage_ready
                        && byte_len > STAGE_THRESHOLD_BYTES
                        && let Some(ref s) = sess
                    {
                        let fname = format!("a{aid}-p{}", part.id);
                        if let Ok(path) = mgr.write_file_pinned(
                            s,
                            &fname,
                            bytes,
                            pin_guard.as_mut(),
                        ) {
                            part_file = Some(
                                path.to_string_lossy().into_owned(),
                            );
                        }
                    }
                    if part_file.is_none() {
                        if blob_buf.len().saturating_add(byte_len)
                            <= MAX_BLOB_BYTES
                        {
                            let off = blob_buf.len();
                            blob_buf.extend_from_slice(bytes);
                            part_blob = Some([off, byte_len]);
                        } else {
                            let notice = format!(
                                concat!(
                                    "[Part omitted: {byte_len} ",
                                    "bytes exceeds transfer limit]"
                                ),
                                byte_len = byte_len
                            );
                            let nb = notice.as_bytes();
                            if blob_buf.len().saturating_add(nb.len())
                                <= MAX_BLOB_BYTES
                            {
                                part_kind = "notice".to_owned();
                                let off = blob_buf.len();
                                blob_buf.extend_from_slice(nb);
                                part_blob = Some([off, nb.len()]);
                            } else {
                                part_kind = "attachment".to_owned();
                            }
                        }
                    }
                }
            }

            wire_parts.push(ArticlePartWire {
                id: part.id,
                kind: part_kind,
                mime: part.mime,
                charset_orig: part.charset_orig,
                name: part.name,
                depth: part.depth,
                fold: part.fold,
                bytes: byte_len,
                lines: part.lines,
                w: part.width,
                h: part.height,
                blob: part_blob,
                file: part_file,
            });
        }

        let headers = decoded
            .headers
            .into_iter()
            .map(|(k, v)| [k, v])
            .collect();
        let result = ArticleGetResult {
            aid,
            state: loaded.state,
            mime_class: decoded.mime_class.bits(),
            headers,
            parts: wire_parts,
            crypto: Vec::new(),
            thread: ArticleThreadWire {
                parent: loaded.parent,
                root: loaded.root,
                depth: loaded.depth,
            },
            unread: sel_unread,
            mflags: sel_mflags,
            xref: sel_xref,
            fetched_remote,
            date_epoch: decoded.date_epoch,
        };
        Ok((result, blob_buf))
    })
    .await;

    match res {
        Ok(Ok((body, blob))) => response_frame(id, &body, blob),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("article.get task failed: {err}"),
        ),
    }
}

fn map_wash_options(
    wire: Option<ArticleWashWire>,
    is_followup: bool,
) -> WashOptions {
    let Some(w) = wire else {
        return WashOptions::default();
    };
    let header_fold = match w.header_fold {
        WashHeaderFoldWire::Default => HeaderFoldMode::Default,
        WashHeaderFoldWire::Fold => HeaderFoldMode::Fold,
        WashHeaderFoldWire::Unfold => HeaderFoldMode::Unfold,
        WashHeaderFoldWire::FoldNewsgroups => {
            HeaderFoldMode::FoldNewsgroups
        }
    };
    let date_mode = match w.date {
        WashDateModeWire::Default => DateFormatMode::Default,
        WashDateModeWire::Orig => DateFormatMode::Original,
        WashDateModeWire::Ut => DateFormatMode::Ut,
        WashDateModeWire::Local => DateFormatMode::Local,
        WashDateModeWire::Iso => DateFormatMode::Iso8601,
        WashDateModeWire::English => DateFormatMode::English,
        WashDateModeWire::Lapsed => DateFormatMode::Lapsed,
    };
    let hide_citation = match w.hide_citation {
        WashQuoteHideWire::Default => QuoteHideMode::Default,
        WashQuoteHideWire::All => QuoteHideMode::All,
        WashQuoteHideWire::Maybe => QuoteHideMode::Maybe,
        WashQuoteHideWire::Followups => QuoteHideMode::Followups,
        WashQuoteHideWire::Show => QuoteHideMode::Show,
    };
    WashOptions {
        html_source: w.html_source,
        view_all_parts: w.view_all_parts,
        decode_mime_words: w.decode_mime_words,
        header_fold,
        remove_header_whitespace: w.remove_header_whitespace,
        date_mode,
        tz_offset_secs: w.tz_offset_secs.unwrap_or(0),
        now_epoch: None,
        strip_cr: w.cr,
        strip_trailing_space: w.trailing_space,
        strip_leading_space: w.leading_space,
        strip_all_blank_lines: w.all_blank_lines,
        strip_blank_lines: w.blank_lines,
        strip_multiple_blank_lines: w.multiple_blank_lines,
        strip_leading_blank_lines: w.leading_blank,
        strip_trailing_blank_lines: w.trailing_blank,
        hide_citation,
        is_followup,
        hide_signature: w.signature_hide,
        hide_pem: w.hide_pem,
        strip_banner: w.strip_banner,
        hide_list_identifiers: w.hide_list_identifiers,
        strip_headers_in_body: w.strip_headers_in_body,
        stop_page_breaking: w.stop_page_break,
        caesar_shift: w.caesar,
        decode_morse: w.morse,
        decode_qp: w.qp,
        decode_base64: w.base64,
        decode_hz: w.hz,
        decode_idna: w.idna,
        smartquotes: w.smartquotes,
        non_ascii: w.non_ascii,
        treat_ansi: w.ansi,
        treat_overstrike: w.overstrike,
        capitalize_sentences: w.capitalize,
        emojize: w.emojize,
        outlook_unwrap: w.outlook_unwrap,
        outlook_attribution: w.outlook_attribution,
        outlook_citation: w.outlook_citation,
        fill_cited: w.fill_cited,
        fill_long_lines: w.fill_long_lines,
        fill_column: w.fill_column.unwrap_or(72),
        remove_images: w.remove_images,
        repair_multipart: w.repair_multipart,
    }
}

struct LoadedArticle {
    state: i64,
    parent: Option<i64>,
    root: Option<i64>,
    depth: u32,
    raw: Vec<u8>,
}

enum ArticleLoadOutcome {
    Cached(LoadedArticle),
    RemoteFetch {
        server_name: String,
        server_config: String,
        cache_dir: PathBuf,
    },
}

async fn load_or_fetch_article(
    state: &DaemonState,
    aid: Aid,
    allow_fetch: bool,
) -> Result<(LoadedArticle, bool), (RpcErrorCode, String)> {
    let default_cache_dir = &state.cache_pack_dir;

    let c1 = default_cache_dir.to_path_buf();
    let s1 = state.store.clone();
    let plugged1 = state.is_plugged();
    let first = tokio::task::spawn_blocking(move || {
        s1.with_reader(|reader| {
            load_raw_article_or_fetch_hint_with_reader(
                reader,
                &c1,
                aid,
                allow_fetch,
                plugged1,
            )
        })
    })
    .await
    .map_err(|e| {
        (
            RpcErrorCode::InternalError,
            format!("article load task failed: {e}"),
        )
    })??;

    if let ArticleLoadOutcome::Cached(art) = first {
        return Ok((art, false));
    }

    // Deduplicate concurrent network fetches for the same article
    // while allowing distinct articles and servers to download in
    // parallel without holding the store writer or cache-pack lock.
    let aid_lock = state.article_fetch_lock(aid);
    let _aid_guard = aid_lock.lock().await;

    let c_recheck = default_cache_dir.to_path_buf();
    let s2 = state.store.clone();
    let plugged2 = state.is_plugged();
    let recheck = tokio::task::spawn_blocking(move || {
        s2.with_reader(|reader| {
            load_raw_article_or_fetch_hint_with_reader(
                reader,
                &c_recheck,
                aid,
                allow_fetch,
                plugged2,
            )
        })
    })
    .await
    .map_err(|e| {
        (
            RpcErrorCode::InternalError,
            format!("article load task failed: {e}"),
        )
    })??;

    let (srv_name, srv_cfg, eff_cache_dir) = match recheck {
        ArticleLoadOutcome::Cached(art) => return Ok((art, false)),
        ArticleLoadOutcome::RemoteFetch {
            server_name,
            server_config,
            cache_dir,
        } => (server_name, server_config, cache_dir),
    };

    let resolved = state
        .nntp()
        .resolve_nntp_server(&srv_name, Some(&srv_cfg))
        .map_err(|e| {
            (
                map_sync_err_code(&e),
                format!("article fetch config failed: {e}"),
            )
        })?;
    let pool = state.nntp().pool_for(&resolved);

    let download = nnus_sync::download_nntp_article_configured(
        state.store.reader_pool(),
        aid,
        &resolved,
        Some(&pool),
    )
    .await
    .map_err(|e| {
        (map_sync_err_code(&e), format!("article fetch failed: {e}"))
    })?;

    // Serialize only the local `.nnpk` append and SQLite commit
    // using the daemon's warm `StoreWriter`.
    let outcome = {
        let _restore_guard = state.restore_lock.lock().await;
        let store_persist = state.store.clone();
        let cache_for_persist = eff_cache_dir;
        tokio::task::spawn_blocking(move || {
            let writer = store_persist.writer()?;
            nnus_sync::persist_downloaded_article(
                &writer,
                aid,
                download,
                &cache_for_persist,
                None,
            )
            .map_err(|e| {
                (
                    map_sync_err_code(&e),
                    format!("article persist failed: {e}"),
                )
            })
        })
        .await
        .map_err(|e| {
            (
                RpcErrorCode::InternalError,
                format!("article persist task failed: {e}"),
            )
        })??
    };

    match outcome {
        nnus_sync::ArticleFetchOutcome::RemoteAbsent => {
            return Err((
                RpcErrorCode::RemoteAbsent,
                format!(
                    "article {aid} unavailable on remote server (430)"
                ),
            ));
        }
        nnus_sync::ArticleFetchOutcome::NotFound => {
            return Err((
                RpcErrorCode::NotFound,
                format!("article {aid} not found"),
            ));
        }
        nnus_sync::ArticleFetchOutcome::Fetched(_)
        | nnus_sync::ArticleFetchOutcome::AlreadyCached => {}
    }

    let fetched_remote =
        matches!(outcome, nnus_sync::ArticleFetchOutcome::Fetched(_));
    let s3 = state.store.clone();
    let art = tokio::task::spawn_blocking(move || {
        s3.with_reader(|reader| {
            load_raw_article_with_reader(reader, aid)
        })
    })
    .await
    .map_err(|e| {
        (
            RpcErrorCode::InternalError,
            format!("article reload task failed: {e}"),
        )
    })??;
    Ok((art, fetched_remote))
}

fn load_raw_article_or_fetch_hint_with_reader(
    reader: &StoreReader,
    default_cache_dir: &Path,
    aid: Aid,
    allow_fetch: bool,
    plugged: bool,
) -> Result<ArticleLoadOutcome, (RpcErrorCode, String)> {
    let Some(rec) = reader.article_record(aid).map_err(|e| {
        (
            RpcErrorCode::StoreError,
            format!("failed reading article: {e}"),
        )
    })?
    else {
        return Err((
            RpcErrorCode::NotFound,
            format!("article {aid} not found"),
        ));
    };
    let Some(loc) = rec.loc else {
        if allow_fetch
            && !rec.mid.is_empty()
            && let Some((server_name, server_config, srv_state)) =
                reader
                    .article_server_status_by_kind(aid, "nntp")
                    .map_err(|e| {
                        (
                            RpcErrorCode::StoreError,
                            format!("server lookup: {e}"),
                        )
                    })?
        {
            if !plugged {
                return Err((
                    RpcErrorCode::BodyUnavailable,
                    "nnus is unplugged (offline)".to_owned(),
                ));
            }
            if srv_state == SERVER_STATE_DISABLED
                || srv_state == SERVER_STATE_OFFLINE
            {
                return Err((
                    RpcErrorCode::BodyUnavailable,
                    format!(
                        "server '{server_name}' is denied or offline"
                    ),
                ));
            }
            let cache_dir = reader
                .cache_pack_dir_hint()
                .ok()
                .flatten()
                .unwrap_or_else(|| default_cache_dir.to_path_buf());
            return Ok(ArticleLoadOutcome::RemoteFetch {
                server_name,
                server_config,
                cache_dir,
            });
        }
        return Err((
            RpcErrorCode::BodyUnavailable,
            format!(
                "article {aid} has no cached body (state={})",
                rec.state
            ),
        ));
    };
    let art = read_cached_article(reader, &rec, loc)?;
    Ok(ArticleLoadOutcome::Cached(art))
}

fn load_raw_article_with_reader(
    reader: &StoreReader,
    aid: Aid,
) -> Result<LoadedArticle, (RpcErrorCode, String)> {
    let Some(rec) = reader.article_record(aid).map_err(|e| {
        (
            RpcErrorCode::StoreError,
            format!("failed reading article: {e}"),
        )
    })?
    else {
        return Err((
            RpcErrorCode::NotFound,
            format!("article {aid} not found"),
        ));
    };
    let Some(loc) = rec.loc else {
        return Err((
            RpcErrorCode::BodyUnavailable,
            format!(
                "article {aid} has no cached body (state={})",
                rec.state
            ),
        ));
    };
    read_cached_article(reader, &rec, loc)
}

/// Read raw RFC 5322 bytes for `aid` when already cached in `.nnpk`,
/// returning `None` if uncached or unreadable.
pub(crate) fn load_cached_raw_bytes(
    reader: &StoreReader,
    aid: Aid,
) -> Option<Vec<u8>> {
    load_raw_article_with_reader(reader, aid)
        .ok()
        .map(|a| a.raw)
}

fn read_cached_article(
    reader: &StoreReader,
    rec: &nnus_store::ArticleRecord,
    loc: nnus_core::PackLoc,
) -> Result<LoadedArticle, (RpcErrorCode, String)> {
    let Some(ploc) =
        reader.pack_location(loc.pack_id()).map_err(|e| {
            (RpcErrorCode::StoreError, format!("pack lookup: {e}"))
        })?
    else {
        return Err((
            RpcErrorCode::PackMissing,
            format!("pack {} not registered", loc.pack_id()),
        ));
    };
    let dict = if let Some(ref dp) = ploc.dict_path {
        Some(
            PackDict::load(ploc.dict_id, &ploc.dict_scope, dp)
                .map_err(|e| {
                    (
                        RpcErrorCode::PackError,
                        format!("dict load: {e}"),
                    )
                })?,
        )
    } else {
        None
    };
    let pr =
        PackReader::open(&ploc.path, dict.as_ref()).map_err(|e| {
            (RpcErrorCode::PackError, format!("pack open: {e}"))
        })?;
    let pack_rec =
        pr.read_at(loc.offset(), rec.bytes).map_err(|e| {
            (RpcErrorCode::PackError, format!("pack read: {e}"))
        })?;
    Ok(LoadedArticle {
        state: rec.state,
        parent: rec.parent,
        root: rec.root,
        depth: rec.depth,
        raw: pack_rec.raw,
    })
}

fn image_ext_for_mime(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/svg+xml" => "svg",
        _ => "img",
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
