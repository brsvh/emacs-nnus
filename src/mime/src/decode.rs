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

//! Top-level tolerant RFC 5322 / MIME decoder and classifier.

use std::collections::VecDeque;

use mail_parser::{
    Address, AddressList, HeaderValue, Message, MessageParser,
    MessagePart, PartKind as MpPartKind,
};
use serde::{Deserialize, Serialize};

use crate::charset::{
    DecodedText, decode_text_bytes, is_utf8_or_ascii_label,
    normalize_charset_label, normalize_lf,
};
use crate::classify::{
    MimeClass, has_binary_encoding, has_inline_pgp_encrypted,
    has_inline_pgp_signed, has_patch_lines,
};
use crate::flowed::unflow_rfc3676;
use crate::html::{
    HtmlAnalysis, analyze_html_part, encode_base64,
    sanitize_and_render_html, sanitize_html_embed,
};
use crate::parts::{
    DecodedPart, PartKind, PartPayload, probe_image_dimensions,
    split_text_into_parts,
};
use crate::wash::{
    WashOptions, apply_part_wash, wash_body_text, wash_headers,
};

/// Header selection mode for [`decode_article`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HeaderDisplayMode {
    /// Core human-readable headers matching classic newsreader
    /// defaults (`From`, `Newsgroups`, `To`, `Cc`, `Subject`,
    /// `Date`, `Reply-To`, `Followup-To`, `Organization`,
    /// `Keywords`, etc.).
    #[default]
    Standard,
    /// All RFC 5322 headers preserved in message order (including
    /// `Message-ID`, `References`, `Received`, `Xref`, and
    /// `Content-Type`).
    All,
    /// Suppress all headers (`W W h`).
    None,
}

/// Options controlling [`decode_article`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeOptions {
    /// Preferred MIME types for `multipart/alternative` selection.
    pub prefer: Vec<String>,
    /// Mark contiguous `>= 4`-line quotes as `fold: true`.
    pub quote_fold: bool,
    /// Header filtering mode (`Standard`, `All`, or `None`).
    pub headers: HeaderDisplayMode,
    /// Optional explicit charset overriding MIME-declared labels.
    pub charset: Option<String>,
    /// Declarative washing toggles (all off by default).
    pub wash: WashOptions,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self {
            prefer: vec![
                "text/plain".to_owned(),
                "text/html".to_owned(),
            ],
            quote_fold: true,
            headers: HeaderDisplayMode::Standard,
            charset: None,
            wash: WashOptions::default(),
        }
    }
}

/// Fully decoded article ready for IPC, terminal rendering, or
/// Tantivy indexing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedArticle {
    /// Ordered UTF-8 decoded display headers `[name, value]`.
    pub headers: Vec<(String, String)>,
    /// Structured rendering parts.
    pub parts: Vec<DecodedPart>,
    /// Computed 8-bit `article.mime_class` bitmask.
    pub mime_class: MimeClass,
    /// Unquoted plain text accumulated across visible text parts.
    pub plain_text_noquote: String,
    /// Parsed `Date:` Unix epoch seconds, if present and valid.
    pub date_epoch: Option<i64>,
}

struct DecodeCtx<'a> {
    opts: &'a DecodeOptions,
    next_id: u32,
    parts: Vec<DecodedPart>,
    noquote: String,
    cid_images: u32,
    has_plain_alt: bool,
}

/// Decode a raw RFC 5322 article into UTF-8 headers, structured
/// parts, and its 8-bit [`MimeClass`].
///
/// Designed to be infallible: malformed MIME trees, broken charset
/// names, and raw 8-bit bytes degrade cleanly without panicking.
#[must_use]
pub fn decode_article(
    raw: &[u8],
    opts: &DecodeOptions,
) -> DecodedArticle {
    let repaired;
    let effective_raw = if opts.wash.repair_multipart
        && let Some(fixed) = repair_broken_multipart(raw)
    {
        repaired = fixed;
        repaired.as_slice()
    } else {
        raw
    };
    decode_article_inner(effective_raw, opts)
}

fn decode_article_inner(
    raw: &[u8],
    opts: &DecodeOptions,
) -> DecodedArticle {
    let mut mime_class = MimeClass::empty();
    let mut ctx = DecodeCtx {
        opts,
        next_id: 1,
        parts: Vec::new(),
        noquote: String::new(),
        cid_images: 0,
        has_plain_alt: false,
    };

    let charset_override = opts
        .charset
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let Some(msg) = MessageParser::new().parse(raw) else {
        let dt = decode_text_bytes(raw, charset_override);
        if dt.non_utf8 {
            mime_class.insert(MimeClass::NON_UTF8);
        }
        classify_text_flags(&dt.text, &mut mime_class);
        let body = if opts.wash.has_body_wash() {
            wash_body_text(dt.text, charset_override, &opts.wash)
        } else {
            dt.text
        };
        let mut parts = split_text_into_parts(
            &body,
            "text/plain",
            dt.charset_orig.as_deref(),
            opts.quote_fold,
            &mut ctx.next_id,
            &mut ctx.noquote,
        );
        if !opts.wash.is_default() {
            apply_part_wash(&mut parts, &opts.wash);
        }
        return DecodedArticle {
            headers: Vec::new(),
            parts,
            mime_class,
            plain_text_noquote: ctx.noquote,
            date_epoch: None,
        };
    };

    let date_epoch = msg.date().map(|dt| dt.to_timestamp());
    ctx.cid_images = count_cid_images(msg.root_part());
    let mut headers =
        extract_display_headers(raw, &msg, opts.headers);
    if opts.wash.has_header_wash() && !headers.is_empty() {
        let raw_hdrs = extract_raw_header_pairs(raw);
        wash_headers(&mut headers, &raw_hdrs, date_epoch, &opts.wash);
    }
    let mut saw_leaf = false;
    walk_tree(
        msg.root_part(),
        Some(&mut ctx),
        &mut mime_class,
        &mut saw_leaf,
    );

    if !saw_leaf
        && let Some(raw_body) = split_raw_body(raw)
        && !raw_body.is_empty()
    {
        let dt = decode_text_bytes(raw_body, charset_override);
        if dt.non_utf8 {
            mime_class.insert(MimeClass::NON_UTF8);
        }
        classify_text_flags(&dt.text, &mut mime_class);
        let body = if opts.wash.has_body_wash() {
            wash_body_text(dt.text, charset_override, &opts.wash)
        } else {
            dt.text
        };
        let fallback = split_text_into_parts(
            &body,
            "text/plain",
            dt.charset_orig.as_deref(),
            opts.quote_fold,
            &mut ctx.next_id,
            &mut ctx.noquote,
        );
        ctx.parts.extend(fallback);
    }

    if !opts.wash.is_default() {
        apply_part_wash(&mut ctx.parts, &opts.wash);
    }

    DecodedArticle {
        headers,
        parts: ctx.parts,
        mime_class,
        plain_text_noquote: ctx.noquote,
        date_epoch,
    }
}

