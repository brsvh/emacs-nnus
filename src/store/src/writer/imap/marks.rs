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

//! IMAP mark buffers, archived `UIDVALIDITY` marks, `sflags` delta
//! helpers, and keyword persistence.

use std::collections::HashMap;

use roaring::RoaringBitmap;
use rusqlite::Transaction;

use crate::StoreError;
use crate::marks::{ArticleMark, deserialize_bitmap};
use crate::recovery::load_group_mark_bitmap;
use crate::writer::marks_global::write_group_mark_bitmap;

pub(super) const IMAP_BIT_SEEN: i64 = 1 << 0;
pub(super) const IMAP_BIT_ANSWERED: i64 = 1 << 1;
pub(super) const IMAP_BIT_FLAGGED: i64 = 1 << 2;

const SFLAG_MARK_MAP: [(i64, ArticleMark); 3] = [
    (IMAP_BIT_SEEN, ArticleMark::Read),
    (IMAP_BIT_ANSWERED, ArticleMark::Replied),
    (IMAP_BIT_FLAGGED, ArticleMark::Ticked),
];

pub(super) struct ImapMarkBuffers {
    pub(super) maps: [(i64, RoaringBitmap, bool); 10],
}

impl ImapMarkBuffers {
    pub(super) fn load(
        tx: &Transaction<'_>,
        group_id: i64,
    ) -> Result<Self, StoreError> {
        let mut maps: [(i64, RoaringBitmap, bool); 10] =
            std::array::from_fn(|_| (0, RoaringBitmap::new(), false));
        for kind in ArticleMark::ALL {
            let (_, ver, bm) =
                load_group_mark_bitmap(tx, group_id, kind)?;
            maps[kind as usize] = (ver, bm, false);
        }
        Ok(Self { maps })
    }

    pub(super) fn set(&mut self, kind: ArticleMark, uid: u32) {
        let entry = &mut self.maps[kind as usize];
        if entry.1.insert(uid) {
            entry.2 = true;
        }
    }

    pub(super) fn clear(&mut self, kind: ArticleMark, uid: u32) {
        let entry = &mut self.maps[kind as usize];
        if entry.1.remove(uid) {
            entry.2 = true;
        }
    }

    pub(super) fn clear_all(&mut self, uid: u32) {
        for kind in ArticleMark::ALL {
            self.clear(kind, uid);
        }
    }

    pub(super) fn flush(
        &mut self,
        tx: &Transaction<'_>,
        group_id: i64,
        epoch: i64,
    ) -> Result<(), StoreError> {
        for kind in ArticleMark::ALL {
            let (ver, bm, dirty) = &mut self.maps[kind as usize];
            if *dirty {
                *ver += 1;
                write_group_mark_bitmap(
                    tx, group_id, kind, epoch, *ver, bm,
                )?;
                *dirty = false;
            }
        }
        Ok(())
    }
}

pub(super) struct ArchivedEpochMarks {
    pub(super) old_aid_to_uid: HashMap<i64, (u32, i64)>,
    pub(super) bitmaps: [RoaringBitmap; 10],
}

impl ArchivedEpochMarks {
    pub(super) fn load_if_present(
        tx: &Transaction<'_>,
        group_id: i64,
        active_epoch: i64,
    ) -> Result<Option<Self>, StoreError> {
        let mut bitmaps: [RoaringBitmap; 10] =
            std::array::from_fn(|_| RoaringBitmap::new());
        let mut old_epoch_opt: Option<i64> = None;
        {
            let mut stmt = tx.prepare_cached(concat!(
                "SELECT kind, epoch, bitmap FROM mark ",
                "WHERE grp = ?1 AND kind >= 100 AND kind < 110 ",
                "  AND epoch <> ?2"
            ))?;
            let mut rows = stmt.query((group_id, active_epoch))?;
            while let Some(r) = rows.next()? {
                let kind_i64: i64 = r.get(0)?;
                let ep: i64 = r.get(1)?;
                let blob: Vec<u8> = r.get(2)?;
                let idx = usize::try_from(kind_i64 - 100).ok();
                if let Some(i) = idx
                    && i < 10
                {
                    old_epoch_opt = Some(ep);
                    bitmaps[i] = deserialize_bitmap(&blob)?;
                }
            }
        }
        let Some(old_ep) = old_epoch_opt else {
            return Ok(None);
        };
        let mut old_aid_to_uid = HashMap::new();
        {
            let mut stmt = tx.prepare_cached(concat!(
                "SELECT aid, artnum, sflags FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2"
            ))?;
            let mut rows = stmt.query((group_id, old_ep))?;
            while let Some(r) = rows.next()? {
                let aid: i64 = r.get(0)?;
                let artnum: i64 = r.get(1)?;
                let sflags: i64 = r.get(2)?;
                if let Ok(uid) = u32::try_from(artnum) {
                    old_aid_to_uid.insert(aid, (uid, sflags));
                }
            }
        }
        Ok(Some(Self {
            old_aid_to_uid,
            bitmaps,
        }))
    }
}

