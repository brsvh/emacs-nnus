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

//! Body de-obfuscation and legacy encoding decoders (Caesar, QP,
//! Base64, HZ-GB2312, Morse, and IDNA/Punycode).

use crate::charset::decode_text_bytes;

/// Caesar-rotate ASCII letters by `shift` (`13` = ROT13).
#[must_use]
pub fn caesar_rotate(text: &str, shift: u8) -> String {
    let s = shift % 26;
    if s == 0 {
        return text.to_owned();
    }
    text.chars()
        .map(|c| match c {
            'a'..='z' => {
                let b = (c as u8 - b'a' + s) % 26 + b'a';
                b as char
            }
            'A'..='Z' => {
                let b = (c as u8 - b'A' + s) % 26 + b'A';
                b as char
            }
            other => other,
        })
        .collect()
}

pub(super) fn decode_quoted_printable_body(
    text: &str,
    charset_override: Option<&str>,
) -> String {
    let bytes = text.as_bytes();
    let mut raw = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            if i + 2 < bytes.len()
                && bytes[i + 1] == b'\r'
                && bytes[i + 2] == b'\n'
            {
                i += 3;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < bytes.len()
                && let (Some(hi), Some(lo)) =
                    (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
            {
                raw.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        raw.push(bytes[i]);
        i += 1;
    }
    decode_text_bytes(&raw, charset_override).text
}

pub(super) const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(super) fn is_base64_line(line: &str) -> bool {
    let t = line.trim();
    if t.len() < 16 || !t.len().is_multiple_of(4) {
        return false;
    }
    let bytes = t.as_bytes();
    let mut saw_eq = false;
    let mut eq_count = 0usize;
    for &b in bytes {
        if b == b'=' {
            saw_eq = true;
            eq_count += 1;
            if eq_count > 2 {
                return false;
            }
        } else if saw_eq
            || !(b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
        {
            return false;
        }
    }
    true
}

pub(super) fn decode_base64_bytes(input: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => 64,
            _ => return None,
        };
        vals.push(v);
    }
    if vals.is_empty() || !vals.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((vals.len() / 4) * 3);
    let (chunks, _) = vals.as_chunks::<4>();
    for &[a, b, c, d] in chunks {
        if a == 64 || b == 64 {
            return None;
        }
        out.push((a << 2) | (b >> 4));
        if c != 64 {
            out.push((b << 4) | (c >> 2));
            if d != 64 {
                out.push((c << 6) | d);
            }
        } else if d != 64 {
            return None;
        }
    }
    Some(out)
}

pub(super) fn decode_base64_blocks(
    text: &str,
    charset_override: Option<&str>,
) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        if is_base64_line(lines[i]) {
            let start = i;
            let mut joined = String::new();
            while i < lines.len() && is_base64_line(lines[i]) {
                joined.push_str(lines[i].trim());
                i += 1;
            }
            if let Some(decoded) = decode_base64_bytes(&joined) {
                let dt =
                    decode_text_bytes(&decoded, charset_override);
                out.push(dt.text);
            } else {
                for &line in &lines[start..i] {
                    out.push(line.to_owned());
                }
            }
        } else {
            out.push(lines[i].to_owned());
            i += 1;
        }
    }
    out.join("\n")
}

