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

//! Structured query parser, Tantivy query compilation, custom
//! fast-field `aid` collectors, and global vs. group-scoped `is:*`
//! bitmap evaluation.

use std::collections::HashSet;
use std::ops::Bound;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use nnus_core::{GroupId, ServerId};
use nnus_store::{
    ArticleMark, GlobalMarkKind, GlobalMarks, StoreReader,
};
use roaring::RoaringBitmap;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::fastfield::Column;
use tantivy::query::{
    AllQuery, BooleanQuery, EmptyQuery, Occur, PhraseQuery, Query,
    RangeQuery, TermQuery,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocId, Searcher, SegmentOrdinal, SegmentReader, Term};

use crate::error::IndexError;
use crate::schema::{IndexSchema, TIER_BODY, TIER_HEADER};
use crate::tokenizer::{
    analyze_addr_terms, analyze_ident_terms, analyze_text_terms,
};

/// Search scope restricting matching articles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SearchScope {
    /// Global search across all indexed articles.
    #[default]
    All,
    /// Search restricted to explicit active groups.
    Groups(Vec<GroupId>),
    /// Search restricted to all groups owned by one server.
    Server(ServerId),
}

/// Evaluation field mode for unprefixed terms.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchMode {
    /// Unprefixed terms match subject, from, to, body, or ident.
    #[default]
    General,
    /// Unprefixed terms match body or ident only (`/ b`).
    BodyOnly,
    /// Unprefixed terms match subject, from, or to only (`/ h`).
    HeadersOnly,
}

/// Opaque candidate `aid` filter set used to restrict search
/// evaluation to an open view without exposing bitmap crate types to
/// higher-layer callers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AidFilter(RoaringBitmap);

impl AidFilter {
    /// Construct an empty candidate filter.
    #[must_use]
    pub fn new() -> Self {
        Self(RoaringBitmap::new())
    }

    /// Insert one article ID into the candidate set.
    pub fn insert(&mut self, aid: u32) -> bool {
        self.0.insert(aid)
    }

    /// Return `true` when `aid` is in the candidate set.
    #[must_use]
    pub fn contains(&self, aid: u32) -> bool {
        self.0.contains(aid)
    }

    /// Return the number of candidate article IDs in the set.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.0.len()
    }

    /// Return `true` when the candidate set contains no article IDs.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) const fn as_bitmap(&self) -> &RoaringBitmap {
        &self.0
    }
}

impl FromIterator<u32> for AidFilter {
    fn from_iter<T: IntoIterator<Item = u32>>(iter: T) -> Self {
        Self(RoaringBitmap::from_iter(iter))
    }
}

/// Request passed to [`crate::SearchIndex::search`].
#[derive(Debug, Clone)]
pub struct SearchRequest {
    /// Raw user search query string.
    pub query: String,
    /// Target search scope.
    pub scope: SearchScope,
    /// Field evaluation mode (`General`, `BodyOnly`, `HeadersOnly`).
    pub mode: SearchMode,
    /// Maximum returned article IDs (sorted newest-first).
    pub limit: usize,
    /// Optional explicit set of candidate `aid`s (for `within_view`
    /// limit evaluation).
    pub within_aids: Option<AidFilter>,
}

impl SearchRequest {
    /// Create a general global search request with default cap
    /// (`10_000`).
    #[must_use]
    pub fn global(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            scope: SearchScope::All,
            mode: SearchMode::General,
            limit: 10_000,
            within_aids: None,
        }
    }
}

/// Result returned by [`crate::SearchIndex::search`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOutcome {
    /// Matched `aid`s ordered by `(date DESC, aid DESC)` up to
    /// `limit`.
    pub aids: Vec<u32>,
    /// Total matched articles before `limit` truncation.
    pub total_matches: usize,
    /// True when results were capped by `limit`.
    pub truncated: bool,
    /// True when some candidate articles lacked indexed content
    /// (body-tier missing or index rebuilding).
    pub partial: bool,
    /// Number of candidate articles lacking the required index tier.
    pub unindexed: usize,
}

