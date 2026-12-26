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

//! Normalization, `XXH3-64` hashing, and RFC 2822 date parsing.

use std::collections::HashSet;

use xxhash_rust::xxh3::xxh3_64;

/// Normalize a raw `Message-ID` by trimming whitespace and enclosing
/// angle brackets.
#[must_use]
pub fn normalize_mid(raw: &str) -> &str {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .map_or(trimmed, str::trim)
}

/// Compute signed 64-bit `XXH3-64` of a normalized `Message-ID` for
/// SQLite `INTEGER` indexing.
#[must_use]
pub fn mid_hash(normalized_mid: &str) -> i64 {
    xxh3_64(normalized_mid.as_bytes()) as i64
}

/// Parsed `References` header tokens with malformed-token detection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedRefs {
    /// Ordered, deduplicated, self-stripped normalized `Message-ID`s.
    pub mids: Vec<String>,
    /// Packed little-endian `u64` `mid_h` BLOB (`None` if empty).
    pub blob: Option<Vec<u8>>,
    /// True if any whitespace-separated token in the raw header was
    /// not a well-formed `<local@domain>` `Message-ID`.
    pub malformed: bool,
}

fn is_valid_mid_token(tok: &str) -> bool {
    let Some(inner) =
        tok.strip_prefix('<').and_then(|s| s.strip_suffix('>'))
    else {
        return false;
    };
    let Some((local, domain)) = inner.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !inner.bytes().any(|b| {
            b == b'<' || b == b'>' || b.is_ascii_whitespace()
        })
}

fn strip_reply_prefix(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    let bytes = trimmed.as_bytes();
    let prefixes: [&[u8]; 7] =
        [b"antw", b"fwd", b"odp", b"re", b"aw", b"sv", b"vs"];
    for pfx in prefixes {
        if bytes.len() <= pfx.len() {
            continue;
        }
        if !bytes[..pfx.len()].eq_ignore_ascii_case(pfx) {
            continue;
        }
        let mut idx = pfx.len();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx < bytes.len() && bytes[idx] == b'[' {
            let start = idx + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > start && j < bytes.len() && bytes[j] == b']' {
                idx = j + 1;
            }
        } else if idx < bytes.len() && bytes[idx] == b'^' {
            let start = idx + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > start {
                idx = j;
            }
        }
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx < bytes.len() && bytes[idx] == b':' {
            return Some(trimmed[idx + 1..].trim_start());
        }
    }
    None
}

/// Return true if `raw_subject` starts with a standard reply prefix
/// matching §4.2 (`^(Re|AW|SV|Antw|Odp|VS)(\[\d+\]|\^\d+)?:`).
#[must_use]
pub fn is_reply_subject(raw_subject: &str) -> bool {
    let trimmed = raw_subject.trim_start();
    let bytes = trimmed.as_bytes();
    let prefixes: [&[u8]; 6] =
        [b"antw", b"odp", b"re", b"aw", b"sv", b"vs"];
    for pfx in prefixes {
        if bytes.len() <= pfx.len() {
            continue;
        }
        if !bytes[..pfx.len()].eq_ignore_ascii_case(pfx) {
            continue;
        }
        let mut idx = pfx.len();
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx < bytes.len() && bytes[idx] == b'[' {
            let start = idx + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > start && j < bytes.len() && bytes[j] == b']' {
                idx = j + 1;
            }
        } else if idx < bytes.len() && bytes[idx] == b'^' {
            let start = idx + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > start {
                idx = j;
            }
        }
        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
            idx += 1;
        }
        if idx < bytes.len() && bytes[idx] == b':' {
            return true;
        }
    }
    false
}