/// Decode HZ-GB-2312 (`~{...~}`) runs into UTF-8 using GB18030.
#[must_use]
pub fn decode_hz_gb2312(text: &str) -> String {
    if !text.contains("~{") && !text.contains("~~") {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut gb_buf: Vec<u8> = Vec::new();
    let mut in_gb = false;
    let mut i = 0usize;

    let flush_gb = |buf: &mut Vec<u8>, dst: &mut String| {
        if !buf.is_empty() {
            let (cow, _, _) = encoding_rs::GB18030.decode(buf);
            dst.push_str(&cow);
            buf.clear();
        }
    };

    while i < bytes.len() {
        if !in_gb {
            if bytes[i] == b'~' && i + 1 < bytes.len() {
                match bytes[i + 1] {
                    b'{' => {
                        in_gb = true;
                        i += 2;
                        continue;
                    }
                    b'~' => {
                        out.push('~');
                        i += 2;
                        continue;
                    }
                    b'\n' => {
                        i += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            if let Some(ch) = text[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                i += 1;
            }
        } else if bytes[i] == b'~'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'}'
        {
            flush_gb(&mut gb_buf, &mut out);
            in_gb = false;
            i += 2;
        } else if bytes[i] == b'\n' || bytes[i] == b'\r' {
            flush_gb(&mut gb_buf, &mut out);
            out.push(bytes[i] as char);
            i += 1;
        } else if i + 1 < bytes.len()
            && (0x21..=0x7e).contains(&bytes[i])
            && (0x21..=0x7e).contains(&bytes[i + 1])
        {
            gb_buf.push(bytes[i] | 0x80);
            gb_buf.push(bytes[i + 1] | 0x80);
            i += 2;
        } else {
            flush_gb(&mut gb_buf, &mut out);
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    flush_gb(&mut gb_buf, &mut out);
    out
}

pub(super) fn morse_char(code: &str) -> Option<char> {
    Some(match code {
        ".-" => 'a',
        "-..." => 'b',
        "-.-." => 'c',
        "-.." => 'd',
        "." => 'e',
        "..-." => 'f',
        "--." => 'g',
        "...." => 'h',
        ".." => 'i',
        ".---" => 'j',
        "-.-" => 'k',
        ".-.." => 'l',
        "--" => 'm',
        "-." => 'n',
        "---" => 'o',
        ".--." => 'p',
        "--.-" => 'q',
        ".-." => 'r',
        "..." => 's',
        "-" => 't',
        "..-" => 'u',
        "...-" => 'v',
        ".--" => 'w',
        "-..-" => 'x',
        "-.--" => 'y',
        "--.." => 'z',
        "-----" => '0',
        ".----" => '1',
        "..---" => '2',
        "...--" => '3',
        "....-" => '4',
        "....." => '5',
        "-...." => '6',
        "--..." => '7',
        "---.." => '8',
        "----." => '9',
        ".-.-.-" => '.',
        "--..--" => ',',
        "..--.." => '?',
        "-.-.--" => '!',
        "-..-." => '/',
        "-....-" => '-',
        _ => return None,
    })
}

pub(super) fn decode_morse_body(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let morse_tokens = tokens
            .iter()
            .filter(|t| **t == "/" || morse_char(t).is_some())
            .count();
        if tokens.len() >= 2 && morse_tokens == tokens.len() {
            let mut decoded = String::new();
            for tok in tokens {
                if tok == "/" {
                    decoded.push(' ');
                } else if let Some(ch) = morse_char(tok) {
                    decoded.push(ch);
                }
            }
            out.push_str(&decoded);
        } else {
            // Support slash-delimited Morse letters inside words.
            let mut cur = String::new();
            let mut replaced = false;
            for word in line.split(' ') {
                if !cur.is_empty() {
                    cur.push(' ');
                }
                let parts: Vec<&str> = word.split('/').collect();
                if parts.len() >= 2
                    && parts.iter().all(|p| {
                        p.is_empty() || morse_char(p).is_some()
                    })
                {
                    replaced = true;
                    for p in parts {
                        if let Some(ch) = morse_char(p) {
                            cur.push(ch);
                        }
                    }
                } else {
                    cur.push_str(word);
                }
            }
            if replaced {
                out.push_str(&cur);
            } else {
                out.push_str(line);
            }
        }
    }
    out
}

/// Decode RFC 3492 Punycode label (`xn--...`) into Unicode.
pub(super) fn decode_punycode_label(label: &str) -> Option<String> {
    let encoded = label
        .strip_prefix("xn--")
        .or_else(|| label.strip_prefix("XN--"))?;
    if encoded.is_empty() || !encoded.is_ascii() {
        return None;
    }

    let mut output: Vec<u32> = Vec::new();
    let idx = if let Some(delim) = encoded.rfind('-') {
        for b in encoded[..delim].bytes() {
            output.push(u32::from(b));
        }
        delim + 1
    } else {
        0
    };

    let bytes = encoded.as_bytes();
    let mut n: u32 = 128;
    let mut i: u32 = 0;
    let mut bias: u32 = 72;
    let mut pos = idx;

    while pos < bytes.len() {
        let oldi = i;
        let mut w: u32 = 1;
        let mut k: u32 = 36;
        loop {
            if pos >= bytes.len() {
                return None;
            }
            let digit = match bytes[pos] {
                b'a'..=b'z' => u32::from(bytes[pos] - b'a'),
                b'A'..=b'Z' => u32::from(bytes[pos] - b'A'),
                b'0'..=b'9' => u32::from(bytes[pos] - b'0') + 26,
                _ => return None,
            };
            pos += 1;
            i = i.checked_add(digit.checked_mul(w)?)?;
            let t = if k <= bias {
                1
            } else if k >= bias + 26 {
                26
            } else {
                k - bias
            };
            if digit < t {
                break;
            }
            w = w.checked_mul(36 - t)?;
            k = k.checked_add(36)?;
        }
        let out_len = u32::try_from(output.len()).ok()? + 1;
        bias = adapt_punycode_bias(i - oldi, out_len, oldi == 0);
        n = n.checked_add(i / out_len)?;
        i %= out_len;
        char::from_u32(n)?;
        output.insert(i as usize, n);
        i += 1;
    }

    output.into_iter().map(char::from_u32).collect()
}

pub(super) const fn adapt_punycode_bias(
    mut delta: u32,
    numpoints: u32,
    first_time: bool,
) -> u32 {
    delta = if first_time { delta / 700 } else { delta / 2 };
    delta += delta / numpoints;
    let mut k = 0;
    while delta > 455 {
        delta /= 35;
        k += 36;
    }
    k + (36 * delta) / (delta + 38)
}

/// Decode all `xn--...` IDNA Punycode domain labels in `text`.
#[must_use]
pub fn decode_idna_in_text(text: &str) -> String {
    if !text.contains("xn--") && !text.contains("XN--") {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let is_prefix = i + 4 <= bytes.len()
            && bytes[i..i + 4].eq_ignore_ascii_case(b"xn--")
            && (i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'-'));
        if is_prefix {
            let mut end = i + 4;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric()
                    || bytes[end] == b'-')
            {
                end += 1;
            }
            if let Some(decoded) =
                decode_punycode_label(&text[i..end])
            {
                out.push_str(&decoded);
                i = end;
                continue;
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

// -------------------------------------------------------------------
// Structural cleanup & Outlook deuglify
// -------------------------------------------------------------------
