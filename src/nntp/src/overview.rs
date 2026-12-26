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

//! `LIST OVERVIEW.FMT` column mapping and `OVER`/`HDR` record parsing
//! (RFC 3977 §8.4, compatible with legacy `Bytes:`/`Lines:` names).

use serde::{Deserialize, Serialize};

/// Single column declaration from `LIST OVERVIEW.FMT`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverviewField {
    /// Raw field descriptor returned by the server (e.g. `Subject:`,
    /// `:bytes`, `Bytes:`, `Xref:full`).
    pub raw: String,
    /// Header/metadata name usable in `HDR <name>` queries.
    pub hdr_name: String,
    /// True when the `OVER` cell includes the `Header: ` prefix
    /// (declared with `:full`).
    pub full: bool,
}

/// Parsed `LIST OVERVIEW.FMT` layout mapping column indexes to
/// canonical overview fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverviewFmt {
    /// Ordered field declarations (0-based after the article number).
    pub fields: Vec<OverviewField>,
    /// Column index of `Subject`.
    pub subject_col: Option<usize>,
    /// Column index of `From`.
    pub from_col: Option<usize>,
    /// Column index of `Date`.
    pub date_col: Option<usize>,
    /// Column index of `Message-ID`.
    pub mid_col: Option<usize>,
    /// Column index of `References`.
    pub refs_col: Option<usize>,
    /// Column index of `:bytes` / `Bytes:`.
    pub bytes_col: Option<usize>,
    /// Column index of `:lines` / `Lines:`.
    pub lines_col: Option<usize>,
    /// Column index of `Xref:full` / `Xref:`, when advertised.
    pub xref_col: Option<usize>,
    /// Whether `Xref` column includes the `Xref: ` prefix.
    pub xref_full: bool,
}

impl Default for OverviewFmt {
    fn default() -> Self {
        Self::parse(&[
            "Subject:",
            "From:",
            "Date:",
            "Message-ID:",
            "References:",
            ":bytes",
            ":lines",
        ])
    }
}

impl OverviewFmt {
    /// Parse `LIST OVERVIEW.FMT` response lines into column indices.
    #[must_use]
    pub fn parse<S: AsRef<str>>(lines: &[S]) -> Self {
        let mut fields = Vec::with_capacity(lines.len());
        let mut subject_col = None;
        let mut from_col = None;
        let mut date_col = None;
        let mut mid_col = None;
        let mut refs_col = None;
        let mut bytes_col = None;
        let mut lines_col = None;
        let mut xref_col = None;
        let mut xref_full = false;

        for line in lines {
            let raw = line.as_ref().trim();
            if raw.is_empty() {
                continue;
            }
            let idx = fields.len();
            let lower = raw.to_ascii_lowercase();
            let (hdr_name, full, canon) = if let Some(meta) =
                lower.strip_prefix(':')
            {
                let name = format!(":{meta}");
                (name.clone(), false, name)
            } else if let Some((name, suffix)) = raw.split_once(':') {
                let is_full =
                    suffix.trim().eq_ignore_ascii_case("full");
                let low_name = name.trim().to_ascii_lowercase();
                let hdr = match low_name.as_str() {
                    "bytes" => ":bytes".to_owned(),
                    "lines" => ":lines".to_owned(),
                    _ => name.trim().to_owned(),
                };
                (hdr, is_full, low_name)
            } else {
                (raw.to_owned(), false, lower)
            };

            match canon.as_str() {
                "subject" => subject_col = Some(idx),
                "from" => from_col = Some(idx),
                "date" => date_col = Some(idx),
                "message-id" => mid_col = Some(idx),
                "references" => refs_col = Some(idx),
                ":bytes" | "bytes" => bytes_col = Some(idx),
                ":lines" | "lines" => lines_col = Some(idx),
                "xref" => {
                    xref_col = Some(idx);
                    xref_full = full;
                }
                _ => {}
            }

            fields.push(OverviewField {
                raw: raw.to_owned(),
                hdr_name,
                full,
            });
        }

        Self {
            fields,
            subject_col,
            from_col,
            date_col,
            mid_col,
            refs_col,
            bytes_col,
            lines_col,
            xref_col,
            xref_full,
        }
    }

    /// True if `Xref` is present in the server's `OVERVIEW.FMT`.
    #[must_use]
    pub const fn has_xref(&self) -> bool {
        self.xref_col.is_some()
    }

