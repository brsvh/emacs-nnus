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

//! Typed SQLite query adapters backing `nnus-thread` without exposing
//! raw `rusqlite` connections outside `nnus-store`.
//!
//! Large group scans stream borrowed string slices directly to the
//! caller via closures so 347k-row snapshot builds incur zero extra
//! intermediate allocations.

mod write;

pub use write::{RethreadArticleRow, RootArticleRefs, ThreadWriteTx};

use std::collections::{HashMap, HashSet};

use nnus_core::GroupId;
use roaring::RoaringBitmap;
use rusqlite::{Connection, OptionalExtension};

use crate::StoreError;
use crate::marks::{ArticleMark, deserialize_bitmap};
use crate::reader::StoreReader;
use crate::state::ArticleState;

/// Borrowed row yielded while streaming a group's active epoch for
/// snapshot construction.
#[derive(Debug, Clone, Copy)]
pub struct GroupSnapshotRow<'a> {
    /// Active-epoch group article number.
    pub artnum: u32,
    /// Global article ID.
    pub aid: u32,
    /// Parent article ID (`0` for root).
    pub parent: u32,
    /// Thread root article ID.
    pub root: u32,
    /// Article Unix date timestamp (`0` when missing).
    pub date: i64,
    /// Low-byte persistent thread flags.
    pub tflags: u16,
    /// Residency state (`article.state`).
    pub state: i64,
    /// Optional header fields populated when `with_headers == true`.
    pub headers: Option<GroupSnapshotHeaders<'a>>,
}

/// Optional borrowed header slice attached to [`GroupSnapshotRow`].
#[derive(Debug, Clone, Copy)]
pub struct GroupSnapshotHeaders<'a> {
    /// Author display string.
    pub author: &'a str,
    /// Subject line.
    pub subject: &'a str,
    /// Line count.
    pub lines: u32,
    /// Byte size.
    pub bytes: u32,
    /// Optional JSON extra headers blob.
    pub extra: Option<&'a str>,
}

/// Owned article metadata row returned for explicit `aid` lookups
/// (external referred rows, header slab backfill, and search views).
#[derive(Debug, Clone)]
pub struct ArticleSnapshotRow {
    /// Global article ID.
    pub aid: u32,
    /// Parent article ID (`0` for root).
    pub parent: u32,
    /// Thread root article ID.
    pub root: u32,
    /// Article Unix date timestamp (`0` when missing).
    pub date: i64,
    /// Low-byte persistent thread flags.
    pub tflags: u16,
    /// Residency state (`article.state`).
    pub state: i64,
    /// Author display string.
    pub author: String,
    /// Subject line.
    pub subject: String,
    /// Line count.
    pub lines: u32,
    /// Byte size.
    pub bytes: u32,
    /// Optional JSON extra headers blob.
    pub extra: Option<String>,
}

/// Compact topology-only row for missing-ancestor pull-in.
#[derive(Debug, Clone, Copy)]
pub struct ArticleTopologyNode {
    /// Global article ID.
    pub aid: u32,
    /// Parent article ID (`0` for root).
    pub parent: u32,
    /// Thread root article ID.
    pub root: u32,
    /// Article Unix date timestamp.
    pub date: i64,
    /// Low-byte persistent thread flags.
    pub tflags: u16,
    /// Residency state (`article.state`).
    pub state: i64,
}

/// Display columns hydrated for a visible Summary window slice.
#[derive(Debug, Clone)]
pub struct HydratedArticleRow {
    /// Line count.
    pub lines: i64,
    /// Raw author header.
    pub author: String,
    /// Raw subject header.
    pub subject: String,
    /// Normalized `Message-ID`.
    pub mid: String,
    /// Residency state (`article.state`).
    pub state: i64,
    /// Stored 8-bit `article.mime_class` bitmask (`0` when unset).
    pub mime_class: u32,
    /// Stored raw byte size (`article.bytes`), if known.
    pub bytes: Option<i64>,
    /// Persistent extended flags (`article.xflags`).
    pub xflags: i64,
    /// Optional JSON extra headers blob (`article.extra`).
    pub extra: Option<String>,
    /// Normalized subject hash (`article.subj_h`), if present.
    pub subj_h: Option<i64>,
}

