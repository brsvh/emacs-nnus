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

//! Terminal escape, overstrike, PEM, banner, and Outlook citation
//! de-uglification helpers.

pub(super) fn strip_ansi_sequences(text: &str) -> String {
    if !text.contains('\x1b') {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'[' => {
                    i += 2;
                    while i < bytes.len()
                        && !(0x40..=0x7e).contains(&bytes[i])
                    {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    continue;
                }
                b']' => {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b
                            && i + 1 < bytes.len()
                            && bytes[i + 1] == b'\\'
                        {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                _ => {
                    i += 2;
                    continue;
                }
            }
        }
        if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            i += 1;
        }
    }
    out
}

pub(super) fn strip_overstrike(text: &str) -> String {
    if !text.contains('\x08') {
        return text.to_owned();
    }
    let mut stack: Vec<char> = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x08' {
            if let Some(&next_ch) = chars.peek() {
                if let Some(prev) = stack.pop() {
                    chars.next();
                    // Prefer non-underscore char in `_\bc` / `c\b_`.
                    if prev == '_' && next_ch != '_' {
                        stack.push(next_ch);
                    } else if next_ch == '_' && prev != '_' {
                        stack.push(prev);
                    } else {
                        stack.push(next_ch);
                    }
                }
            } else {
                stack.pop();
            }
        } else {
            stack.push(ch);
        }
    }
    stack.into_iter().collect()
}

pub(super) fn is_body_header_line(line: &str) -> bool {
    let Some((key, _)) = line.split_once(':') else {
        return false;
    };
    let k = key.trim();
    if k.is_empty() || k.contains(' ') || k.len() > 32 {
        return false;
    }
    matches!(
        k.to_ascii_lowercase().as_str(),
        "from"
            | "to"
            | "cc"
            | "bcc"
            | "subject"
            | "date"
            | "newsgroups"
            | "message-id"
            | "references"
            | "path"
            | "xref"
            | "reply-to"
            | "organization"
            | "user-agent"
            | "sent"
    ) || k.to_ascii_lowercase().starts_with("x-")
}

pub(super) fn strip_headers_in_body(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        if is_body_header_line(lines[i]) {
            let start = i;
            let mut hdr_count = 0usize;
            while i < lines.len() {
                if is_body_header_line(lines[i]) {
                    hdr_count += 1;
                    i += 1;
                } else if (lines[i].starts_with(' ')
                    || lines[i].starts_with('\t'))
                    && hdr_count > 0
                {
                    i += 1;
                } else {
                    break;
                }
            }
            if hdr_count >= 2 {
                if i < lines.len() && lines[i].trim().is_empty() {
                    i += 1;
                }
                continue;
            }
            for &l in &lines[start..i] {
                out.push(l);
            }
        } else {
            out.push(lines[i]);
            i += 1;
        }
    }
    out.join("\n")
}

pub(super) fn hide_pem_blocks(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed == "-----BEGIN PGP SIGNED MESSAGE-----" {
            // Skip armor header lines (e.g. `Hash:`) and blank line.
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            if i < lines.len() && lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }
        if trimmed.starts_with("-----BEGIN ")
            && trimmed.ends_with("-----")
        {
            let kind = &trimmed[11..trimmed.len() - 5];
            let end_marker = format!("-----END {kind}-----");
            i += 1;
            while i < lines.len() && lines[i].trim() != end_marker {
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            continue;
        }
        out.push(lines[i]);
        i += 1;
    }
    out.join("\n")
}

pub(super) fn strip_mailing_list_banner(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut cut: Option<usize> = None;
    for (idx, &line) in lines.iter().enumerate() {
        let t = line.trim();
        let is_rule = t.len() >= 10
            && (t.bytes().all(|b| b == b'_')
                || t.bytes().all(|b| b == b'-')
                || t.bytes().all(|b| b == b'='));
        if is_rule && idx + 1 < lines.len() {
            let tail =
                lines[idx + 1..].join("\n").to_ascii_lowercase();
            if tail.contains("mailing list")
                || tail.contains("unsubscribe")
                || tail.contains("listinfo")
                || tail.contains("mailman")
            {
                cut = Some(idx);
                break;
            }
        }
    }
    if let Some(c) = cut {
        lines[..c].join("\n").trim_end().to_owned()
    } else {
        text.to_owned()
    }
}

pub(super) fn outlook_unwrap_citations(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with('>')
            && i + 1 < lines.len()
            && !lines[i + 1].is_empty()
            && !lines[i + 1].starts_with('>')
            && lines[i + 1].len() < 40
            && !lines[i + 1].starts_with("--")
            && (i + 2 >= lines.len()
                || lines[i + 2].starts_with('>')
                || lines[i + 2].is_empty())
        {
            out.push(format!(
                "{} {}",
                line.trim_end(),
                lines[i + 1].trim()
            ));
            i += 2;
        } else {
            out.push(line.to_owned());
            i += 1;
        }
    }
    out.join("\n")
}

pub(super) fn outlook_repair_attribution(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let t = lines[i].trim();
        if t.eq_ignore_ascii_case("-----Original Message-----") {
            let mut from_val: Option<String> = None;
            let mut sent_val: Option<String> = None;
            let mut j = i + 1;
            while j < lines.len() {
                let lt = lines[j].trim();
                if lt.is_empty() {
                    j += 1;
                    break;
                }
                if let Some((k, v)) = lt.split_once(':') {
                    match k.trim().to_ascii_lowercase().as_str() {
                        "from" => {
                            from_val = Some(v.trim().to_owned())
                        }
                        "sent" | "date" => {
                            sent_val = Some(v.trim().to_owned());
                        }
                        "to" | "cc" | "subject" => {}
                        _ => break,
                    }
                    j += 1;
                } else {
                    break;
                }
            }
            if let Some(author) = from_val {
                if let Some(date) = sent_val {
                    out.push(format!("On {date}, {author} wrote:"));
                } else {
                    out.push(format!("{author} wrote:"));
                }
                i = j;
                continue;
            }
        }
        // Repair 2-line "On ..., <author>\nwrote:" attribution.
        if (t.starts_with("On ") || t.starts_with("In article "))
            && !t.ends_with(':')
            && i + 1 < lines.len()
            && lines[i + 1].trim().ends_with("wrote:")
        {
            out.push(format!("{} {}", t, lines[i + 1].trim()));
            i += 2;
            continue;
        }
        out.push(lines[i].to_owned());
        i += 1;
    }
    out.join("\n")
}

pub(super) fn outlook_rearrange_citation(text: &str) -> String {
    // Move top-posted reply below Outlook original-message block.
    let marker = "-----Original Message-----";
    let Some(pos) = text.find(marker) else {
        return text.to_owned();
    };
    let top = text[..pos].trim();
    let bottom = text[pos + marker.len()..].trim();
    if top.is_empty() || bottom.is_empty() {
        return text.to_owned();
    }
    let quoted: String = bottom
        .lines()
        .map(|l| {
            if l.starts_with('>') {
                l.to_owned()
            } else if l.is_empty() {
                ">".to_owned()
            } else {
                format!("> {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("{quoted}\n\n{top}")
}

// -------------------------------------------------------------------
// Prose washes preserving inline PGP blocks and unified diffs
// -------------------------------------------------------------------
