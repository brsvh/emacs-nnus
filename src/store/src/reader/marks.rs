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

//! Global and group-scoped mark bitmap queries.

use std::collections::HashMap;

use nnus_core::GroupId;
use roaring::RoaringBitmap;

use super::StoreReader;
use crate::StoreError;
use crate::marks::{ArticleMark, GlobalMarks};
use crate::recovery::{
    load_and_replay_global_marks, load_group_mark_bitmap,
    rebuild_global_marks_from_truth,
};

impl StoreReader {
    /// Load and replay current `global_marks` bitmaps from SQLite
    /// (rebuilding from truth if the snapshot is absent).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query or bitmap decode error.
    pub fn load_global_marks(
        &self,
    ) -> Result<GlobalMarks, StoreError> {
        match load_and_replay_global_marks(&self.conn)? {
            Some((gm, _)) => Ok(gm),
            None => rebuild_global_marks_from_truth(&self.conn),
        }
    }

    /// Load active-epoch `(epoch, bitmap)` for `(group_id, kind)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query or bitmap decode error.
    pub fn group_mark_bitmap(
        &self,
        group_id: GroupId,
        kind: ArticleMark,
    ) -> Result<(i64, RoaringBitmap), StoreError> {
        let (epoch, _, bm) =
            load_group_mark_bitmap(&self.conn, group_id.get(), kind)?;
        Ok((epoch, bm))
    }

    /// Evaluate a group-scoped `ArticleMark` predicate over active
    /// `group_article` rows strictly within `group_ids`.
    ///
    /// Semantics:
    /// - `ArticleMark::Read` with `negated == true` (`is:unread`):
    ///   `aid` has at least one active row in `group_ids` not in
    ///   `mark(grp, Read)`.
    /// - `ArticleMark::Read` with `negated == false` (`is:read`):
    ///   `aid` has at least one active row in `group_ids` and ALL
    ///   active rows in `group_ids` are in `mark(grp, Read)`.
    /// - `ArticleMark::Seen` with `negated == true` (`is:unseen`):
    ///   `aid` has at least one active row in `group_ids` not in
    ///   `mark(grp, Seen)`.
    /// - All other marks: `negated == false` matches if ANY active
    ///   row in `group_ids` carries `mark`; `negated == true` matches
    ///   if at least one active row exists in `group_ids` and NONE
    ///   carries `mark`.
    ///
    /// Chooses candidate-driven lookup when `candidate_aids` is
    /// small (`<= 20_000`) and group scan otherwise.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn scoped_mark_aids(
        &self,
        group_ids: &[GroupId],
        mark: ArticleMark,
        negated: bool,
        candidate_aids: Option<&RoaringBitmap>,
    ) -> Result<RoaringBitmap, StoreError> {
        if group_ids.is_empty() {
            return Ok(RoaringBitmap::new());
        }
        let mut bms: HashMap<i64, (i64, RoaringBitmap)> =
            HashMap::with_capacity(group_ids.len());
        for &gid in group_ids {
            let (epoch, _, bm) =
                load_group_mark_bitmap(&self.conn, gid.get(), mark)?;
            bms.insert(gid.get(), (epoch, bm));
        }

        let exists_unmarked_semantics = negated
            && matches!(mark, ArticleMark::Read | ArticleMark::Seen);
        let all_marked_semantics =
            !negated && matches!(mark, ArticleMark::Read);

        if let Some(cands) = candidate_aids
            && cands.len() <= 20_000
        {
            let mut stmt = self.conn.prepare_cached(concat!(
                "SELECT ga.grp, ga.artnum FROM group_article ga ",
                "JOIN group_info g ",
                "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
                "WHERE ga.aid = ?1"
            ))?;
            let mut out = RoaringBitmap::new();
            for aid in cands.iter() {
                let mut rows = stmt.query([i64::from(aid)])?;
                let mut has_in_scope = false;
                let mut any_marked = false;
                let mut any_unmarked = false;
                while let Some(r) = rows.next()? {
                    let grp: i64 = r.get(0)?;
                    let Some((_, bm)) = bms.get(&grp) else {
                        continue;
                    };
                    let Ok(artnum) =
                        u32::try_from(r.get::<_, i64>(1)?)
                    else {
                        continue;
                    };
                    has_in_scope = true;
                    if bm.contains(artnum) {
                        any_marked = true;
                    } else {
                        any_unmarked = true;
                    }
                }
                if !has_in_scope {
                    continue;
                }
                let matched = if exists_unmarked_semantics {
                    any_unmarked
                } else if all_marked_semantics {
                    !any_unmarked
                } else if negated {
                    !any_marked
                } else {
                    any_marked
                };
                if matched {
                    out.insert(aid);
                }
            }
            return Ok(out);
        }

        let mut seen_in_scope = RoaringBitmap::new();
        let mut any_marked = RoaringBitmap::new();
        let mut any_unmarked = RoaringBitmap::new();
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT artnum, aid FROM group_article ",
            "WHERE grp = ?1 AND epoch = ?2"
        ))?;
        for (&gid, (epoch, bm)) in &bms {
            let mut rows = stmt.query((gid, *epoch))?;
            while let Some(r) = rows.next()? {
                let Ok(artnum) = u32::try_from(r.get::<_, i64>(0)?)
                else {
                    continue;
                };
                let Ok(aid) = u32::try_from(r.get::<_, i64>(1)?)
                else {
                    continue;
                };
                if let Some(cands) = candidate_aids
                    && !cands.contains(aid)
                {
                    continue;
                }
                seen_in_scope.insert(aid);
                if bm.contains(artnum) {
                    any_marked.insert(aid);
                } else {
                    any_unmarked.insert(aid);
                }
            }
        }
        if exists_unmarked_semantics {
            Ok(any_unmarked)
        } else if all_marked_semantics {
            Ok(seen_in_scope - any_unmarked)
        } else if negated {
            Ok(seen_in_scope - any_marked)
        } else {
            Ok(any_marked)
        }
    }
}
