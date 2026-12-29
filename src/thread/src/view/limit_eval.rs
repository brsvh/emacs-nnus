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

//! Summary limit evaluators for marks, unread/age filters,
//! singletons, dormant articles, thread inclusion, and Gnus display
//! predicates.

use std::collections::{HashMap, HashSet};

use nnus_core::Aid;
use nnus_store::StoreReader;
use serde_json::Value;

use super::limit::simplify_subject;
use super::targets::ProcessMarkState;
use crate::{
    HeaderSlab, MFLAG_DORMANT, MFLAG_EXPIRABLE, MFLAG_FORWARDED,
    MFLAG_KILLED, MFLAG_PERSISTENT, MFLAG_REPLIED, MFLAG_SAVED,
    MFLAG_SPARSE, MFLAG_TICKED, MFLAG_UNREAD, MFLAG_UNSEEN,
    SnapshotEntry, ThreadError, ThreadSnapshot, ViewMode,
};

/// Primary Gnus mark character for `(entry, mflags)`.
#[must_use]
pub const fn primary_mark_char(
    entry: SnapshotEntry,
    mflags: u16,
) -> char {
    if (mflags & MFLAG_SPARSE) != 0 || entry.artnum == 0 {
        'Q'
    } else if (mflags & MFLAG_TICKED) != 0 {
        '!'
    } else if (mflags & MFLAG_DORMANT) != 0 {
        '?'
    } else if (mflags & MFLAG_EXPIRABLE) != 0 {
        'E'
    } else if (mflags & MFLAG_KILLED) != 0 {
        'K'
    } else if (mflags & MFLAG_UNREAD) != 0 {
        ' '
    } else {
        'R'
    }
}

/// Evaluate `/ m` and `/ M` (Gnus mark character filter).
#[must_use]
pub fn eval_marks_limit(
    snap: &ThreadSnapshot,
    process: &ProcessMarkState,
    marks: &str,
    exclude: bool,
) -> Vec<bool> {
    let chars: Vec<char> = marks.chars().collect();
    let mut keep = Vec::with_capacity(snap.len());
    for (idx, &e) in snap.entries().iter().enumerate() {
        let mf = snap.mflags_at(idx);
        let prim = primary_mark_char(e, mf);
        let hit = chars.iter().any(|&c| match c {
            'R' | 'r' | 'O' | 'C' => prim == 'R',
            'A' => (mf & MFLAG_REPLIED) != 0,
            'F' => (mf & MFLAG_FORWARDED) != 0,
            'S' => (mf & MFLAG_SAVED) != 0,
            '.' => (mf & MFLAG_UNSEEN) != 0,
            '#' => process.is_marked(e.aid),
            '*' => (mf & MFLAG_PERSISTENT) != 0,
            other => prim == other,
        });
        keep.push(if exclude { !hit } else { hit });
    }
    keep
}

/// Evaluate `/ u` and `x` (`gnus-summary-limit-to-unread`).
///
/// When `strict` is `false`, excludes read/killed/expirable/sparse
/// articles (keeping unread, ticked `!`, and dormant `?`).  When
/// `strict` is `true` (`C-u`), keeps strictly pure unread (`' '`).
#[must_use]
pub fn eval_unread_limit(
    snap: &ThreadSnapshot,
    strict: bool,
) -> Vec<bool> {
    let mut keep = Vec::with_capacity(snap.len());
    for (idx, &e) in snap.entries().iter().enumerate() {
        let mf = snap.mflags_at(idx);
        let prim = primary_mark_char(e, mf);
        let hit = if strict {
            prim == ' '
        } else {
            matches!(prim, ' ' | '!' | '?')
        };
        keep.push(hit);
    }
    keep
}

/// Evaluate `/ t` (`gnus-summary-limit-to-age`).
///
/// Matches Emacs Gnus midnight-delimited semantics: when `younger` is
/// `false` (default), retains articles older than or equal to
/// `cutoff_ts` (`date <= cutoff_ts`); when `younger` is `true`
/// (`C-u`), retains articles strictly younger (`date > cutoff_ts`).
#[must_use]
pub fn eval_age_limit(
    snap: &ThreadSnapshot,
    cutoff_ts: i64,
    younger: bool,
) -> Vec<bool> {
    let mut keep = Vec::with_capacity(snap.len());
    for &e in snap.entries() {
        if e.artnum == 0 || e.date <= 0 {
            keep.push(false);
            continue;
        }
        let is_younger = e.date > cutoff_ts;
        keep.push(if younger { is_younger } else { !is_younger });
    }
    keep
}

