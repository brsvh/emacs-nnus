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

//! Incremental JWZ thread stitching and I1–I3 invariant verification
//! backed by [`nnus_store::ThreadWriteTx`].

use std::collections::{HashMap, HashSet};

use nnus_core::{Aid, ServerId};
use nnus_store::{
    ImportBatchResult, OverviewRow, StoreError, StoreReader,
    StoreWriter, ThreadFlagMasks, ThreadInvariantStats,
    ThreadWriteTx, XFLAG_FORGOTTEN, is_reply_subject, mid_hash,
};
use serde::Serialize;

use crate::ThreadError;
use crate::flags::{
    SUBJECT_FALLBACK_WINDOW_SECS, THREAD_FLAG_CYCLE_BROKEN,
    THREAD_FLAG_PROVISIONAL_PARENT, THREAD_FLAG_REFS_INCONSISTENT,
    THREAD_FLAG_REFS_MALFORMED, THREAD_FLAG_SUBJECT_FALLBACK,
    decode_refs_hashes, group_allows_subject_fallback,
};

const MAX_SUBTREE_WALK: usize = 100_000;

/// Result of checking thread invariants I1, I2, and I3 across
/// `article`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct InvariantReport {
    /// True iff all three invariants (`i1 == 0`, `i2 == 0`,
    /// `i3 == 0`) hold.
    pub ok: bool,
    /// Violators of I1 (`parent(x) = y => root(x) = root(y)`).
    pub i1_violations: i64,
    /// Violators of I2 (`parent(x) IS NULL => root(x) = x`).
    pub i2_violations: i64,
    /// Violators of I3 (nodes whose `root` is not itself a root,
    /// catching any disconnected cycles).
    pub i3_violations: i64,
    /// Total real (`state > 0`) messages.
    pub real_messages: i64,
    /// Total live sparse ancestor rows (`ArticleState::Sparse`).
    pub sparse: i64,
    /// Count of messages with `cycle_broken` set.
    pub cycles_broken: i64,
    /// Count of messages linked via 30-day subject fallback.
    pub subject_fallbacks: i64,
    /// Count of messages with `refs_inconsistent` set.
    pub refs_inconsistent: i64,
    /// Count of messages with `refs_malformed` set.
    pub refs_malformed: i64,
    /// Count of nodes currently carrying `provisional_parent`.
    pub provisional_parents: i64,
}

/// Summary returned after incrementally stitching one batch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StitchReport {
    /// Messages processed in this batch.
    pub messages_stitched: usize,
    /// New sparse ancestor rows (`ArticleState::Sparse`) created.
    pub sparse_created: usize,
    /// Authoritative overrides of previously provisional edges.
    pub provisional_overrides: usize,
    /// Cyclic candidates dropped.
    pub cycles_broken: usize,
    /// Messages linked via bounded 30-day subject fallback.
    pub subject_fallbacks: usize,
}

/// Referred article payload for incremental thread stitching
/// (creating new upper sparse rows and overriding
/// `provisional_parent`).
#[derive(Debug, Clone)]
pub struct ReferredStitchItem {
    /// Upgraded article identifier.
    pub aid: Aid,
    /// Ordered, deduplicated normalized `References ∪ In-Reply-To`
    /// `Message-ID`s.
    pub ref_mids: Vec<String>,
    /// True if raw reference headers contained malformed tokens.
    pub refs_malformed: bool,
}

/// Sole write entry point that transitions `article.parent` from
/// `NULL` to `parent_aid`, maintaining tree invariants.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] if any query or update fails.
pub fn link_parent(
    tx: &ThreadWriteTx<'_>,
    child_aid: i64,
    parent_aid: i64,
    provisional: bool,
) -> Result<bool, StoreError> {
    let prov = provisional.then_some(THREAD_FLAG_PROVISIONAL_PARENT);
    tx.link_parent(
        child_aid,
        parent_aid,
        prov,
        THREAD_FLAG_CYCLE_BROKEN,
    )
}

