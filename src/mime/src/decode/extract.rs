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

//! On-demand MIME part materialization and HTML bundle extraction.

use mail_parser::{
    MessageParser, MessagePart, PartKind as MpPartKind,
};

use super::headers::extract_display_headers;
use super::mbox::repair_broken_multipart;
use super::tree::{decode_part_text, part_mime_pair};
use super::{
    BrowseHtmlBundle, DecodeOptions, EmbedCidMode, EmbedHtmlBundle,
    ExtractedPart, HeaderDisplayMode, decode_article,
};
use crate::charset::decode_text_bytes;
use crate::html::{
    analyze_html_part, encode_base64, sanitize_and_render_html,
    sanitize_html_embed,
};
use crate::parts::{PartKind, PartPayload};
use crate::wash::WashOptions;

/// Extract a single decoded MIME part matching [`decode_article`]
/// numbering, with optional media type or charset reinterpretation.
#[must_use]
pub fn extract_article_part(
    raw: &[u8],
    part_id: u32,
    opts: &DecodeOptions,
    mime_override: Option<&str>,
    charset_override: Option<&str>,
    render_inline: bool,
) -> Option<ExtractedPart> {
    let mut dec_opts = opts.clone();
    dec_opts.quote_fold = false;
    if let Some(cs) =
        charset_override.map(str::trim).filter(|s| !s.is_empty())
    {
        dec_opts.charset = Some(cs.to_owned());
    }
    let decoded = decode_article(raw, &dec_opts);
    let part = decoded.parts.into_iter().find(|p| p.id == part_id)?;

    let eff_mime = mime_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(|| part.mime.clone(), str::to_ascii_lowercase);
    let cs_ovr =
        charset_override.map(str::trim).filter(|s| !s.is_empty());

    let raw_bytes = match part.payload {
        PartPayload::Binary(b) => b,
        PartPayload::Text(t) => t.into_bytes(),
    };

    let bytes = if let Some(cs) = cs_ovr {
        // Explicit charset re-decoding (e.g. `K C` on binary or
        // mislabeled text part).
        decode_text_bytes(&raw_bytes, Some(cs)).text.into_bytes()
    } else if render_inline && eff_mime == "text/html" {
        let txt = decode_text_bytes(&raw_bytes, None).text;
        sanitize_and_render_html(&txt).unwrap_or(txt).into_bytes()
    } else if render_inline && eff_mime.starts_with("text/") {
        decode_text_bytes(&raw_bytes, None).text.into_bytes()
    } else {
        raw_bytes
    };

    Some(ExtractedPart {
        id: part.id,
        mime: eff_mime,
        name: part.name,
        bytes,
    })
}

/// Extract `text/html` parts and any `cid:`-referenced inline images
/// from `raw` so `nnusd` can stage a self-contained HTML document for
/// external browser viewing (`K H`).
#[must_use]
pub fn extract_browse_html_bundle(
    raw: &[u8],
    include_headers: bool,
    repair_multipart: bool,
) -> Option<BrowseHtmlBundle> {
    let repaired;
    let eff = if repair_multipart
        && let Some(fixed) = repair_broken_multipart(raw)
    {
        repaired = fixed;
        repaired.as_slice()
    } else {
        raw
    };
    let msg = MessageParser::new().parse(eff)?;
    let mut html_chunks: Vec<String> = Vec::new();
    let mut cid_files: Vec<(String, String, Vec<u8>)> = Vec::new();
    collect_html_and_cids(
        msg.root_part(),
        &mut html_chunks,
        &mut cid_files,
    );
    if html_chunks.is_empty() {
        return None;
    }

    let mut combined = String::new();
    if include_headers {
        let hdrs = extract_display_headers(
            eff,
            &msg,
            HeaderDisplayMode::Standard,
        );
        append_browse_headers_html(&mut combined, &hdrs);
    }
    for (idx, chunk) in html_chunks.into_iter().enumerate() {
        if idx > 0 {
            combined.push_str("\n<hr>\n");
        }
        combined.push_str(&chunk);
    }

    let mut resources = Vec::with_capacity(cid_files.len());
    for (cid, fname, bytes) in cid_files {
        let needle_exact = format!("cid:{cid}");
        combined = combined.replace(&needle_exact, &fname);
        let needle_lower =
            format!("cid:{}", cid.to_ascii_lowercase());
        combined = combined.replace(&needle_lower, &fname);
        resources.push((fname, bytes));
    }

    let doc = if combined.to_ascii_lowercase().contains("<html") {
        combined
    } else {
        format!(
            concat!(
                "<!DOCTYPE html><html><head>",
                "<meta charset=\"utf-8\"></head>",
                "<body>\n{body}\n</body></html>\n"
            ),
            body = combined
        )
    };
    Some(BrowseHtmlBundle {
        html: doc.into_bytes(),
        resources,
    })
}

