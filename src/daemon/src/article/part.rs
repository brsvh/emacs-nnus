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

//! `article.part` RPC handler for MIME part view, save, pipe, and
//! HTML export operations.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrd};

use nnus_core::{Aid, GroupId};
use nnus_mime::{
    DecodeOptions, EmbedCidMode, HeaderDisplayMode, WashOptions,
    extract_article_part, extract_browse_html_bundle,
    extract_embed_html_bundle, extract_raw_body_bytes,
    format_mbox_article,
};
use nnus_proto::{
    ArticlePartOpWire, ArticlePartParams, ArticlePartResult,
    ArticleSaveFormatWire, MAX_BLOB_BYTES, RawFrame, RpcErrorCode,
    STAGE_THRESHOLD_BYTES,
};
use nnus_store::MarkAction;

use super::fetch::load_or_fetch_article;
use crate::errors::{error_frame, response_frame};
use crate::stage::{StageManager, StagePinGuard};
use crate::state::DaemonState;

static SAVE_TMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct PartMeta {
    aid: i64,
    part: Option<u32>,
    mime: String,
    name: Option<String>,
    bytes: usize,
}

type PartWorkResult =
    Result<(ArticlePartResult, Vec<u8>), (RpcErrorCode, String)>;

/// Handle `article.part`: materialize, save, stage (tmpfs
/// HTML+cid), or repair a MIME part or raw/body/mbox article on
/// `spawn_blocking`.
pub(crate) async fn handle_article_part(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session_id: &str,
    stage_session: Option<&str>,
) -> RawFrame {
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

    let aid = params.article_id;
    let op = params.op;
    if op == ArticlePartOpWire::Save
        && !params
            .dest
            .as_deref()
            .is_some_and(|d| !d.trim().is_empty())
    {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "article.part save requires non-empty dest".to_owned(),
        );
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
    let group_opt = params.group_id;
    let mark_saved = params.mark_saved;

    let work = tokio::task::spawn_blocking(move || {
        execute_part_op(&loaded.raw, &params, &mgr, sess.as_deref())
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

    if op == ArticlePartOpWire::Save
        && mark_saved
        && let Ok(a32) = u32::try_from(aid)
    {
        mark_part_saved(
            state,
            session_id,
            view_opt,
            group_opt,
            a32,
            &mut result,
        )
        .await;
    }

    response_frame(id, &result, blob)
}

fn execute_part_op(
    raw: &[u8],
    params: &ArticlePartParams,
    mgr: &Arc<StageManager>,
    sess: Option<&str>,
) -> PartWorkResult {
    let stage_ready = sess.is_some_and(|s| mgr.has_session(s));
    if params.op == ArticlePartOpWire::BrowseHtml {
        return handle_browse_html(
            raw,
            params,
            mgr,
            sess,
            stage_ready,
        );
    }
    if params.op == ArticlePartOpWire::EmbedHtml {
        return handle_embed_html(
            raw,
            params,
            mgr,
            sess,
            stage_ready,
        );
    }

    let (meta, bytes) = extract_part_payload(raw, params)?;
    if params.op == ArticlePartOpWire::Save {
        let dest = params.dest.as_deref().unwrap_or_default();
        return save_part_to_disk(dest, params.append, &bytes, meta);
    }
    Ok(deliver_part_payload(
        params.op,
        stage_ready,
        sess,
        mgr,
        meta,
        bytes,
    ))
}

fn handle_browse_html(
    raw: &[u8],
    params: &ArticlePartParams,
    mgr: &Arc<StageManager>,
    sess: Option<&str>,
    stage_ready: bool,
) -> PartWorkResult {
    if !stage_ready {
        return Err((
            RpcErrorCode::StageUnavailable,
            "tmpfs staging is required for browse-html".to_owned(),
        ));
    }
    let Some(bundle) = extract_browse_html_bundle(
        raw,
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
    let hname = format!("a{}-browse.html", params.article_id);
    let quota = mgr.session_quota_bytes();
    if quota > 0 && (total_bytes as u64) > quota {
        let notice = format!(
            concat!(
                "[HTML export omitted: {total_bytes} bytes ",
                "exceeds session staging quota ({quota} bytes)]"
            ),
            total_bytes = total_bytes,
            quota = quota
        );
        return Ok(notice_part_result(
            PartMeta {
                aid: params.article_id,
                part: params.part,
                mime: "text/html".to_owned(),
                name: Some(hname),
                bytes: total_bytes,
            },
            notice,
        ));
    }
    let Some(s) = sess else {
        return Err((
            RpcErrorCode::StageUnavailable,
            "missing stage session".to_owned(),
        ));
    };
    let mut pin = StagePinGuard::new(Arc::clone(mgr), s.to_owned());
    for (rname, rbytes) in &bundle.resources {
        let _ =
            mgr.write_file_pinned(s, rname, rbytes, Some(&mut pin));
    }
    match mgr.write_file_pinned(
        s,
        &hname,
        &bundle.html,
        Some(&mut pin),
    ) {
        Ok(path) => Ok((
            ArticlePartResult {
                article_id: params.article_id,
                part: params.part,
                mime: "text/html".to_owned(),
                name: Some(hname),
                bytes: bundle.html.len(),
                mode: "stage".to_owned(),
                file: Some(path.to_string_lossy().into_owned()),
                blob: None,
                saved_marked: false,
                mflags: None,
                degraded: false,
            },
            Vec::new(),
        )),
        Err(err) if err.kind() == io::ErrorKind::FileTooLarge => {
            let notice = format!(
                concat!(
                    "[HTML export omitted: {bytes} bytes ",
                    "exceeds staging quota]"
                ),
                bytes = bundle.html.len()
            );
            Ok(notice_part_result(
                PartMeta {
                    aid: params.article_id,
                    part: params.part,
                    mime: "text/html".to_owned(),
                    name: Some(hname),
                    bytes: bundle.html.len(),
                },
                notice,
            ))
        }
        Err(err) => Err((
            RpcErrorCode::StageWriteError,
            format!("failed staging HTML export: {err}"),
        )),
    }
}

fn handle_embed_html(
    raw: &[u8],
    params: &ArticlePartParams,
    mgr: &Arc<StageManager>,
    sess: Option<&str>,
    stage_ready: bool,
) -> PartWorkResult {
    let cid_mode = if stage_ready {
        EmbedCidMode::StageFiles
    } else {
        EmbedCidMode::InlineDataUri
    };
    let Some(bundle) = extract_embed_html_bundle(
        raw,
        params.part,
        params.allow_remote_images,
        params.repair_multipart,
        cid_mode,
    ) else {
        return Err((
            RpcErrorCode::NotFound,
            "article contains no text/html part".to_owned(),
        ));
    };

    let tag = if params.allow_remote_images {
        "remote"
    } else {
        "blocked"
    };
    let hname = format!("a{}-embed-{tag}.html", params.article_id);

    // Zero `cid:` resources (or no-tmpfs `InlineDataUri` fallback):
    // deliver sanitized HTML in-memory as a `blob` with zero disk
    // I/O (never writes to `/tmp`).
    if bundle.resources.is_empty() {
        let len = bundle.html.len();
        if len > MAX_BLOB_BYTES {
            let notice = format!(
                concat!(
                    "[Embedded HTML omitted: {len} bytes ",
                    "exceeds 64 MiB transfer limit]"
                ),
                len = len
            );
            return Ok(notice_part_result(
                PartMeta {
                    aid: params.article_id,
                    part: params.part,
                    mime: "text/html".to_owned(),
                    name: Some(hname),
                    bytes: len,
                },
                notice,
            ));
        }
        return Ok((
            ArticlePartResult {
                article_id: params.article_id,
                part: params.part,
                mime: "text/html".to_owned(),
                name: Some(hname),
                bytes: len,
                mode: "blob".to_owned(),
                file: None,
                blob: Some([0, len]),
                saved_marked: false,
                mflags: None,
                degraded: false,
            },
            bundle.html,
        ));
    }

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
                "[Embedded HTML omitted: {total_bytes} bytes ",
                "exceeds session staging quota ({quota} bytes)]"
            ),
            total_bytes = total_bytes,
            quota = quota
        );
        return Ok(notice_part_result(
            PartMeta {
                aid: params.article_id,
                part: params.part,
                mime: "text/html".to_owned(),
                name: Some(hname),
                bytes: total_bytes,
            },
            notice,
        ));
    }
    let Some(s) = sess else {
        return Err((
            RpcErrorCode::StageUnavailable,
            "missing stage session".to_owned(),
        ));
    };
    let mut pin = StagePinGuard::new(Arc::clone(mgr), s.to_owned());
    for (rname, rbytes) in &bundle.resources {
        let _ =
            mgr.write_file_pinned(s, rname, rbytes, Some(&mut pin));
    }
    match mgr.write_file_pinned(
        s,
        &hname,
        &bundle.html,
        Some(&mut pin),
    ) {
        Ok(path) => Ok((
            ArticlePartResult {
                article_id: params.article_id,
                part: params.part,
                mime: "text/html".to_owned(),
                name: Some(hname),
                bytes: bundle.html.len(),
                mode: "stage".to_owned(),
                file: Some(path.to_string_lossy().into_owned()),
                blob: None,
                saved_marked: false,
                mflags: None,
                degraded: false,
            },
            Vec::new(),
        )),
        Err(err) if err.kind() == io::ErrorKind::FileTooLarge => {
            let notice = format!(
                concat!(
                    "[Embedded HTML omitted: {bytes} bytes ",
                    "exceeds staging quota]"
                ),
                bytes = bundle.html.len()
            );
            Ok(notice_part_result(
                PartMeta {
                    aid: params.article_id,
                    part: params.part,
                    mime: "text/html".to_owned(),
                    name: Some(hname),
                    bytes: bundle.html.len(),
                },
                notice,
            ))
        }
        Err(err) => Err((
            RpcErrorCode::StageWriteError,
            format!("failed staging embedded HTML: {err}"),
        )),
    }
}

