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

//! Three-stage local cache body eviction and header forgetting.

use std::collections::{HashMap, HashSet};

use nnus_core::{Aid, GroupId, PackId, now_unix_secs};
use nnus_pack::{PackReader, Pool};
use nnus_store::{
    ArticleState, ExpireBodyItem, StoreReader, StoreWriter,
    XFLAG_FORGOTTEN,
};

use crate::SyncError;

use super::compact::compact_pool;
use super::target::open_cached_reader;
use super::{
    CompactConfig, CompactReport, ExpireConfig, ExpireReport,
    LOC_MIGRATION_BATCH_SIZE, is_cancelled,
};

/// Run three-stage local expiry (cache body eviction, optional
/// `Overview -> Forgotten` header expiry, and cache pack compaction).
///
/// Guarantees:
/// - `Persistent`, `Ticked`, and `Dormant` rows are never expired.
/// - `mark` and `sync_range` bitmaps are never mutated.
/// - `article.mime_class` is preserved on `Fetched -> Overview`.
/// - `Overview -> Forgotten` enqueues `index_queue(op = 4)` while
///   retaining `sync_range[ov_synced]`.
///
/// # Errors
///
/// Returns [`SyncError`] on SQLite or pack I/O failure.
pub fn run_local_expiry(
    store_writer: &StoreWriter,
    reader: &StoreReader,
    cfg: &ExpireConfig,
) -> Result<ExpireReport, SyncError> {
    let now_secs = cfg.now_secs.unwrap_or_else(now_unix_secs);
    let maildir_servers: HashSet<i64> = reader
        .server_list()?
        .into_iter()
        .filter(|s| s.kind == "maildir")
        .map(|s| s.id)
        .collect();
    let all_groups =
        reader.group_list(nnus_store::LEVEL_KILLED, false)?;
    let target_set: Option<HashSet<i64>> = if cfg.groups.is_empty() {
        None
    } else {
        Some(cfg.groups.iter().map(|g| g.get()).collect())
    };

    // External Maildir servers are strictly exempt from Expiry at
    // both backend and SQL layers so user mail files are never
    // evicted or unlinked.
    let selected: Vec<(GroupId, String)> = all_groups
        .into_iter()
        .filter(|g| {
            !maildir_servers.contains(&g.server_id)
                && target_set
                    .as_ref()
                    .is_none_or(|set| set.contains(&g.id))
        })
        .map(|g| (GroupId::new(g.id), g.name))
        .collect();

    let mut body_items: Vec<ExpireBodyItem> = Vec::new();
    let mut seen_body_aids: HashSet<i64> = HashSet::new();
    let mut forget_aids: Vec<Aid> = Vec::new();
    let mut seen_forget_aids: HashSet<i64> = HashSet::new();
    let mut pack_readers: HashMap<PackId, PackReader> =
        HashMap::new();

    for (gid, gname) in &selected {
        let (_, cat) = cfg.agent.effective_category_for_group(gname);
        let candidates = reader.group_expiry_candidates(*gid)?;
        for cand in candidates {
            if cand.is_protected {
                continue;
            }
            let ts = cand.arrived.or(cand.date).unwrap_or(0);
            let age_secs = now_secs.saturating_sub(ts);

            let expirable_due = cand.is_expirable
                && (cfg.now
                    || age_secs
                        >= i64::from(cat.expirable_wait_days)
                            * 86_400);
            let read_due = cand.is_read
                && cat.expire_read_days > 0
                && age_secs
                    >= i64::from(cat.expire_read_days) * 86_400;
            let unread_due = !cand.is_read
                && cat.expire_unread_days > 0
                && age_secs
                    >= i64::from(cat.expire_unread_days) * 86_400;

            let mut will_be_overview =
                cand.state == ArticleState::Overview.as_i64();

            if cand.state == ArticleState::Fetched.as_i64()
                && (expirable_due || read_due || unread_due)
                && let Some(loc) = cand.loc
            {
                if seen_body_aids.insert(cand.aid.get()) {
                    let comp_bytes = open_cached_reader(
                        &mut pack_readers,
                        reader,
                        loc.pack_id(),
                    )?
                    .and_then(|pr| {
                        pr.read_record_header_loc(loc).ok()
                    })
                    .map_or(0, |h| i64::from(h.comp_len));
                    body_items.push(ExpireBodyItem {
                        aid: cand.aid,
                        old_loc: loc,
                        comp_bytes,
                    });
                }
                will_be_overview = true;
            }

            let forget_due = (cat.forget_after_days > 0
                && age_secs
                    >= i64::from(cat.forget_after_days) * 86_400)
                || (cfg.forget_headers && expirable_due);

            if will_be_overview
                && forget_due
                && (cand.xflags & XFLAG_FORGOTTEN) == 0
                && seen_forget_aids.insert(cand.aid.get())
            {
                forget_aids.push(cand.aid);
            }
        }
    }

    // Release read handles before any packfile unlink in Stage 3.
    drop(pack_readers);

    let candidate_aids: Vec<u32> = body_items
        .iter()
        .filter_map(|it| u32::try_from(it.aid.get()).ok())
        .collect();
    let mut bodies_expired = 0usize;
    let mut body_iter = body_items.into_iter();
    loop {
        if is_cancelled(cfg.cancel.as_ref()) {
            break;
        }
        let chunk: Vec<ExpireBodyItem> = body_iter
            .by_ref()
            .take(LOC_MIGRATION_BATCH_SIZE)
            .collect();
        if chunk.is_empty() {
            break;
        }
        bodies_expired +=
            store_writer.expire_article_bodies(chunk)?;
    }

    let mut headers_forgotten = 0usize;
    let mut forget_iter = forget_aids.into_iter();
    loop {
        if is_cancelled(cfg.cancel.as_ref()) {
            break;
        }
        let chunk: Vec<Aid> = forget_iter
            .by_ref()
            .take(LOC_MIGRATION_BATCH_SIZE)
            .collect();
        if chunk.is_empty() {
            break;
        }
        headers_forgotten +=
            store_writer.forget_article_headers(chunk)?;
    }

    let compaction =
        if cfg.compact && !is_cancelled(cfg.cancel.as_ref()) {
            compact_pool(
                store_writer,
                reader,
                &CompactConfig {
                    pool: Pool::Cache,
                    pool_dir: cfg.cache_dir.clone(),
                    level: None,
                    force: false,
                    now_secs: Some(now_secs),
                    cancel: cfg.cancel.clone(),
                },
            )?
        } else {
            CompactReport::default()
        };

    Ok(ExpireReport {
        groups: selected.len(),
        bodies_expired,
        headers_forgotten,
        compaction,
        expired_aids: if bodies_expired > 0 {
            candidate_aids
        } else {
            Vec::new()
        },
    })
}