/// One parsed user mark filter (`is:*` / `mark:*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MarkFilterKind {
    /// Unread articles (`is:unread`).
    Unread,
    /// Read articles (`is:read`).
    Read,
    /// Ticked/starred articles (`is:ticked`).
    Ticked,
    /// Dormant articles (`is:dormant`).
    Dormant,
    /// Persistent articles (`is:persistent`).
    Persistent,
    /// Expirable articles (`is:expirable`).
    Expirable,
    /// Replied articles (`is:replied`).
    Replied,
    /// Forwarded articles (`is:forwarded`).
    Forwarded,
    /// Saved articles (`is:saved`).
    Saved,
    /// Unseen articles (`is:unseen`).
    Unseen,
    /// Seen articles (`is:seen`).
    Seen,
    /// Downloadable articles (`is:downloadable`).
    Downloadable,
    /// Killed articles (`is:killed`).
    Killed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TextFieldTarget {
    Any,
    Subject,
    From,
    To,
    Body,
    Ident,
    Headers,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Atom {
    Text {
        target: TextFieldTarget,
        value: String,
        phrase: bool,
    },
    Group(String),
    Mid(String),
    DateRange {
        lo: Option<i64>,
        hi: Option<i64>,
    },
    HasClass(u64),
    Mark(MarkFilterKind),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Clause {
    negated: bool,
    atom: Atom,
}

/// Parsed search query representation (disjunction of conjunctions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedQuery {
    branches: Vec<Vec<Clause>>,
    /// True when any clause explicitly searches `body:` or `ident:`.
    pub needs_body: bool,
    /// Plain text terms usable for SQLite `LIKE` fallback.
    pub fallback_terms: Vec<String>,
}

impl ParsedQuery {
    /// Return whether the query contained zero active clauses.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.branches.iter().all(Vec::is_empty)
    }
}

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
    let now_ts = unix_now_secs();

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

fn unix_now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Fast-field collector gathering `(aid, date)` pairs with optional
/// inline bitmap filter and bounded top-K newest-first heap.
struct BoundedAidCollector {
    limit: usize,
    include_filter: Option<Arc<RoaringBitmap>>,
    exclude_filter: Option<Arc<RoaringBitmap>>,
}

struct BoundedAidSegmentCollector {
    aid_col: Column<u64>,
    date_col: Column<i64>,
    limit: usize,
    include_filter: Option<Arc<RoaringBitmap>>,
    exclude_filter: Option<Arc<RoaringBitmap>>,
    items: Vec<(i64, u32)>,
    total: usize,
}

impl Collector for BoundedAidCollector {
    type Fruit = (Vec<(u32, i64)>, usize);
    type Child = BoundedAidSegmentCollector;

    fn for_segment(
        &self,
        _segment_local_id: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let aid_col = reader.fast_fields().u64("aid")?;
        let date_col = reader.fast_fields().i64("date")?;
        Ok(BoundedAidSegmentCollector {
            aid_col,
            date_col,
            limit: self.limit,
            include_filter: self.include_filter.clone(),
            exclude_filter: self.exclude_filter.clone(),
            items: Vec::with_capacity(self.limit.min(8_192)),
            total: 0,
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(
        &self,
        segment_fruits: Vec<Self::Fruit>,
    ) -> tantivy::Result<Self::Fruit> {
        let mut total = 0usize;
        let mut combined: Vec<(i64, u32)> = Vec::new();
        for (items, seg_total) in segment_fruits {
            total = total.saturating_add(seg_total);
            combined.reserve(items.len());
            for (aid, date) in items {
                combined.push((date, aid));
            }
        }
        top_k_newest(&mut combined, self.limit);
        let out: Vec<(u32, i64)> =
            combined.into_iter().map(|(d, a)| (a, d)).collect();
        Ok((out, total))
    }
}

impl SegmentCollector for BoundedAidSegmentCollector {
    type Fruit = (Vec<(u32, i64)>, usize);

    fn collect(&mut self, doc: DocId, _score: tantivy::Score) {
        let Some(aid_u64) = self.aid_col.first(doc) else {
            return;
        };
        let Ok(aid) = u32::try_from(aid_u64) else {
            return;
        };
        if let Some(ref inc) = self.include_filter
            && !inc.contains(aid)
        {
            return;
        }
        if let Some(ref exc) = self.exclude_filter
            && exc.contains(aid)
        {
            return;
        }
        let date = self.date_col.first(doc).unwrap_or(0);
        self.total += 1;
        if self.limit > 0 {
            self.items.push((date, aid));
            // Periodically trim very large segments to bound peak RAM
            // while avoiding O(N log K) per-doc heap sift-downs.
            if self.items.len()
                >= self.limit.saturating_mul(8).max(65_536)
            {
                trim_to_top_k(&mut self.items, self.limit);
            }
        }
    }

    fn harvest(mut self) -> Self::Fruit {
        trim_to_top_k(&mut self.items, self.limit);
        let out: Vec<(u32, i64)> =
            self.items.into_iter().map(|(d, a)| (a, d)).collect();
        (out, self.total)
    }
}

fn trim_to_top_k(items: &mut Vec<(i64, u32)>, limit: usize) {
    if limit == 0 {
        items.clear();
        return;
    }
    if items.len() > limit {
        items.select_nth_unstable_by(limit, |a, b| {
            b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1))
        });
        items.truncate(limit);
    }
}

fn top_k_newest(items: &mut Vec<(i64, u32)>, limit: usize) {
    trim_to_top_k(items, limit);
    items.sort_unstable_by(|a, b| {
        b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1))
    });
}

