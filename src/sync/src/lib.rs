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

//! Multi-protocol synchronization and backfill orchestration
//! (`nnus-sync`).

mod auth;
mod backend;
mod error;
mod lifecycle;
mod nntp;

pub use auth::{AuthCheckReport, CredentialCache, load_config_file};
pub use backend::{
    BackendCapabilities, BackendFuture, BackendHub,
    BackendMidFetchResult, BackendServerRef, NntpBackend,
    ServerBackend,
};
pub use error::SyncError;
pub use lifecycle::{
    CompactConfig, CompactReport, ExpireConfig, ExpireReport,
    PersistMigrationReport, compact_pool, migrate_articles_pool,
    run_local_expiry, store_downloaded_persistent_articles,
};
pub use nntp::{
    ActiveListSyncReport, ArticleDownload, ArticleFetchOutcome,
    BackfillConfig, BackfillReport, BodyBenchReport, BodyFetchReport,
    CachePackRoller, DEFAULT_REFER_THREAD_LIMIT,
    DescribeGroupsReport, FetchConfig, ForgottenRestoreOutcome,
    MAX_REFER_DEPTH, NntpBenchReport, NntpRuntime,
    OverviewSyncReport, REMOTE_ABSENT_COOLDOWN_SECS,
    ReferArticleConfig, ReferArticleReport, ReferBenchReport,
    ReferConfig, ReferDepth, ReferReport, ReferThreadConfig,
    ReferThreadReport, ResolvedNntpServer, ServerRefreshPolicies,
    ServerTestReport, SyncConfig, backfill_nntp_group,
    bench_nntp_bodies_readonly, bench_nntp_overview_readonly,
    bench_nntp_refer_readonly, download_nntp_article_configured,
    extract_raw_reference_mids, fetch_nntp_active_entries,
    fetch_nntp_article_configured, fetch_nntp_bodies,
    fetch_nntp_descriptions, fetch_nntp_descriptions_configured,
    fetch_nntp_mids_pipelined, persist_downloaded_article,
    persist_referred_articles_batch, probe_nntp_server,
    refer_ancestors, refer_article, refer_thread,
    restore_forgotten_nntp_article,
    restore_forgotten_nntp_article_configured, sync_nntp_active_list,
    sync_nntp_overviews, test_nntp_server, write_config_atomic,
};
