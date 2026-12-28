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

//! Write-transaction adapter ([`ThreadWriteTx`]) encapsulating all
//! SQLite mutations and queries required by `nnus-thread` stitching
//! and deterministic rethreading.

use std::fmt;

use rusqlite::{OptionalExtension, Transaction};

use super::{
    ThreadFlagMasks, ThreadInvariantStats,
    verify_thread_invariants_in_conn,
};
use crate::StoreError;
use crate::state::ArticleState;

/// Borrowed article row yielded while streaming rows into the
/// in-memory rethread graph without per-row heap allocations.
#[derive(Debug, Clone, Copy)]
pub struct RethreadArticleRow<'a> {
    /// Article primary key.
    pub aid: i64,
    /// 64-bit `Message-ID` hash.
    pub mid_h: i64,
    /// Residency state (`article.state`).
    pub state: i64,
    /// Extended status bitmask (`article.xflags`).
    pub xflags: i64,
    /// Optional Unix timestamp (`article.date`).
    pub date: Option<i64>,
    /// Optional normalized subject hash (`article.subj_h`).
    pub subj_h: Option<i64>,
    /// Normalized `Message-ID`.
    pub mid: &'a str,
    /// Optional raw subject header.
    pub subject: Option<&'a str>,
    /// Optional packed 8-byte `References` hash blob.
    pub refs_blob: Option<&'a [u8]>,
    /// Existing `article.parent` column.
    pub old_parent: Option<i64>,
    /// Existing `article.root` column.
    pub old_root: Option<i64>,
    /// Existing `article.thread_flags` bitmask.
    pub old_flags: i64,
}

/// Article ID and optional packed `References` blob returned by
/// [`ThreadWriteTx::articles_in_root`].
#[derive(Debug, Clone)]
pub struct RootArticleRefs {
    /// Article ID.
    pub aid: i64,
    /// Optional packed 8-byte `References` hash blob.
    pub refs_blob: Option<Vec<u8>>,
}

/// Typed SQLite write-transaction handle passed to `nnus-thread`
/// inside [`crate::StoreWriter::with_thread_tx`].
pub struct ThreadWriteTx<'a> {
    tx: &'a Transaction<'a>,
}

impl fmt::Debug for ThreadWriteTx<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ThreadWriteTx").finish_non_exhaustive()
    }
}

impl<'a> ThreadWriteTx<'a> {
    pub(crate) fn new(tx: &'a Transaction<'a>) -> Self {
        Self { tx }
    }