/// Fast-field collector gathering all matching `aid`s into a
/// [`RoaringBitmap`] together with their `(aid, date)` pairs.
struct BitmapAidCollector {
    within: Option<Arc<RoaringBitmap>>,
}

struct BitmapAidSegmentCollector {
    aid_col: Column<u64>,
    date_col: Column<i64>,
    within: Option<Arc<RoaringBitmap>>,
    bitmap: RoaringBitmap,
    dates: Vec<(u32, i64)>,
}

impl Collector for BitmapAidCollector {
    type Fruit = (RoaringBitmap, Vec<(u32, i64)>);
    type Child = BitmapAidSegmentCollector;

    fn for_segment(
        &self,
        _segment_local_id: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let aid_col = reader.fast_fields().u64("aid")?;
        let date_col = reader.fast_fields().i64("date")?;
        Ok(BitmapAidSegmentCollector {
            aid_col,
            date_col,
            within: self.within.clone(),
            bitmap: RoaringBitmap::new(),
            dates: Vec::new(),
        })
    }

    fn requires_scoring(&self) -> bool {
        false
    }

    fn merge_fruits(
        &self,
        segment_fruits: Vec<Self::Fruit>,
    ) -> tantivy::Result<Self::Fruit> {
        let mut bitmap = RoaringBitmap::new();
        let mut dates = Vec::new();
        for (bm, mut ds) in segment_fruits {
            bitmap |= bm;
            dates.append(&mut ds);
        }
        Ok((bitmap, dates))
    }
}

impl SegmentCollector for BitmapAidSegmentCollector {
    type Fruit = (RoaringBitmap, Vec<(u32, i64)>);

    fn collect(&mut self, doc: DocId, _score: tantivy::Score) {
        let Some(aid_u64) = self.aid_col.first(doc) else {
            return;
        };
        let Ok(aid) = u32::try_from(aid_u64) else {
            return;
        };
        if let Some(ref w) = self.within
            && !w.contains(aid)
        {
            return;
        }
        if self.bitmap.insert(aid) {
            let date = self.date_col.first(doc).unwrap_or(0);
            self.dates.push((aid, date));
        }
    }

    fn harvest(self) -> Self::Fruit {
        (self.bitmap, self.dates)
    }
}

