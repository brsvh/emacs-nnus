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

//! Group kill/yank, manual reordering, and sorting mutations.

use std::collections::{HashMap, HashSet};

use nnus_core::GroupId;
use rusqlite::{OptionalExtension, Transaction};

use super::StoreWriter;
use super::cmd::WriteCmd;
use super::engine::WriterEngine;
use crate::StoreError;
use crate::state::{
    GroupSortKey, LEVEL_DEFAULT_SUBSCRIBED, LEVEL_KILLED,
    LEVEL_ZOMBIE, validate_group_level,
};

impl StoreWriter {
    /// Mark `group` killed (`level = 9`) and return its prior level.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` does not exist.
    pub fn kill_group(
        &self,
        group: GroupId,
    ) -> Result<i64, StoreError> {
        self.call(|reply| WriteCmd::KillGroup { group, reply })
    }

    /// Mark matching groups killed (`level = 9`) in a single
    /// transaction and return `(gid, prev_level)` pairs in `pos`
    /// order.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if level bounds are
    /// invalid, or [`StoreError::NotFound`] if an explicit target is
    /// missing.
    pub fn kill_groups(
        &self,
        targets: Option<&[GroupId]>,
        exact_level: Option<i64>,
        level_max: Option<i64>,
    ) -> Result<Vec<(GroupId, i64)>, StoreError> {
        if let Some(lv) = exact_level {
            validate_group_level(lv)?;
        }
        if let Some(lv) = level_max {
            validate_group_level(lv)?;
        }
        self.call(|reply| WriteCmd::KillGroups {
            targets: targets.map(<[GroupId]>::to_vec),
            exact_level,
            level_max,
            reply,
        })
    }

    /// Restore a killed/unsubscribed group to `restore_level`
    /// (defaulting to [`LEVEL_DEFAULT_SUBSCRIBED`] = `3`) and return
    /// the resulting level.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if `restore_level` is
    /// outside `1..=9`, or [`StoreError::NotFound`] if missing.
    pub fn yank_group(
        &self,
        group: GroupId,
        restore_level: Option<i64>,
    ) -> Result<i64, StoreError> {
        if let Some(lv) = restore_level {
            validate_group_level(lv)?;
        }
        self.call(|reply| WriteCmd::YankGroup {
            group,
            restore_level,
            reply,
        })
    }

    /// Restore killed `(gid, restore_level)` entries and reposition
    /// them immediately before `before` (or at the end if `None`),
    /// returning `(gid, level, pos)` triples.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if any referenced group is
    /// missing.
    pub fn yank_groups_before(
        &self,
        entries: &[(GroupId, i64)],
        before: Option<GroupId>,
    ) -> Result<Vec<(GroupId, i64, i64)>, StoreError> {
        self.call(|reply| WriteCmd::YankGroupsBefore {
            entries: entries.to_vec(),
            before,
            reply,
        })
    }

    /// Move `group` by relative `delta` or immediately before
    /// `before`, persisting compacted `pos` values.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` or `before` is
    /// missing, or [`StoreError::InvalidInput`] if neither `delta`
    /// nor `before` is provided.
    pub fn move_group(
        &self,
        group: GroupId,
        delta: Option<i64>,
        before: Option<GroupId>,
    ) -> Result<Vec<(GroupId, i64)>, StoreError> {
        if delta.is_none() && before.is_none() {
            return Err(StoreError::InvalidInput(
                "move_group requires delta or before".to_owned(),
            ));
        }
        self.call(|reply| WriteCmd::MoveGroup {
            group,
            delta,
            before,
            reply,
        })
    }

    /// Sort all groups (or only `targets` within their existing
    /// positions) by `by`, persisting compacted `pos` values.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn sort_groups(
        &self,
        by: GroupSortKey,
        reverse: bool,
        targets: Option<&[GroupId]>,
    ) -> Result<Vec<(GroupId, i64)>, StoreError> {
        self.call(|reply| WriteCmd::SortGroups {
            by,
            reverse,
            targets: targets.map(<[GroupId]>::to_vec),
            reply,
        })
    }
}

impl WriterEngine {
    pub(super) fn kill_group(
        &mut self,
        group: GroupId,
    ) -> Result<i64, StoreError> {
        self.set_group_level(group, LEVEL_KILLED)
    }

