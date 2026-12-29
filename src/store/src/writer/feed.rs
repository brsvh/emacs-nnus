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

//! Transactional syndication feed group upsert, conditional-GET
//! state persistence, and revision-tracked poll commits.
//!
//! # Invariants
//!
//! - **Append-only retention**: entries that roll off a remote feed
//!   window are never deleted from `feed_item` or `group_article`.
//! - **Revision preservation**: when an existing GUID changes
//!   `content_h`, the previous body snapshot is recorded in
//!   `article_rev` (`rev = 1`), the updated body is appended as the
//!   next revision, `XFLAG_HAS_REVISIONS` (`bit 3`) is set, and
//!   `ArticleMark::Read` is preserved unless
//!   `refresh_unread_on_update` is explicitly enabled.
//! - **Group-local marks & single-writer tail**: all `mark` changes
//!   flush through `recalc_global_marks_in_tx` before `COMMIT` and
//!   update in-memory `GlobalMarks` immediately afterwards.

use std::collections::HashSet;

use nnus_core::{Aid, GroupId};
use rusqlite::{OptionalExtension, Transaction};

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use super::marks_global::{
    next_index_seq_in_tx, recalc_global_marks_in_tx,
    write_group_mark_bitmap,
};
use super::pack::upsert_pack_in_tx;
use super::types::{
    FeedGroupUpsert, FeedNewEntry, FeedPollCommit,
    FeedPollCommitResult, FeedStateUpdate, FeedUpdatedEntry,
};
use crate::StoreError;
use crate::marks::ArticleMark;
use crate::recovery::{compute_group_unread, load_group_mark_bitmap};
use crate::schema::{
    BUILTIN_FEEDS_SERVER, BUILTIN_FEEDS_SERVER_KIND,
};
use crate::state::{
    ArticleState, GroupKind, LEVEL_SUBSCRIBED_MAX,
    XFLAG_HAS_REVISIONS, validate_group_level,
};

impl StoreWriter {
    /// Create or update a syndication feed group (`kind = 2`) under
    /// the built-in `"feeds"` (`kind = 'feed'`) server, lazily
    /// creating that server row and any nested topics on demand.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on invalid level, SQLite error, or
    /// closed writer channel.
    pub fn upsert_feed_group(
        &self,
        req: FeedGroupUpsert,
    ) -> Result<GroupId, StoreError> {
        let _ = validate_group_level(req.level)?;
        self.call(|reply| WriteCmd::UpsertFeedGroup { req, reply })
    }

    /// Upsert `feed_state` metadata after a `304 Not Modified`
    /// response or a failed poll backoff update.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn upsert_feed_state(
        &self,
        state: FeedStateUpdate,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpsertFeedState { state, reply })
    }

    /// Atomically commit newly fetched and updated syndication feed
    /// entries after their `.nnpk` `Pool::Cache` frames have been
    /// durably flushed with `fdatasync`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if the group does not exist or SQLite
    /// fails.
    pub fn commit_feed_poll(
        &self,
        commit: FeedPollCommit,
    ) -> Result<FeedPollCommitResult, StoreError> {
        self.call(|reply| WriteCmd::CommitFeedPoll {
            commit: Box::new(commit),
            reply,
        })
    }
}