/// Execute a parsed search request against `searcher` and SQLite
/// `reader`.
pub(crate) fn execute_search(
    searcher: &Searcher,
    schema: &IndexSchema,
    reader: &StoreReader,
    parsed: &ParsedQuery,
    req: &SearchRequest,
) -> Result<SearchOutcome, IndexError> {
    let limit = req.limit.max(1);
    let need_body_tier =
        req.mode == SearchMode::BodyOnly || parsed.needs_body;

    // Resolve scope group list when needed for `is:*` evaluation.
    let scope_groups: Option<Vec<GroupId>> = match &req.scope {
        SearchScope::All => None,
        SearchScope::Groups(gs) => Some(gs.clone()),
        SearchScope::Server(sid) => {
            Some(reader.group_ids_for_server(*sid)?)
        }
    };

    if let Some(ref gs) = scope_groups
        && gs.is_empty()
    {
        return Ok(SearchOutcome {
            aids: Vec::new(),
            total_matches: 0,
            truncated: false,
            partial: false,
            unindexed: 0,
        });
    }

    let within_bm =
        req.within_aids.as_ref().map(AidFilter::as_bitmap);
    let unindexed = count_unindexed(
        searcher,
        schema,
        &req.scope,
        within_bm,
        need_body_tier,
    )?;
    let partial = unindexed > 0;

    if parsed.branches.is_empty() {
        let base_q = build_scope_query(schema, &req.scope);
        let (items, total) = searcher.search(
            base_q.as_ref(),
            &BoundedAidCollector {
                limit,
                include_filter: within_bm
                    .map(|b| Arc::new(b.clone())),
                exclude_filter: None,
            },
        )?;
        let aids: Vec<u32> =
            items.into_iter().map(|(a, _)| a).collect();
        return Ok(SearchOutcome {
            truncated: total > aids.len(),
            total_matches: total,
            aids,
            partial,
            unindexed,
        });
    }

    // Fast path: single branch with global scope, no `mid:` clauses,
    // and at most one `global_marks`-backed `is:*` predicate
    // (`is:unread`, `is:read`, `is:ticked`, `is:dormant`,
    // `is:persistent`).  Checks bitmaps directly inside the Tantivy
    // fast-field collector with zero per-doc heap sift-downs.
    if parsed.branches.len() == 1
        && matches!(req.scope, SearchScope::All)
        && let Some(fast) = try_fast_global_single_branch(
            searcher,
            schema,
            reader,
            &parsed.branches[0],
            req.mode,
            within_bm,
            limit,
            partial,
            unindexed,
        )?
    {
        return Ok(fast);
    }

    // General path supporting arbitrary OR branches, `mid:`,
    // `within_aids`, and global or group-scoped `is:*` marks.
    let mut union_dates: Vec<(u32, i64)> = Vec::new();
    let mut union_seen = RoaringBitmap::new();
    let mut cached_gm: Option<GlobalMarks> = None;

    for branch in &parsed.branches {
        let (branch_bm, branch_dates) = eval_branch(
            searcher,
            schema,
            reader,
            branch,
            &req.scope,
            scope_groups.as_deref(),
            req.mode,
            within_bm,
            &mut cached_gm,
        )?;
        for (aid, date) in branch_dates {
            if branch_bm.contains(aid) && union_seen.insert(aid) {
                union_dates.push((aid, date));
            }
        }
    }

    let total_matches = union_dates.len();
    union_dates.sort_unstable_by(|a, b| {
        b.1.cmp(&a.1).then_with(|| b.0.cmp(&a.0))
    });
    let truncated = total_matches > limit;
    union_dates.truncate(limit);
    let aids: Vec<u32> =
        union_dates.into_iter().map(|(a, _)| a).collect();

    Ok(SearchOutcome {
        aids,
        total_matches,
        truncated,
        partial,
        unindexed,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "fast global search path takes immutable query context"
)]
fn try_fast_global_single_branch(
    searcher: &Searcher,
    schema: &IndexSchema,
    reader: &StoreReader,
    branch: &[Clause],
    mode: SearchMode,
    within_aids: Option<&RoaringBitmap>,
    limit: usize,
    partial: bool,
    unindexed: usize,
) -> Result<Option<SearchOutcome>, IndexError> {
    let mut mark_clauses: Vec<(bool, MarkFilterKind)> = Vec::new();
    let mut non_mark: Vec<&Clause> = Vec::new();
    for c in branch {
        match c.atom {
            Atom::Mid(_) => return Ok(None),
            Atom::Mark(m) => mark_clauses.push((c.negated, m)),
            _ => non_mark.push(c),
        }
    }
    if mark_clauses.len() > 1 {
        return Ok(None);
    }

    let (include_bm, exclude_bm): (
        Option<Arc<RoaringBitmap>>,
        Option<Arc<RoaringBitmap>>,
    ) = if let Some(&(negated, kind)) = mark_clauses.first() {
        let Some((gm_kind, positive_in_bm)) =
            global_mark_mapping(kind)
        else {
            return Ok(None);
        };
        let gm = reader.load_global_marks()?;
        let bm = gm.bitmap(gm_kind);
        let want_in = if negated {
            !positive_in_bm
        } else {
            positive_in_bm
        };
        match (want_in, within_aids) {
            (true, Some(w)) => (Some(Arc::new(bm & w)), None),
            (true, None) => (Some(Arc::new(bm.clone())), None),
            (false, Some(w)) => (Some(Arc::new(w - bm)), None),
            (false, None) => (None, Some(Arc::new(bm.clone()))),
        }
    } else {
        (within_aids.map(|w| Arc::new(w.clone())), None)
    };

    let tq = compile_tantivy_clauses(
        schema,
        reader,
        &non_mark,
        &SearchScope::All,
        mode,
    )?;
    let (items, total) = searcher.search(
        tq.as_ref(),
        &BoundedAidCollector {
            limit,
            include_filter: include_bm,
            exclude_filter: exclude_bm,
        },
    )?;
    let aids: Vec<u32> = items.into_iter().map(|(a, _)| a).collect();
    Ok(Some(SearchOutcome {
        truncated: total > aids.len(),
        total_matches: total,
        aids,
        partial,
        unindexed,
    }))
}

#[expect(
    clippy::too_many_arguments,
    reason = "branch evaluator carries scope, mode, and shared caches"
)]
fn eval_branch(
    searcher: &Searcher,
    schema: &IndexSchema,
    reader: &StoreReader,
    branch: &[Clause],
    scope: &SearchScope,
    scope_groups: Option<&[GroupId]>,
    mode: SearchMode,
    within_aids: Option<&RoaringBitmap>,
    cached_gm: &mut Option<GlobalMarks>,
) -> Result<(RoaringBitmap, Vec<(u32, i64)>), IndexError> {
    let mut tantivy_clauses: Vec<&Clause> = Vec::new();
    let mut mid_clauses: Vec<(bool, &str)> = Vec::new();
    let mut mark_clauses: Vec<(bool, MarkFilterKind)> = Vec::new();
    let mut explicit_groups: Option<Vec<GroupId>> = None;

    for c in branch {
        match &c.atom {
            Atom::Mid(pat) => mid_clauses.push((c.negated, pat)),
            Atom::Mark(mk) => mark_clauses.push((c.negated, *mk)),
            Atom::Group(pat) => {
                tantivy_clauses.push(c);
                if !c.negated {
                    let gids =
                        reader.group_ids_matching_pattern(pat)?;
                    explicit_groups = match explicit_groups {
                        None => Some(gids),
                        Some(prev) => {
                            let set: HashSet<i64> = gids
                                .iter()
                                .map(|g| g.get())
                                .collect();
                            Some(
                                prev.into_iter()
                                    .filter(|g| {
                                        set.contains(&g.get())
                                    })
                                    .collect(),
                            )
                        }
                    };
                }
            }
            _ => tantivy_clauses.push(c),
        }
    }

    // Resolve SQLite `mid:` filters before Tantivy collection so
    // exact `mid:` queries hit the indexed `(mid_h, mid)` lookup.
    let mut mid_include: Option<RoaringBitmap> = None;
    let mut mid_exclude = RoaringBitmap::new();
    for (negated, pat) in mid_clauses {
        let matched = reader.lookup_aids_by_mid_pattern(pat)?;
        let mut bm = RoaringBitmap::new();
        for aid in matched {
            if let Ok(a32) = u32::try_from(aid.get()) {
                bm.insert(a32);
            }
        }
        if negated {
            mid_exclude |= bm;
        } else {
            mid_include = Some(match mid_include {
                None => bm,
                Some(prev) => prev & bm,
            });
        }
    }

    let eff_within: Option<RoaringBitmap> =
        match (within_aids, mid_include) {
            (Some(w), Some(m)) => Some(w & m),
            (Some(w), None) => Some(w.clone()),
            (None, Some(m)) => Some(m),
            (None, None) => None,
        };
    if eff_within.as_ref().is_some_and(RoaringBitmap::is_empty) {
        return Ok((RoaringBitmap::new(), Vec::new()));
    }

    let tq = compile_tantivy_clauses(
        schema,
        reader,
        &tantivy_clauses,
        scope,
        mode,
    )?;
    let (mut bm, dates) = searcher.search(
        tq.as_ref(),
        &BitmapAidCollector {
            within: eff_within.map(Arc::new),
        },
    )?;
    if !mid_exclude.is_empty() {
        bm -= &mid_exclude;
    }
    if bm.is_empty() || mark_clauses.is_empty() {
        return Ok((bm, dates));
    }

    // Determine effective group scope for `is:*` mark evaluation.
    let mark_groups: Option<Vec<GroupId>> =
        match (scope_groups, explicit_groups) {
            (Some(sg), Some(eg)) => {
                let set: HashSet<i64> =
                    eg.iter().map(|g| g.get()).collect();
                Some(
                    sg.iter()
                        .copied()
                        .filter(|g| set.contains(&g.get()))
                        .collect(),
                )
            }
            (Some(sg), None) => Some(sg.to_vec()),
            (None, Some(eg)) => Some(eg),
            (None, None) => None,
        };

    for (negated, mk) in mark_clauses {
        bm = apply_mark_filter(
            reader,
            bm,
            mk,
            negated,
            mark_groups.as_deref(),
            cached_gm,
        )?;
        if bm.is_empty() {
            break;
        }
    }

    Ok((bm, dates))
}