/// Evaluate `/ S` (`gnus-summary-limit-to-singletons`).
#[must_use]
pub fn eval_singletons_limit(
    snap: &ThreadSnapshot,
    non_singletons: bool,
) -> Vec<bool> {
    let entries = snap.entries();
    let n = entries.len();
    let mut keep = vec![false; n];
    if snap.mode == ViewMode::Flat {
        let mut counts: HashMap<u32, usize> = HashMap::new();
        for e in entries {
            *counts.entry(e.root).or_insert(0) += 1;
        }
        for (i, e) in entries.iter().enumerate() {
            let sz = counts.get(&e.root).copied().unwrap_or(0);
            keep[i] = if non_singletons { sz > 1 } else { sz == 1 };
        }
        return keep;
    }

    let mut start = 0usize;
    while start < n {
        let mut end = start + 1;
        while end < n && entries[end].depth > 0 {
            end += 1;
        }
        let sz = end - start;
        let want = if non_singletons { sz > 1 } else { sz == 1 };
        if want {
            for slot in &mut keep[start..end] {
                *slot = true;
            }
        }
        start = end;
    }
    keep
}

/// Evaluate `/ c` (`gnus-summary-limit-exclude-childless-dormant`)
/// bottom-up so chains of childless dormant articles are also hidden.
#[must_use]
pub fn eval_exclude_childless_dormant(
    snap: &ThreadSnapshot,
) -> Vec<bool> {
    let entries = snap.entries();
    let n = entries.len();
    let mut keep = vec![false; n];
    let mut has_kept_child: HashSet<u32> = HashSet::new();
    for i in (0..n).rev() {
        let e = entries[i];
        let is_dormant = (snap.mflags_at(i) & MFLAG_DORMANT) != 0;
        if !is_dormant || has_kept_child.contains(&e.aid) {
            keep[i] = true;
            if e.parent != 0 {
                has_kept_child.insert(e.parent);
            }
        }
    }
    keep
}

/// Evaluate `/ D` (`gnus-summary-limit-include-dormant`) over
/// `base_snap`, returning `None` when `base_snap` contains no dormant
/// articles.
#[must_use]
pub fn eval_include_dormant(
    base_snap: &ThreadSnapshot,
    current_snap: &ThreadSnapshot,
) -> Option<Vec<bool>> {
    let mut any_dormant = false;
    let mut keep = Vec::with_capacity(base_snap.len());
    for (idx, &e) in base_snap.entries().iter().enumerate() {
        let is_dormant =
            (base_snap.mflags_at(idx) & MFLAG_DORMANT) != 0;
        if is_dormant {
            any_dormant = true;
        }
        let in_cur = current_snap
            .index_of(Aid::new(i64::from(e.aid)))
            .is_some();
        keep.push(in_cur || is_dormant);
    }
    any_dormant.then_some(keep)
}