    /// Return the subset of standard overview fields advertised by
    /// the server for `HDR` fallback queries (never queries missing
    /// headers such as undeclared `Xref`).
    #[must_use]
    pub fn fallback_hdr_fields(&self) -> Vec<&str> {
        let mut out = Vec::with_capacity(8);
        let cols = [
            self.subject_col,
            self.from_col,
            self.date_col,
            self.mid_col,
            self.refs_col,
            self.bytes_col,
            self.lines_col,
            self.xref_col,
        ];
        for col in cols.into_iter().flatten() {
            if let Some(f) = self.fields.get(col) {
                out.push(f.hdr_name.as_str());
            }
        }
        out
    }
}

/// Decoded overview record returned by `OVER` or `HDR` fallback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawOverview {
    /// Article number inside the selected newsgroup.
    pub num: u32,
    /// Decoded `Subject` header (lossy UTF-8 for raw 8-bit news).
    pub subject: String,
    /// Decoded `From` header.
    pub from: String,
    /// Raw `Date` header string.
    pub date: String,
    /// Raw `Message-ID` header string.
    pub message_id: String,
    /// Raw `References` header string.
    pub references: String,
    /// Byte size hint, when present and numeric.
    pub bytes: Option<i64>,
    /// Line count hint, when present and numeric.
    pub lines: Option<i64>,
    /// `Xref` header value when advertised by `OVERVIEW.FMT`; `None`
    /// means unknown (never backfilled via slow `HDR Xref`).
    pub xref: Option<String>,
}

fn decode_cell(raw: &[u8], strip_prefix: Option<&str>) -> String {
    let text = String::from_utf8_lossy(raw);
    if let Some(pfx) = strip_prefix {
        let trimmed = text.trim_start();
        if trimmed
            .as_bytes()
            .get(..pfx.len())
            .is_some_and(|b| b.eq_ignore_ascii_case(pfx.as_bytes()))
        {
            return trimmed[pfx.len()..].trim_start().to_owned();
        }
    }
    text.into_owned()
}

/// Parse an NNTP `Xref` value from either `OVER` (`Xref: host g:1`)
/// or `HDR Xref` (`host g:1`) format, skipping the server hostname
/// and returning all valid `(group, num)` crosspost pairs.
#[must_use]
pub fn parse_xref(raw: &str) -> Vec<(String, u32)> {
    let trimmed = raw.trim();
    let body = if trimmed
        .as_bytes()
        .get(..5)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"xref:"))
    {
        trimmed[5..].trim_start()
    } else {
        trimmed
    };
    let mut tokens = body.split_whitespace();
    // Skip the leading server hostname token per RFC 5536 §3.2.14.
    let _host = tokens.next();
    let mut out = Vec::new();
    for tok in tokens {
        if let Some((grp, num_str)) = tok.rsplit_once(':')
            && !grp.is_empty()
            && let Ok(num) = num_str.parse::<u32>()
            && num > 0
        {
            out.push((grp.to_owned(), num));
        }
    }
    out
}