/// Optional extra headers (`To`, `Cc`, `Keywords`, `List-Id`,
/// `Newsgroups`, `X-Nnus-Feed-Link`) persisted as JSON in
/// `article.extra` when available from full bodies or envelopes.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ExtraHeaders {
    /// Decoded `To` header value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    /// Decoded `Cc` header value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cc: Option<String>,
    /// Decoded `Keywords` header value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keywords: Option<String>,
    /// Decoded `List-Id` mailing list header value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_id: Option<String>,
    /// Decoded `Newsgroups` header value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newsgroups: Option<String>,
    /// Synthesized feed item permalink (`X-Nnus-Feed-Link`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl ExtraHeaders {
    /// Return whether all optional extra header fields are absent.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.to.is_none()
            && self.cc.is_none()
            && self.keywords.is_none()
            && self.list_id.is_none()
            && self.newsgroups.is_none()
            && self.url.is_none()
    }
}

/// Fast classification of a raw RFC 5322 message into its 8-bit
/// [`MimeClass`] bitmask (without HTML-to-text rendering).
///
/// Shares the exact tree-walking classifier with [`decode_article`]
/// so `classify_raw(raw) == decode_article(raw, opts).mime_class`
/// always holds.
#[must_use]
pub fn classify_raw(raw: &[u8]) -> MimeClass {
    classify_and_extract_extra(raw).0
}

/// Classify a raw RFC 5322 message and extract optional `To`, `Cc`,
/// and `Keywords` headers in a single parse pass.
#[must_use]
pub fn classify_and_extract_extra(
    raw: &[u8],
) -> (MimeClass, Option<ExtraHeaders>) {
    let mut cls = MimeClass::empty();
    let Some(msg) = MessageParser::new().parse(raw) else {
        let dt = decode_text_bytes(raw, None);
        if dt.non_utf8 {
            cls.insert(MimeClass::NON_UTF8);
        }
        classify_text_flags(&dt.text, &mut cls);
        return (cls, None);
    };

    let extra = extract_extra_from_message(&msg);
    let mut saw_leaf = false;
    walk_tree(msg.root_part(), None, &mut cls, &mut saw_leaf);

    if !saw_leaf
        && let Some(raw_body) = split_raw_body(raw)
        && !raw_body.is_empty()
    {
        let dt = decode_text_bytes(raw_body, None);
        if dt.non_utf8 {
            cls.insert(MimeClass::NON_UTF8);
        }
        classify_text_flags(&dt.text, &mut cls);
    }

    (cls, extra)
}

/// Extract optional `To`, `Cc`, and `Keywords` headers from a raw
/// RFC 5322 article.
#[must_use]
pub fn extract_extra_headers(raw: &[u8]) -> Option<ExtraHeaders> {
    let msg = MessageParser::new().parse(raw)?;
    extract_extra_from_message(&msg)
}