/// Detach `child_aid` from its current parent and reset
/// `root = child_aid` across `child_aid` and all its descendants.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] if any update fails.
pub fn unlink_parent(
    tx: &ThreadWriteTx<'_>,
    child_aid: i64,
) -> Result<(), StoreError> {
    tx.unlink_parent(child_aid)
}

/// Return true if `cand_aid` is equal to `ancestor_aid` or lies in
/// its descendant subtree.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on query failure.
pub fn is_in_subtree(
    tx: &ThreadWriteTx<'_>,
    cand_aid: i64,
    ancestor_aid: i64,
) -> Result<bool, StoreError> {
    tx.is_in_subtree(cand_aid, ancestor_aid, MAX_SUBTREE_WALK)
}

struct StitchItem {
    group_name: String,
    mid: String,
    mid_h: i64,
    ref_mids: Vec<String>,
    refs_malformed: bool,
    subject: String,
    subj_h: Option<i64>,
    date: Option<i64>,
}

fn overview_to_stitch_items(rows: &[OverviewRow]) -> Vec<StitchItem> {
    rows.iter()
        .map(|r| StitchItem {
            group_name: r.group_name.clone(),
            mid: r.mid.clone(),
            mid_h: r.mid_h,
            ref_mids: r.ref_mids.clone(),
            refs_malformed: r.refs_malformed,
            subject: r.subject.clone(),
            subj_h: r.subj_h,
            date: r.date,
        })
        .collect()
}

/// Incrementally stitch a batch of already-imported [`OverviewRow`]s
/// through the single-writer SQLite engine, creating `Sparse`
/// ancestors as needed and maintaining invariants I1–I3.
///
/// # Errors
///
/// Returns [`ThreadError`] if store execution fails.
pub fn stitch_overview_batch(
    writer: &StoreWriter,
    server: ServerId,
    rows: &[OverviewRow],
) -> Result<StitchReport, ThreadError> {
    if rows.is_empty() {
        return Ok(StitchReport::default());
    }
    let items = overview_to_stitch_items(rows);
    let sid = server.get();
    Ok(writer.with_thread_tx(move |tx| {
        stitch_items_in_tx(tx, sid, &items)
    })?)
}

/// Import a batch of [`OverviewRow`]s via [`StoreWriter`] and then
/// stitch them incrementally.
///
/// # Errors
///
/// Returns [`ThreadError`] if either import or stitching fails.
pub fn import_and_stitch_overviews(
    writer: &StoreWriter,
    server: ServerId,
    rows: Vec<OverviewRow>,
) -> Result<(ImportBatchResult, StitchReport), ThreadError> {
    let items = overview_to_stitch_items(&rows);
    let import_res = writer.import_overviews(server, rows)?;
    let sid = server.get();
    let stitch_res = writer.with_thread_tx(move |tx| {
        stitch_items_in_tx(tx, sid, &items)
    })?;
    Ok((import_res, stitch_res))
}

/// Stitch one or more newly referred messages into the thread tree
/// (overriding `provisional_parent` edges and updating descendant
/// `root` values cleanly).
///
/// # Errors
///
/// Returns [`ThreadError`] if store execution fails.
pub fn stitch_referred_articles(
    writer: &StoreWriter,
    items: &[ReferredStitchItem],
) -> Result<StitchReport, ThreadError> {
    if items.is_empty() {
        return Ok(StitchReport::default());
    }
    let owned = items.to_vec();
    Ok(writer.with_thread_tx(move |tx| {
        stitch_referred_in_tx(tx, &owned)
    })?)
}