/// Parse one raw `OVER` response line (without trailing CRLF) using
/// `fmt`.
#[must_use]
pub fn parse_over_line(
    line: &[u8],
    fmt: &OverviewFmt,
) -> Option<RawOverview> {
    let mut iter = line.split(|&b| b == b'\t');
    let num_bytes = iter.next()?;
    let num_str = std::str::from_utf8(num_bytes).ok()?.trim();
    let num: u32 = num_str.parse().ok()?;

    let mut stack_cols: [&[u8]; 16] = [b""; 16];
    let mut col_len = 0usize;
    let mut overflow: Option<Vec<&[u8]>> = None;
    for cell in iter {
        if let Some(ref mut v) = overflow {
            v.push(cell);
        } else if col_len < stack_cols.len() {
            stack_cols[col_len] = cell;
            col_len += 1;
        } else {
            let mut v = Vec::with_capacity(24);
            v.extend_from_slice(&stack_cols);
            v.push(cell);
            overflow = Some(v);
        }
    }
    let cols: &[&[u8]] = match &overflow {
        Some(v) => v.as_slice(),
        None => &stack_cols[..col_len],
    };
    let get = |col: Option<usize>| -> &[u8] {
        col.and_then(|i| cols.get(i).copied()).unwrap_or(b"")
    };

    let subject = decode_cell(get(fmt.subject_col), None);
    let from = decode_cell(get(fmt.from_col), None);
    let date = decode_cell(get(fmt.date_col), None);
    let message_id = decode_cell(get(fmt.mid_col), None);
    let references = decode_cell(get(fmt.refs_col), None);

    let bytes = std::str::from_utf8(get(fmt.bytes_col))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok());
    let lines = std::str::from_utf8(get(fmt.lines_col))
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok());

    let xref = fmt.xref_col.and_then(|i| {
        let raw = cols.get(i).copied().unwrap_or(b"");
        if raw.is_empty() {
            None
        } else {
            let val = decode_cell(raw, Some("xref:"));
            if val.is_empty() { None } else { Some(val) }
        }
    });

    Some(RawOverview {
        num,
        subject,
        from,
        date,
        message_id,
        references,
        bytes,
        lines,
        xref,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inn_legacy_bytes_lines_and_missing_xref() {
        let fmt_inn = OverviewFmt::parse(&[
            "Subject:",
            "From:",
            "Date:",
            "Message-ID:",
            "References:",
            "Bytes:",
            "Lines:",
            "Xref:full",
        ]);
        assert!(fmt_inn.has_xref());
        assert_eq!(fmt_inn.bytes_col, Some(5));
        assert_eq!(fmt_inn.lines_col, Some(6));
        assert_eq!(fmt_inn.xref_col, Some(7));

        let line = concat!(
            "42\tRe: Test\tAlice <a@ex>\t",
            "Fri, 25 Dec 2026 12:00:00 +0000\t<m42@ex>\t<m1@ex>\t",
            "1024\t20\tXref: local g.a:42 g.b:9"
        );
        let ov = parse_over_line(line.as_bytes(), &fmt_inn);
        assert!(ov.is_some());
        if let Some(r) = ov {
            assert_eq!(r.num, 42);
            assert_eq!(r.bytes, Some(1024));
            assert_eq!(r.lines, Some(20));
            assert_eq!(r.xref.as_deref(), Some("local g.a:42 g.b:9"));
        }

        let fmt_no_xref = OverviewFmt::parse(&[
            "Subject:",
            "From:",
            "Date:",
            "Message-ID:",
            "References:",
            ":bytes",
            ":lines",
        ]);
        assert!(!fmt_no_xref.has_xref());
        assert!(
            !fmt_no_xref
                .fallback_hdr_fields()
                .iter()
                .any(|f| f.eq_ignore_ascii_case("xref"))
        );
    }

    #[test]
    fn handles_non_ascii_xref_blank_fmt_lines_and_over_16_cols() {
        // Non-ASCII bytes spanning byte index 5 must never panic.
        let fmt = OverviewFmt::parse(&[
            "",
            "Subject:",
            "From:",
            "Date:",
            "Message-ID:",
            "References:",
            ":bytes",
            ":lines",
            "X-Extra1:",
            "X-Extra2:",
            "X-Extra3:",
            "X-Extra4:",
            "X-Extra5:",
            "X-Extra6:",
            "X-Extra7:",
            "X-Extra8:",
            "X-Extra9:",
            "X-Extra10:",
            "Xref:full",
        ]);
        assert_eq!(fmt.subject_col, Some(0));
        assert_eq!(fmt.xref_col, Some(17));

        let mut line = Vec::new();
        line.extend_from_slice(
            b"99\tSub\tFrom\tDate\t<m99@ex>\t\t10\t2",
        );
        for _ in 0..10 {
            line.extend_from_slice(b"\tx");
        }
        // Invalid UTF-8 bytes producing two U+FFFD (6 bytes total).
        line.extend_from_slice(b"\t\xff\xff");
        let ov = parse_over_line(&line, &fmt);
        assert!(ov.is_some());
        if let Some(r) = ov {
            assert_eq!(r.num, 99);
            assert!(r.xref.is_some());
        }

        // Dual-format Xref parsing (OVER vs HDR).
        assert_eq!(
            parse_xref("Xref: news.local g.a:42 g.b:9"),
            vec![("g.a".to_owned(), 42), ("g.b".to_owned(), 9)]
        );
        assert_eq!(
            parse_xref("news.local comp.lang.c:100 rec.sf:7"),
            vec![
                ("comp.lang.c".to_owned(), 100),
                ("rec.sf".to_owned(), 7)
            ]
        );
    }
}
