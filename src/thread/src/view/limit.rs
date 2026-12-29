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

//! Composable Summary limit predicate stack (`LimitStack`),
//! subject normalization, and header/extra-JSON regex matching.

use std::borrow::Cow;

use nnus_core::Aid;
use nnus_store::StoreReader;
use regex::RegexBuilder;
use roaring::RoaringBitmap;
use serde_json::Value;

use crate::{HeaderSlab, SnapshotEntry, ThreadError, ThreadSnapshot};

/// Per-row attributes evaluated by [`LimitPred`].
#[derive(Debug, Clone, Copy)]
pub struct LimitRowMeta<'a> {
    /// Snapshot entry for this row.
    pub entry: SnapshotEntry,
    /// Decoded `Subject` string.
    pub subject: &'a str,
    /// Decoded `From` / author display string.
    pub author: &'a str,
    /// Whether this article is read.
    pub read: bool,
    /// Whether this article is ticked (`!`).
    pub ticked: bool,
    /// Whether this article is dormant (`?`).
    pub dormant: bool,
    /// Whether this article is persistent (`*`).
    pub persistent: bool,
    /// Optional article score.
    pub score: i32,
}

/// Composable Summary limit predicate (`/` family).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LimitPred {
    /// Unread articles (`/ u`).
    Unread,
    /// Ticked articles (`/ !`).
    Ticked,
    /// Dormant articles (`/ ?`).
    Dormant,
    /// Persistent articles (`/ *`).
    Persistent,
    /// Case-insensitive substring match on `subject` (`/ s`, `/ /`).
    SubjectContains(String),
    /// Case-insensitive substring match on `author` (`/ a`).
    AuthorContains(String),
    /// Articles whose timestamp is at most `max_age_secs` older than
    /// `now` (`/ t`).
    AgeMaxSecs {
        /// Reference Unix timestamp in seconds.
        now: i64,
        /// Maximum age window in seconds.
        max_age_secs: i64,
    },
    /// Articles with `score >= min_score` (`/ v`).
    MinScore(i32),
    /// Explicit set of matching `aid`s (`/ m`, `/ p`, `/ b`).
    AidSet(RoaringBitmap),
    /// Logical negation (`C-u` exclusion prefix).
    Not(Box<LimitPred>),
}

impl LimitPred {
    /// Evaluate whether `row` satisfies this predicate.
    #[must_use]
    pub fn matches(&self, row: &LimitRowMeta<'_>) -> bool {
        match self {
            Self::Unread => !row.read,
            Self::Ticked => row.ticked,
            Self::Dormant => row.dormant,
            Self::Persistent => row.persistent,
            Self::SubjectContains(needle) => {
                contains_ascii_or_ci(row.subject, needle)
            }
            Self::AuthorContains(needle) => {
                contains_ascii_or_ci(row.author, needle)
            }
            Self::AgeMaxSecs { now, max_age_secs } => {
                row.entry.date > 0
                    && now.saturating_sub(row.entry.date)
                        <= *max_age_secs
            }
            Self::MinScore(min) => row.score >= *min,
            Self::AidSet(bm) => bm.contains(row.entry.aid),
            Self::Not(inner) => !inner.matches(row),
        }
    }
}

fn contains_ascii_or_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle.is_ascii() {
        let nb = needle.as_bytes();
        haystack
            .as_bytes()
            .windows(nb.len())
            .any(|w| w.eq_ignore_ascii_case(nb))
    } else {
        haystack.to_lowercase().contains(&needle.to_lowercase())
    }
}

/// Push/pop Summary limit stack (`/` pushes, `/ w` pops one frame,
/// `C-u / w` pops all frames).
#[derive(Debug, Clone)]
pub struct LimitStack {
    base_len: usize,
    frames: Vec<(LimitPred, Vec<usize>)>,
}

impl LimitStack {
    /// Create an empty limit stack over `base_len` snapshot entries.
    #[must_use]
    pub const fn new(base_len: usize) -> Self {
        Self {
            base_len,
            frames: Vec::new(),
        }
    }

    /// Return the number of active stacked limits.
    #[must_use]
    pub fn depth(&self) -> usize {
        self.frames.len()
    }

    /// Return whether no limit is currently active.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Return the active predicate stack in push order.
    #[must_use]
    pub fn predicates(&self) -> Vec<&LimitPred> {
        self.frames.iter().map(|(p, _)| p).collect()
    }

