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

//! Prose-preserving washing passes (smart quotes, transliteration,
//! emoji, capitalization, and citation-aware filling).

use super::WashOptions;

pub(super) fn pgp_armor_end(line: &str) -> Option<&'static str> {
    match line {
        "-----BEGIN PGP SIGNED MESSAGE-----" => {
            Some("-----END PGP SIGNATURE-----")
        }
        "-----BEGIN PGP MESSAGE-----" => {
            Some("-----END PGP MESSAGE-----")
        }
        "-----BEGIN PGP PUBLIC KEY BLOCK-----" => {
            Some("-----END PGP PUBLIC KEY BLOCK-----")
        }
        _ => None,
    }
}

pub(super) fn is_diff_start(lines: &[&str], idx: usize) -> bool {
    let line = lines[idx];
    if line.starts_with("diff --git ") || line.starts_with("Index: ")
    {
        return true;
    }
    if line.starts_with("--- ")
        && idx + 1 < lines.len()
        && lines[idx + 1].starts_with("+++ ")
    {
        return true;
    }
    false
}

pub(super) fn apply_prose_preserving_protected(
    text: &str,
    opts: &WashOptions,
) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut segments: Vec<(bool, String)> = Vec::new();
    let mut cur = String::new();
    let mut protected = false;
    let mut pgp_end: Option<&'static str> = None;
    let mut in_diff = false;

    for (idx, &line) in lines.iter().enumerate() {
        let mut line_prot = false;
        if let Some(end_m) = pgp_end {
            line_prot = true;
            if line.trim_end() == end_m {
                pgp_end = None;
            }
        } else if let Some(end_m) = pgp_armor_end(line.trim_end()) {
            line_prot = true;
            pgp_end = Some(end_m);
            in_diff = false;
        } else if in_diff {
            let is_sig = line == "-- "
                || (line == "--" && idx + 1 < lines.len());
            if !is_sig
                && (line.starts_with('+')
                    || line.starts_with('-')
                    || line.starts_with(' ')
                    || line.starts_with("@@ ")
                    || line.starts_with("diff --git ")
                    || line.starts_with("index ")
                    || line.starts_with("--- ")
                    || line.starts_with("+++ ")
                    || line.starts_with('\\'))
            {
                line_prot = true;
            } else {
                in_diff = false;
            }
        } else if is_diff_start(&lines, idx) {
            line_prot = true;
            in_diff = true;
        }

        if idx > 0 && line_prot != protected {
            segments.push((protected, std::mem::take(&mut cur)));
            protected = line_prot;
        } else if idx == 0 {
            protected = line_prot;
        }
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(line);
    }
    segments.push((protected, cur));

    let mut out = String::with_capacity(text.len());
    for (idx, (is_prot, seg)) in segments.into_iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if is_prot {
            out.push_str(&seg);
        } else {
            out.push_str(&wash_prose_segment(&seg, opts));
        }
    }
    out
}

