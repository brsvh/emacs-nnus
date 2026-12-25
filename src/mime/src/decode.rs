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
    /// Computed 8-bit `message.mime_class` bitmask.
    pub mime_class: MimeClass,
    /// Unquoted plain text accumulated across visible text parts.
    pub plain_text_noquote: String,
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
    let mut next_id = 1u32;
    let mut noquote = String::new();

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
            &mut next_id,
            &mut noquote,
        );
        return DecodedArticle {
            headers: Vec::new(),
            parts,
            mime_class,
            plain_text_noquote: noquote,
        };
    };

    let headers = extract_display_headers(&msg);
    let mut parts: Vec<DecodedPart> = Vec::new();
    let root = msg.root_part();
    walk_part(
        root,
        opts,
        &mut mime_class,
        &mut next_id,
        &mut parts,
        &mut noquote,
    );

    if parts.is_empty()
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
            &mut next_id,
            &mut noquote,
        );
        parts.extend(fallback);
    }

    DecodedArticle {
        headers,
        parts,
        mime_class,
        plain_text_noquote: noquote,
    }
}

/// Fast classification of a raw RFC 5322 message into its 8-bit
/// [`MimeClass`] bitmask (without HTML-to-text rendering).
#[must_use]
pub fn classify_raw(raw: &[u8]) -> MimeClass {
    let mut cls = MimeClass::empty();
    let Some(msg) = MessageParser::new().parse(raw) else {
        let dt = decode_text_bytes(raw, None);
        if dt.non_utf8 {
            cls.insert(MimeClass::NON_UTF8);
        }
        classify_text_flags(&dt.text, &mut cls);
        return cls;
    };

    for part in msg.parts() {
        let (ctype, subtype) = part_mime_pair(&part);
        if part.is_multipart() || ctype == "multipart" {
            cls.insert(MimeClass::MULTIPART);
            if subtype == "signed" {
                cls.insert(MimeClass::SIGNED);
            } else if subtype == "encrypted" {
                cls.insert(MimeClass::ENCRYPTED);
            }
            continue;
        }
        if ctype == "text" && subtype == "html" {
            cls.insert(MimeClass::HTML);
        }
        if ctype == "application"
            && (subtype == "pkcs7-mime" || subtype == "pgp-encrypted")
        {
            cls.insert(MimeClass::ENCRYPTED);
        }
        if ctype == "application"
            && (subtype == "pgp-signature"
                || subtype == "pkcs7-signature")
        {
            cls.insert(MimeClass::SIGNED);
        }
        if is_attachment_part(&part, &ctype, &subtype) {
            cls.insert(MimeClass::ATTACHMENT);
        }

        if let Some(charset) = declared_charset(&part) {
            let norm = normalize_charset_label(charset);
            if !is_utf8_or_ascii_label(&norm) {
                cls.insert(MimeClass::NON_UTF8);
            }
        }

        if ctype == "text" || part.is_text() {
            let dt = decode_part_text(&part);
            if dt.non_utf8 {
                cls.insert(MimeClass::NON_UTF8);
            }
            classify_text_flags(&dt.text, &mut cls);
        }
    }

    cls
}

