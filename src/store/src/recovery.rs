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

//! Startup crash recovery (open pack repair, cached unread
//! reconciliation, and `global_marks` journal replay/rebuild).

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use nnus_pack::{FsckOptions, PackDict, fsck_pack};
use roaring::RoaringBitmap;
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::Serialize;

use crate::StoreError;
use crate::marks::{
    ArticleMark, GlobalMarkKind, GlobalMarks, JournalOp, SyncRange,
    decode_aids_blob, deserialize_bitmap, serialize_bitmap,
};
use crate::state::{
    ArticleState, PACK_STATE_DEAD, PACK_STATE_OPEN, PACK_STATE_SEALED,
};

const SPOT_CHECK_LIMIT: usize = 1000;

/// Summary of actions taken during startup recovery.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RecoveryReport {
    /// Number of open `.nnpk` packfiles inspected.
    pub open_packs_checked: usize,
    /// Number of open `.nnpk` packfiles truncated/repaired.
    pub open_packs_repaired: usize,
    /// Number of groups whose cached `unread` was fixed.
    pub unread_fixed: usize,
    /// Number of `global_marks_journal` entries replayed.
    pub journal_replayed: usize,
    /// Number of `aid`s verified in the startup spot-check.
    pub spot_checked: usize,
    /// Whether `global_marks` was rebuilt from ground truth.
    pub rebuilt_global_marks: bool,
}

/// Read current `meta.marks_seq` (defaults to `0`).
pub(crate) fn read_marks_seq(
    conn: &Connection,
) -> Result<i64, StoreError> {
    let seq: Option<i64> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'marks_seq'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(seq.unwrap_or(0))
}

/// Load a single active-epoch group user mark bitmap from `mark`
/// (empty if absent or if the stored row belongs to an older epoch).
pub(crate) fn load_group_mark_bitmap(
    conn: &Connection,
    group_id: i64,
    kind: ArticleMark,
) -> Result<(i64, i64, RoaringBitmap), StoreError> {
    let row: Option<(i64, i64, Vec<u8>)> = conn
        .query_row(
            concat!(
                "SELECT m.epoch, m.version, m.bitmap ",
                "FROM mark m ",
                "JOIN group_info f ON f.id = m.grp ",
                "AND m.epoch = f.epoch ",
                "WHERE m.grp = ?1 AND m.kind = ?2"
            ),
            (group_id, kind as i64),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    match row {
        Some((epoch, version, blob)) => {
            Ok((epoch, version, deserialize_bitmap(&blob)?))
        }
        None => Ok((0, 0, RoaringBitmap::new())),
    }
}

/// Load a single active-epoch sync range bitmap from `sync_range`
/// (empty if absent or if the stored row belongs to an older epoch).
pub(crate) fn load_sync_range_bitmap(
    conn: &Connection,
    group_id: i64,
    kind: SyncRange,
) -> Result<(i64, i64, RoaringBitmap), StoreError> {
    let row: Option<(i64, i64, Vec<u8>)> = conn
        .query_row(
            concat!(
                "SELECT s.epoch, s.version, s.bitmap ",
                "FROM sync_range s ",
                "JOIN group_info f ON f.id = s.grp ",
                "AND s.epoch = f.epoch ",
                "WHERE s.grp = ?1 AND s.kind = ?2"
            ),
            (group_id, kind as i64),
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    match row {
        Some((epoch, version, blob)) => {
            Ok((epoch, version, deserialize_bitmap(&blob)?))
        }
        None => Ok((0, 0, RoaringBitmap::new())),
    }
}

/// Load all active-epoch `(group_id, kind)` bitmaps for `Read`,
/// `Ticked`, and `Dormant`.
pub(crate) fn load_all_agg_group_marks(
    conn: &Connection,
) -> Result<HashMap<(i64, ArticleMark), RoaringBitmap>, StoreError> {
    let mut map = HashMap::new();
    let mut stmt = conn.prepare(concat!(
        "SELECT m.grp, m.kind, m.bitmap FROM mark m ",
        "JOIN group_info f ON f.id = m.grp AND m.epoch = f.epoch ",
        "WHERE m.kind IN (0, 1, 2)"
    ))?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Vec<u8>>(2)?,
        ))
    })?;
    for row in rows {
        let (group, kind_raw, blob) = row?;
        if let Some(kind) = ArticleMark::from_i64(kind_raw) {
            map.insert((group, kind), deserialize_bitmap(&blob)?);
        }
    }
    Ok(map)
}

