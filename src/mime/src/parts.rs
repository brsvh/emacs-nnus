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

//! Structured article part splitting and image dimension probing.

use serde::{Deserialize, Serialize};

use crate::html::HtmlAnalysis;

/// Semantic kind of a decoded article part.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum PartKind {
    /// Ordinary plain-text prose.
    Text,
    /// Quoted reply lines (`>`).
    Quote,
    /// Inline unified or git diff patch.
    Diff,
    /// Fenced or indented code block.
    Code,
    /// Sanitized HTML rendered as plain text.
    HtmlText,
    /// Trailing signature block (`-- `).
    Signature,
    /// Inline or attached image.
    Image,
    /// Non-text attachment.
    Attachment,
    /// Daemon notice (e.g., encrypted payload or warning).
    Notice,
}

impl PartKind {
    /// Return the wire-protocol kebab-case string label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Quote => "quote",
            Self::Diff => "diff",
            Self::Code => "code",
            Self::HtmlText => "html-text",
            Self::Signature => "signature",
            Self::Image => "image",
            Self::Attachment => "attachment",
            Self::Notice => "notice",
        }
    }
}

/// Decoded payload carried by a [`DecodedPart`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PartPayload {
    /// UTF-8 + LF normalized text.
    Text(String),
    /// Raw decoded binary bytes (image or attachment).
    Binary(Vec<u8>),
}

impl PartPayload {
    /// Return the payload size in bytes.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Text(s) => s.len(),
            Self::Binary(b) => b.len(),
        }
    }

    /// Return `true` when the payload has zero bytes.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// View payload bytes regardless of variant.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Text(s) => s.as_bytes(),
            Self::Binary(b) => b.as_slice(),
        }
    }

    /// Return text slice if this is a [`PartPayload::Text`].
    #[must_use]
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            Self::Binary(_) => None,
        }
    }
}

/// One structured part produced by `decode_article`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedPart {
    /// 1-indexed part identifier within the article.
    pub id: u32,
    /// Semantic rendering kind.
    pub kind: PartKind,
    /// MIME type string (e.g., `"text/plain"`, `"text/x-diff"`).
    pub mime: String,
    /// Original declared charset, if any.
    pub charset_orig: Option<String>,
    /// Attachment or image filename, if present.
    pub name: Option<String>,
    /// Maximum quote nesting depth (for [`PartKind::Quote`]).
    pub depth: Option<u16>,
    /// Whether the frontend should initially fold this part
    /// (true for quotes with `>= 4` lines when `quote_fold` is on).
    pub fold: bool,
    /// Line count for text-like parts.
    pub lines: Option<u32>,
    /// Image pixel width when probed.
    pub width: Option<u32>,
    /// Image pixel height when probed.
    pub height: Option<u32>,
    /// Structural complexity and privacy metadata for `html-text`
    /// parts.
    pub html_meta: Option<HtmlAnalysis>,
    /// Decoded content bytes or UTF-8 string.
    pub payload: PartPayload,
}