    /// Return `COALESCE(MAX(id), 0)` across `article`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn max_aid(&self) -> Result<i64, StoreError> {
        let id: i64 = self.tx.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM article",
            [],
            |r| r.get(0),
        )?;
        Ok(id)
    }

    /// Return total row count of `article` as a capacity hint.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_count(&self) -> Result<usize, StoreError> {
        let n: i64 = self.tx.query_row(
            "SELECT COUNT(*) FROM article",
            [],
            |r| r.get(0),
        )?;
        Ok(usize::try_from(n.max(0)).unwrap_or(0))
    }

    /// Lookup an article ID by `(mid_h, mid)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn find_aid_by_mid(
        &self,
        mid_h: i64,
        mid: &str,
    ) -> Result<Option<i64>, StoreError> {
        let mut sel = self.tx.prepare_cached(concat!(
            "SELECT id FROM article ",
            "WHERE mid_h = ?1 AND mid = ?2"
        ))?;
        Ok(sel.query_row((mid_h, mid), |r| r.get(0)).optional()?)
    }

    /// Ensure `article.root` is initialized to `id` when `NULL`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on update failure.
    pub fn ensure_root_initialized(
        &self,
        aid: i64,
    ) -> Result<(), StoreError> {
        let mut stmt = self.tx.prepare_cached(concat!(
            "UPDATE article SET root = id ",
            "WHERE id = ?1 AND root IS NULL"
        ))?;
        stmt.execute([aid])?;
        Ok(())
    }

    /// Bitwise-OR `mask` into `article.thread_flags` for `aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on update failure.
    pub fn set_thread_flags(
        &self,
        aid: i64,
        mask: i64,
    ) -> Result<(), StoreError> {
        let mut stmt = self.tx.prepare_cached(concat!(
            "UPDATE article ",
            "SET thread_flags = thread_flags | ?1 ",
            "WHERE id = ?2"
        ))?;
        stmt.execute((mask, aid))?;
        Ok(())
    }

    /// Bitwise-AND `keep_mask` into `article.thread_flags` for `aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on update failure.
    pub fn clear_thread_flags(
        &self,
        aid: i64,
        keep_mask: i64,
    ) -> Result<(), StoreError> {
        let mut stmt = self.tx.prepare_cached(concat!(
            "UPDATE article ",
            "SET thread_flags = thread_flags & ?1 ",
            "WHERE id = ?2"
        ))?;
        stmt.execute((keep_mask, aid))?;
        Ok(())
    }

    /// Resolve existing `aid` by `(mid_h, mid)` or insert a new
    /// `ArticleState::Sparse` row using `*next_aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query or insert failure.
    pub fn resolve_or_insert_sparse(
        &self,
        mid_h: i64,
        mid: &str,
        next_aid: &mut i64,
    ) -> Result<(i64, bool), StoreError> {
        if let Some(id) = self.find_aid_by_mid(mid_h, mid)? {
            return Ok((id, false));
        }
        let assigned = *next_aid;
        *next_aid += 1;
        let mut ins = self.tx.prepare_cached(concat!(
            "INSERT INTO article(",
            "id, mid_h, state, xflags, thread_flags, root, mid",
            ") VALUES (?1, ?2, 0, 0, 0, ?1, ?3)"
        ))?;
        ins.execute((assigned, mid_h, mid))?;
        Ok((assigned, true))
    }

    /// Fetch `(state, xflags)` for `aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_state_and_xflags(
        &self,
        aid: i64,
    ) -> Result<(i64, i64), StoreError> {
        let mut sel = self.tx.prepare_cached(
            "SELECT state, xflags FROM article WHERE id = ?1",
        )?;
        Ok(sel.query_row([aid], |r| Ok((r.get(0)?, r.get(1)?)))?)
    }

    /// Fetch `(parent, thread_flags)` for `aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_parent_and_flags(
        &self,
        aid: i64,
    ) -> Result<(Option<i64>, i64), StoreError> {
        let mut sel = self.tx.prepare_cached(concat!(
            "SELECT parent, thread_flags FROM article ",
            "WHERE id = ?1"
        ))?;
        Ok(sel.query_row([aid], |r| Ok((r.get(0)?, r.get(1)?)))?)
    }

    /// Fetch `parent` for `aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_parent(
        &self,
        aid: i64,
    ) -> Result<Option<i64>, StoreError> {
        let mut sel = self.tx.prepare_cached(
            "SELECT parent FROM article WHERE id = ?1",
        )?;
        Ok(sel.query_row([aid], |r| r.get(0))?)
    }

    /// Fetch `thread_flags` for `aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_thread_flags(
        &self,
        aid: i64,
    ) -> Result<i64, StoreError> {
        let mut sel = self.tx.prepare_cached(
            "SELECT thread_flags FROM article WHERE id = ?1",
        )?;
        Ok(sel.query_row([aid], |r| r.get(0))?)
    }

    /// Fetch `(state, refs)` for `aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_state_and_refs(
        &self,
        aid: i64,
    ) -> Result<(i64, Option<Vec<u8>>), StoreError> {
        let mut sel = self.tx.prepare_cached(
            "SELECT state, refs FROM article WHERE id = ?1",
        )?;
        Ok(sel.query_row([aid], |r| Ok((r.get(0)?, r.get(1)?)))?)
    }

    /// Sole write entry transitioning `article.parent` from `NULL` to
    /// `parent_aid` while maintaining tree invariants I1–I3.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query or update failure.
    pub fn link_parent(
        &self,
        child_aid: i64,
        parent_aid: i64,
        provisional_flag: Option<i64>,
        cycle_flag: i64,
    ) -> Result<bool, StoreError> {
        let (cur_parent, cur_flags) =
            self.article_parent_and_flags(child_aid)?;
        if cur_parent.is_some() {
            return Ok(false);
        }

        let mut sel_root = self.tx.prepare_cached(
            "SELECT COALESCE(root, id) FROM article WHERE id = ?1",
        )?;
        let parent_root: i64 =
            sel_root.query_row([parent_aid], |r| r.get(0))?;
        if parent_root == child_aid {
            self.set_thread_flags(child_aid, cycle_flag)?;
            return Ok(false);
        }

        let new_flags = match provisional_flag {
            Some(flag) => cur_flags | flag,
            None => cur_flags,
        };
        let mut upd_par = self.tx.prepare_cached(concat!(
            "UPDATE article SET parent = ?1, thread_flags = ?2 ",
            "WHERE id = ?3"
        ))?;
        upd_par.execute((parent_aid, new_flags, child_aid))?;

        let mut upd_root = self.tx.prepare_cached(
            "UPDATE article SET root = ?1 WHERE root = ?2",
        )?;
        upd_root.execute((parent_root, child_aid))?;
        Ok(true)
    }

    /// Detach `child_aid` from its current parent and reset
    /// `root = child_aid` across `child_aid` and all descendants.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on update failure.
    pub fn unlink_parent(
        &self,
        child_aid: i64,
    ) -> Result<(), StoreError> {
        let mut clr = self.tx.prepare_cached(
            "UPDATE article SET parent = NULL WHERE id = ?1",
        )?;
        clr.execute([child_aid])?;

        let mut cte = self.tx.prepare_cached(concat!(
            "WITH RECURSIVE sub(id) AS (",
            "SELECT ?1 UNION ALL ",
            "SELECT m.id FROM article m ",
            "JOIN sub ON m.parent = sub.id",
            ") UPDATE article SET root = ?1 WHERE id IN sub"
        ))?;
        cte.execute([child_aid])?;
        Ok(())
    }

    /// Return `true` if `cand_aid == ancestor_aid` or lies within its
    /// descendant subtree.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn is_in_subtree(
        &self,
        cand_aid: i64,
        ancestor_aid: i64,
        max_walk: usize,
    ) -> Result<bool, StoreError> {
        let mut sel = self.tx.prepare_cached(
            "SELECT parent FROM article WHERE id = ?1",
        )?;
        let mut cur = Some(cand_aid);
        for _ in 0..max_walk {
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

    /// Lookup `(id, epoch, params)` for `(server_id, group_name)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_id_epoch_params(
        &self,
        server_id: i64,
        group_name: &str,
    ) -> Result<Option<(i64, i64, Option<String>)>, StoreError> {
        let mut sel = self.tx.prepare_cached(concat!(
            "SELECT id, epoch, params FROM group_info ",
            "WHERE server = ?1 AND name = ?2"
        ))?;
        Ok(sel
            .query_row((server_id, group_name), |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?)
    }

    /// Find the latest candidate parent in `(group_id, epoch)`
    /// matching `subj_h` within `[min_date, date)` with empty `refs`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn find_subject_fallback_parent(
        &self,
        group_id: i64,
        epoch: i64,
        subj_h: i64,
        min_date: i64,
        date: i64,
        exclude_aid: i64,
    ) -> Result<Option<i64>, StoreError> {
        let mut sel = self.tx.prepare_cached(concat!(
            "SELECT m.id FROM article m ",
            "JOIN group_article mb ON mb.aid = m.id ",
            "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
            "AND m.refs IS NULL AND m.subj_h = ?3 ",
            "AND m.date >= ?4 AND m.date < ?5 ",
            "AND m.id <> ?6 ",
            "ORDER BY m.date DESC, m.mid DESC LIMIT 1"
        ))?;
        Ok(sel
            .query_row(
                (
                    group_id,
                    epoch,
                    subj_h,
                    min_date,
                    date,
                    exclude_aid,
                ),
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Fetch `(COALESCE(root, id), subj_h)` for `aid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_root_and_subj_h(
        &self,
        aid: i64,
    ) -> Result<Option<(i64, Option<i64>)>, StoreError> {
        let mut sel = self.tx.prepare_cached(concat!(
            "SELECT COALESCE(root, id), subj_h ",
            "FROM article WHERE id = ?1"
        ))?;
        Ok(sel
            .query_row([aid], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?)
    }

    /// Fetch `(epoch, params)` for `group_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_epoch_and_params(
        &self,
        group_id: i64,
    ) -> Result<Option<(i64, Option<String>)>, StoreError> {
        let mut sel = self.tx.prepare_cached(
            "SELECT epoch, params FROM group_info WHERE id = ?1",
        )?;
        Ok(sel
            .query_row([group_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?)
    }

    /// Return distinct roots in `(group_id, epoch)` whose `refs IS
    /// NULL` and `subj_h == subj_h`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn roots_with_subject_hash(
        &self,
        group_id: i64,
        epoch: i64,
        subj_h: i64,
    ) -> Result<Vec<i64>, StoreError> {
        let mut stmt = self.tx.prepare_cached(concat!(
            "SELECT DISTINCT COALESCE(a.root, a.id) ",
            "FROM group_article ga ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND ga.epoch = ?2 ",
            "AND a.subj_h = ?3 AND a.refs IS NULL"
        ))?;
        let rows = stmt
            .query_map((group_id, epoch, subj_h), |r| {
                r.get::<_, i64>(0)
            })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Return `(id, refs)` for all articles rooted at `root_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn articles_in_root(
        &self,
        root_id: i64,
    ) -> Result<Vec<RootArticleRefs>, StoreError> {
        let mut sel = self.tx.prepare_cached(
            "SELECT id, refs FROM article WHERE root = ?1 OR id = ?1",
        )?;
        let rows = sel.query_map([root_id], |r| {
            Ok(RootArticleRefs {
                aid: r.get(0)?,
                refs_blob: r.get(1)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Return `COALESCE(root, id)` for all articles matching `mid_h`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn roots_by_mid_hash(
        &self,
        mid_h: i64,
    ) -> Result<Vec<i64>, StoreError> {
        let mut sel = self.tx.prepare_cached(
            "SELECT COALESCE(root, id) FROM article WHERE mid_h = ?1",
        )?;
        let rows = sel.query_map([mid_h], |r| r.get::<_, i64>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Stream `(aid, grp, is_active_epoch)` memberships for `aids`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn for_each_article_membership<F>(
        &self,
        aids: &[i64],
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(i64, i64, bool),
    {
        let mut sel = self.tx.prepare_cached(concat!(
            "SELECT ga.grp, (g.epoch = ga.epoch) ",
            "FROM group_article ga ",
            "JOIN group_info g ON g.id = ga.grp ",
            "WHERE ga.aid = ?1"
        ))?;
        for &aid in aids {
            let mut rows = sel.query([aid])?;
            while let Some(r) = rows.next()? {
                let gid: i64 = r.get(0)?;
                let is_active: i64 = r.get(1)?;
                f(aid, gid, is_active != 0);
            }
        }
        Ok(())
    }

    /// Stream `(id, params)` across every `group_info` row.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn for_each_group_params<F>(
        &self,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(i64, Option<&str>),
    {
        let mut stmt =
            self.tx.prepare("SELECT id, params FROM group_info")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let gid: i64 = r.get(0)?;
            let params = r
                .get_ref(1)?
                .as_str_or_null()
                .map_err(rusqlite::Error::from)?;
            f(gid, params);
        }
        Ok(())
    }

    /// Stream active-epoch `(aid, grp)` pairs across `group_article`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn for_each_active_group_article<F>(
        &self,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(i64, i64),
    {
        let mut stmt = self.tx.prepare(concat!(
            "SELECT m.aid, m.grp FROM group_article m ",
            "JOIN group_info f ON f.id = m.grp AND f.epoch = m.epoch"
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            f(r.get(0)?, r.get(1)?);
        }
        Ok(())
    }

    /// Stream distinct `aid` values across all epochs of
    /// `group_article`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn for_each_distinct_member_aid<F>(
        &self,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(i64),
    {
        let mut stmt = self
            .tx
            .prepare("SELECT DISTINCT aid FROM group_article")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            f(r.get(0)?);
        }
        Ok(())
    }

    /// Stream [`RethreadArticleRow`] for an explicit slice of `aids`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn for_each_rethread_article_by_ids<F>(
        &self,
        aids: &[i64],
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(&RethreadArticleRow<'_>),
    {
        let mut sel = self.tx.prepare_cached(concat!(
            "SELECT id, mid_h, state, xflags, date, subj_h, mid, ",
            "subject, refs, parent, root, thread_flags ",
            "FROM article WHERE id = ?1"
        ))?;
        for &aid in aids {
            let mut rows = sel.query([aid])?;
            if let Some(r) = rows.next()? {
                let row = extract_rethread_row(r)?;
                f(&row);
            }
        }
        Ok(())
    }

    /// Stream every [`RethreadArticleRow`] ordered by `id` in a
    /// single zero-allocation pass.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn for_each_rethread_article_all<F>(
        &self,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(&RethreadArticleRow<'_>),
    {
        let mut stmt = self.tx.prepare(concat!(
            "SELECT id, mid_h, state, xflags, date, subj_h, mid, ",
            "subject, refs, parent, root, thread_flags ",
            "FROM article ORDER BY id"
        ))?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            let row = extract_rethread_row(r)?;
            f(&row);
        }
        Ok(())
    }

    /// Insert a synthesized `ArticleState::Sparse` row during
    /// rethread flush.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on insert failure.
    pub fn insert_synthetic_sparse(
        &self,
        aid: i64,
        mid_h: i64,
        thread_flags: i64,
        parent: Option<i64>,
        root: i64,
        mid: &str,
    ) -> Result<(), StoreError> {
        let mut ins = self.tx.prepare_cached(concat!(
            "INSERT INTO article(",
            "id, mid_h, state, xflags, thread_flags, ",
            "parent, root, mid",
            ") VALUES (?1, ?2, 0, 0, ?3, ?4, ?5, ?6)"
        ))?;
        ins.execute((aid, mid_h, thread_flags, parent, root, mid))?;
        Ok(())
    }

    /// Update `(parent, root, thread_flags)` on an existing article.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on update failure.
    pub fn update_article_topology(
        &self,
        aid: i64,
        parent: Option<i64>,
        root: i64,
        thread_flags: i64,
    ) -> Result<(), StoreError> {
        let mut upd = self.tx.prepare_cached(concat!(
            "UPDATE article ",
            "SET parent = ?1, root = ?2, thread_flags = ?3 ",
            "WHERE id = ?4"
        ))?;
        upd.execute((parent, root, thread_flags, aid))?;
        Ok(())
    }

    /// Delete an orphaned `ArticleState::Sparse` row, returning the
    /// number of deleted rows (`0` or `1`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on delete failure.
    pub fn delete_orphan_sparse(
        &self,
        aid: i64,
    ) -> Result<usize, StoreError> {
        let mut del = self.tx.prepare_cached(
            "DELETE FROM article WHERE id = ?1 AND state = ?2",
        )?;
        Ok(del.execute((aid, ArticleState::Sparse.as_i64()))?)
    }

    /// Verify tree invariants I1–I3 inside this open transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn verify_thread_invariants(
        &self,
        masks: ThreadFlagMasks,
    ) -> Result<ThreadInvariantStats, StoreError> {
        verify_thread_invariants_in_conn(self.tx, masks)
    }
}

fn extract_rethread_row<'a>(
    r: &'a rusqlite::Row<'a>,
) -> rusqlite::Result<RethreadArticleRow<'a>> {
    Ok(RethreadArticleRow {
        aid: r.get(0)?,
        mid_h: r.get(1)?,
        state: r.get(2)?,
        xflags: r.get(3)?,
        date: r.get(4)?,
        subj_h: r.get(5)?,
        mid: r.get_ref(6)?.as_str()?,
        subject: r.get_ref(7)?.as_str_or_null()?,
        refs_blob: r.get_ref(8)?.as_bytes_or_null()?,
        old_parent: r.get(9)?,
        old_root: r.get(10)?,
        old_flags: r.get(11)?,
    })
}
