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

//! RFC 3501 §5.1.3 Modified UTF-7 mailbox name codec and safe IMAP
//! string quoting.

use super::base64::{decode_mutf7, encode_mutf7};
use crate::ImapError;

/// Encode a UTF-8 mailbox name into RFC 3501 §5.1.3 Modified UTF-7.
#[must_use]
pub fn encode_modified_utf7(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut non_ascii: Vec<u8> = Vec::new();

    for ch in name.chars() {
        let code = ch as u32;
        if (0x20..=0x7e).contains(&code) {
            flush_non_ascii(&mut non_ascii, &mut out);
            if ch == '&' {
                out.push_str("&-");
            } else {
                out.push(ch);
            }
        } else {
            let mut units = [0u16; 2];
            for u in ch.encode_utf16(&mut units) {
                non_ascii.extend_from_slice(&u.to_be_bytes());
            }
        }
    }
    flush_non_ascii(&mut non_ascii, &mut out);
    out
}

fn flush_non_ascii(buf: &mut Vec<u8>, out: &mut String) {
    if buf.is_empty() {
        return;
    }
    out.push('&');
    encode_mutf7(buf, out);
    out.push('-');
    buf.clear();
}

/// Decode an RFC 3501 §5.1.3 Modified UTF-7 mailbox name into UTF-8.
///
/// Malformed shift sequences are preserved verbatim rather than
/// failing so unusual server mailbox names remain accessible.
#[must_use]
pub fn decode_modified_utf7(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_owned();
    }
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] != b'&' {
            let ch = raw[i..].chars().next().unwrap_or('\u{FFFD}');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        let Some(rel_end) =
            bytes[i + 1..].iter().position(|&b| b == b'-')
        else {
            out.push_str(&raw[i..]);
            break;
        };
        let end = i + 1 + rel_end;
        if rel_end == 0 {
            out.push('&');
        } else if let Some(utf16_bytes) =
            decode_mutf7(&bytes[i + 1..end])
            && utf16_bytes.len().is_multiple_of(2)
        {
            let units: Vec<u16> = utf16_bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes(*c))
                .collect();
            let decoded: String = char::decode_utf16(units)
                .map(|r| r.unwrap_or('\u{FFFD}'))
                .collect();
            out.push_str(&decoded);
        } else {
            out.push_str(&raw[i..=end]);
        }
        i = end + 1;
    }
    out
}

/// Encode an IMAP quoted-string argument, rejecting CR, LF, and NUL
/// bytes to prevent wire-protocol injection.
///
/// # Errors
///
/// Returns [`ImapError::MalformedCommand`] if `raw` contains CR, LF,
/// or NUL bytes.
pub(crate) fn format_quoted_arg(
    raw: &str,
) -> Result<String, ImapError> {
    if raw.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
        return Err(ImapError::MalformedCommand(
            "argument contains forbidden CR/LF/NUL byte".to_owned(),
        ));
    }
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('"');
    for ch in raw.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('"');
    Ok(out)
}

/// Encode a UTF-8 mailbox name as an IMAP command argument (Modified
/// UTF-7 unless `utf8_enabled` is true).
///
/// # Errors
///
/// Returns [`ImapError::MalformedCommand`] if `name` is empty or
/// contains control CR/LF/NUL bytes.
pub(crate) fn encode_mailbox_arg(
    name: &str,
    utf8_enabled: bool,
) -> Result<String, ImapError> {
    if name.is_empty() {
        return Err(ImapError::MalformedCommand(
            "mailbox name must not be empty".to_owned(),
        ));
    }
    if utf8_enabled {
        format_quoted_arg(name)
    } else {
        let mutf7 = encode_modified_utf7(name);
        format_quoted_arg(&mutf7)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modified_utf7_roundtrips_rfc_examples_and_cjk() {
        assert_eq!(
            encode_modified_utf7("~peter/mail/日本語/台北"),
            "~peter/mail/&ZeVnLIqe-/&U,BTFw-"
        );
        assert_eq!(
            decode_modified_utf7("~peter/mail/&ZeVnLIqe-/&U,BTFw-"),
            "~peter/mail/日本語/台北"
        );
        assert_eq!(encode_modified_utf7("R&D"), "R&-D");
        assert_eq!(decode_modified_utf7("R&-D"), "R&D");
        assert_eq!(
            decode_modified_utf7(&encode_modified_utf7(
                "收件箱/工作"
            )),
            "收件箱/工作"
        );
    }

    #[test]
    fn format_quoted_arg_rejects_crlf_and_escapes_quotes() {
        assert!(format_quoted_arg("INBOX\r\nLOGOUT").is_err());
        assert_eq!(
            format_quoted_arg("a\"b\\c").ok().as_deref(),
            Some("\"a\\\"b\\\\c\"")
        );
    }
}