    /// Return the currently visible base indices.
    #[must_use]
    pub fn visible_indices(&self) -> Cow<'_, [usize]> {
        match self.frames.last() {
            Some((_, indices)) => Cow::Borrowed(indices.as_slice()),
            None => Cow::Owned((0..self.base_len).collect()),
        }
    }

    /// Push a new limit predicate, monotonically narrowing the
    /// currently visible indices using `meta_at`.
    pub fn push<'a, F>(
        &mut self,
        pred: LimitPred,
        mut meta_at: F,
    ) -> &[usize]
    where
        F: FnMut(usize) -> LimitRowMeta<'a>,
    {
        let next: Vec<usize> = match self.frames.last() {
            Some((_, prev)) => prev
                .iter()
                .copied()
                .filter(|&idx| pred.matches(&meta_at(idx)))
                .collect(),
            None => (0..self.base_len)
                .filter(|&idx| pred.matches(&meta_at(idx)))
                .collect(),
        };
        self.frames.push((pred, next));
        match self.frames.last() {
            Some((_, v)) => v.as_slice(),
            None => &[],
        }
    }

    /// Pop the most recently pushed limit (`/ w`), restoring the
    /// exact previous visible index set in O(1).
    pub fn pop(&mut self) -> Option<LimitPred> {
        self.frames.pop().map(|(p, _)| p)
    }

    /// Pop all limits (`C-u / w`), restoring all `0..base_len` rows.
    pub fn pop_all(&mut self) {
        self.frames.clear();
    }
}

/// Target header field for regexp Summary limits (`/ s`, `/ a`,
/// `/ A`, `/ R`, `/ x`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeaderLimitField {
    /// Decoded `Subject` header (`/ /`, `/ s`).
    Subject,
    /// Decoded `From` / author header (`/ a`).
    Author,
    /// `From`, `To`, or `Cc` (`/ A`).
    Address,
    /// `To` or `Cc` only (`/ R`).
    Recipient,
    /// Named extra header in `article.extra` JSON (`/ x`).
    Extra(String),
}

/// Evaluation outcome of a regexp header limit pass.
#[derive(Debug, Clone)]
pub struct LimitEvalOutcome {
    /// Mask aligned 1-to-1 with `snap.entries()`.
    pub keep_mask: Vec<bool>,
    /// Positive match count before any `exclude` inversion.
    pub matched: usize,
    /// Candidate rows with `article.extra IS NULL` (`Address`,
    /// `Recipient`, `Extra`).
    pub unknown: usize,
}

/// Simplify an article subject for thread-matching (`/ T`),
/// stripping leading reply/forward markers and `[list-tag]` prefixes
/// and collapsing ASCII whitespace lowercase.
#[must_use]
pub fn simplify_subject(subject: &str) -> String {
    let mut s = subject.trim();
    loop {
        let lower = s.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("re:") {
            s = s[s.len() - rest.len()..].trim_start();
        } else if let Some(rest) = lower.strip_prefix("fwd:") {
            s = s[s.len() - rest.len()..].trim_start();
        } else if let Some(rest) = lower.strip_prefix("fw:") {
            s = s[s.len() - rest.len()..].trim_start();
        } else if s.starts_with('[')
            && let Some(end) = s.find(']')
            && end > 1
            && end < 48
            && end + 1 < s.len()
        {
            let after = s[end + 1..].trim_start();
            if after.is_empty() {
                break;
            }
            s = after;
        } else {
            break;
        }
    }
    let mut out = String::with_capacity(s.len());
    let mut last_space = true;
    for ch in s.chars() {
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            last_space = false;
        }
    }
    out.trim().to_owned()
}

fn match_extra_json(
    raw: &str,
    field: &HeaderLimitField,
    re: &regex::Regex,
) -> bool {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw)
    else {
        return false;
    };
    match field {
        HeaderLimitField::Address | HeaderLimitField::Recipient => {
            map.iter().any(|(k, v)| {
                (k.eq_ignore_ascii_case("to")
                    || k.eq_ignore_ascii_case("cc"))
                    && v.as_str().is_some_and(|s| re.is_match(s))
            })
        }
        HeaderLimitField::Extra(target) => {
            map.iter().any(|(k, v)| {
                k.eq_ignore_ascii_case(target)
                    && v.as_str().is_some_and(|s| re.is_match(s))
            })
        }
        HeaderLimitField::Subject | HeaderLimitField::Author => false,
    }
}

