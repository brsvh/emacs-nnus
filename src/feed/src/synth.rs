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

//! Deterministic pseudo-`Message-ID` generation and RFC 5322 message
//! synthesis for syndication feed entries.

use std::collections::HashSet;

use nnus_core::GroupId;
use sha2::{Digest, Sha256};
use url::Url;
use xxhash_rust::xxh3::xxh3_64;

use crate::ParsedEntry;

/// Synthesized RFC 5322 representation of a parsed feed entry ready
/// for `.nnpk` storage, MIME rendering, and Tantivy indexing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SynthesizedArticle {
    /// Raw RFC 5322 + MIME message bytes (`\r\n` header separator).
    pub raw: Vec<u8>,
    /// Deterministic pseudo-`Message-ID`
    /// (`<sha256_20(guid)@feed-<gid>.nnus.invalid>`).
    pub message_id: String,
    /// `xxh3_64` hash of `message_id` (matches `article.mid_h`).
    pub message_id_hash: i64,
    /// Single-line sanitized subject.
    pub subject: String,
    /// Single-line sanitized author (`From` display name).
    pub author: String,
    /// Effective Unix timestamp (seconds).
    pub date: i64,
    /// Byte length of `raw`.
    pub bytes: usize,
    /// Line count of `raw`.
    pub lines: usize,
}