fn global_mark_mapping(
    kind: MarkFilterKind,
) -> Option<(GlobalMarkKind, bool)> {
    match kind {
        MarkFilterKind::Unread => {
            Some((GlobalMarkKind::ReadAll, false))
        }
        MarkFilterKind::Read => Some((GlobalMarkKind::ReadAll, true)),
        MarkFilterKind::Ticked => {
            Some((GlobalMarkKind::TickedAny, true))
        }
        MarkFilterKind::Dormant => {
            Some((GlobalMarkKind::DormantAny, true))
        }
        MarkFilterKind::Persistent => {
            Some((GlobalMarkKind::Persistent, true))
        }
        _ => None,
    }
}

fn apply_mark_filter(
    reader: &StoreReader,
    candidates: RoaringBitmap,
    kind: MarkFilterKind,
    negated: bool,
    scope_groups: Option<&[GroupId]>,
    cached_gm: &mut Option<GlobalMarks>,
) -> Result<RoaringBitmap, IndexError> {
    if candidates.is_empty() {
        return Ok(candidates);
    }

    // Persistent is an article-level state (`article.state == 3`),
    // identical for both global and group-scoped searches.
    if kind == MarkFilterKind::Persistent {
        let gm = load_cached_gm(reader, cached_gm)?;
        let pers = gm.bitmap(GlobalMarkKind::Persistent);
        return Ok(if negated {
            candidates - pers
        } else {
            candidates & pers
        });
    }

    if let Some(groups) = scope_groups {
        let (art_mark, eff_neg) = match kind {
            MarkFilterKind::Unread => (ArticleMark::Read, !negated),
            MarkFilterKind::Read => (ArticleMark::Read, negated),
            MarkFilterKind::Ticked => (ArticleMark::Ticked, negated),
            MarkFilterKind::Dormant => {
                (ArticleMark::Dormant, negated)
            }
            MarkFilterKind::Expirable => {
                (ArticleMark::Expirable, negated)
            }
            MarkFilterKind::Replied => {
                (ArticleMark::Replied, negated)
            }
            MarkFilterKind::Forwarded => {
                (ArticleMark::Forwarded, negated)
            }
            MarkFilterKind::Saved => (ArticleMark::Saved, negated),
            MarkFilterKind::Unseen => (ArticleMark::Seen, !negated),
            MarkFilterKind::Seen => (ArticleMark::Seen, negated),
            MarkFilterKind::Downloadable => {
                (ArticleMark::Downloadable, negated)
            }
            MarkFilterKind::Killed => (ArticleMark::Killed, negated),
            MarkFilterKind::Persistent => unreachable!(),
        };
        return Ok(reader.scoped_mark_aids(
            groups,
            art_mark,
            eff_neg,
            Some(&candidates),
        )?);
    }

    // Global scope: use `global_marks` O(1) RoaringBitmap ops for
    // the 4 aggregated marks, and all-group scan for per-group marks.
    if let Some((gm_kind, positive_in_bm)) = global_mark_mapping(kind)
    {
        let gm = load_cached_gm(reader, cached_gm)?;
        let bm = gm.bitmap(gm_kind);
        let want_in = if negated {
            !positive_in_bm
        } else {
            positive_in_bm
        };
        return Ok(if want_in {
            candidates & bm
        } else {
            candidates - bm
        });
    }

    let all_groups: Vec<GroupId> = reader
        .group_list(9, false)?
        .into_iter()
        .map(|g| GroupId::new(g.id))
        .collect();
    apply_mark_filter(
        reader,
        candidates,
        kind,
        negated,
        Some(&all_groups),
        cached_gm,
    )
}