fn extract_part_payload(
    raw: &[u8],
    params: &ArticlePartParams,
) -> Result<(PartMeta, Vec<u8>), (RpcErrorCode, String)> {
    let aid = params.article_id;
    let (part_out, mime, name, bytes) =
        if let Some(pid) = params.part {
            let mut opts = DecodeOptions {
                prefer: params.prefer.clone(),
                quote_fold: false,
                headers: HeaderDisplayMode::Standard,
                charset: None,
                wash: WashOptions {
                    view_all_parts: params.view_all_parts,
                    repair_multipart: params.repair_multipart,
                    ..WashOptions::default()
                },
            };
            if params.op == ArticlePartOpWire::AsType
                && params.mime.as_deref().is_some_and(|m| {
                    m.eq_ignore_ascii_case("text/html")
                })
            {
                opts.wash.html_source = true;
            }
            let render_inline = matches!(
                params.op,
                ArticlePartOpWire::Inline
                    | ArticlePartOpWire::AsType
                    | ArticlePartOpWire::Charset
            );
            let Some(ext) = extract_article_part(
                raw,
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
                    extract_raw_body_bytes(raw).to_vec(),
                ),
                ArticleSaveFormatWire::Mbox => (
                    None,
                    "application/mbox".to_owned(),
                    Some(format!("article-{aid}.mbox")),
                    format_mbox_article(raw),
                ),
                ArticleSaveFormatWire::Raw
                | ArticleSaveFormatWire::Part => (
                    None,
                    "message/rfc822".to_owned(),
                    Some(format!("article-{aid}.eml")),
                    raw.to_vec(),
                ),
            }
        };

    let meta = PartMeta {
        aid,
        part: part_out,
        mime,
        name,
        bytes: bytes.len(),
    };
    Ok((meta, bytes))
}