/// Split decoded plain-text body into `text`, `quote`, `diff`,
/// `code`, and `signature` parts while accumulating non-quoted body
/// text into `noquote_out`.
pub fn split_text_into_parts(
    text: &str,
    mime: &str,
    charset_orig: Option<&str>,
    quote_fold: bool,
    next_id: &mut u32,
    noquote_out: &mut String,
) -> Vec<DecodedPart> {
    let lines: Vec<&str> = text.split('\n').collect();
    let last_yend =
        lines.iter().rposition(|l| l.starts_with("=yend"));
    let last_uu_end =
        lines.iter().rposition(|l| l.trim_end() == "end");
    let mut parts: Vec<DecodedPart> = Vec::new();
    let mut idx = 0usize;

    while idx < lines.len() {
        let line = lines[idx];

        // Inline OpenPGP armor block: keep verbatim as a single part
        // so embedded `-- `, quotes, or trailing whitespace stay
        // intact.
        if let Some((end_marker, is_encrypted)) =
            inline_pgp_marker(line.trim_end())
        {
            let start = idx;
            idx += 1;
            while idx < lines.len() {
                let cur = lines[idx];
                idx += 1;
                if cur.trim_end() == end_marker {
                    break;
                }
            }
            let block = lines[start..idx].join("\n");
            if !is_encrypted {
                append_noquote(noquote_out, &block);
            }
            parts.push(
                TextPartSpec {
                    kind: PartKind::Text,
                    mime,
                    charset_orig,
                    depth: None,
                    fold: false,
                    lines: (idx - start) as u32,
                    text: block,
                }
                .build(next_id),
            );
            continue;
        }

        // Inline yEnc binary payload (anchored with `=yend`): emit
        // compact Notice and keep binary noise out of
        // `plain_text_noquote`.
        if line.starts_with("=ybegin ")
            && last_yend.is_some_and(|e| e > idx)
        {
            let start = idx;
            let name = parse_yenc_name(line);
            let mut block_bytes = line.len();
            idx += 1;
            while idx < lines.len() {
                let cur = lines[idx];
                block_bytes += cur.len() + 1;
                idx += 1;
                if cur.starts_with("=yend") {
                    break;
                }
            }
            let line_count = (idx - start) as u32;
            let label = name.as_deref().unwrap_or("unnamed");
            let notice = format!(
                concat!(
                    "[Inline yEnc binary payload: ",
                    "{label} ({line_count} lines, ",
                    "{block_bytes} bytes)]"
                ),
                label = label,
                line_count = line_count,
                block_bytes = block_bytes,
            );
            let id = *next_id;
            *next_id += 1;
            parts.push(DecodedPart {
                id,
                kind: PartKind::Notice,
                mime: "application/x-yenc".to_owned(),
                charset_orig: None,
                name,
                depth: None,
                fold: false,
                lines: Some(1),
                width: None,
                height: None,
                html_meta: None,
                payload: PartPayload::Text(notice),
            });
            continue;
        }

        // Inline uuencode binary payload (anchored with `end`): emit
        // compact Notice and keep binary noise out of
        // `plain_text_noquote`.
        if last_uu_end.is_some_and(|e| e > idx)
            && let Some(name) = parse_uuencode_start(line)
        {
            let start = idx;
            let mut block_bytes = line.len();
            idx += 1;
            while idx < lines.len() {
                let cur = lines[idx];
                block_bytes += cur.len() + 1;
                idx += 1;
                if cur.trim_end() == "end" {
                    break;
                }
            }
            let line_count = (idx - start) as u32;
            let notice = format!(
                concat!(
                    "[Inline uuencode binary payload: ",
                    "{name} ({line_count} lines, ",
                    "{block_bytes} bytes)]"
                ),
                name = name,
                line_count = line_count,
                block_bytes = block_bytes,
            );
            let id = *next_id;
            *next_id += 1;
            parts.push(DecodedPart {
                id,
                kind: PartKind::Notice,
                mime: "text/x-uuencode".to_owned(),
                charset_orig: None,
                name: Some(name),
                depth: None,
                fold: false,
                lines: Some(1),
                width: None,
                height: None,
                html_meta: None,
                payload: PartPayload::Text(notice),
            });
            continue;
        }

        // Signature separator (`-- `) near the end consumes the
        // rest of the text part.
        if line == "-- " || (line == "--" && idx + 1 < lines.len()) {
            let sig = lines[idx..].join("\n");
            let sig_lines = (lines.len() - idx) as u32;
            parts.push(
                TextPartSpec {
                    kind: PartKind::Signature,
                    mime,
                    charset_orig,
                    depth: None,
                    fold: false,
                    lines: sig_lines,
                    text: sig,
                }
                .build(next_id),
            );
            break;
        }

        // Diff block start: `diff --git ` or unified `--- ` + `+++ `.
        if is_diff_start(&lines, idx) {
            let start = idx;
            idx += 1;
            while idx < lines.len()
                && lines[idx] != "-- "
                && !(lines[idx] == "--" && idx + 1 < lines.len())
                && inline_pgp_marker(lines[idx].trim_end()).is_none()
                && is_diff_continuation(lines[idx])
            {
                idx += 1;
            }
            let block = lines[start..idx].join("\n");
            append_noquote(noquote_out, &block);
            parts.push(
                TextPartSpec {
                    kind: PartKind::Diff,
                    mime: "text/x-diff",
                    charset_orig,
                    depth: None,
                    fold: false,
                    lines: (idx - start) as u32,
                    text: block,
                }
                .build(next_id),
            );
            continue;
        }

        // Fenced code block (```).
        if line.trim_start().starts_with("```") {
            let start = idx;
            idx += 1;
            while idx < lines.len() {
                let l = lines[idx];
                idx += 1;
                if l.trim_start().starts_with("```") {
                    break;
                }
            }
            let block = lines[start..idx].join("\n");
            append_noquote(noquote_out, &block);
            parts.push(
                TextPartSpec {
                    kind: PartKind::Code,
                    mime,
                    charset_orig,
                    depth: None,
                    fold: false,
                    lines: (idx - start) as u32,
                    text: block,
                }
                .build(next_id),
            );
            continue;
        }

        // Quoted reply block (`>`).
        if quote_depth(line) > 0 {
            let start = idx;
            let mut max_depth = 0u16;
            while idx < lines.len() {
                let d = quote_depth(lines[idx]);
                if d == 0 {
                    break;
                }
                max_depth = max_depth.max(d);
                idx += 1;
            }
            let count = (idx - start) as u32;
            let block = lines[start..idx].join("\n");
            parts.push(
                TextPartSpec {
                    kind: PartKind::Quote,
                    mime,
                    charset_orig,
                    depth: Some(max_depth),
                    fold: quote_fold && count >= 4,
                    lines: count,
                    text: block,
                }
                .build(next_id),
            );
            continue;
        }

        // Indented code block (>= 2 consecutive non-empty lines
        // starting with 4 spaces or a tab).
        if is_indented_code_start(&lines, idx) {
            let start = idx;
            idx += 1;
            while idx < lines.len()
                && lines[idx] != "-- "
                && (is_indented_line(lines[idx])
                    || (lines[idx].trim().is_empty()
                        && idx + 1 < lines.len()
                        && is_indented_line(lines[idx + 1])))
            {
                idx += 1;
            }
            let block = lines[start..idx].join("\n");
            append_noquote(noquote_out, &block);
            parts.push(
                TextPartSpec {
                    kind: PartKind::Code,
                    mime,
                    charset_orig,
                    depth: None,
                    fold: false,
                    lines: (idx - start) as u32,
                    text: block,
                }
                .build(next_id),
            );
            continue;
        }

        // Ordinary prose until the next structural boundary.
        let start = idx;
        idx += 1;
        while idx < lines.len() {
            let l = lines[idx];
            if l == "-- "
                || (l == "--" && idx + 1 < lines.len())
                || inline_pgp_marker(l.trim_end()).is_some()
                || (l.starts_with("=ybegin ")
                    && last_yend.is_some_and(|e| e > idx))
                || (last_uu_end.is_some_and(|e| e > idx)
                    && parse_uuencode_start(l).is_some())
                || quote_depth(l) > 0
                || l.trim_start().starts_with("```")
                || is_diff_start(&lines, idx)
                || is_indented_code_start(&lines, idx)
            {
                break;
            }
            idx += 1;
        }
        let block = lines[start..idx].join("\n");
        if !block.trim().is_empty() || parts.is_empty() {
            append_noquote(noquote_out, &block);
            parts.push(
                TextPartSpec {
                    kind: PartKind::Text,
                    mime,
                    charset_orig,
                    depth: None,
                    fold: false,
                    lines: (idx - start) as u32,
                    text: block,
                }
                .build(next_id),
            );
        }
    }

    parts
}