    pub(super) fn kill_groups(
        &mut self,
        targets: Option<&[GroupId]>,
        exact_level: Option<i64>,
        level_max: Option<i64>,
    ) -> Result<Vec<(GroupId, i64)>, StoreError> {
        let tx = self.conn.transaction()?;
        let mut pairs: Vec<(GroupId, i64)> = Vec::new();
        if let Some(ids) = targets {
            let mut sel = tx.prepare_cached(
                "SELECT level FROM group_info WHERE id = ?1",
            )?;
            for &gid in ids {
                let prev: i64 = sel
                    .query_row([gid.get()], |r| r.get(0))
                    .optional()?
                    .ok_or_else(|| {
                        StoreError::NotFound(format!(
                            "group {}",
                            gid.get()
                        ))
                    })?;
                pairs.push((gid, prev));
            }
        } else if let Some(lv) = exact_level {
            let mut stmt = tx.prepare(concat!(
                "SELECT id, level FROM group_info ",
                "WHERE level = ?1 ORDER BY pos, id"
            ))?;
            let rows = stmt.query_map([lv], |r| {
                Ok((GroupId::new(r.get(0)?), r.get(1)?))
            })?;
            for row in rows {
                pairs.push(row?);
            }
        } else if let Some(max_lv) = level_max {
            let mut stmt = tx.prepare(concat!(
                "SELECT id, level FROM group_info ",
                "WHERE level <= ?1 AND level < ?2 ",
                "ORDER BY pos, id"
            ))?;
            let rows = stmt
                .query_map((max_lv, LEVEL_KILLED), |r| {
                    Ok((GroupId::new(r.get(0)?), r.get(1)?))
                })?;
            for row in rows {
                pairs.push(row?);
            }
        }
        {
            let mut upd = tx.prepare_cached(
                "UPDATE group_info SET level = ?1 WHERE id = ?2",
            )?;
            for &(gid, _) in &pairs {
                upd.execute((LEVEL_KILLED, gid.get()))?;
            }
        }
        tx.commit()?;
        Ok(pairs)
    }

    pub(super) fn yank_group(
        &mut self,
        group: GroupId,
        restore_level: Option<i64>,
    ) -> Result<i64, StoreError> {
        let target = validate_group_level(
            restore_level.unwrap_or(LEVEL_DEFAULT_SUBSCRIBED),
        )?;
        let _prev = self.set_group_level(group, target)?;
        Ok(target)
    }

    pub(super) fn yank_groups_before(
        &mut self,
        entries: &[(GroupId, i64)],
        before: Option<GroupId>,
    ) -> Result<Vec<(GroupId, i64, i64)>, StoreError> {
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.conn.transaction()?;
        let mut order = load_group_order_in_tx(&tx)?;
        let existing: HashSet<i64> = order.iter().copied().collect();
        if let Some(b) = before
            && !existing.contains(&b.get())
        {
            return Err(StoreError::NotFound(format!(
                "group {}",
                b.get()
            )));
        }
        let mut restored: Vec<(GroupId, i64)> =
            Vec::with_capacity(entries.len());
        let mut moving_ids = HashSet::new();
        for &(gid, raw_lv) in entries {
            if !existing.contains(&gid.get()) {
                return Err(StoreError::NotFound(format!(
                    "group {}",
                    gid.get()
                )));
            }
            let lv = if raw_lv >= LEVEL_ZOMBIE
                || validate_group_level(raw_lv).is_err()
            {
                LEVEL_DEFAULT_SUBSCRIBED
            } else {
                raw_lv
            };
            if moving_ids.insert(gid.get()) {
                restored.push((gid, lv));
            }
        }
        order.retain(|id| !moving_ids.contains(id));
        let insert_at = before
            .and_then(|b| order.iter().position(|&id| id == b.get()))
            .unwrap_or(order.len());
        let insert_ids: Vec<i64> =
            restored.iter().map(|(g, _)| g.get()).collect();
        order.splice(insert_at..insert_at, insert_ids);
        let pos_map = write_group_order_in_tx(&tx, &order)?;
        {
            let mut upd = tx.prepare_cached(
                "UPDATE group_info SET level = ?1 WHERE id = ?2",
            )?;
            for &(gid, lv) in &restored {
                upd.execute((lv, gid.get()))?;
            }
        }
        tx.commit()?;
        let out = restored
            .into_iter()
            .map(|(gid, lv)| {
                let p = pos_map.get(&gid.get()).copied().unwrap_or(0);
                (gid, lv, p)
            })
            .collect();
        Ok(out)
    }

    pub(super) fn move_group(
        &mut self,
        group: GroupId,
        delta: Option<i64>,
        before: Option<GroupId>,
    ) -> Result<Vec<(GroupId, i64)>, StoreError> {
        let tx = self.conn.transaction()?;
        let mut order = load_group_order_in_tx(&tx)?;
        let Some(cur_idx) =
            order.iter().position(|&id| id == group.get())
        else {
            return Err(StoreError::NotFound(format!(
                "group {}",
                group.get()
            )));
        };
        order.remove(cur_idx);
        let new_idx = if let Some(b) = before {
            order.iter().position(|&id| id == b.get()).ok_or_else(
                || StoreError::NotFound(format!("group {}", b.get())),
            )?
        } else {
            let d = delta.unwrap_or(0);
            let target =
                i64::try_from(cur_idx).unwrap_or(0).saturating_add(d);
            usize::try_from(target.max(0))
                .unwrap_or(0)
                .min(order.len())
        };
        order.insert(new_idx, group.get());
        let _ = write_group_order_in_tx(&tx, &order)?;
        tx.commit()?;
        Ok(order
            .into_iter()
            .enumerate()
            .map(|(i, id)| {
                (GroupId::new(id), i64::try_from(i + 1).unwrap_or(0))
            })
            .collect())
    }