fn append_browse_headers_html(
    out: &mut String,
    hdrs: &[(String, String)],
) {
    if hdrs.is_empty() {
        return;
    }
    out.push_str(concat!(
        "<div style=\"font-family:monospace;",
        "border-bottom:1px solid #888;",
        "margin-bottom:1em;padding-bottom:0.5em;\">\n",
    ));
    for (k, v) in hdrs {
        out.push_str("<div><b>");
        out.push_str(&escape_html_basic(k));
        out.push_str(":</b> ");
        out.push_str(&escape_html_basic(v));
        out.push_str("</div>\n");
    }
    out.push_str("</div>\n");
}

fn collect_html_and_cids(
    part: MessagePart<'_>,
    html_chunks: &mut Vec<String>,
    cid_files: &mut Vec<(String, String, Vec<u8>)>,
) {
    let (ctype, subtype) = part_mime_pair(&part);
    if part.is_multipart() || ctype == "multipart" {
        for child in part.children() {
            collect_html_and_cids(child, html_chunks, cid_files);
        }
        return;
    }
    if let MpPartKind::Message(nested) = part.kind() {
        collect_html_and_cids(
            nested.root_part(),
            html_chunks,
            cid_files,
        );
        return;
    }
    if ctype == "text" && subtype == "html" {
        let dt = decode_part_text(&part, None);
        if !dt.text.trim().is_empty() {
            html_chunks.push(dt.text);
        }
        return;
    }
    if ctype == "image"
        && let Some(raw_cid) = part.content_id()
    {
        let cid = raw_cid
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>');
        if !cid.is_empty() {
            let ext = match subtype.as_str() {
                "png" => "png",
                "jpeg" | "jpg" => "jpg",
                "gif" => "gif",
                "webp" => "webp",
                "svg+xml" => "svg",
                _ => "bin",
            };
            let idx = cid_files.len() + 1;
            let fname = format!("cid-{idx}.{ext}");
            cid_files.push((
                cid.to_owned(),
                fname,
                part.decoded().into_owned(),
            ));
        }
    }
}

/// Extract and sanitize `text/html` content and inline `cid:` raster
/// images for embedded WebKit or `shr` rendering (`embed-html`).
///
/// Honors `allow_remote_images` (always stripping tracking pixels),
/// never permits SVG/script execution, and supports `tmpfs` sibling
/// staging ([`EmbedCidMode::StageFiles`]) or zero-disk small-image
/// `data:` URI inlining ([`EmbedCidMode::InlineDataUri`]).
#[must_use]
pub fn extract_embed_html_bundle(
    raw: &[u8],
    part_id: Option<u32>,
    allow_remote_images: bool,
    repair_multipart: bool,
    cid_mode: EmbedCidMode,
) -> Option<EmbedHtmlBundle> {
    let repaired;
    let eff = if repair_multipart
        && let Some(fixed) = repair_broken_multipart(raw)
    {
        repaired = fixed;
        repaired.as_slice()
    } else {
        raw
    };
    let msg = MessageParser::new().parse(eff)?;
    let mut html_chunks: Vec<String> = Vec::new();
    let mut cid_items: Vec<CidResource> = Vec::new();
    let mut has_plain_alt = false;
    collect_embed_html_and_cids(
        msg.root_part(),
        &mut html_chunks,
        &mut cid_items,
        &mut has_plain_alt,
    );
    if html_chunks.is_empty() {
        return None;
    }

    let raw_html =
        select_embed_html_chunk(eff, &html_chunks, part_id);
    let analysis = analyze_html_part(
        &raw_html,
        has_plain_alt,
        u32::try_from(cid_items.len()).unwrap_or(u32::MAX),
    );
    let (rewritten, resources) =
        rewrite_embed_cids(raw_html, cid_items, cid_mode);
    let sanitized =
        sanitize_html_embed(&rewritten, allow_remote_images);
    Some(EmbedHtmlBundle {
        html: sanitized.html.into_bytes(),
        resources,
        analysis,
    })
}