struct TextPartSpec<'a> {
    kind: PartKind,
    mime: &'a str,
    charset_orig: Option<&'a str>,
    depth: Option<u16>,
    fold: bool,
    lines: u32,
    text: String,
}

impl TextPartSpec<'_> {
    fn build(self, next_id: &mut u32) -> DecodedPart {
        let id = *next_id;
        *next_id += 1;
        DecodedPart {
            id,
            kind: self.kind,
            mime: self.mime.to_owned(),
            charset_orig: self.charset_orig.map(str::to_owned),
            name: None,
            depth: self.depth,
            fold: self.fold,
            lines: Some(self.lines),
            width: None,
            height: None,
            html_meta: None,
            payload: PartPayload::Text(self.text),
        }
    }
}

fn append_noquote(dst: &mut String, chunk: &str) {
    if chunk.trim().is_empty() {
        return;
    }
    if !dst.is_empty() {
        dst.push('\n');
    }
    dst.push_str(chunk);
}

fn quote_depth(line: &str) -> u16 {
    let mut depth = 0u16;
    for b in line.bytes() {
        match b {
            b'>' => depth = depth.saturating_add(1),
            b' ' | b'\t' if depth > 0 => {}
            b' ' | b'\t' => continue,
            _ => break,
        }
    }
    depth
}

