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

//! Search query compilation, fast global single-branch execution, and
//! branch-level mark/scope evaluation.

use std::collections::{HashMap, HashSet};
use std::ops::Bound;
use std::sync::Arc;

use nnus_core::GroupId;
use nnus_store::{
    ArticleMark, GlobalMarkKind, GlobalMarks, StoreReader,
};
use roaring::RoaringBitmap;
use tantivy::query::{
    AllQuery, BooleanQuery, EmptyQuery, Occur, PhraseQuery, Query,
    RangeQuery, TermQuery,
};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{Searcher, Term};

use super::collectors::{BitmapAidCollector, BoundedAidCollector};
use super::{
    AidFilter, Atom, Clause, MarkFilterKind, ParsedQuery, SearchMode,
    SearchOutcome, SearchRequest, SearchScope, TextFieldTarget,
};
use crate::IndexError;
use crate::schema::{IndexSchema, TIER_BODY, TIER_HEADER};
use crate::tokenizer::{
    analyze_addr_terms, analyze_ident_terms, analyze_text_terms,
};

struct QueryEvalCtx<'a> {
    searcher: &'a Searcher,
    schema: &'a IndexSchema,
    reader: &'a StoreReader,
    scope: &'a SearchScope,
    scope_groups: Option<&'a [GroupId]>,
    mode: SearchMode,
    within_aids: Option<&'a RoaringBitmap>,
    limit: usize,
    partial: bool,
    unindexed: usize,
    with_scores: bool,
}

fn branch_has_positive_text(branch: &[Clause]) -> bool {
    branch
        .iter()
        .any(|c| !c.negated && matches!(c.atom, Atom::Text { .. }))
}