fn rewrite_embed_cids(
    mut html: String,
    cid_items: Vec<CidResource>,
    cid_mode: EmbedCidMode,
) -> (String, Vec<(String, Vec<u8>)>) {
    const MAX_INLINE_IMG_BYTES: usize = 512 * 1024;
    const MAX_INLINE_TOTAL_BYTES: usize = 4 * 1024 * 1024;

    let mut resources: Vec<(String, Vec<u8>)> = Vec::new();
    let mut inlined_total = 0usize;
    let mut next_idx = 1usize;

    for item in cid_items {
        let Some((norm_mime, ext)) =
            safe_embed_raster_mime(&item.mime)
        else {
            continue;
        };
        match cid_mode {
            EmbedCidMode::StageFiles => {
                let fname = format!("cid-{next_idx}.{ext}");
                let (next_html, matched) =
                    replace_cid_ci(&html, &item.cid, &fname);
                if matched {
                    html = next_html;
                    resources.push((fname, item.bytes));
                    next_idx += 1;
                }
            }
            EmbedCidMode::InlineDataUri => {
                let size = item.bytes.len();
                if size <= MAX_INLINE_IMG_BYTES
                    && inlined_total.saturating_add(size)
                        <= MAX_INLINE_TOTAL_BYTES
                {
                    let data_uri = format!(
                        "data:{norm_mime};base64,{}",
                        encode_base64(&item.bytes)
                    );
                    let (next_html, matched) =
                        replace_cid_ci(&html, &item.cid, &data_uri);
                    if matched {
                        html = next_html;
                        inlined_total =
                            inlined_total.saturating_add(size);
                    }
                }
            }
        }
    }
    (html, resources)
}

struct CidResource {
    cid: String,
    mime: String,
    bytes: Vec<u8>,
}

fn collect_embed_html_and_cids(
    part: MessagePart<'_>,
    html_chunks: &mut Vec<String>,
    cid_items: &mut Vec<CidResource>,
    has_plain_alt: &mut bool,
) {
    let (ctype, subtype) = part_mime_pair(&part);
    if part.is_multipart() || ctype == "multipart" {
        let children: Vec<MessagePart<'_>> =
            part.children().collect();
        if subtype == "alternative"
            && children.iter().any(|c| {
                let (t, s) = part_mime_pair(c);
                t == "text" && s == "plain"
            })
        {
            *has_plain_alt = true;
        }
        for child in children {
            collect_embed_html_and_cids(
                child,
                html_chunks,
                cid_items,
                has_plain_alt,
            );
        }
        return;
    }
    if let MpPartKind::Message(nested) = part.kind() {
        collect_embed_html_and_cids(
            nested.root_part(),
            html_chunks,
            cid_items,
            has_plain_alt,
        );
        return;
    }
    if ctype == "text" && subtype == "html" {
        let dt = decode_part_text(&part, None);
        if !dt.text.trim().is_empty() {
            html_chunks.push(dt.text);
        }
        return;
    }
    if ctype == "image"
        && let Some(raw_cid) = part.content_id()
    {
        let cid = raw_cid
            .trim()
            .trim_start_matches('<')
            .trim_end_matches('>');
        if !cid.is_empty() {
            cid_items.push(CidResource {
                cid: cid.to_owned(),
                mime: format!("{ctype}/{subtype}"),
                bytes: part.decoded().into_owned(),
            });
        }
    }
}

fn select_embed_html_chunk(
    raw: &[u8],
    chunks: &[String],
    part_id: Option<u32>,
) -> String {
    if chunks.len() == 1 {
        return chunks[0].clone();
    }
    if let Some(pid) = part_id {
        let opts = DecodeOptions {
            wash: WashOptions {
                view_all_parts: true,
                ..WashOptions::default()
            },
            ..DecodeOptions::default()
        };
        let dec = decode_article(raw, &opts);
        let mut html_ord = 0usize;
        for p in &dec.parts {
            if p.kind == PartKind::HtmlText {
                if p.id == pid
                    && let Some(chunk) = chunks.get(html_ord)
                {
                    return chunk.clone();
                }
                html_ord += 1;
            }
        }
    }
    chunks.join("\n<hr>\n")
}

fn safe_embed_raster_mime(
    mime: &str,
) -> Option<(&'static str, &'static str)> {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => Some(("image/png", "png")),
        "image/jpeg" | "image/jpg" => Some(("image/jpeg", "jpg")),
        "image/gif" => Some(("image/gif", "gif")),
        "image/webp" => Some(("image/webp", "webp")),
        _ => None,
    }
}

fn replace_cid_ci(
    html: &str,
    cid: &str,
    replacement: &str,
) -> (String, bool) {
    let needle = format!("cid:{cid}");
    let nbytes = needle.as_bytes();
    let hbytes = html.as_bytes();
    if nbytes.is_empty() || hbytes.len() < nbytes.len() {
        return (html.to_owned(), false);
    }
    let mut out = String::with_capacity(html.len());
    let mut i = 0usize;
    let mut matched = false;
    while i < hbytes.len() {
        if i + nbytes.len() <= hbytes.len()
            && hbytes[i..i + nbytes.len()]
                .eq_ignore_ascii_case(nbytes)
        {
            out.push_str(replacement);
            i += nbytes.len();
            matched = true;
        } else if let Some(ch) =
            html.get(i..).and_then(|s| s.chars().next())
        {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    (out, matched)
}

fn escape_html_basic(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}