/// Bitmask constants passed to
/// [`crate::StoreReader::verify_thread_invariants`] so `nnus-store`
/// does not duplicate `nnus-thread` flag constants.
#[derive(Debug, Clone, Copy)]
pub struct ThreadFlagMasks {
    /// Bit indicating a broken reference cycle.
    pub cycle_broken: i64,
    /// Bit indicating a subject-fallback link.
    pub subject_fallback: i64,
    /// Bit indicating inconsistent `References` chain.
    pub refs_inconsistent: i64,
    /// Bit indicating malformed `References` header.
    pub refs_malformed: i64,
    /// Bit indicating provisional parent inference.
    pub provisional_parent: i64,
}

/// Raw counts returned by SQLite thread invariant verification.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ThreadInvariantStats {
    /// Parent/child `root` mismatch count (I1).
    pub i1_violations: i64,
    /// Rootless or mismatched top-level node count (I2).
    pub i2_violations: i64,
    /// Missing or non-root `root` pointer count (I3).
    pub i3_violations: i64,
    /// Non-sparse articles (`state > 0`).
    pub real_messages: i64,
    /// Sparse placeholder articles (`state == 0`).
    pub sparse: i64,
    /// Articles with `cycle_broken` set.
    pub cycles_broken: i64,
    /// Articles with `subject_fallback` set.
    pub subject_fallbacks: i64,
    /// Articles with `refs_inconsistent` set.
    pub refs_inconsistent: i64,
    /// Articles with `refs_malformed` set.
    pub refs_malformed: i64,
    /// Articles with `provisional_parent` set.
    pub provisional_parents: i64,
}

/// Logical `(mid, parent_mid, root_mid, thread_flags)` tuple used for
/// order-independence verification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredLogicalTuple {
    /// Article `Message-ID`.
    pub mid: String,
    /// Parent `Message-ID`, or `None` for roots.
    pub parent_mid: Option<String>,
    /// Thread root `Message-ID`.
    pub root_mid: String,
    /// Thread diagnostic flags.
    pub thread_flags: i64,
}

/// Run SQLite I1–I3 invariant verification against an open
/// connection or transaction.
///
/// # Errors
///
/// Returns [`StoreError::Sqlite`] on query failure.
pub(crate) fn verify_thread_invariants_in_conn(
    conn: &Connection,
    masks: ThreadFlagMasks,
) -> Result<ThreadInvariantStats, StoreError> {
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
        sparse,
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
            masks.cycle_broken,
            masks.subject_fallback,
            masks.refs_inconsistent,
            masks.refs_malformed,
            masks.provisional_parent,
            ArticleState::Sparse.as_i64(),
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

    Ok(ThreadInvariantStats {
        i1_violations,
        i2_violations,
        i3_violations,
        real_messages,
        sparse,
        cycles_broken,
        subject_fallbacks,
        refs_inconsistent,
        refs_malformed,
        provisional_parents,
    })
}

