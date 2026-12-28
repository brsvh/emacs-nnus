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

//! Structured search query lexer, parser, and relative-date resolver.

use nnus_core::now_unix_secs;

use super::{
    Atom, Clause, MarkFilterKind, ParsedQuery, TextFieldTarget,
};
use crate::IndexError;

/// Parse a structured user search query into a [`ParsedQuery`].
///
/// Supported prefixes: `from:` (`author:`), `to:` (`recipient:`),
/// `subject:` (`s:`), `body:`, `ident:`, `headers:`, `mid:`,
/// `group:`, `date:`, `since:`, `before:`, `has:`, `is:` (`mark:`).
/// Supports `"quoted phrases"`, `-` negation, and `OR` alternation.
///
/// # Errors
///
/// Returns [`IndexError::InvalidQuery`] on unknown `has:`/`is:`
/// tokens or malformed date ranges.
pub fn parse_search_query(
    raw: &str,
) -> Result<ParsedQuery, IndexError> {
    let lexed = lex_query_tokens(raw)?;
    let mut branches: Vec<Vec<Clause>> = vec![Vec::new()];
    let mut needs_body = false;
    let mut fallback_terms = Vec::new();
    let now_ts = now_unix_secs();

    for tok in lexed {
        if !tok.quoted && !tok.negated && tok.text == "OR" {
            if branches.last().is_some_and(|b| !b.is_empty()) {
                branches.push(Vec::new());
            }
            continue;
        }
        if !tok.quoted && !tok.negated && tok.text == "AND" {
            continue;
        }
        let clause = parse_clause(&tok, now_ts)?;
        use TextFieldTarget as T;
        match &clause.atom {
            Atom::Text {
                target: T::Body | T::Ident,
                value,
                ..
            } => {
                needs_body = true;
                if !clause.negated {
                    fallback_terms.push(value.clone());
                }
            }
            Atom::Text { value, .. } if !clause.negated => {
                fallback_terms.push(value.clone());
            }
            _ => {}
        }
        if let Some(cur) = branches.last_mut() {
            cur.push(clause);
        }
    }

    branches.retain(|b| !b.is_empty());
    Ok(ParsedQuery {
        branches,
        needs_body,
        fallback_terms,
    })
}

#[derive(Debug, Clone)]
struct LexToken {
    negated: bool,
    quoted: bool,
    prefix: Option<String>,
    text: String,
}

fn lex_query_tokens(raw: &str) -> Result<Vec<LexToken>, IndexError> {
    let chars: Vec<char> = raw.chars().collect();
    let len = chars.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        while i < len && chars[i].is_whitespace() {
            i += 1;
        }
        if i >= len {
            break;
        }
        let mut negated = false;
        if chars[i] == '-'
            && i + 1 < len
            && !chars[i + 1].is_whitespace()
        {
            negated = true;
            i += 1;
        }

        if chars[i] == '"' {
            let (s, next_i) = read_quoted(&chars, i)?;
            i = next_i;
            if !s.is_empty() {
                out.push(LexToken {
                    negated,
                    quoted: true,
                    prefix: None,
                    text: s,
                });
            }
            continue;
        }

        let start = i;
        let mut colon_pos: Option<usize> = None;
        while i < len && !chars[i].is_whitespace() {
            if chars[i] == ':' && colon_pos.is_none() {
                let candidate: String =
                    chars[start..i].iter().collect();
                if is_known_prefix(&candidate) {
                    colon_pos = Some(i);
                    i += 1;
                    break;
                }
            }
            i += 1;
        }

        if let Some(cp) = colon_pos {
            let prefix: String = chars[start..cp]
                .iter()
                .collect::<String>()
                .to_ascii_lowercase();
            if i < len && chars[i] == '"' {
                let (val, next_i) = read_quoted(&chars, i)?;
                i = next_i;
                out.push(LexToken {
                    negated,
                    quoted: true,
                    prefix: Some(prefix),
                    text: val,
                });
            } else {
                let val_start = i;
                while i < len && !chars[i].is_whitespace() {
                    i += 1;
                }
                let val: String =
                    chars[val_start..i].iter().collect();
                if val.is_empty() {
                    return Err(IndexError::InvalidQuery(format!(
                        "missing value after '{prefix}:'"
                    )));
                }
                out.push(LexToken {
                    negated,
                    quoted: false,
                    prefix: Some(prefix),
                    text: val,
                });
            }
        } else {
            let text: String = chars[start..i].iter().collect();
            if !text.is_empty() {
                out.push(LexToken {
                    negated,
                    quoted: false,
                    prefix: None,
                    text,
                });
            }
        }
    }
    Ok(out)
}

