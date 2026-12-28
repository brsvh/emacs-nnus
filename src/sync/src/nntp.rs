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

//! NNTP synchronization, body checkout, referral, and connection
//! runtime orchestration.

mod active;
mod backfill;
mod bench;
mod body;
mod describe;
mod headers;
mod overview;
mod refer;
mod roller;
mod runtime;

pub use active::{
    ActiveListSyncReport, ServerTestReport,
    fetch_nntp_active_entries, probe_nntp_server,
    sync_nntp_active_list, test_nntp_server,
};
pub use backfill::{
    BackfillConfig, BackfillReport, backfill_nntp_group,
};
pub use bench::{
    BodyBenchReport, NntpBenchReport, ReferBenchReport,
    bench_nntp_bodies_readonly, bench_nntp_overview_readonly,
    bench_nntp_refer_readonly,
};
pub use body::{
    ArticleDownload, ArticleFetchOutcome, BodyFetchReport,
    FetchConfig, ForgottenRestoreOutcome,
    download_nntp_article_configured, fetch_nntp_article_configured,
    fetch_nntp_bodies, fetch_nntp_mids_pipelined,
    persist_downloaded_article, persist_referred_articles_batch,
    restore_forgotten_nntp_article,
    restore_forgotten_nntp_article_configured,
};
pub use describe::{
    DescribeGroupsReport, fetch_nntp_descriptions,
    fetch_nntp_descriptions_configured,
};
pub use headers::extract_raw_reference_mids;
pub use overview::{
    OverviewSyncReport, SyncConfig, sync_nntp_overviews,
};
pub use refer::{
    DEFAULT_REFER_THREAD_LIMIT, MAX_REFER_DEPTH,
    REMOTE_ABSENT_COOLDOWN_SECS, ReferArticleConfig,
    ReferArticleReport, ReferConfig, ReferDepth, ReferReport,
    ReferThreadConfig, ReferThreadReport, refer_ancestors,
    refer_article, refer_thread,
};
pub use roller::CachePackRoller;
pub(crate) use roller::classify_extra;
pub use runtime::{
    NntpRuntime, ResolvedNntpServer, ServerRefreshPolicies,
    write_config_atomic,
};
