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

//! RFC 5322 header extraction, unfolding, and raw body splitting.

use std::collections::VecDeque;

use mail_parser::{Address, AddressList, HeaderValue, Message};

use super::{ExtraHeaders, HeaderDisplayMode};
use crate::charset::normalize_lf;

pub(super) fn extract_extra_from_message(
    msg: &Message<'_>,
) -> Option<ExtraHeaders> {
    let mut extra = ExtraHeaders::default();
    for hdr in msg.headers().iter() {
        let hdr_name = hdr.name();
        let name = hdr_name.as_str();
        let slot = if extra.to.is_none()
            && name.eq_ignore_ascii_case("To")
        {
            &mut extra.to
        } else if extra.cc.is_none()
            && name.eq_ignore_ascii_case("Cc")
        {
            &mut extra.cc
        } else if extra.keywords.is_none()
            && name.eq_ignore_ascii_case("Keywords")
        {
            &mut extra.keywords
        } else if extra.list_id.is_none()
            && name.eq_ignore_ascii_case("List-Id")
        {
            &mut extra.list_id
        } else if extra.newsgroups.is_none()
            && name.eq_ignore_ascii_case("Newsgroups")
        {
            &mut extra.newsgroups
        } else if extra.url.is_none()
            && name.eq_ignore_ascii_case("X-Nnus-Feed-Link")
        {
            &mut extra.url
        } else {
            continue;
        };
        *slot = format_header_value(&hdr.value())
            .filter(|v| !v.is_empty());
    }
    if extra.is_empty() { None } else { Some(extra) }
}

pub(super) fn extract_display_headers(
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

pub(super) fn extract_raw_header_pairs(
    raw: &[u8],
) -> Vec<(String, String)> {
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
    const ORDER: [&str; 19] = [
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
    let mut out = Vec::new();
    for wanted in ORDER {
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

pub(super) fn split_raw_body(raw: &[u8]) -> Option<&[u8]> {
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

/// Return raw body bytes strictly following the RFC 5322 header
/// separator (`\r\n\r\n` or `\n\n`).
#[must_use]
pub fn extract_raw_body_bytes(raw: &[u8]) -> &[u8] {
    split_raw_body(raw).unwrap_or(b"")
}