/// Compute the deterministic pseudo-`Message-ID` for a feed entry:
/// `<sha256_20(guid)@feed-<gid>.nnus.invalid>`.
///
/// The local-part is the first 20 bytes (40 lowercase hex
/// characters) of `SHA-256(guid)`, scoping each entry uniquely
/// inside `group_id`.
#[must_use]
pub fn feed_message_id(group_id: GroupId, guid: &str) -> String {
    let digest = Sha256::digest(guid.as_bytes());
    let mut hex = String::with_capacity(40);
    for byte in &digest[..20] {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    format!("<{hex}@feed-{}.nnus.invalid>", group_id.get())
}

/// Compute `xxh3_64` of a `Message-ID` string as signed SQLite `i64`.
#[must_use]
pub fn feed_message_id_hash(mid: &str) -> i64 {
    xxh3_64(mid.as_bytes()) as i64
}

/// Derive a default readable group name from an optional feed title
/// and its source URL/path.
#[must_use]
pub fn default_group_slug(
    title: Option<&str>,
    source: &str,
) -> String {
    if let Some(t) = title {
        let cleaned = sanitize_single_line(t);
        if !cleaned.is_empty() {
            return truncate_chars(&cleaned, 96);
        }
    }
    let fallback = source
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("file://")
        .trim_matches('/');
    let cleaned = sanitize_single_line(fallback);
    if cleaned.is_empty() {
        "feed".to_owned()
    } else {
        truncate_chars(&cleaned, 96)
    }
}

/// Synthesize a complete RFC 5322 + MIME message for `entry`.
#[must_use]
pub fn synthesize_rfc5322(
    feed_title: &str,
    group_id: GroupId,
    entry: &ParsedEntry,
    fetched_at: i64,
) -> SynthesizedArticle {
    let message_id = feed_message_id(group_id, &entry.guid);
    let message_id_hash = feed_message_id_hash(&message_id);

    let subject = {
        let s = sanitize_single_line(&entry.title);
        if s.is_empty() {
            "(untitled)".to_owned()
        } else {
            s
        }
    };
    let author = {
        let a = sanitize_single_line(&entry.author);
        if !a.is_empty() {
            a
        } else {
            let f = sanitize_single_line(feed_title);
            if f.is_empty() { "Feed".to_owned() } else { f }
        }
    };
    let date = if entry.published > 0 {
        entry.published
    } else if entry.updated > 0 {
        entry.updated
    } else {
        fetched_at
    };

    let from_hdr = format!(
        "{} <feed@nnus.invalid>",
        encode_header_phrase(&author)
    );
    let subject_hdr = encode_header_unstructured(&subject);
    let date_hdr = format_rfc2822_utc(date);

    let mut raw = String::with_capacity(
        512 + entry.content_html.len()
            + entry.link.as_ref().map_or(0, String::len),
    );
    raw.push_str("From: ");
    raw.push_str(&from_hdr);
    raw.push_str("\r\nSubject: ");
    raw.push_str(&subject_hdr);
    raw.push_str("\r\nDate: ");
    raw.push_str(&date_hdr);
    raw.push_str("\r\nMessage-ID: ");
    raw.push_str(&message_id);
    raw.push_str("\r\nX-Nnus-Feed-Guid: ");
    raw.push_str(&encode_header_unstructured(&sanitize_single_line(
        &entry.guid,
    )));
    if let Some(ref link) = entry.link {
        let clean_link = sanitize_single_line(link);
        if is_safe_http_link(&clean_link) {
            raw.push_str("\r\nX-Nnus-Feed-Link: ");
            raw.push_str(&clean_link);
        }
    }
    raw.push_str("\r\nMIME-Version: 1.0\r\n");
    if entry.is_html {
        raw.push_str("Content-Type: text/html; charset=utf-8\r\n");
    } else {
        raw.push_str("Content-Type: text/plain; charset=utf-8\r\n");
    }
    raw.push_str("Content-Transfer-Encoding: 8bit\r\n\r\n");

    if entry.is_html {
        if let Some(ref link) = entry.link {
            let clean_link = sanitize_single_line(link);
            if is_safe_http_link(&clean_link) {
                let esc = escape_html(&clean_link);
                raw.push_str("<p><a href=\"");
                raw.push_str(&esc);
                raw.push_str("\">");
                raw.push_str(&esc);
                raw.push_str("</a></p>\n");
            }
        }
        // Sanitize untrusted feed HTML before persisting into
        // storage so external browser opens or raw exports never
        // carry scripts, frames, event handlers, or tracking pixels.
        raw.push_str(&sanitize_feed_html(&entry.content_html));
    } else {
        if let Some(ref link) = entry.link {
            let clean_link = sanitize_single_line(link);
            if is_safe_http_link(&clean_link) {
                raw.push_str(&clean_link);
                raw.push_str("\n\n");
            }
        }
        raw.push_str(&entry.content_html);
    }
    if !raw.ends_with('\n') {
        raw.push('\n');
    }

    let bytes = raw.len();
    let lines = raw.bytes().filter(|&b| b == b'\n').count().max(1);
    SynthesizedArticle {
        raw: raw.into_bytes(),
        message_id,
        message_id_hash,
        subject,
        author,
        date,
        bytes,
        lines,
    }
}

fn is_safe_http_link(link: &str) -> bool {
    Url::parse(link)
        .is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

fn sanitize_feed_html(html: &str) -> String {
    let mut schemes: HashSet<&str> = HashSet::new();
    schemes.insert("http");
    schemes.insert("https");
    schemes.insert("mailto");
    schemes.insert("news");
    schemes.insert("nntp");

    let mut builder = ammonia::Builder::default();
    builder
        .rm_tags(["img", "picture", "source", "iframe", "script"])
        .add_clean_content_tags([
            "iframe", "noscript", "noframes", "noembed", "object",
            "embed", "svg", "math", "template", "title", "xmp",
            "textarea",
        ])
        .url_schemes(schemes)
        .link_rel(None);
    builder.clean(html).to_string()
}

fn sanitize_single_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_space = true;
    for ch in s.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        let _ = out.pop();
    }
    out
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn encode_header_phrase(s: &str) -> String {
    if s.is_ascii()
        && !s.bytes().any(|b| {
            matches!(
                b,
                b'"' | b'\\'
                    | b'<'
                    | b'>'
                    | b'@'
                    | b','
                    | b';'
                    | b':'
                    | b'('
                    | b')'
                    | b'['
                    | b']'
                    | b'.'
            )
        })
    {
        return s.to_owned();
    }
    if s.is_ascii() {
        let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
        return format!("\"{escaped}\"");
    }
    rfc2047_b_encode(s)
}

fn encode_header_unstructured(s: &str) -> String {
    if s.is_ascii() {
        s.to_owned()
    } else {
        rfc2047_b_encode(s)
    }
}

fn rfc2047_b_encode(s: &str) -> String {
    // Split UTF-8 cleanly into <= 42-byte chunks so each encoded
    // word fits within RFC 2047's 75-octet limit.
    let mut out = String::new();
    let mut start = 0usize;
    while start < s.len() {
        let mut end = (start + 42).min(s.len());
        while end > start && !s.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            end = s.len();
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str("=?UTF-8?B?");
        out.push_str(&base64_encode(&s.as_bytes()[start..end]));
        out.push_str("?=");
        start = end;
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ\
abcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

fn format_rfc2822_utc(unix_secs: i64) -> String {
    const DOW: [&str; 7] =
        ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
    const MON: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug",
        "Sep", "Oct", "Nov", "Dec",
    ];
    let secs = unix_secs.max(0);
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3600;
    let min = (rem % 3600) / 60;
    let sec = rem % 60;
    let dow = DOW[(days % 7) as usize];
    let (year, month, day) = civil_from_days(days);
    let mon = MON[(month - 1) as usize];
    format!(
        "{dow}, {day:02} {mon} {year:04} \
{hour:02}:{min:02}:{sec:02} +0000"
    )
}

/// Howard Hinnant's civil-from-days algorithm (UTC, days since
/// 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_stable_sha256_20_message_id_and_rfc5322() {
        let gid = GroupId::new(42);
        let mid1 = feed_message_id(gid, "urn:uuid:1234-5678");
        let mid2 = feed_message_id(gid, "urn:uuid:1234-5678");
        assert_eq!(mid1, mid2);
        assert!(mid1.starts_with('<'));
        assert!(mid1.ends_with("@feed-42.nnus.invalid>"));
        // '<' + 40 hex + "@feed-42.nnus.invalid>"
        let local = mid1
            .trim_start_matches('<')
            .split('@')
            .next()
            .unwrap_or("");
        assert_eq!(local.len(), 40);
        assert!(local.bytes().all(|b| b.is_ascii_hexdigit()));

        let entry = ParsedEntry {
            guid: "urn:uuid:1234-5678".to_owned(),
            guid_hash: 1,
            title: "Hello 世界".to_owned(),
            author: "Alice Smith".to_owned(),
            link: Some("https://example.org/post?a=1&b=2".to_owned()),
            published: 1_700_000_000,
            updated: 1_700_000_000,
            content_html: "<p>Body text</p>".to_owned(),
            is_html: true,
            content_hash: 99,
            categories: Vec::new(),
        };
        let art =
            synthesize_rfc5322("My Blog", gid, &entry, 1_700_000_005);
        assert_eq!(art.message_id, mid1);
        let raw_str = String::from_utf8_lossy(&art.raw);
        assert!(
            raw_str.contains(
                "From: Alice Smith <feed@nnus.invalid>\r\n"
            )
        );
        assert!(raw_str.contains("Subject: =?UTF-8?B?"));
        assert!(
            raw_str.contains(
                "Date: Tue, 14 Nov 2023 22:13:20 +0000\r\n"
            )
        );
        assert!(
            raw_str.contains(
                "Content-Type: text/html; charset=utf-8\r\n"
            )
        );
        assert!(raw_str.contains("&amp;b=2"));
        assert!(raw_str.contains("<p>Body text</p>"));
    }

    #[test]
    fn sanitizes_xss_payloads_and_unsafe_entry_links() {
        let gid = GroupId::new(7);
        let entry = ParsedEntry {
            guid: "xss-entry".to_owned(),
            guid_hash: 2,
            title: "Alert".to_owned(),
            author: "Mallory".to_owned(),
            link: Some("javascript:alert(1)".to_owned()),
            published: 1_700_000_010,
            updated: 1_700_000_010,
            content_html: concat!(
                "<script>alert('xss')</script>",
                "<iframe src=\"https://evil.invalid/x\"></iframe>",
                "<img src=\"x\" onerror=\"alert(2)\">",
                "<svg onload=\"alert(3)\"><desc>s</desc></svg>",
                "<p>Safe <a href=\"javascript:evil()\">bad</a> ",
                "<a href=\"https://gnu.org\">good</a></p>"
            )
            .to_owned(),
            is_html: true,
            content_hash: 100,
            categories: Vec::new(),
        };
        let art =
            synthesize_rfc5322("Feed", gid, &entry, 1_700_000_015);
        let raw_str = String::from_utf8_lossy(&art.raw);
        for forbidden in [
            "<script",
            "alert(",
            "<iframe",
            "<img",
            "onerror",
            "<svg",
            "onload",
            "javascript:",
        ] {
            assert!(
                !raw_str.to_ascii_lowercase().contains(forbidden),
                "synthesized message retained {forbidden}: {raw_str}"
            );
        }
        assert!(raw_str.contains("Safe"));
        assert!(raw_str.contains("https://gnu.org"));
    }
}
