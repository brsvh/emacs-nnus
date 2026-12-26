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

//! Incremental SQL-backed JWZ thread stitching and I1–I3 invariant
//! verification (§4.2).

use std::collections::{HashMap, HashSet};

use nnus_core::{Aid, ServerId};
use nnus_store::{
    ImportBatchResult, OverviewRow, StoreError, StoreWriter,
    is_reply_subject, mid_hash,
};
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::Serialize;

use crate::ThreadError;
use crate::flags::{
    SUBJECT_FALLBACK_WINDOW_SECS, THREAD_FLAG_CYCLE_BROKEN,
    THREAD_FLAG_PROVISIONAL_PARENT, THREAD_FLAG_REFS_INCONSISTENT,
    THREAD_FLAG_REFS_MALFORMED, THREAD_FLAG_SUBJECT_FALLBACK,
    decode_refs_hashes, folder_allows_subject_fallback,
};

const MAX_SUBTREE_WALK: usize = 100_000;

/// Result of checking thread invariants I1, I2, and I3 across
/// `message`.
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
    pub phantoms: i64,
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
    pub phantoms_created: usize,
    /// Authoritative overrides of previously provisional edges.
    pub provisional_overrides: usize,
    /// Cyclic candidates dropped.
    pub cycles_broken: usize,
    /// Messages linked via bounded 30-day subject fallback.
    pub subject_fallbacks: usize,
}

/// Sole write entry point that transitions `message.parent` from
/// `NULL` to `parent_aid`, maintaining invariants I1–I3 (§4.2).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] if any query or update fails.
pub fn link_parent(
    tx: &Transaction<'_>,
    child_aid: i64,
    parent_aid: i64,
    provisional: bool,
) -> Result<bool, StoreError> {
    let mut sel_child = tx.prepare_cached(
        "SELECT parent, thread_flags FROM article WHERE id = ?1",
    )?;
    let (cur_parent, cur_flags): (Option<i64>, i64) = sel_child
        .query_row([child_aid], |r| Ok((r.get(0)?, r.get(1)?)))?;
    if cur_parent.is_some() {
        return Ok(false);
    }

    let mut sel_root = tx.prepare_cached(
        "SELECT COALESCE(root, id) FROM article WHERE id = ?1",
    )?;
    let parent_root: i64 =
        sel_root.query_row([parent_aid], |r| r.get(0))?;
    if parent_root == child_aid {
        let mut set_cyc = tx.prepare_cached(concat!(
            "UPDATE article SET thread_flags = thread_flags | ?1 ",
            "WHERE id = ?2"
        ))?;
        set_cyc.execute((THREAD_FLAG_CYCLE_BROKEN, child_aid))?;
        return Ok(false);
    }

    let new_flags = if provisional {
        cur_flags | THREAD_FLAG_PROVISIONAL_PARENT
    } else {
        cur_flags
    };
    let mut upd_par = tx.prepare_cached(concat!(
        "UPDATE article SET parent = ?1, thread_flags = ?2 ",
        "WHERE id = ?3"
    ))?;
    upd_par.execute((parent_aid, new_flags, child_aid))?;

    let mut upd_root = tx.prepare_cached(
        "UPDATE article SET root = ?1 WHERE root = ?2",
    )?;
    upd_root.execute((parent_root, child_aid))?;
    Ok(true)
}

/// Detach `child_aid` from its current parent and reset
/// `root = child` across `child_aid` and all its descendants (§4.2).
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] if any update fails.
pub fn unlink_parent(
    tx: &Transaction<'_>,
    child_aid: i64,
) -> Result<(), StoreError> {
    let mut clr = tx.prepare_cached(
        "UPDATE article SET parent = NULL WHERE id = ?1",
    )?;
    clr.execute([child_aid])?;

    let mut cte = tx.prepare_cached(concat!(
        "WITH RECURSIVE sub(id) AS (",
        "SELECT ?1 UNION ALL ",
        "SELECT m.id FROM article m JOIN sub ON m.parent = sub.id",
        ") UPDATE article SET root = ?1 WHERE id IN sub"
    ))?;
    cte.execute([child_aid])?;
    Ok(())
}