fn stitch_items_in_tx(
    tx: &ThreadWriteTx<'_>,
    server_id: i64,
    items: &[StitchItem],
) -> Result<StitchReport, StoreError> {
    let mut report = StitchReport::default();
    let mut next_aid = tx.max_aid()? + 1;
    let mut group_cache: HashMap<String, (i64, i64, bool)> =
        HashMap::new();

    // Resolve all batch aids upfront so not-yet-stitched `state > 0`
    // members in the same batch receive `provisional_parent` during
    // Step 2 chain completion (matching `rethread_in_tx`).
    let mut resolved = Vec::with_capacity(items.len());
    let mut batch_aids = HashSet::with_capacity(items.len());
    for item in items {
        if let Some(aid) =
            tx.find_aid_by_mid(item.mid_h, &item.mid)?
        {
            batch_aids.insert(aid);
            resolved.push((aid, item));
        }
    }
    let mut stitched_aids = HashSet::with_capacity(resolved.len());

    for (aid, item) in resolved {
        stitched_aids.insert(aid);
        report.messages_stitched += 1;
        tx.ensure_root_initialized(aid)?;

        let mut ctx = StitchBatchCtx {
            batch_aids: &batch_aids,
            stitched_aids: &stitched_aids,
            next_aid: &mut next_aid,
            skip_self: false,
            count_unlinked_cycles: true,
            report: &mut report,
        };
        let (ref_aids, ref_hashes) = resolve_and_stitch_refs(
            tx,
            aid,
            &item.ref_mids,
            item.refs_malformed,
            &mut ctx,
        )?;

        if ref_aids.is_empty() {
            apply_subject_fallback(
                tx,
                server_id,
                aid,
                item,
                &mut group_cache,
                &mut report,
            )?;
        }
        check_parent_refs_consistency(tx, aid, &ref_hashes)?;
    }

    Ok(report)
}

fn stitch_referred_in_tx(
    tx: &ThreadWriteTx<'_>,
    items: &[ReferredStitchItem],
) -> Result<StitchReport, StoreError> {
    let mut report = StitchReport::default();
    let mut next_aid = tx.max_aid()? + 1;
    let batch_aids: HashSet<i64> =
        items.iter().map(|it| it.aid.get()).collect();
    let mut stitched_aids = HashSet::with_capacity(items.len());

    for item in items {
        let aid = item.aid.get();
        stitched_aids.insert(aid);
        report.messages_stitched += 1;

        let mut ctx = StitchBatchCtx {
            batch_aids: &batch_aids,
            stitched_aids: &stitched_aids,
            next_aid: &mut next_aid,
            skip_self: true,
            count_unlinked_cycles: false,
            report: &mut report,
        };
        let (_, ref_hashes) = resolve_and_stitch_refs(
            tx,
            aid,
            &item.ref_mids,
            item.refs_malformed,
            &mut ctx,
        )?;
        check_parent_refs_consistency(tx, aid, &ref_hashes)?;
    }

    Ok(report)
}

struct StitchBatchCtx<'a> {
    batch_aids: &'a HashSet<i64>,
    stitched_aids: &'a HashSet<i64>,
    next_aid: &'a mut i64,
    skip_self: bool,
    count_unlinked_cycles: bool,
    report: &'a mut StitchReport,
}

