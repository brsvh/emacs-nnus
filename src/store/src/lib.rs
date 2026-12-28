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

//! SQLite `STRICT` metadata engine and dual-space `RoaringBitmap`
//! store for `nnus`.

mod error;
mod hash;
mod marks;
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
pub use reader::{
    AgentFetchCandidate, ArticleLocRow, ArticleOrigin, ArticleRecord,
    BrowseGroupPage, BrowseGroupRow, DbStats, ExpiryCandidateRow,
    FetchSelector, GlobalMarkCounts, GroupDescription,
    GroupEpochInfo, GroupSummary, GroupSyncState, GroupSyncTarget,
    GroupViewMeta, GroupWireRow, IndexArticleRow, IndexQueueEntry,
    IndexQueueStats, MessageLookup, PackFileLocation, PackRow,
    PendingBodyTarget, PrimaryGroupInfo, ReferArticleInfo,
    ReferServerRow, ServerRow, SparseCandidate, StoreReader,
    StoreReaderPool, SummaryRow, TableStat, TopicMemberRecord,
    TopicRecord, TopicWireList, VerifyReport,
};
pub use recovery::RecoveryReport;
pub use schema::{
    BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND, EXPECTED_TABLES,
    SCHEMA_VERSION, apply_pragmas, init_schema, sqlite_version,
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
    ActiveGroupEntry, ArticleLocMigration, EpochRemapResult,
    ExpireBodyItem, FetchedBodyUpdate, ImportBatchResult,
    MarkBatchResult, MarkUpdateResult, OverviewRow, PackMetaUpdate,
    ReferredArticleUpdate, SelectArticleResult, StoreWriter,
    TargetPackUpdate, parse_overview_tsv_line,
    persist_group_descriptions,
};
