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
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nnus_core::Aid;
use nnus_mime::{
    DecodeOptions, PartKind, classify_raw, decode_article,
};
use nnus_pack::{PackDict, PackReader};
use nnus_proto::{
    ArticleGetParams, ArticleGetResult, ArticlePartWire,
    ArticleRawParams, ArticleRawResult, ArticleThreadWire, ErrorBody,
    ErrorEnvelope, FrameHeader, FrameKind, HEADER_LEN, HelloParams,
    HelloResult, MAX_BLOB_BYTES, PROTOCOL_VERSION, PingMode,
    PingParams, PingResult, ProtoError, RawFrame, RequestEnvelope,
    ResponseEnvelope, STAGE_THRESHOLD_BYTES, is_valid_session_id,
};
use nnus_store::StoreReader;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex as AsyncMutex, Semaphore, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::runtime::{DaemonPaths, InstanceLock};
use crate::stage::{StageManager, StagePinGuard};

const MAX_CONCURRENT_SESSIONS: usize = 64;

#[derive(Debug)]
struct ServerState {
    meta_db_file: PathBuf,
    cache_pack_dir: PathBuf,
    stage: Arc<StageManager>,
    restore_lock: Arc<AsyncMutex<()>>,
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

    let state = Arc::new(ServerState {
        meta_db_file: paths.meta_db_file.clone(),
        cache_pack_dir: paths.cache_pack_dir.clone(),
        stage,
        restore_lock: Arc::new(AsyncMutex::new(())),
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
    let drain = async { while tasks.join_next().await.is_some() {} };
    if tokio::time::timeout(Duration::from_secs(2), drain)
        .await
        .is_err()
    {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
    let stage_cleanup = Arc::clone(&state.stage);
    let _ = tokio::task::spawn_blocking(move || {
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
    mut stream: UnixStream,
    state: Arc<ServerState>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut active_session: Option<ActiveSession> = None;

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
            dispatch(req, frame.blob, &state, &mut active_session)
                .await;

        if let Err(err) = write_frame(&mut stream, &reply).await {
            debug!(error = %err, "failed writing reply frame");
            break;
        }
    }

    if let Some(sess) = active_session.take()
        && sess.stage_owned
    {
        let mgr = Arc::clone(&state.stage);
        let _ = tokio::task::spawn_blocking(move || {
            mgr.drop_session(&sess.id);
        })
        .await;
    }
}

async fn dispatch(
    req: RequestEnvelope,
    blob: Vec<u8>,
    state: &ServerState,
    active_session: &mut Option<ActiveSession>,
) -> RawFrame {
    if req.m != "hello" && active_session.is_none() {
        return error_frame(
            Some(req.i),
            "hello_required",
            format!(
                "must complete hello handshake before '{}'",
                req.m
            ),
        );
    }

    let stage_sess =
        active_session.as_ref().and_then(ActiveSession::stage_id);

    match req.m.as_str() {
        "hello" => {
            handle_hello(req.i, req.p, state, active_session).await
        }
        "ping" => {
            handle_ping(req.i, req.p, blob, state, stage_sess).await
        }
        "stage.stats" => {
            let stats = state.stage.stats();
            response_frame(req.i, &stats, Vec::new())
        }
        "article.get" => {
            handle_article_get(req.i, req.p, state, stage_sess).await
        }
        "article.raw" => {
            handle_article_raw(req.i, req.p, state, stage_sess).await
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
    active_session: &mut Option<ActiveSession>,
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

    let mut stage_path = None;
    let mut caps = vec!["ping".to_owned(), "article".to_owned()];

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
                        "session_in_use",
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
        if let Some(prev) = active_session.replace(next)
            && prev.stage_owned
        {
            let mgr = Arc::clone(&state.stage);
            let _ = tokio::task::spawn_blocking(move || {
                mgr.drop_session(&prev.id);
            })
            .await;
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
    state: &ServerState,
    session: Option<&str>,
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

    let stage_ready =
        session.is_some_and(|s| state.stage.has_session(s));

    let payload = if let Some(file_str) = params.file {
        let Some(sess) = session.filter(|_| stage_ready) else {
            return error_frame(
                Some(id),
                "stage_unavailable",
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
            if !stage_ready {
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
        PingMode::Auto => stage_ready && len > STAGE_THRESHOLD_BYTES,
    };

    if use_stage {
        let Some(sess) = session else {
            return error_frame(
                Some(id),
                "stage_unavailable",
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

async fn handle_article_raw(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
    session: Option<&str>,
) -> RawFrame {
    let params: ArticleRawParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    "invalid_params",
                    format!("invalid article.raw params: {err}"),
                );
            }
        };

    let db_path = state.meta_db_file.clone();
    let cache_dir = state.cache_pack_dir.clone();
    let mgr = Arc::clone(&state.stage);
    let sess = session.map(str::to_owned);
    let aid = params.aid;

    let loaded = match load_or_restore_article(
        &db_path,
        &cache_dir,
        &state.restore_lock,
        Aid::new(aid),
    )
    .await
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
                "payload_too_large",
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
            "internal_error",
            format!("article.raw task failed: {err}"),
        ),
    }
}

async fn handle_article_get(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
    session: Option<&str>,
) -> RawFrame {
    let params: ArticleGetParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    "invalid_params",
                    format!("invalid article.get params: {err}"),
                );
            }
        };

    let db_path = state.meta_db_file.clone();
    let cache_dir = state.cache_pack_dir.clone();
    let mgr = Arc::clone(&state.stage);
    let sess = session.map(str::to_owned);
    let aid = params.aid;
    let raw_mode = params.raw;
    let opts = DecodeOptions {
        prefer: params.prefer,
        quote_fold: params.quote_fold,
    };

    let loaded = match load_or_restore_article(
        &db_path,
        &cache_dir,
        &state.restore_lock,
        Aid::new(aid),
    )
    .await
    {
        Ok(art) => art,
        Err((code, msg)) => {
            return error_frame(Some(id), code, msg);
        }
    };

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
                    // fetched/saved explicitly on demand (§5.2).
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
        };
        Ok((result, blob_buf))
    })
    .await;

    match res {
        Ok(Ok((body, blob))) => response_frame(id, &body, blob),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            "internal_error",
            format!("article.get task failed: {err}"),
        ),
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
    ForgottenRestore {
        endpoint: String,
        cache_dir: PathBuf,
    },
}

async fn load_or_restore_article(
    db_path: &Path,
    default_cache_dir: &Path,
    restore_lock: &Arc<AsyncMutex<()>>,
    aid: Aid,
) -> Result<LoadedArticle, (&'static str, String)> {
    let p1 = db_path.to_path_buf();
    let c1 = default_cache_dir.to_path_buf();
    let first = tokio::task::spawn_blocking(move || {
        load_raw_article_or_restore_hint(&p1, &c1, aid)
    })
    .await
    .map_err(|e| {
        ("internal_error", format!("article load task failed: {e}"))
    })??;

    if let ArticleLoadOutcome::Cached(art) = first {
        return Ok(art);
    }

    // Serialize on-demand Forgotten restoration across concurrent
    // sessions so only one `StoreWriter` + `CachePackRoller` operates
    // at a time (preventing `pack_id` races and `.nnpk` collisions).
    let _restore_guard = restore_lock.lock().await;

    let p_recheck = db_path.to_path_buf();
    let c_recheck = default_cache_dir.to_path_buf();
    let recheck = tokio::task::spawn_blocking(move || {
        load_raw_article_or_restore_hint(&p_recheck, &c_recheck, aid)
    })
    .await
    .map_err(|e| {
        ("internal_error", format!("article load task failed: {e}"))
    })??;

    let (endpoint, eff_cache_dir) = match recheck {
        ArticleLoadOutcome::Cached(art) => return Ok(art),
        ArticleLoadOutcome::ForgottenRestore {
            endpoint,
            cache_dir,
        } => (endpoint, cache_dir),
    };

    let outcome = nnus_sync::restore_forgotten_nntp_article(
        db_path,
        aid,
        &endpoint,
        &eff_cache_dir,
        None,
    )
    .await
    .map_err(|e| {
        ("sync_error", format!("forgotten restore failed: {e}"))
    })?;

    if matches!(
        outcome,
        nnus_sync::ForgottenRestoreOutcome::RemoteAbsent
    ) {
        return Err((
            "remote_absent",
            format!(
                concat!(
                    "article {aid} unavailable on remote server ",
                    "(430); kept forgotten"
                ),
                aid = aid
            ),
        ));
    }

    let p2 = db_path.to_path_buf();
    tokio::task::spawn_blocking(move || load_raw_article(&p2, aid))
        .await
        .map_err(|e| {
            (
                "internal_error",
                format!("article reload task failed: {e}"),
            )
        })?
}

fn load_raw_article_or_restore_hint(
    db_path: &Path,
    default_cache_dir: &Path,
    aid: Aid,
) -> Result<ArticleLoadOutcome, (&'static str, String)> {
    let reader = StoreReader::open(db_path).map_err(|e| {
        ("store_error", format!("failed opening store: {e}"))
    })?;
    let Some(rec) = reader.article_record(aid).map_err(|e| {
        ("store_error", format!("failed reading article: {e}"))
    })?
    else {
        return Err((
            "not_found",
            format!("article {aid} not found"),
        ));
    };
    let Some(loc) = rec.loc else {
        if rec.state == nnus_store::ArticleState::Overview.as_i64()
            && (rec.xflags & nnus_store::XFLAG_FORGOTTEN) != 0
            && let Some(endpoint) =
                reader.article_nntp_endpoint(aid).map_err(|e| {
                    ("store_error", format!("endpoint lookup: {e}"))
                })?
        {
            let cache_dir = reader
                .cache_pack_dir_hint()
                .ok()
                .flatten()
                .unwrap_or_else(|| default_cache_dir.to_path_buf());
            return Ok(ArticleLoadOutcome::ForgottenRestore {
                endpoint,
                cache_dir,
            });
        }
        return Err((
            "body_unavailable",
            format!(
                "article {aid} has no cached body (state={})",
                rec.state
            ),
        ));
    };
    let art = read_cached_article(&reader, &rec, loc)?;
    Ok(ArticleLoadOutcome::Cached(art))
}

fn load_raw_article(
    db_path: &Path,
    aid: Aid,
) -> Result<LoadedArticle, (&'static str, String)> {
    let reader = StoreReader::open(db_path).map_err(|e| {
        ("store_error", format!("failed opening store: {e}"))
    })?;
    let Some(rec) = reader.article_record(aid).map_err(|e| {
        ("store_error", format!("failed reading article: {e}"))
    })?
    else {
        return Err((
            "not_found",
            format!("article {aid} not found"),
        ));
    };
    let Some(loc) = rec.loc else {
        return Err((
            "body_unavailable",
            format!(
                "article {aid} has no cached body (state={})",
                rec.state
            ),
        ));
    };
    read_cached_article(&reader, &rec, loc)
}

fn read_cached_article(
    reader: &StoreReader,
    rec: &nnus_store::ArticleRecord,
    loc: nnus_core::PackLoc,
) -> Result<LoadedArticle, (&'static str, String)> {
    let Some(ploc) = reader
        .pack_location(loc.pack_id())
        .map_err(|e| ("store_error", format!("pack lookup: {e}")))?
    else {
        return Err((
            "pack_missing",
            format!("pack {} not registered", loc.pack_id()),
        ));
    };
    let dict = if let Some(ref dp) = ploc.dict_path {
        Some(
            PackDict::load(ploc.dict_id, &ploc.dict_scope, dp)
                .map_err(|e| {
                    ("pack_error", format!("dict load: {e}"))
                })?,
        )
    } else {
        None
    };
    let pr = PackReader::open(&ploc.path, dict.as_ref())
        .map_err(|e| ("pack_error", format!("pack open: {e}")))?;
    let pack_rec = pr
        .read_at(loc.offset(), rec.bytes)
        .map_err(|e| ("pack_error", format!("pack read: {e}")))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unowned_session_cannot_hijack_or_drop_other_stage()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-r9-03-stage-own-{}",
            std::process::id()
        ));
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

        let state = ServerState {
            meta_db_file: dir.join("meta.sqlite"),
            cache_pack_dir: dir.join("cache"),
            stage: Arc::clone(&stage),
            restore_lock: Arc::new(AsyncMutex::new(())),
        };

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
}
