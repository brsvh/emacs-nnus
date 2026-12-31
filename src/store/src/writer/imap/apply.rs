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

//! Per-batch IMAP message insertion, flag delta, and vanished-UID
//! transaction helpers.

use std::collections::{HashMap, HashSet};

use nnus_core::Aid;
use roaring::RoaringBitmap;
use rusqlite::{OptionalExtension, Transaction};

use super::marks::{
    ArchivedEpochMarks, ImapMarkBuffers, apply_initial_sflags,
    apply_sflag_delta, extra_gm_msgid, replace_keywords_in_tx,
};
use super::{ImapFlagChange, ImapNewMessage, ImapSyncBatchResult};
use crate::StoreError;
use crate::hash::mid_hash;
use crate::marks::ArticleMark;
use crate::state::{
    ArticleState, XFLAG_FORGOTTEN, XFLAG_REMOTE_ABSENT,
};
use crate::writer::marks_global::alloc_seq;

pub(super) struct ImapApplyCtx<'a> {
    pub(super) server_id: i64,
    pub(super) group_id: i64,
    pub(super) epoch: i64,
    pub(super) now: i64,
    pub(super) next_aid: &'a mut i64,
    pub(super) next_iq: &'a mut i64,
    pub(super) marks: &'a mut ImapMarkBuffers,
    pub(super) ov_bm: &'a mut RoaringBitmap,
    pub(super) ov_dirty: &'a mut bool,
    pub(super) archived: Option<&'a ArchivedEpochMarks>,
    pub(super) kw_cache: &'a mut HashMap<String, i64>,
    pub(super) affected_aids: &'a mut HashSet<i64>,
    pub(super) res: &'a mut ImapSyncBatchResult,
}

struct ExistingArticle {
    id: i64,
    state: i64,
    xflags: i64,
    loc: Option<i64>,
    extra: Option<String>,
}

pub(super) fn apply_imap_new_messages(
    tx: &Transaction<'_>,
    ctx: &mut ImapApplyCtx<'_>,
    messages: &[ImapNewMessage],
) -> Result<(), StoreError> {
    if messages.is_empty() {
        return Ok(());
    }
    for msg in messages {
        let aid = resolve_or_upsert_imap_article(tx, ctx, msg)?;
        link_imap_group_article(tx, ctx, msg, aid)?;
    }
    Ok(())
}

fn lookup_existing_article(
    tx: &Transaction<'_>,
    mid_h: i64,
    mid: &str,
) -> Result<Option<ExistingArticle>, StoreError> {
    let mut sel = tx.prepare_cached(concat!(
        "SELECT id, state, xflags, loc, extra FROM article ",
        "WHERE mid_h = ?1 AND mid = ?2 LIMIT 1"
    ))?;
    Ok(sel
        .query_row((mid_h, mid), |r| {
            Ok(ExistingArticle {
                id: r.get(0)?,
                state: r.get(1)?,
                xflags: r.get(2)?,
                loc: r.get(3)?,
                extra: r.get(4)?,
            })
        })
        .optional()?)
}

