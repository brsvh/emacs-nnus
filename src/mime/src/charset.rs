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

//! Tolerant charset label cleaning and UTF-8 + LF decoding.

use encoding_rs::{Encoding, UTF_8, WINDOWS_1252};

/// Result of decoding raw text bytes into normalized UTF-8 + LF.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedText {
    /// Decoded UTF-8 text with `\r\n` and bare `\r` normalized to
    /// `\n`.
    pub text: String,
    /// Original (or detected fallback) charset label, if any.
    pub charset_orig: Option<String>,
    /// True when the source declared a non-UTF-8/ASCII charset or
    /// contained invalid UTF-8 byte sequences.
    pub non_utf8: bool,
}

/// Normalize real-world malformed charset labels seen in Usenet and
/// email archives (such as `3dutf-8`, `utf-8stipulation`, `ibm437`,
/// or `ks_c_5601-1987`) into a canonical lookup key.
#[must_use]
pub fn normalize_charset_label(raw: &str) -> String {
    let mut s = raw
        .trim()
        .trim_matches(|c: char| {
            c == '"' || c == '\'' || c == ';' || c == ','
        })
        .to_ascii_lowercase();

    // Strip residual quoted-printable `=3d` / `3d` prefix artifacts
    // (e.g. `charset=3Dutf-8` parsed without QP decoding).
    if let Some(rest) = s.strip_prefix("=3d") {
        s = rest.trim_start_matches(['"', '\'']).to_owned();
    } else if let Some(rest) = s.strip_prefix("3d")
        && (rest.starts_with("utf")
            || rest.starts_with("iso")
            || rest.starts_with("us-ascii")
            || rest.starts_with("windows")
            || rest.starts_with("gb")
            || rest.starts_with("koi"))
    {
        s = rest.to_owned();
    }

    // Handle trailing junk glued onto `utf-8` (e.g.
    // `utf-8stipulation` observed in real gmane corpus).
    if s.starts_with("utf-8") && s.len() > 5 {
        return "utf-8".to_owned();
    }
    if s.starts_with("utf8") {
        return "utf-8".to_owned();
    }

    // Strip RFC 2231 language suffix (`utf-8*en`).
    if let Some((head, _)) = s.split_once('*') {
        s = head.to_owned();
    }

    // Normalize common legacy aliases not directly recognized by
    // WHATWG `encoding_rs::Encoding::for_label`.
    match s.as_str() {
        "ascii" | "us-ascii" | "ansi_x3.4-1968" | "iso646-us"
        | "646" => "us-ascii".to_owned(),
        "latin1" | "latin-1" | "iso8859-1" | "iso_8859-1" => {
            "iso-8859-1".to_owned()
        }
        "latin9" | "iso8859-15" | "iso_8859-15" => {
            "iso-8859-15".to_owned()
        }
        "tis620" | "tis-620" | "iso-8859-11" => {
            "windows-874".to_owned()
        }
        "ks_c_5601-1987" | "ksc5601" | "ks_c_5601" => {
            "euc-kr".to_owned()
        }
        "gb2312" | "gb_2312-80" | "x-gbk" => "gbk".to_owned(),
        "cp437" | "ibm437" | "437" | "unknown-8bit" | "x-unknown" => {
            "windows-1252".to_owned()
        }
        _ => s,
    }
}

/// Return true if a canonical charset label represents UTF-8 or
/// pure 7-bit US-ASCII.
#[must_use]
pub fn is_utf8_or_ascii_label(norm: &str) -> bool {
    matches!(norm, "utf-8" | "utf8" | "us-ascii" | "ascii")
}