fn ensure_feeds_server_in_tx(
    tx: &Transaction<'_>,
) -> Result<i64, StoreError> {
    let existing: Option<(i64, String)> = tx
        .query_row(
            "SELECT id, kind FROM server WHERE name = ?1",
            [BUILTIN_FEEDS_SERVER],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    match existing {
        Some((id, kind)) => {
            if kind != BUILTIN_FEEDS_SERVER_KIND {
                return Err(StoreError::InvalidInput(format!(
                    concat!(
                        "server '{}' already exists with ",
                        "kind '{}', expected '{}'"
                    ),
                    BUILTIN_FEEDS_SERVER,
                    kind,
                    BUILTIN_FEEDS_SERVER_KIND
                )));
            }
            Ok(id)
        }
        None => {
            tx.execute(
                concat!(
                    "INSERT INTO server(kind, name, config) ",
                    "VALUES (?1, ?2, '{}')"
                ),
                (BUILTIN_FEEDS_SERVER_KIND, BUILTIN_FEEDS_SERVER),
            )?;
            Ok(tx.last_insert_rowid())
        }
    }
}

fn pick_unique_feed_group_name(
    tx: &Transaction<'_>,
    server_id: i64,
    desired: &str,
    self_gid: Option<i64>,
) -> Result<String, StoreError> {
    let base = {
        let t = desired.trim();
        if t.is_empty() { "feed" } else { t }
    };
    let mut candidate = base.to_owned();
    for suffix in 2..=1000u32 {
        let holder: Option<i64> = tx
            .query_row(
                concat!(
                    "SELECT id FROM group_info ",
                    "WHERE server = ?1 AND name = ?2"
                ),
                (server_id, candidate.as_str()),
                |r| r.get(0),
            )
            .optional()?;
        match holder {
            None => return Ok(candidate),
            Some(id) if Some(id) == self_gid => return Ok(candidate),
            Some(_) => {
                candidate = format!("{base} ({suffix})");
            }
        }
    }
    Ok(format!("{base}-{}", nnus_core::now_unix_secs()))
}

fn attach_topic_path_in_tx(
    tx: &Transaction<'_>,
    gid: i64,
    topic_path: &[String],
) -> Result<(), StoreError> {
    if topic_path.is_empty() {
        return Ok(());
    }
    let mut parent: Option<i64> = None;
    for seg in topic_path {
        let name = seg.trim();
        if name.is_empty() {
            continue;
        }
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM topic WHERE name = ?1",
                [name],
                |r| r.get(0),
            )
            .optional()?;
        let tid = match existing {
            Some(id) => id,
            None => {
                let next_pos: i64 = tx.query_row(
                    concat!(
                        "SELECT COALESCE(MAX(pos), 0) + 1 ",
                        "FROM topic"
                    ),
                    [],
                    |r| r.get(0),
                )?;
                tx.execute(
                    concat!(
                        "INSERT INTO topic(name, parent, pos) ",
                        "VALUES (?1, ?2, ?3)"
                    ),
                    (name, parent, next_pos),
                )?;
                tx.last_insert_rowid()
            }
        };
        parent = Some(tid);
    }
    if let Some(leaf_tid) = parent {
        let next_pos: i64 = tx.query_row(
            concat!(
                "SELECT COALESCE(MAX(pos), 0) + 1 ",
                "FROM group_topic WHERE topic = ?1"
            ),
            [leaf_tid],
            |r| r.get(0),
        )?;
        tx.execute(
            concat!(
                "INSERT OR IGNORE INTO group_topic(grp, topic, pos) ",
                "VALUES (?1, ?2, ?3)"
            ),
            (gid, leaf_tid, next_pos),
        )?;
    }
    Ok(())
}

fn upsert_feed_state_in_tx(
    tx: &Transaction<'_>,
    state: &FeedStateUpdate,
) -> Result<(), StoreError> {
    tx.execute(
        concat!(
            "INSERT INTO feed_state(",
            "grp, etag, last_modified, last_fetch, ",
            "next_fetch, http_status, error",
            ") VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) ",
            "ON CONFLICT(grp) DO UPDATE SET ",
            "etag = excluded.etag, ",
            "last_modified = excluded.last_modified, ",
            "last_fetch = excluded.last_fetch, ",
            "next_fetch = excluded.next_fetch, ",
            "http_status = excluded.http_status, ",
            "error = excluded.error"
        ),
        (
            state.group_id.get(),
            state.etag.as_deref(),
            state.last_modified.as_deref(),
            state.last_fetch,
            state.next_fetch,
            state.http_status,
            state.error.as_deref(),
        ),
    )?;
    Ok(())
}

struct PollCtx<'a> {
    group_id: i64,
    epoch: i64,
    fetched_at: i64,
    next_num: &'a mut i64,
    next_aid: &'a mut i64,
    next_iq: &'a mut i64,
    affected_aids: &'a mut HashSet<i64>,
    ordered_aids: &'a mut Vec<Aid>,
}

