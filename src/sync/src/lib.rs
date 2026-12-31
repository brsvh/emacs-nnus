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

//! Multi-protocol synchronization, credential resolution, and local
//! storage lifecycle orchestration (L3).
//!
//! `nnus-sync` bridges protocol clients (`nnus-nntp`), storage
//! engines (`nnus-pack`, `nnus-store`, `nnus-thread`, `nnus-mime`),
//! and pluggable credential providers ([`CredentialCache`]) behind
//! the unified [`ServerBackend`] / [`BackendHub`] abstraction.  It
//! also owns dual-pool persistence migration
//! ([`migrate_articles_pool`]), bitmap-preserving local cache expiry
//! ([`run_local_expiry`]), and generational pack compaction
//! ([`compact_pool`]).
//!
//! # Security and Concurrency Invariants
//!
//! - External credential commands execute via strict `argv` arrays
//!   (never `sh -c`) and wrap secrets in `Zeroizing`.
//! - All network and compression work completes outside the single
//!   SQLite writer thread; only pre-flushed metadata commits pass to
//!   [`nnus_store::StoreWriter`].
//!
//! # Examples
//!
//! ```
//! use std::sync::Arc;
//! use nnus_core::NnusConfig;
//! use nnus_sync::{BackendHub, NntpRuntime};
//!
//! let rt = Arc::new(NntpRuntime::new(NnusConfig::default()));
//! let hub = BackendHub::with_nntp(rt);
//! assert!(hub.nntp_runtime().config().servers.is_empty());
//! ```

mod auth;
mod backend;
mod body;
mod error;
mod feed;
mod imap;
mod lifecycle;
mod maildir;
mod nntp;
mod oplog;
mod transfer;

pub use auth::{AuthCheckReport, CredentialCache, load_config_file};
pub use backend::{
    BackendCapabilities, BackendFuture, BackendHub,
    BackendMidFetchResult, BackendServerRef, NntpBackend,
    ServerBackend,
};
pub use body::BodyResolver;
pub use error::SyncError;
pub use feed::{
    AddFeedOptions, DEFAULT_FEED_POLL_CONCURRENCY, FeedBackend,
    FeedGroupParams, FeedPollReport, OpmlImportOptions,
    OpmlImportReport, RegisteredFeedGroup,
    effective_feed_interval_secs, encode_feed_group_params,
    export_opml_from_store, import_opml_to_store, is_local_feed_url,
    parse_feed_group_params, parse_topic_path, poll_feed_group,
    poll_feeds_concurrent, register_feed_group,
    sync_declarative_feeds_to_store,
};
pub use imap::{
    ImapBackend, ImapBodyFetchRequest, ImapMailboxSyncReport,
    ImapServerSyncReport, ImapSyncPath, ResolvedImapServer,
    download_imap_article, fetch_imap_bodies, probe_imap_server,
    resolve_imap_server, sync_imap_active_list, sync_imap_mailbox,
    sync_imap_server,
};
pub use lifecycle::{
    CompactConfig, CompactReport, ExpireConfig, ExpireReport,
    MailExpiryReport, PersistMigrationReport, compact_pool,
    migrate_articles_pool, run_local_expiry,
    run_writable_mail_expiry, store_downloaded_persistent_articles,
};
pub use maildir::{
    MaildirBackend, MaildirExportReport, MaildirImportOptions,
    MaildirImportReport, MaildirSyncReport, ResolvedMaildirServer,
    deliver_to_managed_maildir, export_group_to_maildir,
    import_maildir_to_pack, managed_maildir_folder_path,
    resolve_maildir_server, sync_maildir_folder, sync_maildir_server,
};
pub use nntp::{
    ActiveListSyncReport, ArticleDownload, ArticleFetchOutcome,
    BackfillConfig, BackfillReport, BodyFetchReport, CachePackRoller,
    DEFAULT_REFER_THREAD_LIMIT, DescribeGroupsReport, FetchConfig,
    ForgottenRestoreOutcome, MAX_REFER_DEPTH, NntpRuntime,
    OverviewSyncReport, REMOTE_ABSENT_COOLDOWN_SECS,
    ReferArticleConfig, ReferArticleReport, ReferConfig, ReferDepth,
    ReferReport, ReferThreadConfig, ReferThreadReport,
    ResolvedNntpServer, ServerRefreshPolicies, ServerTestReport,
    SyncConfig, backfill_nntp_group,
    download_nntp_article_configured, extract_raw_reference_mids,
    fetch_nntp_active_entries, fetch_nntp_article_configured,
    fetch_nntp_bodies, fetch_nntp_descriptions,
    fetch_nntp_descriptions_configured, fetch_nntp_mids_pipelined,
    persist_downloaded_article, persist_referred_articles_batch,
    probe_nntp_server, refer_ancestors, refer_article, refer_thread,
    restore_forgotten_nntp_article,
    restore_forgotten_nntp_article_configured, sync_nntp_active_list,
    sync_nntp_overviews, test_nntp_server, write_config_atomic,
};
pub use nnus_feed::FeedHttpClient;
pub use oplog::{
    OplogDrainReport, OplogExpungeArg, OplogTransferArg,
    drain_group_oplog, drain_pending_oplog,
};
pub use transfer::{
    ArticleDeleteReport, ArticleTransferReport, GroupCreateOutcome,
    GroupDeleteOutcome, GroupExpungeOutcome, GroupRenameOutcome,
    TransferContext, create_writable_group, delete_writable_group,
    execute_article_copy, execute_article_delete,
    execute_article_import, execute_article_move,
    expunge_writable_group, rename_writable_group,
};