fn resolve_and_stitch_refs(
    tx: &ThreadWriteTx<'_>,
    aid: i64,
    ref_mids: &[String],
    refs_malformed: bool,
    ctx: &mut StitchBatchCtx<'_>,
) -> Result<(Vec<i64>, Vec<i64>), StoreError> {
    if refs_malformed {
        tx.set_thread_flags(aid, THREAD_FLAG_REFS_MALFORMED)?;
    }

    // Step 1: resolve/create Sparse rows for all valid refs.
    let mut ref_aids = Vec::with_capacity(ref_mids.len());
    let mut ref_hashes = Vec::with_capacity(ref_mids.len());
    for rm in ref_mids {
        let rh = mid_hash(rm);
        let (ra, created) =
            tx.resolve_or_insert_sparse(rh, rm, ctx.next_aid)?;
        if created {
            ctx.report.sparse_created += 1;
        }
        if !ctx.skip_self || ra != aid {
            ref_aids.push(ra);
            ref_hashes.push(rh);
        }
    }

    // Step 2: chain completion with provisional flag on headerless
    // nodes (sparse, forgotten) and not-yet-stitched batch members.
    for pair in ref_aids.windows(2) {
        let (par_a, child_a) = (pair[0], pair[1]);
        let (child_state, child_xflags) =
            tx.article_state_and_xflags(child_a)?;
        let lacks_headers = child_state == 0
            || (child_state == 1
                && (child_xflags & XFLAG_FORGOTTEN) != 0);
        let provisional = lacks_headers
            || (ctx.batch_aids.contains(&child_a)
                && !ctx.stitched_aids.contains(&child_a));
        let _ = link_parent(tx, child_a, par_a, provisional)?;
    }

    // Step 3: authoritative parent attachment and provisional
    // override.
    attach_authoritative_parent(
        tx,
        aid,
        &ref_aids,
        ctx.count_unlinked_cycles,
        ctx.report,
    )?;

    Ok((ref_aids, ref_hashes))
}

fn attach_authoritative_parent(
    tx: &ThreadWriteTx<'_>,
    aid: i64,
    ref_aids: &[i64],
    count_unlinked_cycles: bool,
    report: &mut StitchReport,
) -> Result<(), StoreError> {
    let (cur_par, cur_tf) = tx.article_parent_and_flags(aid)?;

    if (cur_tf & THREAD_FLAG_PROVISIONAL_PARENT) != 0
        && let Some(prev_par) = cur_par
    {
        let mut auth_par = None;
        for &cand in ref_aids.iter().rev() {
            if !is_in_subtree(tx, cand, aid)? {
                auth_par = Some(cand);
                break;
            }
            tx.set_thread_flags(aid, THREAD_FLAG_CYCLE_BROKEN)?;
            report.cycles_broken += 1;
        }
        if let Some(target) = auth_par {
            let clr_mask = !THREAD_FLAG_PROVISIONAL_PARENT;
            if target == prev_par {
                tx.clear_thread_flags(aid, clr_mask)?;
            } else {
                unlink_parent(tx, aid)?;
                tx.clear_thread_flags(aid, clr_mask)?;
                let _ = link_parent(tx, aid, target, false)?;
                report.provisional_overrides += 1;
            }
        }
        return Ok(());
    }

    if cur_par.is_none() {
        for &cand in ref_aids.iter().rev() {
            let before_cyc = if count_unlinked_cycles {
                tx.article_thread_flags(aid)?
            } else {
                0
            };
            if link_parent(tx, aid, cand, false)? {
                break;
            }
            if count_unlinked_cycles {
                let after_cyc = tx.article_thread_flags(aid)?;
                if (after_cyc & THREAD_FLAG_CYCLE_BROKEN)
                    != (before_cyc & THREAD_FLAG_CYCLE_BROKEN)
                {
                    report.cycles_broken += 1;
                }
            }
        }
    }
    Ok(())
}

fn apply_subject_fallback(
    tx: &ThreadWriteTx<'_>,
    server_id: i64,
    aid: i64,
    item: &StitchItem,
    group_cache: &mut HashMap<String, (i64, i64, bool)>,
    report: &mut StitchReport,
) -> Result<(), StoreError> {
    if tx.article_parent(aid)?.is_some()
        || !is_reply_subject(&item.subject)
    {
        return Ok(());
    }
    let (Some(sh), Some(dt)) = (item.subj_h, item.date) else {
        return Ok(());
    };
    let (group_id, epoch, allow_fb) = resolve_group_params_cached(
        tx,
        server_id,
        &item.group_name,
        group_cache,
    )?;
    if !allow_fb {
        return Ok(());
    }
    let min_dt = dt.saturating_sub(SUBJECT_FALLBACK_WINDOW_SECS);
    let cand = tx.find_subject_fallback_parent(
        group_id, epoch, sh, min_dt, dt, aid,
    )?;
    if let Some(par_cand) = cand
        && link_parent(tx, aid, par_cand, false)?
    {
        tx.set_thread_flags(aid, THREAD_FLAG_SUBJECT_FALLBACK)?;
        report.subject_fallbacks += 1;
    }
    Ok(())
}