fn walk_tree(
    part: MessagePart<'_>,
    mut out: Option<&mut DecodeCtx<'_>>,
    mime_class: &mut MimeClass,
    saw_leaf: &mut bool,
) {
    let (ctype, subtype) = part_mime_pair(&part);

    if part.is_multipart() || ctype == "multipart" {
        mime_class.insert(MimeClass::MULTIPART);
        let children: Vec<MessagePart<'_>> =
            part.children().collect();
        match subtype.as_str() {
            "signed" => {
                mime_class.insert(MimeClass::SIGNED);
                if let Some(&first) = children.first() {
                    walk_tree(first, out, mime_class, saw_leaf);
                }
                return;
            }
            "encrypted" => {
                mime_class.insert(MimeClass::ENCRYPTED);
                *saw_leaf = true;
                if let Some(ctx) = out {
                    let id = ctx.next_id;
                    ctx.next_id += 1;
                    ctx.parts.push(DecodedPart {
                        id,
                        kind: PartKind::Notice,
                        mime: "multipart/encrypted".to_owned(),
                        charset_orig: None,
                        name: None,
                        depth: None,
                        fold: false,
                        lines: Some(1),
                        width: None,
                        height: None,
                        html_meta: None,
                        payload: PartPayload::Text(
                            concat!(
                                "[Encrypted MIME message; ",
                                "decryption requires crypto engine]"
                            )
                            .to_owned(),
                        ),
                    });
                }
                return;
            }
            "alternative" => {
                if let Some(ctx) = out {
                    let prev_plain = ctx.has_plain_alt;
                    ctx.has_plain_alt = prev_plain
                        || children.iter().any(|c| {
                            let (t, s) = part_mime_pair(c);
                            t == "text" && s == "plain"
                        });
                    if ctx.opts.wash.view_all_parts {
                        for &child in &children {
                            walk_tree(
                                child,
                                Some(ctx),
                                mime_class,
                                saw_leaf,
                            );
                        }
                    } else {
                        let chosen_idx = pick_alternative_index(
                            &children,
                            &ctx.opts.prefer,
                        );
                        for (i, &child) in children.iter().enumerate()
                        {
                            if Some(i) == chosen_idx {
                                walk_tree(
                                    child,
                                    Some(ctx),
                                    mime_class,
                                    saw_leaf,
                                );
                            } else {
                                walk_tree(
                                    child, None, mime_class, saw_leaf,
                                );
                            }
                        }
                    }
                    ctx.has_plain_alt = prev_plain;
                } else {
                    for &child in &children {
                        walk_tree(child, None, mime_class, saw_leaf);
                    }
                }
                return;
            }
            _ => {
                for child in children {
                    walk_tree(
                        child,
                        out.as_deref_mut(),
                        mime_class,
                        saw_leaf,
                    );
                }
                return;
            }
        }
    }

    if ctype == "application"
        && (subtype == "pgp-signature"
            || subtype == "pkcs7-signature")
    {
        mime_class.insert(MimeClass::SIGNED);
        return;
    }

    if ctype == "application"
        && (subtype == "pkcs7-mime" || subtype == "pgp-encrypted")
    {
        mime_class.insert(MimeClass::ENCRYPTED);
        *saw_leaf = true;
        if let Some(ctx) = out {
            let id = ctx.next_id;
            ctx.next_id += 1;
            ctx.parts.push(DecodedPart {
                id,
                kind: PartKind::Notice,
                mime: format!("{ctype}/{subtype}"),
                charset_orig: None,
                name: part.attachment_name().map(str::to_owned),
                depth: None,
                fold: false,
                lines: Some(1),
                width: None,
                height: None,
                html_meta: None,
                payload: PartPayload::Text(
                    concat!(
                        "[Encrypted payload; decryption ",
                        "requires crypto engine]"
                    )
                    .to_owned(),
                ),
            });
        }
        return;
    }

    // Handle forwarded message/rfc822 before attachment check so
    // nested messages are decoded rather than swallowed as binary.
    if let MpPartKind::Message(nested) = part.kind() {
        walk_tree(nested.root_part(), out, mime_class, saw_leaf);
        return;
    }

    let full_mime = format!("{ctype}/{subtype}");
    let attach = is_attachment_part(&part, &ctype, &subtype);

    if ctype == "image" {
        if attach {
            mime_class.insert(MimeClass::ATTACHMENT);
        }
        *saw_leaf = true;
        if let Some(ctx) = out {
            let bytes = part.decoded().into_owned();
            let dims = probe_image_dimensions(&bytes);
            let id = ctx.next_id;
            ctx.next_id += 1;
            ctx.parts.push(DecodedPart {
                id,
                kind: PartKind::Image,
                mime: full_mime,
                charset_orig: None,
                name: part.attachment_name().map(str::to_owned),
                depth: None,
                fold: false,
                lines: None,
                width: dims.map(|(w, _)| w),
                height: dims.map(|(_, h)| h),
                html_meta: None,
                payload: PartPayload::Binary(bytes),
            });
        }
        return;
    }

    if attach && ctype != "text" {
        mime_class.insert(MimeClass::ATTACHMENT);
        *saw_leaf = true;
        if let Some(ctx) = out {
            let bytes = part.decoded().into_owned();
            let id = ctx.next_id;
            ctx.next_id += 1;
            ctx.parts.push(DecodedPart {
                id,
                kind: PartKind::Attachment,
                mime: full_mime,
                charset_orig: None,
                name: part.attachment_name().map(str::to_owned),
                depth: None,
                fold: false,
                lines: None,
                width: None,
                height: None,
                html_meta: None,
                payload: PartPayload::Binary(bytes),
            });
        }
        return;
    }

    if ctype == "text" && subtype == "html" {
        if attach {
            mime_class.insert(MimeClass::ATTACHMENT);
        }
        mime_class.insert(MimeClass::HTML);
        *saw_leaf = true;
        if let Some(ctx) = out {
            let cs_ovr = ctx
                .opts
                .charset
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let dt = decode_part_text(&part, cs_ovr);
            if dt.non_utf8 {
                mime_class.insert(MimeClass::NON_UTF8);
            }
            let analysis = analyze_html_part(
                &dt.text,
                ctx.has_plain_alt,
                ctx.cid_images,
            );
            if ctx.opts.wash.html_source {
                let raw_html = dt.text;
                let line_count =
                    raw_html.split('\n').count().max(1) as u32;
                let id = ctx.next_id;
                ctx.next_id += 1;
                ctx.parts.push(DecodedPart {
                    id,
                    kind: PartKind::Code,
                    mime: full_mime,
                    charset_orig: dt.charset_orig,
                    name: part.attachment_name().map(str::to_owned),
                    depth: None,
                    fold: false,
                    lines: Some(line_count),
                    width: None,
                    height: None,
                    html_meta: Some(analysis),
                    payload: PartPayload::Text(raw_html),
                });
                return;
            }
            let rendered = sanitize_and_render_html(&dt.text)
                .unwrap_or_else(|_| String::new());
            let rendered = if ctx.opts.wash.has_body_wash() {
                wash_body_text(rendered, cs_ovr, &ctx.opts.wash)
            } else {
                rendered
            };
            if !rendered.is_empty() {
                if !ctx.noquote.is_empty() {
                    ctx.noquote.push('\n');
                }
                ctx.noquote.push_str(&rendered);
            }
            let line_count =
                rendered.split('\n').count().max(1) as u32;
            let id = ctx.next_id;
            ctx.next_id += 1;
            ctx.parts.push(DecodedPart {
                id,
                kind: PartKind::HtmlText,
                mime: full_mime,
                charset_orig: dt.charset_orig,
                name: part.attachment_name().map(str::to_owned),
                depth: None,
                fold: false,
                lines: Some(line_count),
                width: None,
                height: None,
                html_meta: Some(analysis),
                payload: PartPayload::Text(rendered),
            });
        } else if is_non_utf8_text_part(&part) {
            mime_class.insert(MimeClass::NON_UTF8);
        }
        return;
    }

    if ctype == "text" || part.is_text() {
        if attach {
            mime_class.insert(MimeClass::ATTACHMENT);
        }
        if subtype == "x-diff" || subtype == "x-patch" {
            mime_class.insert(MimeClass::PATCH);
        }
        *saw_leaf = true;
        let cs_ovr = out.as_deref().and_then(|ctx| {
            ctx.opts
                .charset
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        });
        let dt = decode_part_text(&part, cs_ovr);
        if dt.non_utf8 {
            mime_class.insert(MimeClass::NON_UTF8);
        }
        classify_text_flags(&dt.text, mime_class);

        let Some(ctx) = out else {
            return;
        };

        let mut text = dt.text;
        let (is_flowed, delsp) = flowed_params(&part);
        if is_flowed && subtype == "plain" {
            text = unflow_rfc3676(&text, delsp);
        }
        if ctx.opts.wash.has_body_wash() {
            text = wash_body_text(text, cs_ovr, &ctx.opts.wash);
        }

        if subtype == "x-diff" || subtype == "x-patch" {
            if !ctx.noquote.is_empty() {
                ctx.noquote.push('\n');
            }
            ctx.noquote.push_str(&text);
            let lines = text.split('\n').count().max(1) as u32;
            let id = ctx.next_id;
            ctx.next_id += 1;
            ctx.parts.push(DecodedPart {
                id,
                kind: PartKind::Diff,
                mime: full_mime,
                charset_orig: dt.charset_orig,
                name: part.attachment_name().map(str::to_owned),
                depth: None,
                fold: false,
                lines: Some(lines),
                width: None,
                height: None,
                html_meta: None,
                payload: PartPayload::Text(text),
            });
            return;
        }

        let split = split_text_into_parts(
            &text,
            &full_mime,
            dt.charset_orig.as_deref(),
            ctx.opts.quote_fold,
            &mut ctx.next_id,
            &mut ctx.noquote,
        );
        ctx.parts.extend(split);
        return;
    }

    mime_class.insert(MimeClass::ATTACHMENT);
    *saw_leaf = true;
    if let Some(ctx) = out {
        let bytes = part.decoded().into_owned();
        let id = ctx.next_id;
        ctx.next_id += 1;
        ctx.parts.push(DecodedPart {
            id,
            kind: PartKind::Attachment,
            mime: full_mime,
            charset_orig: None,
            name: part.attachment_name().map(str::to_owned),
            depth: None,
            fold: false,
            lines: None,
            width: None,
            height: None,
            html_meta: None,
            payload: PartPayload::Binary(bytes),
        });
    }
}