fn read_quoted(
    chars: &[char],
    start: usize,
) -> Result<(String, usize), IndexError> {
    let mut i = start + 1;
    let mut buf = String::new();
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && i + 1 < chars.len() {
            buf.push(chars[i + 1]);
            i += 2;
            continue;
        }
        if ch == '"' {
            return Ok((buf, i + 1));
        }
        buf.push(ch);
        i += 1;
    }
    Err(IndexError::InvalidQuery(
        "unterminated quoted phrase".to_owned(),
    ))
}

fn is_known_prefix(raw: &str) -> bool {
    matches!(
        raw.to_ascii_lowercase().as_str(),
        "from"
            | "author"
            | "to"
            | "recipient"
            | "subject"
            | "s"
            | "body"
            | "ident"
            | "headers"
            | "mid"
            | "group"
            | "date"
            | "since"
            | "before"
            | "has"
            | "is"
            | "mark"
    )
}

fn parse_clause(
    tok: &LexToken,
    now_ts: i64,
) -> Result<Clause, IndexError> {
    let Some(ref pfx) = tok.prefix else {
        return Ok(Clause {
            negated: tok.negated,
            atom: Atom::Text {
                target: TextFieldTarget::Any,
                value: tok.text.clone(),
                phrase: tok.quoted,
            },
        });
    };
    let atom = match pfx.as_str() {
        "from" | "author" => Atom::Text {
            target: TextFieldTarget::From,
            value: tok.text.clone(),
            phrase: tok.quoted,
        },
        "to" | "recipient" => Atom::Text {
            target: TextFieldTarget::To,
            value: tok.text.clone(),
            phrase: tok.quoted,
        },
        "subject" | "s" => Atom::Text {
            target: TextFieldTarget::Subject,
            value: tok.text.clone(),
            phrase: tok.quoted,
        },
        "body" => Atom::Text {
            target: TextFieldTarget::Body,
            value: tok.text.clone(),
            phrase: tok.quoted,
        },
        "ident" => Atom::Text {
            target: TextFieldTarget::Ident,
            value: tok.text.clone(),
            phrase: tok.quoted,
        },
        "headers" => Atom::Text {
            target: TextFieldTarget::Headers,
            value: tok.text.clone(),
            phrase: tok.quoted,
        },
        "mid" => Atom::Mid(tok.text.clone()),
        "group" => Atom::Group(tok.text.clone()),
        "date" => {
            let (lo, hi) = parse_date_range(&tok.text, now_ts)?;
            Atom::DateRange { lo, hi }
        }
        "since" => {
            let (lo, _) = parse_date_bound(&tok.text, now_ts)?;
            Atom::DateRange {
                lo: Some(lo),
                hi: None,
            }
        }
        "before" => {
            let (_, hi) = parse_date_bound(&tok.text, now_ts)?;
            Atom::DateRange {
                lo: None,
                hi: Some(hi),
            }
        }
        "has" => Atom::HasClass(parse_has_class(&tok.text)?),
        "is" | "mark" => Atom::Mark(parse_mark_kind(&tok.text)?),
        other => {
            return Err(IndexError::InvalidQuery(format!(
                "unsupported prefix '{other}:'"
            )));
        }
    };
    Ok(Clause {
        negated: tok.negated,
        atom,
    })
}

fn parse_has_class(val: &str) -> Result<u64, IndexError> {
    match val.to_ascii_lowercase().as_str() {
        "multipart" => Ok(0),
        "html" => Ok(1),
        "attachment" | "attach" => Ok(2),
        "signed" | "sig" => Ok(3),
        "encrypted" | "enc" => Ok(4),
        "patch" | "diff" => Ok(5),
        "non-utf8" | "nonutf8" => Ok(6),
        "binary" => Ok(7),
        _ => Err(IndexError::InvalidQuery(format!(
            "unknown has: classifier '{val}'"
        ))),
    }
}

fn parse_mark_kind(val: &str) -> Result<MarkFilterKind, IndexError> {
    match val.to_ascii_lowercase().as_str() {
        "unread" => Ok(MarkFilterKind::Unread),
        "read" => Ok(MarkFilterKind::Read),
        "ticked" | "tick" | "starred" | "!" => {
            Ok(MarkFilterKind::Ticked)
        }
        "dormant" | "?" => Ok(MarkFilterKind::Dormant),
        "persistent" | "cached" | "*" => {
            Ok(MarkFilterKind::Persistent)
        }
        "expirable" | "e" => Ok(MarkFilterKind::Expirable),
        "replied" | "a" => Ok(MarkFilterKind::Replied),
        "forwarded" => Ok(MarkFilterKind::Forwarded),
        "saved" => Ok(MarkFilterKind::Saved),
        "unseen" => Ok(MarkFilterKind::Unseen),
        "seen" => Ok(MarkFilterKind::Seen),
        "downloadable" | "@" => Ok(MarkFilterKind::Downloadable),
        "killed" | "k" => Ok(MarkFilterKind::Killed),
        _ => Err(IndexError::InvalidQuery(format!(
            "unknown is: mark '{val}'"
        ))),
    }
}