/// Evaluate `/ T` (`gnus-summary-limit-include-thread`) over
/// `base_snap`, uniting the current article's thread and any articles
/// in `base_snap` sharing its simplified subject (merged with
/// `current_snap` unless `thread_only` is `true`).
///
/// # Errors
///
/// Returns [`ThreadError`] if `current_aid` is not present or SQLite
/// subject lookup fails.
pub fn eval_include_thread(
    base_snap: &ThreadSnapshot,
    current_snap: &ThreadSnapshot,
    slab: Option<&HeaderSlab>,
    reader: &StoreReader,
    current_aid: u32,
    thread_only: bool,
) -> Result<Vec<bool>, ThreadError> {
    let Some(base_idx) =
        base_snap.index_of(Aid::new(i64::from(current_aid)))
    else {
        return Err(ThreadError::InvalidArg(format!(
            "article {current_aid} is not in this view"
        )));
    };
    let entries = base_snap.entries();
    let target_root = entries[base_idx].root;

    // Locate the contiguous top-level thread span in `base_snap`.
    let (span_lo, span_hi) = if base_snap.mode == ViewMode::Threaded {
        let mut lo = base_idx;
        while lo > 0 && entries[lo].depth > 0 {
            lo -= 1;
        }
        let mut hi = lo + 1;
        while hi < entries.len() && entries[hi].depth > 0 {
            hi += 1;
        }
        (lo, hi)
    } else {
        (0, 0)
    };

    // Determine simplified subject of `current_aid`.
    let cur_subj = if let Some(sb) = slab
        && let Some(s) = sb.subject(current_aid)
    {
        s.to_owned()
    } else {
        reader.article_subject(current_aid)?.unwrap_or_default()
    };
    let target_simple = simplify_subject(&cur_subj);

    let mut subj_matches: HashSet<u32> = HashSet::new();
    if !target_simple.is_empty() {
        if let Some(sb) = slab {
            for (slot, &aid) in sb.aids().iter().enumerate() {
                if simplify_subject(sb.subject_at(slot))
                    == target_simple
                {
                    subj_matches.insert(aid);
                }
            }
        } else {
            reader.for_each_group_header_fields(
                base_snap.group_id,
                base_snap.epoch,
                false,
                |aid, subj, _, _| {
                    if simplify_subject(subj) == target_simple {
                        subj_matches.insert(aid);
                    }
                },
            )?;
        }
    }

    let mut keep = Vec::with_capacity(entries.len());
    for (idx, &e) in entries.iter().enumerate() {
        let in_span = base_snap.mode == ViewMode::Threaded
            && idx >= span_lo
            && idx < span_hi;
        let in_thread = in_span
            || e.root == target_root
            || subj_matches.contains(&e.aid);
        let in_cur = !thread_only
            && current_snap
                .index_of(Aid::new(i64::from(e.aid)))
                .is_some();
        keep.push(in_thread || in_cur);
    }
    Ok(keep)
}

/// Evaluate a declarative `display` group parameter predicate (`/ p`)
/// over `snap`.
///
/// Accepts `"all"`, `"default"`, integer `N` (last `N` rows if
/// positive, first `|N|` rows if negative), atomic mark names
/// (`"unread"`, `"read"`, `"ticked"`, `"dormant"`, `"unseen"`,
/// `"replied"`, `"forwarded"`, `"saved"`, `"expirable"`, `"killed"`,
/// `"persistent"`), and boolean combinators `["not", P]`,
/// `["and", P...]`, `["or", P...]` (or equivalent JSON objects).
///
/// # Errors
///
/// Returns [`ThreadError::InvalidArg`] for malformed predicates.
pub fn eval_display_predicate(
    snap: &ThreadSnapshot,
    pred: &Value,
) -> Result<Vec<bool>, ThreadError> {
    let entries = snap.entries();
    let n = entries.len();
    if let Some(num) = pred.as_i64() {
        let mut keep = vec![false; n];
        if num > 0 {
            let take = usize::try_from(num).unwrap_or(n).min(n);
            for slot in &mut keep[n - take..] {
                *slot = true;
            }
        } else if num < 0 {
            let take = usize::try_from(num.unsigned_abs())
                .unwrap_or(n)
                .min(n);
            for slot in &mut keep[..take] {
                *slot = true;
            }
        }
        return Ok(keep);
    }

    if let Some(s) = pred.as_str() {
        if s.eq_ignore_ascii_case("all") {
            return Ok(vec![true; n]);
        }
        if s.eq_ignore_ascii_case("default") {
            let mut unread_roots: HashSet<u32> = HashSet::new();
            for (idx, e) in entries.iter().enumerate() {
                let mf = snap.mflags_at(idx);
                if (mf & MFLAG_UNREAD) != 0
                    && (mf & MFLAG_DORMANT) == 0
                {
                    unread_roots.insert(e.root);
                }
            }
            let mut keep = Vec::with_capacity(n);
            for (idx, e) in entries.iter().enumerate() {
                let mf = snap.mflags_at(idx);
                let hit = if (mf & MFLAG_TICKED) != 0 {
                    true
                } else if (mf & MFLAG_DORMANT) != 0 {
                    unread_roots.contains(&e.root)
                } else {
                    (mf & MFLAG_UNREAD) != 0
                };
                keep.push(hit);
            }
            return Ok(keep);
        }
    }

    let mut keep = Vec::with_capacity(n);
    for (idx, &e) in entries.iter().enumerate() {
        let mf = snap.mflags_at(idx);
        keep.push(eval_display_pred_row(pred, e, mf)?);
    }
    Ok(keep)
}