fn classify_text_flags(text: &str, cls: &mut MimeClass) {
    if has_patch_lines(text) {
        cls.insert(MimeClass::PATCH);
    }
    if has_inline_pgp_signed(text) {
        cls.insert(MimeClass::SIGNED);
    }
    if has_inline_pgp_encrypted(text) {
        cls.insert(MimeClass::ENCRYPTED);
    }
    if has_binary_encoding(text) {
        cls.insert(MimeClass::BINARY);
    }
}

fn pick_alternative_index(
    children: &[MessagePart<'_>],
    prefer: &[String],
) -> Option<usize> {
    for want in prefer {
        let want_lower = want.to_ascii_lowercase();
        for (i, child) in children.iter().enumerate() {
            let (ct, st) = part_mime_pair(child);
            let full = format!("{ct}/{st}");
            if full == want_lower {
                return Some(i);
            }
            if ct == "multipart"
                && st == "related"
                && want_lower == "text/html"
            {
                return Some(i);
            }
        }
    }
    children.len().checked_sub(1)
}

fn is_non_utf8_text_part(part: &MessagePart<'_>) -> bool {
    if let Some(raw_label) = declared_charset(part)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let norm = normalize_charset_label(raw_label);
        if !is_utf8_or_ascii_label(&norm) {
            return true;
        }
    }
    std::str::from_utf8(part.decoded().as_ref()).is_err()
}

fn part_mime_pair(part: &MessagePart<'_>) -> (String, String) {
    if let Some(ct) = part.content_type() {
        let ty = ct.ctype().to_ascii_lowercase();
        let sub =
            ct.subtype().unwrap_or("plain").to_ascii_lowercase();
        (ty, sub)
    } else {
        ("text".to_owned(), "plain".to_owned())
    }
}

fn declared_charset<'m>(part: &MessagePart<'m>) -> Option<&'m str> {
    part.content_type()?.attribute("charset")
}

fn flowed_params(part: &MessagePart<'_>) -> (bool, bool) {
    let Some(ct) = part.content_type() else {
        return (false, false);
    };
    let is_flowed = ct
        .attribute("format")
        .is_some_and(|v| v.eq_ignore_ascii_case("flowed"));
    let delsp = ct
        .attribute("delsp")
        .is_some_and(|v| v.eq_ignore_ascii_case("yes"));
    (is_flowed, delsp)
}

fn is_attachment_part(
    part: &MessagePart<'_>,
    ctype: &str,
    subtype: &str,
) -> bool {
    if ctype == "multipart"
        || matches!(part.kind(), MpPartKind::Message(_))
    {
        return false;
    }
    if ctype == "application"
        && matches!(
            subtype,
            "pgp-signature"
                | "pkcs7-signature"
                | "pgp-encrypted"
                | "pkcs7-mime"
        )
    {
        return false;
    }
    if let Some(cd) = part.content_disposition()
        && cd.ctype().eq_ignore_ascii_case("attachment")
    {
        return true;
    }
    if ctype == "text"
        && matches!(subtype, "plain" | "html" | "enriched")
    {
        return false;
    }
    part.attachment_name().is_some()
        || !matches!(ctype, "text" | "image")
}

fn decode_part_text(
    part: &MessagePart<'_>,
    charset_override: Option<&str>,
) -> DecodedText {
    // Always pull transfer-decoded raw bytes (Base64 / QP already
    // undone by `mail-parser`) and pass them through our tolerant
    // charset normalizer so broken labels (`3dutf-8`,
    // `utf-8stipulation`, `ibm437`, bare 8-bit) never lose data.
    let charset = charset_override.or_else(|| declared_charset(part));
    let raw_bytes = part.decoded();
    decode_text_bytes(raw_bytes.as_ref(), charset)
}

fn extract_extra_from_message(
    msg: &Message<'_>,
) -> Option<ExtraHeaders> {
    let mut extra = ExtraHeaders::default();
    for hdr in msg.headers().iter() {
        let hdr_name = hdr.name();
        let name = hdr_name.as_str();
        if extra.to.is_none() && name.eq_ignore_ascii_case("To") {
            extra.to = format_header_value(&hdr.value())
                .filter(|v| !v.is_empty());
        } else if extra.cc.is_none()
            && name.eq_ignore_ascii_case("Cc")
        {
            extra.cc = format_header_value(&hdr.value())
                .filter(|v| !v.is_empty());
        } else if extra.keywords.is_none()
            && name.eq_ignore_ascii_case("Keywords")
        {
            extra.keywords = format_header_value(&hdr.value())
                .filter(|v| !v.is_empty());
        } else if extra.list_id.is_none()
            && name.eq_ignore_ascii_case("List-Id")
        {
            extra.list_id = format_header_value(&hdr.value())
                .filter(|v| !v.is_empty());
        } else if extra.newsgroups.is_none()
            && name.eq_ignore_ascii_case("Newsgroups")
        {
            extra.newsgroups = format_header_value(&hdr.value())
                .filter(|v| !v.is_empty());
        } else if extra.url.is_none()
            && name.eq_ignore_ascii_case("X-Nnus-Feed-Link")
        {
            extra.url = format_header_value(&hdr.value())
                .filter(|v| !v.is_empty());
        }
    }
    if extra.is_empty() { None } else { Some(extra) }
}

