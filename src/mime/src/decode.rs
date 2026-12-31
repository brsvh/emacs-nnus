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

mod extract;
mod headers;
mod mbox;
mod tree;

use mail_parser::MessageParser;
use serde::{Deserialize, Serialize};

pub use self::extract::{
    extract_article_part, extract_browse_html_bundle,
    extract_embed_html_bundle,
};
pub use self::headers::extract_raw_body_bytes;
use self::headers::{
    extract_display_headers, extract_extra_from_message,
    extract_raw_header_pairs, split_raw_body,
};
pub use self::mbox::{format_mbox_article, repair_broken_multipart};
use self::tree::{
    DecodeCtx, classify_text_flags, count_cid_images, walk_tree,
};
use crate::charset::decode_text_bytes;
use crate::classify::MimeClass;
use crate::html::HtmlAnalysis;
use crate::parts::{DecodedPart, split_text_into_parts};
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
        append_raw_text_fallback(
            raw,
            charset_override,
            opts,
            &mut ctx,
            &mut mime_class,
        );
        if !opts.wash.is_default() {
            apply_part_wash(&mut ctx.parts, &opts.wash);
        }
        return DecodedArticle {
            headers: Vec::new(),
            parts: ctx.parts,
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
        append_raw_text_fallback(
            raw_body,
            charset_override,
            opts,
            &mut ctx,
            &mut mime_class,
        );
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

fn append_raw_text_fallback(
    bytes: &[u8],
    charset_override: Option<&str>,
    opts: &DecodeOptions,
    ctx: &mut DecodeCtx<'_>,
    mime_class: &mut MimeClass,
) {
    let dt = decode_text_bytes(bytes, charset_override);
    if dt.non_utf8 {
        mime_class.insert(MimeClass::NON_UTF8);
    }
    classify_text_flags(&dt.text, mime_class);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parts::PartKind;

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