fn load_cached_gm<'a>(
    reader: &StoreReader,
    slot: &'a mut Option<GlobalMarks>,
) -> Result<&'a GlobalMarks, IndexError> {
    if slot.is_none() {
        *slot = Some(reader.load_global_marks()?);
    }
    slot.as_ref().ok_or_else(|| {
        IndexError::InvalidInput("failed to load global marks".into())
    })
}

fn compile_tantivy_clauses(
    schema: &IndexSchema,
    reader: &StoreReader,
    clauses: &[&Clause],
    scope: &SearchScope,
    mode: SearchMode,
) -> Result<Box<dyn Query>, IndexError> {
    let mut subqueries: Vec<(Occur, Box<dyn Query>)> = Vec::new();
    let mut has_positive = false;

    if !matches!(scope, SearchScope::All) {
        subqueries
            .push((Occur::Must, build_scope_query(schema, scope)));
        has_positive = true;
    }

    for clause in clauses {
        let occur = if clause.negated {
            Occur::MustNot
        } else {
            has_positive = true;
            Occur::Must
        };
        let q = compile_atom(schema, reader, &clause.atom, mode)?;
        subqueries.push((occur, q));
    }

    if subqueries.is_empty() {
        return Ok(Box::new(AllQuery));
    }
    if !has_positive {
        subqueries.push((Occur::Must, Box::new(AllQuery)));
    }
    Ok(Box::new(BooleanQuery::new(subqueries)))
}

fn build_scope_query(
    schema: &IndexSchema,
    scope: &SearchScope,
) -> Box<dyn Query> {
    match scope {
        SearchScope::All => Box::new(AllQuery),
        SearchScope::Server(sid) => {
            let Ok(v) = u64::try_from(sid.get()) else {
                return Box::new(EmptyQuery);
            };
            Box::new(TermQuery::new(
                Term::from_field_u64(schema.server, v),
                IndexRecordOption::Basic,
            ))
        }
        SearchScope::Groups(groups) => {
            let mut terms = Vec::new();
            for g in groups {
                if let Ok(v) = u64::try_from(g.get()) {
                    terms.push((
                        Occur::Should,
                        Box::new(TermQuery::new(
                            Term::from_field_u64(schema.group, v),
                            IndexRecordOption::Basic,
                        )) as Box<dyn Query>,
                    ));
                }
            }
            if terms.is_empty() {
                Box::new(EmptyQuery)
            } else {
                Box::new(BooleanQuery::new(terms))
            }
        }
    }
}