fn is_diff_start(lines: &[&str], idx: usize) -> bool {
    let line = lines[idx];
    if line.starts_with("diff --git ") {
        return true;
    }
    if line.starts_with("--- ")
        && idx + 1 < lines.len()
        && lines[idx + 1].starts_with("+++ ")
    {
        return true;
    }
    if line.starts_with("@@ -") && line.contains(" @@") {
        return true;
    }
    false
}

fn is_diff_continuation(line: &str) -> bool {
    line.is_empty()
        || line.starts_with(' ')
        || line.starts_with('+')
        || line.starts_with('-')
        || line.starts_with('@')
        || line.starts_with('\\')
        || line.starts_with("diff ")
        || line.starts_with("index ")
        || line.starts_with("new file ")
        || line.starts_with("deleted file ")
        || line.starts_with("old mode ")
        || line.starts_with("new mode ")
        || line.starts_with("similarity ")
        || line.starts_with("rename ")
        || line.starts_with("Binary files ")
}

fn is_indented_line(line: &str) -> bool {
    line.starts_with("    ") || line.starts_with('\t')
}

fn is_indented_code_start(lines: &[&str], idx: usize) -> bool {
    is_indented_line(lines[idx])
        && !lines[idx].trim().is_empty()
        && idx + 1 < lines.len()
        && is_indented_line(lines[idx + 1])
        && !lines[idx + 1].trim().is_empty()
}

fn inline_pgp_marker(
    trimmed_end: &str,
) -> Option<(&'static str, bool)> {
    match trimmed_end {
        "-----BEGIN PGP SIGNED MESSAGE-----" => {
            Some(("-----END PGP SIGNATURE-----", false))
        }
        "-----BEGIN PGP MESSAGE-----" => {
            Some(("-----END PGP MESSAGE-----", true))
        }
        _ => None,
    }
}

fn parse_yenc_name(line: &str) -> Option<String> {
    let (_, rest) = line.split_once(" name=")?;
    let name = rest.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_owned())
    }
}

fn parse_uuencode_start(line: &str) -> Option<String> {
    let rest = line.strip_prefix("begin ")?;
    let bytes = rest.as_bytes();
    if bytes.len() >= 5
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2].is_ascii_digit()
        && bytes[3] == b' '
        && bytes[0] <= b'7'
        && bytes[1] <= b'7'
        && bytes[2] <= b'7'
    {
        let name = rest[4..].trim();
        if !name.is_empty() {
            return Some(name.to_owned());
        }
    }
    None
}

