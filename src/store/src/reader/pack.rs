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

//! Packfile location, persistence, Agent fetch, and expiry queries.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use nnus_core::{Aid, GroupId, PackId, PackLoc};
use rusqlite::OptionalExtension;

use super::StoreReader;
use super::types::{
    AgentFetchCandidate, ArticleLocRow, ExpiryCandidateRow,
    PackFileLocation, PackRow,
};
use crate::StoreError;
use crate::marks::ArticleMark;
use crate::recovery::load_group_mark_bitmap;
use crate::state::{ArticleState, XFLAG_FORGOTTEN};

impl StoreReader {
    /// Return the cache pool root directory inferred from the most
    /// recent active/sealed cache pack (`pool = 1`), stripping its
    /// trailing `g<generation>` directory when present.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] on query failure.
    pub fn cache_pack_dir_hint(
        &self,
    ) -> Result<Option<PathBuf>, StoreError> {
        let row: Option<(String, i64)> = self
            .conn
            .query_row(
                concat!(
                    "SELECT path, generation FROM pack ",
                    "WHERE pool = 1 AND state IN (0, 1) ",
                    "ORDER BY id DESC LIMIT 1"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row.and_then(|(p, generation)| {
            let parent = Path::new(&p)
                .parent()
                .filter(|d| !d.as_os_str().is_empty())?;
            let gen_name = format!("g{generation}");
            if parent.file_name()
                == Some(std::ffi::OsStr::new(&gen_name))
                && let Some(root) = parent
                    .parent()
                    .filter(|d| !d.as_os_str().is_empty())
            {
                return Some(root.to_path_buf());
            }
            Some(parent.to_path_buf())
        }))
    }

    /// Resolve `.nnpk` file path and optional dictionary path for
    /// `pack_id` from the `pack` and `zdict` tables.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query error.
    pub fn pack_location(
        &self,
        pack_id: PackId,
    ) -> Result<Option<PackFileLocation>, StoreError> {
        let row: Option<(String, i64, String, String)> = self
            .conn
            .query_row(
                concat!(
                    "SELECT p.path, p.dict, z.scope, z.path ",
                    "FROM pack p JOIN zdict z ON z.id = p.dict ",
                    "WHERE p.id = ?1"
                ),
                [i64::from(pack_id.get())],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((path, dict_id_i64, scope, dpath)) = row else {
            return Ok(None);
        };
        let dict_id = u32::try_from(dict_id_i64).unwrap_or(0);
        let dict_path = if dict_id > 0 && !dpath.trim().is_empty() {
            Some(PathBuf::from(dpath))
        } else {
            None
        };
        Ok(Some(PackFileLocation {
            pack_id,
            path: PathBuf::from(path),
            dict_id,
            dict_scope: scope,
            dict_path,
        }))
    }

    /// Return pack metadata rows filtered by optional `pool` and
    /// `state`, ordered by ascending `id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn list_packs(
        &self,
        pool: Option<i64>,
        state: Option<i64>,
    ) -> Result<Vec<PackRow>, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT p.id, p.pool, p.generation, p.path, p.dict, ",
            "z.scope, z.path, p.level, p.state, p.frames, p.bytes, ",
            "p.live_frames, p.live_bytes, p.created, p.sealed ",
            "FROM pack p JOIN zdict z ON z.id = p.dict ",
            "WHERE (?1 IS NULL OR p.pool = ?1) ",
            "  AND (?2 IS NULL OR p.state = ?2) ",
            "ORDER BY p.id ASC"
        ))?;
        let mut rows = stmt.query((pool, state))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let id_raw: i64 = r.get(0)?;
            let Ok(id_u32) = u32::try_from(id_raw) else {
                continue;
            };
            let Ok(pack_id) = PackId::new(id_u32) else {
                continue;
            };
            let dict_id =
                u32::try_from(r.get::<_, i64>(4)?).unwrap_or(0);
            let dpath: String = r.get(6)?;
            let dict_path = if dict_id > 0 && !dpath.trim().is_empty()
            {
                Some(PathBuf::from(dpath))
            } else {
                None
            };
            out.push(PackRow {
                id: pack_id,
                pool: r.get(1)?,
                generation: r.get(2)?,
                path: PathBuf::from(r.get::<_, String>(3)?),
                dict_id,
                dict_scope: r.get(5)?,
                dict_path,
                level: r.get(7)?,
                state: r.get(8)?,
                frames: r.get(9)?,
                bytes: r.get(10)?,
                live_frames: r.get(11)?,
                live_bytes: r.get(12)?,
                created: r.get(13)?,
                sealed: r.get(14)?,
            });
        }
        Ok(out)
    }

    /// Return the newest open pack (`state = 0`) matching `pool`,
    /// optional `generation`, and `dict_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn latest_open_pack(
        &self,
        pool: i64,
        generation: Option<i64>,
        dict_id: u32,
    ) -> Result<Option<PackRow>, StoreError> {
        let mut packs = self.list_packs(Some(pool), Some(0))?;
        packs.retain(|p| {
            p.dict_id == dict_id
                && generation.is_none_or(|g| p.generation == g)
        });
        Ok(packs.pop())
    }

    /// Return all live `(aid, loc)` rows referencing `pack_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn pack_live_articles(
        &self,
        pack_id: PackId,
    ) -> Result<Vec<(Aid, PackLoc)>, StoreError> {
        let lo = i64::from(pack_id.get()) << 32;
        let hi = (i64::from(pack_id.get()) + 1) << 32;
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, loc FROM article ",
            "WHERE loc IS NOT NULL AND loc >= ?1 AND loc < ?2 ",
            "ORDER BY loc ASC"
        ))?;
        let mut rows = stmt.query((lo, hi))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let aid = Aid::new(r.get(0)?);
            let raw_loc: i64 = r.get(1)?;
            if let Ok(loc) = PackLoc::from_raw(raw_loc) {
                out.push((aid, loc));
            }
        }
        Ok(out)
    }

    /// Look up residency states and `.nnpk` locations for `aids` in
    /// input order (omitting unknown IDs).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn article_locs(
        &self,
        aids: &[Aid],
    ) -> Result<Vec<ArticleLocRow>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT id, state, xflags, loc, bytes, mid ",
            "FROM article WHERE id = ?1"
        ))?;
        let mut out = Vec::with_capacity(aids.len());
        for &aid in aids {
            let row = stmt
                .query_row([aid.get()], |r| {
                    let loc_raw: Option<i64> = r.get(3)?;
                    Ok(ArticleLocRow {
                        aid: Aid::new(r.get(0)?),
                        state: r.get(1)?,
                        xflags: r.get(2)?,
                        loc: loc_raw
                            .and_then(|v| PackLoc::from_raw(v).ok()),
                        bytes: r.get(4)?,
                        mid: r.get(5)?,
                    })
                })
                .optional()?;
            if let Some(item) = row {
                out.push(item);
            }
        }
        Ok(out)
    }

    /// Return the set of `group_info.id` values holding at least one
    /// active-epoch persistent article (`article.state = 3`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn persistent_group_ids(
        &self,
    ) -> Result<HashSet<i64>, StoreError> {
        let mut stmt = self.conn.prepare(concat!(
            "SELECT DISTINCT ga.grp ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE a.state = ?1"
        ))?;
        let mut rows =
            stmt.query([ArticleState::Persistent.as_i64()])?;
        let mut out = HashSet::new();
        while let Some(r) = rows.next()? {
            out.insert(r.get(0)?);
        }
        Ok(out)
    }

    /// Return all active-epoch persistent article IDs (`state = 3`)
    /// belonging to `group_id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_persistent_aids(
        &self,
        group_id: GroupId,
    ) -> Result<Vec<u32>, StoreError> {
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.aid FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND a.state = ?2 ",
            "ORDER BY ga.artnum ASC"
        ))?;
        let mut rows = stmt.query((
            group_id.get(),
            ArticleState::Persistent.as_i64(),
        ))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let aid_i64: i64 = r.get(0)?;
            if let Ok(aid) = u32::try_from(aid_i64) {
                out.push(aid);
            }
        }
        Ok(out)
    }

    /// Return active-epoch downloadable article IDs (`@`) belonging
    /// to `group_id` whose body is not yet locally fetched.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_downloadable_aids(
        &self,
        group_id: GroupId,
    ) -> Result<Vec<Aid>, StoreError> {
        let (_, _, dl_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Downloadable,
        )?;
        if dl_bm.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.artnum, ga.aid, a.state, a.xflags ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND a.state = 1 ",
            "  AND (a.xflags & ?2) = 0 ",
            "ORDER BY ga.artnum ASC"
        ))?;
        let mut rows =
            stmt.query((group_id.get(), XFLAG_FORGOTTEN))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let artnum_i64: i64 = r.get(0)?;
            if let Ok(artnum) = u32::try_from(artnum_i64)
                && dl_bm.contains(artnum)
            {
                out.push(Aid::new(r.get(1)?));
            }
        }
        Ok(out)
    }

    /// Return unfetched active-epoch candidates for Agent policy
    /// evaluation in `group_id`, ordered newest first.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_agent_fetch_candidates(
        &self,
        group_id: GroupId,
    ) -> Result<Vec<AgentFetchCandidate>, StoreError> {
        let (_, _, read_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Read,
        )?;
        let (_, _, dl_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Downloadable,
        )?;
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.artnum, ga.aid, a.bytes, a.lines ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND a.state = 1 ",
            "  AND (a.xflags & ?2) = 0 ",
            "ORDER BY ga.artnum DESC"
        ))?;
        let mut rows =
            stmt.query((group_id.get(), XFLAG_FORGOTTEN))?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let artnum_i64: i64 = r.get(0)?;
            let Ok(artnum) = u32::try_from(artnum_i64) else {
                continue;
            };
            let bytes = r
                .get::<_, Option<i64>>(2)?
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0);
            let lines = r
                .get::<_, Option<i64>>(3)?
                .and_then(|v| u32::try_from(v).ok())
                .unwrap_or(0);
            out.push(AgentFetchCandidate {
                aid: Aid::new(r.get(1)?),
                artnum,
                bytes,
                lines,
                is_unread: !read_bm.contains(artnum),
                is_downloadable: dl_bm.contains(artnum),
            });
        }
        Ok(out)
    }

    /// Return all active-epoch expiry candidates for `group_id`
    /// along with read, expirable, and protection flags.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite query failure.
    pub fn group_expiry_candidates(
        &self,
        group_id: GroupId,
    ) -> Result<Vec<ExpiryCandidateRow>, StoreError> {
        let (_, _, read_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Read,
        )?;
        let (_, _, tick_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Ticked,
        )?;
        let (_, _, dorm_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Dormant,
        )?;
        let (_, _, exp_bm) = load_group_mark_bitmap(
            &self.conn,
            group_id.get(),
            ArticleMark::Expirable,
        )?;
        let mut stmt = self.conn.prepare_cached(concat!(
            "SELECT ga.artnum, a.id, a.state, a.xflags, ",
            "a.date, a.arrived, a.loc ",
            "FROM group_article ga ",
            "JOIN group_info g ",
            "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
            "JOIN server s ON s.id = g.server ",
            "JOIN article a ON a.id = ga.aid ",
            "WHERE ga.grp = ?1 AND s.kind <> 'maildir' ",
            "  AND a.state IN (1, 2, 3) ",
            "ORDER BY ga.artnum ASC"
        ))?;
        let mut rows = stmt.query([group_id.get()])?;
        let mut out = Vec::new();
        while let Some(r) = rows.next()? {
            let artnum_i64: i64 = r.get(0)?;
            let Ok(artnum) = u32::try_from(artnum_i64) else {
                continue;
            };
            let state: i64 = r.get(2)?;
            let loc = r
                .get::<_, Option<i64>>(6)?
                .and_then(|v| PackLoc::from_raw(v).ok());
            let is_protected = state
                == ArticleState::Persistent.as_i64()
                || tick_bm.contains(artnum)
                || dorm_bm.contains(artnum);
            out.push(ExpiryCandidateRow {
                aid: Aid::new(r.get(1)?),
                artnum,
                state,
                xflags: r.get(3)?,
                date: r.get(4)?,
                arrived: r.get(5)?,
                loc,
                is_read: read_bm.contains(artnum),
                is_expirable: exp_bm.contains(artnum),
                is_protected,
            });
        }
        Ok(out)
    }
}