pub(super) fn apply_initial_sflags(
    marks: &mut ImapMarkBuffers,
    uid: u32,
    sflags: i64,
) {
    for (bit, kind) in SFLAG_MARK_MAP {
        if (sflags & bit) != 0 {
            marks.set(kind, uid);
        }
    }
}

pub(super) fn apply_sflag_delta(
    marks: &mut ImapMarkBuffers,
    uid: u32,
    old_sflags: i64,
    new_sflags: i64,
) -> bool {
    let diff = old_sflags ^ new_sflags;
    if diff == 0 {
        return false;
    }
    let mut changed = false;
    for (bit, kind) in SFLAG_MARK_MAP {
        if (diff & bit) != 0 {
            if (new_sflags & bit) != 0 {
                marks.set(kind, uid);
            } else {
                marks.clear(kind, uid);
            }
            changed = true;
        }
    }
    changed
}

pub(super) fn extra_gm_msgid(extra: Option<&str>) -> Option<u64> {
    let raw = extra?;
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    val.get("gm_msgid").and_then(serde_json::Value::as_u64)
}

pub(super) fn replace_keywords_in_tx(
    tx: &Transaction<'_>,
    server_id: i64,
    group_id: i64,
    epoch: i64,
    uid: u32,
    keywords: &[String],
    kw_cache: &mut HashMap<String, i64>,
) -> Result<(), StoreError> {
    let mut del = tx.prepare_cached(concat!(
        "DELETE FROM group_article_kw ",
        "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
    ))?;
    del.execute((group_id, epoch, i64::from(uid)))?;
    if keywords.is_empty() {
        return Ok(());
    }

    let mut sel_kw = tx.prepare_cached(concat!(
        "SELECT id FROM keyword ",
        "WHERE server = ?1 AND name = ?2"
    ))?;
    let mut ins_kw = tx.prepare_cached(concat!(
        "INSERT OR IGNORE INTO keyword(server, name) ",
        "VALUES (?1, ?2)"
    ))?;
    let mut ins_link = tx.prepare_cached(concat!(
        "INSERT OR IGNORE INTO group_article_kw(",
        "grp, epoch, artnum, kw",
        ") VALUES (?1, ?2, ?3, ?4)"
    ))?;

    for raw_kw in keywords {
        let kw = raw_kw.trim();
        if kw.is_empty() {
            continue;
        }
        let kw_id = if let Some(&id) = kw_cache.get(kw) {
            id
        } else {
            ins_kw.execute((server_id, kw))?;
            let id: i64 =
                sel_kw.query_row((server_id, kw), |r| r.get(0))?;
            kw_cache.insert(kw.to_owned(), id);
            id
        };
        ins_link.execute((group_id, epoch, i64::from(uid), kw_id))?;
    }
    Ok(())
}

pub(super) fn merge_json_params(
    existing: Option<&str>,
    key: &str,
    value: serde_json::Value,
) -> String {
    let mut map = existing
        .and_then(|s| {
            serde_json::from_str::<serde_json::Value>(s).ok()
        })
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();
    map.insert(key.to_owned(), value);
    serde_json::Value::Object(map).to_string()
}