/// Compute the 4 global mark bits `(read_all, ticked_any,
/// dormant_any, persistent)` for a single `aid` directly from
/// `group_article`, `mark`, and `article.state`.
pub(crate) fn compute_aid_global_state(
    conn: &Connection,
    aid: i64,
    group_marks: &HashMap<(i64, ArticleMark), RoaringBitmap>,
) -> Result<(bool, bool, bool, bool), StoreError> {
    let state: Option<i64> = conn
        .query_row(
            "SELECT state FROM article WHERE id = ?1",
            [aid],
            |r| r.get(0),
        )
        .optional()?;
    let persistent = state == Some(ArticleState::Persistent.as_i64());

    let mut stmt = conn.prepare_cached(concat!(
        "SELECT m.grp, m.artnum ",
        "FROM group_article m ",
        "JOIN group_info f ON f.id = m.grp AND f.epoch = m.epoch ",
        "WHERE m.aid = ?1"
    ))?;
    let rows = stmt.query_map([aid], |r| {
        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
    })?;

    let mut has_active = false;
    let mut all_read = true;
    let mut ticked_any = false;
    let mut dormant_any = false;

    for row in rows {
        let (group, num_i64) = row?;
        let Ok(num) = u32::try_from(num_i64) else {
            continue;
        };
        has_active = true;
        let is_read = group_marks
            .get(&(group, ArticleMark::Read))
            .is_some_and(|bm| bm.contains(num));
        if !is_read {
            all_read = false;
        }
        if !ticked_any
            && group_marks
                .get(&(group, ArticleMark::Ticked))
                .is_some_and(|bm| bm.contains(num))
        {
            ticked_any = true;
        }
        if !dormant_any
            && group_marks
                .get(&(group, ArticleMark::Dormant))
                .is_some_and(|bm| bm.contains(num))
        {
            dormant_any = true;
        }
    }

    Ok((
        has_active && all_read,
        has_active && ticked_any,
        has_active && dormant_any,
        persistent,
    ))
}

/// Linear ground-truth rebuild of all 4 `GlobalMarks` bitmaps from
/// active-epoch `group_article`, `marks`, and persistent articles.
///
/// # Errors
///
/// Returns [`StoreError`] on SQLite or bitmap decoding errors.
pub(crate) fn rebuild_global_marks_from_truth(
    conn: &Connection,
) -> Result<GlobalMarks, StoreError> {
    let seq = read_marks_seq(conn)?;
    let group_marks = load_all_agg_group_marks(conn)?;

    let mut active_aids = RoaringBitmap::new();
    let mut unread_aids = RoaringBitmap::new();
    let mut ticked_any = RoaringBitmap::new();
    let mut dormant_any = RoaringBitmap::new();

    {
        let mut stmt = conn.prepare(concat!(
            "SELECT m.grp, m.artnum, m.aid ",
            "FROM group_article m ",
            "JOIN group_info f ON f.id = m.grp AND f.epoch = m.epoch"
        ))?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;

        for row in rows {
            let (group, num_i64, aid_i64) = row?;
            let (Ok(num), Ok(aid)) =
                (u32::try_from(num_i64), u32::try_from(aid_i64))
            else {
                continue;
            };
            active_aids.insert(aid);

            let is_read = group_marks
                .get(&(group, ArticleMark::Read))
                .is_some_and(|bm| bm.contains(num));
            if !is_read {
                unread_aids.insert(aid);
            }
            if group_marks
                .get(&(group, ArticleMark::Ticked))
                .is_some_and(|bm| bm.contains(num))
            {
                ticked_any.insert(aid);
            }
            if group_marks
                .get(&(group, ArticleMark::Dormant))
                .is_some_and(|bm| bm.contains(num))
            {
                dormant_any.insert(aid);
            }
        }
    }

    let read_all = active_aids - unread_aids;

    let mut persistent = RoaringBitmap::new();
    {
        let mut stmt =
            conn.prepare("SELECT id FROM article WHERE state = ?1")?;
        let rows = stmt
            .query_map([ArticleState::Persistent.as_i64()], |r| {
                r.get::<_, i64>(0)
            })?;
        for row in rows {
            if let Ok(aid) = u32::try_from(row?) {
                persistent.insert(aid);
            }
        }
    }

    let mut gm = GlobalMarks::with_seq(seq);
    *gm.bitmap_mut(GlobalMarkKind::ReadAll) = read_all;
    *gm.bitmap_mut(GlobalMarkKind::TickedAny) = ticked_any;
    *gm.bitmap_mut(GlobalMarkKind::DormantAny) = dormant_any;
    *gm.bitmap_mut(GlobalMarkKind::Persistent) = persistent;
    Ok(gm)
}