    pub(super) fn sort_groups(
        &mut self,
        by: GroupSortKey,
        reverse: bool,
        targets: Option<&[GroupId]>,
    ) -> Result<Vec<(GroupId, i64)>, StoreError> {
        #[derive(Clone)]
        struct SortEntry {
            id: i64,
            server_name: String,
            name: String,
            real_name: String,
            unread: i64,
            level: i64,
            orig_idx: usize,
        }

        let tx = self.conn.transaction()?;
        let mut rows: Vec<SortEntry> = Vec::new();
        {
            let mut stmt = tx.prepare(concat!(
                "SELECT g.id, s.name, g.name, g.unread, g.level ",
                "FROM group_info g ",
                "JOIN server s ON s.id = g.server ",
                "ORDER BY g.pos, g.id"
            ))?;
            let mapped = stmt.query_map([], |r| {
                let id: i64 = r.get(0)?;
                let server_name: String = r.get(1)?;
                let name: String = r.get(2)?;
                let unread: i64 = r.get(3)?;
                let level: i64 = r.get(4)?;
                let real_name = name.split_once(':').map_or_else(
                    || name.clone(),
                    |(_, r)| r.to_owned(),
                );
                Ok((id, server_name, name, real_name, unread, level))
            })?;
            for (idx, item) in mapped.enumerate() {
                let (id, srv_name, name, real_name, unread, level) =
                    item?;
                rows.push(SortEntry {
                    id,
                    server_name: srv_name,
                    name,
                    real_name,
                    unread,
                    level,
                    orig_idx: idx,
                });
            }
        }

        let cmp = |a: &SortEntry, b: &SortEntry| {
            let ord = match by {
                GroupSortKey::Alphabet => a
                    .name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase()),
                GroupSortKey::RealName => a
                    .real_name
                    .to_ascii_lowercase()
                    .cmp(&b.real_name.to_ascii_lowercase()),
                GroupSortKey::Unread => b.unread.cmp(&a.unread),
                GroupSortKey::Level => a.level.cmp(&b.level),
                GroupSortKey::Method => a
                    .server_name
                    .to_ascii_lowercase()
                    .cmp(&b.server_name.to_ascii_lowercase())
                    .then_with(|| {
                        a.name
                            .to_ascii_lowercase()
                            .cmp(&b.name.to_ascii_lowercase())
                    }),
                GroupSortKey::Rank => {
                    a.level.cmp(&b.level).then_with(|| {
                        a.name
                            .to_ascii_lowercase()
                            .cmp(&b.name.to_ascii_lowercase())
                    })
                }
            };
            let ord = if reverse { ord.reverse() } else { ord };
            ord.then_with(|| a.orig_idx.cmp(&b.orig_idx))
                .then_with(|| a.id.cmp(&b.id))
        };

        let final_ids: Vec<i64> = if let Some(tids) = targets {
            let set: HashSet<i64> =
                tids.iter().map(|g| g.get()).collect();
            let mut slots = Vec::new();
            let mut selected = Vec::new();
            for (i, entry) in rows.iter().enumerate() {
                if set.contains(&entry.id) {
                    slots.push(i);
                    selected.push(entry.clone());
                }
            }
            selected.sort_by(cmp);
            let mut ids: Vec<i64> =
                rows.iter().map(|e| e.id).collect();
            for (slot, entry) in slots.into_iter().zip(selected) {
                ids[slot] = entry.id;
            }
            ids
        } else {
            rows.sort_by(cmp);
            rows.iter().map(|e| e.id).collect()
        };

        let _ = write_group_order_in_tx(&tx, &final_ids)?;
        tx.commit()?;
        Ok(final_ids
            .into_iter()
            .enumerate()
            .map(|(i, id)| {
                (GroupId::new(id), i64::try_from(i + 1).unwrap_or(0))
            })
            .collect())
    }
}

pub(super) fn load_group_order_in_tx(
    tx: &Transaction<'_>,
) -> Result<Vec<i64>, StoreError> {
    let mut stmt =
        tx.prepare("SELECT id FROM group_info ORDER BY pos, id")?;
    let rows = stmt.query_map([], |r| r.get::<_, i64>(0))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

pub(super) fn write_group_order_in_tx(
    tx: &Transaction<'_>,
    order: &[i64],
) -> Result<HashMap<i64, i64>, StoreError> {
    let mut upd = tx.prepare_cached(
        "UPDATE group_info SET pos = ?1 WHERE id = ?2",
    )?;
    let mut map = HashMap::with_capacity(order.len());
    for (idx, &gid) in order.iter().enumerate() {
        let pos = i64::try_from(idx + 1).unwrap_or(0);
        upd.execute((pos, gid))?;
        map.insert(gid, pos);
    }
    Ok(map)
}