fn extract_display_headers(
    raw: &[u8],
    msg: &Message<'_>,
    mode: HeaderDisplayMode,
) -> Vec<(String, String)> {
    match mode {
        HeaderDisplayMode::Standard => extract_standard_headers(msg),
        HeaderDisplayMode::All => extract_all_headers(raw, msg),
        HeaderDisplayMode::None => Vec::new(),
    }
}

fn extract_raw_header_pairs(raw: &[u8]) -> Vec<(String, String)> {
    let hdr_bytes = split_raw_headers(raw);
    let text = String::from_utf8_lossy(hdr_bytes);
    let norm = normalize_lf(&text);
    let mut unfolded: Vec<String> = Vec::new();
    for line in norm.split('\n') {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(last) = unfolded.last_mut() {
                last.push('\n');
                last.push_str(line);
            }
        } else if !line.is_empty() {
            unfolded.push(line.to_owned());
        }
    }
    let mut out = Vec::with_capacity(unfolded.len());
    for line in unfolded {
        if let Some((k, v)) = line.split_once(':') {
            let name = k.trim();
            let val = v.trim_start();
            if !name.is_empty() && !val.is_empty() {
                out.push((name.to_owned(), val.to_owned()));
            }
        }
    }
    out
}

fn extract_standard_headers(
    msg: &Message<'_>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let order = [
        "From",
        "Newsgroups",
        "To",
        "Cc",
        "Bcc",
        "Subject",
        "Date",
        "Followup-To",
        "Reply-To",
        "Organization",
        "Summary",
        "Keywords",
        "Posted-To",
        "Mail-Copies-To",
        "Mail-Followup-To",
        "Apparently-To",
        "Resent-From",
        "X-Nnus-Feed-Link",
        "Archived-At",
    ];
    for wanted in order {
        for hdr in msg.headers().iter() {
            if hdr.name().as_str().eq_ignore_ascii_case(wanted)
                && let Some(val) = format_header_value(&hdr.value())
                && !val.is_empty()
            {
                out.push((wanted.to_owned(), val));
                break;
            }
        }
    }
    out
}

fn extract_all_headers(
    raw: &[u8],
    msg: &Message<'_>,
) -> Vec<(String, String)> {
    let mut received_vals = extract_raw_received_headers(raw);
    let mut out = Vec::with_capacity(msg.headers().len());
    for hdr in msg.headers().iter() {
        let name = hdr.name().as_str().to_owned();
        let val = match hdr.value() {
            HeaderValue::Received(_) => received_vals.pop_front(),
            other => format_header_value(&other),
        };
        if let Some(v) = val
            && !v.is_empty()
        {
            out.push((name, v));
        }
    }
    out
}

fn extract_raw_received_headers(raw: &[u8]) -> VecDeque<String> {
    let hdr_bytes = split_raw_headers(raw);
    let text = String::from_utf8_lossy(hdr_bytes);
    let norm = normalize_lf(&text);
    let mut unfolded: Vec<String> = Vec::new();
    for line in norm.split('\n') {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(last) = unfolded.last_mut() {
                last.push(' ');
                last.push_str(line.trim());
            }
        } else if !line.is_empty() {
            unfolded.push(line.to_owned());
        }
    }
    let mut out = VecDeque::new();
    for line in unfolded {
        if let Some((k, v)) = line.split_once(':')
            && k.trim().eq_ignore_ascii_case("Received")
        {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                out.push_back(trimmed.to_owned());
            }
        }
    }
    out
}

fn split_raw_headers(raw: &[u8]) -> &[u8] {
    for i in 0..raw.len() {
        if i + 4 <= raw.len() && &raw[i..i + 4] == b"\r\n\r\n" {
            return &raw[..i];
        }
        if i + 2 <= raw.len() && &raw[i..i + 2] == b"\n\n" {
            return &raw[..i];
        }
    }
    raw
}

fn format_header_value(val: &HeaderValue<'_>) -> Option<String> {
    match val {
        HeaderValue::Address(list) => Some(format_address_list(list)),
        HeaderValue::Text(s) => Some(clean_header_str(s)),
        HeaderValue::TextList(list) => Some(
            list.iter()
                .map(clean_header_str)
                .collect::<Vec<_>>()
                .join(", "),
        ),
        HeaderValue::DateTime(dt) => Some(dt.to_rfc3339()),
        HeaderValue::ContentType(ct) => {
            let mut s = ct.ctype().to_owned();
            if let Some(sub) = ct.subtype() {
                s.push('/');
                s.push_str(sub);
            }
            if let Some(cs) = ct.attribute("charset") {
                s.push_str("; charset=");
                s.push_str(cs);
            }
            Some(s)
        }
        HeaderValue::Received(_) | HeaderValue::Empty => None,
    }
}

fn format_address_list(list: &AddressList<'_>) -> String {
    list.iter()
        .filter_map(|addr| match addr {
            Address::Mailbox(mb) => match (mb.name(), mb.address()) {
                (Some(n), Some(e)) if !n.trim().is_empty() => {
                    Some(format!("{} <{e}>", clean_header_str(n)))
                }
                (_, Some(e)) => Some(e.to_owned()),
                (Some(n), None) => Some(clean_header_str(n)),
                (None, None) => None,
            },
            Address::Group(grp) => {
                let name = grp.name().unwrap_or("");
                let members = grp
                    .mailboxes()
                    .filter_map(|m| m.address())
                    .collect::<Vec<_>>()
                    .join(", ");
                Some(format!("{name}: {members};"))
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn clean_header_str(s: &str) -> String {
    normalize_lf(s).replace('\n', " ").trim().to_owned()
}

fn split_raw_body(raw: &[u8]) -> Option<&[u8]> {
    for i in 0..raw.len() {
        if i + 4 <= raw.len() && &raw[i..i + 4] == b"\r\n\r\n" {
            return Some(&raw[i + 4..]);
        }
        if i + 2 <= raw.len() && &raw[i..i + 2] == b"\n\n" {
            return Some(&raw[i + 2..]);
        }
    }
    None
}

/// Decoded MIME part materialized on demand for `article.part`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedPart {
    /// 1-indexed part identifier matching [`decode_article`].
    pub id: u32,
    /// Effective MIME type (applying any `mime_override`).
    pub mime: String,
    /// Original or overridden filename when available.
    pub name: Option<String>,
    /// Raw or re-decoded payload bytes.
    pub bytes: Vec<u8>,
}

/// HTML bundle staged for external browser viewing (`browse-html`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowseHtmlBundle {
    /// Complete UTF-8 HTML document bytes (with `cid:` rewritten).
    pub html: Vec<u8>,
    /// Sibling inline media files `(safe_filename, raw_bytes)`.
    pub resources: Vec<(String, Vec<u8>)>,
}

/// Strategy controlling how inline `cid:` images are delivered by
/// [`extract_embed_html_bundle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbedCidMode {
    /// Rewrite referenced raster `cid:` images to sibling filenames
    /// in [`EmbedHtmlBundle::resources`] for `tmpfs` staging.
    StageFiles,
    /// Inline small whitelisted raster `cid:` images directly as
    /// `data:<mime>;base64,...` URIs with zero disk I/O (used when
    /// `$XDG_RUNTIME_DIR` staging is unavailable).
    InlineDataUri,
}

/// Sanitized, CSP-hardened HTML bundle for embedded article viewing
/// (`article.part` `"embed-html"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedHtmlBundle {
    /// Complete UTF-8 HTML5 document bytes carrying a strict CSP
    /// `<meta>` header.
    pub html: Vec<u8>,
    /// Sibling inline raster media files `(safe_filename, raw_bytes)`
    /// to write alongside the HTML when staging via `tmpfs`.
    pub resources: Vec<(String, Vec<u8>)>,
    /// Structural complexity and privacy counts for the raw HTML.
    pub analysis: HtmlAnalysis,
}

