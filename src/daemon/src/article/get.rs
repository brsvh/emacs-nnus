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

//! `article.get` RPC handler decoding, washing, and staging articles.

use std::sync::Arc;

use nnus_core::{Aid, GroupId};
use nnus_mime::{
    DateFormatMode, DecodeOptions, DecodedPart, HeaderDisplayMode,
    HeaderFoldMode, HtmlAnalysis, PartKind, QuoteHideMode,
    WashOptions, classify_raw, decode_article,
};
use nnus_proto::{
    ArticleGetParams, ArticleGetResult, ArticleHeadersWire,
    ArticleHtmlMetaWire, ArticlePartWire, ArticleThreadWire,
    ArticleWashWire, MAX_BLOB_BYTES, RawFrame, RpcErrorCode,
    STAGE_THRESHOLD_BYTES, WashDateModeWire, WashHeaderFoldWire,
    WashQuoteHideWire,
};

use super::fetch::{LoadedArticle, load_or_fetch_article};
use crate::errors::{error_frame, response_frame};
use crate::search::select_article_in_search_view;
use crate::stage::{StageManager, StagePinGuard};
use crate::state::DaemonState;

#[derive(Default)]
struct SelectionOutcome {
    unread: Option<i64>,
    mflags: Option<u16>,
    xref: Vec<[i64; 2]>,
}

struct RenderRequest {
    aid: i64,
    loaded: LoadedArticle,
    sel: SelectionOutcome,
    fetched_remote: bool,
    mgr: Arc<StageManager>,
    sess: Option<String>,
}

/// Handle `article.get`: load or fetch raw bytes, apply declarative
/// washing and MIME decoding on `spawn_blocking`, record selection
/// marks when requested, and stage or inline payloads.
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

    let aid = params.article_id;
    let headers_mode = match params.headers {
        ArticleHeadersWire::Standard => HeaderDisplayMode::Standard,
        ArticleHeadersWire::All => HeaderDisplayMode::All,
        ArticleHeadersWire::None => HeaderDisplayMode::None,
    };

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
        prefer: params.prefer,
        quote_fold: params.quote_fold,
        headers: headers_mode,
        charset: params.charset,
        wash: map_wash_options(params.wash, is_followup),
    };

    let aid_u32 = u32::try_from(aid).ok();
    if fetched_remote && let Some(a32) = aid_u32 {
        state.views.set_fetched_bit_for_aid(a32);
        state.notify_index_dirty();
    }

    let mut sel = if params.select
        && let Some(a32) = aid_u32
    {
        match apply_article_selection(
            state,
            session_id,
            params.view,
            params.group_id,
            a32,
        )
        .await
        {
            Ok(out) => out,
            Err((code, msg)) => {
                return error_frame(Some(id), code, msg);
            }
        }
    } else {
        SelectionOutcome::default()
    };

    if sel.mflags.is_none()
        && let (Some(vid), Some(a32)) = (params.view, aid_u32)
    {
        sel.mflags = state.views.mflags_for_aid(vid, session_id, a32);
    }

    let req = RenderRequest {
        aid,
        loaded,
        sel,
        fetched_remote,
        mgr: Arc::clone(&state.stage),
        sess: stage_session.map(str::to_owned),
    };
    let raw_mode = params.raw;

    let res = tokio::task::spawn_blocking(move || {
        if raw_mode {
            build_raw_article_result(req)
        } else {
            build_decoded_article_result(req, &opts)
        }
    })
    .await;

    match res {
        Ok((body, blob)) => response_frame(id, &body, blob),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("article.get task failed: {err}"),
        ),
    }
}