fn apply_feed_new_entries(
    tx: &Transaction<'_>,
    entries: &[FeedNewEntry],
    ctx: &mut PollCtx<'_>,
) -> Result<usize, StoreError> {
    if entries.is_empty() {
        return Ok(0);
    }
    let mut find_art = tx.prepare_cached(
        "SELECT id FROM article WHERE mid_h = ?1 AND mid = ?2",
    )?;
    let mut ins_art = tx.prepare_cached(concat!(
        "INSERT INTO article(",
        "id, mid_h, state, xflags, thread_flags, date, arrived, ",
        "parent, root, bytes, lines, mime_class, loc, body_h, ",
        "subj_h, mid, subject, author, refs, extra",
        ") VALUES (",
        "?1, ?2, ?3, 0, 0, ?4, ?5, NULL, ?1, ?6, ?7, ?8, ?9, ?10, ",
        "NULL, ?11, ?12, ?13, NULL, ?14)"
    ))?;
    let mut ins_ga = tx.prepare_cached(concat!(
        "INSERT OR IGNORE INTO group_article(",
        "grp, epoch, artnum, aid, sflags",
        ") VALUES (?1, ?2, ?3, ?4, 0)"
    ))?;
    let mut ins_fi = tx.prepare_cached(concat!(
        "INSERT OR REPLACE INTO feed_item(",
        "grp, guid_h, guid, aid, content_h, updated",
        ") VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
    ))?;
    let mut ins_iq = tx.prepare_cached(
        "INSERT INTO index_queue(seq, aid, op) VALUES (?1, ?2, 2)",
    )?;

    let mut added = 0usize;
    for entry in entries {
        let existing_aid: Option<i64> = find_art
            .query_row((entry.mid_h, entry.mid.as_str()), |r| {
                r.get(0)
            })
            .optional()?;
        let aid = match existing_aid {
            Some(id) => id,
            None => {
                let id = *ctx.next_aid;
                *ctx.next_aid += 1;
                ins_art.execute((
                    id,
                    entry.mid_h,
                    ArticleState::Fetched.as_i64(),
                    entry.date,
                    ctx.fetched_at,
                    entry.bytes,
                    entry.lines,
                    entry.mime_class,
                    entry.loc.as_raw(),
                    entry.body_h.as_slice(),
                    entry.mid.as_str(),
                    entry.subject.as_str(),
                    entry.author.as_str(),
                    entry.extra.as_deref(),
                ))?;
                id
            }
        };

        let artnum = *ctx.next_num;
        *ctx.next_num += 1;
        ins_ga.execute((ctx.group_id, ctx.epoch, artnum, aid))?;
        ins_fi.execute((
            ctx.group_id,
            entry.guid_h,
            entry.guid.as_str(),
            aid,
            entry.content_h.as_slice(),
            entry.updated,
        ))?;
        let seq = *ctx.next_iq;
        *ctx.next_iq += 1;
        ins_iq.execute((seq, aid))?;
        ctx.affected_aids.insert(aid);
        ctx.ordered_aids.push(Aid::new(aid));
        added += 1;
    }
    Ok(added)
}