/// Return true if `cand_aid` is equal to `ancestor_aid` or lies in
/// its descendant subtree.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on query failure.
pub fn is_in_subtree(
    tx: &Transaction<'_>,
    cand_aid: i64,
    ancestor_aid: i64,
) -> Result<bool, StoreError> {
    let mut sel = tx
        .prepare_cached("SELECT parent FROM article WHERE id = ?1")?;
    let mut cur = Some(cand_aid);
    for _ in 0..MAX_SUBTREE_WALK {
        let Some(node) = cur else {
            return Ok(false);
        };
        if node == ancestor_aid {
            return Ok(true);
        }
        cur = sel
            .query_row([node], |r| r.get::<_, Option<i64>>(0))
            .optional()?
            .flatten();
    }
    Ok(true)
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

/// Incrementally stitch a batch of already-imported [`OverviewRow`]s
/// through the single-writer SQLite engine, creating `Phantom`
/// ancestors as needed and maintaining invariants I1–I3.
///
/// # Errors
///
/// Returns [`ThreadError`] if SQLite or channel execution fails.
pub fn stitch_overview_batch(
    writer: &StoreWriter,
    account: ServerId,
    rows: &[OverviewRow],
) -> Result<StitchReport, ThreadError> {
    if rows.is_empty() {
        return Ok(StitchReport::default());
    }

    let items: Vec<StitchItem> = rows
        .iter()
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
        .collect();
    let acct_id = account.get();

    let report = writer.with_write_tx(move |tx| {
        stitch_items_in_tx(tx, acct_id, &items)
    })?;
    Ok(report)
}

/// Import a batch of [`OverviewRow`]s via [`StoreWriter`] and then
/// stitch them incrementally.
///
/// # Errors
///
/// Returns [`ThreadError`] if either import or stitching fails.
pub fn import_and_stitch_overviews(
    writer: &StoreWriter,
    account: ServerId,
    rows: Vec<OverviewRow>,
) -> Result<(ImportBatchResult, StitchReport), ThreadError> {
    let items: Vec<StitchItem> = rows
        .iter()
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
        .collect();

    let import_res = writer.import_overviews(account, rows)?;
    let acct_id = account.get();
    let stitch_res = writer.with_write_tx(move |tx| {
        stitch_items_in_tx(tx, acct_id, &items)
    })?;
    Ok((import_res, stitch_res))
}

fn stitch_items_in_tx(
    tx: &Transaction<'_>,
    account_id: i64,
    items: &[StitchItem],
) -> Result<StitchReport, StoreError> {
    let mut report = StitchReport::default();
    let mut next_aid: i64 = tx.query_row(
        "SELECT COALESCE(MAX(id), 0) + 1 FROM article",
        [],
        |r| r.get(0),
    )?;
    let mut folder_cache: HashMap<String, (i64, i64, bool)> =
        HashMap::new();

    // Resolve all batch aids upfront so not-yet-stitched `state > 0`
    // members in the same batch receive `provisional_parent` during
    // Step 2 chain completion (matching `rethread_in_tx`).
    let mut resolved: Vec<(i64, &StitchItem)> =
        Vec::with_capacity(items.len());
    let mut batch_aids: HashSet<i64> =
        HashSet::with_capacity(items.len());
    {
        let mut sel = tx.prepare_cached(concat!(
            "SELECT id FROM article ",
            "WHERE mid_h = ?1 AND mid = ?2"
        ))?;
        for item in items {
            if let Some(aid) = sel
                .query_row((item.mid_h, &item.mid), |r| {
                    r.get::<_, i64>(0)
                })
                .optional()?
            {
                batch_aids.insert(aid);
                resolved.push((aid, item));
            }
        }
    }
    let mut stitched_aids: HashSet<i64> =
        HashSet::with_capacity(resolved.len());

    for (aid, item) in resolved {
        stitched_aids.insert(aid);
        report.messages_stitched += 1;

        // Ensure root is initialized for I2 before linking.
        {
            let mut fix_root = tx.prepare_cached(concat!(
                "UPDATE article SET root = id ",
                "WHERE id = ?1 AND root IS NULL"
            ))?;
            fix_root.execute([aid])?;
        }

        if item.refs_malformed {
            let mut set_malf = tx.prepare_cached(concat!(
                "UPDATE article ",
                "SET thread_flags = thread_flags | ?1 ",
                "WHERE id = ?2"
            ))?;
            set_malf.execute((THREAD_FLAG_REFS_MALFORMED, aid))?;
        }

        // Step 1: resolve/create Phantom rows for all valid refs.
        let mut ref_aids = Vec::with_capacity(item.ref_mids.len());
        let mut ref_hashes = Vec::with_capacity(item.ref_mids.len());
        for rm in &item.ref_mids {
            let rh = mid_hash(rm);
            let (ra, created) =
                resolve_or_insert_phantom(tx, rh, rm, &mut next_aid)?;
            if created {
                report.phantoms_created += 1;
            }
            ref_aids.push(ra);
            ref_hashes.push(rh);
        }

        // Step 2: chain completion with provisional flag on
        // headerless nodes (phantoms, forgotten) and not-yet-stitched
        // members of this batch.
        for pair in ref_aids.windows(2) {
            let par_a = pair[0];
            let child_a = pair[1];
            let (child_state, child_xflags): (i64, i64) = {
                let mut sel_st = tx.prepare_cached(
                    "SELECT state, xflags FROM article WHERE id = ?1",
                )?;
                sel_st.query_row([child_a], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
            };
            let lacks_headers = child_state == 0
                || (child_state == 1
                    && (child_xflags & (1 << 2)) != 0);
            let provisional = lacks_headers
                || (batch_aids.contains(&child_a)
                    && !stitched_aids.contains(&child_a));
            let _ = link_parent(tx, child_a, par_a, provisional)?;
        }

        // Step 3: authoritative parent attachment + v1.2 override.
        let (cur_par, cur_tf): (Option<i64>, i64) = {
            let mut sel = tx.prepare_cached(concat!(
                "SELECT parent, thread_flags FROM article ",
                "WHERE id = ?1"
            ))?;
            sel.query_row([aid], |r| Ok((r.get(0)?, r.get(1)?)))?
        };

        if (cur_tf & THREAD_FLAG_PROVISIONAL_PARENT) != 0
            && let Some(prev_par) = cur_par
        {
            let mut auth_par = None;
            for &cand in ref_aids.iter().rev() {
                if !is_in_subtree(tx, cand, aid)? {
                    auth_par = Some(cand);
                    break;
                }
                let mut set_cyc = tx.prepare_cached(concat!(
                    "UPDATE article ",
                    "SET thread_flags = thread_flags | ?1 ",
                    "WHERE id = ?2"
                ))?;
                set_cyc.execute((THREAD_FLAG_CYCLE_BROKEN, aid))?;
                report.cycles_broken += 1;
            }
            if let Some(target) = auth_par {
                let clr_mask = !THREAD_FLAG_PROVISIONAL_PARENT;
                if target == prev_par {
                    let mut clr = tx.prepare_cached(concat!(
                        "UPDATE article ",
                        "SET thread_flags = thread_flags & ?1 ",
                        "WHERE id = ?2"
                    ))?;
                    clr.execute((clr_mask, aid))?;
                } else {
                    unlink_parent(tx, aid)?;
                    let mut clr = tx.prepare_cached(concat!(
                        "UPDATE article ",
                        "SET thread_flags = thread_flags & ?1 ",
                        "WHERE id = ?2"
                    ))?;
                    clr.execute((clr_mask, aid))?;
                    let _ = link_parent(tx, aid, target, false)?;
                    report.provisional_overrides += 1;
                }
            }
        } else if cur_par.is_none() {
            for &cand in ref_aids.iter().rev() {
                let before_cyc = {
                    let mut sel = tx.prepare_cached(concat!(
                        "SELECT thread_flags FROM article ",
                        "WHERE id = ?1"
                    ))?;
                    sel.query_row([aid], |r| r.get::<_, i64>(0))?
                };
                if link_parent(tx, aid, cand, false)? {
                    break;
                }
                let after_cyc = {
                    let mut sel = tx.prepare_cached(concat!(
                        "SELECT thread_flags FROM article ",
                        "WHERE id = ?1"
                    ))?;
                    sel.query_row([aid], |r| r.get::<_, i64>(0))?
                };
                if (after_cyc & THREAD_FLAG_CYCLE_BROKEN)
                    != (before_cyc & THREAD_FLAG_CYCLE_BROKEN)
                {
                    report.cycles_broken += 1;
                }
            }
        }

        // Step 4: bounded 30-day subject fallback.
        let final_par: Option<i64> = {
            let mut sel = tx.prepare_cached(
                "SELECT parent FROM article WHERE id = ?1",
            )?;
            sel.query_row([aid], |r| r.get(0))?
        };
        if ref_aids.is_empty()
            && final_par.is_none()
            && is_reply_subject(&item.subject)
            && let (Some(sh), Some(dt)) = (item.subj_h, item.date)
        {
            let (folder_id, epoch, allow_fb) =
                resolve_folder_policy_cached(
                    tx,
                    account_id,
                    &item.group_name,
                    &mut folder_cache,
                )?;
            if allow_fb {
                let min_dt =
                    dt.saturating_sub(SUBJECT_FALLBACK_WINDOW_SECS);
                let cand: Option<i64> = {
                    let mut sel_fb = tx.prepare_cached(concat!(
                        "SELECT m.id FROM article m ",
                        "JOIN group_article mb ON mb.aid = m.id ",
                        "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
                        "AND m.refs IS NULL AND m.subj_h = ?3 ",
                        "AND m.date >= ?4 AND m.date < ?5 ",
                        "AND m.id <> ?6 ",
                        "ORDER BY m.date DESC, m.mid DESC LIMIT 1"
                    ))?;
                    sel_fb
                        .query_row(
                            (folder_id, epoch, sh, min_dt, dt, aid),
                            |r| r.get(0),
                        )
                        .optional()?
                };
                if let Some(par_cand) = cand
                    && link_parent(tx, aid, par_cand, false)?
                {
                    let mut set_fb = tx.prepare_cached(concat!(
                        "UPDATE article ",
                        "SET thread_flags = thread_flags | ?1 ",
                        "WHERE id = ?2"
                    ))?;
                    set_fb.execute((
                        THREAD_FLAG_SUBJECT_FALLBACK,
                        aid,
                    ))?;
                    report.subject_fallbacks += 1;
                }
            }
        }

        // Step 7: non-blocking References chain consistency check.
        if !ref_hashes.is_empty()
            && let Some(par_aid) = {
                let mut sel = tx.prepare_cached(
                    "SELECT parent FROM article WHERE id = ?1",
                )?;
                sel.query_row([aid], |r| r.get::<_, Option<i64>>(0))?
            }
        {
            let (p_state, p_refs): (i64, Option<Vec<u8>>) = {
                let mut sel = tx.prepare_cached(
                    "SELECT state, refs FROM article WHERE id = ?1",
                )?;
                sel.query_row([par_aid], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
            };
            if p_state > 0
                && let Some(p_blob) = p_refs
            {
                let parent_hashes = decode_refs_hashes(Some(&p_blob));
                let expected_prefix =
                    &ref_hashes[..ref_hashes.len() - 1];
                if parent_hashes.as_slice() != expected_prefix {
                    let mut set_inc = tx.prepare_cached(concat!(
                        "UPDATE article ",
                        "SET thread_flags = thread_flags | ?1 ",
                        "WHERE id = ?2"
                    ))?;
                    set_inc.execute((
                        THREAD_FLAG_REFS_INCONSISTENT,
                        aid,
                    ))?;
                }
            }
        }
    }

    Ok(report)
}

/// Healed phantom/article payload for §4.2 step 6 incremental
/// re-stitching (creating new upper phantoms and overriding
/// `provisional_parent`).
#[derive(Debug, Clone)]
pub struct HealedStitchItem {
    /// Upgraded article identifier.
    pub aid: Aid,
    /// Ordered, deduplicated normalized `References ∪ In-Reply-To`
    /// `Message-ID`s.
    pub ref_mids: Vec<String>,
    /// True if raw reference headers contained malformed tokens.
    pub refs_malformed: bool,
}

/// Stitch one or more newly healed messages (§4.2 step 6 + steps
/// 1–3 & 7), overriding `provisional_parent` edges and updating all
/// descendant `root` values cleanly.
///
/// # Errors
///
/// Returns [`ThreadError`] if SQLite or channel execution fails.
pub fn stitch_healed_messages(
    writer: &StoreWriter,
    items: &[HealedStitchItem],
) -> Result<StitchReport, ThreadError> {
    if items.is_empty() {
        return Ok(StitchReport::default());
    }
    let owned = items.to_vec();
    let rep = writer
        .with_write_tx(move |tx| stitch_healed_in_tx(tx, &owned))?;
    Ok(rep)
}

fn stitch_healed_in_tx(
    tx: &Transaction<'_>,
    items: &[HealedStitchItem],
) -> Result<StitchReport, StoreError> {
    let mut report = StitchReport::default();
    let mut next_aid: i64 = tx.query_row(
        "SELECT COALESCE(MAX(id), 0) + 1 FROM article",
        [],
        |r| r.get(0),
    )?;

    let batch_aids: HashSet<i64> =
        items.iter().map(|it| it.aid.get()).collect();
    let mut stitched_aids: HashSet<i64> =
        HashSet::with_capacity(items.len());

    for item in items {
        let aid = item.aid.get();
        stitched_aids.insert(aid);
        report.messages_stitched += 1;

        if item.refs_malformed {
            let mut set_malf = tx.prepare_cached(concat!(
                "UPDATE article ",
                "SET thread_flags = thread_flags | ?1 ",
                "WHERE id = ?2"
            ))?;
            set_malf.execute((THREAD_FLAG_REFS_MALFORMED, aid))?;
        }

        // Step 1: resolve/insert Phantom rows for all valid refs.
        let mut ref_aids = Vec::with_capacity(item.ref_mids.len());
        let mut ref_hashes = Vec::with_capacity(item.ref_mids.len());
        for rm in &item.ref_mids {
            let rh = mid_hash(rm);
            let (ra, created) =
                resolve_or_insert_phantom(tx, rh, rm, &mut next_aid)?;
            if created {
                report.phantoms_created += 1;
            }
            if ra != aid {
                ref_aids.push(ra);
                ref_hashes.push(rh);
            }
        }

        // Step 2: chain completion with provisional flag on
        // headerless nodes (phantoms, forgotten) and not-yet-stitched
        // members of this batch.
        for pair in ref_aids.windows(2) {
            let par_a = pair[0];
            let child_a = pair[1];
            let (child_state, child_xflags): (i64, i64) = {
                let mut sel_st = tx.prepare_cached(
                    "SELECT state, xflags FROM article WHERE id = ?1",
                )?;
                sel_st.query_row([child_a], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
            };
            let lacks_headers = child_state == 0
                || (child_state == 1
                    && (child_xflags & (1 << 2)) != 0);
            let provisional = lacks_headers
                || (batch_aids.contains(&child_a)
                    && !stitched_aids.contains(&child_a));
            let _ = link_parent(tx, child_a, par_a, provisional)?;
        }

        // Step 3: authoritative parent attachment + v1.2 override.
        let (cur_par, cur_tf): (Option<i64>, i64) = {
            let mut sel = tx.prepare_cached(concat!(
                "SELECT parent, thread_flags FROM article ",
                "WHERE id = ?1"
            ))?;
            sel.query_row([aid], |r| Ok((r.get(0)?, r.get(1)?)))?
        };

        if (cur_tf & THREAD_FLAG_PROVISIONAL_PARENT) != 0
            && let Some(prev_par) = cur_par
        {
            let mut auth_par = None;
            for &cand in ref_aids.iter().rev() {
                if !is_in_subtree(tx, cand, aid)? {
                    auth_par = Some(cand);
                    break;
                }
                let mut set_cyc = tx.prepare_cached(concat!(
                    "UPDATE article ",
                    "SET thread_flags = thread_flags | ?1 ",
                    "WHERE id = ?2"
                ))?;
                set_cyc.execute((THREAD_FLAG_CYCLE_BROKEN, aid))?;
                report.cycles_broken += 1;
            }
            if let Some(target) = auth_par {
                let clr_mask = !THREAD_FLAG_PROVISIONAL_PARENT;
                if target == prev_par {
                    let mut clr = tx.prepare_cached(concat!(
                        "UPDATE article ",
                        "SET thread_flags = thread_flags & ?1 ",
                        "WHERE id = ?2"
                    ))?;
                    clr.execute((clr_mask, aid))?;
                } else {
                    unlink_parent(tx, aid)?;
                    let mut clr = tx.prepare_cached(concat!(
                        "UPDATE article ",
                        "SET thread_flags = thread_flags & ?1 ",
                        "WHERE id = ?2"
                    ))?;
                    clr.execute((clr_mask, aid))?;
                    let _ = link_parent(tx, aid, target, false)?;
                    report.provisional_overrides += 1;
                }
            }
        } else if cur_par.is_none() {
            for &cand in ref_aids.iter().rev() {
                if link_parent(tx, aid, cand, false)? {
                    break;
                }
            }
        }

        // Step 7: non-blocking References chain consistency check.
        if !ref_hashes.is_empty()
            && let Some(par_aid) = {
                let mut sel = tx.prepare_cached(
                    "SELECT parent FROM article WHERE id = ?1",
                )?;
                sel.query_row([aid], |r| r.get::<_, Option<i64>>(0))?
            }
        {
            let (p_state, p_refs): (i64, Option<Vec<u8>>) = {
                let mut sel = tx.prepare_cached(
                    "SELECT state, refs FROM article WHERE id = ?1",
                )?;
                sel.query_row([par_aid], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
            };
            if p_state > 0
                && let Some(p_blob) = p_refs
            {
                let parent_hashes = decode_refs_hashes(Some(&p_blob));
                let expected_prefix =
                    &ref_hashes[..ref_hashes.len() - 1];
                if parent_hashes.as_slice() != expected_prefix {
                    let mut set_inc = tx.prepare_cached(concat!(
                        "UPDATE article ",
                        "SET thread_flags = thread_flags | ?1 ",
                        "WHERE id = ?2"
                    ))?;
                    set_inc.execute((
                        THREAD_FLAG_REFS_INCONSISTENT,
                        aid,
                    ))?;
                }
            }
        }
    }

    Ok(report)
}

fn resolve_or_insert_phantom(
    tx: &Transaction<'_>,
    mh: i64,
    mid: &str,
    next_aid: &mut i64,
) -> Result<(i64, bool), StoreError> {
    let existing: Option<i64> = {
        let mut sel = tx.prepare_cached(concat!(
            "SELECT id FROM article ",
            "WHERE mid_h = ?1 AND mid = ?2"
        ))?;
        sel.query_row((mh, mid), |r| r.get(0)).optional()?
    };
    if let Some(id) = existing {
        return Ok((id, false));
    }
    let assigned = *next_aid;
    *next_aid += 1;
    let mut ins = tx.prepare_cached(concat!(
        "INSERT INTO article(",
        "id, mid_h, state, xflags, thread_flags, root, mid",
        ") VALUES (?1, ?2, 0, 0, 0, ?1, ?3)"
    ))?;
    ins.execute((assigned, mh, mid))?;
    Ok((assigned, true))
}

fn resolve_folder_policy_cached(
    tx: &Transaction<'_>,
    account_id: i64,
    folder_name: &str,
    cache: &mut HashMap<String, (i64, i64, bool)>,
) -> Result<(i64, i64, bool), StoreError> {
    if let Some(&triple) = cache.get(folder_name) {
        return Ok(triple);
    }
    let mut sel = tx.prepare_cached(concat!(
        "SELECT id, epoch, params FROM group_info ",
        "WHERE server = ?1 AND name = ?2"
    ))?;
    let row: Option<(i64, i64, Option<String>)> = sel
        .query_row((account_id, folder_name), |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .optional()?;
    let triple = match row {
        Some((gid, ep, pol)) => {
            (gid, ep, folder_allows_subject_fallback(pol.as_deref()))
        }
        None => (0, 0, false),
    };
    cache.insert(folder_name.to_owned(), triple);
    Ok(triple)
}

/// Verify tree invariants I1–I3 and collect threading diagnostics on
/// `conn` (read-only connections or write transactions).
///
/// # Errors
///
/// Returns [`ThreadError::Sqlite`] if any query fails.
pub fn verify_thread_invariants(
    conn: &Connection,
) -> Result<InvariantReport, ThreadError> {
    let i1_violations: i64 = conn.query_row(
        concat!(
            "SELECT count(*) FROM article c ",
            "JOIN article p ON c.parent = p.id ",
            "WHERE c.root IS NULL OR p.root IS NULL ",
            "OR c.root <> p.root"
        ),
        [],
        |r| r.get(0),
    )?;
    let i2_violations: i64 = conn.query_row(
        concat!(
            "SELECT count(*) FROM article ",
            "WHERE parent IS NULL AND (root IS NULL OR root <> id)"
        ),
        [],
        |r| r.get(0),
    )?;
    let i3_violations: i64 = conn.query_row(
        concat!(
            "SELECT count(*) FROM article m ",
            "LEFT JOIN article r ON m.root = r.id ",
            "WHERE r.id IS NULL OR r.parent IS NOT NULL"
        ),
        [],
        |r| r.get(0),
    )?;

    let (
        real_messages,
        phantoms,
        cycles_broken,
        subject_fallbacks,
        refs_inconsistent,
        refs_malformed,
        provisional_parents,
    ) = conn.query_row(
        concat!(
            "SELECT ",
            "COALESCE(SUM(CASE WHEN state > ?6 ",
            "THEN 1 ELSE 0 END), 0), ",
            "COALESCE(SUM(CASE WHEN state = ?6 ",
            "THEN 1 ELSE 0 END), 0), ",
            "COALESCE(SUM(CASE WHEN (thread_flags & ?1) <> 0 ",
            "THEN 1 ELSE 0 END), 0), ",
            "COALESCE(SUM(CASE WHEN (thread_flags & ?2) <> 0 ",
            "THEN 1 ELSE 0 END), 0), ",
            "COALESCE(SUM(CASE WHEN (thread_flags & ?3) <> 0 ",
            "THEN 1 ELSE 0 END), 0), ",
            "COALESCE(SUM(CASE WHEN (thread_flags & ?4) <> 0 ",
            "THEN 1 ELSE 0 END), 0), ",
            "COALESCE(SUM(CASE WHEN (thread_flags & ?5) <> 0 ",
            "THEN 1 ELSE 0 END), 0) ",
            "FROM article"
        ),
        (
            THREAD_FLAG_CYCLE_BROKEN,
            THREAD_FLAG_SUBJECT_FALLBACK,
            THREAD_FLAG_REFS_INCONSISTENT,
            THREAD_FLAG_REFS_MALFORMED,
            THREAD_FLAG_PROVISIONAL_PARENT,
            nnus_store::ArticleState::Sparse.as_i64(),
        ),
        |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        },
    )?;

    Ok(InvariantReport {
        ok: i1_violations == 0
            && i2_violations == 0
            && i3_violations == 0,
        i1_violations,
        i2_violations,
        i3_violations,
        real_messages,
        phantoms,
        cycles_broken,
        subject_fallbacks,
        refs_inconsistent,
        refs_malformed,
        provisional_parents,
    })
}