/// Probe `(width, height)` from PNG, GIF, WebP, or JPEG headers
/// without pulling in a full image decoding dependency.
#[must_use]
pub fn probe_image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    // PNG: 8-byte sig + IHDR (width @ 16..20, height @ 20..24)
    if bytes.len() >= 24
        && bytes.starts_with(&[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A,
        ])
    {
        let w = u32::from_be_bytes([
            bytes[16], bytes[17], bytes[18], bytes[19],
        ]);
        let h = u32::from_be_bytes([
            bytes[20], bytes[21], bytes[22], bytes[23],
        ]);
        return Some((w, h));
    }

    // GIF87a / GIF89a: little-endian u16 width @ 6..8, height @ 8..10
    if bytes.len() >= 10
        && (bytes.starts_with(b"GIF87a")
            || bytes.starts_with(b"GIF89a"))
    {
        let w = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let h = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        return Some((w, h));
    }

    // WebP (RIFF....WEBP)
    if bytes.len() >= 30
        && bytes.starts_with(b"RIFF")
        && &bytes[8..12] == b"WEBP"
    {
        if &bytes[12..16] == b"VP8X" {
            let w = 1 + u32::from_le_bytes([
                bytes[24], bytes[25], bytes[26], 0,
            ]);
            let h = 1 + u32::from_le_bytes([
                bytes[27], bytes[28], bytes[29], 0,
            ]);
            return Some((w, h));
        }
        if &bytes[12..16] == b"VP8 "
            && bytes.len() >= 30
            && bytes[23] == 0x9D
            && bytes[24] == 0x01
            && bytes[25] == 0x2A
        {
            let w = u32::from(
                u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF,
            );
            let h = u32::from(
                u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF,
            );
            return Some((w, h));
        }
        if &bytes[12..16] == b"VP8L" && bytes.len() >= 25 {
            let bits = u32::from_le_bytes([
                bytes[21], bytes[22], bytes[23], bytes[24],
            ]);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            return Some((w, h));
        }
    }

    // JPEG: scan markers for SOF0..SOF3 (0xC0..=0xC3)
    if bytes.len() >= 4 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 4 <= bytes.len() {
            while i < bytes.len() && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = usize::from(u16::from_be_bytes([
                bytes[i],
                bytes[i + 1],
            ]));
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            if matches!(marker, 0xC0..=0xC3) && seg_len >= 7 {
                let h = u32::from(u16::from_be_bytes([
                    bytes[i + 3],
                    bytes[i + 4],
                ]));
                let w = u32::from(u16::from_be_bytes([
                    bytes[i + 5],
                    bytes[i + 6],
                ]));
                return Some((w, h));
            }
            i += seg_len;
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quote_diff_code_and_signature_cleanly() {
        let body = concat!(
            "Intro paragraph.\n",
            "> Line 1\n",
            "> Line 2\n",
            "> Line 3\n",
            "> Line 4\n",
            "diff --git a/a.rs b/a.rs\n",
            "--- a/a.rs\n",
            "+++ b/a.rs\n",
            "@@ -1 +1 @@\n",
            "-old\n",
            "+new\n",
            "-- \n",
            "Sig"
        );
        let mut id = 1;
        let mut noq = String::new();
        let parts = split_text_into_parts(
            body,
            "text/plain",
            Some("utf-8"),
            true,
            &mut id,
            &mut noq,
        );
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0].kind, PartKind::Text);
        assert_eq!(parts[1].kind, PartKind::Quote);
        assert_eq!(parts[1].depth, Some(1));
        assert!(parts[1].fold);
        assert_eq!(parts[2].kind, PartKind::Diff);
        assert_eq!(parts[3].kind, PartKind::Signature);
        assert!(noq.contains("Intro paragraph."));
        assert!(!noq.contains("Line 1"));
    }

    #[test]
    fn probes_png_and_gif_dimensions() {
        let mut png = vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0,
            13, b'I', b'H', b'D', b'R',
        ];
        png.extend_from_slice(&800u32.to_be_bytes());
        png.extend_from_slice(&600u32.to_be_bytes());
        assert_eq!(probe_image_dimensions(&png), Some((800, 600)));

        let gif = b"GIF89a\x20\x01\xf0\x00";
        assert_eq!(probe_image_dimensions(gif), Some((288, 240)));
    }

    #[test]
    fn diff_stops_at_pgp_and_bare_sig_and_unclosed_binary_stays_text()
    {
        let body = concat!(
            "diff --git a/x.c b/x.c\n",
            "--- a/x.c\n",
            "+++ b/x.c\n",
            "@@ -1 +1 @@\n",
            "-a\n",
            "+b\n",
            "-----BEGIN PGP SIGNED MESSAGE-----\n",
            "Hash: SHA256\n",
            "\n",
            "Signed note.\n",
            "-----BEGIN PGP SIGNATURE-----\n",
            "abc\n",
            "-----END PGP SIGNATURE-----\n",
            "--\n",
            "Footer sig\n"
        );
        let mut id = 1;
        let mut noq = String::new();
        let parts = split_text_into_parts(
            body,
            "text/plain",
            Some("utf-8"),
            true,
            &mut id,
            &mut noq,
        );
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].kind, PartKind::Diff);
        assert_eq!(parts[1].kind, PartKind::Text);
        assert!(
            parts[1]
                .payload
                .as_text()
                .is_some_and(|t| t.contains("Signed note."))
        );
        assert_eq!(parts[2].kind, PartKind::Signature);

        // Unclosed yEnc/uuencode markers stay plain text.
        let unclosed = concat!(
            "Discussing =ybegin syntax:\n",
            "=ybegin line=128 size=10 name=doc.txt\n",
            "begin 644 sample.txt\n",
            "Regular follow-up prose.\n"
        );
        let mut id2 = 1;
        let mut noq2 = String::new();
        let p2 = split_text_into_parts(
            unclosed,
            "text/plain",
            Some("utf-8"),
            true,
            &mut id2,
            &mut noq2,
        );
        assert_eq!(p2.len(), 1);
        assert_eq!(p2[0].kind, PartKind::Text);
        assert!(noq2.contains("Regular follow-up prose."));
    }
}