fn normalize_scores(
    raw: impl IntoIterator<Item = (u32, f32)>,
) -> HashMap<u32, u8> {
    let pairs: Vec<(u32, f32)> = raw
        .into_iter()
        .filter(|&(_, s)| s.is_finite() && s > 0.0)
        .collect();
    let max_s = pairs.iter().map(|&(_, s)| s).fold(0.0_f32, f32::max);
    if max_s <= 0.0 {
        return HashMap::new();
    }
    let mut out = HashMap::with_capacity(pairs.len());
    for (aid, s) in pairs {
        let pct = ((s / max_s) * 100.0).round().clamp(1.0, 100.0);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "clamped strictly into 1.0..=100.0"
        )]
        let score_u8 = pct as u8;
        out.insert(aid, score_u8);
    }
    out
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
            scores: HashMap::new(),
            used_like_fallback: false,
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
                with_scores: false,
            },
        )?;
        let aids: Vec<u32> =
            items.into_iter().map(|(a, _, _)| a).collect();
        return Ok(SearchOutcome {
            truncated: total > aids.len(),
            total_matches: total,
            aids,
            partial,
            unindexed,
            scores: HashMap::new(),
            used_like_fallback: false,
        });
    }

    let with_scores = req.compute_scores
        && parsed
            .branches
            .iter()
            .any(|b| branch_has_positive_text(b));
    let ctx = QueryEvalCtx {
        searcher,
        schema,
        reader,
        scope: &req.scope,
        scope_groups: scope_groups.as_deref(),
        mode: req.mode,
        within_aids: within_bm,
        limit,
        partial,
        unindexed,
        with_scores,
    };

    // Fast path: single branch with global scope, no `mid:` clauses,
    // and at most one `global_marks`-backed `is:*` predicate
    // (`is:unread`, `is:read`, `is:ticked`, `is:dormant`,
    // `is:persistent`).  Checks bitmaps directly inside the Tantivy
    // fast-field collector with zero per-doc heap sift-downs.
    if parsed.branches.len() == 1
        && matches!(req.scope, SearchScope::All)
        && let Some(fast) =
            try_fast_global_single_branch(&ctx, &parsed.branches[0])?
    {
        return Ok(fast);
    }

    // General path supporting arbitrary OR branches, `mid:`,
    // `within_aids`, and global or group-scoped `is:*` marks.
    let mut union_dates: Vec<(u32, i64)> = Vec::new();
    let mut union_seen = RoaringBitmap::new();
    let mut union_scores: HashMap<u32, f32> = HashMap::new();
    let mut cached_gm: Option<GlobalMarks> = None;

    for branch in &parsed.branches {
        let (branch_bm, branch_dates) =
            eval_branch(&ctx, branch, &mut cached_gm)?;
        for (aid, date, sc) in branch_dates {
            if branch_bm.contains(aid) {
                if union_seen.insert(aid) {
                    union_dates.push((aid, date));
                }
                if ctx.with_scores && sc.is_finite() && sc > 0.0 {
                    union_scores
                        .entry(aid)
                        .and_modify(|prev| *prev = prev.max(sc))
                        .or_insert(sc);
                }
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
    let scores =
        if ctx.with_scores {
            normalize_scores(aids.iter().filter_map(|&a| {
                union_scores.get(&a).map(|&s| (a, s))
            }))
        } else {
            HashMap::new()
        };

    Ok(SearchOutcome {
        aids,
        total_matches,
        truncated,
        partial,
        unindexed,
        scores,
        used_like_fallback: false,
    })
}

fn try_fast_global_single_branch(
    ctx: &QueryEvalCtx<'_>,
    branch: &[Clause],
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
        let gm = ctx.reader.load_global_marks()?;
        let bm = gm.bitmap(gm_kind);
        let want_in = if negated {
            !positive_in_bm
        } else {
            positive_in_bm
        };
        match (want_in, ctx.within_aids) {
            (true, Some(w)) => (Some(Arc::new(bm & w)), None),
            (true, None) => (Some(Arc::new(bm.clone())), None),
            (false, Some(w)) => (Some(Arc::new(w - bm)), None),
            (false, None) => (None, Some(Arc::new(bm.clone()))),
        }
    } else {
        (ctx.within_aids.map(|w| Arc::new(w.clone())), None)
    };

    let tq = compile_tantivy_clauses(
        ctx.schema,
        ctx.reader,
        &non_mark,
        &SearchScope::All,
        ctx.mode,
        ctx.with_scores,
    )?;
    let (items, total) = ctx.searcher.search(
        tq.as_ref(),
        &BoundedAidCollector {
            limit: ctx.limit,
            include_filter: include_bm,
            exclude_filter: exclude_bm,
            with_scores: ctx.with_scores,
        },
    )?;
    let scores = if ctx.with_scores {
        normalize_scores(items.iter().map(|&(a, _, s)| (a, s)))
    } else {
        HashMap::new()
    };
    let aids: Vec<u32> =
        items.into_iter().map(|(a, _, _)| a).collect();
    Ok(Some(SearchOutcome {
        truncated: total > aids.len(),
        total_matches: total,
        aids,
        partial: ctx.partial,
        unindexed: ctx.unindexed,
        scores,
        used_like_fallback: false,
    }))
}

type BranchEval = (RoaringBitmap, Vec<(u32, i64, f32)>);

fn eval_branch(
    ctx: &QueryEvalCtx<'_>,
    branch: &[Clause],
    cached_gm: &mut Option<GlobalMarks>,
) -> Result<BranchEval, IndexError> {
    let (
        searcher,
        schema,
        reader,
        scope,
        scope_groups,
        mode,
        within_aids,
    ) = (
        ctx.searcher,
        ctx.schema,
        ctx.reader,
        ctx.scope,
        ctx.scope_groups,
        ctx.mode,
        ctx.within_aids,
    );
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

    let branch_scores =
        ctx.with_scores && branch_has_positive_text(branch);
    let tq = compile_tantivy_clauses(
        schema,
        reader,
        &tantivy_clauses,
        scope,
        mode,
        branch_scores,
    )?;
    let (mut bm, dates) = searcher.search(
        tq.as_ref(),
        &BitmapAidCollector {
            within: eff_within.map(Arc::new),
            with_scores: branch_scores,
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
    with_scores: bool,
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
        let q = compile_atom(
            schema,
            reader,
            &clause.atom,
            mode,
            with_scores && !clause.negated,
        )?;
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
    with_scores: bool,
) -> Result<Box<dyn Query>, IndexError> {
    match atom {
        Atom::Text {
            target,
            value,
            phrase,
        } => Ok(compile_text_atom(
            schema,
            target,
            value,
            *phrase,
            mode,
            with_scores,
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
    with_scores: bool,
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
        if let Some(q) =
            build_field_query(field, kind, value, phrase, with_scores)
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
    with_scores: bool,
) -> Option<Box<dyn Query>> {
    let terms = match kind {
        FieldKind::TextPos => analyze_text_terms(value),
        FieldKind::Addr => analyze_addr_terms(value),
        FieldKind::Ident => analyze_ident_terms(value),
    };
    if terms.is_empty() {
        return None;
    }
    let rec_opt = if with_scores && matches!(kind, FieldKind::TextPos)
    {
        IndexRecordOption::WithFreqs
    } else {
        IndexRecordOption::Basic
    };
    if terms.len() == 1 {
        return Some(Box::new(TermQuery::new(
            Term::from_field_text(field, &terms[0]),
            rec_opt,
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
                    rec_opt,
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