impl StoreReader {
    /// Return the active epoch of `group_id`, or `None` if absent.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn group_epoch(
        &self,
        group_id: GroupId,
    ) -> Result<Option<i64>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT epoch FROM group_info WHERE id = ?1",
        )?;
        Ok(stmt
            .query_row([group_id.get()], |r| r.get(0))
            .optional()?)
    }

    /// Load all 10 active-epoch user mark bitmaps for `group_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or bitmap decoding failure.
    pub fn load_all_group_marks(
        &self,
        group_id: GroupId,
        epoch: i64,
    ) -> Result<[RoaringBitmap; 10], StoreError> {
        let mut bms: [RoaringBitmap; 10] =
            std::array::from_fn(|_| RoaringBitmap::new());
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT kind, bitmap FROM mark ",
            "WHERE grp = ?1 AND epoch = ?2"
        ))?;
        let rows = stmt.query_map((group_id.get(), epoch), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?))
        })?;
        for row in rows {
            let (kind_raw, blob) = row?;
            if let Some(kind) = ArticleMark::from_i64(kind_raw) {
                bms[kind as usize] = deserialize_bitmap(&blob)?;
            }
        }
        Ok(bms)
    }

    /// Stream every active-epoch article in `group_id` ordered by
    /// `artnum ASC`, optionally including borrowed header slices.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn for_each_group_snapshot_row<F>(
        &self,
        group_id: GroupId,
        epoch: i64,
        with_headers: bool,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(GroupSnapshotRow<'_>),
    {
        if with_headers {
            let mut stmt = self.conn.prepare_cached(concat!(
                "SELECT mb.artnum, m.id, COALESCE(m.parent, 0), ",
                "COALESCE(m.root, m.id), COALESCE(m.date, 0), ",
                "m.thread_flags, m.state, ",
                "COALESCE(m.author, ''), COALESCE(m.subject, ''), ",
                "COALESCE(m.lines, 0), COALESCE(m.bytes, 0), ",
                "m.extra ",
                "FROM group_article mb ",
                "JOIN article m ON m.id = mb.aid ",
                "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
                "ORDER BY mb.artnum ASC"
            ))?;
            let mut rows = stmt.query((group_id.get(), epoch))?;
            while let Some(r) = rows.next()? {
                let num: i64 = r.get(0)?;
                let aid: i64 = r.get(1)?;
                let parent: i64 = r.get(2)?;
                let root: i64 = r.get(3)?;
                let date: i64 = r.get(4)?;
                let tflags: i64 = r.get(5)?;
                let state: i64 = r.get(6)?;
                let Ok(aid32) = u32::try_from(aid) else {
                    continue;
                };
                let auth = r.get_ref(7)?.as_str().unwrap_or("");
                let subj = r.get_ref(8)?.as_str().unwrap_or("");
                let lines = r.get::<_, i64>(9).unwrap_or(0);
                let bytes = r.get::<_, i64>(10).unwrap_or(0);
                let extra =
                    r.get_ref(11)?.as_str_or_null().ok().flatten();
                f(GroupSnapshotRow {
                    artnum: u32::try_from(num).unwrap_or(0),
                    aid: aid32,
                    parent: u32::try_from(parent).unwrap_or(0),
                    root: u32::try_from(root).unwrap_or(aid32),
                    date,
                    tflags: (tflags & 0x00ff) as u16,
                    state,
                    headers: Some(GroupSnapshotHeaders {
                        author: auth,
                        subject: subj,
                        lines: u32::try_from(lines).unwrap_or(0),
                        bytes: u32::try_from(bytes).unwrap_or(0),
                        extra,
                    }),
                });
            }
        } else {
            let mut stmt = self.conn.prepare_cached(concat!(
                "SELECT mb.artnum, m.id, COALESCE(m.parent, 0), ",
                "COALESCE(m.root, m.id), COALESCE(m.date, 0), ",
                "m.thread_flags, m.state ",
                "FROM group_article mb ",
                "JOIN article m ON m.id = mb.aid ",
                "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
                "ORDER BY mb.artnum ASC"
            ))?;
            let mut rows = stmt.query((group_id.get(), epoch))?;
            while let Some(r) = rows.next()? {
                let num: i64 = r.get(0)?;
                let aid: i64 = r.get(1)?;
                let parent: i64 = r.get(2)?;
                let root: i64 = r.get(3)?;
                let date: i64 = r.get(4)?;
                let tflags: i64 = r.get(5)?;
                let state: i64 = r.get(6)?;
                let Ok(aid32) = u32::try_from(aid) else {
                    continue;
                };
                f(GroupSnapshotRow {
                    artnum: u32::try_from(num).unwrap_or(0),
                    aid: aid32,
                    parent: u32::try_from(parent).unwrap_or(0),
                    root: u32::try_from(root).unwrap_or(aid32),
                    date,
                    tflags: (tflags & 0x00ff) as u16,
                    state,
                    headers: None,
                });
            }
        }
        Ok(())
    }

    /// Fetch owned snapshot metadata and header columns for each
    /// `aid` in `aids` that exists in `article`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn load_article_snapshot_rows(
        &self,
        aids: &[u32],
    ) -> Result<Vec<ArticleSnapshotRow>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, COALESCE(parent, 0), COALESCE(root, id), ",
            "COALESCE(date, 0), thread_flags, state, ",
            "COALESCE(author, ''), COALESCE(subject, ''), ",
            "COALESCE(lines, 0), COALESCE(bytes, 0), extra ",
            "FROM article WHERE id = ?1"
        ))?;
        let mut out = Vec::with_capacity(aids.len());
        for &aid32 in aids {
            let fetched = stmt
                .query_row([i64::from(aid32)], |r| {
                    Ok((
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, i64>(8)?,
                        r.get::<_, i64>(9)?,
                        r.get::<_, Option<String>>(10)?,
                    ))
                })
                .optional()?;
            if let Some((
                parent,
                root,
                date,
                tflags,
                state,
                author,
                subject,
                lines,
                bytes,
                extra,
            )) = fetched
            {
                out.push(ArticleSnapshotRow {
                    aid: aid32,
                    parent: u32::try_from(parent).unwrap_or(0),
                    root: u32::try_from(root).unwrap_or(aid32),
                    date,
                    tflags: (tflags & 0x00ff) as u16,
                    state,
                    author,
                    subject,
                    lines: u32::try_from(lines).unwrap_or(0),
                    bytes: u32::try_from(bytes).unwrap_or(0),
                    extra,
                });
            }
        }
        Ok(out)
    }

    /// Walk missing ancestor chains starting from `seeds`, skipping
    /// nodes already present in `present`, and return newly loaded
    /// topology nodes.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn load_missing_thread_ancestors(
        &self,
        mut pending: Vec<u32>,
        present: &HashSet<u32>,
    ) -> Result<Vec<ArticleTopologyNode>, StoreError> {
        if pending.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, COALESCE(parent, 0), COALESCE(root, id), ",
            "COALESCE(date, 0), thread_flags, state ",
            "FROM article WHERE id = ?1"
        ))?;
        let mut seen: HashSet<u32> = HashSet::new();
        let mut out = Vec::new();
        let mut cursor = 0usize;
        while cursor < pending.len() {
            let need = pending[cursor];
            cursor += 1;
            if present.contains(&need) || !seen.insert(need) {
                continue;
            }
            let fetched: Option<(i64, i64, i64, i64, i64, i64)> =
                stmt.query_row([i64::from(need)], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })
                .optional()?;
            if let Some((aid, par, root, date, tflags, state)) =
                fetched
                && let Ok(aid32) = u32::try_from(aid)
            {
                let par32 = u32::try_from(par).unwrap_or(0);
                let root32 = u32::try_from(root).unwrap_or(aid32);
                out.push(ArticleTopologyNode {
                    aid: aid32,
                    parent: par32,
                    root: root32,
                    date,
                    tflags: (tflags & 0x00ff) as u16,
                    state,
                });
                if par32 != 0
                    && !present.contains(&par32)
                    && !seen.contains(&par32)
                {
                    pending.push(par32);
                }
            }
        }
        Ok(out)
    }

    /// Resolve the nearest parent of `self_aid` (starting at
    /// `start_parent`) that satisfies `is_included`, memoizing
    /// traversed hops in `resolved`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn resolve_nearest_included_parent<F>(
        &self,
        self_aid: u32,
        start_parent: u32,
        resolved: &mut HashMap<u32, u32>,
        is_included: F,
    ) -> Result<u32, StoreError>
    where
        F: Fn(u32) -> bool,
    {
        let mut sel = self.conn.prepare_cached(
            "SELECT COALESCE(parent, 0) FROM article WHERE id = ?1",
        )?;
        let mut chain: Vec<u32> = Vec::new();
        let mut cur = start_parent;
        let mut target = 0u32;
        for _ in 0..1024 {
            if cur == 0 || cur == self_aid {
                target = 0;
                break;
            }
            if is_included(cur) {
                target = cur;
                break;
            }
            if let Some(&cached) = resolved.get(&cur) {
                target = if cached == self_aid { 0 } else { cached };
                break;
            }
            if chain.contains(&cur) {
                break;
            }
            chain.push(cur);
            let next: Option<i64> = sel
                .query_row([i64::from(cur)], |r| r.get(0))
                .optional()?;
            cur =
                next.and_then(|v| u32::try_from(v).ok()).unwrap_or(0);
        }
        for node in chain {
            resolved.insert(node, target);
        }
        Ok(target)
    }

    /// Stream `(aid, lines, bytes)` for all articles in `group_id`'s
    /// given `epoch`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn for_each_group_size_fields<F>(
        &self,
        group_id: GroupId,
        epoch: i64,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(u32, u64, u64),
    {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT mb.aid, COALESCE(m.lines, 0), ",
            "COALESCE(m.bytes, 0) ",
            "FROM group_article mb ",
            "JOIN article m ON m.id = mb.aid ",
            "WHERE mb.grp = ?1 AND mb.epoch = ?2"
        ))?;
        let mut rows = stmt.query((group_id.get(), epoch))?;
        while let Some(r) = rows.next()? {
            let aid_i64: i64 = r.get(0)?;
            let Ok(aid) = u32::try_from(aid_i64) else {
                continue;
            };
            let lines =
                u64::try_from(r.get::<_, i64>(1)?).unwrap_or(0);
            let bytes =
                u64::try_from(r.get::<_, i64>(2)?).unwrap_or(0);
            f(aid, lines, bytes);
        }
        Ok(())
    }

    /// Stream `(aid, subject, author, extra)` for all articles in
    /// `group_id`'s given `epoch` (borrowing SQLite row slices).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn for_each_group_header_fields<F>(
        &self,
        group_id: GroupId,
        epoch: i64,
        only_with_extra: bool,
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(u32, &str, &str, Option<&str>),
    {
        let sql = if only_with_extra {
            concat!(
                "SELECT mb.aid, COALESCE(m.subject, ''), ",
                "COALESCE(m.author, ''), m.extra ",
                "FROM group_article mb ",
                "JOIN article m ON m.id = mb.aid ",
                "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
                "AND m.extra IS NOT NULL"
            )
        } else {
            concat!(
                "SELECT mb.aid, COALESCE(m.subject, ''), ",
                "COALESCE(m.author, ''), m.extra ",
                "FROM group_article mb ",
                "JOIN article m ON m.id = mb.aid ",
                "WHERE mb.grp = ?1 AND mb.epoch = ?2"
            )
        };
        let mut stmt = self.conn.prepare_cached(sql)?;
        let mut rows = stmt.query((group_id.get(), epoch))?;
        while let Some(r) = rows.next()? {
            let aid_i64: i64 = r.get(0)?;
            let Ok(aid) = u32::try_from(aid_i64) else {
                continue;
            };
            let subj = r.get_ref(1)?.as_str().unwrap_or("");
            let auth = r.get_ref(2)?.as_str().unwrap_or("");
            let extra = r.get_ref(3)?.as_str_or_null().ok().flatten();
            f(aid, subj, auth, extra);
        }
        Ok(())
    }

    /// Return `COALESCE(subject, '')` for one `aid`, or `None`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn article_subject(
        &self,
        aid: u32,
    ) -> Result<Option<String>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT COALESCE(subject, '') ",
            "FROM article WHERE id = ?1"
        ))?;
        Ok(stmt
            .query_row([i64::from(aid)], |r| r.get(0))
            .optional()?)
    }

    /// Invoke `f(aid, subject)` for each `aid` in `aids` that exists.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn for_each_article_subject<F>(
        &self,
        aids: &[u32],
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(u32, &str),
    {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT COALESCE(subject, '') ",
            "FROM article WHERE id = ?1"
        ))?;
        for &aid in aids {
            if let Some(subj) = stmt
                .query_row([i64::from(aid)], |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
            {
                f(aid, &subj);
            }
        }
        Ok(())
    }

    /// Invoke `f(aid, subject, author, lines, mid)` for each `aid` in
    /// `aids` that exists.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn for_each_article_match_fields<F>(
        &self,
        aids: &[u32],
        mut f: F,
    ) -> Result<(), StoreError>
    where
        F: FnMut(u32, &str, &str, i64, &str),
    {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT COALESCE(subject, ''), ",
            "COALESCE(author, ''), COALESCE(lines, 0), mid ",
            "FROM article WHERE id = ?1"
        ))?;
        for &aid in aids {
            let row: Option<(String, String, i64, String)> = stmt
                .query_row([i64::from(aid)], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                })
                .optional()?;
            if let Some((subj, auth, lines, mid)) = row {
                f(aid, &subj, &auth, lines, &mid);
            }
        }
        Ok(())
    }

    /// Hydrate display fields for a visible Summary window slice.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn load_hydrated_articles(
        &self,
        aids: &[u32],
    ) -> Result<Vec<Option<HydratedArticleRow>>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT COALESCE(lines, 0), COALESCE(author, ''), ",
            "COALESCE(subject, ''), mid, state, ",
            "COALESCE(mime_class, 0), bytes, COALESCE(xflags, 0), ",
            "extra, subj_h ",
            "FROM article WHERE id = ?1"
        ))?;
        let mut out = Vec::with_capacity(aids.len());
        for &aid in aids {
            let row = stmt
                .query_row([i64::from(aid)], |r| {
                    let raw_mc: i64 = r.get(5)?;
                    let mime_class =
                        u32::try_from(raw_mc).unwrap_or(0) & 0xFF;
                    Ok(HydratedArticleRow {
                        lines: r.get(0)?,
                        author: r.get(1)?,
                        subject: r.get(2)?,
                        mid: r.get(3)?,
                        state: r.get(4)?,
                        mime_class,
                        bytes: r.get(6)?,
                        xflags: r.get(7)?,
                        extra: r.get(8)?,
                        subj_h: r.get(9)?,
                    })
                })
                .optional()?;
            out.push(row);
        }
        Ok(out)
    }

    /// Load normalized subject hashes for a small set of parent
    /// article IDs outside the hydrated slice, falling back to
    /// [`crate::subj_hash`] when `article.subj_h` is `NULL` (as on
    /// replies carrying a `References` header).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn load_article_subj_hashes(
        &self,
        aids: &[u32],
    ) -> Result<HashMap<u32, i64>, StoreError> {
        if aids.is_empty() {
            return Ok(HashMap::new());
        }
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT subj_h, subject FROM article ",
            "WHERE id = ?1 AND state <> 0"
        ))?;
        let mut out = HashMap::with_capacity(aids.len());
        for &aid in aids {
            if let Some((sh_opt, subj)) = stmt
                .query_row([i64::from(aid)], |r| {
                    Ok((
                        r.get::<_, Option<i64>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                    ))
                })
                .optional()?
                && let Some(sh) = sh_opt.or_else(|| {
                    subj.as_deref().and_then(crate::hash::subj_hash)
                })
            {
                out.insert(aid, sh);
            }
        }
        Ok(out)
    }

    /// Walk `article.parent` upward from `start_aid` until
    /// `is_visible(ancestor)` returns `true` or the chain ends.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn find_visible_ancestor<F>(
        &self,
        start_aid: i64,
        max_hops: usize,
        mut is_visible: F,
    ) -> Result<Option<u32>, StoreError>
    where
        F: FnMut(u32) -> bool,
    {
        let mut sel = self.conn.prepare_cached(
            "SELECT parent FROM article WHERE id = ?1",
        )?;
        let mut visited: HashSet<i64> = HashSet::new();
        let mut node = Some(start_aid);
        for _ in 0..max_hops {
            let Some(id) = node else {
                break;
            };
            if !visited.insert(id) {
                break;
            }
            let par: Option<i64> = sel
                .query_row([id], |r| r.get(0))
                .optional()?
                .flatten();
            if let Some(p_id) = par
                && let Ok(p32) = u32::try_from(p_id)
                && is_visible(p32)
            {
                return Ok(Some(p32));
            }
            node = par;
        }
        Ok(None)
    }

    /// Verify SQLite tree invariants I1–I3 and flag counters.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn verify_thread_invariants(
        &self,
        masks: ThreadFlagMasks,
    ) -> Result<ThreadInvariantStats, StoreError> {
        verify_thread_invariants_in_conn(&self.conn, masks)
    }

    /// Export canonical logical topology 4-tuples ordered by `mid`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn logical_topology_tuples(
        &self,
    ) -> Result<Vec<StoredLogicalTuple>, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT m.mid, p.mid, r.mid, m.thread_flags ",
            "FROM article m ",
            "LEFT JOIN article p ON m.parent = p.id ",
            "JOIN article r ON m.root = r.id ",
            "ORDER BY m.mid"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok(StoredLogicalTuple {
                mid: r.get(0)?,
                parent_mid: r.get(1)?,
                root_mid: r.get(2)?,
                thread_flags: r.get(3)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}
