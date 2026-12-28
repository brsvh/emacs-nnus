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

//! Internal command channel messages for the dedicated writer thread.

use std::sync::mpsc;

use nnus_core::{Aid, Epoch, GroupId, PackId, ServerId};
use roaring::RoaringBitmap;
use rusqlite::Transaction;

use super::imap::{ImapSyncBatch, ImapSyncBatchResult};
use super::oplog::MaildirWritebackRename;
use super::transfer::{
    AttachArticleRequest, AttachArticleResult, DeleteGroupResult,
    RemoveArticlesResult,
};
use super::types::{
    ActiveGroupEntry, ArticleLocMigration, EpochRemapResult,
    ExpireBodyItem, FeedGroupUpsert, FeedPollCommit,
    FeedPollCommitResult, FeedStateUpdate, FetchedBodyUpdate,
    ImportBatchResult, MaildirEntryRefresh, MaildirScanCommit,
    MaildirScanResult, MarkBatchResult, MarkUpdateResult,
    OverviewRow, PackMetaUpdate, ReferredArticleUpdate,
    SelectArticleResult, TargetPackUpdate,
};
use crate::StoreError;
use crate::marks::{GlobalMarks, MarkAction, MarkOp, SyncRange};
use crate::oplog::{
    NewOplogEntry, OplogCompletion, OplogOp, OplogRow,
};
use crate::state::GroupSortKey;