fn parse_date_range(
    spec: &str,
    now_ts: i64,
) -> Result<(Option<i64>, Option<i64>), IndexError> {
    if let Some((left, right)) = spec.split_once("..") {
        let lo = if left.is_empty() {
            None
        } else {
            Some(parse_date_bound(left, now_ts)?.0)
        };
        let hi = if right.is_empty() {
            None
        } else {
            Some(parse_date_bound(right, now_ts)?.1)
        };
        if lo.is_none() && hi.is_none() {
            return Err(IndexError::InvalidQuery(
                "empty date range '..'".to_owned(),
            ));
        }
        Ok((lo, hi))
    } else if let Some(rel) = parse_relative_age(spec, now_ts) {
        Ok((Some(rel), None))
    } else {
        let (lo, hi) = parse_date_bound(spec, now_ts)?;
        Ok((Some(lo), Some(hi)))
    }
}

fn parse_relative_age(spec: &str, now_ts: i64) -> Option<i64> {
    if spec.len() < 2 {
        return None;
    }
    let unit = spec.as_bytes()[spec.len() - 1].to_ascii_lowercase();
    let num: i64 = spec[..spec.len() - 1].parse().ok()?;
    if num < 0 {
        return None;
    }
    let secs = match unit {
        b'd' => num.checked_mul(86_400)?,
        b'w' => num.checked_mul(7 * 86_400)?,
        b'm' => num.checked_mul(30 * 86_400)?,
        b'y' => num.checked_mul(365 * 86_400)?,
        _ => return None,
    };
    Some(now_ts.saturating_sub(secs))
}

fn parse_date_bound(
    spec: &str,
    now_ts: i64,
) -> Result<(i64, i64), IndexError> {
    if let Some(ts) = parse_relative_age(spec, now_ts) {
        return Ok((ts, ts));
    }
    let parts: Vec<&str> = spec.split('-').collect();
    match parts.as_slice() {
        [y_s] => {
            let y: i32 = y_s.parse().map_err(|_| {
                IndexError::InvalidQuery(format!(
                    "invalid date '{spec}'"
                ))
            })?;
            let lo = ymd_to_unix(y, 1, 1)?;
            let hi = ymd_to_unix(y + 1, 1, 1)?.saturating_sub(1);
            Ok((lo, hi))
        }
        [y_s, m_s] => {
            let y: i32 = y_s.parse().map_err(|_| {
                IndexError::InvalidQuery(format!(
                    "invalid date '{spec}'"
                ))
            })?;
            let m: u32 = m_s.parse().map_err(|_| {
                IndexError::InvalidQuery(format!(
                    "invalid date '{spec}'"
                ))
            })?;
            let lo = ymd_to_unix(y, m, 1)?;
            let (ny, nm) =
                if m == 12 { (y + 1, 1) } else { (y, m + 1) };
            let hi = ymd_to_unix(ny, nm, 1)?.saturating_sub(1);
            Ok((lo, hi))
        }
        [y_s, m_s, d_s] => {
            let y: i32 = y_s.parse().map_err(|_| {
                IndexError::InvalidQuery(format!(
                    "invalid date '{spec}'"
                ))
            })?;
            let m: u32 = m_s.parse().map_err(|_| {
                IndexError::InvalidQuery(format!(
                    "invalid date '{spec}'"
                ))
            })?;
            let d: u32 = d_s.parse().map_err(|_| {
                IndexError::InvalidQuery(format!(
                    "invalid date '{spec}'"
                ))
            })?;
            let lo = ymd_to_unix(y, m, d)?;
            Ok((lo, lo.saturating_add(86_399)))
        }
        _ => Err(IndexError::InvalidQuery(format!(
            "invalid date '{spec}'"
        ))),
    }
}

fn ymd_to_unix(
    year: i32,
    month: u32,
    day: u32,
) -> Result<i64, IndexError> {
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return Err(IndexError::InvalidQuery(format!(
            "out-of-range date {year:04}-{month:02}-{day:02}"
        )));
    }
    // Howard Hinnant civil-from-days inverse algorithm (UTC).
    let y = i64::from(year) - if month <= 2 { 1 } else { 0 };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(month);
    let d = i64::from(day);
    let doy =
        (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Ok(days * 86_400)
}