fn apply_feed_updated_entries(
    tx: &Transaction<'_>,
    entries: &[FeedUpdatedEntry],
    refresh_unread: bool,
    ctx: &mut PollCtx<'_>,
) -> Result<usize, StoreError> {
    if entries.is_empty() {
        return Ok(0);
    }

    let (_, mut read_ver, mut read_bm) =
        load_group_mark_bitmap(tx, ctx.group_id, ArticleMark::Read)?;
    let mut read_dirty = false;

    let mut sel_art = tx.prepare_cached(
        "SELECT loc, body_h, arrived FROM article WHERE id = ?1",
    )?;
    let mut sel_max_rev = tx.prepare_cached(
        "SELECT MAX(rev) FROM article_rev WHERE aid = ?1",
    )?;
    let mut ins_rev = tx.prepare_cached(concat!(
        "INSERT INTO article_rev(aid, rev, loc, body_h, seen) ",
        "VALUES (?1, ?2, ?3, ?4, ?5)"
    ))?;
    let mut upd_art = tx.prepare_cached(concat!(
        "UPDATE article ",
        "SET state = ?1, ",
        "    xflags = xflags | ?2, ",
        "    loc = ?3, ",
        "    body_h = ?4, ",
        "    subject = ?5, ",
        "    author = ?6, ",
        "    date = ?7, ",
        "    bytes = ?8, ",
        "    lines = ?9, ",
        "    mime_class = ?10, ",
        "    extra = ?11 ",
        "WHERE id = ?12"
    ))?;
    let mut upd_fi = tx.prepare_cached(concat!(
        "UPDATE feed_item SET content_h = ?1, updated = ?2 ",
        "WHERE grp = ?3 AND guid_h = ?4 AND guid = ?5"
    ))?;
    let mut sel_artnum = tx.prepare_cached(concat!(
        "SELECT artnum FROM group_article ",
        "WHERE grp = ?1 AND epoch = ?2 AND aid = ?3 LIMIT 1"
    ))?;
    let mut ins_iq = tx.prepare_cached(
        "INSERT INTO index_queue(seq, aid, op) VALUES (?1, ?2, 2)",
    )?;

    struct PrevArticleSnap {
        loc: Option<i64>,
        body_h: Option<Vec<u8>>,
        arrived: Option<i64>,
    }

    let mut updated = 0usize;
    for entry in entries {
        let aid = entry.aid.get();
        let existing = sel_art
            .query_row([aid], |r| {
                Ok(PrevArticleSnap {
                    loc: r.get(0)?,
                    body_h: r.get(1)?,
                    arrived: r.get(2)?,
                })
            })
            .optional()?;
        let Some(prev) = existing else {
            continue;
        };

        let max_rev: Option<i64> =
            sel_max_rev.query_row([aid], |r| r.get(0))?;
        let next_rev = match max_rev {
            None => {
                if let Some(prev_loc) = prev.loc {
                    let prev_hash =
                        prev.body_h.unwrap_or_else(|| vec![0u8; 16]);
                    let prev_seen =
                        prev.arrived.unwrap_or(ctx.fetched_at);
                    ins_rev.execute((
                        aid,
                        1i64,
                        prev_loc,
                        prev_hash.as_slice(),
                        prev_seen,
                    ))?;
                    2i64
                } else {
                    1i64
                }
            }
            Some(prev) => prev + 1,
        };
        ins_rev.execute((
            aid,
            next_rev,
            entry.new_loc.as_raw(),
            entry.new_body_h.as_slice(),
            ctx.fetched_at,
        ))?;

        upd_art.execute((
            ArticleState::Fetched.as_i64(),
            XFLAG_HAS_REVISIONS,
            entry.new_loc.as_raw(),
            entry.new_body_h.as_slice(),
            entry.subject.as_str(),
            entry.author.as_str(),
            entry.date,
            entry.bytes,
            entry.lines,
            entry.mime_class,
            entry.extra.as_deref(),
            aid,
        ))?;
        upd_fi.execute((
            entry.content_h.as_slice(),
            entry.updated,
            ctx.group_id,
            entry.guid_h,
            entry.guid.as_str(),
        ))?;

        if refresh_unread
            && let Some(num_i64) = sel_artnum
                .query_row((ctx.group_id, ctx.epoch, aid), |r| {
                    r.get::<_, i64>(0)
                })
                .optional()?
            && let Ok(num) = u32::try_from(num_i64)
            && read_bm.remove(num)
        {
            read_dirty = true;
        }

        let seq = *ctx.next_iq;
        *ctx.next_iq += 1;
        ins_iq.execute((seq, aid))?;
        ctx.affected_aids.insert(aid);
        ctx.ordered_aids.push(entry.aid);
        updated += 1;
    }

    if read_dirty {
        read_ver += 1;
        write_group_mark_bitmap(
            tx,
            ctx.group_id,
            ArticleMark::Read,
            ctx.epoch,
            read_ver,
            &read_bm,
        )?;
    }
    Ok(updated)
}