/// Detect a multipart article whose `Content-Type` header is missing
/// and synthesize an in-memory `multipart/mixed` header so MIME
/// boundaries parse cleanly without modifying stored raw bytes.
#[must_use]
pub fn repair_broken_multipart(raw: &[u8]) -> Option<Vec<u8>> {
    let (hdr_end, body_start, sep_crlf) =
        find_header_body_split(raw)?;
    let hdr_bytes = &raw[..hdr_end];
    let hdr_str = String::from_utf8_lossy(hdr_bytes);
    // Already declares multipart? Keep intact.
    let mut has_multipart_ct = false;
    for line in hdr_str.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("content-type:")
            && lower.contains("multipart/")
        {
            has_multipart_ct = true;
            break;
        }
    }
    if has_multipart_ct {
        return None;
    }

    let body_bytes = &raw[body_start..];
    let body_str = String::from_utf8_lossy(body_bytes);
    let boundary = find_multipart_boundary(&body_str)?;

    let eol = if sep_crlf { "\r\n" } else { "\n" };
    let mut out = Vec::with_capacity(raw.len() + 128);
    // Copy original headers, dropping bare MIME-Version and
    // Content-Type lines (with folded continuations).
    let mut skip_folded = false;
    for raw_line in hdr_str.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.starts_with(' ') || line.starts_with('\t') {
            if skip_folded {
                continue;
            }
        } else {
            let lower = line.to_ascii_lowercase();
            skip_folded = lower.starts_with("mime-version:")
                || lower.starts_with("content-type:");
            if skip_folded {
                continue;
            }
        }
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(eol.as_bytes());
    }
    out.extend_from_slice(b"MIME-Version: 1.0");
    out.extend_from_slice(eol.as_bytes());
    out.extend_from_slice(
        format!(
            "Content-Type: multipart/mixed; boundary=\"{boundary}\""
        )
        .as_bytes(),
    );
    out.extend_from_slice(eol.as_bytes());
    out.extend_from_slice(eol.as_bytes());
    out.extend_from_slice(body_bytes);
    Some(out)
}

fn find_header_body_split(
    raw: &[u8],
) -> Option<(usize, usize, bool)> {
    for i in 0..raw.len() {
        if i + 3 < raw.len()
            && raw[i] == b'\r'
            && raw[i + 1] == b'\n'
            && raw[i + 2] == b'\r'
            && raw[i + 3] == b'\n'
        {
            return Some((i, i + 4, true));
        }
        if i + 1 < raw.len() && raw[i] == b'\n' && raw[i + 1] == b'\n'
        {
            return Some((i, i + 2, false));
        }
    }
    None
}

fn find_multipart_boundary(body: &str) -> Option<String> {
    let lines: Vec<&str> = body
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    for (idx, line) in lines.iter().enumerate() {
        let Some(cand) = line.strip_prefix("--") else {
            continue;
        };
        let token = cand.trim_end();
        if token.len() < 4
            || token.len() > 70
            || token.starts_with('-')
            || token.ends_with("--")
            || token.contains(' ')
            || token.contains('\t')
            || token.contains('"')
            || !token.is_ascii()
        {
            continue;
        }
        let open = format!("--{token}");
        let close = format!("--{token}--");
        let confirmed = lines[idx + 1..].iter().any(|l| {
            let t = l.trim_end();
            t == open || t == close
        });
        if confirmed {
            return Some(token.to_owned());
        }
    }
    None
}

/// Return raw body bytes strictly following the RFC 5322 header
/// separator (`\r\n\r\n` or `\n\n`).
#[must_use]
pub fn extract_raw_body_bytes(raw: &[u8]) -> &[u8] {
    split_raw_body(raw).unwrap_or(b"")
}

/// Format a raw RFC 5322 article as a standard Unix mbox entry with
/// `From <sender> <UTC asctime>` envelope line and `>From ` escaping.
#[must_use]
pub fn format_mbox_article(raw: &[u8]) -> Vec<u8> {
    let parsed = MessageParser::new().parse(raw);
    let sender = parsed
        .as_ref()
        .and_then(|m| extract_mbox_sender(m))
        .unwrap_or("MAILER-DAEMON");
    let epoch = parsed
        .as_ref()
        .and_then(|m| m.date().map(|d| d.to_timestamp()))
        .unwrap_or(0);
    let stamp = format_asctime_utc(epoch);

    let mut out = Vec::with_capacity(raw.len() + 96);
    out.extend_from_slice(
        format!("From {sender} {stamp}\n").as_bytes(),
    );

    let mut pos = 0usize;
    while pos < raw.len() {
        let mut end = pos;
        while end < raw.len() && raw[end] != b'\n' {
            end += 1;
        }
        let mut line = &raw[pos..end];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        // Escape `From ` and already-escaped `>*From ` lines.
        let stripped = trim_leading_gt(line);
        if stripped.starts_with(b"From ") {
            out.push(b'>');
        }
        out.extend_from_slice(line);
        out.push(b'\n');
        pos = if end < raw.len() { end + 1 } else { end };
    }
    if !out.ends_with(b"\n\n") {
        out.push(b'\n');
    }
    out
}