/// Persist all 4 `global_marks` snapshot rows and prune applied
/// journal entries in one transaction.
pub(crate) fn persist_global_marks_snapshot(
    tx: &Transaction<'_>,
    gm: &GlobalMarks,
) -> Result<(), StoreError> {
    let built_seq = gm.seq();
    let mut stmt = tx.prepare_cached(concat!(
        "INSERT INTO global_marks(kind, bitmap, built_seq) ",
        "VALUES (?1, ?2, ?3) ",
        "ON CONFLICT(kind) DO UPDATE SET ",
        "bitmap = excluded.bitmap, ",
        "built_seq = excluded.built_seq"
    ))?;
    for kind in GlobalMarkKind::ALL {
        let blob = serialize_bitmap(gm.bitmap(kind))?;
        stmt.execute((kind.as_i64(), blob, built_seq))?;
    }
    tx.execute(
        "DELETE FROM global_marks_journal WHERE seq <= ?1",
        [built_seq],
    )?;
    Ok(())
}

/// Load `global_marks` snapshot and replay `global_marks_journal`
/// without mutating SQLite.  Returns `Ok(None)` if the snapshot is
/// missing, corrupt, or sequence-mismatched.
pub(crate) fn load_and_replay_global_marks(
    conn: &Connection,
) -> Result<Option<(GlobalMarks, usize)>, StoreError> {
    let target_seq = read_marks_seq(conn)?;
    let mut stmt = conn.prepare(concat!(
        "SELECT kind, bitmap, built_seq FROM global_marks ",
        "ORDER BY kind"
    ))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Vec<u8>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    if rows.len() != 4 {
        return Ok(None);
    }

    let built_seq = rows[0].2;
    if built_seq > target_seq
        || rows.iter().any(|(_, _, s)| *s != built_seq)
    {
        return Ok(None);
    }

    let mut gm = GlobalMarks::with_seq(built_seq);
    for (kind_raw, blob, _) in rows {
        let Some(kind) = GlobalMarkKind::from_i64(kind_raw) else {
            return Ok(None);
        };
        let Ok(bm) = deserialize_bitmap(&blob) else {
            return Ok(None);
        };
        *gm.bitmap_mut(kind) = bm;
    }

    let mut jstmt = conn.prepare(concat!(
        "SELECT seq, kind, op, aids FROM global_marks_journal ",
        "WHERE seq > ?1 ORDER BY seq ASC"
    ))?;
    let jrows = jstmt.query_map([built_seq], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, Vec<u8>>(3)?,
        ))
    })?;

    let mut replayed = 0usize;
    for row in jrows {
        let (seq, kind_raw, op_raw, aids_blob) = row?;
        let (Some(kind), Some(op)) = (
            GlobalMarkKind::from_i64(kind_raw),
            JournalOp::from_i64(op_raw),
        ) else {
            return Ok(None);
        };
        let Ok(aids) = decode_aids_blob(&aids_blob) else {
            return Ok(None);
        };
        gm.apply_journal(seq, kind, op, &aids);
        replayed += 1;
    }

    if gm.seq() != target_seq {
        return Ok(None);
    }
    Ok(Some((gm, replayed)))
}

/// Compute exact unread count for one group's active epoch.
pub(crate) fn compute_group_unread(
    conn: &Connection,
    group_id: i64,
    epoch: i64,
    read_bm: &RoaringBitmap,
) -> Result<i64, StoreError> {
    let mut stmt = conn.prepare_cached(concat!(
        "SELECT artnum FROM group_article ",
        "WHERE grp = ?1 AND epoch = ?2"
    ))?;
    let rows =
        stmt.query_map((group_id, epoch), |r| r.get::<_, i64>(0))?;
    let mut unread = 0i64;
    for row in rows {
        let num_i64 = row?;
        let is_read = u32::try_from(num_i64)
            .ok()
            .is_some_and(|n| read_bm.contains(n));
        if !is_read {
            unread += 1;
        }
    }
    Ok(unread)
}

