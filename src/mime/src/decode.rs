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
use crate::html::sanitize_and_render_html;
use crate::parts::{
    DecodedPart, PartKind, PartPayload, probe_image_dimensions,
    split_text_into_parts,
};

/// Options controlling [`decode_article`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeOptions {
    /// Preferred MIME types for `multipart/alternative` selection.
    pub prefer: Vec<String>,
    /// Mark contiguous `>= 4`-line quotes as `fold: true`.
    pub quote_fold: bool,
}

impl Default for DecodeOptions {
    fn default() -> Self {
        Self {
            prefer: vec![
                "text/plain".to_owned(),
                "text/html".to_owned(),
            ],
            quote_fold: true,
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
}

struct DecodeCtx<'a> {
    opts: &'a DecodeOptions,
    next_id: u32,
    parts: Vec<DecodedPart>,
    noquote: String,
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
    let mut mime_class = MimeClass::empty();
    let mut ctx = DecodeCtx {
        opts,
        next_id: 1,
        parts: Vec::new(),
        noquote: String::new(),
    };

    let Some(msg) = MessageParser::new().parse(raw) else {
        let dt = decode_text_bytes(raw, None);
        if dt.non_utf8 {
            mime_class.insert(MimeClass::NON_UTF8);
        }
        classify_text_flags(&dt.text, &mut mime_class);
        let parts = split_text_into_parts(
            &dt.text,
            "text/plain",
            dt.charset_orig.as_deref(),
            opts.quote_fold,
            &mut ctx.next_id,
            &mut ctx.noquote,
        );
        return DecodedArticle {
            headers: Vec::new(),
            parts,
            mime_class,
            plain_text_noquote: ctx.noquote,
        };
    };

    let headers = extract_display_headers(&msg);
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
        let dt = decode_text_bytes(raw_body, None);
        if dt.non_utf8 {
            mime_class.insert(MimeClass::NON_UTF8);
        }
        classify_text_flags(&dt.text, &mut mime_class);
        let fallback = split_text_into_parts(
            &dt.text,
            "text/plain",
            dt.charset_orig.as_deref(),
            opts.quote_fold,
            &mut ctx.next_id,
            &mut ctx.noquote,
        );
        ctx.parts.extend(fallback);
    }

    DecodedArticle {
        headers,
        parts: ctx.parts,
        mime_class,
        plain_text_noquote: ctx.noquote,
    }
}

/// Optional extra headers (`To`, `Cc`, `Keywords`) persisted as JSON
/// in `article.extra` when available from full bodies or envelopes.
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
}

impl ExtraHeaders {
    /// Return whether all optional extra header fields are absent.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.to.is_none()
            && self.cc.is_none()
            && self.keywords.is_none()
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
                    let chosen_idx = pick_alternative_index(
                        &children,
                        &ctx.opts.prefer,
                    );
                    for (i, &child) in children.iter().enumerate() {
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
            let dt = decode_part_text(&part);
            if dt.non_utf8 {
                mime_class.insert(MimeClass::NON_UTF8);
            }
            let rendered = sanitize_and_render_html(&dt.text)
                .unwrap_or_else(|_| String::new());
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
        let dt = decode_part_text(&part);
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

fn decode_part_text(part: &MessagePart<'_>) -> DecodedText {
    // Always pull transfer-decoded raw bytes (Base64 / QP already
    // undone by `mail-parser`) and pass them through our tolerant
    // charset normalizer so broken labels (`3dutf-8`,
    // `utf-8stipulation`, `ibm437`, bare 8-bit) never lose data.
    let charset = declared_charset(part);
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
        }
    }
    if extra.is_empty() { None } else { Some(extra) }
}

fn extract_display_headers(
    msg: &Message<'_>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let order = [
        "From",
        "To",
        "Cc",
        "Newsgroups",
        "Subject",
        "Date",
        "Message-ID",
        "In-Reply-To",
        "References",
        "Content-Type",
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