fn save_part_to_disk(
    dest_str: &str,
    append: bool,
    bytes: &[u8],
    meta: PartMeta,
) -> PartWorkResult {
    let dest_path = PathBuf::from(dest_str);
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
                format!("failed creating parent directory: {e}"),
            )
        })?;
    }
    if append {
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
        f.write_all(bytes).map_err(|e| {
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
        let seq = SAVE_TMP_SEQ.fetch_add(1, AtomicOrd::Relaxed);
        let tmp_path = parent.join(format!(
            ".nnus-save-{}-{seq}.tmp",
            std::process::id()
        ));
        let write_res = (|| -> io::Result<()> {
            let mut f = fs::File::create(&tmp_path)?;
            f.write_all(bytes)?;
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
    Ok((
        ArticlePartResult {
            article_id: meta.aid,
            part: meta.part,
            mime: meta.mime,
            name: meta.name,
            bytes: meta.bytes,
            mode: "saved".to_owned(),
            file: Some(dest_path.to_string_lossy().into_owned()),
            blob: None,
            saved_marked: false,
            mflags: None,
            degraded: false,
        },
        Vec::new(),
    ))
}

fn deliver_part_payload(
    op: ArticlePartOpWire,
    stage_ready: bool,
    sess: Option<&str>,
    mgr: &StageManager,
    meta: PartMeta,
    bytes: Vec<u8>,
) -> (ArticlePartResult, Vec<u8>) {
    let byte_len = meta.bytes;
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
            return notice_part_result(meta, notice);
        }
        let prefer_stage = byte_len > STAGE_THRESHOLD_BYTES
            || op == ArticlePartOpWire::View;
        if prefer_stage && let Some(s) = sess {
            let ext =
                part_file_extension(meta.name.as_deref(), &meta.mime);
            let pid_label = meta.part.unwrap_or(0);
            let fname = format!("a{}-p{pid_label}{ext}", meta.aid);
            match mgr.write_file(s, &fname, &bytes) {
                Ok(path) => {
                    return (
                        ArticlePartResult {
                            article_id: meta.aid,
                            part: meta.part,
                            mime: meta.mime,
                            name: meta.name,
                            bytes: byte_len,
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
                    );
                }
                Err(err)
                    if err.kind() == io::ErrorKind::FileTooLarge =>
                {
                    let notice = format!(
                        concat!(
                            "[Part omitted: {byte_len} bytes ",
                            "exceeds staging quota]"
                        ),
                        byte_len = byte_len
                    );
                    return notice_part_result(meta, notice);
                }
                Err(_) => {}
            }
        }
    }

    if byte_len <= MAX_BLOB_BYTES {
        (
            ArticlePartResult {
                article_id: meta.aid,
                part: meta.part,
                mime: meta.mime,
                name: meta.name,
                bytes: byte_len,
                mode: "inband".to_owned(),
                file: None,
                blob: Some([0, byte_len]),
                saved_marked: false,
                mflags: None,
                degraded: false,
            },
            bytes,
        )
    } else {
        let notice = format!(
            concat!(
                "[Part omitted: {byte_len} bytes exceeds 64 MiB ",
                "in-band transfer limit; save directly with K o]"
            ),
            byte_len = byte_len
        );
        notice_part_result(meta, notice)
    }
}

fn notice_part_result(
    meta: PartMeta,
    notice: String,
) -> (ArticlePartResult, Vec<u8>) {
    let nb = notice.into_bytes();
    let nlen = nb.len();
    (
        ArticlePartResult {
            article_id: meta.aid,
            part: meta.part,
            mime: meta.mime,
            name: meta.name,
            bytes: meta.bytes,
            mode: "notice".to_owned(),
            file: None,
            blob: Some([0, nlen]),
            saved_marked: false,
            mflags: None,
            degraded: true,
        },
        nb,
    )
}

async fn mark_part_saved(
    state: &Arc<DaemonState>,
    session_id: &str,
    view_opt: Option<u64>,
    group_opt: Option<i64>,
    a32: u32,
    result: &mut ArticlePartResult,
) {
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
        return;
    }
    let Some(gid) = view_info
        .map(|(_, gid, _)| gid)
        .or_else(|| group_opt.map(GroupId::new))
    else {
        return;
    };
    let st = Arc::clone(state);
    let mres = tokio::task::spawn_blocking(move || {
        st.store.with_writer(|w| {
            w.apply_mark_batch(gid, vec![a32], MarkAction::Saved)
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
            result.mflags =
                state.views.mflags_for_aid(vid, session_id, a32);
        }
    }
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