/// Execute startup recovery stages (pack repair, unread
/// reconciliation, and `global_marks` replay/spot-check) on an
/// open read-write connection and return the verified in-memory
/// [`GlobalMarks`].
///
/// # Errors
///
/// Returns [`StoreError`] on SQLite failure.
pub(crate) fn recover_connection(
    conn: &mut Connection,
) -> Result<(GlobalMarks, RecoveryReport), StoreError> {
    let mut report = RecoveryReport::default();

    // Check/repair any state=0 (open) packfiles recorded in DB,
    // loading their registered Zstd dictionary when `pack.dict > 0`.
    {
        struct OpenPackRow {
            id: i64,
            path: String,
            dict_id: i64,
            dict_scope: String,
            dict_path: String,
            frames: i64,
            bytes: i64,
        }
        let open_packs: Vec<OpenPackRow> = {
            let mut stmt = conn.prepare(concat!(
                "SELECT p.id, p.path, p.dict, z.scope, z.path, ",
                "p.frames, p.bytes ",
                "FROM pack p JOIN zdict z ON z.id = p.dict ",
                "WHERE p.state = ?1"
            ))?;
            stmt.query_map([PACK_STATE_OPEN], |r| {
                Ok(OpenPackRow {
                    id: r.get(0)?,
                    path: r.get(1)?,
                    dict_id: r.get(2)?,
                    dict_scope: r.get(3)?,
                    dict_path: r.get(4)?,
                    frames: r.get(5)?,
                    bytes: r.get(6)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?
        };
        let mut repaired_rows: Vec<(i64, i64, i64, i64)> = Vec::new();
        for row in open_packs {
            let path = Path::new(&row.path);
            if !path.is_file() {
                continue;
            }
            report.open_packs_checked += 1;

            // Defense-in-depth: if an unreferenced open packfile is
            // 0 bytes on disk, remove it and mark the pack dead (3).
            let file_len =
                fs::metadata(path).map(|m| m.len()).unwrap_or(0);
            if file_len == 0 {
                let ref_count: i64 = conn.query_row(
                    concat!(
                        "SELECT COUNT(*) FROM article ",
                        "WHERE loc IS NOT NULL ",
                        "AND (loc >> 32) = ?1"
                    ),
                    [row.id],
                    |r| r.get(0),
                )?;
                if ref_count == 0 {
                    let _ = fs::remove_file(path);
                    report.open_packs_repaired += 1;
                    repaired_rows.push((
                        row.id,
                        0,
                        0,
                        PACK_STATE_DEAD,
                    ));
                    continue;
                }
            }

            let dict = if row.dict_id > 0
                && !row.dict_path.trim().is_empty()
            {
                let did =
                    u32::try_from(row.dict_id).map_err(|_| {
                        StoreError::InvalidInput(
                            "zdict id overflow".to_owned(),
                        )
                    })?;
                Some(
                    PackDict::load(
                        did,
                        &row.dict_scope,
                        Path::new(&row.dict_path),
                    )
                    .map_err(|e| {
                        StoreError::InvalidInput(format!(
                            "recovery dict load for {}: {e}",
                            row.path
                        ))
                    })?,
                )
            } else {
                None
            };
            let rep = fsck_pack(
                path,
                dict.as_ref(),
                FsckOptions { repair_open: true },
            )
            .map_err(|e| {
                StoreError::InvalidInput(format!(
                    "recovery fsck failed for {}: {e}",
                    row.path
                ))
            })?;
            if !rep.ok {
                return Err(StoreError::InvalidInput(format!(
                    concat!(
                        "recovery fsck failed for {} ",
                        "(corrupt_offset={:?})"
                    ),
                    row.path, rep.first_corrupt_offset
                )));
            }
            let new_len = fs::metadata(path)
                .map(|m| i64::try_from(m.len()).unwrap_or(0))
                .unwrap_or(0);
            let frames =
                i64::try_from(rep.valid_records).unwrap_or(0);
            if rep.repaired
                || rep.sealed
                || frames != row.frames
                || new_len != row.bytes
            {
                if rep.repaired {
                    report.open_packs_repaired += 1;
                }
                let next_state = if rep.sealed {
                    PACK_STATE_SEALED
                } else {
                    PACK_STATE_OPEN
                };
                repaired_rows
                    .push((row.id, frames, new_len, next_state));
            }
        }
        if !repaired_rows.is_empty() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
                .unwrap_or(0);
            let tx = conn.transaction()?;
            {
                let mut upd = tx.prepare_cached(concat!(
                    "UPDATE pack SET frames = ?1, bytes = ?2, ",
                    "live_frames = MIN(live_frames, ?1), ",
                    "live_bytes = MIN(live_bytes, ?2), ",
                    "state = ?3, ",
                    "sealed = CASE WHEN ?3 = 1 ",
                    "THEN COALESCE(sealed, ?4) ELSE sealed END ",
                    "WHERE id = ?5"
                ))?;
                for (pid, frames, bytes, state) in repaired_rows {
                    upd.execute((frames, bytes, state, now, pid))?;
                }
            }
            tx.commit()?;
        }
    }

    // Reconcile group_info.unread against active rows and marks.
    {
        let groups: Vec<(i64, i64, i64)> = {
            let mut fstmt = conn.prepare(concat!(
                "SELECT id, epoch, unread FROM group_info ",
                "ORDER BY id",
            ))?;
            fstmt
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut updates = Vec::new();
        for (gid, epoch, cached_unread) in groups {
            let (_, _, read_bm) =
                load_group_mark_bitmap(conn, gid, ArticleMark::Read)?;
            let truth_unread =
                compute_group_unread(conn, gid, epoch, &read_bm)?;
            if truth_unread != cached_unread {
                updates.push((gid, truth_unread));
            }
        }
        if !updates.is_empty() {
            let tx = conn.transaction()?;
            for (gid, unread) in updates {
                tx.execute(
                    "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                    (unread, gid),
                )?;
                report.unread_fixed += 1;
            }
            tx.commit()?;
        }
    }

    // Load global_marks snapshot, replay journal, and spot-check.
    let loaded = load_and_replay_global_marks(conn)?;
    let mut need_rebuild = true;
    let mut gm = GlobalMarks::default();

    if let Some((candidate, replayed)) = loaded {
        report.journal_replayed = replayed;
        let (ok, checked) =
            spot_check_global_marks(conn, &candidate)?;
        report.spot_checked = checked;
        if ok {
            gm = candidate;
            need_rebuild = false;
        }
    }

    if need_rebuild {
        gm = rebuild_global_marks_from_truth(conn)?;
        let tx = conn.transaction()?;
        persist_global_marks_snapshot(&tx, &gm)?;
        tx.commit()?;
        report.rebuilt_global_marks = true;
    }

    Ok((gm, report))
}

fn spot_check_global_marks(
    conn: &Connection,
    gm: &GlobalMarks,
) -> Result<(bool, usize), StoreError> {
    let total: i64 =
        conn.query_row("SELECT COUNT(*) FROM article", [], |r| {
            r.get(0)
        })?;
    if total == 0 {
        return Ok((true, 0));
    }

    let step = (total / (SPOT_CHECK_LIMIT as i64)).max(1);
    let mut stmt = conn.prepare(
        "SELECT id FROM article WHERE (id % ?1) = 0 LIMIT ?2",
    )?;
    let aids: Vec<i64> = stmt
        .query_map((step, SPOT_CHECK_LIMIT as i64), |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;

    let group_marks = load_all_agg_group_marks(conn)?;
    let mut checked = 0usize;

    for aid in aids {
        let Ok(aid_u32) = u32::try_from(aid) else {
            continue;
        };
        let (r, t, d, p) =
            compute_aid_global_state(conn, aid, &group_marks)?;
        checked += 1;
        if gm.bitmap(GlobalMarkKind::ReadAll).contains(aid_u32) != r
            || gm.bitmap(GlobalMarkKind::TickedAny).contains(aid_u32)
                != t
            || gm.bitmap(GlobalMarkKind::DormantAny).contains(aid_u32)
                != d
            || gm.bitmap(GlobalMarkKind::Persistent).contains(aid_u32)
                != p
        {
            return Ok((false, checked));
        }
    }
    Ok((true, checked))
}
