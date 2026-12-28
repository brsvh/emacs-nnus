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

//! Pure-Rust RFC 4648 base64 and RFC 3501 Modified UTF-7 base64
//! helpers.

use zeroize::Zeroizing;

const STD_TABLE: &[u8] = concat!(
    "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
    "abcdefghijklmnopqrstuvwxyz0123456789+/"
)
.as_bytes();

const MUTF7_TABLE: &[u8] = concat!(
    "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
    "abcdefghijklmnopqrstuvwxyz0123456789+,"
)
.as_bytes();

/// Encode `input` as standard RFC 4648 base64 inside a [`Zeroizing`]
/// string (used for `AUTHENTICATE PLAIN` and `XOAUTH2` payloads).
pub(crate) fn encode_std_zeroizing(
    input: &[u8],
) -> Zeroizing<String> {
    let mut out = Zeroizing::new(String::with_capacity(
        input.len().div_ceil(3) * 4,
    ));
    encode_with_table(input, STD_TABLE, true, &mut out);
    out
}

/// Encode `input` using RFC 3501 Modified UTF-7 base64 (`,` instead
/// of `/`, no `=` padding).
pub(crate) fn encode_mutf7(input: &[u8], dst: &mut String) {
    encode_with_table(input, MUTF7_TABLE, false, dst);
}

/// Decode RFC 3501 Modified UTF-7 base64 (no `=` padding) into raw
/// UTF-16BE bytes.
pub(crate) fn decode_mutf7(input: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity((input.len() * 3) / 4);
    let mut buf = 0u32;
    let mut bits = 0u8;
    for &b in input {
        let val = decode_mutf7_byte(b)?;
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Some(out)
}

fn decode_mutf7_byte(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b',' => Some(63),
        _ => None,
    }
}

fn encode_with_table(
    input: &[u8],
    table: &[u8],
    pad: bool,
    out: &mut String,
) {
    let mut i = 0usize;
    while i < input.len() {
        let b0 = u32::from(input[i]);
        let b1 = if i + 1 < input.len() {
            u32::from(input[i + 1])
        } else {
            0
        };
        let b2 = if i + 2 < input.len() {
            u32::from(input[i + 2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(table[((triple >> 18) & 0x3f) as usize] as char);
        out.push(table[((triple >> 12) & 0x3f) as usize] as char);
        if i + 1 < input.len() {
            out.push(table[((triple >> 6) & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(table[(triple & 0x3f) as usize] as char);
        } else if pad {
            out.push('=');
        }
        i += 3;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn std_base64_matches_rfc4648_vectors() {
        assert_eq!(encode_std_zeroizing(b"").as_str(), "");
        assert_eq!(encode_std_zeroizing(b"f").as_str(), "Zg==");
        assert_eq!(encode_std_zeroizing(b"fo").as_str(), "Zm8=");
        assert_eq!(encode_std_zeroizing(b"foo").as_str(), "Zm9v");
        assert_eq!(
            encode_std_zeroizing(b"\0alice\0secret").as_str(),
            "AGFsaWNlAHNlY3JldA=="
        );
    }
}
