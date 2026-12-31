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

//! Broken multipart header repair and Unix mbox formatting.

use mail_parser::{Address, HeaderValue, Message, MessageParser};

/// Detect a multipart article whose `Content-Type` header is missing
/// and synthesize an in-memory `multipart/mixed` header so MIME
/// boundaries parse cleanly without modifying stored raw bytes.
#[must_use]
pub fn repair_broken_multipart(raw: &[u8]) -> Option<Vec<u8>> {
    let (hdr_end, body_start, sep_crlf) =
        find_header_body_split(raw)?;
    let hdr_str = String::from_utf8_lossy(&raw[..hdr_end]);
    for line in hdr_str.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("content-type:")
            && lower.contains("multipart/")
        {
            return None;
        }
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
                if let Some(email) = first_valid_address(addr) {
                    return Some(email);
                }
            }
        }
    }
    None
}

fn first_valid_address<'m>(addr: Address<'m>) -> Option<&'m str> {
    let valid = |e: &'m str| {
        let t = e.trim();
        (!t.is_empty() && !t.contains([' ', '\t', '\r', '\n']))
            .then_some(t)
    };
    match addr {
        Address::Mailbox(mb) => mb.address().and_then(valid),
        Address::Group(grp) => {
            grp.mailboxes().find_map(|m| m.address().and_then(valid))
        }
    }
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