pub(super) type Reply<T> = mpsc::Sender<Result<T, StoreError>>;
pub(super) type WriteTxJob = Box<
    dyn FnOnce(&Transaction<'_>) -> Result<(), StoreError> + Send,
>;

pub(super) enum WriteCmd {
    EnsureServer {
        kind: String,
        name: String,
        config: String,
        reply: Reply<ServerId>,
    },
    UpsertServerConfig {
        kind: String,
        name: String,
        config: String,
        reply: Reply<ServerId>,
    },
    UpsertEphemeralServer {
        kind: String,
        name: String,
        config: String,
        ephemeral: bool,
        reply: Reply<ServerId>,
    },
    EnsureGroup {
        server: ServerId,
        name: String,
        kind: i64,
        level: i64,
        reply: Reply<GroupId>,
    },
    SetGroupLevel {
        group: GroupId,
        level: i64,
        reply: Reply<i64>,
    },
    SetGroupsLevel {
        groups: Vec<GroupId>,
        level: Option<i64>,
        toggle: bool,
        reply: Reply<Vec<(GroupId, i64)>>,
    },
    SubscribeGroups {
        server_name: String,
        names: Vec<String>,
        level: i64,
        reply: Reply<Vec<(GroupId, String, i64)>>,
    },
    KillGroup {
        group: GroupId,
        reply: Reply<i64>,
    },
    KillGroups {
        targets: Option<Vec<GroupId>>,
        exact_level: Option<i64>,
        level_max: Option<i64>,
        reply: Reply<Vec<(GroupId, i64)>>,
    },
    YankGroup {
        group: GroupId,
        restore_level: Option<i64>,
        reply: Reply<i64>,
    },
    YankGroupsBefore {
        entries: Vec<(GroupId, i64)>,
        before: Option<GroupId>,
        reply: Reply<Vec<(GroupId, i64, i64)>>,
    },
    MoveGroup {
        group: GroupId,
        delta: Option<i64>,
        before: Option<GroupId>,
        reply: Reply<Vec<(GroupId, i64)>>,
    },
    SortGroups {
        by: GroupSortKey,
        reverse: bool,
        targets: Option<Vec<GroupId>>,
        reply: Reply<Vec<(GroupId, i64)>>,
    },
    UpsertActiveGroups {
        server: ServerId,
        entries: Vec<ActiveGroupEntry>,
        now: i64,
        reply: Reply<usize>,
    },
    UpdateGroupActiveStatus {
        group: GroupId,
        status: String,
        now: i64,
        reply: Reply<()>,
    },
    UpdateGroupDescriptions {
        server: ServerId,
        descriptions: Vec<(String, String)>,
        fetched_at: i64,
        reply: Reply<usize>,
    },
    TopicCreate {
        name: String,
        parent: Option<i64>,
        pos: i64,
        reply: Reply<i64>,
    },
    TopicRename {
        topic_id: i64,
        new_name: String,
        reply: Reply<()>,
    },
    TopicDelete {
        topic_id: i64,
        reply: Reply<()>,
    },
    TopicIndent {
        topic_id: i64,
        new_parent: Option<i64>,
        new_pos: Option<i64>,
        reply: Reply<()>,
    },
    TopicIndentDir {
        topic_id: i64,
        dir: i64,
        reply: Reply<Option<i64>>,
    },
    TopicMoveGroup {
        group: GroupId,
        topic_id: Option<i64>,
        pos: i64,
        reply: Reply<()>,
    },
    TopicMoveGroups {
        groups: Vec<GroupId>,
        from_topic: Option<i64>,
        to_topic: Option<i64>,
        copy: bool,
        reply: Reply<Vec<GroupId>>,
    },
    TopicSetHidden {
        topic_id: i64,
        hidden: bool,
        reply: Reply<()>,
    },
    TopicToggleHidden {
        topic_id: i64,
        mode: Option<bool>,
        reply: Reply<bool>,
    },
    ImportOverviews {
        server: ServerId,
        rows: Vec<OverviewRow>,
        reply: Reply<ImportBatchResult>,
    },
    ApplyMarks {
        group: GroupId,
        nums: Vec<u32>,
        op: MarkOp,
        reply: Reply<MarkUpdateResult>,
    },
    ApplyMarkBatch {
        group: GroupId,
        aids: Vec<u32>,
        action: MarkAction,
        reply: Reply<MarkBatchResult>,
    },
    MarkArticleSelected {
        group: GroupId,
        aid: u32,
        reply: Reply<SelectArticleResult>,
    },
    MergeSeenBitmap {
        group: GroupId,
        seen: RoaringBitmap,
        reply: Reply<u64>,
    },
    CatchupGroup {
        group: GroupId,
        all: bool,
        reply: Reply<MarkUpdateResult>,
    },
    ClearGroupData {
        group: GroupId,
        reply: Reply<MarkUpdateResult>,
    },
    MarkThread {
        group: GroupId,
        root: Aid,
        op: MarkOp,
        reply: Reply<MarkUpdateResult>,
    },
    MarkSameSubject {
        group: GroupId,
        aid: Aid,
        op: MarkOp,
        reply: Reply<MarkUpdateResult>,
    },
    AddGroupArticle {
        group: GroupId,
        epoch: Epoch,
        num: u32,
        aid: Aid,
        sflags: i64,
        reply: Reply<()>,
    },
    DeleteGroupArticles {
        group: GroupId,
        epoch: Epoch,
        nums: Vec<u32>,
        reply: Reply<usize>,
    },
    SetPersistent {
        aids: Vec<Aid>,
        persistent: bool,
        reply: Reply<()>,
    },
    RotateGroupEpoch {
        group: GroupId,
        new_epoch: Epoch,
        reply: Reply<()>,
    },
    InsertMessageExplicitHash {
        mid_h: i64,
        mid: String,
        subject: Option<String>,
        author: Option<String>,
        date: Option<i64>,
        state: i64,
        reply: Reply<Aid>,
    },
    AddGroupArticleKeyword {
        server: ServerId,
        group: GroupId,
        epoch: Epoch,
        num: u32,
        keyword: String,
        reply: Reply<()>,
    },
    SetGroupParams {
        group: GroupId,
        policy: Option<String>,
        reply: Reply<()>,
    },
    UpdateServerCaps {
        server: ServerId,
        caps: String,
        reply: Reply<()>,
    },
    UpdateServerState {
        server: ServerId,
        state: i64,
        reply: Reply<()>,
    },
    DeleteServerIfUnused {
        server: ServerId,
        reply: Reply<bool>,
    },
    DeleteEphemeralServerIfUnsubscribed {
        server: ServerId,
        reply: Reply<bool>,
    },
    SweepEphemeralServers {
        reply: Reply<usize>,
    },
    CompactStore {
        reply: Reply<i64>,
    },
    UpdateGroupWatermarks {
        group: GroupId,
        active_low: Option<i64>,
        active_high: Option<i64>,
        active_count: Option<i64>,
        ov_low: Option<i64>,
        ov_high: Option<i64>,
        reply: Reply<()>,
    },
    MarkGroupRanges {
        group: GroupId,
        kind: SyncRange,
        ranges: Vec<(u32, u32)>,
        reply: Reply<()>,
    },
    RemapGroupEpoch {
        group: GroupId,
        new_epoch: Epoch,
        num_mids: Vec<(u32, String)>,
        reply: Reply<EpochRemapResult>,
    },
    RestoreForgottenOverviews {
        rows: Vec<OverviewRow>,
        reply: Reply<usize>,
    },
    EnsureSparse {
        mids: Vec<String>,
        reply: Reply<usize>,
    },
    EnsureZdictRow {
        dict_id: i64,
        scope: String,
        sha256: Vec<u8>,
        path: String,
        samples: i64,
        reply: Reply<()>,
    },
    RegisterZdict {
        scope: String,
        sha256: [u8; 32],
        path: String,
        samples: i64,
        reply: Reply<u32>,
    },
    AllocateNextPackId {
        reply: Reply<PackId>,
    },
    UpsertPackMeta {
        meta: PackMetaUpdate,
        reply: Reply<()>,
    },
    RecordFetchedBodies {
        updates: Vec<FetchedBodyUpdate>,
        pack_meta: Option<PackMetaUpdate>,
        reply: Reply<usize>,
    },
    RecordBenchBodies {
        rows: Vec<(i64, i64, [u8; 16], i64)>,
        pack_meta: Option<PackMetaUpdate>,
        reply: Reply<()>,
    },
    UpgradeReferredArticles {
        updates: Vec<ReferredArticleUpdate>,
        pack_meta: Option<PackMetaUpdate>,
        reply: Reply<usize>,
    },
    MarkRemoteAbsent {
        aids: Vec<Aid>,
        checked_at: i64,
        reply: Reply<usize>,
    },
    MigrateArticleLocs {
        updates: Vec<ArticleLocMigration>,
        target_pack: TargetPackUpdate,
        reply: Reply<usize>,
    },
    ExpireArticleBodies {
        items: Vec<ExpireBodyItem>,
        reply: Reply<usize>,
    },
    ReleasePersistentToMaildir {
        items: Vec<ExpireBodyItem>,
        reply: Reply<usize>,
    },
    UpsertMaildirFolderState {
        group: GroupId,
        rel_path: String,
        cur_mtime_ns: i64,
        new_mtime_ns: i64,
        last_scan: i64,
        reply: Reply<()>,
    },
    RefreshMaildirEntryLocation {
        refresh: MaildirEntryRefresh,
        reply: Reply<bool>,
    },
    CommitMaildirScan {
        commit: MaildirScanCommit,
        reply: Reply<MaildirScanResult>,
    },
    UpsertFeedGroup {
        req: FeedGroupUpsert,
        reply: Reply<GroupId>,
    },
    UpsertFeedState {
        state: FeedStateUpdate,
        reply: Reply<()>,
    },
    CommitFeedPoll {
        commit: Box<FeedPollCommit>,
        reply: Reply<FeedPollCommitResult>,
    },
    UpdateImapMailboxParams {
        server: ServerId,
        params: Vec<(String, String)>,
        reply: Reply<usize>,
    },
    BeginImapUidvalidityReset {
        group: GroupId,
        new_uidvalidity: u32,
        now: i64,
        reply: Reply<Epoch>,
    },
    CommitImapSyncBatch {
        batch: Box<ImapSyncBatch>,
        reply: Reply<ImapSyncBatchResult>,
    },
    PruneImapOrphanEpochs {
        group: GroupId,
        cutoff_unix: i64,
        reply: Reply<usize>,
    },
    ForgetArticleHeaders {
        aids: Vec<Aid>,
        reply: Reply<usize>,
    },
    MarkPackDead {
        pack_id: PackId,
        reply: Reply<bool>,
    },
    SetPackSealed {
        pack_id: PackId,
        bytes: i64,
        sealed_at: i64,
        reply: Reply<()>,
    },
    PruneIndexQueue {
        max_seq: i64,
        reply: Reply<usize>,
    },
    SaveSearchGroup {
        name: String,
        params_json: String,
        level: i64,
        reply: Reply<GroupId>,
    },
    EnqueueOplog {
        entries: Vec<NewOplogEntry>,
        reply: Reply<Vec<i64>>,
    },
    ClaimPendingOplog {
        group: GroupId,
        limit: usize,
        reply: Reply<Vec<OplogRow>>,
    },
    CompleteOplogBatch {
        completions: Vec<OplogCompletion>,
        reply: Reply<usize>,
    },
    ResetInflightOplog {
        reply: Reply<usize>,
    },
    PruneDoneOplog {
        older_than_unix: i64,
        reply: Reply<usize>,
    },
    ClearGroupOplog {
        group: GroupId,
        reply: Reply<usize>,
    },
    UpdateImapWritebackState {
        group: GroupId,
        epoch: Epoch,
        sflag_updates: Vec<(u32, i64, Option<u64>)>,
        highest_modseq: Option<u64>,
        reply: Reply<()>,
    },
    CommitMaildirWriteback {
        group: GroupId,
        epoch: Epoch,
        renames: Vec<MaildirWritebackRename>,
        removed_artnums: Vec<u32>,
        cur_mtime_ns: i64,
        new_mtime_ns: i64,
        now: i64,
        reply: Reply<()>,
    },
    RenameGroup {
        group: GroupId,
        new_name: String,
        new_maildir_rel_path: Option<String>,
        reply: Reply<String>,
    },
    DeleteGroupCascade {
        group: GroupId,
        reply: Reply<DeleteGroupResult>,
    },
    RemoveGroupArticlesLocal {
        group: GroupId,
        epoch: Epoch,
        artnums: Vec<u32>,
        oplog_ops: Vec<(u32, OplogOp, Option<String>)>,
        reply: Reply<RemoveArticlesResult>,
    },
    AttachArticleToGroup {
        req: Box<AttachArticleRequest>,
        reply: Reply<AttachArticleResult>,
    },
    WithWriteTx {
        job: WriteTxJob,
        reply: Reply<()>,
    },
    SnapshotGlobalMarks {
        reply: Reply<i64>,
    },
    GlobalMarksCopy {
        reply: Reply<GlobalMarks>,
    },
    Shutdown {
        reply: Reply<()>,
    },
}
