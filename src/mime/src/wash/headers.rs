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

//! Header whitespace, folding, and list-identifier washing helpers.

pub(super) fn collapse_header_whitespace(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    let mut prev_ws = true;
    for ch in val.chars() {
        if ch == ' ' || ch == '\t' || ch == '\r' || ch == '\n' {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

pub(super) fn unfold_header_value(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    let mut lines = val.lines();
    if let Some(first) = lines.next() {
        out.push_str(first.trim_end());
    }
    for line in lines {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(trimmed);
        }
    }
    out
}

pub(super) fn fold_header_value(
    name: &str,
    val: &str,
    width: usize,
) -> String {
    let unfolded = unfold_header_value(val);
    let prefix_len = name.len() + 2;
    if prefix_len + unfolded.len() <= width {
        return unfolded;
    }
    let mut out = String::with_capacity(unfolded.len() + 16);
    let mut col = prefix_len;
    for word in unfolded.split_whitespace() {
        if col > prefix_len && col + 1 + word.len() > width {
            out.push_str("\n  ");
            col = 2;
        } else if !out.is_empty() {
            out.push(' ');
            col += 1;
        }
        out.push_str(word);
        col += word.len();
    }
    out
}

pub(super) fn fold_comma_header(val: &str) -> String {
    let items: Vec<&str> = val
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if items.len() <= 1 {
        return val.trim().to_owned();
    }
    items.join(",\n  ")
}

pub(super) fn strip_list_identifiers(subject: &str) -> String {
    let mut rest = subject.trim();
    let mut prefix = String::new();
    while rest.len() >= 3
        && (rest[..3].eq_ignore_ascii_case("re:")
            || (rest.len() >= 4
                && rest[..4].eq_ignore_ascii_case("fwd:")))
    {
        if rest[..3].eq_ignore_ascii_case("re:") {
            prefix.push_str(&rest[..3]);
            prefix.push(' ');
            rest = rest[3..].trim_start();
        } else {
            prefix.push_str(&rest[..4]);
            prefix.push(' ');
            rest = rest[4..].trim_start();
        }
    }
    while let Some(after_open) = rest.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            break;
        };
        let tag = &after_open[..close];
        if tag.is_empty()
            || tag.len() > 40
            || tag.contains('\n')
            || tag.contains('[')
        {
            break;
        }
        rest = after_open[close + 1..].trim_start();
    }
    let mut out = prefix;
    out.push_str(rest);
    out.trim().to_owned()
}

// -------------------------------------------------------------------
// Encoding & cipher washes (QP, Base64, HZ, Caesar, Morse, IDNA)
// -------------------------------------------------------------------