impl WriterEngine {
    pub(super) fn upsert_feed_group(
        &mut self,
        req: &FeedGroupUpsert,
    ) -> Result<GroupId, StoreError> {
        let level = validate_group_level(req.level)?;
        let tx = self.conn.transaction()?;
        let feeds_sid = ensure_feeds_server_in_tx(&tx)?;
        let feed_kind = GroupKind::Feed.as_i64();

        let gid = if let Some(existing_gid) = req.existing_group {
            let row: Option<(i64, i64, i64)> = tx
                .query_row(
                    concat!(
                        "SELECT server, kind, level ",
                        "FROM group_info WHERE id = ?1"
                    ),
                    [existing_gid.get()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((srv_id, kind, cur_level)) = row else {
                return Err(StoreError::NotFound(format!(
                    "feed group {}",
                    existing_gid.get()
                )));
            };
            if kind != feed_kind {
                return Err(StoreError::InvalidInput(format!(
                    "group {} is not a feed group",
                    existing_gid.get()
                )));
            }
            let next_level = if cur_level > LEVEL_SUBSCRIBED_MAX {
                level
            } else {
                cur_level
            };
            if req.rename_if_existing && !req.name.trim().is_empty() {
                let unique = pick_unique_feed_group_name(
                    &tx,
                    srv_id,
                    &req.name,
                    Some(existing_gid.get()),
                )?;
                tx.execute(
                    concat!(
                        "UPDATE group_info ",
                        "SET name = ?1, params = ?2, level = ?3, ",
                        "description = COALESCE(?4, description) ",
                        "WHERE id = ?5"
                    ),
                    (
                        unique.as_str(),
                        req.params_json.as_str(),
                        next_level,
                        req.description.as_deref(),
                        existing_gid.get(),
                    ),
                )?;
            } else {
                tx.execute(
                    concat!(
                        "UPDATE group_info ",
                        "SET params = ?1, level = ?2, ",
                        "description = COALESCE(?3, description) ",
                        "WHERE id = ?4"
                    ),
                    (
                        req.params_json.as_str(),
                        next_level,
                        req.description.as_deref(),
                        existing_gid.get(),
                    ),
                )?;
            }
            existing_gid.get()
        } else {
            let unique_name = pick_unique_feed_group_name(
                &tx, feeds_sid, &req.name, None,
            )?;
            let next_pos: i64 = tx.query_row(
                "SELECT COALESCE(MAX(pos), 0) + 1 FROM group_info",
                [],
                |r| r.get(0),
            )?;
            tx.execute(
                concat!(
                    "INSERT INTO group_info(",
                    "server, name, kind, level, pos, ",
                    "params, description",
                    ") VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"
                ),
                (
                    feeds_sid,
                    unique_name.as_str(),
                    feed_kind,
                    level,
                    next_pos,
                    req.params_json.as_str(),
                    req.description.as_deref(),
                ),
            )?;
            tx.last_insert_rowid()
        };

        attach_topic_path_in_tx(&tx, gid, &req.topic_path)?;
        tx.commit()?;
        Ok(GroupId::new(gid))
    }

    pub(super) fn upsert_feed_state(
        &mut self,
        state: &FeedStateUpdate,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        upsert_feed_state_in_tx(&tx, state)?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn commit_feed_poll(
        &mut self,
        commit: &FeedPollCommit,
    ) -> Result<FeedPollCommitResult, StoreError> {
        let tx = self.conn.transaction()?;
        let row: Option<(i64, i64, i64)> = tx
            .query_row(
                concat!(
                    "SELECT server, epoch, next_num ",
                    "FROM group_info WHERE id = ?1"
                ),
                [commit.group_id.get()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((server_id, epoch, mut next_num)) = row else {
            return Err(StoreError::NotFound(format!(
                "feed group {}",
                commit.group_id.get()
            )));
        };

        if let Some(ref meta) = commit.pack_meta {
            upsert_pack_in_tx(&tx, meta)?;
        }

        let mut next_aid: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), 0) + 1 FROM article",
            [],
            |r| r.get(0),
        )?;
        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;
        let mut affected_aids = HashSet::<i64>::new();
        let mut ordered_aids = Vec::<Aid>::new();

        let mut ctx = PollCtx {
            group_id: commit.group_id.get(),
            epoch,
            fetched_at: commit.fetched_at,
            next_num: &mut next_num,
            next_aid: &mut next_aid,
            next_iq: &mut next_iq,
            affected_aids: &mut affected_aids,
            ordered_aids: &mut ordered_aids,
        };

        let added = apply_feed_new_entries(
            &tx,
            &commit.new_entries,
            &mut ctx,
        )?;
        let updated = apply_feed_updated_entries(
            &tx,
            &commit.updated_entries,
            commit.refresh_unread_on_update,
            &mut ctx,
        )?;

        let total: i64 = tx.query_row(
            concat!(
                "SELECT COUNT(*) FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2"
            ),
            (commit.group_id.get(), epoch),
            |r| r.get(0),
        )?;
        let (_, _, read_bm) = load_group_mark_bitmap(
            &tx,
            commit.group_id.get(),
            ArticleMark::Read,
        )?;
        let unread = compute_group_unread(
            &tx,
            commit.group_id.get(),
            epoch,
            &read_bm,
        )?;
        let high = (next_num - 1).max(0);
        let low = if total > 0 { 1i64 } else { 0i64 };

        let resolved_name = match commit.new_name.as_deref() {
            Some(n) if !n.trim().is_empty() => {
                Some(pick_unique_feed_group_name(
                    &tx,
                    server_id,
                    n,
                    Some(commit.group_id.get()),
                )?)
            }
            _ => None,
        };

        tx.execute(
            concat!(
                "UPDATE group_info ",
                "SET next_num = ?1, ",
                "    unread = ?2, ",
                "    active_low = ?3, ",
                "    active_high = ?4, ",
                "    active_count = ?5, ",
                "    ov_low = ?3, ",
                "    ov_high = ?4, ",
                "    active_seen = ?6, ",
                "    name = COALESCE(?7, name), ",
                "    params = COALESCE(?8, params), ",
                "    description = COALESCE(?9, description), ",
                "    desc_fetched = CASE WHEN ?9 IS NOT NULL ",
                "        THEN ?6 ELSE desc_fetched END ",
                "WHERE id = ?10"
            ),
            (
                next_num,
                unread,
                low,
                high,
                total,
                commit.fetched_at,
                resolved_name.as_deref(),
                commit.new_params_json.as_deref(),
                commit.description.as_deref(),
                commit.group_id.get(),
            ),
        )?;

        upsert_feed_state_in_tx(&tx, &commit.state)?;

        let pending = if affected_aids.is_empty() {
            Vec::new()
        } else {
            recalc_global_marks_in_tx(
                &tx,
                &self.global_marks,
                &affected_aids,
            )?
        };
        let marks_seq: i64 = tx.query_row(
            "SELECT value FROM meta WHERE key = 'marks_seq'",
            [],
            |r| r.get(0),
        )?;
        tx.commit()?;
        self.next_index_seq = next_iq;
        self.apply_pending_global_marks(pending);

        Ok(FeedPollCommitResult {
            group_id: commit.group_id.get(),
            added,
            updated,
            unread,
            total,
            marks_seq,
            affected_aids: ordered_aids,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StoreReader;
    use crate::marks::MarkAction;
    use nnus_core::{PackId, PackLoc};

    fn test_db_path(label: &str) -> std::path::PathBuf {
        let mut p = std::env::temp_dir();
        p.push(format!(
            "nnus-feed-store-{label}-{}-{}.sqlite",
            std::process::id(),
            nnus_core::now_unix_secs()
        ));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn commits_feed_add_revisions_and_preserves_read_marks()
    -> Result<(), Box<dyn std::error::Error>> {
        let path = test_db_path("revs");
        let writer = StoreWriter::open(&path)?;
        let reader = StoreReader::open(&path)?;

        let gid = writer.upsert_feed_group(FeedGroupUpsert {
            name: "Planet Emacs".to_owned(),
            params_json:
                r#"{"feed":{"url":"https://example.org/atom.xml"}}"#
                    .to_owned(),
            level: 3,
            description: Some("Emacs blogs".to_owned()),
            topic_path: vec!["Tech".to_owned(), "Emacs".to_owned()],
            existing_group: None,
            rename_if_existing: false,
        })?;

        let groups = reader.list_feed_groups()?;
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].topic_path, vec!["Tech", "Emacs"]);
        assert!(
            reader
                .find_feed_group_by_url(
                    "https://example.org/atom.xml"
                )?
                .is_some()
        );

        let pid = PackId::new(1)?;
        let loc1 = PackLoc::new(pid, 64)?;
        let loc2 = PackLoc::new(pid, 256)?;

        // Initial poll inserts entry-1.
        let r1 = writer.commit_feed_poll(FeedPollCommit {
            group_id: gid,
            fetched_at: 1000,
            refresh_unread_on_update: false,
            new_name: None,
            new_params_json: None,
            description: None,
            new_entries: vec![FeedNewEntry {
                guid: "g-1".to_owned(),
                guid_h: 11,
                content_h: 100u64.to_le_bytes(),
                updated: 900,
                mid: "aaa@feed-1.nnus.invalid".to_owned(),
                mid_h: 22,
                subject: "Post v1".to_owned(),
                author: "Alice".to_owned(),
                date: 900,
                bytes: 120,
                lines: 6,
                mime_class: Some(2),
                extra: None,
                loc: loc1,
                body_h: [1u8; 16],
            }],
            updated_entries: Vec::new(),
            state: FeedStateUpdate {
                group_id: gid,
                etag: Some("\"e1\"".to_owned()),
                last_modified: None,
                last_fetch: 1000,
                next_fetch: 1900,
                http_status: Some(200),
                error: None,
            },
            pack_meta: None,
        })?;
        assert_eq!(r1.added, 1);
        assert_eq!(r1.unread, 1);
        let aid = r1.affected_aids[0];

        // Mark article 1 as read.
        let _ = writer.apply_mark_batch(
            gid,
            vec![u32::try_from(aid.get())?],
            MarkAction::Read,
        )?;

        // Second poll updates g-1 with refresh_unread_on_update
        // disabled: record rev 1 + rev 2, set XFLAG_HAS_REVISIONS,
        // and KEEP Read mark.
        let r2 = writer.commit_feed_poll(FeedPollCommit {
            group_id: gid,
            fetched_at: 2000,
            refresh_unread_on_update: false,
            new_name: None,
            new_params_json: None,
            description: None,
            new_entries: Vec::new(),
            updated_entries: vec![FeedUpdatedEntry {
                guid: "g-1".to_owned(),
                guid_h: 11,
                aid,
                content_h: 200u64.to_le_bytes(),
                updated: 1950,
                subject: "Post v2".to_owned(),
                author: "Alice".to_owned(),
                date: 1950,
                bytes: 140,
                lines: 7,
                mime_class: Some(2),
                extra: None,
                new_loc: loc2,
                new_body_h: [2u8; 16],
            }],
            state: FeedStateUpdate {
                group_id: gid,
                etag: Some("\"e2\"".to_owned()),
                last_modified: None,
                last_fetch: 2000,
                next_fetch: 2900,
                http_status: Some(200),
                error: None,
            },
            pack_meta: None,
        })?;
        assert_eq!(r2.updated, 1);
        assert_eq!(r2.unread, 0);

        let revs = reader.article_revisions(aid)?;
        assert_eq!(revs.len(), 2);
        assert_eq!(revs[0].rev, 1);
        assert_eq!(revs[0].loc, loc1);
        assert_eq!(revs[1].rev, 2);
        assert_eq!(revs[1].loc, loc2);

        let locs = reader.article_locs(&[aid])?;
        assert_eq!(locs.len(), 1);
        assert_eq!(locs[0].loc, Some(loc2));
        assert_ne!(locs[0].xflags & XFLAG_HAS_REVISIONS, 0);

        // Third poll updates g-1 with refresh_unread_on_update=true:
        // must append rev 3 AND clear Read mark (unread -> 1).
        let loc3 = PackLoc::new(pid, 512)?;
        let r3 = writer.commit_feed_poll(FeedPollCommit {
            group_id: gid,
            fetched_at: 3000,
            refresh_unread_on_update: true,
            new_name: None,
            new_params_json: None,
            description: None,
            new_entries: Vec::new(),
            updated_entries: vec![FeedUpdatedEntry {
                guid: "g-1".to_owned(),
                guid_h: 11,
                aid,
                content_h: 300u64.to_le_bytes(),
                updated: 2950,
                subject: "Post v3".to_owned(),
                author: "Alice".to_owned(),
                date: 2950,
                bytes: 160,
                lines: 8,
                mime_class: Some(2),
                extra: None,
                new_loc: loc3,
                new_body_h: [3u8; 16],
            }],
            state: FeedStateUpdate {
                group_id: gid,
                etag: Some("\"e3\"".to_owned()),
                last_modified: None,
                last_fetch: 3000,
                next_fetch: 3900,
                http_status: Some(200),
                error: None,
            },
            pack_meta: None,
        })?;
        assert_eq!(r3.updated, 1);
        assert_eq!(r3.unread, 1);
        assert_eq!(reader.article_revisions(aid)?.len(), 3);

        // Verify full DB integrity & global_marks consistency.
        let verify = reader.verify()?;
        assert!(verify.ok, "verify errors: {:?}", verify.errors);
        drop(reader);
        writer.shutdown()?;
        let _ = std::fs::remove_file(&path);
        let _ =
            std::fs::remove_file(format!("{}-wal", path.display()));
        let _ =
            std::fs::remove_file(format!("{}-shm", path.display()));
        Ok(())
    }
}