fn resolve_or_upsert_imap_article(
    tx: &Transaction<'_>,
    ctx: &mut ImapApplyCtx<'_>,
    msg: &ImapNewMessage,
) -> Result<i64, StoreError> {
    let mut eff_mid = msg.mid.clone();
    let mut eff_mid_h = msg.mid_h;
    let existing = lookup_existing_article(tx, eff_mid_h, &eff_mid)?;

    // Disambiguate two distinct Gmail messages sharing a broken
    // duplicate RFC Message-ID via their distinct X-GM-MSGID.
    let resolved = match existing {
        Some(row) => {
            if let Some(in_gm) = msg.gm_msgid
                && let Some(ex_gm) =
                    extra_gm_msgid(row.extra.as_deref())
                && ex_gm != in_gm
            {
                eff_mid = format!("gm-{in_gm}@gmail.nnus.invalid");
                eff_mid_h = mid_hash(&eff_mid);
                lookup_existing_article(tx, eff_mid_h, &eff_mid)?
            } else {
                Some(row)
            }
        }
        None => None,
    };

    let overview_st = ArticleState::Overview.as_i64();
    let fetched_st = ArticleState::Fetched.as_i64();
    let clr_flags = !(XFLAG_FORGOTTEN | XFLAG_REMOTE_ABSENT);
    let malformed_bit: i64 =
        if msg.refs_malformed { 1 << 3 } else { 0 };
    let arrived = msg.arrived.or(Some(ctx.now));

    let mut ins_iq = tx.prepare_cached(concat!(
        "INSERT INTO index_queue(seq, aid, op) ",
        "VALUES (?1, ?2, 1)"
    ))?;

    match resolved {
        Some(ex) => {
            ctx.res.rematched_articles += 1;
            if ex.state >= fetched_st && ex.loc.is_some() {
                ctx.res.bodies_reused += 1;
            }
            let needs_upgrade = ex.state < overview_st
                || (ex.xflags & XFLAG_FORGOTTEN) != 0
                || (ex.extra.is_none() && msg.extra.is_some());
            if needs_upgrade {
                let mut upg = tx.prepare_cached(concat!(
                    "UPDATE article SET ",
                    "state = CASE WHEN state < ?1 THEN ?1 ",
                    "  ELSE state END, ",
                    "xflags = xflags & ?2, ",
                    "thread_flags = thread_flags | ?3, ",
                    "date = COALESCE(?4, date), ",
                    "arrived = COALESCE(arrived, ?5), ",
                    "bytes = COALESCE(?6, bytes), ",
                    "subj_h = COALESCE(?7, subj_h), ",
                    "subject = COALESCE(?8, subject), ",
                    "author = COALESCE(?9, author), ",
                    "refs = COALESCE(?10, refs), ",
                    "extra = COALESCE(?11, extra) ",
                    "WHERE id = ?12"
                ))?;
                upg.execute((
                    overview_st,
                    clr_flags,
                    malformed_bit,
                    msg.date,
                    arrived,
                    msg.bytes,
                    msg.subj_h,
                    &msg.subject,
                    &msg.author,
                    msg.refs.as_deref(),
                    msg.extra.as_deref(),
                    ex.id,
                ))?;
                ins_iq.execute((alloc_seq(ctx.next_iq), ex.id))?;
                ctx.res.added_aids.push(Aid::new(ex.id));
            }
            Ok(ex.id)
        }
        None => {
            let id = *ctx.next_aid;
            if u32::try_from(id).is_err() {
                return Err(StoreError::InvalidInput(format!(
                    "aid {id} exceeds u32::MAX"
                )));
            }
            *ctx.next_aid += 1;
            let mut ins = tx.prepare_cached(concat!(
                "INSERT INTO article(",
                "id, mid_h, state, xflags, thread_flags, date, ",
                "arrived, root, bytes, subj_h, mid, subject, ",
                "author, refs, extra",
                ") VALUES (",
                "?1, ?2, ?3, 0, ?4, ?5, ?6, ?1, ?7, ?8, ?9, ?10, ",
                "?11, ?12, ?13",
                ")"
            ))?;
            ins.execute((
                id,
                eff_mid_h,
                overview_st,
                malformed_bit,
                msg.date,
                arrived,
                msg.bytes,
                msg.subj_h,
                &eff_mid,
                &msg.subject,
                &msg.author,
                msg.refs.as_deref(),
                msg.extra.as_deref(),
            ))?;
            ins_iq.execute((alloc_seq(ctx.next_iq), id))?;
            ctx.res.added_aids.push(Aid::new(id));
            Ok(id)
        }
    }
}

