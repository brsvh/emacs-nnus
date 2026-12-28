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

//! Cross-pool persistence migration (`*`/`M-*`), local cache/header
//! expiry (`B e`/`C-c C-x`), and dual-pool `.nnpk` compaction.

mod compact;
mod expire;
mod mail_expiry;
mod persist;
pub(crate) mod target;

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use nnus_core::{AgentConfig, GroupId};
use nnus_pack::Pool;
use nnus_store::{
    ArticleLocMigration, ArticleLocRow, StoreWriter, TargetPackUpdate,
};
use serde::Serialize;

use crate::SyncError;

pub use compact::compact_pool;
pub use expire::run_local_expiry;
pub use mail_expiry::{MailExpiryReport, run_writable_mail_expiry};
pub use persist::{
    migrate_articles_pool, store_downloaded_persistent_articles,
};

/// Summary returned by [`migrate_articles_pool`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PersistMigrationReport {
    /// Articles whose pool/residency changed locally.
    pub migrated: usize,
    /// Articles already in the target residency state.
    pub already: usize,
    /// Articles skipped (missing, sparse, or unreadable).
    pub skipped: usize,
    /// Total compressed bytes appended to the destination pool.
    pub moved_bytes: u64,
    /// Articles in `Overview` (`loc IS NULL`) needing online fetch
    /// before they can enter `Pool::Persistent`.
    #[serde(skip)]
    pub needs_fetch: Vec<ArticleLocRow>,
    /// Article IDs whose local pool/residency actually changed.
    #[serde(skip)]
    pub migrated_aids: Vec<u32>,
}

/// Configuration for [`compact_pool`].
#[derive(Debug, Clone)]
pub struct CompactConfig {
    /// Pool to compact (`Pool::Cache` or `Pool::Persistent`).
    pub pool: Pool,
    /// Root directory of `pool` (`cache/` or `persistent/`).
    pub pool_dir: PathBuf,
    /// Optional explicit Zstd compression level (`None` uses L3 for
    /// cache raw pass-through and L19 for persistent compaction).
    pub level: Option<i32>,
    /// Ignore survival-ratio threshold and also seal open packs that
    /// contain dead frames before compacting.
    pub force: bool,
    /// Optional Unix timestamp override for deterministic tests.
    pub now_secs: Option<i64>,
    /// Optional cooperative cancellation token checked between packs.
    pub cancel: Option<Arc<AtomicBool>>,
}

/// Summary returned by [`compact_pool`].
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct CompactReport {
    /// Number of packs compacted by relocating surviving frames.
    pub packs_compacted: usize,
    /// Total dead packs unlinked after SQLite `COMMIT`.
    pub packs_deleted: usize,
    /// Surviving records relocated to new packs.
    pub records_moved: usize,
    /// Total bytes of deleted old `.nnpk` files.
    pub bytes_reclaimed: u64,
    /// Total compressed bytes written into destination packs.
    pub bytes_copied: u64,
    /// Effective compaction write amplification (`old / freed`).
    pub write_amplification: f64,
}

/// Configuration for [`run_local_expiry`].
#[derive(Debug, Clone)]
pub struct ExpireConfig {
    /// Target groups (empty means all groups in SQLite).
    pub groups: Vec<GroupId>,
    /// Expire `E`-marked articles immediately, ignoring wait days.
    pub now: bool,
    /// Compact sealed cache packs with `ρ < 0.25` after expiry.
    pub compact: bool,
    /// Also transition eligible `Overview` articles to `Forgotten`.
    pub forget_headers: bool,
    /// Cache pool root directory (`$XDG_CACHE_HOME/nnus/cache`).
    pub cache_dir: PathBuf,
    /// Declarative Agent policy configuration.
    pub agent: AgentConfig,
    /// Optional Unix timestamp override for deterministic tests.
    pub now_secs: Option<i64>,
    /// Optional cooperative cancellation token checked across stages.
    pub cancel: Option<Arc<AtomicBool>>,
}

/// Summary returned by [`run_local_expiry`].
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ExpireReport {
    /// Number of groups evaluated.
    pub groups: usize,
    /// Cached article bodies expired (`Fetched -> Overview`).
    pub bodies_expired: usize,
    /// Overview headers transitioned to `Forgotten`.
    pub headers_forgotten: usize,
    /// Cache compaction summary when `compact` is enabled.
    pub compaction: CompactReport,
    /// Article IDs whose local bodies expired (`Fetched->Overview`).
    #[serde(skip)]
    pub expired_aids: Vec<u32>,
}

/// Maximum number of `article.loc` updates committed in a single
/// SQLite transaction during pool migration or compaction so
/// foreground `marks.apply` writes stay single-digit millisecond.
pub(super) const LOC_MIGRATION_BATCH_SIZE: usize = 512;

pub(super) fn is_cancelled(cancel: Option<&Arc<AtomicBool>>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Acquire))
}

pub(super) fn commit_loc_migrations_chunked(
    store_writer: &StoreWriter,
    migrations: Vec<ArticleLocMigration>,
    pack_update: TargetPackUpdate,
) -> Result<usize, SyncError> {
    if migrations.len() <= LOC_MIGRATION_BATCH_SIZE {
        return Ok(store_writer
            .migrate_article_locs(migrations, pack_update)?);
    }
    let mut total = 0usize;
    let mut iter = migrations.into_iter();
    let mut first = Some(pack_update);
    loop {
        let chunk: Vec<ArticleLocMigration> =
            iter.by_ref().take(LOC_MIGRATION_BATCH_SIZE).collect();
        if chunk.is_empty() {
            break;
        }
        let upd = first.take().unwrap_or(TargetPackUpdate::None);
        total += store_writer.migrate_article_locs(chunk, upd)?;
    }
    Ok(total)
}
