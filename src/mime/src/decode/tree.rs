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

//! MIME tree walker, part classification, and per-kind decoding.

use mail_parser::{MessagePart, PartKind as MpPartKind};

use super::DecodeOptions;
use crate::charset::{
    DecodedText, decode_text_bytes, is_utf8_or_ascii_label,
    normalize_charset_label,
};
use crate::classify::{
    MimeClass, has_binary_encoding, has_inline_pgp_encrypted,
    has_inline_pgp_signed, has_patch_lines,
};
use crate::flowed::unflow_rfc3676;
use crate::html::{analyze_html_part, sanitize_and_render_html};
use crate::parts::{
    DecodedPart, PartKind, PartPayload, probe_image_dimensions,
    split_text_into_parts,
};
use crate::wash::wash_body_text;

pub(super) struct DecodeCtx<'a> {
    pub(super) opts: &'a DecodeOptions,
    pub(super) next_id: u32,
    pub(super) parts: Vec<DecodedPart>,
    pub(super) noquote: String,
    pub(super) cid_images: u32,
    pub(super) has_plain_alt: bool,
}

impl DecodeCtx<'_> {
    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn charset_override(&self) -> Option<&str> {
        self.opts
            .charset
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    fn push_notice(
        &mut self,
        mime: String,
        name: Option<String>,
        text: &str,
    ) {
        let id = self.alloc_id();
        self.parts.push(DecodedPart {
            id,
            kind: PartKind::Notice,
            mime,
            charset_orig: None,
            name,
            depth: None,
            fold: false,
            lines: Some(1),
            width: None,
            height: None,
            html_meta: None,
            payload: PartPayload::Text(text.to_owned()),
        });
    }

    fn push_attachment(
        &mut self,
        mime: String,
        name: Option<String>,
        bytes: Vec<u8>,
    ) {
        let id = self.alloc_id();
        self.parts.push(DecodedPart {
            id,
            kind: PartKind::Attachment,
            mime,
            charset_orig: None,
            name,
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

pub(super) fn walk_tree(
    part: MessagePart<'_>,
    out: Option<&mut DecodeCtx<'_>>,
    mime_class: &mut MimeClass,
    saw_leaf: &mut bool,
) {
    let (ctype, subtype) = part_mime_pair(&part);

    if part.is_multipart() || ctype == "multipart" {
        walk_multipart(part, &subtype, out, mime_class, saw_leaf);
        return;
    }

    if ctype == "application"
        && matches!(
            subtype.as_str(),
            "pgp-signature" | "pkcs7-signature"
        )
    {
        mime_class.insert(MimeClass::SIGNED);
        return;
    }

    if ctype == "application"
        && matches!(subtype.as_str(), "pkcs7-mime" | "pgp-encrypted")
    {
        mime_class.insert(MimeClass::ENCRYPTED);
        *saw_leaf = true;
        if let Some(ctx) = out {
            ctx.push_notice(
                format!("{ctype}/{subtype}"),
                part.attachment_name().map(str::to_owned),
                concat!(
                    "[Encrypted payload; decryption ",
                    "requires crypto engine]"
                ),
            );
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
        walk_image_part(
            part, attach, full_mime, out, mime_class, saw_leaf,
        );
    } else if attach && ctype != "text" {
        mime_class.insert(MimeClass::ATTACHMENT);
        *saw_leaf = true;
        if let Some(ctx) = out {
            ctx.push_attachment(
                full_mime,
                part.attachment_name().map(str::to_owned),
                part.decoded().into_owned(),
            );
        }
    } else if ctype == "text" && subtype == "html" {
        walk_html_part(
            part, attach, full_mime, out, mime_class, saw_leaf,
        );
    } else if ctype == "text" || part.is_text() {
        walk_text_part(
            part, attach, &subtype, full_mime, out, mime_class,
            saw_leaf,
        );
    } else {
        mime_class.insert(MimeClass::ATTACHMENT);
        *saw_leaf = true;
        if let Some(ctx) = out {
            ctx.push_attachment(
                full_mime,
                part.attachment_name().map(str::to_owned),
                part.decoded().into_owned(),
            );
        }
    }
}

fn walk_multipart(
    part: MessagePart<'_>,
    subtype: &str,
    mut out: Option<&mut DecodeCtx<'_>>,
    mime_class: &mut MimeClass,
    saw_leaf: &mut bool,
) {
    mime_class.insert(MimeClass::MULTIPART);
    let children: Vec<MessagePart<'_>> = part.children().collect();
    match subtype {
        "signed" => {
            mime_class.insert(MimeClass::SIGNED);
            if let Some(&first) = children.first() {
                walk_tree(first, out, mime_class, saw_leaf);
            }
        }
        "encrypted" => {
            mime_class.insert(MimeClass::ENCRYPTED);
            *saw_leaf = true;
            if let Some(ctx) = out {
                ctx.push_notice(
                    "multipart/encrypted".to_owned(),
                    None,
                    concat!(
                        "[Encrypted MIME message; ",
                        "decryption requires crypto engine]"
                    ),
                );
            }
        }
        "alternative" => {
            walk_alternative(&children, out, mime_class, saw_leaf);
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
        }
    }
}

fn walk_alternative(
    children: &[MessagePart<'_>],
    out: Option<&mut DecodeCtx<'_>>,
    mime_class: &mut MimeClass,
    saw_leaf: &mut bool,
) {
    let Some(ctx) = out else {
        for &child in children {
            walk_tree(child, None, mime_class, saw_leaf);
        }
        return;
    };
    let prev_plain = ctx.has_plain_alt;
    ctx.has_plain_alt = prev_plain
        || children.iter().any(|c| {
            let (t, s) = part_mime_pair(c);
            t == "text" && s == "plain"
        });
    if ctx.opts.wash.view_all_parts {
        for &child in children {
            walk_tree(child, Some(ctx), mime_class, saw_leaf);
        }
    } else {
        let chosen_idx =
            pick_alternative_index(children, &ctx.opts.prefer);
        for (i, &child) in children.iter().enumerate() {
            if Some(i) == chosen_idx {
                walk_tree(child, Some(ctx), mime_class, saw_leaf);
            } else {
                walk_tree(child, None, mime_class, saw_leaf);
            }
        }
    }
    ctx.has_plain_alt = prev_plain;
}

fn walk_image_part(
    part: MessagePart<'_>,
    attach: bool,
    full_mime: String,
    out: Option<&mut DecodeCtx<'_>>,
    mime_class: &mut MimeClass,
    saw_leaf: &mut bool,
) {
    if attach {
        mime_class.insert(MimeClass::ATTACHMENT);
    }
    *saw_leaf = true;
    if let Some(ctx) = out {
        let bytes = part.decoded().into_owned();
        let dims = probe_image_dimensions(&bytes);
        let id = ctx.alloc_id();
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
}

fn walk_html_part(
    part: MessagePart<'_>,
    attach: bool,
    full_mime: String,
    out: Option<&mut DecodeCtx<'_>>,
    mime_class: &mut MimeClass,
    saw_leaf: &mut bool,
) {
    if attach {
        mime_class.insert(MimeClass::ATTACHMENT);
    }
    mime_class.insert(MimeClass::HTML);
    *saw_leaf = true;
    let Some(ctx) = out else {
        if is_non_utf8_text_part(&part) {
            mime_class.insert(MimeClass::NON_UTF8);
        }
        return;
    };
    let cs_ovr = ctx.charset_override().map(str::to_owned);
    let dt = decode_part_text(&part, cs_ovr.as_deref());
    if dt.non_utf8 {
        mime_class.insert(MimeClass::NON_UTF8);
    }
    let analysis = analyze_html_part(
        &dt.text,
        ctx.has_plain_alt,
        ctx.cid_images,
    );
    if ctx.opts.wash.html_source {
        let line_count = dt.text.split('\n').count().max(1) as u32;
        let id = ctx.alloc_id();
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
            payload: PartPayload::Text(dt.text),
        });
        return;
    }
    let rendered = sanitize_and_render_html(&dt.text)
        .unwrap_or_else(|_| String::new());
    let rendered = if ctx.opts.wash.has_body_wash() {
        wash_body_text(rendered, cs_ovr.as_deref(), &ctx.opts.wash)
    } else {
        rendered
    };
    if !rendered.is_empty() {
        if !ctx.noquote.is_empty() {
            ctx.noquote.push('\n');
        }
        ctx.noquote.push_str(&rendered);
    }
    let line_count = rendered.split('\n').count().max(1) as u32;
    let id = ctx.alloc_id();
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
}

fn walk_text_part(
    part: MessagePart<'_>,
    attach: bool,
    subtype: &str,
    full_mime: String,
    out: Option<&mut DecodeCtx<'_>>,
    mime_class: &mut MimeClass,
    saw_leaf: &mut bool,
) {
    if attach {
        mime_class.insert(MimeClass::ATTACHMENT);
    }
    if subtype == "x-diff" || subtype == "x-patch" {
        mime_class.insert(MimeClass::PATCH);
    }
    *saw_leaf = true;
    let cs_ovr = out
        .as_deref()
        .and_then(DecodeCtx::charset_override)
        .map(str::to_owned);
    let dt = decode_part_text(&part, cs_ovr.as_deref());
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
        text =
            wash_body_text(text, cs_ovr.as_deref(), &ctx.opts.wash);
    }

    if subtype == "x-diff" || subtype == "x-patch" {
        if !ctx.noquote.is_empty() {
            ctx.noquote.push('\n');
        }
        ctx.noquote.push_str(&text);
        let lines = text.split('\n').count().max(1) as u32;
        let id = ctx.alloc_id();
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
}

pub(super) fn classify_text_flags(text: &str, cls: &mut MimeClass) {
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

pub(super) fn count_cid_images(part: MessagePart<'_>) -> u32 {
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

pub(super) fn part_mime_pair(
    part: &MessagePart<'_>,
) -> (String, String) {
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

pub(super) fn decode_part_text(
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