fn check_parent_refs_consistency(
    tx: &ThreadWriteTx<'_>,
    aid: i64,
    ref_hashes: &[i64],
) -> Result<(), StoreError> {
    if ref_hashes.is_empty() {
        return Ok(());
    }
    let Some(par_aid) = tx.article_parent(aid)? else {
        return Ok(());
    };
    let (p_state, p_refs) = tx.article_state_and_refs(par_aid)?;
    if p_state > 0
        && let Some(p_blob) = p_refs
    {
        let parent_hashes = decode_refs_hashes(Some(&p_blob));
        let expected_prefix = &ref_hashes[..ref_hashes.len() - 1];
        if parent_hashes.as_slice() != expected_prefix {
            tx.set_thread_flags(aid, THREAD_FLAG_REFS_INCONSISTENT)?;
        }
    }
    Ok(())
}

fn resolve_group_params_cached(
    tx: &ThreadWriteTx<'_>,
    server_id: i64,
    group_name: &str,
    cache: &mut HashMap<String, (i64, i64, bool)>,
) -> Result<(i64, i64, bool), StoreError> {
    if let Some(&triple) = cache.get(group_name) {
        return Ok(triple);
    }
    let row = tx.group_id_epoch_params(server_id, group_name)?;
    let triple = match row {
        Some((gid, ep, pol)) => {
            (gid, ep, group_allows_subject_fallback(pol.as_deref()))
        }
        None => (0, 0, false),
    };
    cache.insert(group_name.to_owned(), triple);
    Ok(triple)
}

pub(crate) fn thread_flag_masks() -> ThreadFlagMasks {
    ThreadFlagMasks {
        cycle_broken: THREAD_FLAG_CYCLE_BROKEN,
        subject_fallback: THREAD_FLAG_SUBJECT_FALLBACK,
        refs_inconsistent: THREAD_FLAG_REFS_INCONSISTENT,
        refs_malformed: THREAD_FLAG_REFS_MALFORMED,
        provisional_parent: THREAD_FLAG_PROVISIONAL_PARENT,
    }
}

pub(crate) fn report_from_stats(
    s: ThreadInvariantStats,
) -> InvariantReport {
    InvariantReport {
        ok: s.i1_violations == 0
            && s.i2_violations == 0
            && s.i3_violations == 0,
        i1_violations: s.i1_violations,
        i2_violations: s.i2_violations,
        i3_violations: s.i3_violations,
        real_messages: s.real_messages,
        sparse: s.sparse,
        cycles_broken: s.cycles_broken,
        subject_fallbacks: s.subject_fallbacks,
        refs_inconsistent: s.refs_inconsistent,
        refs_malformed: s.refs_malformed,
        provisional_parents: s.provisional_parents,
    }
}

/// Verify tree invariants I1–I3 inside an open [`ThreadWriteTx`].
///
/// # Errors
///
/// Returns [`StoreError`] if any query fails.
pub(crate) fn verify_thread_invariants_in_tx(
    tx: &ThreadWriteTx<'_>,
) -> Result<InvariantReport, StoreError> {
    let stats = tx.verify_thread_invariants(thread_flag_masks())?;
    Ok(report_from_stats(stats))
}

/// Verify tree invariants I1–I3 and collect threading diagnostics on
/// `reader`.
///
/// # Errors
///
/// Returns [`ThreadError::Store`] if any query fails.
pub fn verify_thread_invariants(
    reader: &StoreReader,
) -> Result<InvariantReport, ThreadError> {
    let stats =
        reader.verify_thread_invariants(thread_flag_masks())?;
    Ok(report_from_stats(stats))
}