async fn apply_article_selection(
    state: &Arc<DaemonState>,
    session_id: &str,
    view_opt: Option<u64>,
    group_opt: Option<i64>,
    a32: u32,
) -> Result<SelectionOutcome, (RpcErrorCode, String)> {
    let mut out = SelectionOutcome::default();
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
        let (_marked, xref) =
            select_article_in_search_view(state, vid, &meta, a32)
                .await?;
        out.unread = state.views.unread_count_for_view(vid);
        out.xref = xref;
        return Ok(out);
    }
    if let Some((vid, _, true)) = view_info {
        if let Some((mf, unr)) = state
            .views
            .apply_article_selected_ephemeral(vid, session_id, a32)
        {
            out.mflags = Some(mf);
            out.unread = Some(unr);
        }
        return Ok(out);
    }
    let Some(gid) = view_info
        .map(|(_, gid, _)| gid)
        .or_else(|| group_opt.map(GroupId::new))
    else {
        return Ok(out);
    };

    let st = Arc::clone(state);
    let sel = tokio::task::spawn_blocking(move || {
        st.store.with_writer(|w| w.mark_article_selected(gid, a32))
    })
    .await
    .map_err(|err| {
        (
            RpcErrorCode::InternalError,
            format!("article.get select failed: {err}"),
        )
    })??;

    state.views.apply_article_selected_for_group(
        gid,
        a32,
        sel.marked_read,
    );
    if sel.marked_read {
        state.notify_oplog_dirty();
        for (sg, saids) in &sel.xref_aids {
            state.views.apply_read_bit_for_group(
                GroupId::new(*sg),
                saids,
                true,
            );
        }
    }
    if sel.unread_changed {
        let mut changed = Vec::with_capacity(1 + sel.xref.len());
        changed.push(gid.get());
        for &(sg, _) in &sel.xref {
            changed.push(sg);
        }
        state.emit_counts_for_groups(&changed, true).await;
    }
    out.unread = Some(sel.unread);
    out.xref = sel.xref.into_iter().map(|(g, u)| [g, u]).collect();
    Ok(out)
}

fn build_raw_article_result(
    req: RenderRequest,
) -> (ArticleGetResult, Vec<u8>) {
    let stage_ready =
        req.sess.as_deref().is_some_and(|s| req.mgr.has_session(s));
    let mime_class = classify_raw(&req.loaded.raw).bits();
    let raw = req.loaded.raw;
    let byte_len = raw.len();
    let line_count =
        raw.iter().filter(|&&b| b == b'\n').count().max(1) as u32;
    let mut blob_buf = Vec::new();
    let mut part_file = None;
    let mut part_blob = None;
    let mut part_kind = "text".to_owned();

    if stage_ready
        && byte_len > STAGE_THRESHOLD_BYTES
        && let Some(ref s) = req.sess
    {
        let fname = format!("a{}-raw.eml", req.aid);
        if let Ok(path) = req.mgr.write_file(s, &fname, &raw) {
            part_file = Some(path.to_string_lossy().into_owned());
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
        article_id: req.aid,
        state: req.loaded.state,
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
            html_meta: None,
            undownloaded: false,
        }],
        crypto: Vec::new(),
        thread: ArticleThreadWire {
            parent: req.loaded.parent,
            root: req.loaded.root,
            depth: req.loaded.depth,
        },
        unread: req.sel.unread,
        mflags: req.sel.mflags,
        xref: req.sel.xref,
        fetched_remote: req.fetched_remote,
        date_epoch: None,
        revisions: req.loaded.revisions,
    };
    (result, blob_buf)
}

struct PartPacker<'a> {
    aid: i64,
    stage_ready: bool,
    sess: Option<&'a str>,
    mgr: &'a StageManager,
    pin_guard: Option<StagePinGuard>,
    blob_buf: Vec<u8>,
}