fn compile_atom(
    schema: &IndexSchema,
    reader: &StoreReader,
    atom: &Atom,
    mode: SearchMode,
) -> Result<Box<dyn Query>, IndexError> {
    match atom {
        Atom::Text {
            target,
            value,
            phrase,
        } => Ok(compile_text_atom(
            schema, target, value, *phrase, mode,
        )),
        Atom::Group(pat) => {
            let gids = reader.group_ids_matching_pattern(pat)?;
            if gids.is_empty() {
                return Ok(Box::new(EmptyQuery));
            }
            Ok(build_scope_query(schema, &SearchScope::Groups(gids)))
        }
        Atom::DateRange { lo, hi } => {
            let lower = lo.map_or(Bound::Unbounded, |v| {
                Bound::Included(Term::from_field_i64(schema.date, v))
            });
            let upper = hi.map_or(Bound::Unbounded, |v| {
                Bound::Included(Term::from_field_i64(schema.date, v))
            });
            Ok(Box::new(RangeQuery::new(lower, upper)))
        }
        Atom::HasClass(bit) => Ok(Box::new(TermQuery::new(
            Term::from_field_u64(schema.mclass, *bit),
            IndexRecordOption::Basic,
        ))),
        Atom::Mid(_) | Atom::Mark(_) => Ok(Box::new(AllQuery)),
    }
}

fn compile_text_atom(
    schema: &IndexSchema,
    target: &TextFieldTarget,
    value: &str,
    phrase: bool,
    mode: SearchMode,
) -> Box<dyn Query> {
    let mut fields: Vec<(Field, FieldKind)> = Vec::new();
    match target {
        TextFieldTarget::Subject => {
            fields.push((schema.subject, FieldKind::TextPos));
        }
        TextFieldTarget::From => {
            fields.push((schema.from, FieldKind::Addr));
        }
        TextFieldTarget::To => {
            fields.push((schema.to, FieldKind::Addr));
        }
        TextFieldTarget::Body => {
            fields.push((schema.body, FieldKind::TextPos));
            fields.push((schema.ident, FieldKind::Ident));
        }
        TextFieldTarget::Ident => {
            fields.push((schema.ident, FieldKind::Ident));
        }
        TextFieldTarget::Headers => {
            fields.push((schema.subject, FieldKind::TextPos));
            fields.push((schema.from, FieldKind::Addr));
            fields.push((schema.to, FieldKind::Addr));
        }
        TextFieldTarget::Any => match mode {
            SearchMode::General => {
                fields.push((schema.subject, FieldKind::TextPos));
                fields.push((schema.from, FieldKind::Addr));
                fields.push((schema.to, FieldKind::Addr));
                fields.push((schema.body, FieldKind::TextPos));
                fields.push((schema.ident, FieldKind::Ident));
            }
            SearchMode::BodyOnly => {
                fields.push((schema.body, FieldKind::TextPos));
                fields.push((schema.ident, FieldKind::Ident));
            }
            SearchMode::HeadersOnly => {
                fields.push((schema.subject, FieldKind::TextPos));
                fields.push((schema.from, FieldKind::Addr));
                fields.push((schema.to, FieldKind::Addr));
            }
        },
    }

    let mut branches: Vec<(Occur, Box<dyn Query>)> = Vec::new();
    for (field, kind) in fields {
        if let Some(q) = build_field_query(field, kind, value, phrase)
        {
            branches.push((Occur::Should, q));
        }
    }
    if branches.is_empty() {
        Box::new(EmptyQuery)
    } else if branches.len() == 1 {
        branches.pop().map_or_else(
            || Box::new(EmptyQuery) as Box<dyn Query>,
            |(_, q)| q,
        )
    } else {
        Box::new(BooleanQuery::new(branches))
    }
}

#[derive(Debug, Clone, Copy)]
enum FieldKind {
    TextPos,
    Addr,
    Ident,
}