fn link_imap_group_article(
    tx: &Transaction<'_>,
    ctx: &mut ImapApplyCtx<'_>,
    msg: &ImapNewMessage,
    aid: i64,
) -> Result<(), StoreError> {
    let mut sel_ga = tx.prepare_cached(concat!(
        "SELECT aid, sflags FROM group_article ",
        "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
    ))?;
    let mut ins_ga = tx.prepare_cached(concat!(
        "INSERT INTO group_article(",
        "grp, epoch, artnum, aid, sflags, modseq",
        ") VALUES (?1, ?2, ?3, ?4, ?5, ?6) ",
        "ON CONFLICT(grp, epoch, artnum) DO UPDATE SET ",
        "sflags = excluded.sflags, ",
        "modseq = COALESCE(excluded.modseq, group_article.modseq)"
    ))?;

    let prev_ga: Option<(i64, i64)> = sel_ga
        .query_row(
            (ctx.group_id, ctx.epoch, i64::from(msg.uid)),
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let modseq_i64 = msg.modseq.and_then(|v| i64::try_from(v).ok());
    ins_ga.execute((
        ctx.group_id,
        ctx.epoch,
        i64::from(msg.uid),
        aid,
        msg.sflags,
        modseq_i64,
    ))?;

    match prev_ga {
        Some((_, old_sflags)) => {
            if apply_sflag_delta(
                ctx.marks, msg.uid, old_sflags, msg.sflags,
            ) {
                ctx.affected_aids.insert(aid);
            }
        }
        None => {
            ctx.res.added += 1;
            if let Some(arch) = ctx.archived
                && let Some(&(old_uid, old_sflags)) =
                    arch.old_aid_to_uid.get(&aid)
            {
                for kind in ArticleMark::ALL {
                    if arch.bitmaps[kind as usize].contains(old_uid) {
                        ctx.marks.set(kind, msg.uid);
                    }
                }
                apply_sflag_delta(
                    ctx.marks, msg.uid, old_sflags, msg.sflags,
                );
            } else {
                apply_initial_sflags(ctx.marks, msg.uid, msg.sflags);
            }
            ctx.affected_aids.insert(aid);
        }
    }

    if ctx.ov_bm.insert(msg.uid) {
        *ctx.ov_dirty = true;
    }
    replace_keywords_in_tx(
        tx,
        ctx.server_id,
        ctx.group_id,
        ctx.epoch,
        msg.uid,
        &msg.keywords,
        ctx.kw_cache,
    )
}

pub(super) fn apply_imap_flag_updates(
    tx: &Transaction<'_>,
    ctx: &mut ImapApplyCtx<'_>,
    updates: &[ImapFlagChange],
) -> Result<(), StoreError> {
    if updates.is_empty() {
        return Ok(());
    }
    let mut sel = tx.prepare_cached(concat!(
        "SELECT aid, sflags FROM group_article ",
        "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
    ))?;
    let mut upd = tx.prepare_cached(concat!(
        "UPDATE group_article SET ",
        "sflags = ?1, modseq = COALESCE(?2, modseq) ",
        "WHERE grp = ?3 AND epoch = ?4 AND artnum = ?5"
    ))?;

    for item in updates {
        let existing: Option<(i64, i64)> = sel
            .query_row(
                (ctx.group_id, ctx.epoch, i64::from(item.uid)),
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((aid, old_sflags)) = existing else {
            continue;
        };
        let modseq_i64 =
            item.modseq.and_then(|v| i64::try_from(v).ok());
        upd.execute((
            item.sflags,
            modseq_i64,
            ctx.group_id,
            ctx.epoch,
            i64::from(item.uid),
        ))?;
        if apply_sflag_delta(
            ctx.marks,
            item.uid,
            old_sflags,
            item.sflags,
        ) {
            ctx.affected_aids.insert(aid);
        }
        if let Some(ref kws) = item.keywords {
            replace_keywords_in_tx(
                tx,
                ctx.server_id,
                ctx.group_id,
                ctx.epoch,
                item.uid,
                kws,
                ctx.kw_cache,
            )?;
        }
        ctx.res.flags_updated += 1;
    }
    Ok(())
}

pub(super) fn apply_imap_vanished(
    tx: &Transaction<'_>,
    ctx: &mut ImapApplyCtx<'_>,
    vanished_uids: &[u32],
) -> Result<(), StoreError> {
    if vanished_uids.is_empty() {
        return Ok(());
    }
    let mut sel = tx.prepare_cached(concat!(
        "SELECT aid FROM group_article ",
        "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
    ))?;
    let mut del_kw = tx.prepare_cached(concat!(
        "DELETE FROM group_article_kw ",
        "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
    ))?;
    let mut del_ga = tx.prepare_cached(concat!(
        "DELETE FROM group_article ",
        "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
    ))?;

    for &uid in vanished_uids {
        let aid_opt: Option<i64> = sel
            .query_row(
                (ctx.group_id, ctx.epoch, i64::from(uid)),
                |r| r.get(0),
            )
            .optional()?;
        let Some(aid) = aid_opt else {
            continue;
        };
        del_kw.execute((ctx.group_id, ctx.epoch, i64::from(uid)))?;
        del_ga.execute((ctx.group_id, ctx.epoch, i64::from(uid)))?;
        ctx.marks.clear_all(uid);
        if ctx.ov_bm.remove(uid) {
            *ctx.ov_dirty = true;
        }
        ctx.affected_aids.insert(aid);
        ctx.res.vanished += 1;
    }
    Ok(())
}
