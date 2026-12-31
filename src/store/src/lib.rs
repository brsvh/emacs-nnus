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

//! SQLite `STRICT` WAL metadata store and dual-space
//! `RoaringBitmap` engine (L2).
//!
//! `nnus-store` owns all SQLite reads ([`StoreReader`],
//! [`StoreReaderPool`]) and single-writer OS-thread commits
//! ([`StoreWriter`]) across the 25-table `STRICT` schema
//! (`meta.sqlite`).  Higher layers (`nnus-thread`, `nnus-index`,
//! `nnus-sync`, `nnusd`, `nnusctl`) never query SQLite directly.
//!
//! # Invariants
//!
//! - **Single writer**: [`StoreWriter`] is cheaply `Clone` around
//!   one dedicated OS thread (`nnus-db-writer`), enforcing ordered
//!   pack `fdatasync`, SQLite `COMMIT`, and in-memory [`GlobalMarks`]
//!   update.
//! - **Isolated mark spaces**: user marks ([`ArticleMark`]) live in
//!   `mark` and never collide with protocol watermarks
//!   ([`SyncRange`]) in `sync_range`; every `mark` commit updates
//!   `global_marks_journal` before `COMMIT`.
//! - **Startup recovery**: torn unsealed packfiles are repaired via
//!   [`nnus_core::PackRepairer`] and journal deltas replay onto
//!   `global_marks` before serving requests.
//!
//! # Examples
//!
//! ```
//! use nnus_store::{normalize_mid, parse_num_ranges};
//!
//! assert_eq!(normalize_mid(" <a@example.org> "), "a@example.org");
//! assert_eq!(parse_num_ranges("1,3-5")?, vec![1, 3, 4, 5]);
//! # Ok::<(), nnus_store::StoreError>(())
//! ```

mod error;
mod hash;
mod marks;
mod oplog;
mod reader;
mod recovery;
mod schema;
mod state;
mod thread_ops;
mod writer;

pub use error::StoreError;
pub use hash::{
    ParsedRefs, encode_refs_blob, is_reply_subject, mid_hash,
    normalize_mid, normalize_subject, parse_refs_tokens,
    parse_rfc2822_timestamp, subj_hash,
};
pub use marks::{
    ArticleMark, GlobalMarkKind, GlobalMarks, JournalOp, MarkAction,
    MarkOp, SyncRange, deserialize_bitmap, parse_num_ranges,
    serialize_bitmap,
};
pub use oplog::{
    ArticleTransferMarks, MailExpiryCandidate, NewOplogEntry,
    OplogCompletion, OplogOp, OplogRow, OplogState, OplogStats,
    mark_to_oplog_flag, server_is_oplog_writable,
};
pub use reader::{
    AgentFetchCandidate, ArticleLocHint, ArticleLocRow,
    ArticleOrigin, ArticleRecord, ArticleRevRow, BodyLocator,
    BrowseGroupPage, BrowseGroupRow, DbStats, ExpiryCandidateRow,
    FeedGroupRow, FeedItemRow, FeedStateRow, FetchSelector,
    GlobalMarkCounts, GroupDescription, GroupEpochInfo,
    GroupExportEntry, GroupOplogSummary, GroupSummary,
    GroupSyncState, GroupSyncTarget, GroupViewMeta, GroupWireRow,
    ImapArticleLocation, ImapGroupSyncState, IndexArticleRow,
    IndexQueueEntry, IndexQueueStats, MaildirBodyLocation,
    MaildirEntryHit, MaildirEntryRow, MaildirFolderStateRow,
    MessageLookup, OPLOG_ROW_FAILED, OPLOG_ROW_PENDING,
    PackFileLocation, PackRow, PendingBodyTarget, PrimaryGroupInfo,
    ReferArticleInfo, ReferServerRow, ServerRow, SparseCandidate,
    StoreReader, StoreReaderPool, SummaryRow, TableStat,
    TopicMemberRecord, TopicRecord, TopicWireList, VerifyReport,
};
pub use recovery::RecoveryReport;
pub use schema::{
    BUILTIN_FEEDS_SERVER, BUILTIN_FEEDS_SERVER_KIND,
    BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND, EXPECTED_TABLES,
    SCHEMA_VERSION, apply_pragmas, init_schema,
    probe_legacy_rss_server_kind, sqlite_version,
};
pub use state::{
    ArticleState, DRAFT_FLAG_UNSENDABLE, GroupKind, GroupSortKey,
    LEVEL_DEFAULT_SUBSCRIBED, LEVEL_DEFAULT_UNSUBSCRIBED,
    LEVEL_KILLED, LEVEL_MIN, LEVEL_SUBSCRIBED_MAX,
    LEVEL_UNSUBSCRIBED_MAX, LEVEL_ZOMBIE, MarksPropagation,
    PACK_STATE_COMPACTING, PACK_STATE_DEAD, PACK_STATE_OPEN,
    PACK_STATE_SEALED, PostingPolicy, SERVER_STATE_AUTH_NEEDED,
    SERVER_STATE_DISABLED, SERVER_STATE_ERROR, SERVER_STATE_OFFLINE,
    SERVER_STATE_OK, XFLAG_FORGOTTEN, XFLAG_HAS_REVISIONS,
    XFLAG_REMOTE_ABSENT, XFLAG_SERVER_GONE, is_group_subscribed,
    posting_allowed, validate_group_level,
};
pub use thread_ops::{
    ArticleSnapshotRow, ArticleTopologyNode, GroupSnapshotHeaders,
    GroupSnapshotRow, HydratedArticleRow, RethreadArticleRow,
    RootArticleRefs, StoredLogicalTuple, ThreadFlagMasks,
    ThreadInvariantStats, ThreadWriteTx,
};
pub use writer::{
    ActiveGroupEntry, ArticleLocMigration, AttachArticleRequest,
    AttachArticleResult, AttachMaildirEntry, AttachNewMessage,
    AttachPackUpdate, DeleteGroupResult, EpochRemapResult,
    ExpireBodyItem, FeedGroupUpsert, FeedNewEntry, FeedPollCommit,
    FeedPollCommitResult, FeedStateUpdate, FeedUpdatedEntry,
    FetchedBodyUpdate, ImapFlagChange, ImapNewMessage, ImapSyncBatch,
    ImapSyncBatchResult, ImportBatchResult, MaildirEntryRefresh,
    MaildirNewEntry, MaildirRemovedEntry, MaildirScanCommit,
    MaildirScanResult, MaildirUpdatedEntry, MaildirWritebackCommit,
    MaildirWritebackRename, MarkBatchResult, MarkUpdateResult,
    OverviewFields, OverviewRow, PackMetaUpdate,
    ReferredArticleUpdate, RemoveArticlesResult, SelectArticleResult,
    StoreWriter, TargetPackUpdate, parse_overview_tsv_line,
    persist_group_descriptions,
};