fn extract_mbox_sender<'m>(msg: &'m Message<'m>) -> Option<&'m str> {
    if let Some(rp) = msg.return_path() {
        for raw in rp.iter() {
            let trimmed = raw
                .trim()
                .trim_start_matches('<')
                .trim_end_matches('>');
            if !trimmed.is_empty()
                && !trimmed.contains([' ', '\t', '\r', '\n'])
            {
                return Some(trimmed);
            }
        }
    }
    for hdr in msg.headers().iter() {
        if hdr.name().as_str().eq_ignore_ascii_case("From")
            && let HeaderValue::Address(list) = hdr.value()
        {
            for addr in list.iter() {
                match addr {
                    Address::Mailbox(mb) => {
                        if let Some(e) = mb.address() {
                            let t = e.trim();
                            if !t.is_empty()
                                && !t
                                    .contains([' ', '\t', '\r', '\n'])
                            {
                                return Some(t);
                            }
                        }
                    }
                    Address::Group(grp) => {
                        for mb in grp.mailboxes() {
                            if let Some(e) = mb.address() {
                                let t = e.trim();
                                if !t.is_empty()
                                    && !t.contains([
                                        ' ', '\t', '\r', '\n',
                                    ])
                                {
                                    return Some(t);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    None
}

fn trim_leading_gt(mut line: &[u8]) -> &[u8] {
    while let Some(rest) = line.strip_prefix(b">") {
        line = rest;
    }
    line
}

fn format_asctime_utc(epoch: i64) -> String {
    const WDAYS: [&str; 7] =
        ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug",
        "Sep", "Oct", "Nov", "Dec",
    ];
    let days = epoch.div_euclid(86_400);
    let sod = epoch.rem_euclid(86_400);
    let h = sod / 3_600;
    let m = (sod % 3_600) / 60;
    let s = sod % 60;
    let wday = ((days + 4).rem_euclid(7)) as usize;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe =
        (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    let mname = MONTHS[(month - 1) as usize];
    let wname = WDAYS[wday];
    format!("{wname} {mname} {day:2} {h:02}:{m:02}:{s:02} {year:04}")
}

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
        if !hdrs.is_empty() {
            combined.push_str(concat!(
                "<div style=\"font-family:monospace;",
                "border-bottom:1px solid #888;",
                "margin-bottom:1em;padding-bottom:0.5em;\">\n",
            ));
            for (k, v) in hdrs {
                combined.push_str("<div><b>");
                combined.push_str(&escape_html_basic(&k));
                combined.push_str(":</b> ");
                combined.push_str(&escape_html_basic(&v));
                combined.push_str("</div>\n");
            }
            combined.push_str("</div>\n");
        }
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
    const MAX_INLINE_IMG_BYTES: usize = 512 * 1024;
    const MAX_INLINE_TOTAL_BYTES: usize = 4 * 1024 * 1024;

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

    let mut rewritten = raw_html;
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
                    replace_cid_ci(&rewritten, &item.cid, &fname);
                if matched {
                    rewritten = next_html;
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
                    let (next_html, matched) = replace_cid_ci(
                        &rewritten, &item.cid, &data_uri,
                    );
                    if matched {
                        rewritten = next_html;
                        inlined_total =
                            inlined_total.saturating_add(size);
                    }
                }
            }
        }
    }

    let sanitized =
        sanitize_html_embed(&rewritten, allow_remote_images);
    Some(EmbedHtmlBundle {
        html: sanitized.html.into_bytes(),
        resources,
        analysis,
    })
}

struct CidResource {
    cid: String,
    mime: String,
    bytes: Vec<u8>,
}

fn count_cid_images(part: MessagePart<'_>) -> u32 {
    let (ctype, _) = part_mime_pair(&part);
    if part.is_multipart() || ctype == "multipart" {
        return part.children().map(count_cid_images).sum();
    }
    if let MpPartKind::Message(nested) = part.kind() {
        return count_cid_images(nested.root_part());
    }
    if ctype == "image"
        && part
            .content_id()
            .map(|c| c.trim().trim_matches(['<', '>']))
            .is_some_and(|c| !c.is_empty())
    {
        1
    } else {
        0
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_mode_standard_vs_all_preserves_extra_and_received() {
        let raw = concat!(
            "Received: from mx.example.org by host.invalid\r\n",
            " id ABC123; Sun, 27 Dec 2026 10:00:00 +0000\r\n",
            "From: Alice <alice@example.org>\r\n",
            "Newsgroups: comp.lang.rust\r\n",
            "Subject: Header filtering test\r\n",
            "Date: Sun, 27 Dec 2026 10:00:00 +0000\r\n",
            "Message-ID: <hdr-test@example.org>\r\n",
            "References: <root@example.org>\r\n",
            "X-Mailer: TestClient 1.0\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Hello world.\r\n"
        );
        let std_dec =
            decode_article(raw.as_bytes(), &DecodeOptions::default());
        let std_names: Vec<&str> =
            std_dec.headers.iter().map(|(k, _)| k.as_str()).collect();
        assert!(std_names.contains(&"From"));
        assert!(std_names.contains(&"Newsgroups"));
        assert!(std_names.contains(&"Subject"));
        assert!(std_names.contains(&"Date"));
        assert!(!std_names.contains(&"Message-ID"));
        assert!(!std_names.contains(&"Received"));
        assert!(!std_names.contains(&"X-Mailer"));

        let all_dec = decode_article(
            raw.as_bytes(),
            &DecodeOptions {
                headers: HeaderDisplayMode::All,
                ..DecodeOptions::default()
            },
        );
        let all_names: Vec<&str> =
            all_dec.headers.iter().map(|(k, _)| k.as_str()).collect();
        assert!(all_names.contains(&"Received"));
        assert!(all_names.contains(&"Message-ID"));
        assert!(all_names.contains(&"References"));
        assert!(all_names.contains(&"X-Mailer"));
        assert!(all_names.contains(&"Content-Type"));
        let recv = all_dec
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("Received"))
            .map(|(_, v)| v.as_str());
        assert!(
            recv.is_some_and(|v| v.contains("mx.example.org")
                && v.contains("ABC123")),
            "expected unfolded Received header, got {recv:?}"
        );
    }

    #[test]
    fn charset_override_redecodes_mislabeled_body() {
        // Declared ISO-8859-1, actually GBK bytes for "中文".
        let mut raw = Vec::new();
        raw.extend_from_slice(
            concat!(
                "From: User <u@example.org>\r\n",
                "Subject: Charset override\r\n",
                "Content-Type: text/plain; charset=iso-8859-1\r\n\r\n"
            )
            .as_bytes(),
        );
        raw.extend_from_slice(&[
            0xD6u8, 0xD0, 0xCE, 0xC4, b'\r', b'\n',
        ]);

        let default_dec =
            decode_article(&raw, &DecodeOptions::default());
        let default_txt =
            default_dec.parts[0].payload.as_text().unwrap_or("");
        assert_ne!(default_txt.trim(), "中文");

        let forced_dec = decode_article(
            &raw,
            &DecodeOptions {
                charset: Some("gbk".to_owned()),
                ..DecodeOptions::default()
            },
        );
        let forced_txt =
            forced_dec.parts[0].payload.as_text().unwrap_or("");
        assert_eq!(forced_txt.trim(), "中文");
    }

    #[test]
    fn repair_multipart_mbox_and_extract_part_work() {
        let broken = concat!(
            "From: Alice <alice@example.org>\r\n",
            "Subject: Missing Content-Type\r\n",
            "Date: Mon, 01 Dec 2025 10:00:00 +0000\r\n",
            "\r\n",
            "--BOUND123\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "From here we test mbox escaping.\r\n",
            "--BOUND123\r\n",
            "Content-Type: application/pdf; name=\"spec.pdf\"\r\n",
            "Content-Disposition: attachment; ",
            "filename=\"spec.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "JVBERi0xLjQK\r\n",
            "--BOUND123--\r\n"
        );
        let repaired_opts = DecodeOptions {
            wash: WashOptions {
                repair_multipart: true,
                ..WashOptions::default()
            },
            ..DecodeOptions::default()
        };
        let dec = decode_article(broken.as_bytes(), &repaired_opts);
        assert!(dec.parts.iter().any(|p| {
            p.kind == PartKind::Attachment
                && p.name.as_deref() == Some("spec.pdf")
        }));
        let att_id = dec
            .parts
            .iter()
            .find(|p| p.kind == PartKind::Attachment)
            .map(|p| p.id)
            .unwrap_or(0);
        let ext = extract_article_part(
            broken.as_bytes(),
            att_id,
            &repaired_opts,
            None,
            None,
            false,
        );
        assert_eq!(
            ext.as_ref().map(|e| e.bytes.as_slice()),
            Some(b"%PDF-1.4\n".as_slice())
        );

        let mbox = format_mbox_article(broken.as_bytes());
        let mbox_str = String::from_utf8_lossy(&mbox);
        assert!(mbox_str.starts_with(
            "From alice@example.org Mon Dec  1 10:00:00 2025\n"
        ));
        assert!(mbox_str.contains("\n>From here we test mbox"));
        assert!(mbox_str.ends_with("\n\n"));

        let body = extract_raw_body_bytes(broken.as_bytes());
        assert!(body.starts_with(b"--BOUND123"));
    }

    #[test]
    fn standard_headers_include_feed_link_archived_at_and_html_meta()
    {
        let raw = concat!(
            "From: Feed <feed@example.org>\r\n",
            "Subject: Weekly Digest\r\n",
            "Date: Sun, 27 Dec 2026 10:00:00 +0000\r\n",
            "X-Nnus-Feed-Link: https://lwn.net/Articles/999/\r\n",
            "Archived-At: <https://lists.gnu.org/archive/msg1>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/alternative; ",
            "boundary=\"ALT\"\r\n",
            "\r\n",
            "--ALT\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Plain summary.\r\n",
            "--ALT\r\n",
            "Content-Type: multipart/related; ",
            "boundary=\"REL\"\r\n\r\n",
            "--REL\r\n",
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<table><tr><td>A</td><td>B</td></tr></table>",
            "<img src=\"cid:logo@ex\" alt=\"Logo\">",
            "<img src=\"https://cdn.example.org/pic.png\" ",
            "alt=\"Pic\">",
            "<img src=\"https://trk.evil/p.gif\" ",
            "width=\"1\" height=\"1\">",
            "<script>alert(1)</script>\r\n",
            "--REL\r\n",
            "Content-Type: image/png\r\n",
            "Content-ID: <logo@ex>\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "iVBORw0KGgo=\r\n",
            "--REL--\r\n",
            "--ALT--\r\n"
        );
        let opts = DecodeOptions {
            prefer: vec![
                "text/html".to_owned(),
                "text/plain".to_owned(),
            ],
            ..DecodeOptions::default()
        };
        let dec = decode_article(raw.as_bytes(), &opts);
        assert!(dec.headers.iter().any(|(k, v)| {
            k == "X-Nnus-Feed-Link"
                && v == "https://lwn.net/Articles/999/"
        }));
        assert!(dec.headers.iter().any(|(k, v)| {
            k == "Archived-At"
                && v == "<https://lists.gnu.org/archive/msg1>"
        }));
        let html_part =
            dec.parts.iter().find(|p| p.kind == PartKind::HtmlText);
        let meta = html_part.and_then(|p| p.html_meta.as_ref());
        assert!(meta.is_some_and(|m| {
            m.rich
                && m.has_plain_alt
                && m.cid_images == 1
                && m.remote_images == 1
                && m.tracking_pixels == 1
                && m.remote_domains == vec!["cdn.example.org"]
        }));

        // StageFiles mode produces cid-1.png resource and blocks
        // remote images + scripts + tracking pixels.
        let staged = extract_embed_html_bundle(
            raw.as_bytes(),
            None,
            false,
            false,
            EmbedCidMode::StageFiles,
        );
        assert!(staged.is_some());
        if let Some(b) = staged {
            let s = String::from_utf8_lossy(&b.html);
            assert!(s.contains("src=\"cid-1.png\""));
            assert!(s.contains("[Blocked image: Pic]"));
            assert!(!s.contains("trk.evil"));
            assert!(!s.contains("<script"));
            assert_eq!(b.resources.len(), 1);
            assert_eq!(b.resources[0].0, "cid-1.png");
        }

        // InlineDataUri mode returns zero disk resources and inlines
        // small PNG as data:image/png;base64,...
        let inlined = extract_embed_html_bundle(
            raw.as_bytes(),
            None,
            false,
            false,
            EmbedCidMode::InlineDataUri,
        );
        assert!(inlined.is_some());
        if let Some(b) = inlined {
            let s = String::from_utf8_lossy(&b.html);
            assert!(s.contains("src=\"data:image/png;base64,"));
            assert!(b.resources.is_empty());
        }
    }
}