/// Evaluate a regexp header limit over `snap`, accelerating through
/// `slab` when present and falling back to a single SQLite scan when
/// evicted.
///
/// # Errors
///
/// Returns [`ThreadError::InvalidArg`] on invalid regex syntax or
/// [`ThreadError::Store`] on SQLite query failure.
pub fn eval_header_regex_limit(
    snap: &ThreadSnapshot,
    reader: &StoreReader,
    slab: Option<&HeaderSlab>,
    field: &HeaderLimitField,
    pattern: &str,
    exclude: bool,
    case_fold: bool,
) -> Result<LimitEvalOutcome, ThreadError> {
    let re = RegexBuilder::new(pattern)
        .case_insensitive(case_fold)
        .size_limit(4 * 1024 * 1024)
        .build()
        .map_err(|e| {
            ThreadError::InvalidArg(format!(
                "invalid regexp '{pattern}': {e}"
            ))
        })?;

    let n = snap.len();
    let mut keep_mask = vec![exclude; n];
    let mut matched = 0usize;
    let mut unknown = 0usize;

    if let Some(sb) = slab {
        match field {
            HeaderLimitField::Subject | HeaderLimitField::Author => {
                let is_subj =
                    matches!(field, HeaderLimitField::Subject);
                if n.saturating_mul(4) >= sb.len() {
                    // Linear contiguous scan over slab bytes: hits
                    // only perform O(1) HashMap lookups in `snap`.
                    for (slot, &aid) in sb.aids().iter().enumerate() {
                        let text = if is_subj {
                            sb.subject_at(slot)
                        } else {
                            sb.author_at(slot)
                        };
                        if re.is_match(text)
                            && let Some(idx) = snap
                                .index_of(Aid::new(i64::from(aid)))
                            && snap
                                .entry_at(idx)
                                .is_some_and(|e| e.artnum > 0)
                        {
                            keep_mask[idx] = !exclude;
                            matched += 1;
                        }
                    }
                } else {
                    for (idx, e) in snap.entries().iter().enumerate()
                    {
                        if e.artnum == 0 {
                            continue;
                        }
                        let text = if is_subj {
                            sb.subject(e.aid).unwrap_or("")
                        } else {
                            sb.author(e.aid).unwrap_or("")
                        };
                        if re.is_match(text) {
                            keep_mask[idx] = !exclude;
                            matched += 1;
                        }
                    }
                }
                return Ok(LimitEvalOutcome {
                    keep_mask,
                    matched,
                    unknown,
                });
            }
            HeaderLimitField::Address
            | HeaderLimitField::Recipient
            | HeaderLimitField::Extra(_) => {
                let check_from =
                    matches!(field, HeaderLimitField::Address);
                if check_from && n.saturating_mul(4) >= sb.len() {
                    // Fast linear scan for `From`, then check sparse
                    // `extra` entries.
                    for (slot, &aid) in sb.aids().iter().enumerate() {
                        let from_hit =
                            re.is_match(sb.author_at(slot));
                        let extra_opt = sb.extra(aid);
                        let extra_hit =
                            extra_opt.is_some_and(|raw| {
                                match_extra_json(raw, field, &re)
                            });
                        if let Some(idx) =
                            snap.index_of(Aid::new(i64::from(aid)))
                            && snap
                                .entry_at(idx)
                                .is_some_and(|e| e.artnum > 0)
                        {
                            if extra_opt.is_none() {
                                unknown += 1;
                            }
                            if from_hit || extra_hit {
                                keep_mask[idx] = !exclude;
                                matched += 1;
                            }
                        }
                    }
                } else {
                    for (idx, e) in snap.entries().iter().enumerate()
                    {
                        if e.artnum == 0 {
                            continue;
                        }
                        let extra_opt = sb.extra(e.aid);
                        if extra_opt.is_none() {
                            unknown += 1;
                        }
                        let from_hit = check_from
                            && sb
                                .author(e.aid)
                                .is_some_and(|a| re.is_match(a));
                        let extra_hit =
                            extra_opt.is_some_and(|raw| {
                                match_extra_json(raw, field, &re)
                            });
                        if from_hit || extra_hit {
                            keep_mask[idx] = !exclude;
                            matched += 1;
                        }
                    }
                }
                return Ok(LimitEvalOutcome {
                    keep_mask,
                    matched,
                    unknown,
                });
            }
        }
    }

    // Fallback: single SQLite scan over the group's active epoch.
    reader.for_each_group_header_fields(
        snap.group_id,
        snap.epoch,
        false,
        |aid, subj, auth, extra| {
            let Some(idx) = snap.index_of(Aid::new(i64::from(aid)))
            else {
                return;
            };
            if snap.entry_at(idx).is_none_or(|e| e.artnum == 0) {
                return;
            }
            let hit = match field {
                HeaderLimitField::Subject => re.is_match(subj),
                HeaderLimitField::Author => re.is_match(auth),
                HeaderLimitField::Address => {
                    if extra.is_none() {
                        unknown += 1;
                    }
                    re.is_match(auth)
                        || extra.is_some_and(|raw| {
                            match_extra_json(raw, field, &re)
                        })
                }
                HeaderLimitField::Recipient
                | HeaderLimitField::Extra(_) => {
                    if extra.is_none() {
                        unknown += 1;
                    }
                    extra.is_some_and(|raw| {
                        match_extra_json(raw, field, &re)
                    })
                }
            };
            if hit {
                keep_mask[idx] = !exclude;
                matched += 1;
            }
        },
    )?;

    Ok(LimitEvalOutcome {
        keep_mask,
        matched,
        unknown,
    })
}