pub(super) fn wash_prose_segment(
    seg: &str,
    opts: &WashOptions,
) -> String {
    let mut s = seg.to_owned();
    if opts.smartquotes {
        s = translate_smartquotes(&s);
    }
    if opts.non_ascii {
        s = transliterate_non_ascii(&s);
    }
    if opts.emojize {
        s = emojize_symbols(&s);
    }
    if opts.capitalize_sentences {
        s = capitalize_sentences(&s);
    }
    if opts.strip_leading_space || opts.strip_trailing_space {
        s = s
            .split('\n')
            .map(|l| {
                let mut cur = l;
                if opts.strip_leading_space {
                    cur = cur.trim_start_matches([' ', '\t']);
                }
                if opts.strip_trailing_space {
                    cur = cur.trim_end_matches([' ', '\t']);
                }
                cur
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if opts.strip_all_blank_lines {
        s = s
            .split('\n')
            .filter(|l| !l.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
    } else {
        let do_lead =
            opts.strip_blank_lines || opts.strip_leading_blank_lines;
        let do_trail =
            opts.strip_blank_lines || opts.strip_trailing_blank_lines;
        let do_multi =
            opts.strip_blank_lines || opts.strip_multiple_blank_lines;
        if do_lead || do_trail || do_multi {
            let mut lines: Vec<&str> = s.split('\n').collect();
            if do_lead {
                while lines
                    .first()
                    .is_some_and(|l| l.trim().is_empty())
                {
                    lines.remove(0);
                }
            }
            if do_trail {
                while lines
                    .last()
                    .is_some_and(|l| l.trim().is_empty())
                {
                    lines.pop();
                }
            }
            if do_multi {
                let mut collapsed = Vec::with_capacity(lines.len());
                let mut prev_blank = false;
                for l in lines {
                    let blank = l.trim().is_empty();
                    if blank && prev_blank {
                        continue;
                    }
                    collapsed.push(l);
                    prev_blank = blank;
                }
                lines = collapsed;
            }
            s = lines.join("\n");
        }
    }
    let width = usize::from(opts.fill_column.max(24));
    if opts.fill_cited {
        s = fill_cited_prose(&s, width);
    } else if opts.fill_long_lines {
        s = fill_long_lines_only(&s, width);
    }
    s
}

pub(super) fn translate_smartquotes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{0085}' | '\u{2026}' => out.push_str("..."),
            '\u{0091}' | '\u{0092}' | '\u{00b4}' | '\u{2018}'
            | '\u{2019}' => out.push('\''),
            '\u{0093}' | '\u{0094}' | '\u{201c}' | '\u{201d}' => {
                out.push('"');
            }
            '\u{0096}' | '\u{2013}' => out.push('-'),
            '\u{0097}' | '\u{2014}' => out.push_str("--"),
            '\u{0095}' | '\u{2022}' => out.push('*'),
            '\u{00a0}' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

pub(super) fn transliterate_non_ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch);
            continue;
        }
        match ch {
            '\u{00a0}' | '\u{2002}'..='\u{200b}' => out.push(' '),
            '\u{2018}' | '\u{2019}' | '\u{00b4}' => out.push('\''),
            '\u{201c}' | '\u{201d}' | '\u{00ab}' | '\u{00bb}' => {
                out.push('"');
            }
            '\u{2013}' | '\u{2010}' | '\u{2011}' => out.push('-'),
            '\u{2014}' => out.push_str("--"),
            '\u{2026}' => out.push_str("..."),
            '\u{2022}' => out.push('*'),
            '\u{00a9}' => out.push_str("(c)"),
            '\u{00ae}' => out.push_str("(R)"),
            '\u{2122}' => out.push_str("(TM)"),
            '\u{2192}' => out.push_str("->"),
            '\u{2190}' => out.push_str("<-"),
            '\u{00c0}'..='\u{00c5}' => out.push('A'),
            '\u{00c6}' => out.push_str("AE"),
            '\u{00c7}' => out.push('C'),
            '\u{00c8}'..='\u{00cb}' => out.push('E'),
            '\u{00cc}'..='\u{00cf}' => out.push('I'),
            '\u{00d1}' => out.push('N'),
            '\u{00d2}'..='\u{00d6}' | '\u{00d8}' => out.push('O'),
            '\u{00d9}'..='\u{00dc}' => out.push('U'),
            '\u{00df}' => out.push_str("ss"),
            '\u{00e0}'..='\u{00e5}' => out.push('a'),
            '\u{00e6}' => out.push_str("ae"),
            '\u{00e7}' => out.push('c'),
            '\u{00e8}'..='\u{00eb}' => out.push('e'),
            '\u{00ec}'..='\u{00ef}' => out.push('i'),
            '\u{00f1}' => out.push('n'),
            '\u{00f2}'..='\u{00f6}' | '\u{00f8}' => out.push('o'),
            '\u{00f9}'..='\u{00fc}' => out.push('u'),
            '\u{00fd}' | '\u{00ff}' => out.push('y'),
            other => out.push(other),
        }
    }
    out
}

pub(super) fn emojize_symbols(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        out.push(ch);
        let is_emoji_sym = matches!(
            ch,
            '\u{2600}'
                | '\u{2601}'
                | '\u{2602}'
                | '\u{2603}'
                | '\u{260e}'
                | '\u{2611}'
                | '\u{2614}'
                | '\u{2615}'
                | '\u{2618}'
                | '\u{261d}'
                | '\u{2620}'
                | '\u{2622}'
                | '\u{2623}'
                | '\u{262e}'
                | '\u{262f}'
                | '\u{2639}'
                | '\u{263a}'
                | '\u{2660}'
                | '\u{2663}'
                | '\u{2665}'
                | '\u{2666}'
                | '\u{2668}'
                | '\u{267b}'
                | '\u{26a0}'
                | '\u{26a1}'
                | '\u{2708}'
                | '\u{2709}'
                | '\u{270c}'
                | '\u{270d}'
                | '\u{270f}'
                | '\u{2714}'
                | '\u{2716}'
                | '\u{2744}'
                | '\u{2764}'
        );
        if is_emoji_sym && chars.peek() != Some(&'\u{fe0f}') {
            out.push('\u{fe0f}');
        }
    }
    out
}