fn eval_display_pred_row(
    pred: &Value,
    entry: SnapshotEntry,
    mflags: u16,
) -> Result<bool, ThreadError> {
    match pred {
        Value::Bool(b) => Ok(*b),
        Value::String(s) => match s.to_ascii_lowercase().as_str() {
            "all" | "t" => Ok(true),
            "none" | "nil" => Ok(false),
            "unread" => Ok((mflags & MFLAG_UNREAD) != 0
                && (mflags & MFLAG_SPARSE) == 0),
            "read" => Ok(entry.artnum > 0
                && (mflags & MFLAG_UNREAD) == 0
                && (mflags & (MFLAG_TICKED | MFLAG_DORMANT)) == 0),
            "ticked" | "tick" => Ok((mflags & MFLAG_TICKED) != 0),
            "dormant" => Ok((mflags & MFLAG_DORMANT) != 0),
            "unseen" => Ok((mflags & MFLAG_UNSEEN) != 0),
            "seen" => Ok((mflags & MFLAG_UNSEEN) == 0),
            "replied" | "reply" => Ok((mflags & MFLAG_REPLIED) != 0),
            "forwarded" => Ok((mflags & MFLAG_FORWARDED) != 0),
            "saved" => Ok((mflags & MFLAG_SAVED) != 0),
            "expirable" | "expire" => {
                Ok((mflags & MFLAG_EXPIRABLE) != 0)
            }
            "killed" => Ok((mflags & MFLAG_KILLED) != 0),
            "persistent" | "cached" => {
                Ok((mflags & MFLAG_PERSISTENT) != 0)
            }
            other => Err(ThreadError::InvalidArg(format!(
                "unsupported display predicate '{other}'"
            ))),
        },
        Value::Array(items) => {
            let Some(op) = items.first().and_then(Value::as_str)
            else {
                return Err(ThreadError::InvalidArg(
                    "display predicate array must start with operator"
                        .to_owned(),
                ));
            };
            match op.to_ascii_lowercase().as_str() {
                "not" => {
                    if items.len() != 2 {
                        return Err(ThreadError::InvalidArg(
                            "display 'not' takes 1 argument"
                                .to_owned(),
                        ));
                    }
                    Ok(!eval_display_pred_row(
                        &items[1], entry, mflags,
                    )?)
                }
                "and" => {
                    for sub in &items[1..] {
                        if !eval_display_pred_row(sub, entry, mflags)?
                        {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                }
                "or" => {
                    for sub in &items[1..] {
                        if eval_display_pred_row(sub, entry, mflags)?
                        {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
                other => Err(ThreadError::InvalidArg(format!(
                    "unsupported display operator '{other}'"
                ))),
            }
        }
        Value::Object(map) if map.len() == 1 => {
            let Some((k, v)) = map.iter().next() else {
                return Ok(false);
            };
            match k.to_ascii_lowercase().as_str() {
                "not" => {
                    Ok(!eval_display_pred_row(v, entry, mflags)?)
                }
                "and" => {
                    let Some(arr) = v.as_array() else {
                        return Err(ThreadError::InvalidArg(
                            "display 'and' expects an array"
                                .to_owned(),
                        ));
                    };
                    for sub in arr {
                        if !eval_display_pred_row(sub, entry, mflags)?
                        {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                }
                "or" => {
                    let Some(arr) = v.as_array() else {
                        return Err(ThreadError::InvalidArg(
                            "display 'or' expects an array"
                                .to_owned(),
                        ));
                    };
                    for sub in arr {
                        if eval_display_pred_row(sub, entry, mflags)?
                        {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
                other => Err(ThreadError::InvalidArg(format!(
                    "unsupported display operator '{other}'"
                ))),
            }
        }
        _ => Err(ThreadError::InvalidArg(
            "invalid display predicate value".to_owned(),
        )),
    }
}