/// Normalize a subject line for bounded subject-fallback threading:
/// strips leading `Re:`/`AW:`/`SV:`/`Antw:`/`Odp:`/`VS:`/`Fwd:`
/// prefixes and collapses spaces.
#[must_use]
pub fn normalize_subject(raw: &str) -> String {
    let mut s = raw.trim();
    while let Some(rest) = strip_reply_prefix(s) {
        s = rest;
    }
    let mut out = String::with_capacity(s.len());
    let mut prev_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !prev_ws && !out.is_empty() {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch.to_ascii_lowercase());
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Compute signed `XXH3-64` of a normalized subject line.
#[must_use]
pub fn subj_hash(raw_subject: &str) -> Option<i64> {
    let norm = normalize_subject(raw_subject);
    if norm.is_empty() {
        None
    } else {
        Some(xxh3_64(norm.as_bytes()) as i64)
    }
}

/// Extract valid `<[^<>\s]+>` tokens from `References` (deduplicated,
/// self-reference stripped, oldest to newest) along with their packed
/// little-endian `mid_h` BLOB and `malformed` flag.
#[must_use]
pub fn parse_refs_tokens(
    raw_refs: &str,
    self_mid_h: i64,
) -> ParsedRefs {
    let trimmed = raw_refs.trim();
    if trimmed.is_empty() {
        return ParsedRefs::default();
    }

    let malformed =
        trimmed.split_whitespace().any(|t| !is_valid_mid_token(t));

    let mut seen = HashSet::new();
    let mut mids = Vec::new();
    let mut out = Vec::new();

    let bytes = trimmed.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'<' {
            let mut j = i + 1;
            while j < bytes.len()
                && bytes[j] != b'>'
                && bytes[j] != b'<'
                && !bytes[j].is_ascii_whitespace()
            {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'>' && j > i + 1 {
                let norm = &trimmed[i + 1..j];
                let h = mid_hash(norm);
                if h != self_mid_h && seen.insert(h) {
                    mids.push(norm.to_owned());
                    out.extend_from_slice(&(h as u64).to_le_bytes());
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }

    ParsedRefs {
        mids,
        blob: if out.is_empty() { None } else { Some(out) },
        malformed,
    }
}

/// Encode `References` header tokens into a packed little-endian
/// `u64` `mid_h` BLOB (deduplicated, self-reference stripped, oldest
/// to newest).  Returns `None` when no valid parent references exist.
#[must_use]
pub fn encode_refs_blob(
    raw_refs: &str,
    self_mid_h: i64,
) -> Option<Vec<u8>> {
    parse_refs_tokens(raw_refs, self_mid_h).blob
}

/// Fast best-effort parser for RFC 2822 / RFC 5322 `Date` strings
/// returning UTC Unix seconds.
#[must_use]
pub fn parse_rfc2822_timestamp(raw: &str) -> Option<i64> {
    let mut s = raw.trim();
    if let Some((_, rest)) = s.split_once(',') {
        s = rest.trim_start();
    }
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month: i64 = parse_month(parts[1])?;
    let mut year: i64 = parts[2].parse().ok()?;
    if year < 100 {
        year += if year >= 70 { 1900 } else { 2000 };
    }
    if !(1..=31).contains(&day) || !(1900..=9999).contains(&year) {
        return None;
    }

    let mut hms = parts[3].split(':');
    let hour: i64 = hms.next()?.parse().ok()?;
    let min: i64 = hms.next()?.parse().ok()?;
    let sec: i64 =
        hms.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    if !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }

    let tz_offset = parts.get(4).map_or(0, |t| parse_tz(t));
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset)
}

fn parse_month(s: &str) -> Option<i64> {
    let prefix = s.get(0..3)?.to_ascii_lowercase();
    match prefix.as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn parse_tz(tok: &str) -> i64 {
    let bytes = tok.as_bytes();
    if bytes.len() >= 5 && (bytes[0] == b'+' || bytes[0] == b'-') {
        let sign = if bytes[0] == b'-' { -1 } else { 1 };
        let hh = tok.get(1..3).and_then(|s| s.parse::<i64>().ok());
        let mm = tok.get(3..5).and_then(|s| s.parse::<i64>().ok());
        if let (Some(h), Some(m)) = (hh, mm) {
            return sign * (h * 3600 + m * 60);
        }
    }
    match tok.to_ascii_uppercase().as_str() {
        "UTC" | "GMT" | "UT" | "Z" => 0,
        "EST" => -5 * 3600,
        "EDT" => -4 * 3600,
        "CST" => -6 * 3600,
        "CDT" => -5 * 3600,
        "MST" => -7 * 3600,
        "MDT" => -6 * 3600,
        "PST" => -8 * 3600,
        "PDT" => -7 * 3600,
        "CET" => 3600,
        "CEST" => 2 * 3600,
        _ => 0,
    }
}

// Howard Hinnant's civil-to-days algorithm (1970-01-01 = 0).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * m + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_nntp_rfc2822_dates() {
        assert_eq!(
            parse_rfc2822_timestamp("Wed, 6 Feb 2002 15:08:25 -0800"),
            Some(1_013_036_905)
        );
        assert_eq!(
            parse_rfc2822_timestamp("07 Feb 2002 00:25:16 +0100"),
            Some(1_013_037_916)
        );
        assert_eq!(
            parse_rfc2822_timestamp("Mon, 12 Jan 1998 10:00:00 CST"),
            parse_rfc2822_timestamp(
                "Mon, 12 Jan 1998 10:00:00 -0600"
            )
        );
    }

    #[test]
    fn normalizes_mid_and_strips_self_refs() {
        let m = normalize_mid(" <abc@example.org> ");
        assert_eq!(m, "abc@example.org");
        let self_h = mid_hash(m);
        let blob = encode_refs_blob(
            concat!(
                "<parent@example.org> <abc@example.org> ",
                "<parent@example.org>"
            ),
            self_h,
        );
        assert_eq!(blob.as_ref().map(Vec::len), Some(8));
    }
}