/// Normalize `\r\n` and bare `\r` line endings into `\n`.
#[must_use]
pub fn normalize_lf(input: &str) -> String {
    if !input.as_bytes().contains(&b'\r') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                let _ = chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

/// Decode arbitrary message bytes into valid UTF-8 with LF newlines.
///
/// Never panics on malformed charset names or raw 8-bit invalid
/// UTF-8 sequences.  Honors UTF-8 / UTF-16 BOMs and strips leading
/// BOM codepoints.
#[must_use]
pub fn decode_text_bytes(
    bytes: &[u8],
    declared_charset: Option<&str>,
) -> DecodedText {
    let orig = declared_charset
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let Some(ref raw_label) = orig else {
        // No charset declared: try UTF-8 first, then UTF-16 BOM,
        // then fall back to windows-1252 for bare 8-bit legacy text.
        if let Ok(s) = std::str::from_utf8(bytes) {
            let trimmed = s.strip_prefix('\u{FEFF}').unwrap_or(s);
            return DecodedText {
                text: normalize_lf(trimmed),
                charset_orig: None,
                non_utf8: false,
            };
        }
        if let Some((bom_enc, bom_len)) = Encoding::for_bom(bytes) {
            let (enc, label) = if bom_enc == UTF_8 {
                (WINDOWS_1252, "windows-1252")
            } else {
                (bom_enc, bom_enc.name())
            };
            let (cow, _) =
                enc.decode_without_bom_handling(&bytes[bom_len..]);
            return DecodedText {
                text: normalize_lf(&cow),
                charset_orig: Some(label.to_owned()),
                non_utf8: true,
            };
        }
        let (cow, _) =
            WINDOWS_1252.decode_without_bom_handling(bytes);
        return DecodedText {
            text: normalize_lf(&cow),
            charset_orig: Some("windows-1252".to_owned()),
            non_utf8: true,
        };
    };

    let norm = normalize_charset_label(raw_label);
    let declared_non_utf8 = !is_utf8_or_ascii_label(&norm);

    if !declared_non_utf8 {
        if let Ok(s) = std::str::from_utf8(bytes) {
            let trimmed = s.strip_prefix('\u{FEFF}').unwrap_or(s);
            return DecodedText {
                text: normalize_lf(trimmed),
                charset_orig: orig,
                non_utf8: false,
            };
        }
        if let Some((bom_enc, bom_len)) = Encoding::for_bom(bytes) {
            let enc = if bom_enc == UTF_8 {
                WINDOWS_1252
            } else {
                bom_enc
            };
            let (cow, _) =
                enc.decode_without_bom_handling(&bytes[bom_len..]);
            return DecodedText {
                text: normalize_lf(&cow),
                charset_orig: orig,
                non_utf8: true,
            };
        }
        // Declared UTF-8/ASCII but actually contains invalid 8-bit
        // bytes: decode losslessly via windows-1252 and flag
        // `non_utf8`.
        let (cow, _) =
            WINDOWS_1252.decode_without_bom_handling(bytes);
        return DecodedText {
            text: normalize_lf(&cow),
            charset_orig: orig,
            non_utf8: true,
        };
    }

    if let Some(enc) = Encoding::for_label(norm.as_bytes()) {
        // Use BOM-aware `Encoding::decode` so `charset=utf-16` with
        // a big-endian BOM (`FE FF`) decodes as UTF-16BE without
        // leaving a leading U+FEFF.
        let (cow, _used, had_errors) = enc.decode(bytes);
        let non_utf8 = declared_non_utf8 || had_errors;
        return DecodedText {
            text: normalize_lf(&cow),
            charset_orig: orig,
            non_utf8,
        };
    }

    // Unknown label: try UTF-8, otherwise BOM or windows-1252.
    if let Ok(s) = std::str::from_utf8(bytes) {
        let trimmed = s.strip_prefix('\u{FEFF}').unwrap_or(s);
        return DecodedText {
            text: normalize_lf(trimmed),
            charset_orig: orig,
            non_utf8: true,
        };
    }
    if let Some((bom_enc, bom_len)) = Encoding::for_bom(bytes) {
        let enc = if bom_enc == UTF_8 {
            WINDOWS_1252
        } else {
            bom_enc
        };
        let (cow, _) =
            enc.decode_without_bom_handling(&bytes[bom_len..]);
        return DecodedText {
            text: normalize_lf(&cow),
            charset_orig: orig,
            non_utf8: true,
        };
    }
    let (cow, _) = WINDOWS_1252.decode_without_bom_handling(bytes);
    DecodedText {
        text: normalize_lf(&cow),
        charset_orig: orig,
        non_utf8: true,
    }
}

/// Decode RFC 2047 encoded-words (`=?charset?B|Q?text?=`) in a header
/// value into UTF-8.
///
/// Takes ownership of `raw` so plain headers without `"=?"` return
/// immediately with zero allocation.  Follows RFC 2047 §6.2 by
/// collapsing linear whitespace between adjacent valid encoded-words,
/// handles RFC 2231 language tags (`charset*lang`), and preserves
/// malformed sequences verbatim without panicking.
#[must_use]
pub fn decode_rfc2047_header(raw: String) -> String {
    if !raw.contains("=?") {
        return raw;
    }
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut prev_encoded = false;
    let mut pending_ws: Option<(usize, usize)> = None;

    while i < len {
        if bytes[i] == b'='
            && i + 1 < len
            && bytes[i + 1] == b'?'
            && let Some((decoded, next_idx)) =
                try_decode_rfc2047_word(&raw, i)
        {
            if !prev_encoded
                && let Some((ws_start, ws_end)) = pending_ws.take()
            {
                out.push_str(&raw[ws_start..ws_end]);
            } else {
                pending_ws = None;
            }
            out.push_str(&decoded);
            prev_encoded = true;
            i = next_idx;
            continue;
        }

        if prev_encoded && (bytes[i] == b' ' || bytes[i] == b'\t') {
            let ws_start = i;
            while i < len && (bytes[i] == b' ' || bytes[i] == b'\t') {
                i += 1;
            }
            pending_ws = Some((ws_start, i));
            continue;
        }

        if let Some((ws_start, ws_end)) = pending_ws.take() {
            out.push_str(&raw[ws_start..ws_end]);
        }
        prev_encoded = false;
        let ch = raw[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }

    if let Some((ws_start, ws_end)) = pending_ws {
        out.push_str(&raw[ws_start..ws_end]);
    }
    out
}

fn try_decode_rfc2047_word(
    raw: &str,
    start: usize,
) -> Option<(String, usize)> {
    let rest = raw.get(start + 2..)?;
    let q1 = rest.find('?')?;
    if q1 == 0 {
        return None;
    }
    let charset = &rest[..q1];
    if charset.bytes().any(|b| b <= 0x20 || b == 0x7f || b == b'?') {
        return None;
    }
    let after_q1 = rest.get(q1 + 1..)?;
    let enc_byte = *after_q1.as_bytes().first()?;
    if after_q1.as_bytes().get(1) != Some(&b'?') {
        return None;
    }
    let after_q2 = after_q1.get(2..)?;
    let end_rel = after_q2.find("?=")?;
    let payload = &after_q2[..end_rel];
    if payload.bytes().any(|b| b <= 0x20 || b == b'?') {
        return None;
    }
    let decoded_bytes = match enc_byte.to_ascii_uppercase() {
        b'B' => decode_b64_bytes(payload.as_bytes())?,
        b'Q' => decode_q_bytes(payload.as_bytes()),
        _ => return None,
    };
    let decoded = decode_text_bytes(&decoded_bytes, Some(charset));
    let consumed = 2 + q1 + 1 + 2 + end_rel + 2;
    Some((decoded.text, start + consumed))
}

fn decode_q_bytes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        match input[i] {
            b'_' => {
                out.push(b' ');
                i += 1;
            }
            b'=' if i + 2 < input.len() => {
                if let (Some(hi), Some(lo)) =
                    (hex_val(input[i + 1]), hex_val(input[i + 2]))
                {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(b'=');
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'A'..=b'F' => Some(b - b'A' + 10),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

fn decode_b64_bytes(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut acc = 0u32;
    let mut bits = 0u8;
    let mut saw_pad = false;
    for &b in input {
        if b == b'=' {
            saw_pad = true;
            continue;
        }
        if saw_pad {
            return None;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((acc >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_malformed_real_corpus_charsets() {
        assert_eq!(normalize_charset_label("3dutf-8"), "utf-8");
        assert_eq!(normalize_charset_label("=3DUTF-8"), "utf-8");
        assert_eq!(
            normalize_charset_label("utf-8stipulation"),
            "utf-8"
        );
        assert_eq!(
            normalize_charset_label("ks_c_5601-1987"),
            "euc-kr"
        );
        assert_eq!(normalize_charset_label("gb2312"), "gbk");
        assert_eq!(normalize_charset_label("tis-620"), "windows-874");
        assert_eq!(normalize_charset_label("ibm437"), "windows-1252");
    }

    #[test]
    fn decodes_gb2312_and_bare_8bit_cleanly() {
        // "中文" in GBK/GB2312: D6 D0 CE C4
        let gbk = [0xD6u8, 0xD0, 0xCE, 0xC4, b'\r', b'\n'];
        let res = decode_text_bytes(&gbk, Some("gb2312"));
        assert_eq!(res.text, "中文\n");
        assert!(res.non_utf8);

        // Bare Latin-1 "café" without charset header.
        let latin = b"caf\xe9\r\n";
        let res2 = decode_text_bytes(latin, None);
        assert_eq!(res2.text, "café\n");
        assert!(res2.non_utf8);

        // UTF-16BE BOM under generic `charset=utf-16`.
        let utf16be = [
            0xFEu8, 0xFF, 0x00, b'H', 0x00, b'i', 0x00, b'\r', 0x00,
            b'\n',
        ];
        let res3 = decode_text_bytes(&utf16be, Some("utf-16"));
        assert_eq!(res3.text, "Hi\n");
        assert!(res3.non_utf8);

        // Leading UTF-8 BOM stripped cleanly.
        let utf8_bom = b"\xEF\xBB\xBFHello\r\n";
        let res4 = decode_text_bytes(utf8_bom, Some("utf-8"));
        assert_eq!(res4.text, "Hello\n");
        assert!(!res4.non_utf8);

        // UTF-8 BOM followed by invalid UTF-8 bytes must strip BOM,
        // fall back to windows-1252, and flag `non_utf8 = true`.
        let utf8_bom_bad = b"\xEF\xBB\xBFcaf\xe9\r\n";
        let res5 = decode_text_bytes(utf8_bom_bad, None);
        assert_eq!(res5.text, "café\n");
        assert!(res5.non_utf8);
    }

    #[test]
    fn decodes_rfc2047_headers_and_preserves_malformed() {
        assert_eq!(
            decode_rfc2047_header("Plain ASCII Subject".to_owned()),
            "Plain ASCII Subject"
        );
        // Adjacent UTF-8 B + Q encoded words collapse separating LWS.
        let subj = concat!(
            "=?UTF-8?B?5rWL6K+V5Li76aKY?= ",
            "=?UTF-8?Q?_caf=C3=A9?="
        );
        assert_eq!(
            decode_rfc2047_header(subj.to_owned()),
            "测试主题 café"
        );
        // Preserve space between encoded-word and literal address.
        let from = "=?UTF-8?B?5byg5LiJ?= <zhang@example.test>";
        assert_eq!(
            decode_rfc2047_header(from.to_owned()),
            "张三 <zhang@example.test>"
        );
        // RFC 2231 language tag and legacy GB2312 charset.
        let gbk_word = "Re: =?gb2312*zh?Q?=D6=D0=CE=C4?=";
        assert_eq!(
            decode_rfc2047_header(gbk_word.to_owned()),
            "Re: 中文"
        );
        // Malformed encoded-word falls back verbatim without panic.
        let bad = "Keep =?UTF-8?X?oops?= and =?UTF-8?B?***?=";
        assert_eq!(decode_rfc2047_header(bad.to_owned()), bad);
    }
}