fn build_field_query(
    field: Field,
    kind: FieldKind,
    value: &str,
    phrase: bool,
) -> Option<Box<dyn Query>> {
    let terms = match kind {
        FieldKind::TextPos => analyze_text_terms(value),
        FieldKind::Addr => analyze_addr_terms(value),
        FieldKind::Ident => analyze_ident_terms(value),
    };
    if terms.is_empty() {
        return None;
    }
    if terms.len() == 1 {
        return Some(Box::new(TermQuery::new(
            Term::from_field_text(field, &terms[0]),
            IndexRecordOption::Basic,
        )));
    }
    // Use PhraseQuery for quoted phrases and multi-bigram CJK runs
    // on positional text fields (`subject`, `body`).
    let is_cjk_phrase = matches!(kind, FieldKind::TextPos)
        && value.chars().any(|c| (c as u32) >= 0x3040);
    if matches!(kind, FieldKind::TextPos) && (phrase || is_cjk_phrase)
    {
        let phrase_terms: Vec<Term> = terms
            .iter()
            .map(|t| Term::from_field_text(field, t))
            .collect();
        return Some(Box::new(PhraseQuery::new(phrase_terms)));
    }
    let subs: Vec<(Occur, Box<dyn Query>)> = terms
        .iter()
        .map(|t| {
            (
                Occur::Must,
                Box::new(TermQuery::new(
                    Term::from_field_text(field, t),
                    IndexRecordOption::Basic,
                )) as Box<dyn Query>,
            )
        })
        .collect();
    Some(Box::new(BooleanQuery::new(subs)))
}

/// Count candidate articles lacking the required index tier.
fn count_unindexed(
    searcher: &Searcher,
    schema: &IndexSchema,
    scope: &SearchScope,
    within_aids: Option<&RoaringBitmap>,
    need_body_tier: bool,
) -> Result<usize, IndexError> {
    if let Some(within) = within_aids {
        if within.is_empty() {
            return Ok(0);
        }
        let mut covered = RoaringBitmap::new();
        for seg in searcher.segment_readers() {
            let aid_col = seg.fast_fields().u64("aid")?;
            let tier_col = seg.fast_fields().u64("tier")?;
            let max_doc = seg.max_doc();
            for doc in 0..max_doc {
                if seg.is_deleted(doc) {
                    continue;
                }
                let Some(aid_u64) = aid_col.first(doc) else {
                    continue;
                };
                let Ok(aid) = u32::try_from(aid_u64) else {
                    continue;
                };
                if !within.contains(aid) {
                    continue;
                }
                if need_body_tier {
                    let tier = tier_col.first(doc).unwrap_or(0);
                    if tier >= TIER_BODY {
                        covered.insert(aid);
                    }
                } else {
                    covered.insert(aid);
                }
            }
        }
        let total =
            usize::try_from(within.len()).unwrap_or(usize::MAX);
        let cov = usize::try_from(covered.len()).unwrap_or(total);
        return Ok(total.saturating_sub(cov));
    }

    if !need_body_tier {
        return Ok(0);
    }

    // For unscoped/scoped body queries outside `within_view`, count
    // indexed documents in scope whose `tier == TIER_HEADER`.
    let tier_hdr: Box<dyn Query> = Box::new(RangeQuery::new(
        Bound::Included(Term::from_field_u64(
            schema.tier,
            TIER_HEADER,
        )),
        Bound::Included(Term::from_field_u64(
            schema.tier,
            TIER_HEADER,
        )),
    ));
    let q: Box<dyn Query> = match scope {
        SearchScope::All => tier_hdr,
        _ => Box::new(BooleanQuery::new(vec![
            (Occur::Must, build_scope_query(schema, scope)),
            (Occur::Must, tier_hdr),
        ])),
    };
    Ok(searcher.search(&q, &tantivy::collector::Count)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_prefixes_aliases_phrases_and_negation()
    -> Result<(), IndexError> {
        let parsed = parse_search_query(concat!(
            "from:alice@gnu.org s:\"garbage collection\" ",
            "-is:read has:patch date:2026-01..2026-06 ",
            "ident:json_parse_buffer"
        ))?;
        assert!(parsed.needs_body);
        assert_eq!(parsed.branches.len(), 1);
        assert_eq!(parsed.branches[0].len(), 6);
        Ok(())
    }

    #[test]
    fn parse_or_branches_and_gnus_aliases() -> Result<(), IndexError>
    {
        let parsed = parse_search_query(concat!(
            "author:bob mark:unread OR ",
            "recipient:carol since:2026-01-01"
        ))?;
        assert_eq!(parsed.branches.len(), 2);
        assert_eq!(parsed.branches[0].len(), 2);
        assert_eq!(parsed.branches[1].len(), 2);
        Ok(())
    }

    #[test]
    fn rejects_invalid_classifiers_and_unterminated_quotes() {
        assert!(parse_search_query("has:bogus").is_err());
        assert!(parse_search_query("is:nonsense").is_err());
        assert!(parse_search_query("\"unterminated").is_err());
        assert!(parse_search_query("date:..").is_err());
    }
}