pub(super) fn capitalize_sentences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cap_next = true;
    let mut seen_punct = false;
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if line.trim_start().starts_with('>') || line == "-- " {
            out.push_str(line);
            continue;
        }
        if line.trim().is_empty() {
            cap_next = true;
            seen_punct = false;
            out.push_str(line);
            continue;
        }
        for ch in line.chars() {
            if cap_next && ch.is_alphabetic() {
                for up in ch.to_uppercase() {
                    out.push(up);
                }
                cap_next = false;
                seen_punct = false;
            } else {
                out.push(ch);
                if matches!(ch, '.' | '!' | '?') {
                    seen_punct = true;
                } else if seen_punct && ch.is_whitespace() {
                    cap_next = true;
                    seen_punct = false;
                } else if !ch.is_whitespace()
                    && !matches!(ch, '"' | '\'' | ')' | ']')
                {
                    seen_punct = false;
                }
            }
        }
    }
    out
}

pub(super) fn quote_prefix_split(line: &str) -> (&str, &str) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut saw_gt = false;
    while i < bytes.len() {
        if bytes[i] == b'>' {
            saw_gt = true;
            i += 1;
        } else if bytes[i] == b' ' || bytes[i] == b'\t' {
            i += 1;
        } else {
            break;
        }
    }
    if saw_gt {
        (&line[..i], &line[i..])
    } else {
        ("", line)
    }
}

pub(super) fn wrap_one_paragraph(
    prefix: &str,
    body: &str,
    width: usize,
) -> String {
    let eff = width.saturating_sub(prefix.len()).max(16);
    let mut out =
        String::with_capacity(body.len() + prefix.len() + 8);
    let mut col = 0usize;
    for word in body.split_whitespace() {
        let wlen = word.chars().count();
        if col == 0 {
            out.push_str(prefix);
            out.push_str(word);
            col = wlen;
        } else if col + 1 + wlen > eff {
            out.push('\n');
            out.push_str(prefix);
            out.push_str(word);
            col = wlen;
        } else {
            out.push(' ');
            out.push_str(word);
            col += 1 + wlen;
        }
    }
    if out.is_empty() && !prefix.is_empty() {
        out.push_str(prefix.trim_end());
    }
    out
}

pub(super) fn fill_cited_prose(text: &str, width: usize) -> String {
    fn flush_cited(
        pref: &mut Option<String>,
        body: &mut String,
        dst: &mut Vec<String>,
        width: usize,
    ) {
        if let Some(p) = pref.take() {
            dst.push(wrap_one_paragraph(&p, body, width));
            body.clear();
        }
    }

    let mut out: Vec<String> = Vec::new();
    let mut cur_prefix: Option<String> = None;
    let mut cur_body = String::new();

    for line in text.split('\n') {
        if line == "-- " || line.trim().is_empty() {
            flush_cited(
                &mut cur_prefix,
                &mut cur_body,
                &mut out,
                width,
            );
            out.push(line.to_owned());
            continue;
        }
        let (pref, rest) = quote_prefix_split(line);
        if rest.trim().is_empty() {
            flush_cited(
                &mut cur_prefix,
                &mut cur_body,
                &mut out,
                width,
            );
            out.push(line.to_owned());
            continue;
        }
        let norm_pref = if pref.is_empty() {
            String::new()
        } else {
            let depth = pref.bytes().filter(|&b| b == b'>').count();
            format!("{} ", ">".repeat(depth))
        };
        if cur_prefix.as_deref() == Some(norm_pref.as_str()) {
            cur_body.push(' ');
            cur_body.push_str(rest.trim());
        } else {
            flush_cited(
                &mut cur_prefix,
                &mut cur_body,
                &mut out,
                width,
            );
            cur_prefix = Some(norm_pref);
            cur_body.push_str(rest.trim());
        }
    }
    flush_cited(&mut cur_prefix, &mut cur_body, &mut out, width);
    out.join("\n")
}

pub(super) fn fill_long_lines_only(
    text: &str,
    width: usize,
) -> String {
    text.split('\n')
        .map(|line| {
            if line.chars().count() <= width || line == "-- " {
                line.to_owned()
            } else {
                let (pref, rest) = quote_prefix_split(line);
                wrap_one_paragraph(pref, rest, width)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}
