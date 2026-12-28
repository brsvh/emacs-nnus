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

//! RFC 5322 header parsing for referred and restored NNTP articles.

use nnus_store::{
    mid_hash, normalize_mid, parse_refs_tokens,
    parse_rfc2822_timestamp, subj_hash,
};

pub(crate) struct ParsedArticleHeaders {
    pub(crate) mid: String,
    pub(crate) subject: String,
    pub(crate) author: String,
    pub(crate) date: Option<i64>,
    pub(crate) ref_mids: Vec<String>,
    pub(crate) refs_blob: Option<Vec<u8>>,
    pub(crate) refs_malformed: bool,
    pub(crate) subj_h: Option<i64>,
    pub(crate) lines: i64,
}

/// Extract ordered normalized `<Message-ID>` tokens from the raw
/// RFC 5322 `References` and `In-Reply-To` headers of an article.
#[must_use]
pub fn extract_raw_reference_mids(raw: &[u8]) -> Vec<String> {
    parse_rfc5322_headers(raw, "").ref_mids
}

pub(crate) fn parse_rfc5322_headers(
    raw: &[u8],
    fallback_mid: &str,
) -> ParsedArticleHeaders {
    let header_end = find_header_end(raw).unwrap_or(raw.len());
    let header_bytes = &raw[..header_end];
    let body_bytes = if header_end < raw.len() {
        &raw[header_end..]
    } else {
        b""
    };
    let lines =
        body_bytes.iter().filter(|&&b| b == b'\n').count() as i64;

    let mut unfolded: Vec<(String, String)> = Vec::new();
    for line in header_bytes.split(|&b| b == b'\n') {
        let clean = line.strip_suffix(b"\r").unwrap_or(line);
        if clean.is_empty() {
            continue;
        }
        if clean[0] == b' ' || clean[0] == b'\t' {
            if let Some((_, val)) = unfolded.last_mut() {
                val.push(' ');
                val.push_str(String::from_utf8_lossy(clean).trim());
            }
            continue;
        }
        if let Some(colon) = clean.iter().position(|&b| b == b':') {
            let name = String::from_utf8_lossy(&clean[..colon])
                .trim()
                .to_ascii_lowercase();
            let val = String::from_utf8_lossy(&clean[colon + 1..])
                .trim()
                .to_owned();
            unfolded.push((name, val));
        }
    }

    let mut subject = String::new();
    let mut author = String::new();
    let mut date_raw = String::new();
    let mut mid_raw = String::new();
    let mut refs_raw = String::new();
    let mut in_reply_to = String::new();

    for (name, val) in unfolded {
        match name.as_str() {
            "subject" if subject.is_empty() => {
                subject = nnus_mime::decode_rfc2047_header(val);
            }
            "from" if author.is_empty() => {
                author = nnus_mime::decode_rfc2047_header(val);
            }
            "date" if date_raw.is_empty() => date_raw = val,
            "message-id" if mid_raw.is_empty() => mid_raw = val,
            "references" => {
                if !refs_raw.is_empty() {
                    refs_raw.push(' ');
                }
                refs_raw.push_str(&val);
            }
            "in-reply-to" => {
                if !in_reply_to.is_empty() {
                    in_reply_to.push(' ');
                }
                in_reply_to.push_str(&val);
            }
            _ => {}
        }
    }

    let norm_mid = if mid_raw.is_empty() {
        normalize_mid(fallback_mid)
    } else {
        normalize_mid(&mid_raw)
    };
    let self_h = mid_hash(norm_mid);

    let combined_refs = if in_reply_to.is_empty() {
        refs_raw
    } else if refs_raw.is_empty() {
        in_reply_to
    } else {
        format!("{refs_raw} {in_reply_to}")
    };
    let parsed_refs = parse_refs_tokens(&combined_refs, self_h);
    let s_hash = if parsed_refs.blob.is_none() {
        subj_hash(&subject)
    } else {
        None
    };

    ParsedArticleHeaders {
        mid: norm_mid.to_owned(),
        subject,
        author,
        date: parse_rfc2822_timestamp(&date_raw),
        ref_mids: parsed_refs.mids,
        refs_blob: parsed_refs.blob,
        refs_malformed: parsed_refs.malformed,
        subj_h: s_hash,
        lines,
    }
}

fn find_header_end(raw: &[u8]) -> Option<usize> {
    let mut i = 0usize;
    while i + 1 < raw.len() {
        if i + 3 < raw.len()
            && raw[i] == b'\r'
            && raw[i + 1] == b'\n'
            && raw[i + 2] == b'\r'
            && raw[i + 3] == b'\n'
        {
            return Some(i + 4);
        }
        if raw[i] == b'\n' && raw[i + 1] == b'\n' {
            return Some(i + 2);
        }
        i += 1;
    }
    None
}