fn walk_part(
    part: MessagePart<'_>,
    opts: &DecodeOptions,
    mime_class: &mut MimeClass,
    next_id: &mut u32,
    out: &mut Vec<DecodedPart>,
    noquote: &mut String,
) {
    let (ctype, subtype) = part_mime_pair(&part);

    if part.is_multipart() {
        mime_class.insert(MimeClass::MULTIPART);
        let children: Vec<MessagePart<'_>> =
            part.children().collect();
        match subtype.as_str() {
            "signed" => {
                mime_class.insert(MimeClass::SIGNED);
                if let Some(&first) = children.first() {
                    walk_part(
                        first, opts, mime_class, next_id, out,
                        noquote,
                    );
                }
                return;
            }
            "encrypted" => {
                mime_class.insert(MimeClass::ENCRYPTED);
                let id = *next_id;
                *next_id += 1;
                out.push(DecodedPart {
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
                            "[Encrypted MIME message; decryption ",
                            "requires crypto engine]"
                        )
                        .to_owned(),
                    ),
                });
                return;
            }
            "alternative" => {
                for child in &children {
                    let (ct, st) = part_mime_pair(child);
                    if ct == "text" && st == "html" {
                        mime_class.insert(MimeClass::HTML);
                    }
                }
                if let Some(chosen) =
                    pick_alternative(&children, &opts.prefer)
                {
                    walk_part(
                        chosen, opts, mime_class, next_id, out,
                        noquote,
                    );
                }
                return;
            }
            _ => {
                for child in children {
                    walk_part(
                        child, opts, mime_class, next_id, out,
                        noquote,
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
        let id = *next_id;
        *next_id += 1;
        out.push(DecodedPart {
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
        return;
    }

    let full_mime = format!("{ctype}/{subtype}");
    let attach = is_attachment_part(&part, &ctype, &subtype);

    if ctype == "image" {
        if attach {
            mime_class.insert(MimeClass::ATTACHMENT);
        }
        let bytes = part.decoded().into_owned();
        let dims = probe_image_dimensions(&bytes);
        let id = *next_id;
        *next_id += 1;
        out.push(DecodedPart {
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
        return;
    }

    if attach && ctype != "text" {
        mime_class.insert(MimeClass::ATTACHMENT);
        let bytes = part.decoded().into_owned();
        let id = *next_id;
        *next_id += 1;
        out.push(DecodedPart {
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
        return;
    }

    if ctype == "text" && subtype == "html" {
        mime_class.insert(MimeClass::HTML);
        let dt = decode_part_text(&part);
        if dt.non_utf8 {
            mime_class.insert(MimeClass::NON_UTF8);
        }
        let rendered = sanitize_and_render_html(&dt.text)
            .unwrap_or_else(|_| String::new());
        if !rendered.is_empty() {
            if !noquote.is_empty() {
                noquote.push('\n');
            }
            noquote.push_str(&rendered);
        }
        let line_count = rendered.split('\n').count().max(1) as u32;
        let id = *next_id;
        *next_id += 1;
        out.push(DecodedPart {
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
        return;
    }

    if ctype == "text" || part.is_text() {
        if attach {
            mime_class.insert(MimeClass::ATTACHMENT);
        }
        let dt = decode_part_text(&part);
        if dt.non_utf8 {
            mime_class.insert(MimeClass::NON_UTF8);
        }
        let mut text = dt.text;
        let (is_flowed, delsp) = flowed_params(&part);
        if is_flowed && subtype == "plain" {
            text = unflow_rfc3676(&text, delsp);
        }
        classify_text_flags(&text, mime_class);

        if subtype == "x-diff" || subtype == "x-patch" {
            mime_class.insert(MimeClass::PATCH);
            if !noquote.is_empty() {
                noquote.push('\n');
            }
            noquote.push_str(&text);
            let lines = text.split('\n').count().max(1) as u32;
            let id = *next_id;
            *next_id += 1;
            out.push(DecodedPart {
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
            opts.quote_fold,
            next_id,
            noquote,
        );
        out.extend(split);
        return;
    }

    if let MpPartKind::Message(nested) = part.kind() {
        walk_part(
            nested.root_part(),
            opts,
            mime_class,
            next_id,
            out,
            noquote,
        );
        return;
    }

    mime_class.insert(MimeClass::ATTACHMENT);
    let bytes = part.decoded().into_owned();
    let id = *next_id;
    *next_id += 1;
    out.push(DecodedPart {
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

fn pick_alternative<'m>(
    children: &[MessagePart<'m>],
    prefer: &[String],
) -> Option<MessagePart<'m>> {
    for want in prefer {
        let want_lower = want.to_ascii_lowercase();
        for &child in children {
            let (ct, st) = part_mime_pair(&child);
            let full = format!("{ct}/{st}");
            if full == want_lower {
                return Some(child);
            }
            if ct == "multipart"
                && st == "related"
                && want_lower == "text/html"
            {
                return Some(child);
            }
        }
    }
    children.last().copied()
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
    if ctype == "multipart" {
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