impl PartPacker<'_> {
    fn pack(&mut self, part: DecodedPart) -> ArticlePartWire {
        let bytes = part.payload.as_bytes();
        let byte_len = bytes.len();
        let mut part_kind = part.kind.as_str().to_owned();
        let mut part_file: Option<String> = None;
        let mut part_blob: Option<[usize; 2]> = None;

        match part.kind {
            PartKind::Attachment => {}
            PartKind::Image => {
                if self.stage_ready
                    && let Some(s) = self.sess
                {
                    let ext = image_ext_for_mime(&part.mime);
                    let fname =
                        format!("a{}-p{}.{ext}", self.aid, part.id);
                    if let Ok(path) = self.mgr.write_file_pinned(
                        s,
                        &fname,
                        bytes,
                        self.pin_guard.as_mut(),
                    ) {
                        part_file =
                            Some(path.to_string_lossy().into_owned());
                    }
                }
                if part_file.is_none() {
                    if self.blob_buf.len().saturating_add(byte_len)
                        <= MAX_BLOB_BYTES
                    {
                        let off = self.blob_buf.len();
                        self.blob_buf.extend_from_slice(bytes);
                        part_blob = Some([off, byte_len]);
                    } else {
                        part_kind = "attachment".to_owned();
                    }
                }
            }
            _ => {
                if self.stage_ready
                    && byte_len > STAGE_THRESHOLD_BYTES
                    && let Some(s) = self.sess
                {
                    let fname = format!("a{}-p{}", self.aid, part.id);
                    if let Ok(path) = self.mgr.write_file_pinned(
                        s,
                        &fname,
                        bytes,
                        self.pin_guard.as_mut(),
                    ) {
                        part_file =
                            Some(path.to_string_lossy().into_owned());
                    }
                }
                if part_file.is_none() {
                    self.pack_inband_or_notice(
                        bytes,
                        &mut part_kind,
                        &mut part_blob,
                    );
                }
            }
        }

        ArticlePartWire {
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
            html_meta: part.html_meta.map(map_html_meta_wire),
            undownloaded: false,
        }
    }

    fn pack_inband_or_notice(
        &mut self,
        bytes: &[u8],
        part_kind: &mut String,
        part_blob: &mut Option<[usize; 2]>,
    ) {
        let byte_len = bytes.len();
        if self.blob_buf.len().saturating_add(byte_len)
            <= MAX_BLOB_BYTES
        {
            let off = self.blob_buf.len();
            self.blob_buf.extend_from_slice(bytes);
            *part_blob = Some([off, byte_len]);
            return;
        }
        let notice = format!(
            concat!(
                "[Part omitted: {byte_len} bytes exceeds ",
                "transfer limit]"
            ),
            byte_len = byte_len
        );
        let nb = notice.as_bytes();
        if self.blob_buf.len().saturating_add(nb.len())
            <= MAX_BLOB_BYTES
        {
            *part_kind = "notice".to_owned();
            let off = self.blob_buf.len();
            self.blob_buf.extend_from_slice(nb);
            *part_blob = Some([off, nb.len()]);
        } else {
            *part_kind = "attachment".to_owned();
        }
    }
}

fn build_decoded_article_result(
    req: RenderRequest,
    opts: &DecodeOptions,
) -> (ArticleGetResult, Vec<u8>) {
    let stage_ready =
        req.sess.as_deref().is_some_and(|s| req.mgr.has_session(s));
    let decoded = decode_article(&req.loaded.raw, opts);
    let pin_guard =
        req.sess.as_ref().filter(|_| stage_ready).map(|s| {
            StagePinGuard::new(Arc::clone(&req.mgr), s.clone())
        });

    let mut packer = PartPacker {
        aid: req.aid,
        stage_ready,
        sess: req.sess.as_deref(),
        mgr: &req.mgr,
        pin_guard,
        blob_buf: Vec::new(),
    };
    let wire_parts: Vec<ArticlePartWire> =
        decoded.parts.into_iter().map(|p| packer.pack(p)).collect();

    let headers =
        decoded.headers.into_iter().map(|(k, v)| [k, v]).collect();
    let result = ArticleGetResult {
        article_id: req.aid,
        state: req.loaded.state,
        mime_class: decoded.mime_class.bits(),
        headers,
        parts: wire_parts,
        crypto: Vec::new(),
        thread: ArticleThreadWire {
            parent: req.loaded.parent,
            root: req.loaded.root,
            depth: req.loaded.depth,
        },
        unread: req.sel.unread,
        mflags: req.sel.mflags,
        xref: req.sel.xref,
        fetched_remote: req.fetched_remote,
        date_epoch: decoded.date_epoch,
        revisions: req.loaded.revisions,
    };
    (result, packer.blob_buf)
}

fn map_html_meta_wire(meta: HtmlAnalysis) -> ArticleHtmlMetaWire {
    ArticleHtmlMetaWire {
        rich: meta.rich,
        has_plain_alt: meta.has_plain_alt,
        remote_images: meta.remote_images,
        tracking_pixels: meta.tracking_pixels,
        remote_domains: meta.remote_domains,
        cid_images: meta.cid_images,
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
