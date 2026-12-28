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

//! Dedicated single-writer SQLite engine (`StoreWriter`) enforcing
//! ordered pack flush, SQLite commit, and `global_marks` updates.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use nnus_core::{
    Aid, Epoch, GroupId, PackId, PackLoc, PackRepairer, ServerId,
    now_unix_secs,
};
use roaring::RoaringBitmap;
use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::Serialize;

use crate::StoreError;
use crate::hash::{
    mid_hash, normalize_mid, normalize_subject, parse_refs_tokens,
    parse_rfc2822_timestamp, subj_hash,
};
use crate::marks::{
    ArticleMark, GlobalMarkKind, GlobalMarks, JournalOp, MarkAction,
    MarkOp, SyncRange, encode_aids_blob, serialize_bitmap,
};
use crate::recovery::{
    RecoveryReport, compute_aid_global_state, compute_group_unread,
    load_all_agg_group_marks, load_group_mark_bitmap,
    load_sync_range_bitmap, persist_global_marks_snapshot,
    read_marks_seq, recover_connection,
};
use crate::schema::{
    BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND, init_schema,
};
use crate::state::{
    ArticleState, GroupKind, GroupSortKey, LEVEL_DEFAULT_SUBSCRIBED,
    LEVEL_DEFAULT_UNSUBSCRIBED, LEVEL_KILLED, LEVEL_SUBSCRIBED_MAX,
    LEVEL_ZOMBIE, MarksPropagation, XFLAG_FORGOTTEN,
    XFLAG_REMOTE_ABSENT, is_group_subscribed, validate_group_level,
};

const WRITER_QUEUE_CAP: usize = 64;
const JOURNAL_SNAPSHOT_BYTES: usize = 4 * 1024 * 1024;

/// Parsed NNTP/overview metadata row ready for batched import.
#[derive(Debug, Clone)]
pub struct OverviewRow {
    /// Target group/newsgroup name.
    pub group_name: String,
    /// Article number inside the group's active epoch.
    pub artnum: u32,
    /// Decoded UTF-8 subject line.
    pub subject: String,
    /// Decoded UTF-8 author line.
    pub author: String,
    /// Message Date UTC Unix timestamp (seconds), when parseable.
    pub date: Option<i64>,
    /// Normalized `Message-ID`.
    pub mid: String,
    /// `XXH3-64` hash of normalized `Message-ID`.
    pub mid_h: i64,
    /// Packed little-endian `u64` `mid_h` references BLOB.
    pub refs: Option<Vec<u8>>,
    /// Ordered, deduplicated normalized `References` `Message-ID`s.
    pub ref_mids: Vec<String>,
    /// True if raw `References` contained any malformed token.
    pub refs_malformed: bool,
    /// Subject hash populated only when `refs` is `None`.
    pub subj_h: Option<i64>,
    /// Article byte size hint.
    pub bytes: Option<i64>,
    /// Article line count hint.
    pub lines: Option<i64>,
    /// Optional IMAP server flags (`bit0 \Seen`, `bit2 \Flagged`).
    pub sflags: i64,
}

/// Summary returned after importing one overview batch.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ImportBatchResult {
    /// Total rows processed in this batch.
    pub rows_processed: usize,
    /// Newly created `article` rows.
    pub messages_inserted: usize,
    /// Newly created `group_article` rows.
    pub group_articles_inserted: usize,
}

/// Entry from NNTP `LIST ACTIVE` to upsert into `group_info`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveGroupEntry {
    /// Newsgroup name.
    pub name: String,
    /// Remote low watermark.
    pub low: i64,
    /// Remote high watermark.
    pub high: i64,
    /// INN posting status flag (`y`, `m`, `n`, `x`, `j`, `=target`).
    pub status: String,
}

/// Summary returned after mutating group marks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MarkUpdateResult {
    /// Group identifier updated.
    pub group_id: i64,
    /// New cached `group_info.unread` count.
    pub unread: i64,
    /// New `marks.version` counter.
    pub version: i64,
    /// Number of article numbers affected.
    pub affected_nums: usize,
    /// Sibling NNTP groups updated via Xref propagation as
    /// `(group_id, unread)`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub xref: Vec<(i64, i64)>,
}

/// Summary returned after a batch `marks.apply` mutation by `aid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarkBatchResult {
    /// Primary group identifier updated.
    pub group_id: i64,
    /// New cached `group_info.unread` count for the primary group.
    pub unread: i64,
    /// Updated mark version counter for the primary group.
    pub version: i64,
    /// Resolved `aid`s present in the primary group's active epoch.
    pub affected_aids: Vec<u32>,
    /// Sibling NNTP groups updated via Xref propagation as
    /// `(group_id, unread)`.
    pub xref: Vec<(i64, i64)>,
    /// Affected `aid`s per Xref-propagated sibling group for live
    /// view synchronization.
    pub xref_aids: Vec<(i64, Vec<u32>)>,
}

/// Summary returned after selecting an article for reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectArticleResult {
    /// Primary group identifier updated.
    pub group_id: i64,
    /// Updated `group_info.unread` count for the primary group.
    pub unread: i64,
    /// True when the article was marked `Read` (false when a
    /// protected mark such as `Ticked`, `Dormant`, `Expirable`, or
    /// `Killed` was preserved).
    pub marked_read: bool,
    /// True when any group's `unread` count changed.
    pub unread_changed: bool,
    /// Sibling NNTP groups updated via Xref propagation as
    /// `(group_id, unread)`.
    pub xref: Vec<(i64, i64)>,
    /// Affected `aid`s per Xref-propagated sibling group.
    pub xref_aids: Vec<(i64, Vec<u32>)>,
}

/// Metadata row upsert for a `.nnpk` packfile (`pack` table).
#[derive(Debug, Clone)]
pub struct PackMetaUpdate {
    /// Pack identifier (`1 ..= 2^31 - 1`).
    pub pack_id: PackId,
    /// Pool tag (`0` archive, `1` cache).
    pub pool: i64,
    /// Cache generation number (`0` for archive).
    pub generation: i64,
    /// Packfile path on disk.
    pub path: String,
    /// Foreign key into `zdict(id)` (`0` for no dictionary).
    pub dict_id: i64,
    /// Zstd compression level.
    pub level: i64,
    /// Pack state (`0` open, `1` sealed).
    pub state: i64,
    /// Total frame count in this packfile.
    pub frames: i64,
    /// Total byte size of this packfile.
    pub bytes: i64,
    /// Live frame count.
    pub live_frames: i64,
    /// Live byte size.
    pub live_bytes: i64,
    /// Optional seal UTC timestamp.
    pub sealed: Option<i64>,
}

/// Body-fetch SQLite update applied after packfile `fdatasync`.
#[derive(Debug, Clone)]
pub struct FetchedBodyUpdate {
    /// Target article identifier.
    pub aid: Aid,
    /// Packed `.nnpk` location (`pack_id << 32 | offset >> 3`).
    pub loc: PackLoc,
    /// `XXH3-128` hash of raw RFC 5322 bytes.
    pub body_h: [u8; 16],
    /// Raw RFC 5322 byte length.
    pub bytes: i64,
    /// Optional 8-bit `article.mime_class` bitmask.
    pub mime_class: Option<i64>,
    /// Optional JSON extra headers (`to`, `cc`, `keywords`).
    pub extra: Option<String>,
}

/// Referred sparse/header update applied after packfile `fdatasync`.
#[derive(Debug, Clone)]
pub struct ReferredArticleUpdate {
    /// Target article identifier upgraded in place.
    pub aid: Aid,
    /// Packed `.nnpk` location.
    pub loc: PackLoc,
    /// `XXH3-128` hash of raw RFC 5322 bytes.
    pub body_h: [u8; 16],
    /// Raw RFC 5322 byte length.
    pub bytes: i64,
    /// Line count of the article.
    pub lines: i64,
    /// Optional 8-bit `article.mime_class` bitmask.
    pub mime_class: Option<i64>,
    /// Optional JSON extra headers (`to`, `cc`, `keywords`).
    pub extra: Option<String>,
    /// Parsed `Date` UTC timestamp, if valid.
    pub date: Option<i64>,
    /// Decoded `Subject`.
    pub subject: String,
    /// Decoded `From`.
    pub author: String,
    /// Packed little-endian `mid_h` `refs` BLOB.
    pub refs: Option<Vec<u8>>,
    /// Subject hash when `refs` is `None`.
    pub subj_h: Option<i64>,
}

/// Target pack update for [`StoreWriter::migrate_article_locs`].
#[derive(Debug, Clone)]
pub enum TargetPackUpdate {
    /// Insert or replace full metadata for a new or freshly sealed
    /// packfile.
    Upsert(PackMetaUpdate),
    /// Increment frame and live-byte counters on an already-open
    /// packfile without clobbering earlier live-count decrements.
    AppendDelta {
        /// Open destination pack identifier.
        pack_id: PackId,
        /// Number of frames newly appended.
        added_frames: i64,
        /// Compressed bytes newly appended.
        added_live_bytes: i64,
        /// New file byte offset after appending.
        total_bytes: i64,
        /// Lifecycle state (`0` open or `1` sealed).
        state: i64,
        /// Optional seal timestamp when transitioning to sealed.
        sealed: Option<i64>,
    },
    /// Do not modify `pack` metadata (used for follow-up chunks in a
    /// micro-batched location migration after the initial update).
    None,
}

/// Atomic cross-pool or compaction relocation for a single article.
#[derive(Debug, Clone)]
pub struct ArticleLocMigration {
    /// Target article identifier.
    pub aid: Aid,
    /// Previous pack location to decrement if it still matches
    /// `article.loc`.
    pub old_loc: Option<PackLoc>,
    /// Compressed byte length occupied in the previous pack.
    pub old_comp_bytes: i64,
    /// New `.nnpk` record location written and `fdatasync`'d.
    pub new_loc: PackLoc,
    /// Target residency state (`Fetched` or `Persistent`).
    pub new_state: ArticleState,
    /// Optional raw body hash when newly fetched from server.
    pub new_body_h: Option<[u8; 16]>,
    /// Optional raw byte count when newly fetched from server.
    pub new_bytes: Option<i64>,
    /// Optional 8-bit `article.mime_class` update.
    pub new_mime_class: Option<i64>,
    /// Optional JSON extra headers (`to`, `cc`, `keywords`).
    pub new_extra: Option<String>,
    /// Clear `XFLAG_FORGOTTEN` when migrating a restored body.
    pub clear_forgotten: bool,
    /// Optional `index_queue.op` to enqueue (`2` body, `1` header).
    pub index_op: Option<i64>,
}

/// Single `Fetched -> Overview` body expiry item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpireBodyItem {
    /// Target article identifier.
    pub aid: Aid,
    /// Expected current cache `.nnpk` location (optimistic CAS).
    pub old_loc: PackLoc,
    /// Compressed byte count to subtract from `pack.live_bytes`.
    pub comp_bytes: i64,
}

/// Summary returned after an NNTP numbering-reset epoch remap.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct EpochRemapResult {
    /// Previous group epoch preserved for 30-day orphan audit.
    pub old_epoch: i64,
    /// Newly active group epoch.
    pub new_epoch: i64,
    /// New-epoch group_articles matched to existing `article` rows.
    pub remapped_articles: usize,
    /// Total mark bits migrated across read/ticked/dormant/expirable.
    pub marks_migrated: usize,
    /// Total mark bits that could not be matched in the new epoch.
    pub marks_dropped: usize,
}

impl OverviewRow {
    /// Build an [`OverviewRow`] directly from decoded header fields.
    #[must_use]
    #[expect(
        clippy::too_many_arguments,
        reason = "mirrors the 9-column RFC 3977 overview row"
    )]
    pub fn from_fields(
        group_name: &str,
        num: u32,
        subject: String,
        author: String,
        date_raw: &str,
        mid_raw: &str,
        refs_raw: &str,
        bytes: Option<i64>,
        lines: Option<i64>,
    ) -> Option<Self> {
        let group = group_name.trim();
        let norm_mid = normalize_mid(mid_raw);
        if group.is_empty() || norm_mid.is_empty() {
            return None;
        }
        let m_hash = mid_hash(norm_mid);
        let parsed_refs = parse_refs_tokens(refs_raw, m_hash);
        let s_hash = if parsed_refs.blob.is_none() {
            subj_hash(&subject)
        } else {
            None
        };

        Some(Self {
            group_name: group.to_owned(),
            artnum: num,
            subject,
            author,
            date: parse_rfc2822_timestamp(date_raw),
            mid: norm_mid.to_owned(),
            mid_h: m_hash,
            refs: parsed_refs.blob,
            ref_mids: parsed_refs.mids,
            refs_malformed: parsed_refs.malformed,
            subj_h: s_hash,
            bytes,
            lines,
            sflags: 0,
        })
    }
}

/// Parse one tab-separated overview line of the form
/// `group\tnum\tsubj\tauthor\tdate\tmid\trefs\tbytes\tlines[\txref]`.
#[must_use]
pub fn parse_overview_tsv_line(line: &str) -> Option<OverviewRow> {
    let mut fields = line.split('\t');
    let group = fields.next()?.trim();
    let num: u32 = fields.next()?.trim().parse().ok()?;
    let subject = fields.next()?.to_owned();
    let author = fields.next()?.to_owned();
    let date_raw = fields.next()?;
    let mid_raw = fields.next()?;
    let refs_raw = fields.next().unwrap_or("");
    let bytes =
        fields.next().and_then(|s| s.trim().parse::<i64>().ok());
    let lines =
        fields.next().and_then(|s| s.trim().parse::<i64>().ok());

    OverviewRow::from_fields(
        group, num, subject, author, date_raw, mid_raw, refs_raw,
        bytes, lines,
    )
}

type Reply<T> = mpsc::Sender<Result<T, StoreError>>;
type WriteTxJob = Box<
    dyn FnOnce(&Transaction<'_>) -> Result<(), StoreError> + Send,
>;

enum WriteCmd {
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

/// Persist `group_info.description` and `desc_fetched` in a single
/// WAL `IMMEDIATE` transaction without running full startup recovery
/// over `group_article` or `global_marks`.
///
/// Intended for short-lived metadata-only CLI commands such as
/// `nnusctl group describe --refresh`.
///
/// # Errors
///
/// Returns [`StoreError`] on empty path, server kind mismatch, or
/// SQLite failure.
pub fn persist_group_descriptions(
    db_path: &Path,
    server_kind: &str,
    server_name: &str,
    server_config: &str,
    descriptions: &[(String, String)],
    fetched_at: i64,
) -> Result<usize, StoreError> {
    if db_path.as_os_str().is_empty() {
        return Err(StoreError::InvalidInput(
            "database path cannot be empty".to_owned(),
        ));
    }
    if let Some(parent) = db_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }

    let mut conn = Connection::open(db_path)?;
    init_schema(&mut conn)?;

    let tx = conn.transaction_with_behavior(
        rusqlite::TransactionBehavior::Immediate,
    )?;
    let existing: Option<(i64, String, String)> = tx
        .query_row(
            concat!(
                "SELECT id, kind, config FROM server ",
                "WHERE name = ?1"
            ),
            [server_name],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let sid = match existing {
        Some((id, existing_kind, existing_config)) => {
            if existing_kind != server_kind {
                return Err(StoreError::InvalidInput(format!(
                    concat!(
                        "server '{}' already exists with ",
                        "kind '{}', not '{}'"
                    ),
                    server_name, existing_kind, server_kind
                )));
            }
            let trimmed = server_config.trim();
            if !trimmed.is_empty()
                && trimmed != "{}"
                && server_config != existing_config
            {
                tx.execute(
                    "UPDATE server SET config = ?1 WHERE id = ?2",
                    (server_config, id),
                )?;
            }
            id
        }
        None => {
            tx.execute(
                concat!(
                    "INSERT INTO server(kind, name, config) ",
                    "VALUES (?1, ?2, ?3)"
                ),
                (server_kind, server_name, server_config),
            )?;
            tx.last_insert_rowid()
        }
    };

    let mut updated = 0usize;
    if !descriptions.is_empty() {
        let mut stmt = tx.prepare_cached(concat!(
            "UPDATE group_info ",
            "SET description = ?1, desc_fetched = ?2 ",
            "WHERE server = ?3 AND name = ?4"
        ))?;
        for (name, desc) in descriptions {
            let changed = stmt.execute((
                desc.as_str(),
                fetched_at,
                sid,
                name.as_str(),
            ))?;
            updated += changed;
        }
    }
    tx.commit()?;
    Ok(updated)
}

struct StoreWriterInner {
    tx: SyncSender<WriteCmd>,
    join: Mutex<Option<JoinHandle<()>>>,
    recovery: RecoveryReport,
}

impl StoreWriterInner {
    fn call<T>(
        &self,
        build: impl FnOnce(Reply<T>) -> WriteCmd,
    ) -> Result<T, StoreError> {
        let (rtx, rrx) = mpsc::channel();
        self.tx
            .send(build(rtx))
            .map_err(|_| StoreError::WriterClosed)?;
        rrx.recv().map_err(|_| StoreError::WriterClosed)?
    }

    fn shutdown_once(&self) -> Result<(), StoreError> {
        let handle = match self.join.lock() {
            Ok(mut guard) => guard.take(),
            Err(_) => return Err(StoreError::WriterClosed),
        };
        let Some(handle) = handle else {
            return Ok(());
        };
        let res = self.call(|reply| WriteCmd::Shutdown { reply });
        let _ = handle.join();
        res
    }
}

impl Drop for StoreWriterInner {
    fn drop(&mut self) {
        let _ = self.shutdown_once();
    }
}

/// Cloneable handle to the dedicated single-writer OS thread for
/// `meta.sqlite`.
///
/// Cloning a `StoreWriter` is a cheap `Arc` clone that shares the
/// same OS writer thread, write channel, and in-memory
/// `GlobalMarks`.  The writer thread shuts down cleanly when
/// [`Self::shutdown`] is invoked or the last handle is dropped.
#[derive(Clone)]
pub struct StoreWriter {
    inner: Arc<StoreWriterInner>,
}

impl fmt::Debug for StoreWriter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreWriter")
            .field("recovery", &self.inner.recovery)
            .finish()
    }
}

impl StoreWriter {
    /// Open or create `db_path`, initialize all 23 `STRICT` tables,
    /// run startup crash recovery (without packfile inspection), and
    /// spawn the dedicated single-writer thread.
    ///
    /// Pass a [`PackRepairer`] via [`Self::open_with_pack_repair`]
    /// when open `.nnpk` packfiles must also be repaired on startup.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if opening, initializing, or recovering
    /// the database fails.
    pub fn open(db_path: &Path) -> Result<Self, StoreError> {
        Self::open_with_pack_repair(db_path, None)
    }

    /// Open or create `db_path`, initialize all 23 `STRICT` tables,
    /// run startup crash recovery using optional `pack_repairer`, and
    /// spawn the dedicated single-writer thread.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if opening, initializing, or recovering
    /// the database fails.
    pub fn open_with_pack_repair(
        db_path: &Path,
        pack_repairer: Option<Arc<dyn PackRepairer>>,
    ) -> Result<Self, StoreError> {
        if db_path.as_os_str().is_empty() {
            return Err(StoreError::InvalidInput(
                "database path cannot be empty".to_owned(),
            ));
        }
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let path_owned = db_path.to_path_buf();
        let (tx, rx) =
            mpsc::sync_channel::<WriteCmd>(WRITER_QUEUE_CAP);
        let (init_tx, init_rx) =
            mpsc::channel::<Result<RecoveryReport, StoreError>>();

        let handle = thread::Builder::new()
            .name("nnus-store-writer".to_owned())
            .spawn(move || {
                let mut conn = match Connection::open(&path_owned) {
                    Ok(c) => c,
                    Err(e) => {
                        let _ =
                            init_tx.send(Err(StoreError::Sqlite(e)));
                        return;
                    }
                };
                if let Err(e) = init_schema(&mut conn) {
                    let _ = init_tx.send(Err(e));
                    return;
                }
                let (global_marks, report) = match recover_connection(
                    &mut conn,
                    pack_repairer.as_deref(),
                ) {
                    Ok(pair) => pair,
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };
                let _ = init_tx.send(Ok(report));

                let mut engine =
                    WriterEngine::new(conn, global_marks);
                engine.run(rx);
            })?;

        let recovery = init_rx
            .recv()
            .map_err(|_| StoreError::WriterClosed)??;
        Ok(Self {
            inner: Arc::new(StoreWriterInner {
                tx,
                join: Mutex::new(Some(handle)),
                recovery,
            }),
        })
    }

    /// Return the startup recovery report from opening this store.
    #[must_use]
    pub fn recovery_report(&self) -> &RecoveryReport {
        &self.inner.recovery
    }

    /// Ensure a `server` row exists and return its [`ServerId`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn ensure_server(
        &self,
        kind: &str,
        name: &str,
        config: &str,
    ) -> Result<ServerId, StoreError> {
        self.call(|reply| WriteCmd::EnsureServer {
            kind: kind.to_owned(),
            name: name.to_owned(),
            config: config.to_owned(),
            reply,
        })
    }

    /// Upsert a non-sensitive server definition via
    /// `ON CONFLICT(name) DO UPDATE`, preserving any existing
    /// `server.id` and referencing foreign keys.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if attempting to change
    /// the built-in `local` server kind, or [`StoreError`] on SQLite
    /// or channel failure.
    pub fn upsert_server_config(
        &self,
        kind: &str,
        name: &str,
        config: &str,
    ) -> Result<ServerId, StoreError> {
        self.call(|reply| WriteCmd::UpsertServerConfig {
            kind: kind.to_owned(),
            name: name.to_owned(),
            config: config.to_owned(),
            reply,
        })
    }

    /// Upsert an ad-hoc foreign server, setting `ephemeral = 1` on
    /// initial insert when `ephemeral` is `true` without downgrading
    /// an already-promoted permanent server.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on invalid name or SQLite failure.
    pub fn upsert_ephemeral_server(
        &self,
        kind: &str,
        name: &str,
        config: &str,
        ephemeral: bool,
    ) -> Result<ServerId, StoreError> {
        self.call(|reply| WriteCmd::UpsertEphemeralServer {
            kind: kind.to_owned(),
            name: name.to_owned(),
            config: config.to_owned(),
            ephemeral,
            reply,
        })
    }

    /// Ensure a `group_info` row exists under `server` with default
    /// subscribed level (`3`) and return its [`GroupId`].
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn ensure_group(
        &self,
        server: ServerId,
        name: &str,
        kind: i64,
    ) -> Result<GroupId, StoreError> {
        self.ensure_group_with_level(
            server,
            name,
            kind,
            LEVEL_DEFAULT_SUBSCRIBED,
        )
    }

    /// Ensure a `group_info` row exists under `server`, inserting
    /// with `level` (`1..=9`) if newly created (does not overwrite
    /// an existing group's level).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `level` is outside `1..=9` or
    /// SQLite fails.
    pub fn ensure_group_with_level(
        &self,
        server: ServerId,
        name: &str,
        kind: i64,
        level: i64,
    ) -> Result<GroupId, StoreError> {
        let lv = validate_group_level(level)?;
        self.call(|reply| WriteCmd::EnsureGroup {
            server,
            name: name.to_owned(),
            kind,
            level: lv,
            reply,
        })
    }

    /// Update `group_info.level` to `level` (`1..=9`) and return the
    /// previous level.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if `level` is outside
    /// `1..=9`, or [`StoreError::NotFound`] if `group` is missing.
    pub fn set_group_level(
        &self,
        group: GroupId,
        level: i64,
    ) -> Result<i64, StoreError> {
        let lv = validate_group_level(level)?;
        self.call(|reply| WriteCmd::SetGroupLevel {
            group,
            level: lv,
            reply,
        })
    }

    /// Set or toggle subscription levels for a batch of groups in one
    /// transaction.  When `toggle` is `true`, subscribed groups
    /// (`1..=5`) move to `6` and unsubscribed/zombie/killed groups
    /// (`6..=9`) move to `3`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if `level` is invalid
    /// or both `level` and `toggle` are unset, or
    /// [`StoreError::NotFound`] if any target group does not exist.
    pub fn set_groups_level(
        &self,
        groups: &[GroupId],
        level: Option<i64>,
        toggle: bool,
    ) -> Result<Vec<(GroupId, i64)>, StoreError> {
        if let Some(lv) = level {
            validate_group_level(lv)?;
        } else if !toggle {
            return Err(StoreError::InvalidInput(
                "either level or toggle must be specified".to_owned(),
            ));
        }
        self.call(|reply| WriteCmd::SetGroupsLevel {
            groups: groups.to_vec(),
            level,
            toggle,
            reply,
        })
    }

    /// Ensure and set `level` for named groups under `server_name`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if `level` is outside
    /// `1..=9`, or [`StoreError::NotFound`] if `server_name` is
    /// unknown.
    pub fn subscribe_groups(
        &self,
        server_name: &str,
        names: &[String],
        level: i64,
    ) -> Result<Vec<(GroupId, String, i64)>, StoreError> {
        let lv = validate_group_level(level)?;
        self.call(|reply| WriteCmd::SubscribeGroups {
            server_name: server_name.to_owned(),
            names: names.to_vec(),
            level: lv,
            reply,
        })
    }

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

    /// Upsert groups discovered via NNTP `LIST ACTIVE`.
    ///
    /// Unknown remote groups are inserted with `level = 8` (zombie)
    /// and `first_seen = now`, never auto-subscribed (`level = 3`).
    /// Existing groups keep their current `level` and `first_seen`
    /// while updating `active_low`, `active_high`, and
    /// `active_status`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn upsert_active_groups(
        &self,
        server: ServerId,
        entries: Vec<ActiveGroupEntry>,
        now: i64,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::UpsertActiveGroups {
            server,
            entries,
            now,
            reply,
        })
    }

    /// Update `active_status` (and `first_seen` if unset) on one
    /// existing group without changing its level.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn update_group_active_status(
        &self,
        group: GroupId,
        status: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpdateGroupActiveStatus {
            group,
            status: status.to_owned(),
            now,
            reply,
        })
    }

    /// Batch-update `group_info.description` and `desc_fetched` for
    /// matching `(server, name)` rows, returning the number of rows
    /// updated.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn update_group_descriptions(
        &self,
        server: ServerId,
        descriptions: Vec<(String, String)>,
        fetched_at: i64,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::UpdateGroupDescriptions {
            server,
            descriptions,
            fetched_at,
            reply,
        })
    }

    /// Create a topic with optional `parent` and sibling `pos`,
    /// returning its new topic ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `name` is empty, already exists, or
    /// `parent` does not exist.
    pub fn topic_create(
        &self,
        name: &str,
        parent: Option<i64>,
        pos: i64,
    ) -> Result<i64, StoreError> {
        self.call(|reply| WriteCmd::TopicCreate {
            name: name.to_owned(),
            parent,
            pos,
            reply,
        })
    }

    /// Rename an existing topic.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `new_name` is empty or `topic_id` is
    /// missing.
    pub fn topic_rename(
        &self,
        topic_id: i64,
        new_name: &str,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::TopicRename {
            topic_id,
            new_name: new_name.to_owned(),
            reply,
        })
    }

    /// Delete a topic, re-parenting its child topics and migrating
    /// its member groups back to its parent topic.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `topic_id` does not exist.
    pub fn topic_delete(
        &self,
        topic_id: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::TopicDelete { topic_id, reply })
    }

    /// Reparent (and optionally reposition) a topic while rejecting
    /// cycles.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if `new_parent` would
    /// create a cycle, or [`StoreError::NotFound`] if missing.
    pub fn topic_indent(
        &self,
        topic_id: i64,
        new_parent: Option<i64>,
        new_pos: Option<i64>,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::TopicIndent {
            topic_id,
            new_parent,
            new_pos,
            reply,
        })
    }

    /// Indent (`dir = 1`, under preceding sibling) or unindent
    /// (`dir = -1`, to grandparent) a topic, returning its new
    /// parent topic ID.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] on invalid `dir`,
    /// boundary violation, or cycle, or [`StoreError::NotFound`] if
    /// `topic_id` is missing.
    pub fn topic_indent_dir(
        &self,
        topic_id: i64,
        dir: i64,
    ) -> Result<Option<i64>, StoreError> {
        self.call(|reply| WriteCmd::TopicIndentDir {
            topic_id,
            dir,
            reply,
        })
    }

    /// Move `group` into `topic_id` at `pos` (or remove from all
    /// topics when `topic_id` is `None`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` or `topic_id` is
    /// missing.
    pub fn topic_move_group(
        &self,
        group: GroupId,
        topic_id: Option<i64>,
        pos: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::TopicMoveGroup {
            group,
            topic_id,
            pos,
            reply,
        })
    }

    /// Move, copy, or remove a batch of groups across topics.
    ///
    /// When `copy` is `false`, memberships are removed from
    /// `from_topic` (or from all topics if `from_topic` is `None`).
    /// When `to_topic` is `Some(dst)`, groups are appended to `dst`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if any referenced group or
    /// topic does not exist.
    pub fn topic_move_groups(
        &self,
        groups: &[GroupId],
        from_topic: Option<i64>,
        to_topic: Option<i64>,
        copy: bool,
    ) -> Result<Vec<GroupId>, StoreError> {
        self.call(|reply| WriteCmd::TopicMoveGroups {
            groups: groups.to_vec(),
            from_topic,
            to_topic,
            copy,
            reply,
        })
    }

    /// Set a topic's `hidden` (collapsed) flag explicitly.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `topic_id` is missing.
    pub fn topic_set_hidden(
        &self,
        topic_id: i64,
        hidden: bool,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::TopicSetHidden {
            topic_id,
            hidden,
            reply,
        })
    }

    /// Set or toggle (`mode = None`) a topic's `hidden` flag,
    /// returning the resulting persisted state.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `topic_id` is missing.
    pub fn topic_toggle_hidden(
        &self,
        topic_id: i64,
        mode: Option<bool>,
    ) -> Result<bool, StoreError> {
        self.call(|reply| WriteCmd::TopicToggleHidden {
            topic_id,
            mode,
            reply,
        })
    }

    /// Import a batch of overview rows in a single SQLite tx.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn import_overviews(
        &self,
        server: ServerId,
        rows: Vec<OverviewRow>,
    ) -> Result<ImportBatchResult, StoreError> {
        self.call(|reply| WriteCmd::ImportOverviews {
            server,
            rows,
            reply,
        })
    }

    /// Apply a mark operation (`read`/`unread`/`tick`/...) to `nums`
    /// inside `group_info`, updating `mark`, `group_info.unread`, and
    /// `global_marks` atomically.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if `group_info` does not exist or write
    /// fails.
    pub fn apply_marks(
        &self,
        group: GroupId,
        nums: Vec<u32>,
        op: MarkOp,
    ) -> Result<MarkUpdateResult, StoreError> {
        self.call(|reply| WriteCmd::ApplyMarks {
            group,
            nums,
            op,
            reply,
        })
    }

    /// Apply a high-level [`MarkAction`] atomically across `aids` in
    /// `group`'s active epoch, propagating `Read`/`Unread` across
    /// sibling NNTP groups via Xref and updating `global_marks` in a
    /// single SQLite transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` does not exist or
    /// [`StoreError`] on SQLite write failure.
    pub fn apply_mark_batch(
        &self,
        group: GroupId,
        aids: Vec<u32>,
        action: MarkAction,
    ) -> Result<MarkBatchResult, StoreError> {
        self.call(|reply| WriteCmd::ApplyMarkBatch {
            group,
            aids,
            action,
            reply,
        })
    }

    /// Record selecting `aid` for reading in `group`.
    ///
    /// Always marks `ArticleMark::Seen`.  When the article does not
    /// carry a protected primary mark (`Ticked`, `Dormant`,
    /// `Expirable`, or `Killed`), also marks `ArticleMark::Read`,
    /// propagates `Read` to NNTP Xref sibling groups, and updates
    /// `global_marks[ReadAll]` in one SQLite transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` does not exist or
    /// [`StoreError`] on SQLite write failure.
    pub fn mark_article_selected(
        &self,
        group: GroupId,
        aid: u32,
    ) -> Result<SelectArticleResult, StoreError> {
        self.call(|reply| WriteCmd::MarkArticleSelected {
            group,
            aid,
            reply,
        })
    }

    /// Union `seen` article numbers into `mark[ArticleMark::Seen]`
    /// for `group`'s active epoch and return the count of newly
    /// added seen entries.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` does not exist,
    /// or [`StoreError`] if SQLite write fails.
    pub fn merge_seen_bitmap(
        &self,
        group: GroupId,
        seen: RoaringBitmap,
    ) -> Result<u64, StoreError> {
        self.call(|reply| WriteCmd::MergeSeenBitmap {
            group,
            seen,
            reply,
        })
    }

    /// Catch up active-epoch unread articles in `group` (`c` / `C`).
    ///
    /// When `all` is `false` (Gnus `c`), marks all unread articles
    /// read while preserving `Ticked` and `Dormant` articles.
    /// When `all` is `true` (Gnus `C`), marks all active-epoch
    /// articles read and clears `Ticked` and `Dormant`.  Propagates
    /// read state across sibling NNTP `Xref` groups and updates
    /// `global_marks` atomically.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` does not exist.
    pub fn catchup_group(
        &self,
        group: GroupId,
        all: bool,
    ) -> Result<MarkUpdateResult, StoreError> {
        self.call(|reply| WriteCmd::CatchupGroup {
            group,
            all,
            reply,
        })
    }

    /// Clear all user marks and read ranges for `group`'s active
    /// epoch (`M-c`), restoring `unread` to the active article count
    /// and leaving `sync_range` untouched.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` does not exist.
    pub fn clear_group_data(
        &self,
        group: GroupId,
    ) -> Result<MarkUpdateResult, StoreError> {
        self.call(|reply| WriteCmd::ClearGroupData { group, reply })
    }

    /// Apply `op` to every active-epoch article in `group` belonging
    /// to the thread (or subthread) rooted at `root`, with NNTP
    /// `Xref` propagation and `global_marks` consistency.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` or `root` does
    /// not exist.
    pub fn mark_thread(
        &self,
        group: GroupId,
        root: Aid,
        op: MarkOp,
    ) -> Result<MarkUpdateResult, StoreError> {
        self.call(|reply| WriteCmd::MarkThread {
            group,
            root,
            op,
            reply,
        })
    }

    /// Apply `op` to every active-epoch article in `group` sharing
    /// the same normalized subject as `aid` (`subj_h` + normalized
    /// string equality), with NNTP `Xref` propagation and
    /// `global_marks` consistency.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::NotFound`] if `group` or `aid` does not
    /// exist.
    pub fn mark_same_subject(
        &self,
        group: GroupId,
        aid: Aid,
        op: MarkOp,
    ) -> Result<MarkUpdateResult, StoreError> {
        self.call(|reply| WriteCmd::MarkSameSubject {
            group,
            aid,
            op,
            reply,
        })
    }

    /// Insert a single `group_article` row for an existing `aid` and
    /// run `recalc_global_marks`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn add_group_article(
        &self,
        group: GroupId,
        epoch: Epoch,
        num: u32,
        aid: Aid,
        sflags: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::AddGroupArticle {
            group,
            epoch,
            num,
            aid,
            sflags,
            reply,
        })
    }

    /// Delete `group_article` rows in `(group, epoch, nums)` and run
    /// `recalc_global_marks` for all affected `aid`s.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn delete_group_articles(
        &self,
        group: GroupId,
        epoch: Epoch,
        nums: Vec<u32>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::DeleteGroupArticles {
            group,
            epoch,
            nums,
            reply,
        })
    }

    /// Mark or unmark `aids` as persistent
    /// (`ArticleState::Persistent`) and update
    /// `global_marks[Persistent]`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn set_persistent(
        &self,
        aids: Vec<Aid>,
        persistent: bool,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::SetPersistent {
            aids,
            persistent,
            reply,
        })
    }

    /// Advance `group_info.epoch` to `new_epoch`, preserving
    /// older-epoch `group_article` rows without PK conflicts.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn rotate_group_epoch(
        &self,
        group: GroupId,
        new_epoch: Epoch,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::RotateGroupEpoch {
            group,
            new_epoch,
            reply,
        })
    }

    /// Insert a `article` row using an explicit `mid_h` while still
    /// enforcing the single-writer `(mid_h, mid)` deduplication rule.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn insert_message_with_hash(
        &self,
        mid_h: i64,
        mid: &str,
        subject: Option<&str>,
        author: Option<&str>,
        date: Option<i64>,
        state: i64,
    ) -> Result<Aid, StoreError> {
        self.call(|reply| WriteCmd::InsertMessageExplicitHash {
            mid_h,
            mid: mid.to_owned(),
            subject: subject.map(str::to_owned),
            author: author.map(str::to_owned),
            date,
            state,
            reply,
        })
    }

    /// Attach an IMAP/Gmail keyword to `(group, epoch, num)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn add_group_article_keyword(
        &self,
        server: ServerId,
        group: GroupId,
        epoch: Epoch,
        num: u32,
        keyword: &str,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::AddGroupArticleKeyword {
            server,
            group,
            epoch,
            num,
            keyword: keyword.to_owned(),
            reply,
        })
    }

    /// Set or clear the JSON `policy` string for `group_info`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn set_group_params(
        &self,
        group: GroupId,
        policy: Option<&str>,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::SetGroupParams {
            group,
            policy: policy.map(str::to_owned),
            reply,
        })
    }

    /// Cache the latest server `CAPABILITIES`/`OVERVIEW.FMT` JSON
    /// snapshot on `server.caps`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn update_server_caps(
        &self,
        server: ServerId,
        caps_json: &str,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpdateServerCaps {
            server,
            caps: caps_json.to_owned(),
            reply,
        })
    }

    /// Persist `server.state` (`0=ok`, `1=auth-needed`,
    /// `2=disabled/denied`, `3=error`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn update_server_state(
        &self,
        server: ServerId,
        state: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpdateServerState {
            server,
            state,
            reply,
        })
    }

    /// Delete `server` if it owns zero groups and zero `send_queue`
    /// rows; otherwise mark it `SERVER_STATE_DISABLED` (`2`) to keep
    /// foreign keys and reading marks intact.
    ///
    /// Returns `true` when the `server` row was deleted.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn delete_server_if_unused(
        &self,
        server: ServerId,
    ) -> Result<bool, StoreError> {
        self.call(|reply| WriteCmd::DeleteServerIfUnused {
            server,
            reply,
        })
    }

    /// Cascade-delete an ephemeral server and its unsubscribed cached
    /// rows in strict foreign-key order when it has zero kept groups
    /// (`level <= 7`) and zero `send_queue` entries.
    ///
    /// If the server owns any kept group (`level <= 7`), promotes it
    /// to permanent (`ephemeral = 0`) and returns `Ok(false)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn delete_ephemeral_server_if_unsubscribed(
        &self,
        server: ServerId,
    ) -> Result<bool, StoreError> {
        self.call(|reply| {
            WriteCmd::DeleteEphemeralServerIfUnsubscribed {
                server,
                reply,
            }
        })
    }

    /// Sweep all unpromoted `ephemeral = 1` servers that have zero
    /// kept groups (`level <= 7`) and zero `send_queue` entries.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn sweep_ephemeral_servers(
        &self,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::SweepEphemeralServers { reply })
    }

    /// Run a passive WAL checkpoint and `PRAGMA optimize`, returning
    /// the checkpointed frame count.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn compact_store(&self) -> Result<i64, StoreError> {
        self.call(|reply| WriteCmd::CompactStore { reply })
    }

    /// Update server and overview watermarks on `group_info`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn update_group_watermarks(
        &self,
        group: GroupId,
        active_low: Option<i64>,
        active_high: Option<i64>,
        active_count: Option<i64>,
        ov_low: Option<i64>,
        ov_high: Option<i64>,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpdateGroupWatermarks {
            group,
            active_low,
            active_high,
            active_count,
            ov_low,
            ov_high,
            reply,
        })
    }

    /// Insert inclusive ranges `[lo..=hi]` into
    /// `sync_range(grp, kind)` (`OvSynced` or `ServerGone`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn mark_group_ranges(
        &self,
        group: GroupId,
        kind: SyncRange,
        ranges: Vec<(u32, u32)>,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::MarkGroupRanges {
            group,
            kind,
            ranges,
            reply,
        })
    }

    /// Execute NNTP numbering-reset epoch remap atomically:
    /// archive old mark bitmaps under `kind = 100 + old_kind`, insert
    /// new-epoch group_articles matched by `(mid_h, mid)`, migrate
    /// marks, advance `group_info.epoch`, and update `global_marks`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn remap_group_epoch(
        &self,
        group: GroupId,
        new_epoch: Epoch,
        num_mids: Vec<(u32, String)>,
    ) -> Result<EpochRemapResult, StoreError> {
        self.call(|reply| WriteCmd::RemapGroupEpoch {
            group,
            new_epoch,
            num_mids,
            reply,
        })
    }

    /// Restore `xflags.forgotten` headers from re-fetched overviews,
    /// clearing `bit 2` and enqueuing `index_queue(op = 1)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn restore_forgotten_overviews(
        &self,
        rows: Vec<OverviewRow>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::RestoreForgottenOverviews {
            rows,
            reply,
        })
    }

    /// Batch-ensure sparse (`ArticleState::Sparse`) rows exist for
    /// every normalized `Message-ID` in `mids` (setting `root = id`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn ensure_sparse(
        &self,
        mids: Vec<String>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::EnsureSparse { mids, reply })
    }

    /// Ensure a `zdict` row exists (including `dict_id = 0` sentinel
    /// for cold-start packs without a trained dictionary).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn ensure_zdict_row(
        &self,
        dict_id: i64,
        scope: &str,
        sha256: &[u8],
        path: &str,
        samples: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::EnsureZdictRow {
            dict_id,
            scope: scope.to_owned(),
            sha256: sha256.to_vec(),
            path: path.to_owned(),
            samples,
            reply,
        })
    }

    /// Look up or register a Zstd dictionary by full 32-byte SHA-256,
    /// returning its unique positive `zdict.id`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or ID-overflow failure.
    pub fn register_zdict(
        &self,
        scope: &str,
        sha256: [u8; 32],
        path: &str,
        samples: i64,
    ) -> Result<u32, StoreError> {
        self.call(|reply| WriteCmd::RegisterZdict {
            scope: scope.to_owned(),
            sha256,
            path: path.to_owned(),
            samples,
            reply,
        })
    }

    /// Allocate the next positive `PackId` (`1 ..= 2^31 - 1`).
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on overflow or SQLite failure.
    pub fn allocate_next_pack_id(
        &self,
    ) -> Result<PackId, StoreError> {
        self.call(|reply| WriteCmd::AllocateNextPackId { reply })
    }

    /// Insert or update a `pack` metadata row.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn upsert_pack_meta(
        &self,
        meta: PackMetaUpdate,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::UpsertPackMeta { meta, reply })
    }

    /// Commit fetched body locations strictly after packfile
    /// `fdatasync`), updating `article`, `pack`, and
    /// `index_queue(op = 2)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn record_fetched_bodies(
        &self,
        updates: Vec<FetchedBodyUpdate>,
        pack_meta: Option<PackMetaUpdate>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::RecordFetchedBodies {
            updates,
            pack_meta,
            reply,
        })
    }

    /// Upgrade referred sparse/overview rows in-place to
    /// [`ArticleState::Fetched`]
    /// Upgrade referred articles, updating headers, `loc`, `body_h`,
    /// `remote_absent`/`forgotten`, and writing `index_queue` op 2.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn upgrade_referred_articles(
        &self,
        updates: Vec<ReferredArticleUpdate>,
        pack_meta: Option<PackMetaUpdate>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::UpgradeReferredArticles {
            updates,
            pack_meta,
            reply,
        })
    }

    /// Set `xflags.remote_absent` (`bit 0`) on `aids` after `430` and
    /// record `checked_at` on sparse rows for the 30-day
    /// cooldown window.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn mark_remote_absent(
        &self,
        aids: Vec<Aid>,
        checked_at: i64,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::MarkRemoteAbsent {
            aids,
            checked_at,
            reply,
        })
    }

    /// Atomically commit cross-pool migration (persist, unpersist, or
    /// pack compaction) after destination pack frames are durably
    /// flushed via `fdatasync`.
    ///
    /// Updates destination and source pack counters, `article.loc`
    /// and `article.state`, optional `index_queue`, and global marks
    /// in a single SQLite transaction.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn migrate_article_locs(
        &self,
        updates: Vec<ArticleLocMigration>,
        target_pack: TargetPackUpdate,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::MigrateArticleLocs {
            updates,
            target_pack,
            reply,
        })
    }

    /// Expire cached article bodies (`Fetched -> Overview`) in one
    /// atomic transaction without modifying `mark` or `sync_range`
    /// bitmaps.
    ///
    /// Preserves `article.mime_class`, skips any article protected by
    /// `Persistent`/`Ticked`/`Dormant`, decrements source pack live
    /// counters, and enqueues `index_queue(op = 3)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn expire_article_bodies(
        &self,
        items: Vec<ExpireBodyItem>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::ExpireArticleBodies {
            items,
            reply,
        })
    }

    /// Transition unprotected `Overview` articles to `Forgotten`
    /// (`subject/author/refs/extra = NULL`, `XFLAG_FORGOTTEN`)
    /// while preserving `mid_h`, `mid`, `parent`, `root`,
    /// `group_article`, `mark`, and `sync_range[ov_synced]`, and
    /// enqueuing `index_queue(op = 4)`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn forget_article_headers(
        &self,
        aids: Vec<Aid>,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::ForgetArticleHeaders {
            aids,
            reply,
        })
    }

    /// Mark `pack_id` as `PACK_STATE_DEAD (3)` with zero live rows
    /// so callers may safely unlink the file after `COMMIT`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn mark_pack_dead(
        &self,
        pack_id: PackId,
    ) -> Result<bool, StoreError> {
        self.call(|reply| WriteCmd::MarkPackDead { pack_id, reply })
    }

    /// Mark an open pack as `PACK_STATE_SEALED (1)` with final file
    /// byte length and seal timestamp.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn set_pack_sealed(
        &self,
        pack_id: PackId,
        bytes: i64,
        sealed_at: i64,
    ) -> Result<(), StoreError> {
        self.call(|reply| WriteCmd::SetPackSealed {
            pack_id,
            bytes,
            sealed_at,
            reply,
        })
    }

    /// Delete applied `index_queue` rows with `seq <= max_seq`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn prune_index_queue(
        &self,
        max_seq: i64,
    ) -> Result<usize, StoreError> {
        self.call(|reply| WriteCmd::PruneIndexQueue {
            max_seq,
            reply,
        })
    }

    /// Create or update a persistent search group
    /// (`GroupKind::Search`) owned by the built-in `local` server,
    /// storing `params_json` in `group_info.params`.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::InvalidInput`] if `name` is empty,
    /// `level` is outside `1..=9`, or a non-search group on `local`
    /// already owns `name`.
    pub fn save_search_group(
        &self,
        name: &str,
        params_json: &str,
        level: i64,
    ) -> Result<GroupId, StoreError> {
        let lv = validate_group_level(level)?;
        if name.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "search group name cannot be empty".to_owned(),
            ));
        }
        self.call(|reply| WriteCmd::SaveSearchGroup {
            name: name.trim().to_owned(),
            params_json: params_json.to_owned(),
            level: lv,
            reply,
        })
    }

    /// Execute `f` inside a SQLite write transaction on the dedicated
    /// single-writer thread.
    ///
    /// Intended for higher-layer engines (`nnus-thread`, `nnus-sync`)
    /// that mutate `article` topology or auxiliary tables while
    /// preserving the single-writer SQLite invariant without cyclic
    /// crate dependencies.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if the closure, transaction commit, or
    /// writer channel fails.
    pub fn with_write_tx<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Transaction<'_>) -> Result<T, StoreError>
            + Send
            + 'static,
        T: Send + 'static,
    {
        let (out_tx, out_rx) = mpsc::channel();
        self.call(|reply| WriteCmd::WithWriteTx {
            job: Box::new(move |tx| {
                let val = f(tx)?;
                let _ = out_tx.send(val);
                Ok(())
            }),
            reply,
        })?;
        out_rx.recv().map_err(|_| StoreError::WriterClosed)
    }

    /// Execute a typed threading mutation closure inside a single
    /// SQLite write transaction on the dedicated writer thread
    /// without exposing `rusqlite` to callers.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if the closure, transaction commit, or
    /// writer channel fails.
    pub fn with_thread_tx<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(
                &mut crate::ThreadWriteTx<'_>,
            ) -> Result<T, StoreError>
            + Send
            + 'static,
        T: Send + 'static,
    {
        self.with_write_tx(move |tx| {
            let mut adapter = crate::ThreadWriteTx::new(tx);
            f(&mut adapter)
        })
    }

    /// Persist `global_marks` snapshot and prune applied journal.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] on SQLite or channel failure.
    pub fn snapshot_global_marks(&self) -> Result<i64, StoreError> {
        self.call(|reply| WriteCmd::SnapshotGlobalMarks { reply })
    }

    /// Clone the current in-memory [`GlobalMarks`] bitmaps.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if the writer thread has stopped.
    pub fn global_marks(&self) -> Result<GlobalMarks, StoreError> {
        self.call(|reply| WriteCmd::GlobalMarksCopy { reply })
    }

    /// Flush snapshot and shut down the writer thread cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] if flushing fails.
    pub fn shutdown(self) -> Result<(), StoreError> {
        self.inner.shutdown_once()
    }

    fn call<T>(
        &self,
        build: impl FnOnce(Reply<T>) -> WriteCmd,
    ) -> Result<T, StoreError> {
        self.inner.call(build)
    }
}

type PendingJournal = Vec<(i64, GlobalMarkKind, JournalOp, Vec<u32>)>;

struct WriterEngine {
    conn: Connection,
    global_marks: GlobalMarks,
    journal_bytes: usize,
    next_index_seq: i64,
}

impl WriterEngine {
    fn new(conn: Connection, global_marks: GlobalMarks) -> Self {
        let iq_max: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM index_queue",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let meta_max: i64 = conn
            .query_row(
                concat!(
                    "SELECT CAST(value AS INTEGER) FROM meta ",
                    "WHERE key = 'index_queue_seq'"
                ),
                [],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or(0);
        Self {
            conn,
            global_marks,
            journal_bytes: 0,
            next_index_seq: iq_max.max(meta_max).saturating_add(1),
        }
    }

    fn run(&mut self, rx: mpsc::Receiver<WriteCmd>) {
        for cmd in rx {
            match cmd {
                WriteCmd::EnsureServer {
                    kind,
                    name,
                    config,
                    reply,
                } => {
                    let _ = reply.send(
                        self.ensure_server(&kind, &name, &config),
                    );
                }
                WriteCmd::UpsertServerConfig {
                    kind,
                    name,
                    config,
                    reply,
                } => {
                    let _ =
                        reply.send(self.upsert_server_config(
                            &kind, &name, &config,
                        ));
                }
                WriteCmd::UpsertEphemeralServer {
                    kind,
                    name,
                    config,
                    ephemeral,
                    reply,
                } => {
                    let _ = reply.send(self.upsert_ephemeral_server(
                        &kind, &name, &config, ephemeral,
                    ));
                }
                WriteCmd::EnsureGroup {
                    server,
                    name,
                    kind,
                    level,
                    reply,
                } => {
                    let _ = reply.send(self.ensure_group_with_level(
                        server, &name, kind, level,
                    ));
                }
                WriteCmd::SetGroupLevel {
                    group,
                    level,
                    reply,
                } => {
                    let _ = reply
                        .send(self.set_group_level(group, level));
                }
                WriteCmd::SetGroupsLevel {
                    groups,
                    level,
                    toggle,
                    reply,
                } => {
                    let _ = reply.send(
                        self.set_groups_level(&groups, level, toggle),
                    );
                }
                WriteCmd::SubscribeGroups {
                    server_name,
                    names,
                    level,
                    reply,
                } => {
                    let _ = reply.send(self.subscribe_groups(
                        &server_name,
                        &names,
                        level,
                    ));
                }
                WriteCmd::KillGroup { group, reply } => {
                    let _ = reply.send(self.kill_group(group));
                }
                WriteCmd::KillGroups {
                    targets,
                    exact_level,
                    level_max,
                    reply,
                } => {
                    let _ = reply.send(self.kill_groups(
                        targets.as_deref(),
                        exact_level,
                        level_max,
                    ));
                }
                WriteCmd::YankGroup {
                    group,
                    restore_level,
                    reply,
                } => {
                    let _ = reply
                        .send(self.yank_group(group, restore_level));
                }
                WriteCmd::YankGroupsBefore {
                    entries,
                    before,
                    reply,
                } => {
                    let _ = reply.send(
                        self.yank_groups_before(&entries, before),
                    );
                }
                WriteCmd::MoveGroup {
                    group,
                    delta,
                    before,
                    reply,
                } => {
                    let _ = reply
                        .send(self.move_group(group, delta, before));
                }
                WriteCmd::SortGroups {
                    by,
                    reverse,
                    targets,
                    reply,
                } => {
                    let _ = reply.send(self.sort_groups(
                        by,
                        reverse,
                        targets.as_deref(),
                    ));
                }
                WriteCmd::UpsertActiveGroups {
                    server,
                    entries,
                    now,
                    reply,
                } => {
                    let _ =
                        reply.send(self.upsert_active_groups(
                            server, &entries, now,
                        ));
                }
                WriteCmd::UpdateGroupActiveStatus {
                    group,
                    status,
                    now,
                    reply,
                } => {
                    let _ =
                        reply.send(self.update_group_active_status(
                            group, &status, now,
                        ));
                }
                WriteCmd::UpdateGroupDescriptions {
                    server,
                    descriptions,
                    fetched_at,
                    reply,
                } => {
                    let _ =
                        reply.send(self.update_group_descriptions(
                            server,
                            &descriptions,
                            fetched_at,
                        ));
                }
                WriteCmd::TopicCreate {
                    name,
                    parent,
                    pos,
                    reply,
                } => {
                    let _ = reply
                        .send(self.topic_create(&name, parent, pos));
                }
                WriteCmd::TopicRename {
                    topic_id,
                    new_name,
                    reply,
                } => {
                    let _ = reply
                        .send(self.topic_rename(topic_id, &new_name));
                }
                WriteCmd::TopicDelete { topic_id, reply } => {
                    let _ = reply.send(self.topic_delete(topic_id));
                }
                WriteCmd::TopicIndent {
                    topic_id,
                    new_parent,
                    new_pos,
                    reply,
                } => {
                    let _ =
                        reply.send(self.topic_indent(
                            topic_id, new_parent, new_pos,
                        ));
                }
                WriteCmd::TopicIndentDir {
                    topic_id,
                    dir,
                    reply,
                } => {
                    let _ = reply
                        .send(self.topic_indent_dir(topic_id, dir));
                }
                WriteCmd::TopicMoveGroup {
                    group,
                    topic_id,
                    pos,
                    reply,
                } => {
                    let _ = reply.send(
                        self.topic_move_group(group, topic_id, pos),
                    );
                }
                WriteCmd::TopicMoveGroups {
                    groups,
                    from_topic,
                    to_topic,
                    copy,
                    reply,
                } => {
                    let _ = reply.send(self.topic_move_groups(
                        &groups, from_topic, to_topic, copy,
                    ));
                }
                WriteCmd::TopicSetHidden {
                    topic_id,
                    hidden,
                    reply,
                } => {
                    let _ = reply.send(
                        self.topic_set_hidden(topic_id, hidden),
                    );
                }
                WriteCmd::TopicToggleHidden {
                    topic_id,
                    mode,
                    reply,
                } => {
                    let _ = reply.send(
                        self.topic_toggle_hidden(topic_id, mode),
                    );
                }
                WriteCmd::ImportOverviews {
                    server,
                    rows,
                    reply,
                } => {
                    let _ = reply
                        .send(self.import_overviews(server, &rows));
                }
                WriteCmd::ApplyMarks {
                    group,
                    nums,
                    op,
                    reply,
                } => {
                    let _ = reply
                        .send(self.apply_marks(group, &nums, op));
                }
                WriteCmd::ApplyMarkBatch {
                    group,
                    aids,
                    action,
                    reply,
                } => {
                    let _ = reply.send(
                        self.apply_mark_batch(group, &aids, action),
                    );
                }
                WriteCmd::MarkArticleSelected {
                    group,
                    aid,
                    reply,
                } => {
                    let _ = reply
                        .send(self.mark_article_selected(group, aid));
                }
                WriteCmd::MergeSeenBitmap { group, seen, reply } => {
                    let _ = reply
                        .send(self.merge_seen_bitmap(group, &seen));
                }
                WriteCmd::CatchupGroup { group, all, reply } => {
                    let _ =
                        reply.send(self.catchup_group(group, all));
                }
                WriteCmd::ClearGroupData { group, reply } => {
                    let _ = reply.send(self.clear_group_data(group));
                }
                WriteCmd::MarkThread {
                    group,
                    root,
                    op,
                    reply,
                } => {
                    let _ =
                        reply.send(self.mark_thread(group, root, op));
                }
                WriteCmd::MarkSameSubject {
                    group,
                    aid,
                    op,
                    reply,
                } => {
                    let _ = reply
                        .send(self.mark_same_subject(group, aid, op));
                }
                WriteCmd::AddGroupArticle {
                    group,
                    epoch,
                    num,
                    aid,
                    sflags,
                    reply,
                } => {
                    let _ = reply.send(self.add_group_article(
                        group, epoch, num, aid, sflags,
                    ));
                }
                WriteCmd::DeleteGroupArticles {
                    group,
                    epoch,
                    nums,
                    reply,
                } => {
                    let _ =
                        reply.send(self.delete_group_articles(
                            group, epoch, &nums,
                        ));
                }
                WriteCmd::SetPersistent {
                    aids,
                    persistent,
                    reply,
                } => {
                    let _ = reply
                        .send(self.set_persistent(&aids, persistent));
                }
                WriteCmd::RotateGroupEpoch {
                    group,
                    new_epoch,
                    reply,
                } => {
                    let _ = reply.send(
                        self.rotate_group_epoch(group, new_epoch),
                    );
                }
                WriteCmd::InsertMessageExplicitHash {
                    mid_h,
                    mid,
                    subject,
                    author,
                    date,
                    state,
                    reply,
                } => {
                    let _ =
                        reply.send(self.insert_message_with_hash(
                            mid_h,
                            &mid,
                            subject.as_deref(),
                            author.as_deref(),
                            date,
                            state,
                        ));
                }
                WriteCmd::AddGroupArticleKeyword {
                    server,
                    group,
                    epoch,
                    num,
                    keyword,
                    reply,
                } => {
                    let _ =
                        reply.send(self.add_group_article_keyword(
                            server, group, epoch, num, &keyword,
                        ));
                }
                WriteCmd::SetGroupParams {
                    group,
                    policy,
                    reply,
                } => {
                    let _ =
                        reply.send(self.set_group_params(
                            group,
                            policy.as_deref(),
                        ));
                }
                WriteCmd::UpdateServerCaps {
                    server,
                    caps,
                    reply,
                } => {
                    let _ = reply
                        .send(self.update_server_caps(server, &caps));
                }
                WriteCmd::UpdateServerState {
                    server,
                    state,
                    reply,
                } => {
                    let _ = reply.send(
                        self.update_server_state(server, state),
                    );
                }
                WriteCmd::DeleteServerIfUnused { server, reply } => {
                    let _ = reply
                        .send(self.delete_server_if_unused(server));
                }
                WriteCmd::DeleteEphemeralServerIfUnsubscribed {
                    server,
                    reply,
                } => {
                    let _ = reply.send(
                        self.delete_ephemeral_server_if_unsubscribed(
                            server,
                        ),
                    );
                }
                WriteCmd::SweepEphemeralServers { reply } => {
                    let _ =
                        reply.send(self.sweep_ephemeral_servers());
                }
                WriteCmd::CompactStore { reply } => {
                    let _ = reply.send(self.compact_store());
                }
                WriteCmd::UpdateGroupWatermarks {
                    group,
                    active_low,
                    active_high,
                    active_count,
                    ov_low,
                    ov_high,
                    reply,
                } => {
                    let _ = reply.send(self.update_group_watermarks(
                        group,
                        active_low,
                        active_high,
                        active_count,
                        ov_low,
                        ov_high,
                    ));
                }
                WriteCmd::MarkGroupRanges {
                    group,
                    kind,
                    ranges,
                    reply,
                } => {
                    let _ = reply.send(
                        self.mark_group_ranges(group, kind, &ranges),
                    );
                }
                WriteCmd::RemapGroupEpoch {
                    group,
                    new_epoch,
                    num_mids,
                    reply,
                } => {
                    let _ = reply.send(self.remap_group_epoch(
                        group, new_epoch, &num_mids,
                    ));
                }
                WriteCmd::RestoreForgottenOverviews {
                    rows,
                    reply,
                } => {
                    let _ = reply.send(
                        self.restore_forgotten_overviews(&rows),
                    );
                }
                WriteCmd::EnsureSparse { mids, reply } => {
                    let _ = reply.send(self.ensure_sparse(&mids));
                }
                WriteCmd::EnsureZdictRow {
                    dict_id,
                    scope,
                    sha256,
                    path,
                    samples,
                    reply,
                } => {
                    let _ = reply.send(self.ensure_zdict_row(
                        dict_id, &scope, &sha256, &path, samples,
                    ));
                }
                WriteCmd::RegisterZdict {
                    scope,
                    sha256,
                    path,
                    samples,
                    reply,
                } => {
                    let _ = reply.send(self.register_zdict(
                        &scope, &sha256, &path, samples,
                    ));
                }
                WriteCmd::AllocateNextPackId { reply } => {
                    let _ = reply.send(self.allocate_next_pack_id());
                }
                WriteCmd::UpsertPackMeta { meta, reply } => {
                    let _ = reply.send(self.upsert_pack_meta(&meta));
                }
                WriteCmd::RecordFetchedBodies {
                    updates,
                    pack_meta,
                    reply,
                } => {
                    let _ = reply.send(self.record_fetched_bodies(
                        &updates,
                        pack_meta.as_ref(),
                    ));
                }
                WriteCmd::UpgradeReferredArticles {
                    updates,
                    pack_meta,
                    reply,
                } => {
                    let _ =
                        reply.send(self.upgrade_referred_articles(
                            &updates,
                            pack_meta.as_ref(),
                        ));
                }
                WriteCmd::MarkRemoteAbsent {
                    aids,
                    checked_at,
                    reply,
                } => {
                    let _ = reply.send(
                        self.mark_remote_absent(&aids, checked_at),
                    );
                }
                WriteCmd::MigrateArticleLocs {
                    updates,
                    target_pack,
                    reply,
                } => {
                    let _ = reply.send(self.migrate_article_locs(
                        &updates,
                        &target_pack,
                    ));
                }
                WriteCmd::ExpireArticleBodies { items, reply } => {
                    let _ = reply
                        .send(self.expire_article_bodies(&items));
                }
                WriteCmd::ForgetArticleHeaders { aids, reply } => {
                    let _ = reply
                        .send(self.forget_article_headers(&aids));
                }
                WriteCmd::MarkPackDead { pack_id, reply } => {
                    let _ = reply.send(self.mark_pack_dead(pack_id));
                }
                WriteCmd::SetPackSealed {
                    pack_id,
                    bytes,
                    sealed_at,
                    reply,
                } => {
                    let _ =
                        reply.send(self.set_pack_sealed(
                            pack_id, bytes, sealed_at,
                        ));
                }
                WriteCmd::PruneIndexQueue { max_seq, reply } => {
                    let _ =
                        reply.send(self.prune_index_queue(max_seq));
                }
                WriteCmd::SaveSearchGroup {
                    name,
                    params_json,
                    level,
                    reply,
                } => {
                    let _ = reply.send(self.save_search_group(
                        &name,
                        &params_json,
                        level,
                    ));
                }
                WriteCmd::WithWriteTx { job, reply } => {
                    let res = (|| -> Result<(), StoreError> {
                        let tx = self.conn.transaction()?;
                        job(&tx)?;
                        tx.commit()?;
                        Ok(())
                    })();
                    let _ = reply.send(res);
                }
                WriteCmd::SnapshotGlobalMarks { reply } => {
                    let _ = reply.send(self.snapshot_global_marks());
                }
                WriteCmd::GlobalMarksCopy { reply } => {
                    let _ = reply.send(Ok(self.global_marks.clone()));
                }
                WriteCmd::Shutdown { reply } => {
                    let res =
                        self.snapshot_global_marks().map(|_| ());
                    let _ = reply.send(res);
                    break;
                }
            }

            if self.journal_bytes >= JOURNAL_SNAPSHOT_BYTES {
                let _ = self.snapshot_global_marks();
            }
        }
    }

    fn ensure_server(
        &mut self,
        kind: &str,
        name: &str,
        config: &str,
    ) -> Result<ServerId, StoreError> {
        let tx = self.conn.transaction()?;
        let existing: Option<(i64, String, String)> = tx
            .query_row(
                concat!(
                    "SELECT id, kind, config FROM server ",
                    "WHERE name = ?1"
                ),
                [name],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let id = match existing {
            Some((id, existing_kind, existing_config)) => {
                if existing_kind != kind {
                    return Err(StoreError::InvalidInput(format!(
                        concat!(
                            "server '{}' already exists with ",
                            "kind '{}', not '{}'"
                        ),
                        name, existing_kind, kind
                    )));
                }
                let trimmed = config.trim();
                if !trimmed.is_empty()
                    && trimmed != "{}"
                    && config != existing_config
                {
                    tx.execute(
                        concat!(
                            "UPDATE server SET config = ?1 ",
                            "WHERE id = ?2"
                        ),
                        (config, id),
                    )?;
                }
                id
            }
            None => {
                tx.execute(
                    concat!(
                        "INSERT INTO server(kind, name, config) ",
                        "VALUES (?1, ?2, ?3)"
                    ),
                    (kind, name, config),
                )?;
                tx.last_insert_rowid()
            }
        };
        tx.commit()?;
        Ok(ServerId::new(id))
    }

    fn upsert_server_config(
        &mut self,
        kind: &str,
        name: &str,
        config: &str,
    ) -> Result<ServerId, StoreError> {
        if name.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "server name must not be empty".to_owned(),
            ));
        }
        if name == BUILTIN_LOCAL_SERVER
            && kind != BUILTIN_LOCAL_SERVER_KIND
        {
            return Err(StoreError::InvalidInput(format!(
                concat!(
                    "built-in server '{}' must keep kind '{}', ",
                    "not '{}'"
                ),
                BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND, kind
            )));
        }
        let tx = self.conn.transaction()?;
        let id: i64 = tx.query_row(
            concat!(
                "INSERT INTO server(kind, name, config, ephemeral) ",
                "VALUES (?1, ?2, ?3, 0) ",
                "ON CONFLICT(name) DO UPDATE SET ",
                "kind = excluded.kind, ",
                "config = excluded.config, ",
                "ephemeral = 0 ",
                "RETURNING id"
            ),
            (kind, name, config),
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(ServerId::new(id))
    }

    fn upsert_ephemeral_server(
        &mut self,
        kind: &str,
        name: &str,
        config: &str,
        ephemeral: bool,
    ) -> Result<ServerId, StoreError> {
        if name.trim().is_empty() {
            return Err(StoreError::InvalidInput(
                "server name must not be empty".to_owned(),
            ));
        }
        if name == BUILTIN_LOCAL_SERVER {
            return Err(StoreError::InvalidInput(
                "cannot mark built-in local server ephemeral"
                    .to_owned(),
            ));
        }
        let eph_i64 = i64::from(ephemeral);
        let tx = self.conn.transaction()?;
        let id: i64 = tx.query_row(
            concat!(
                "INSERT INTO server(kind, name, config, ephemeral) ",
                "VALUES (?1, ?2, ?3, ?4) ",
                "ON CONFLICT(name) DO UPDATE SET ",
                "kind = excluded.kind, ",
                "config = excluded.config, ",
                "ephemeral = CASE WHEN excluded.ephemeral = 0 ",
                "THEN 0 ELSE server.ephemeral END ",
                "RETURNING id"
            ),
            (kind, name, config, eph_i64),
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(ServerId::new(id))
    }

    fn ensure_group_with_level(
        &mut self,
        server: ServerId,
        name: &str,
        kind: i64,
        level: i64,
    ) -> Result<GroupId, StoreError> {
        let lv = validate_group_level(level)?;
        let tx = self.conn.transaction()?;
        let id = ensure_group_with_level_in_tx(
            &tx,
            server.get(),
            name,
            kind,
            lv,
        )?;
        tx.commit()?;
        Ok(GroupId::new(id))
    }

    fn set_group_level(
        &mut self,
        group: GroupId,
        level: i64,
    ) -> Result<i64, StoreError> {
        let lv = validate_group_level(level)?;
        let tx = self.conn.transaction()?;
        let prev: i64 = tx
            .query_row(
                "SELECT level FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;
        tx.execute(
            "UPDATE group_info SET level = ?1 WHERE id = ?2",
            (lv, group.get()),
        )?;
        if lv <= 7 {
            tx.execute(
                concat!(
                    "UPDATE server SET ephemeral = 0 ",
                    "WHERE id = (SELECT server FROM group_info ",
                    "WHERE id = ?1) AND ephemeral = 1"
                ),
                [group.get()],
            )?;
        }
        tx.commit()?;
        Ok(prev)
    }

    fn set_groups_level(
        &mut self,
        groups: &[GroupId],
        level: Option<i64>,
        toggle: bool,
    ) -> Result<Vec<(GroupId, i64)>, StoreError> {
        if groups.is_empty() {
            return Ok(Vec::new());
        }
        let tx = self.conn.transaction()?;
        let mut out = Vec::with_capacity(groups.len());
        let mut promote_groups: Vec<i64> = Vec::new();
        {
            let mut sel = tx.prepare_cached(
                "SELECT level FROM group_info WHERE id = ?1",
            )?;
            let mut upd = tx.prepare_cached(
                "UPDATE group_info SET level = ?1 WHERE id = ?2",
            )?;
            for &gid in groups {
                let cur: i64 = sel
                    .query_row([gid.get()], |r| r.get(0))
                    .optional()?
                    .ok_or_else(|| {
                        StoreError::NotFound(format!(
                            "group {}",
                            gid.get()
                        ))
                    })?;
                let next = if toggle {
                    if is_group_subscribed(cur) {
                        LEVEL_DEFAULT_UNSUBSCRIBED
                    } else {
                        LEVEL_DEFAULT_SUBSCRIBED
                    }
                } else {
                    validate_group_level(
                        level.unwrap_or(LEVEL_DEFAULT_SUBSCRIBED),
                    )?
                };
                upd.execute((next, gid.get()))?;
                if next <= 7 {
                    promote_groups.push(gid.get());
                }
                out.push((gid, next));
            }
        }
        if !promote_groups.is_empty() {
            let mut promo = tx.prepare_cached(concat!(
                "UPDATE server SET ephemeral = 0 ",
                "WHERE id = (SELECT server FROM group_info ",
                "WHERE id = ?1) AND ephemeral = 1"
            ))?;
            for gid in promote_groups {
                promo.execute([gid])?;
            }
        }
        tx.commit()?;
        Ok(out)
    }

    fn subscribe_groups(
        &mut self,
        server_name: &str,
        names: &[String],
        level: i64,
    ) -> Result<Vec<(GroupId, String, i64)>, StoreError> {
        let lv = validate_group_level(level)?;
        let tx = self.conn.transaction()?;
        let sid: i64 = tx
            .query_row(
                "SELECT id FROM server WHERE name = ?1",
                [server_name],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("server {server_name}"))
            })?;
        let mut out = Vec::with_capacity(names.len());
        for raw_name in names {
            let name = raw_name.trim();
            if name.is_empty() {
                continue;
            }
            let gid =
                ensure_group_with_level_in_tx(&tx, sid, name, 0, lv)?;
            tx.execute(
                "UPDATE group_info SET level = ?1 WHERE id = ?2",
                (lv, gid),
            )?;
            out.push((GroupId::new(gid), name.to_owned(), lv));
        }
        if !out.is_empty() && lv <= 7 {
            tx.execute(
                concat!(
                    "UPDATE server SET ephemeral = 0 ",
                    "WHERE id = ?1 AND ephemeral = 1"
                ),
                [sid],
            )?;
        }
        tx.commit()?;
        Ok(out)
    }

    fn kill_group(
        &mut self,
        group: GroupId,
    ) -> Result<i64, StoreError> {
        self.set_group_level(group, LEVEL_KILLED)
    }

    fn kill_groups(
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

    fn yank_group(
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

    fn yank_groups_before(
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

    fn move_group(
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

    fn sort_groups(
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

    fn upsert_active_groups(
        &mut self,
        server: ServerId,
        entries: &[ActiveGroupEntry],
        now: i64,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            concat!(
                "UPDATE group_info SET active_seen = NULL ",
                "WHERE server = ?1"
            ),
            [server.get()],
        )?;
        if !entries.is_empty() {
            let mut next_pos: i64 = tx.query_row(
                "SELECT COALESCE(MAX(pos), 0) FROM group_info",
                [],
                |r| r.get(0),
            )?;
            let mut existing: HashSet<String> = HashSet::new();
            {
                let mut sel = tx.prepare(
                    "SELECT name FROM group_info WHERE server = ?1",
                )?;
                let rows = sel.query_map([server.get()], |r| {
                    r.get::<_, String>(0)
                })?;
                for row in rows {
                    existing.insert(row?);
                }
            }
            let mut seen_new: HashSet<&str> =
                HashSet::with_capacity(entries.len());
            {
                let mut stmt = tx.prepare_cached(concat!(
                    "INSERT INTO group_info(",
                    "server, name, kind, level, active_low, ",
                    "active_high, active_status, first_seen, ",
                    "active_seen, pos",
                    ") VALUES (?1, ?2, 0, ?3, ?4, ?5, ?6, ",
                    "?7, ?7, ?8) ",
                    "ON CONFLICT(server, name) DO UPDATE SET ",
                    "active_low = excluded.active_low, ",
                    "active_high = excluded.active_high, ",
                    "active_status = excluded.active_status, ",
                    "first_seen = COALESCE(",
                    "group_info.first_seen, excluded.first_seen), ",
                    "active_seen = excluded.active_seen"
                ))?;
                for entry in entries {
                    let pos = if !existing.contains(&entry.name)
                        && seen_new.insert(entry.name.as_str())
                    {
                        next_pos += 1;
                        next_pos
                    } else {
                        0
                    };
                    stmt.execute((
                        server.get(),
                        entry.name.as_str(),
                        LEVEL_ZOMBIE,
                        entry.low,
                        entry.high,
                        entry.status.as_str(),
                        now,
                        pos,
                    ))?;
                }
            }
        }
        tx.execute(
            "UPDATE server SET active_fetched = ?1 WHERE id = ?2",
            (now, server.get()),
        )?;
        tx.commit()?;
        Ok(entries.len())
    }

    fn update_group_active_status(
        &mut self,
        group: GroupId,
        status: &str,
        now: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            concat!(
                "UPDATE group_info SET active_status = ?1, ",
                "first_seen = COALESCE(first_seen, ?2) ",
                "WHERE id = ?3"
            ),
            (status, now, group.get()),
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "group {}",
                group.get()
            )));
        }
        tx.commit()?;
        Ok(())
    }

    fn update_group_descriptions(
        &mut self,
        server: ServerId,
        descriptions: &[(String, String)],
        fetched_at: i64,
    ) -> Result<usize, StoreError> {
        if descriptions.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut updated = 0usize;
        {
            let mut stmt = tx.prepare_cached(concat!(
                "UPDATE group_info ",
                "SET description = ?1, desc_fetched = ?2 ",
                "WHERE server = ?3 AND name = ?4"
            ))?;
            for (name, desc) in descriptions {
                let changed = stmt.execute((
                    desc.as_str(),
                    fetched_at,
                    server.get(),
                    name.as_str(),
                ))?;
                updated += changed;
            }
        }
        tx.commit()?;
        Ok(updated)
    }

    fn topic_create(
        &mut self,
        name: &str,
        parent: Option<i64>,
        pos: i64,
    ) -> Result<i64, StoreError> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidInput(
                "topic name must not be empty".to_owned(),
            ));
        }
        let tx = self.conn.transaction()?;
        let dup: Option<i64> = tx
            .query_row(
                "SELECT id FROM topic WHERE name = ?1",
                [trimmed],
                |r| r.get(0),
            )
            .optional()?;
        if dup.is_some() {
            return Err(StoreError::InvalidInput(format!(
                "topic already exists: {trimmed}"
            )));
        }
        if let Some(pid) = parent {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM topic WHERE id = ?1",
                    [pid],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(StoreError::NotFound(format!(
                    "parent topic {pid}"
                )));
            }
        }
        let eff_pos = if pos > 0 {
            pos
        } else {
            tx.query_row(
                concat!(
                    "SELECT COALESCE(MAX(pos), 0) + 1 FROM topic ",
                    "WHERE parent IS ?1"
                ),
                [parent],
                |r| r.get(0),
            )?
        };
        tx.execute(
            concat!(
                "INSERT INTO topic(name, parent, pos) ",
                "VALUES (?1, ?2, ?3)"
            ),
            (trimmed, parent, eff_pos),
        )?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        Ok(id)
    }

    fn topic_rename(
        &mut self,
        topic_id: i64,
        new_name: &str,
    ) -> Result<(), StoreError> {
        let trimmed = new_name.trim();
        if trimmed.is_empty() {
            return Err(StoreError::InvalidInput(
                "topic name must not be empty".to_owned(),
            ));
        }
        let tx = self.conn.transaction()?;
        let dup: Option<i64> = tx
            .query_row(
                "SELECT id FROM topic WHERE name = ?1 AND id != ?2",
                (trimmed, topic_id),
                |r| r.get(0),
            )
            .optional()?;
        if dup.is_some() {
            return Err(StoreError::InvalidInput(format!(
                "topic already exists: {trimmed}"
            )));
        }
        let changed = tx.execute(
            "UPDATE topic SET name = ?1 WHERE id = ?2",
            (trimmed, topic_id),
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "topic {topic_id}"
            )));
        }
        tx.commit()?;
        Ok(())
    }

    fn topic_delete(
        &mut self,
        topic_id: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let parent: Option<Option<i64>> = tx
            .query_row(
                "SELECT parent FROM topic WHERE id = ?1",
                [topic_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(grandparent) = parent else {
            return Err(StoreError::NotFound(format!(
                "topic {topic_id}"
            )));
        };
        if let Some(gp) = grandparent {
            let base_pos: i64 = tx.query_row(
                concat!(
                    "SELECT COALESCE(MAX(pos), 0) FROM group_topic ",
                    "WHERE topic = ?1"
                ),
                [gp],
                |r| r.get(0),
            )?;
            let mut stmt = tx.prepare(concat!(
                "SELECT grp FROM group_topic WHERE topic = ?1 ",
                "ORDER BY pos, grp"
            ))?;
            let members: Vec<i64> = stmt
                .query_map([topic_id], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            for (idx, gid) in members.into_iter().enumerate() {
                let next_pos =
                    base_pos + i64::try_from(idx).unwrap_or(0) + 1;
                tx.execute(
                    concat!(
                        "INSERT OR IGNORE INTO ",
                        "group_topic(grp, topic, pos) ",
                        "VALUES (?1, ?2, ?3)"
                    ),
                    (gid, gp, next_pos),
                )?;
            }
        }
        tx.execute(
            "UPDATE topic SET parent = ?1 WHERE parent = ?2",
            (grandparent, topic_id),
        )?;
        tx.execute("DELETE FROM topic WHERE id = ?1", [topic_id])?;
        tx.commit()?;
        Ok(())
    }

    fn topic_indent(
        &mut self,
        topic_id: i64,
        new_parent: Option<i64>,
        new_pos: Option<i64>,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM topic WHERE id = ?1",
                [topic_id],
                |r| r.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(StoreError::NotFound(format!(
                "topic {topic_id}"
            )));
        }

        if let Some(pid) = new_parent {
            Self::check_topic_acyclic(&tx, topic_id, pid)?;
        }

        if let Some(pos) = new_pos {
            tx.execute(
                concat!(
                    "UPDATE topic SET parent = ?1, pos = ?2 ",
                    "WHERE id = ?3"
                ),
                (new_parent, pos, topic_id),
            )?;
        } else {
            tx.execute(
                "UPDATE topic SET parent = ?1 WHERE id = ?2",
                (new_parent, topic_id),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn check_topic_acyclic(
        tx: &Transaction<'_>,
        topic_id: i64,
        candidate_parent: i64,
    ) -> Result<(), StoreError> {
        let mut cur = Some(candidate_parent);
        let mut steps = 0usize;
        while let Some(node) = cur {
            if node == topic_id {
                return Err(StoreError::InvalidInput(
                    "topic parent would create a cycle".to_owned(),
                ));
            }
            steps += 1;
            if steps > 10_000 {
                return Err(StoreError::InvalidInput(
                    "topic hierarchy cycle detected".to_owned(),
                ));
            }
            let next: Option<Option<i64>> = tx
                .query_row(
                    "SELECT parent FROM topic WHERE id = ?1",
                    [node],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(next_parent) = next else {
                return Err(StoreError::NotFound(format!(
                    "parent topic {node}"
                )));
            };
            cur = next_parent;
        }
        Ok(())
    }

    fn topic_indent_dir(
        &mut self,
        topic_id: i64,
        dir: i64,
    ) -> Result<Option<i64>, StoreError> {
        if dir != 1 && dir != -1 {
            return Err(StoreError::InvalidInput(
                "topic indent dir must be 1 or -1".to_owned(),
            ));
        }
        let tx = self.conn.transaction()?;
        let cur_parent: Option<Option<i64>> = tx
            .query_row(
                "SELECT parent FROM topic WHERE id = ?1",
                [topic_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(cur_parent) = cur_parent else {
            return Err(StoreError::NotFound(format!(
                "topic {topic_id}"
            )));
        };

        let new_parent = if dir == 1 {
            let mut stmt = tx.prepare(concat!(
                "SELECT id FROM topic WHERE parent IS ?1 ",
                "ORDER BY pos, id"
            ))?;
            let siblings: Vec<i64> = stmt
                .query_map([cur_parent], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            let Some(idx) =
                siblings.iter().position(|&id| id == topic_id)
            else {
                return Err(StoreError::NotFound(format!(
                    "topic {topic_id}"
                )));
            };
            if idx == 0 {
                return Err(StoreError::InvalidInput(
                    "no preceding sibling topic to indent under"
                        .to_owned(),
                ));
            }
            let target_parent = siblings[idx - 1];
            Self::check_topic_acyclic(&tx, topic_id, target_parent)?;
            let next_pos: i64 = tx.query_row(
                concat!(
                    "SELECT COALESCE(MAX(pos), 0) + 1 FROM topic ",
                    "WHERE parent = ?1"
                ),
                [target_parent],
                |r| r.get(0),
            )?;
            tx.execute(
                concat!(
                    "UPDATE topic SET parent = ?1, pos = ?2 ",
                    "WHERE id = ?3"
                ),
                (Some(target_parent), next_pos, topic_id),
            )?;
            Some(target_parent)
        } else {
            let Some(parent_id) = cur_parent else {
                return Err(StoreError::InvalidInput(
                    "top-level topic cannot be unindented".to_owned(),
                ));
            };
            let grandparent: Option<i64> = tx.query_row(
                "SELECT parent FROM topic WHERE id = ?1",
                [parent_id],
                |r| r.get(0),
            )?;
            let mut stmt = tx.prepare(concat!(
                "SELECT id FROM topic WHERE parent IS ?1 ",
                "ORDER BY pos, id"
            ))?;
            let mut gp_children: Vec<i64> = stmt
                .query_map([grandparent], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            let insert_at = gp_children
                .iter()
                .position(|&id| id == parent_id)
                .map_or(gp_children.len(), |i| i + 1);
            gp_children.insert(insert_at, topic_id);
            tx.execute(
                "UPDATE topic SET parent = ?1 WHERE id = ?2",
                (grandparent, topic_id),
            )?;
            for (idx, id) in gp_children.into_iter().enumerate() {
                let pos = i64::try_from(idx).unwrap_or(0) + 1;
                tx.execute(
                    "UPDATE topic SET pos = ?1 WHERE id = ?2",
                    (pos, id),
                )?;
            }
            grandparent
        };
        tx.commit()?;
        Ok(new_parent)
    }

    fn topic_move_group(
        &mut self,
        group: GroupId,
        topic_id: Option<i64>,
        pos: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let g_exists: Option<i64> = tx
            .query_row(
                "SELECT id FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?;
        if g_exists.is_none() {
            return Err(StoreError::NotFound(format!(
                "group {}",
                group.get()
            )));
        }
        if let Some(tid) = topic_id {
            let t_exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM topic WHERE id = ?1",
                    [tid],
                    |r| r.get(0),
                )
                .optional()?;
            if t_exists.is_none() {
                return Err(StoreError::NotFound(format!(
                    "topic {tid}"
                )));
            }
        }
        tx.execute(
            "DELETE FROM group_topic WHERE grp = ?1",
            [group.get()],
        )?;
        if let Some(tid) = topic_id {
            tx.execute(
                concat!(
                    "INSERT INTO group_topic(grp, topic, pos) ",
                    "VALUES (?1, ?2, ?3)"
                ),
                (group.get(), tid, pos),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn topic_move_groups(
        &mut self,
        groups: &[GroupId],
        from_topic: Option<i64>,
        to_topic: Option<i64>,
        copy: bool,
    ) -> Result<Vec<GroupId>, StoreError> {
        let tx = self.conn.transaction()?;
        if let Some(tid) = from_topic {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM topic WHERE id = ?1",
                    [tid],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(StoreError::NotFound(format!(
                    "topic {tid}"
                )));
            }
        }
        if let Some(tid) = to_topic {
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM topic WHERE id = ?1",
                    [tid],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(StoreError::NotFound(format!(
                    "topic {tid}"
                )));
            }
        }
        let mut unique = Vec::with_capacity(groups.len());
        let mut seen = HashSet::new();
        for &g in groups {
            if !seen.insert(g) {
                continue;
            }
            let exists: Option<i64> = tx
                .query_row(
                    "SELECT id FROM group_info WHERE id = ?1",
                    [g.get()],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(StoreError::NotFound(format!(
                    "group {}",
                    g.get()
                )));
            }
            unique.push(g);
        }

        let mut next_pos = if let Some(dst) = to_topic {
            tx.query_row(
                concat!(
                    "SELECT COALESCE(MAX(pos), 0) FROM group_topic ",
                    "WHERE topic = ?1"
                ),
                [dst],
                |r| r.get(0),
            )?
        } else {
            0
        };

        for &g in &unique {
            if !copy {
                if let Some(src) = from_topic {
                    tx.execute(
                        concat!(
                            "DELETE FROM group_topic ",
                            "WHERE grp = ?1 AND topic = ?2"
                        ),
                        (g.get(), src),
                    )?;
                } else {
                    tx.execute(
                        "DELETE FROM group_topic WHERE grp = ?1",
                        [g.get()],
                    )?;
                }
            }
            if let Some(dst) = to_topic {
                let present: Option<i64> = tx
                    .query_row(
                        concat!(
                            "SELECT 1 FROM group_topic ",
                            "WHERE grp = ?1 AND topic = ?2"
                        ),
                        (g.get(), dst),
                        |r| r.get(0),
                    )
                    .optional()?;
                if present.is_none() {
                    next_pos += 1;
                    tx.execute(
                        concat!(
                            "INSERT INTO ",
                            "group_topic(grp, topic, pos) ",
                            "VALUES (?1, ?2, ?3)"
                        ),
                        (g.get(), dst, next_pos),
                    )?;
                }
            }
        }
        tx.commit()?;
        Ok(unique)
    }

    fn topic_set_hidden(
        &mut self,
        topic_id: i64,
        hidden: bool,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE topic SET hidden = ?1 WHERE id = ?2",
            (i64::from(hidden), topic_id),
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "topic {topic_id}"
            )));
        }
        tx.commit()?;
        Ok(())
    }

    fn topic_toggle_hidden(
        &mut self,
        topic_id: i64,
        mode: Option<bool>,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let cur: Option<i64> = tx
            .query_row(
                "SELECT hidden FROM topic WHERE id = ?1",
                [topic_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(cur_val) = cur else {
            return Err(StoreError::NotFound(format!(
                "topic {topic_id}"
            )));
        };
        let next = mode.unwrap_or(cur_val == 0);
        tx.execute(
            "UPDATE topic SET hidden = ?1 WHERE id = ?2",
            (i64::from(next), topic_id),
        )?;
        tx.commit()?;
        Ok(next)
    }

    fn import_overviews(
        &mut self,
        server: ServerId,
        rows: &[OverviewRow],
    ) -> Result<ImportBatchResult, StoreError> {
        if rows.is_empty() {
            return Ok(ImportBatchResult::default());
        }

        let now = now_unix_secs();
        let tx = self.conn.transaction()?;
        let mut group_cache: HashMap<String, (i64, i64)> =
            HashMap::new();
        let mut group_added_nums: HashMap<i64, (i64, Vec<u32>)> =
            HashMap::new();
        let mut group_new_unread: HashMap<i64, i64> = HashMap::new();
        let mut group_sflags: HashMap<
            (i64, ArticleMark),
            (i64, Vec<u32>),
        > = HashMap::new();
        let mut affected_aids: HashSet<i64> = HashSet::new();
        let read_all_bm =
            self.global_marks.bitmap(GlobalMarkKind::ReadAll);

        let mut messages_inserted = 0usize;
        let mut group_articles_inserted = 0usize;
        let mut next_aid: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), 0) + 1 FROM article",
            [],
            |r| r.get(0),
        )?;
        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;

        {
            let mut group_existing_marks: HashMap<
                i64,
                (RoaringBitmap, RoaringBitmap, RoaringBitmap),
            > = HashMap::new();
            let mut sel_msg = tx.prepare_cached(concat!(
                "SELECT id, state, xflags FROM article ",
                "WHERE mid_h = ?1 AND mid = ?2"
            ))?;
            let mut upg_sparse = tx.prepare_cached(concat!(
                "UPDATE article SET ",
                "state = ?1, ",
                "xflags = xflags & ?2, ",
                "thread_flags = thread_flags | ?3, ",
                "date = ?4, arrived = ?5, bytes = ?6, ",
                "lines = ?7, subj_h = ?8, subject = ?9, ",
                "author = ?10, refs = ?11 ",
                "WHERE id = ?12 AND state = ?13"
            ))?;
            let mut restore_forgotten =
                tx.prepare_cached(concat!(
                    "UPDATE article SET ",
                    "xflags = xflags & ?1, ",
                    "thread_flags = thread_flags | ?2, ",
                    "date = COALESCE(?3, date), ",
                    "bytes = COALESCE(?4, bytes), ",
                    "lines = COALESCE(?5, lines), ",
                    "subj_h = ?6, subject = ?7, ",
                    "author = ?8, refs = ?9 ",
                    "WHERE id = ?10 AND state = ?11 ",
                    "AND (xflags & ?12) <> 0"
                ))?;
            let mut ins_msg = tx.prepare_cached(concat!(
                "INSERT INTO article(",
                "id, mid_h, state, xflags, thread_flags, date, ",
                "arrived, root, bytes, lines, subj_h, mid, subject, ",
                "author, refs",
                ") VALUES (",
                "?1, ?2, 1, 0, ?3, ?4, ?5, ?1, ?6, ?7, ?8, ?9, ",
                "?10, ?11, ?12",
                ")"
            ))?;
            let mut ins_iq = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, ?3)"
            ))?;
            let mut ins_mem = tx.prepare_cached(concat!(
                "INSERT OR IGNORE INTO group_article(",
                "grp, epoch, artnum, aid, sflags",
                ") VALUES (?1, ?2, ?3, ?4, ?5)"
            ))?;

            for row in rows {
                let (group_id, epoch) = if let Some(&pair) =
                    group_cache.get(&row.group_name)
                {
                    pair
                } else {
                    let gid = ensure_group_in_tx(
                        &tx,
                        server.get(),
                        &row.group_name,
                        0,
                    )?;
                    let ep: i64 = tx.query_row(
                        "SELECT epoch FROM group_info WHERE id = ?1",
                        [gid],
                        |r| r.get(0),
                    )?;
                    group_cache
                        .insert(row.group_name.clone(), (gid, ep));
                    (gid, ep)
                };

                let existing: Option<(i64, i64, i64)> = sel_msg
                    .query_row((row.mid_h, &row.mid), |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .optional()?;

                let malformed_bit: i64 =
                    if row.refs_malformed { 1 << 3 } else { 0 };
                let clr_remote_absent = !XFLAG_REMOTE_ABSENT;
                let clr_forgotten = !XFLAG_FORGOTTEN;
                let sparse_st = ArticleState::Sparse.as_i64();
                let overview_st = ArticleState::Overview.as_i64();
                let existed = existing.is_some();
                let (aid, post_mem_iq_state) = match existing {
                    Some((id, st, _)) if st == sparse_st => {
                        upg_sparse.execute((
                            overview_st,
                            clr_remote_absent,
                            malformed_bit,
                            row.date,
                            now,
                            row.bytes,
                            row.lines,
                            row.subj_h,
                            &row.subject,
                            &row.author,
                            row.refs.as_deref(),
                            id,
                            sparse_st,
                        ))?;
                        ins_iq.execute((
                            alloc_seq(&mut next_iq),
                            id,
                            1i64,
                        ))?;
                        messages_inserted += 1;
                        (id, None)
                    }
                    Some((id, st, xflags))
                        if st == overview_st
                            && (xflags & XFLAG_FORGOTTEN) != 0 =>
                    {
                        restore_forgotten.execute((
                            clr_forgotten,
                            malformed_bit,
                            row.date,
                            row.bytes,
                            row.lines,
                            row.subj_h,
                            &row.subject,
                            &row.author,
                            row.refs.as_deref(),
                            id,
                            overview_st,
                            XFLAG_FORGOTTEN,
                        ))?;
                        ins_iq.execute((
                            alloc_seq(&mut next_iq),
                            id,
                            1i64,
                        ))?;
                        (id, None)
                    }
                    Some((id, st, _)) => (id, Some(st)),
                    None => {
                        let assigned = next_aid;
                        if u32::try_from(assigned).is_err() {
                            return Err(StoreError::InvalidInput(
                                format!(
                                    "aid {assigned} exceeds u32::MAX"
                                ),
                            ));
                        }
                        next_aid += 1;
                        ins_msg.execute((
                            assigned,
                            row.mid_h,
                            malformed_bit,
                            row.date,
                            now,
                            row.bytes,
                            row.lines,
                            row.subj_h,
                            &row.mid,
                            &row.subject,
                            &row.author,
                            row.refs.as_deref(),
                        ))?;
                        ins_iq.execute((
                            alloc_seq(&mut next_iq),
                            assigned,
                            1i64,
                        ))?;
                        messages_inserted += 1;
                        (assigned, None)
                    }
                };

                let inserted = ins_mem.execute((
                    group_id,
                    epoch,
                    i64::from(row.artnum),
                    aid,
                    row.sflags,
                ))?;
                if inserted > 0 {
                    if let Some(st) = post_mem_iq_state
                        && st >= 1
                    {
                        let op: i64 = if st >= 2 { 2 } else { 1 };
                        ins_iq.execute((
                            alloc_seq(&mut next_iq),
                            aid,
                            op,
                        ))?;
                    }
                    group_articles_inserted += 1;
                    group_added_nums
                        .entry(group_id)
                        .or_insert_with(|| (epoch, Vec::new()))
                        .1
                        .push(row.artnum);
                    if let std::collections::hash_map::Entry::Vacant(
                        entry,
                    ) = group_existing_marks.entry(group_id)
                    {
                        let (_, _, rbm) = load_group_mark_bitmap(
                            &tx,
                            group_id,
                            ArticleMark::Read,
                        )?;
                        let (_, _, tbm) = load_group_mark_bitmap(
                            &tx,
                            group_id,
                            ArticleMark::Ticked,
                        )?;
                        let (_, _, dbm) = load_group_mark_bitmap(
                            &tx,
                            group_id,
                            ArticleMark::Dormant,
                        )?;
                        entry.insert((rbm, tbm, dbm));
                    }
                    let (pre_read, pre_tick, pre_dorm) =
                        group_existing_marks.get(&group_id).map_or(
                            (false, false, false),
                            |(r, t, d)| {
                                (
                                    r.contains(row.artnum),
                                    t.contains(row.artnum),
                                    d.contains(row.artnum),
                                )
                            },
                        );
                    let seen = (row.sflags & 1) != 0;
                    let flagged = (row.sflags & 4) != 0;
                    if seen {
                        group_sflags
                            .entry((group_id, ArticleMark::Read))
                            .or_insert_with(|| (epoch, Vec::new()))
                            .1
                            .push(row.artnum);
                    } else if !pre_read {
                        *group_new_unread
                            .entry(group_id)
                            .or_insert(0) += 1;
                    }
                    if flagged {
                        group_sflags
                            .entry((group_id, ArticleMark::Ticked))
                            .or_insert_with(|| (epoch, Vec::new()))
                            .1
                            .push(row.artnum);
                    }
                    let may_clear_read_all = existed
                        && (u32::try_from(aid).is_ok_and(|id| {
                            read_all_bm.contains(id)
                        }) || affected_aids.contains(&aid));
                    if may_clear_read_all
                        || seen
                        || flagged
                        || pre_read
                        || pre_tick
                        || pre_dorm
                    {
                        affected_aids.insert(aid);
                    }
                }
            }
        }

        // Update sync ranges (OvSynced), user marks (sflags), and
        // group metadata.
        for (&group_id, (epoch, nums)) in &group_added_nums {
            let mut min_n = u32::MAX;
            let mut max_n = 0u32;
            let (_, mut ver, mut ov_bm) = load_sync_range_bitmap(
                &tx,
                group_id,
                SyncRange::OvSynced,
            )?;
            for &n in nums {
                min_n = min_n.min(n);
                max_n = max_n.max(n);
                ov_bm.insert(n);
            }
            ver += 1;
            write_sync_range_bitmap(
                &tx,
                group_id,
                SyncRange::OvSynced,
                *epoch,
                ver,
                &ov_bm,
            )?;

            let add_unread =
                group_new_unread.get(&group_id).copied().unwrap_or(0);
            tx.execute(
                concat!(
                    "UPDATE group_info SET ",
                    "ov_low = CASE WHEN ov_low IS NULL ",
                    "OR ?1 < ov_low THEN ?1 ELSE ov_low END, ",
                    "ov_high = CASE WHEN ?2 > ov_high ",
                    "THEN ?2 ELSE ov_high END, ",
                    "unread = unread + ?3 WHERE id = ?4",
                ),
                (
                    i64::from(min_n),
                    i64::from(max_n),
                    add_unread,
                    group_id,
                ),
            )?;
        }

        for ((group_id, kind), (epoch, nums)) in group_sflags {
            let (_, mut ver, mut bm) =
                load_group_mark_bitmap(&tx, group_id, kind)?;
            for n in nums {
                bm.insert(n);
            }
            ver += 1;
            write_group_mark_bitmap(
                &tx, group_id, kind, epoch, ver, &bm,
            )?;
        }

        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected_aids,
        )?;
        tx.commit()?;
        self.next_index_seq = next_iq;
        self.apply_pending_global_marks(pending);

        Ok(ImportBatchResult {
            rows_processed: rows.len(),
            messages_inserted,
            group_articles_inserted,
        })
    }

    fn apply_marks(
        &mut self,
        group: GroupId,
        nums: &[u32],
        op: MarkOp,
    ) -> Result<MarkUpdateResult, StoreError> {
        let tx = self.conn.transaction()?;
        let (res, affected_aids) =
            apply_marks_in_tx(&tx, group, nums, op)?;
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected_aids,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(res)
    }

    fn apply_mark_batch(
        &mut self,
        group: GroupId,
        aids: &[u32],
        action: MarkAction,
    ) -> Result<MarkBatchResult, StoreError> {
        let tx = self.conn.transaction()?;
        let (server_id, server_kind, epoch, old_unread): (
            i64,
            String,
            i64,
            i64,
        ) = tx
            .query_row(
                concat!(
                    "SELECT g.server, s.kind, g.epoch, g.unread ",
                    "FROM group_info g JOIN server s ",
                    "ON s.id = g.server WHERE g.id = ?1"
                ),
                [group.get()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        if aids.is_empty() {
            return Ok(MarkBatchResult {
                group_id: group.get(),
                unread: old_unread,
                version: 0,
                affected_aids: Vec::new(),
                xref: Vec::new(),
                xref_aids: Vec::new(),
            });
        }

        let mut unique_sorted: Vec<u32> = aids.to_vec();
        unique_sorted.sort_unstable();
        unique_sorted.dedup();

        let (set_kinds, clear_kinds) = action.transitions();
        let read_effect = action.read_effect();
        let propagates_read =
            MarksPropagation::for_server_kind(&server_kind)
                .propagates_read_across_groups();
        let needs_all_memberships = action.affects_global_marks()
            || (propagates_read && read_effect.is_some());

        let mut primary_aid_to_num: HashMap<u32, u32> =
            HashMap::with_capacity(unique_sorted.len());
        let mut memberships_by_aid: HashMap<u32, Vec<(i64, u32)>> =
            if needs_all_memberships {
                HashMap::with_capacity(unique_sorted.len())
            } else {
                HashMap::new()
            };
        struct SiblingXrefGroup {
            epoch: i64,
            old_unread: i64,
            pairs: Vec<(u32, u32)>,
        }
        let mut sib_groups: HashMap<i64, SiblingXrefGroup> =
            HashMap::new();

        const CHUNK_SIZE: usize = 500;
        for chunk in unique_sorted.chunks(CHUNK_SIZE) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            if needs_all_memberships {
                let sql = format!(
                    concat!(
                        "SELECT m.aid, m.grp, f.epoch, m.artnum, ",
                        "f.server, f.unread ",
                        "FROM group_article m ",
                        "JOIN group_info f ",
                        "ON f.id = m.grp AND f.epoch = m.epoch ",
                        "WHERE m.aid IN ({})"
                    ),
                    placeholders
                );
                let mut stmt = tx.prepare(&sql)?;
                let params: Vec<rusqlite::types::Value> = chunk
                    .iter()
                    .map(|&a| {
                        rusqlite::types::Value::Integer(i64::from(a))
                    })
                    .collect();
                let rows = stmt.query_map(
                    rusqlite::params_from_iter(params),
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, i64>(3)?,
                            r.get::<_, i64>(4)?,
                            r.get::<_, i64>(5)?,
                        ))
                    },
                )?;
                for row in rows {
                    let (aid_i, grp_i, ep_i, num_i, srv_i, unr_i) =
                        row?;
                    let (Ok(aid_u32), Ok(num_u32)) =
                        (u32::try_from(aid_i), u32::try_from(num_i))
                    else {
                        continue;
                    };
                    memberships_by_aid
                        .entry(aid_u32)
                        .or_default()
                        .push((grp_i, num_u32));
                    if grp_i == group.get() && ep_i == epoch {
                        primary_aid_to_num.insert(aid_u32, num_u32);
                    } else if propagates_read
                        && read_effect.is_some()
                        && srv_i == server_id
                    {
                        sib_groups
                            .entry(grp_i)
                            .or_insert_with(|| SiblingXrefGroup {
                                epoch: ep_i,
                                old_unread: unr_i,
                                pairs: Vec::new(),
                            })
                            .pairs
                            .push((num_u32, aid_u32));
                    }
                }
            } else {
                let sql = format!(
                    concat!(
                        "SELECT aid, artnum FROM group_article ",
                        "WHERE grp = ?1 AND epoch = ?2 ",
                        "AND aid IN ({})"
                    ),
                    placeholders
                );
                let mut stmt = tx.prepare(&sql)?;
                let mut params: Vec<rusqlite::types::Value> =
                    Vec::with_capacity(chunk.len() + 2);
                params.push(rusqlite::types::Value::Integer(
                    group.get(),
                ));
                params.push(rusqlite::types::Value::Integer(epoch));
                for &a in chunk {
                    params.push(rusqlite::types::Value::Integer(
                        i64::from(a),
                    ));
                }
                let rows = stmt.query_map(
                    rusqlite::params_from_iter(params),
                    |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                    },
                )?;
                for row in rows {
                    let (aid_i, num_i) = row?;
                    if let (Ok(aid_u32), Ok(num_u32)) =
                        (u32::try_from(aid_i), u32::try_from(num_i))
                    {
                        primary_aid_to_num.insert(aid_u32, num_u32);
                    }
                }
            }
        }

        if primary_aid_to_num.is_empty() {
            return Ok(MarkBatchResult {
                group_id: group.get(),
                unread: old_unread,
                version: 0,
                affected_aids: Vec::new(),
                xref: Vec::new(),
                xref_aids: Vec::new(),
            });
        }

        let mut seen_aid =
            HashSet::with_capacity(primary_aid_to_num.len());
        let mut affected_aids =
            Vec::with_capacity(primary_aid_to_num.len());
        let mut primary_nums =
            Vec::with_capacity(primary_aid_to_num.len());
        for &aid in aids {
            if seen_aid.insert(aid)
                && let Some(&num) = primary_aid_to_num.get(&aid)
            {
                affected_aids.push(aid);
                primary_nums.push(num);
            }
        }
        primary_nums.sort_unstable();
        primary_nums.dedup();

        // Update every touched `ArticleMark` bitmap for the primary
        // group in one transaction, tracking exact unread delta.
        let mut last_ver = 0i64;
        let mut new_unread = old_unread;
        for &kind in set_kinds {
            let (_, mut ver, mut bm) =
                load_group_mark_bitmap(&tx, group.get(), kind)?;
            if kind == ArticleMark::Read {
                let mut newly_read = 0i64;
                for &n in &primary_nums {
                    if bm.insert(n) {
                        newly_read += 1;
                    }
                }
                new_unread = old_unread.saturating_sub(newly_read);
                if newly_read > 0 {
                    ver += 1;
                    write_group_mark_bitmap(
                        &tx,
                        group.get(),
                        kind,
                        epoch,
                        ver,
                        &bm,
                    )?;
                }
            } else {
                let before = bm.len();
                insert_runs(&mut bm, &primary_nums);
                if bm.len() != before {
                    ver += 1;
                    write_group_mark_bitmap(
                        &tx,
                        group.get(),
                        kind,
                        epoch,
                        ver,
                        &bm,
                    )?;
                }
            }
            last_ver = last_ver.max(ver);
        }
        for &kind in clear_kinds {
            let (_, mut ver, mut bm) =
                load_group_mark_bitmap(&tx, group.get(), kind)?;
            if bm.is_empty() {
                continue;
            }
            if kind == ArticleMark::Read {
                let mut newly_unread = 0i64;
                for &n in &primary_nums {
                    if bm.remove(n) {
                        newly_unread += 1;
                    }
                }
                new_unread = old_unread.saturating_add(newly_unread);
                if newly_unread > 0 {
                    ver += 1;
                    write_group_mark_bitmap(
                        &tx,
                        group.get(),
                        kind,
                        epoch,
                        ver,
                        &bm,
                    )?;
                }
            } else {
                let before = bm.len();
                remove_runs(&mut bm, &primary_nums);
                if bm.len() != before {
                    ver += 1;
                    write_group_mark_bitmap(
                        &tx,
                        group.get(),
                        kind,
                        epoch,
                        ver,
                        &bm,
                    )?;
                }
            }
            last_ver = last_ver.max(ver);
        }
        if new_unread != old_unread {
            tx.execute(
                "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                (new_unread, group.get()),
            )?;
        }

        // Propagate NNTP Xref Read/Unread across sibling groups on
        // the same server.
        let mut xref: Vec<(i64, i64)> = Vec::new();
        let mut xref_aids: Vec<(i64, Vec<u32>)> = Vec::new();
        if let Some(set_read) = read_effect
            && propagates_read
            && !sib_groups.is_empty()
        {
            let mut sib_ids: Vec<i64> =
                sib_groups.keys().copied().collect();
            sib_ids.sort_unstable();
            for sgrp in sib_ids {
                let Some(SiblingXrefGroup {
                    epoch: sepoch,
                    old_unread: sold_unread,
                    pairs,
                }) = sib_groups.remove(&sgrp)
                else {
                    continue;
                };
                let mut snums: Vec<u32> = Vec::new();
                let mut saids: Vec<u32> = Vec::new();
                for (sn, sa) in pairs {
                    if primary_aid_to_num.contains_key(&sa) {
                        snums.push(sn);
                        saids.push(sa);
                    }
                }
                if snums.is_empty() {
                    continue;
                }
                snums.sort_unstable();
                snums.dedup();
                saids.sort_unstable();
                saids.dedup();
                let (_, mut sver, mut sbm) = load_group_mark_bitmap(
                    &tx,
                    sgrp,
                    ArticleMark::Read,
                )?;
                let mut delta = 0i64;
                for &sn in &snums {
                    if set_read {
                        if sbm.insert(sn) {
                            delta -= 1;
                        }
                    } else if sbm.remove(sn) {
                        delta += 1;
                    }
                }
                let snew_unread = sold_unread.saturating_add(delta);
                if delta != 0 {
                    sver += 1;
                    write_group_mark_bitmap(
                        &tx,
                        sgrp,
                        ArticleMark::Read,
                        sepoch,
                        sver,
                        &sbm,
                    )?;
                    tx.execute(
                        concat!(
                            "UPDATE group_info SET unread = ?1 ",
                            "WHERE id = ?2"
                        ),
                        (snew_unread, sgrp),
                    )?;
                }
                xref.push((sgrp, snew_unread));
                xref_aids.push((sgrp, saids));
            }
        }

        // Recompute `global_marks` (`ReadAll`, `TickedAny`,
        // `DormantAny`) purely in RAM from `memberships_by_aid` and
        // `load_all_agg_group_marks` (0 per-aid SQL queries).
        let pending = if action.affects_global_marks() {
            let group_marks = load_all_agg_group_marks(&tx)?;
            let mut set_bms: [RoaringBitmap; 4] = Default::default();
            let mut clear_bms: [RoaringBitmap; 4] =
                Default::default();

            let mut sorted_aids: Vec<u32> =
                primary_aid_to_num.keys().copied().collect();
            sorted_aids.sort_unstable();

            for aid_u32 in sorted_aids {
                let Some(mems) = memberships_by_aid.get(&aid_u32)
                else {
                    continue;
                };
                let mut all_read = true;
                let mut ticked_any = false;
                let mut dormant_any = false;
                for &(grp_i, num_u32) in mems {
                    if all_read
                        && !group_marks
                            .get(&(grp_i, ArticleMark::Read))
                            .is_some_and(|bm| bm.contains(num_u32))
                    {
                        all_read = false;
                    }
                    if !ticked_any
                        && group_marks
                            .get(&(grp_i, ArticleMark::Ticked))
                            .is_some_and(|bm| bm.contains(num_u32))
                    {
                        ticked_any = true;
                    }
                    if !dormant_any
                        && group_marks
                            .get(&(grp_i, ArticleMark::Dormant))
                            .is_some_and(|bm| bm.contains(num_u32))
                    {
                        dormant_any = true;
                    }
                }
                let desired = [
                    (GlobalMarkKind::ReadAll, all_read),
                    (GlobalMarkKind::TickedAny, ticked_any),
                    (GlobalMarkKind::DormantAny, dormant_any),
                ];
                for (kind, want) in desired {
                    let cur = self
                        .global_marks
                        .bitmap(kind)
                        .contains(aid_u32);
                    if want != cur {
                        if want {
                            set_bms[kind as usize].insert(aid_u32);
                        } else {
                            clear_bms[kind as usize].insert(aid_u32);
                        }
                    }
                }
            }

            persist_bitmap_global_marks_in_tx(
                &tx,
                &self.global_marks,
                set_bms,
                clear_bms,
            )?
        } else {
            BulkGlobalUpdate::Journal(Vec::new())
        };

        tx.commit()?;
        match pending {
            BulkGlobalUpdate::Journal(j) => {
                self.apply_pending_global_marks(j);
            }
            BulkGlobalUpdate::Snapshot(gm) => {
                self.global_marks = gm;
                self.journal_bytes = 0;
            }
        }

        Ok(MarkBatchResult {
            group_id: group.get(),
            unread: new_unread,
            version: last_ver,
            affected_aids,
            xref,
            xref_aids,
        })
    }

    fn mark_article_selected(
        &mut self,
        group: GroupId,
        aid: u32,
    ) -> Result<SelectArticleResult, StoreError> {
        let tx = self.conn.transaction()?;
        let (server_id, server_kind, epoch, old_unread): (
            i64,
            String,
            i64,
            i64,
        ) = tx
            .query_row(
                concat!(
                    "SELECT g.server, s.kind, g.epoch, g.unread ",
                    "FROM group_info g JOIN server s ",
                    "ON s.id = g.server WHERE g.id = ?1"
                ),
                [group.get()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let artnum_opt: Option<i64> = tx
            .query_row(
                concat!(
                    "SELECT artnum FROM group_article ",
                    "WHERE grp = ?1 AND epoch = ?2 AND aid = ?3"
                ),
                (group.get(), epoch, i64::from(aid)),
                |r| r.get(0),
            )
            .optional()?;
        let Some(num_u32) =
            artnum_opt.and_then(|n| u32::try_from(n).ok())
        else {
            return Ok(SelectArticleResult {
                group_id: group.get(),
                unread: old_unread,
                marked_read: false,
                unread_changed: false,
                xref: Vec::new(),
                xref_aids: Vec::new(),
            });
        };

        // Always record `Seen` when an article is displayed.
        let (_, mut seen_ver, mut seen_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Seen,
        )?;
        if seen_bm.insert(num_u32) {
            seen_ver += 1;
            write_group_mark_bitmap(
                &tx,
                group.get(),
                ArticleMark::Seen,
                epoch,
                seen_ver,
                &seen_bm,
            )?;
        }

        // Preserve protected primary marks (ticked, dormant,
        // expirable, killed) matching classic newsreader selection.
        let mut protected = false;
        for kind in [
            ArticleMark::Ticked,
            ArticleMark::Dormant,
            ArticleMark::Expirable,
            ArticleMark::Killed,
        ] {
            let (_, _, bm) =
                load_group_mark_bitmap(&tx, group.get(), kind)?;
            if bm.contains(num_u32) {
                protected = true;
                break;
            }
        }
        if protected {
            tx.commit()?;
            return Ok(SelectArticleResult {
                group_id: group.get(),
                unread: old_unread,
                marked_read: false,
                unread_changed: false,
                xref: Vec::new(),
                xref_aids: Vec::new(),
            });
        }

        let (_, mut read_ver, mut read_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Read,
        )?;
        let newly_read = read_bm.insert(num_u32);
        let new_unread = if newly_read {
            read_ver += 1;
            write_group_mark_bitmap(
                &tx,
                group.get(),
                ArticleMark::Read,
                epoch,
                read_ver,
                &read_bm,
            )?;
            let nu = old_unread.saturating_sub(1);
            tx.execute(
                "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                (nu, group.get()),
            )?;
            nu
        } else {
            old_unread
        };

        // Collect all active memberships of `aid` for NNTP Xref
        // propagation and `global_marks[ReadAll]` recomputation.
        let mut memberships: Vec<(i64, u32)> = Vec::new();
        let mut sibs: Vec<(i64, i64, i64, u32)> = Vec::new();
        {
            let mut stmt = tx.prepare_cached(concat!(
                "SELECT m.grp, f.epoch, m.artnum, f.server, ",
                "f.unread FROM group_article m ",
                "JOIN group_info f ",
                "ON f.id = m.grp AND f.epoch = m.epoch ",
                "WHERE m.aid = ?1 ORDER BY m.grp ASC"
            ))?;
            let rows = stmt.query_map([i64::from(aid)], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?;
            for row in rows {
                let (grp_i, ep_i, num_i, srv_i, unr_i) = row?;
                let Ok(sn) = u32::try_from(num_i) else {
                    continue;
                };
                memberships.push((grp_i, sn));
                if grp_i != group.get()
                    && MarksPropagation::for_server_kind(&server_kind)
                        .propagates_read_across_groups()
                    && srv_i == server_id
                {
                    sibs.push((grp_i, ep_i, unr_i, sn));
                }
            }
        }

        let mut xref: Vec<(i64, i64)> = Vec::new();
        let mut xref_aids: Vec<(i64, Vec<u32>)> = Vec::new();
        for (sgrp, sepoch, sold_unread, sn) in sibs {
            let (_, mut sver, mut sbm) =
                load_group_mark_bitmap(&tx, sgrp, ArticleMark::Read)?;
            let mut snew_unread = sold_unread;
            if sbm.insert(sn) {
                sver += 1;
                snew_unread = sold_unread.saturating_sub(1);
                write_group_mark_bitmap(
                    &tx,
                    sgrp,
                    ArticleMark::Read,
                    sepoch,
                    sver,
                    &sbm,
                )?;
                tx.execute(
                    "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                    (snew_unread, sgrp),
                )?;
            }
            xref.push((sgrp, snew_unread));
            xref_aids.push((sgrp, vec![aid]));
        }

        let mut all_read = !memberships.is_empty();
        for &(grp_i, sn) in &memberships {
            let (_, _, bm) = load_group_mark_bitmap(
                &tx,
                grp_i,
                ArticleMark::Read,
            )?;
            if !bm.contains(sn) {
                all_read = false;
                break;
            }
        }
        let mut set_bms: [RoaringBitmap; 4] = Default::default();
        let mut clear_bms: [RoaringBitmap; 4] = Default::default();
        let cur_all = self
            .global_marks
            .bitmap(GlobalMarkKind::ReadAll)
            .contains(aid);
        let pending = if all_read != cur_all {
            if all_read {
                set_bms[GlobalMarkKind::ReadAll as usize].insert(aid);
            } else {
                clear_bms[GlobalMarkKind::ReadAll as usize]
                    .insert(aid);
            }
            persist_bitmap_global_marks_in_tx(
                &tx,
                &self.global_marks,
                set_bms,
                clear_bms,
            )?
        } else {
            BulkGlobalUpdate::Journal(Vec::new())
        };

        tx.commit()?;
        match pending {
            BulkGlobalUpdate::Journal(j) => {
                self.apply_pending_global_marks(j);
            }
            BulkGlobalUpdate::Snapshot(gm) => {
                self.global_marks = gm;
                self.journal_bytes = 0;
            }
        }

        let unread_changed =
            new_unread != old_unread || !xref.is_empty();
        Ok(SelectArticleResult {
            group_id: group.get(),
            unread: new_unread,
            marked_read: true,
            unread_changed,
            xref,
            xref_aids,
        })
    }

    fn merge_seen_bitmap(
        &mut self,
        group: GroupId,
        seen: &RoaringBitmap,
    ) -> Result<u64, StoreError> {
        if seen.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;
        let (_, version, mut bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Seen,
        )?;
        let before = bm.len();
        bm |= seen;
        let added = bm.len().saturating_sub(before);
        if added > 0 {
            write_group_mark_bitmap(
                &tx,
                group.get(),
                ArticleMark::Seen,
                epoch,
                version + 1,
                &bm,
            )?;
            tx.commit()?;
        }
        Ok(added)
    }

    fn catchup_group(
        &mut self,
        group: GroupId,
        all: bool,
    ) -> Result<MarkUpdateResult, StoreError> {
        let tx = self.conn.transaction()?;
        let (server_id, server_kind, epoch): (i64, String, i64) = tx
            .query_row(
                concat!(
                    "SELECT g.server, s.kind, g.epoch ",
                    "FROM group_info g JOIN server s ",
                    "ON s.id = g.server WHERE g.id = ?1"
                ),
                [group.get()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let (_, mut read_ver, mut read_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Read,
        )?;
        let (_, mut tick_ver, mut tick_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Ticked,
        )?;
        let (_, mut dorm_ver, mut dorm_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Dormant,
        )?;

        let mut read_acc = RunAccumulator::new();
        let mut read_aid_acc = RunAccumulator::new();
        let mut unticked_aids: Vec<u32> = Vec::new();
        let mut undormant_aids: Vec<u32> = Vec::new();
        let mut new_unread: i64 = 0;
        let mut affected_nums: usize = 0;
        let read_empty = read_bm.is_empty();
        let tick_empty = tick_bm.is_empty();
        let dorm_empty = dorm_bm.is_empty();

        {
            let mut stmt = tx.prepare_cached(concat!(
                "SELECT artnum, aid FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2"
            ))?;
            let mut rows = stmt.query((group.get(), epoch))?;
            while let Some(row) = rows.next()? {
                let num_i64: i64 = row.get(0)?;
                let aid_i64: i64 = row.get(1)?;
                let Ok(n) = u32::try_from(num_i64) else {
                    continue;
                };
                let aid_u32 = u32::try_from(aid_i64).ok();
                let already_read = !read_empty && read_bm.contains(n);
                if all {
                    if !already_read {
                        read_acc.push(&mut read_bm, n);
                        affected_nums += 1;
                        if let Some(a) = aid_u32 {
                            read_aid_acc.push_only(a);
                        }
                    }
                    if !tick_empty
                        && tick_bm.remove(n)
                        && let Some(a) = aid_u32
                    {
                        unticked_aids.push(a);
                    }
                    if !dorm_empty
                        && dorm_bm.remove(n)
                        && let Some(a) = aid_u32
                    {
                        undormant_aids.push(a);
                    }
                } else {
                    let keep_unread = (!tick_empty
                        && tick_bm.contains(n))
                        || (!dorm_empty && dorm_bm.contains(n));
                    if keep_unread {
                        if !already_read {
                            new_unread += 1;
                        }
                    } else if !already_read {
                        read_acc.push(&mut read_bm, n);
                        affected_nums += 1;
                        if let Some(a) = aid_u32 {
                            read_aid_acc.push_only(a);
                        }
                    }
                }
            }
        }
        read_acc.finish(&mut read_bm);
        let read_aid_bm = read_aid_acc.into_bitmap();

        if !unticked_aids.is_empty() {
            tick_ver += 1;
            write_group_mark_bitmap(
                &tx,
                group.get(),
                ArticleMark::Ticked,
                epoch,
                tick_ver,
                &tick_bm,
            )?;
        }
        if !undormant_aids.is_empty() {
            dorm_ver += 1;
            write_group_mark_bitmap(
                &tx,
                group.get(),
                ArticleMark::Dormant,
                epoch,
                dorm_ver,
                &dorm_bm,
            )?;
        }
        read_ver += 1;
        write_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Read,
            epoch,
            read_ver,
            &read_bm,
        )?;
        tx.execute(
            "UPDATE group_info SET unread = ?1 WHERE id = ?2",
            (new_unread, group.get()),
        )?;

        let any_changed = !read_aid_bm.is_empty()
            || !unticked_aids.is_empty()
            || !undormant_aids.is_empty();

        let mut xref: Vec<(i64, i64)> = Vec::new();
        let pending = if any_changed {
            let mut crossposted: HashSet<i64> = HashSet::new();
            let has_other_groups: bool = tx.query_row(
                concat!(
                    "SELECT EXISTS(SELECT 1 FROM group_article ",
                    "WHERE grp <> ?1 LIMIT 1)"
                ),
                [group.get()],
                |r| r.get(0),
            )?;
            if has_other_groups {
                let mut sib_nums: HashMap<i64, (i64, Vec<u32>)> =
                    HashMap::new();
                {
                    let mut sib_stmt = tx.prepare(concat!(
                        "SELECT m1.aid, m2.grp, f2.epoch, ",
                        "f2.server, m2.artnum ",
                        "FROM group_article m1 ",
                        "JOIN group_article m2 ",
                        "  ON m2.aid = m1.aid AND m2.grp <> m1.grp ",
                        "JOIN group_info f2 ON f2.id = m2.grp ",
                        "  AND f2.epoch = m2.epoch ",
                        "WHERE m1.grp = ?1 AND m1.epoch = ?2"
                    ))?;
                    let rows = sib_stmt.query_map(
                        (group.get(), epoch),
                        |r| {
                            Ok((
                                r.get::<_, i64>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, i64>(2)?,
                                r.get::<_, i64>(3)?,
                                r.get::<_, i64>(4)?,
                            ))
                        },
                    )?;
                    for row in rows {
                        let (aid, sgrp, sepoch, ssrv, snum) = row?;
                        crossposted.insert(aid);
                        if MarksPropagation::for_server_kind(
                            &server_kind,
                        )
                        .propagates_read_across_groups()
                            && ssrv == server_id
                            && let (Ok(aid_u32), Ok(sn)) = (
                                u32::try_from(aid),
                                u32::try_from(snum),
                            )
                            && read_aid_bm.contains(aid_u32)
                        {
                            sib_nums
                                .entry(sgrp)
                                .or_insert_with(|| {
                                    (sepoch, Vec::new())
                                })
                                .1
                                .push(sn);
                        }
                    }
                }
                for (sgrp, (sepoch, snums)) in sib_nums {
                    let (_, mut sver, mut sbm) =
                        load_group_mark_bitmap(
                            &tx,
                            sgrp,
                            ArticleMark::Read,
                        )?;
                    for sn in snums {
                        sbm.insert(sn);
                    }
                    sver += 1;
                    write_group_mark_bitmap(
                        &tx,
                        sgrp,
                        ArticleMark::Read,
                        sepoch,
                        sver,
                        &sbm,
                    )?;
                    let sib_unread = compute_group_unread(
                        &tx, sgrp, sepoch, &sbm,
                    )?;
                    tx.execute(
                        concat!(
                            "UPDATE group_info SET unread = ?1 ",
                            "WHERE id = ?2"
                        ),
                        (sib_unread, sgrp),
                    )?;
                    xref.push((sgrp, sib_unread));
                }
            }

            let mut set_bms: [RoaringBitmap; 4] = Default::default();
            let mut clear_bms: [RoaringBitmap; 4] =
                Default::default();
            let mut cross_recalc: HashSet<i64> = HashSet::new();

            if crossposted.is_empty() {
                let diff = &read_aid_bm
                    - self
                        .global_marks
                        .bitmap(GlobalMarkKind::ReadAll);
                set_bms[GlobalMarkKind::ReadAll as usize] = diff;
            } else {
                let mut non_cross = read_aid_bm;
                for &aid in &crossposted {
                    if let Ok(aid_u32) = u32::try_from(aid)
                        && non_cross.remove(aid_u32)
                    {
                        cross_recalc.insert(aid);
                    }
                }
                let diff = &non_cross
                    - self
                        .global_marks
                        .bitmap(GlobalMarkKind::ReadAll);
                set_bms[GlobalMarkKind::ReadAll as usize] = diff;
            }

            for aid in unticked_aids {
                if !crossposted.is_empty()
                    && crossposted.contains(&i64::from(aid))
                {
                    cross_recalc.insert(i64::from(aid));
                } else if self
                    .global_marks
                    .bitmap(GlobalMarkKind::TickedAny)
                    .contains(aid)
                {
                    clear_bms[GlobalMarkKind::TickedAny as usize]
                        .insert(aid);
                }
            }
            for aid in undormant_aids {
                if !crossposted.is_empty()
                    && crossposted.contains(&i64::from(aid))
                {
                    cross_recalc.insert(i64::from(aid));
                } else if self
                    .global_marks
                    .bitmap(GlobalMarkKind::DormantAny)
                    .contains(aid)
                {
                    clear_bms[GlobalMarkKind::DormantAny as usize]
                        .insert(aid);
                }
            }

            if !cross_recalc.is_empty() {
                let group_marks = load_all_agg_group_marks(&tx)?;
                let mut sorted: Vec<i64> =
                    cross_recalc.into_iter().collect();
                sorted.sort_unstable();
                for aid in sorted {
                    let Ok(aid_u32) = u32::try_from(aid) else {
                        continue;
                    };
                    let (r, t, d, p) = compute_aid_global_state(
                        &tx,
                        aid,
                        &group_marks,
                    )?;
                    let desired = [r, t, d, p];
                    for kind in GlobalMarkKind::ALL {
                        let idx = kind as usize;
                        let cur = self
                            .global_marks
                            .bitmap(kind)
                            .contains(aid_u32);
                        if desired[idx] != cur {
                            if desired[idx] {
                                set_bms[idx].insert(aid_u32);
                            } else {
                                clear_bms[idx].insert(aid_u32);
                            }
                        }
                    }
                }
            }

            persist_bitmap_global_marks_in_tx(
                &tx,
                &self.global_marks,
                set_bms,
                clear_bms,
            )?
        } else {
            BulkGlobalUpdate::Journal(Vec::new())
        };

        tx.commit()?;
        match pending {
            BulkGlobalUpdate::Journal(j) => {
                self.apply_pending_global_marks(j);
            }
            BulkGlobalUpdate::Snapshot(gm) => {
                self.global_marks = gm;
                self.journal_bytes = 0;
            }
        }
        Ok(MarkUpdateResult {
            group_id: group.get(),
            version: read_ver,
            unread: new_unread,
            affected_nums,
            xref,
        })
    }

    fn clear_group_data(
        &mut self,
        group: GroupId,
    ) -> Result<MarkUpdateResult, StoreError> {
        let tx = self.conn.transaction()?;
        let epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let (_, read_ver, read_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Read,
        )?;
        let (_, _, tick_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Ticked,
        )?;
        let (_, _, dorm_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Dormant,
        )?;

        let mut unread_aids: Vec<u32> = Vec::new();
        let mut untick_aids: Vec<u32> = Vec::new();
        let mut undorm_aids: Vec<u32> = Vec::new();
        let mut total_count: i64 = 0;

        {
            let mut stmt = tx.prepare(concat!(
                "SELECT artnum, aid FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2 ORDER BY artnum"
            ))?;
            let rows = stmt.query_map((group.get(), epoch), |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (num_i64, aid_i64) = row?;
                total_count += 1;
                let (Ok(n), Ok(aid_u32)) =
                    (u32::try_from(num_i64), u32::try_from(aid_i64))
                else {
                    continue;
                };
                if read_bm.contains(n) {
                    unread_aids.push(aid_u32);
                }
                if tick_bm.contains(n) {
                    untick_aids.push(aid_u32);
                }
                if dorm_bm.contains(n) {
                    undorm_aids.push(aid_u32);
                }
            }
        }

        // Clear all user marks (ArticleMark 0..=9) for this group's
        // active epoch while leaving `sync_range` untouched.
        tx.execute(
            "DELETE FROM mark WHERE grp = ?1 AND epoch = ?2",
            (group.get(), epoch),
        )?;
        tx.execute(
            "UPDATE group_info SET unread = ?1 WHERE id = ?2",
            (total_count, group.get()),
        )?;

        let affected_nums = unread_aids
            .len()
            .max(untick_aids.len())
            .max(undorm_aids.len());
        let any_changed = !unread_aids.is_empty()
            || !untick_aids.is_empty()
            || !undorm_aids.is_empty();

        let pending = if any_changed {
            let mut crossposted: HashSet<i64> = HashSet::new();
            let has_other_groups: bool = tx.query_row(
                concat!(
                    "SELECT EXISTS(SELECT 1 FROM group_article ",
                    "WHERE grp <> ?1 LIMIT 1)"
                ),
                [group.get()],
                |r| r.get(0),
            )?;
            if has_other_groups {
                let mut sib_stmt = tx.prepare(concat!(
                    "SELECT DISTINCT m1.aid ",
                    "FROM group_article m1 ",
                    "JOIN group_article m2 ",
                    "  ON m2.aid = m1.aid AND m2.grp <> m1.grp ",
                    "JOIN group_info f2 ",
                    "  ON f2.id = m2.grp AND f2.epoch = m2.epoch ",
                    "WHERE m1.grp = ?1 AND m1.epoch = ?2"
                ))?;
                let rows = sib_stmt
                    .query_map((group.get(), epoch), |r| {
                        r.get::<_, i64>(0)
                    })?;
                for row in rows {
                    crossposted.insert(row?);
                }
            }

            let mut sets: [Vec<u32>; 4] = Default::default();
            let mut clears: [Vec<u32>; 4] = Default::default();
            let mut cross_recalc: HashSet<i64> = HashSet::new();

            for aid in unread_aids {
                if crossposted.contains(&i64::from(aid)) {
                    cross_recalc.insert(i64::from(aid));
                } else if self
                    .global_marks
                    .bitmap(GlobalMarkKind::ReadAll)
                    .contains(aid)
                {
                    clears[GlobalMarkKind::ReadAll as usize]
                        .push(aid);
                }
            }
            for aid in untick_aids {
                if crossposted.contains(&i64::from(aid)) {
                    cross_recalc.insert(i64::from(aid));
                } else if self
                    .global_marks
                    .bitmap(GlobalMarkKind::TickedAny)
                    .contains(aid)
                {
                    clears[GlobalMarkKind::TickedAny as usize]
                        .push(aid);
                }
            }
            for aid in undorm_aids {
                if crossposted.contains(&i64::from(aid)) {
                    cross_recalc.insert(i64::from(aid));
                } else if self
                    .global_marks
                    .bitmap(GlobalMarkKind::DormantAny)
                    .contains(aid)
                {
                    clears[GlobalMarkKind::DormantAny as usize]
                        .push(aid);
                }
            }

            if !cross_recalc.is_empty() {
                let group_marks = load_all_agg_group_marks(&tx)?;
                let mut sorted: Vec<i64> =
                    cross_recalc.into_iter().collect();
                sorted.sort_unstable();
                for aid in sorted {
                    let Ok(aid_u32) = u32::try_from(aid) else {
                        continue;
                    };
                    let (r, t, d, p) = compute_aid_global_state(
                        &tx,
                        aid,
                        &group_marks,
                    )?;
                    let desired = [r, t, d, p];
                    for kind in GlobalMarkKind::ALL {
                        let idx = kind as usize;
                        let cur = self
                            .global_marks
                            .bitmap(kind)
                            .contains(aid_u32);
                        if desired[idx] != cur {
                            if desired[idx] {
                                sets[idx].push(aid_u32);
                            } else {
                                clears[idx].push(aid_u32);
                            }
                        }
                    }
                }
            }

            persist_bulk_global_marks_in_tx(
                &tx,
                &self.global_marks,
                sets,
                clears,
            )?
        } else {
            BulkGlobalUpdate::Journal(Vec::new())
        };

        tx.commit()?;
        match pending {
            BulkGlobalUpdate::Journal(j) => {
                self.apply_pending_global_marks(j);
            }
            BulkGlobalUpdate::Snapshot(gm) => {
                self.global_marks = gm;
                self.journal_bytes = 0;
            }
        }
        Ok(MarkUpdateResult {
            group_id: group.get(),
            version: read_ver + 1,
            unread: total_count,
            affected_nums,
            xref: Vec::new(),
        })
    }

    fn mark_thread(
        &mut self,
        group: GroupId,
        root: Aid,
        op: MarkOp,
    ) -> Result<MarkUpdateResult, StoreError> {
        let tx = self.conn.transaction()?;
        let epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let node_info: Option<(Option<i64>, Option<i64>)> = tx
            .query_row(
                "SELECT parent, root FROM article WHERE id = ?1",
                [root.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((node_parent, node_root)) = node_info else {
            return Err(StoreError::NotFound(format!(
                "article {}",
                root.get()
            )));
        };

        let thread_root = node_root.unwrap_or(root.get());
        let nums: Vec<u32> = if node_parent.is_none()
            || thread_root == root.get()
        {
            let mut stmt = tx.prepare(concat!(
                "SELECT ga.artnum FROM group_article ga ",
                "JOIN article a ON a.id = ga.aid ",
                "WHERE ga.grp = ?1 AND ga.epoch = ?2 ",
                "AND (a.root = ?3 OR a.id = ?3) ",
                "ORDER BY ga.artnum"
            ))?;
            let rows = stmt.query_map(
                (group.get(), epoch, thread_root),
                |r| r.get::<_, i64>(0),
            )?;
            let mut out = Vec::new();
            for r in rows {
                if let Ok(n) = u32::try_from(r?) {
                    out.push(n);
                }
            }
            out
        } else {
            // Subthread rooted at an interior node: collect all
            // descendants within `thread_root` via parent links.
            let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
            {
                let mut stmt = tx.prepare(concat!(
                    "SELECT id, parent FROM article ",
                    "WHERE root = ?1 AND parent IS NOT NULL"
                ))?;
                let rows = stmt.query_map([thread_root], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })?;
                for r in rows {
                    let (id, par) = r?;
                    children.entry(par).or_default().push(id);
                }
            }
            let mut sub_aids = HashSet::new();
            let mut stack = vec![root.get()];
            while let Some(cur) = stack.pop() {
                if sub_aids.insert(cur)
                    && let Some(ch) = children.get(&cur)
                {
                    stack.extend(ch.iter().copied());
                }
            }
            let mut stmt = tx.prepare(concat!(
                "SELECT ga.artnum, ga.aid FROM group_article ga ",
                "JOIN article a ON a.id = ga.aid ",
                "WHERE ga.grp = ?1 AND ga.epoch = ?2 ",
                "AND a.root = ?3 ORDER BY ga.artnum"
            ))?;
            let rows = stmt.query_map(
                (group.get(), epoch, thread_root),
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )?;
            let mut out = Vec::new();
            for r in rows {
                let (num, aid) = r?;
                if sub_aids.contains(&aid)
                    && let Ok(n) = u32::try_from(num)
                {
                    out.push(n);
                }
            }
            out
        };

        let (res, affected_aids) =
            apply_marks_in_tx(&tx, group, &nums, op)?;
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected_aids,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(res)
    }

    fn mark_same_subject(
        &mut self,
        group: GroupId,
        aid: Aid,
        op: MarkOp,
    ) -> Result<MarkUpdateResult, StoreError> {
        let tx = self.conn.transaction()?;
        let epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let target: Option<(Option<i64>, Option<String>)> = tx
            .query_row(
                "SELECT subj_h, subject FROM article WHERE id = ?1",
                [aid.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((subj_h, subject)) = target else {
            return Err(StoreError::NotFound(format!(
                "article {}",
                aid.get()
            )));
        };

        let target_norm =
            normalize_subject(subject.as_deref().unwrap_or(""));
        let target_hash = subj_h.or_else(|| subj_hash(&target_norm));

        let mut nums = Vec::new();
        if let Some(th) = target_hash {
            let mut stmt = tx.prepare(concat!(
                "SELECT ga.artnum, a.subject FROM group_article ga ",
                "JOIN article a ON a.id = ga.aid ",
                "WHERE ga.grp = ?1 AND ga.epoch = ?2 ",
                "AND a.subj_h = ?3 ORDER BY ga.artnum"
            ))?;
            let rows =
                stmt.query_map((group.get(), epoch, th), |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<String>>(1)?,
                    ))
                })?;
            for r in rows {
                let (num, subj) = r?;
                if normalize_subject(subj.as_deref().unwrap_or(""))
                    == target_norm
                    && let Ok(n) = u32::try_from(num)
                {
                    nums.push(n);
                }
            }
        }

        let (res, affected_aids) =
            apply_marks_in_tx(&tx, group, &nums, op)?;
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected_aids,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(res)
    }

    fn add_group_article(
        &mut self,
        group: GroupId,
        epoch: Epoch,
        num: u32,
        aid: Aid,
        sflags: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let active_epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let displaced_aid: Option<i64> = tx
            .query_row(
                concat!(
                    "SELECT aid FROM group_article ",
                    "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
                ),
                (group.get(), epoch.get(), i64::from(num)),
                |r| r.get(0),
            )
            .optional()?;

        tx.execute(
            concat!(
                "INSERT INTO group_article(",
                "grp, epoch, artnum, aid, sflags",
                ") VALUES (?1, ?2, ?3, ?4, ?5) ",
                "ON CONFLICT(grp, epoch, artnum) DO UPDATE SET ",
                "aid = excluded.aid, sflags = excluded.sflags",
            ),
            (
                group.get(),
                epoch.get(),
                i64::from(num),
                aid.get(),
                sflags,
            ),
        )?;

        let displaced =
            displaced_aid.is_some_and(|prev| prev != aid.get());
        if displaced {
            tx.execute(
                concat!(
                    "DELETE FROM group_article_kw ",
                    "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
                ),
                (group.get(), epoch.get(), i64::from(num)),
            )?;
        }

        if epoch.get() == active_epoch {
            if displaced {
                for mk in ArticleMark::ALL {
                    let (_, mut ver, mut bm) =
                        load_group_mark_bitmap(&tx, group.get(), mk)?;
                    if bm.remove(num) {
                        ver += 1;
                        write_group_mark_bitmap(
                            &tx,
                            group.get(),
                            mk,
                            active_epoch,
                            ver,
                            &bm,
                        )?;
                    }
                }
            }
            if (sflags & 1) != 0 {
                let (_, mut ver, mut bm) = load_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Read,
                )?;
                bm.insert(num);
                ver += 1;
                write_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Read,
                    active_epoch,
                    ver,
                    &bm,
                )?;
            }
            if (sflags & 4) != 0 {
                let (_, mut ver, mut bm) = load_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Ticked,
                )?;
                bm.insert(num);
                ver += 1;
                write_group_mark_bitmap(
                    &tx,
                    group.get(),
                    ArticleMark::Ticked,
                    active_epoch,
                    ver,
                    &bm,
                )?;
            }

            let (_, _, read_bm) = load_group_mark_bitmap(
                &tx,
                group.get(),
                ArticleMark::Read,
            )?;
            let unread = compute_group_unread(
                &tx,
                group.get(),
                active_epoch,
                &read_bm,
            )?;
            tx.execute(
                "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                (unread, group.get()),
            )?;
        }

        let mut affected = HashSet::new();
        affected.insert(aid.get());
        if let Some(prev) = displaced_aid {
            affected.insert(prev);
        }
        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;
        enqueue_group_reindex_in_tx(&tx, &affected, &mut next_iq)?;
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.next_index_seq = next_iq;
        self.apply_pending_global_marks(pending);
        Ok(())
    }

    fn delete_group_articles(
        &mut self,
        group: GroupId,
        epoch: Epoch,
        nums: &[u32],
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        let active_epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let mut affected = HashSet::new();
        let mut deleted = 0usize;
        {
            let mut sel = tx.prepare_cached(concat!(
                "SELECT aid FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
            ))?;
            let mut del = tx.prepare_cached(concat!(
                "DELETE FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
            ))?;
            let mut del_kw = tx.prepare_cached(concat!(
                "DELETE FROM group_article_kw ",
                "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
            ))?;
            for &n in nums {
                if let Some(aid) = sel
                    .query_row(
                        (group.get(), epoch.get(), i64::from(n)),
                        |r| r.get::<_, i64>(0),
                    )
                    .optional()?
                {
                    affected.insert(aid);
                }
                let _ = del_kw.execute((
                    group.get(),
                    epoch.get(),
                    i64::from(n),
                ))?;
                deleted += del.execute((
                    group.get(),
                    epoch.get(),
                    i64::from(n),
                ))?;
            }
        }

        if epoch.get() == active_epoch {
            let (_, _, read_bm) = load_group_mark_bitmap(
                &tx,
                group.get(),
                ArticleMark::Read,
            )?;
            let unread = compute_group_unread(
                &tx,
                group.get(),
                active_epoch,
                &read_bm,
            )?;
            tx.execute(
                "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                (unread, group.get()),
            )?;
        }

        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;
        enqueue_group_reindex_in_tx(&tx, &affected, &mut next_iq)?;
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.next_index_seq = next_iq;
        self.apply_pending_global_marks(pending);
        Ok(deleted)
    }

    fn set_persistent(
        &mut self,
        aids: &[Aid],
        persistent: bool,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let mut affected = HashSet::new();
        let persist_st = ArticleState::Persistent.as_i64();
        let fetched_st = ArticleState::Fetched.as_i64();
        let overview_st = ArticleState::Overview.as_i64();
        {
            if persistent {
                let mut stmt = tx.prepare_cached(
                    "UPDATE article SET state = ?1 WHERE id = ?2",
                )?;
                for &aid in aids {
                    if stmt.execute((persist_st, aid.get()))? > 0 {
                        affected.insert(aid.get());
                    }
                }
            } else {
                let mut stmt = tx.prepare_cached(concat!(
                    "UPDATE article SET ",
                    "state = CASE WHEN loc IS NOT NULL ",
                    "THEN ?1 ELSE ?2 END ",
                    "WHERE id = ?3 AND state = ?4"
                ))?;
                for &aid in aids {
                    if stmt.execute((
                        fetched_st,
                        overview_st,
                        aid.get(),
                        persist_st,
                    ))? > 0
                    {
                        affected.insert(aid.get());
                    }
                }
            }
        }
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(())
    }

    fn rotate_group_epoch(
        &mut self,
        group: GroupId,
        new_epoch: Epoch,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let old_epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;

        let mut affected = HashSet::new();
        {
            let mut stmt = tx.prepare(concat!(
                "SELECT aid FROM group_article ",
                "WHERE grp = ?1 AND epoch IN (?2, ?3)"
            ))?;
            let rows = stmt.query_map(
                (group.get(), old_epoch, new_epoch.get()),
                |r| r.get::<_, i64>(0),
            )?;
            for r in rows {
                affected.insert(r?);
            }
        }

        // Clear old-epoch active mark bitmaps and server/overview
        // watermarks so numbering resets never leak stale state into
        // the new epoch.
        if new_epoch.get() != old_epoch {
            tx.execute(
                concat!(
                    "UPDATE group_info SET epoch = ?1, ",
                    "active_low = NULL, active_high = NULL, ",
                    "active_count = NULL, ov_low = NULL, ",
                    "ov_high = 0, highest_modseq = NULL ",
                    "WHERE id = ?2"
                ),
                (new_epoch.get(), group.get()),
            )?;
            tx.execute(
                concat!(
                    "DELETE FROM mark ",
                    "WHERE grp = ?1 AND kind < 100 ",
                    "AND epoch != ?2"
                ),
                (group.get(), new_epoch.get()),
            )?;
            tx.execute(
                concat!(
                    "DELETE FROM sync_range ",
                    "WHERE grp = ?1 AND epoch != ?2"
                ),
                (group.get(), new_epoch.get()),
            )?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            enqueue_group_reindex_in_tx(
                &tx,
                &affected,
                &mut next_iq,
            )?;
            self.next_index_seq = next_iq;
        } else {
            tx.execute(
                "UPDATE group_info SET epoch = ?1 WHERE id = ?2",
                (new_epoch.get(), group.get()),
            )?;
        }

        let (_, _, read_bm) = load_group_mark_bitmap(
            &tx,
            group.get(),
            ArticleMark::Read,
        )?;
        let unread = compute_group_unread(
            &tx,
            group.get(),
            new_epoch.get(),
            &read_bm,
        )?;
        tx.execute(
            "UPDATE group_info SET unread = ?1 WHERE id = ?2",
            (unread, group.get()),
        )?;

        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(())
    }

    fn insert_message_with_hash(
        &mut self,
        mid_h: i64,
        mid: &str,
        subject: Option<&str>,
        author: Option<&str>,
        date: Option<i64>,
        state: i64,
    ) -> Result<Aid, StoreError> {
        let tx = self.conn.transaction()?;
        let existing: Option<i64> = tx
            .query_row(
                concat!(
                    "SELECT id FROM article ",
                    "WHERE mid_h = ?1 AND mid = ?2",
                ),
                (mid_h, mid),
                |r| r.get(0),
            )
            .optional()?;
        let aid = if let Some(id) = existing {
            id
        } else {
            tx.execute(
                concat!(
                    "INSERT INTO article(",
                    "mid_h, state, date, arrived, mid, subject, ",
                    "author) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                ),
                (
                    mid_h,
                    state,
                    date,
                    now_unix_secs(),
                    mid,
                    subject,
                    author,
                ),
            )?;
            let new_id = tx.last_insert_rowid();
            if u32::try_from(new_id).is_err() {
                return Err(StoreError::InvalidInput(format!(
                    "aid {new_id} exceeds u32::MAX"
                )));
            }
            tx.execute(
                "UPDATE article SET root = ?1 WHERE id = ?1",
                [new_id],
            )?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            if state >= 1 {
                tx.execute(
                    concat!(
                        "INSERT INTO index_queue(seq, aid, op) ",
                        "VALUES (?1, ?2, 1)"
                    ),
                    (alloc_seq(&mut next_iq), new_id),
                )?;
                self.next_index_seq = next_iq;
            }
            new_id
        };

        let mut affected = HashSet::new();
        if state == ArticleState::Persistent.as_i64() {
            affected.insert(aid);
        }
        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(Aid::new(aid))
    }

    fn add_group_article_keyword(
        &mut self,
        server: ServerId,
        group: GroupId,
        epoch: Epoch,
        num: u32,
        keyword: &str,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            concat!(
                "INSERT OR IGNORE INTO keyword(server, name) ",
                "VALUES (?1, ?2)"
            ),
            (server.get(), keyword),
        )?;
        let kw_id: i64 = tx.query_row(
            "SELECT id FROM keyword WHERE server = ?1 AND name = ?2",
            (server.get(), keyword),
            |r| r.get(0),
        )?;
        tx.execute(
            concat!(
                "INSERT OR IGNORE INTO group_article_kw(",
                "grp, epoch, artnum, kw",
                ") VALUES (?1, ?2, ?3, ?4)"
            ),
            (group.get(), epoch.get(), i64::from(num), kw_id),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn set_group_params(
        &mut self,
        group: GroupId,
        policy: Option<&str>,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE group_info SET params = ?1 WHERE id = ?2",
            (policy, group.get()),
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "group {}",
                group.get()
            )));
        }
        tx.commit()?;
        Ok(())
    }

    fn update_server_caps(
        &mut self,
        server: ServerId,
        caps: &str,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            "UPDATE server SET caps = ?1 WHERE id = ?2",
            (caps, server.get()),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn update_server_state(
        &mut self,
        server: ServerId,
        state: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            "UPDATE server SET state = ?1 WHERE id = ?2",
            (state, server.get()),
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(format!(
                "server {}",
                server.get()
            )));
        }
        tx.commit()?;
        Ok(())
    }

    fn delete_server_if_unused(
        &mut self,
        server: ServerId,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let exists: Option<String> = tx
            .query_row(
                "SELECT kind FROM server WHERE id = ?1",
                [server.get()],
                |r| r.get(0),
            )
            .optional()?;
        let Some(kind) = exists else {
            return Err(StoreError::NotFound(format!(
                "server {}",
                server.get()
            )));
        };
        if kind == "local" {
            return Err(StoreError::InvalidInput(
                "cannot delete built-in local server".to_owned(),
            ));
        }
        let gcnt: i64 = tx.query_row(
            "SELECT COUNT(*) FROM group_info WHERE server = ?1",
            [server.get()],
            |r| r.get(0),
        )?;
        let qcnt: i64 = tx.query_row(
            "SELECT COUNT(*) FROM send_queue WHERE server = ?1",
            [server.get()],
            |r| r.get(0),
        )?;
        let deleted = if gcnt == 0 && qcnt == 0 {
            tx.execute(
                "DELETE FROM server WHERE id = ?1",
                [server.get()],
            )?;
            true
        } else {
            tx.execute(
                "UPDATE server SET state = ?1 WHERE id = ?2",
                (crate::SERVER_STATE_DISABLED, server.get()),
            )?;
            false
        };
        tx.commit()?;
        Ok(deleted)
    }

    fn delete_ephemeral_server_if_unsubscribed(
        &mut self,
        server: ServerId,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let row: Option<(String, i64)> = tx
            .query_row(
                "SELECT kind, ephemeral FROM server WHERE id = ?1",
                [server.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((kind, eph)) = row else {
            return Ok(false);
        };
        if kind == BUILTIN_LOCAL_SERVER_KIND || eph == 0 {
            return Ok(false);
        }
        let kept_groups: i64 = tx.query_row(
            concat!(
                "SELECT COUNT(*) FROM group_info ",
                "WHERE server = ?1 AND level <= 7"
            ),
            [server.get()],
            |r| r.get(0),
        )?;
        let queued: i64 = tx.query_row(
            "SELECT COUNT(*) FROM send_queue WHERE server = ?1",
            [server.get()],
            |r| r.get(0),
        )?;
        if kept_groups > 0 || queued > 0 {
            tx.execute(
                "UPDATE server SET ephemeral = 0 WHERE id = ?1",
                [server.get()],
            )?;
            tx.commit()?;
            return Ok(false);
        }
        // Cascade-delete in strict foreign-key dependency order.
        let sid = server.get();
        for sql in [
            concat!(
                "DELETE FROM group_topic WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM mark WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM sync_range WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM group_article_kw WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM group_article WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM feed_item WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM feed_state WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            concat!(
                "DELETE FROM sync_oplog WHERE grp IN ",
                "(SELECT id FROM group_info WHERE server = ?1)"
            ),
            "DELETE FROM keyword WHERE server = ?1",
            "DELETE FROM group_info WHERE server = ?1",
            "DELETE FROM server WHERE id = ?1",
        ] {
            tx.execute(sql, [sid])?;
        }
        tx.commit()?;
        Ok(true)
    }

    fn sweep_ephemeral_servers(
        &mut self,
    ) -> Result<usize, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM server WHERE ephemeral = 1")?;
        let ids: Vec<i64> = stmt
            .query_map([], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        let mut removed = 0usize;
        for id in ids {
            if self.delete_ephemeral_server_if_unsubscribed(
                ServerId::new(id),
            )? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    fn compact_store(&mut self) -> Result<i64, StoreError> {
        let checkpointed: i64 = self.conn.query_row(
            "PRAGMA wal_checkpoint(PASSIVE)",
            [],
            |r| r.get(2),
        )?;
        self.conn.execute_batch("PRAGMA optimize;")?;
        Ok(checkpointed)
    }

    fn update_group_watermarks(
        &mut self,
        group: GroupId,
        active_low: Option<i64>,
        active_high: Option<i64>,
        active_count: Option<i64>,
        ov_low: Option<i64>,
        ov_high: Option<i64>,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            concat!(
                "UPDATE group_info SET ",
                "active_low = COALESCE(?1, active_low), ",
                "active_high = COALESCE(?2, active_high), ",
                "active_count = COALESCE(?3, active_count), ",
                "ov_low = COALESCE(?4, ov_low), ",
                "ov_high = COALESCE(?5, ov_high) ",
                "WHERE id = ?6"
            ),
            (
                active_low,
                active_high,
                active_count,
                ov_low,
                ov_high,
                group.get(),
            ),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn mark_group_ranges(
        &mut self,
        group: GroupId,
        kind: SyncRange,
        ranges: &[(u32, u32)],
    ) -> Result<(), StoreError> {
        if ranges.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        let epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;
        let (_, mut ver, mut bm) =
            load_sync_range_bitmap(&tx, group.get(), kind)?;
        for &(lo, hi) in ranges {
            if lo <= hi {
                bm.insert_range(lo..=hi);
            }
        }
        ver += 1;
        write_sync_range_bitmap(
            &tx,
            group.get(),
            kind,
            epoch,
            ver,
            &bm,
        )?;
        tx.commit()?;
        Ok(())
    }

    fn remap_group_epoch(
        &mut self,
        group: GroupId,
        new_epoch: Epoch,
        num_mids: &[(u32, String)],
    ) -> Result<EpochRemapResult, StoreError> {
        let tx = self.conn.transaction()?;
        let old_epoch: i64 = tx
            .query_row(
                "SELECT epoch FROM group_info WHERE id = ?1",
                [group.get()],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!("group {}", group.get()))
            })?;
        if new_epoch.get() == old_epoch {
            return Err(StoreError::InvalidInput(
                "new_epoch must differ from current group epoch"
                    .to_owned(),
            ));
        }

        // 1. Load old_num -> aid from old_epoch group_articles.
        let mut old_num_to_aid: HashMap<u32, i64> = HashMap::new();
        let mut affected: HashSet<i64> = HashSet::new();
        {
            let mut stmt = tx.prepare(concat!(
                "SELECT artnum, aid FROM group_article ",
                "WHERE grp = ?1 AND epoch = ?2"
            ))?;
            let rows = stmt
                .query_map((group.get(), old_epoch), |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })?;
            for row in rows {
                let (num, aid) = row?;
                if let Ok(n32) = u32::try_from(num) {
                    old_num_to_aid.insert(n32, aid);
                }
                affected.insert(aid);
            }
        }

        // 2. Match new_epoch (num, mid) against existing messages.
        let mut aid_to_new_num: HashMap<i64, u32> = HashMap::new();
        let mut remapped_articles = 0usize;
        {
            let mut sel_msg = tx.prepare_cached(concat!(
                "SELECT id FROM article ",
                "WHERE mid_h = ?1 AND mid = ?2 AND state > 0"
            ))?;
            let mut ins_mem = tx.prepare_cached(concat!(
                "INSERT OR IGNORE INTO group_article(",
                "grp, epoch, artnum, aid, sflags",
                ") VALUES (?1, ?2, ?3, ?4, 0)"
            ))?;
            for (new_num, raw_mid) in num_mids {
                let norm = normalize_mid(raw_mid);
                if norm.is_empty() {
                    continue;
                }
                let mh = mid_hash(norm);
                if let Some(aid) = sel_msg
                    .query_row((mh, norm), |r| r.get::<_, i64>(0))
                    .optional()?
                {
                    let inserted = ins_mem.execute((
                        group.get(),
                        new_epoch.get(),
                        i64::from(*new_num),
                        aid,
                    ))?;
                    if inserted > 0 {
                        remapped_articles += 1;
                    }
                    aid_to_new_num.insert(aid, *new_num);
                    affected.insert(aid);
                }
            }
        }

        // 3. Archive old mark bitmaps at kind = 100 + old_kind and
        //    translate active marks via old_num -> aid -> new_num.
        let mut marks_migrated = 0usize;
        let mut marks_dropped = 0usize;
        let mut new_read_bm = RoaringBitmap::new();

        for kind in ArticleMark::ALL {
            let (bm_epoch, old_ver, old_bm) =
                load_group_mark_bitmap(&tx, group.get(), kind)?;
            if !old_bm.is_empty() {
                let archive_kind = 100 + kind as i64;
                let blob = serialize_bitmap(&old_bm)?;
                tx.execute(
                    concat!(
                        "INSERT INTO mark(",
                        "grp, kind, epoch, bitmap, version",
                        ") VALUES (?1, ?2, ?3, ?4, ?5) ",
                        "ON CONFLICT(grp, kind) DO UPDATE SET ",
                        "epoch = excluded.epoch, ",
                        "bitmap = excluded.bitmap, ",
                        "version = excluded.version"
                    ),
                    (
                        group.get(),
                        archive_kind,
                        bm_epoch,
                        blob,
                        old_ver,
                    ),
                )?;
            }

            let mut migrated_bm = RoaringBitmap::new();
            for old_num in old_bm.iter() {
                if let Some(&aid) = old_num_to_aid.get(&old_num)
                    && let Some(&new_num) = aid_to_new_num.get(&aid)
                {
                    migrated_bm.insert(new_num);
                    marks_migrated += 1;
                } else {
                    marks_dropped += 1;
                }
            }
            if kind == ArticleMark::Read {
                new_read_bm = migrated_bm.clone();
            }
            write_group_mark_bitmap(
                &tx,
                group.get(),
                kind,
                new_epoch.get(),
                old_ver + 1,
                &migrated_bm,
            )?;
        }

        // 4. Reset OvSynced and ServerGone for the new epoch.
        for reset_kind in SyncRange::ALL {
            let (_, ver, _) =
                load_sync_range_bitmap(&tx, group.get(), reset_kind)?;
            write_sync_range_bitmap(
                &tx,
                group.get(),
                reset_kind,
                new_epoch.get(),
                ver + 1,
                &RoaringBitmap::new(),
            )?;
        }

        // 5. Advance group.epoch, reset server/overview watermarks,
        //    recompute unread, enqueue group re-index for changed
        //    group_articles, and update global_marks atomically.
        let unread = compute_group_unread(
            &tx,
            group.get(),
            new_epoch.get(),
            &new_read_bm,
        )?;
        tx.execute(
            concat!(
                "UPDATE group_info SET epoch = ?1, ",
                "active_low = NULL, active_high = NULL, ",
                "active_count = NULL, ",
                "ov_low = NULL, ov_high = 0, highest_modseq = NULL, ",
                "unread = ?2 WHERE id = ?3"
            ),
            (new_epoch.get(), unread, group.get()),
        )?;

        let old_aids: HashSet<i64> =
            old_num_to_aid.values().copied().collect();
        let mut reindex_aids = HashSet::new();
        for &aid in &old_aids {
            if !aid_to_new_num.contains_key(&aid) {
                reindex_aids.insert(aid);
            }
        }
        for &aid in aid_to_new_num.keys() {
            if !old_aids.contains(&aid) {
                reindex_aids.insert(aid);
            }
        }
        let mut next_iq =
            next_index_seq_in_tx(&tx, self.next_index_seq)?;
        enqueue_group_reindex_in_tx(
            &tx,
            &reindex_aids,
            &mut next_iq,
        )?;

        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.next_index_seq = next_iq;
        self.apply_pending_global_marks(pending);

        Ok(EpochRemapResult {
            old_epoch,
            new_epoch: new_epoch.get(),
            remapped_articles,
            marks_migrated,
            marks_dropped,
        })
    }

    fn restore_forgotten_overviews(
        &mut self,
        rows: &[OverviewRow],
    ) -> Result<usize, StoreError> {
        if rows.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut restored = 0usize;
        {
            let mut sel = tx.prepare_cached(concat!(
                "SELECT id, state, xflags FROM article ",
                "WHERE mid_h = ?1 AND mid = ?2"
            ))?;
            let mut upd = tx.prepare_cached(concat!(
                "UPDATE article SET ",
                "xflags = xflags & ?1, ",
                "thread_flags = thread_flags | ?2, ",
                "date = COALESCE(?3, date), ",
                "bytes = COALESCE(?4, bytes), ",
                "lines = COALESCE(?5, lines), ",
                "subj_h = ?6, subject = ?7, author = ?8, refs = ?9 ",
                "WHERE id = ?10 AND state = ?11"
            ))?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            let mut ins_iq = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, 1)"
            ))?;
            let clr_forgotten = !XFLAG_FORGOTTEN;
            let overview_st = ArticleState::Overview.as_i64();
            for row in rows {
                let found: Option<(i64, i64, i64)> = sel
                    .query_row((row.mid_h, &row.mid), |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                    })
                    .optional()?;
                if let Some((aid, state, xflags)) = found
                    && state == overview_st
                    && (xflags & XFLAG_FORGOTTEN) != 0
                {
                    let malformed_bit: i64 =
                        if row.refs_malformed { 1 << 3 } else { 0 };
                    let n = upd.execute((
                        clr_forgotten,
                        malformed_bit,
                        row.date,
                        row.bytes,
                        row.lines,
                        row.subj_h,
                        &row.subject,
                        &row.author,
                        row.refs.as_deref(),
                        aid,
                        overview_st,
                    ))?;
                    if n > 0 {
                        ins_iq.execute((
                            alloc_seq(&mut next_iq),
                            aid,
                        ))?;
                        restored += 1;
                    }
                }
            }
            self.next_index_seq = next_iq;
        }
        tx.commit()?;
        Ok(restored)
    }

    fn ensure_sparse(
        &mut self,
        mids: &[String],
    ) -> Result<usize, StoreError> {
        if mids.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut next_aid: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), 0) + 1 FROM article",
            [],
            |r| r.get(0),
        )?;
        let mut inserted = 0usize;
        {
            let mut sel = tx.prepare_cached(concat!(
                "SELECT id FROM article ",
                "WHERE mid_h = ?1 AND mid = ?2"
            ))?;
            let mut ins = tx.prepare_cached(concat!(
                "INSERT INTO article(",
                "id, mid_h, state, xflags, thread_flags, root, mid",
                ") VALUES (?1, ?2, 0, 0, 0, ?1, ?3)"
            ))?;
            for mid in mids {
                let norm = normalize_mid(mid);
                if norm.is_empty() {
                    continue;
                }
                let mh = mid_hash(norm);
                let exists = sel
                    .query_row((mh, norm), |r| r.get::<_, i64>(0))
                    .optional()?;
                if exists.is_none() {
                    let aid = next_aid;
                    next_aid += 1;
                    ins.execute((aid, mh, norm))?;
                    inserted += 1;
                }
            }
        }
        tx.commit()?;
        Ok(inserted)
    }

    fn ensure_zdict_row(
        &mut self,
        dict_id: i64,
        scope: &str,
        sha256: &[u8],
        path: &str,
        samples: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            concat!(
                "INSERT OR IGNORE INTO zdict(",
                "id, scope, sha256, path, samples, created",
                ") VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
            ),
            (dict_id, scope, sha256, path, samples, now_unix_secs()),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn register_zdict(
        &mut self,
        scope: &str,
        sha256: &[u8; 32],
        path: &str,
        samples: i64,
    ) -> Result<u32, StoreError> {
        if sha256 == &[0u8; 32] {
            return Err(StoreError::InvalidInput(
                "zero sha256 is reserved for sentinel zdict 0"
                    .to_owned(),
            ));
        }
        let tx = self.conn.transaction()?;
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM zdict WHERE id > 0 AND sha256 = ?1",
                [sha256.as_slice()],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            tx.execute(
                "UPDATE zdict SET path = ?1 WHERE id = ?2",
                (path, id),
            )?;
            tx.commit()?;
            return u32::try_from(id).map_err(|_| {
                StoreError::InvalidInput(
                    "zdict id overflow".to_owned(),
                )
            });
        }
        let max_id: i64 = tx.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM zdict",
            [],
            |r| r.get(0),
        )?;
        let next = max_id.saturating_add(1).max(1);
        let id_u32 = u32::try_from(next).map_err(|_| {
            StoreError::InvalidInput("zdict id overflow".to_owned())
        })?;
        tx.execute(
            concat!(
                "INSERT INTO zdict(",
                "id, scope, sha256, path, samples, created",
                ") VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
            ),
            (
                next,
                scope,
                sha256.as_slice(),
                path,
                samples,
                now_unix_secs(),
            ),
        )?;
        tx.commit()?;
        Ok(id_u32)
    }

    fn allocate_next_pack_id(
        &mut self,
    ) -> Result<PackId, StoreError> {
        let max_id: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM pack",
            [],
            |r| r.get(0),
        )?;
        let next = u32::try_from(max_id.saturating_add(1)).map_err(
            |_| {
                StoreError::InvalidInput(
                    "pack_id overflow".to_owned(),
                )
            },
        )?;
        PackId::new(next)
            .map_err(|e| StoreError::InvalidInput(e.to_string()))
    }

    fn upsert_pack_meta(
        &mut self,
        meta: &PackMetaUpdate,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        upsert_pack_in_tx(&tx, meta)?;
        tx.commit()?;
        Ok(())
    }

    fn record_fetched_bodies(
        &mut self,
        updates: &[FetchedBodyUpdate],
        pack_meta: Option<&PackMetaUpdate>,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        if let Some(meta) = pack_meta {
            upsert_pack_in_tx(&tx, meta)?;
        }
        let mut changed = 0usize;
        if !updates.is_empty() {
            let clr_mask = !XFLAG_REMOTE_ABSENT;
            let persist_st = ArticleState::Persistent.as_i64();
            let fetched_st = ArticleState::Fetched.as_i64();
            let sparse_st = ArticleState::Sparse.as_i64();
            let mut upd = tx.prepare_cached(concat!(
                "UPDATE article SET ",
                "state = CASE WHEN state = ?1 THEN ?1 ELSE ?2 END, ",
                "loc = ?3, body_h = ?4, bytes = ?5, ",
                "mime_class = COALESCE(?6, mime_class), ",
                "extra = COALESCE(?7, extra), ",
                "xflags = xflags & ?8 ",
                "WHERE id = ?9 AND state > ?10 ",
                "AND (xflags & ?11) = 0"
            ))?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            let mut iq = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, 2)"
            ))?;
            for u in updates {
                let n = upd.execute((
                    persist_st,
                    fetched_st,
                    u.loc.as_raw(),
                    u.body_h.as_slice(),
                    u.bytes,
                    u.mime_class,
                    u.extra.as_deref(),
                    clr_mask,
                    u.aid.get(),
                    sparse_st,
                    XFLAG_FORGOTTEN,
                ))?;
                if n > 0 {
                    iq.execute((
                        alloc_seq(&mut next_iq),
                        u.aid.get(),
                    ))?;
                    changed += n;
                }
            }
            self.next_index_seq = next_iq;
        }
        tx.commit()?;
        Ok(changed)
    }

    fn upgrade_referred_articles(
        &mut self,
        updates: &[ReferredArticleUpdate],
        pack_meta: Option<&PackMetaUpdate>,
    ) -> Result<usize, StoreError> {
        let now = now_unix_secs();
        let tx = self.conn.transaction()?;
        if let Some(meta) = pack_meta {
            upsert_pack_in_tx(&tx, meta)?;
        }
        let mut upgraded = 0usize;
        if !updates.is_empty() {
            let clr_mask = !(XFLAG_REMOTE_ABSENT | XFLAG_FORGOTTEN);
            let persist_st = ArticleState::Persistent.as_i64();
            let fetched_st = ArticleState::Fetched.as_i64();
            let mut upd = tx.prepare_cached(concat!(
                "UPDATE article SET ",
                "state = CASE WHEN state = ?1 THEN ?1 ELSE ?2 END, ",
                "loc = ?3, body_h = ?4, bytes = ?5, lines = ?6, ",
                "mime_class = COALESCE(?7, mime_class), ",
                "extra = COALESCE(?8, extra), ",
                "date = COALESCE(?9, date), arrived = ?10, ",
                "subject = ?11, author = ?12, refs = ?13, ",
                "subj_h = ?14, xflags = xflags & ?15 WHERE id = ?16"
            ))?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            let mut iq = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, 2)"
            ))?;
            for u in updates {
                let n = upd.execute((
                    persist_st,
                    fetched_st,
                    u.loc.as_raw(),
                    u.body_h.as_slice(),
                    u.bytes,
                    u.lines,
                    u.mime_class,
                    u.extra.as_deref(),
                    u.date,
                    now,
                    &u.subject,
                    &u.author,
                    u.refs.as_deref(),
                    u.subj_h,
                    clr_mask,
                    u.aid.get(),
                ))?;
                if n > 0 {
                    iq.execute((
                        alloc_seq(&mut next_iq),
                        u.aid.get(),
                    ))?;
                    upgraded += n;
                }
            }
            self.next_index_seq = next_iq;
        }
        tx.commit()?;
        Ok(upgraded)
    }

    fn mark_remote_absent(
        &mut self,
        aids: &[Aid],
        checked_at: i64,
    ) -> Result<usize, StoreError> {
        if aids.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut marked = 0usize;
        let sparse_st = ArticleState::Sparse.as_i64();
        let overview_st = ArticleState::Overview.as_i64();
        {
            let mut upd = tx.prepare_cached(concat!(
                "UPDATE article SET xflags = xflags | ?1, ",
                "arrived = CASE WHEN state = ?2 ",
                "OR (state = ?3 AND (xflags & ?4) != 0) ",
                "THEN ?5 ELSE arrived END WHERE id = ?6"
            ))?;
            for &aid in aids {
                marked += upd.execute((
                    XFLAG_REMOTE_ABSENT,
                    sparse_st,
                    overview_st,
                    XFLAG_FORGOTTEN,
                    checked_at,
                    aid.get(),
                ))?;
            }
        }
        tx.commit()?;
        Ok(marked)
    }

    fn migrate_article_locs(
        &mut self,
        updates: &[ArticleLocMigration],
        target_pack: &TargetPackUpdate,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        match target_pack {
            TargetPackUpdate::Upsert(meta) => {
                upsert_pack_in_tx(&tx, meta)?;
            }
            TargetPackUpdate::AppendDelta {
                pack_id,
                added_frames,
                added_live_bytes,
                total_bytes,
                state,
                sealed,
            } => {
                tx.execute(
                    concat!(
                        "UPDATE pack SET ",
                        "frames = frames + ?1, ",
                        "bytes = ?2, ",
                        "live_frames = live_frames + ?1, ",
                        "live_bytes = live_bytes + ?3, ",
                        "state = ?4, ",
                        "sealed = COALESCE(?5, sealed) ",
                        "WHERE id = ?6"
                    ),
                    (
                        *added_frames,
                        *total_bytes,
                        *added_live_bytes,
                        *state,
                        *sealed,
                        i64::from(pack_id.get()),
                    ),
                )?;
            }
            TargetPackUpdate::None => {}
        }

        let mut migrated = 0usize;
        let mut affected = HashSet::new();
        {
            let mut cur_stmt = tx.prepare_cached(
                "SELECT loc FROM article WHERE id = ?1",
            )?;
            let mut dec_pack = tx.prepare_cached(concat!(
                "UPDATE pack SET ",
                "live_frames = MAX(0, live_frames - 1), ",
                "live_bytes = MAX(0, live_bytes - ?1) ",
                "WHERE id = ?2"
            ))?;
            let mut upd_art = tx.prepare_cached(concat!(
                "UPDATE article SET ",
                "loc = ?1, state = ?2, ",
                "body_h = COALESCE(?3, body_h), ",
                "bytes = COALESCE(?4, bytes), ",
                "mime_class = COALESCE(?5, mime_class), ",
                "extra = COALESCE(?6, extra), ",
                "xflags = (xflags & ?7) ",
                "WHERE id = ?8"
            ))?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            let mut ins_idx = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, ?3)"
            ))?;

            for item in updates {
                let current_loc: Option<i64> = cur_stmt
                    .query_row([item.aid.get()], |r| r.get(0))
                    .optional()?
                    .flatten();

                if let Some(old_loc) = item.old_loc
                    && current_loc == Some(old_loc.as_raw())
                {
                    dec_pack.execute((
                        item.old_comp_bytes.max(0),
                        i64::from(old_loc.pack_id().get()),
                    ))?;
                }

                let mask = if item.clear_forgotten {
                    !(XFLAG_REMOTE_ABSENT | XFLAG_FORGOTTEN)
                } else {
                    !XFLAG_REMOTE_ABSENT
                };
                let body_h_slice =
                    item.new_body_h.as_ref().map(|b| b.as_slice());
                let changed = upd_art.execute((
                    item.new_loc.as_raw(),
                    item.new_state.as_i64(),
                    body_h_slice,
                    item.new_bytes,
                    item.new_mime_class,
                    item.new_extra.as_deref(),
                    mask,
                    item.aid.get(),
                ))?;
                if changed > 0 {
                    migrated += 1;
                    affected.insert(item.aid.get());
                    if let Some(op) = item.index_op {
                        ins_idx.execute((
                            alloc_seq(&mut next_iq),
                            item.aid.get(),
                            op,
                        ))?;
                    }
                }
            }
            self.next_index_seq = next_iq;
        }

        let pending = recalc_global_marks_in_tx(
            &tx,
            &self.global_marks,
            &affected,
        )?;
        tx.commit()?;
        self.apply_pending_global_marks(pending);
        Ok(migrated)
    }

    fn expire_article_bodies(
        &mut self,
        items: &[ExpireBodyItem],
    ) -> Result<usize, StoreError> {
        if items.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut expired = 0usize;
        let fetched_st = ArticleState::Fetched.as_i64();
        let overview_st = ArticleState::Overview.as_i64();
        {
            let mut upd_art = tx.prepare_cached(concat!(
                "UPDATE article SET loc = NULL, state = ?1 ",
                "WHERE id = ?2 AND state = ?3 AND loc = ?4"
            ))?;
            let mut dec_pack = tx.prepare_cached(concat!(
                "UPDATE pack SET ",
                "live_frames = MAX(0, live_frames - 1), ",
                "live_bytes = MAX(0, live_bytes - ?1) ",
                "WHERE id = ?2"
            ))?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            let mut ins_idx = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, 3)"
            ))?;

            for item in items {
                let Ok(aid_u32) = u32::try_from(item.aid.get())
                else {
                    continue;
                };
                if self
                    .global_marks
                    .bitmap(GlobalMarkKind::Persistent)
                    .contains(aid_u32)
                    || self
                        .global_marks
                        .bitmap(GlobalMarkKind::TickedAny)
                        .contains(aid_u32)
                    || self
                        .global_marks
                        .bitmap(GlobalMarkKind::DormantAny)
                        .contains(aid_u32)
                {
                    continue;
                }
                let changed = upd_art.execute((
                    overview_st,
                    item.aid.get(),
                    fetched_st,
                    item.old_loc.as_raw(),
                ))?;
                if changed > 0 {
                    dec_pack.execute((
                        item.comp_bytes.max(0),
                        i64::from(item.old_loc.pack_id().get()),
                    ))?;
                    ins_idx.execute((
                        alloc_seq(&mut next_iq),
                        item.aid.get(),
                    ))?;
                    expired += 1;
                }
            }
            self.next_index_seq = next_iq;
        }
        tx.commit()?;
        Ok(expired)
    }

    fn forget_article_headers(
        &mut self,
        aids: &[Aid],
    ) -> Result<usize, StoreError> {
        if aids.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let mut forgotten = 0usize;
        let overview_st = ArticleState::Overview.as_i64();
        {
            let mut upd = tx.prepare_cached(concat!(
                "UPDATE article SET ",
                "subject = NULL, author = NULL, ",
                "refs = NULL, extra = NULL, ",
                "xflags = xflags | ?1 ",
                "WHERE id = ?2 AND state = ?3 ",
                "AND (xflags & ?1) = 0"
            ))?;
            let mut next_iq =
                next_index_seq_in_tx(&tx, self.next_index_seq)?;
            let mut ins_idx = tx.prepare_cached(concat!(
                "INSERT INTO index_queue(seq, aid, op) ",
                "VALUES (?1, ?2, 4)"
            ))?;
            for &aid in aids {
                let Ok(aid_u32) = u32::try_from(aid.get()) else {
                    continue;
                };
                if self
                    .global_marks
                    .bitmap(GlobalMarkKind::Persistent)
                    .contains(aid_u32)
                    || self
                        .global_marks
                        .bitmap(GlobalMarkKind::TickedAny)
                        .contains(aid_u32)
                    || self
                        .global_marks
                        .bitmap(GlobalMarkKind::DormantAny)
                        .contains(aid_u32)
                {
                    continue;
                }
                let changed = upd.execute((
                    XFLAG_FORGOTTEN,
                    aid.get(),
                    overview_st,
                ))?;
                if changed > 0 {
                    ins_idx.execute((
                        alloc_seq(&mut next_iq),
                        aid.get(),
                    ))?;
                    forgotten += 1;
                }
            }
            self.next_index_seq = next_iq;
        }
        tx.commit()?;
        Ok(forgotten)
    }

    fn mark_pack_dead(
        &mut self,
        pack_id: PackId,
    ) -> Result<bool, StoreError> {
        let tx = self.conn.transaction()?;
        let changed = tx.execute(
            concat!(
                "UPDATE pack SET state = ?1, ",
                "live_frames = 0, live_bytes = 0 ",
                "WHERE id = ?2"
            ),
            (crate::state::PACK_STATE_DEAD, i64::from(pack_id.get())),
        )?;
        tx.commit()?;
        Ok(changed > 0)
    }

    fn set_pack_sealed(
        &mut self,
        pack_id: PackId,
        bytes: i64,
        sealed_at: i64,
    ) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        tx.execute(
            concat!(
                "UPDATE pack SET state = ?1, bytes = ?2, ",
                "sealed = COALESCE(?3, sealed) ",
                "WHERE id = ?4"
            ),
            (
                crate::state::PACK_STATE_SEALED,
                bytes,
                sealed_at,
                i64::from(pack_id.get()),
            ),
        )?;
        tx.commit()?;
        Ok(())
    }

    fn prune_index_queue(
        &mut self,
        max_seq: i64,
    ) -> Result<usize, StoreError> {
        let tx = self.conn.transaction()?;
        let prev_max: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM index_queue",
            [],
            |r| r.get(0),
        )?;
        let watermark =
            max_seq.max(prev_max).max(self.next_index_seq - 1);
        tx.execute(
            concat!(
                "INSERT INTO meta(key, value) ",
                "VALUES ('index_queue_seq', ?1) ",
                "ON CONFLICT(key) DO UPDATE SET value = CAST(",
                "MAX(CAST(value AS INTEGER), ",
                "CAST(excluded.value AS INTEGER)) AS TEXT)"
            ),
            [watermark.to_string()],
        )?;
        let deleted = tx.execute(
            "DELETE FROM index_queue WHERE seq <= ?1",
            [max_seq],
        )?;
        tx.commit()?;
        self.next_index_seq =
            self.next_index_seq.max(watermark.saturating_add(1));
        Ok(deleted)
    }

    fn save_search_group(
        &mut self,
        name: &str,
        params_json: &str,
        level: i64,
    ) -> Result<GroupId, StoreError> {
        let tx = self.conn.transaction()?;
        let local_sid: i64 = match tx
            .query_row(
                "SELECT id FROM server WHERE name = ?1 AND kind = ?2",
                (BUILTIN_LOCAL_SERVER, BUILTIN_LOCAL_SERVER_KIND),
                |r| r.get(0),
            )
            .optional()?
        {
            Some(id) => id,
            None => {
                tx.execute(
                    concat!(
                        "INSERT INTO server(kind, name, config) ",
                        "VALUES (?1, ?2, '{}')"
                    ),
                    (BUILTIN_LOCAL_SERVER_KIND, BUILTIN_LOCAL_SERVER),
                )?;
                tx.last_insert_rowid()
            }
        };

        let search_kind = GroupKind::Search.as_i64();
        let existing: Option<(i64, i64, i64)> = tx
            .query_row(
                concat!(
                    "SELECT id, kind, level FROM group_info ",
                    "WHERE server = ?1 AND name = ?2"
                ),
                (local_sid, name),
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let gid = match existing {
            Some((id, kind, cur_level)) => {
                if kind != search_kind {
                    return Err(StoreError::InvalidInput(format!(
                        concat!(
                            "local group '{}' already exists ",
                            "with kind {}, not search"
                        ),
                        name, kind
                    )));
                }
                let next_level = if cur_level > LEVEL_SUBSCRIBED_MAX {
                    level
                } else {
                    cur_level
                };
                tx.execute(
                    concat!(
                        "UPDATE group_info ",
                        "SET params = ?1, level = ?2 WHERE id = ?3"
                    ),
                    (params_json, next_level, id),
                )?;
                id
            }
            None => {
                let next_pos: i64 = tx.query_row(
                    concat!(
                        "SELECT COALESCE(MAX(pos), 0) + 1 ",
                        "FROM group_info"
                    ),
                    [],
                    |r| r.get(0),
                )?;
                tx.execute(
                    concat!(
                        "INSERT INTO group_info(",
                        "server, name, kind, level, pos, params",
                        ") VALUES (?1, ?2, ?3, ?4, ?5, ?6)"
                    ),
                    (
                        local_sid,
                        name,
                        search_kind,
                        level,
                        next_pos,
                        params_json,
                    ),
                )?;
                tx.last_insert_rowid()
            }
        };
        tx.commit()?;
        Ok(GroupId::new(gid))
    }

    fn snapshot_global_marks(&mut self) -> Result<i64, StoreError> {
        let tx = self.conn.transaction()?;
        persist_global_marks_snapshot(&tx, &self.global_marks)?;
        tx.commit()?;
        self.journal_bytes = 0;
        Ok(self.global_marks.seq())
    }

    fn apply_pending_global_marks(
        &mut self,
        pending: PendingJournal,
    ) {
        for (seq, kind, op, aids) in pending {
            self.journal_bytes += aids.len() * 4 + 24;
            self.global_marks.apply_journal(seq, kind, op, &aids);
        }
    }
}

/// Unified transaction tail hook (`recalc_global_marks`).
///
/// Computes changed `global_marks` bits for `affected_aids` in `tx`
/// and writes `global_marks_journal` + `meta.marks_seq` without
/// mutating `global_marks` until after `COMMIT`.
fn next_index_seq_in_tx(
    tx: &rusqlite::Transaction<'_>,
    floor: i64,
) -> Result<i64, StoreError> {
    let db_max: i64 = tx.query_row(
        "SELECT COALESCE(MAX(seq), 0) FROM index_queue",
        [],
        |r| r.get(0),
    )?;
    Ok(floor.max(db_max.saturating_add(1)))
}

const fn alloc_seq(next_seq: &mut i64) -> i64 {
    let cur = *next_seq;
    *next_seq = cur.saturating_add(1);
    cur
}

fn enqueue_group_reindex_in_tx(
    tx: &rusqlite::Transaction<'_>,
    affected_aids: &HashSet<i64>,
    next_seq: &mut i64,
) -> Result<(), StoreError> {
    if affected_aids.is_empty() {
        return Ok(());
    }
    let mut sorted: Vec<i64> =
        affected_aids.iter().copied().collect();
    sorted.sort_unstable();
    let mut sel_state = tx.prepare_cached(
        "SELECT state, xflags FROM article WHERE id = ?1",
    )?;
    let mut ins_iq = tx.prepare_cached(concat!(
        "INSERT INTO index_queue(seq, aid, op) ",
        "VALUES (?1, ?2, ?3)"
    ))?;
    for aid in sorted {
        let Some((state, xflags)) = sel_state
            .query_row([aid], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
            })
            .optional()?
        else {
            continue;
        };
        // Forgotten rows (`ArticleState::Overview` with
        // `XFLAG_FORGOTTEN` set) have NULL headers and must never be
        // resurrected in full-text index until headers are restored.
        if state == ArticleState::Overview.as_i64()
            && (xflags & XFLAG_FORGOTTEN) != 0
        {
            continue;
        }
        if state >= ArticleState::Overview.as_i64() {
            let op: i64 = if state >= ArticleState::Fetched.as_i64() {
                2
            } else {
                1
            };
            ins_iq.execute((alloc_seq(next_seq), aid, op))?;
        }
    }
    Ok(())
}

fn recalc_global_marks_in_tx(
    tx: &Transaction<'_>,
    global_marks: &GlobalMarks,
    affected_aids: &HashSet<i64>,
) -> Result<PendingJournal, StoreError> {
    if affected_aids.is_empty() {
        return Ok(Vec::new());
    }

    let group_marks = load_all_agg_group_marks(tx)?;
    let mut sets: [Vec<u32>; 4] = Default::default();
    let mut clears: [Vec<u32>; 4] = Default::default();

    let mut sorted: Vec<i64> =
        affected_aids.iter().copied().collect();
    sorted.sort_unstable();

    for aid in sorted {
        let Ok(aid_u32) = u32::try_from(aid) else {
            continue;
        };
        let (r, t, d, p) =
            compute_aid_global_state(tx, aid, &group_marks)?;
        let desired = [r, t, d, p];
        for kind in GlobalMarkKind::ALL {
            let idx = kind as usize;
            let cur = global_marks.bitmap(kind).contains(aid_u32);
            if desired[idx] != cur {
                if desired[idx] {
                    sets[idx].push(aid_u32);
                } else {
                    clears[idx].push(aid_u32);
                }
            }
        }
    }

    let mut seq = read_marks_seq(tx)?;
    let mut pending = Vec::new();
    let mut ins = tx.prepare_cached(concat!(
        "INSERT INTO global_marks_journal(seq, kind, op, aids) ",
        "VALUES (?1, ?2, ?3, ?4)"
    ))?;

    for kind in GlobalMarkKind::ALL {
        let idx = kind as usize;
        if !sets[idx].is_empty() {
            seq += 1;
            let blob = encode_aids_blob(&sets[idx]);
            ins.execute((
                seq,
                kind.as_i64(),
                JournalOp::Set as i64,
                &blob,
            ))?;
            pending.push((
                seq,
                kind,
                JournalOp::Set,
                std::mem::take(&mut sets[idx]),
            ));
        }
        if !clears[idx].is_empty() {
            seq += 1;
            let blob = encode_aids_blob(&clears[idx]);
            ins.execute((
                seq,
                kind.as_i64(),
                JournalOp::Clear as i64,
                &blob,
            ))?;
            pending.push((
                seq,
                kind,
                JournalOp::Clear,
                std::mem::take(&mut clears[idx]),
            ));
        }
    }

    if !pending.is_empty() {
        tx.execute(
            concat!(
                "INSERT INTO meta(key, value) ",
                "VALUES ('marks_seq', ?1) ",
                "ON CONFLICT(key) DO UPDATE SET ",
                "value = excluded.value",
            ),
            [seq],
        )?;
    }

    Ok(pending)
}

fn ensure_group_in_tx(
    tx: &Transaction<'_>,
    server_id: i64,
    name: &str,
    kind: i64,
) -> Result<i64, StoreError> {
    ensure_group_with_level_in_tx(
        tx,
        server_id,
        name,
        kind,
        LEVEL_DEFAULT_SUBSCRIBED,
    )
}

fn load_group_order_in_tx(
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

fn write_group_order_in_tx(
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

struct RunAccumulator {
    bm: RoaringBitmap,
    run: Option<(u32, u32)>,
}

impl RunAccumulator {
    fn new() -> Self {
        Self {
            bm: RoaringBitmap::new(),
            run: None,
        }
    }

    fn push(&mut self, target: &mut RoaringBitmap, val: u32) {
        match self.run {
            Some((s, e)) if val == e.saturating_add(1) => {
                self.run = Some((s, val));
            }
            Some((s, e)) => {
                if s == e {
                    target.insert(s);
                } else {
                    target.insert_range(s..=e);
                }
                self.run = Some((val, val));
            }
            None => self.run = Some((val, val)),
        }
    }

    fn finish(mut self, target: &mut RoaringBitmap) {
        if let Some((s, e)) = self.run.take() {
            if s == e {
                target.insert(s);
            } else {
                target.insert_range(s..=e);
            }
        }
    }

    fn push_only(&mut self, val: u32) {
        match self.run {
            Some((s, e)) if val == e.saturating_add(1) => {
                self.run = Some((s, val));
            }
            Some((s, e)) => {
                if s == e {
                    self.bm.insert(s);
                } else {
                    self.bm.insert_range(s..=e);
                }
                self.run = Some((val, val));
            }
            None => self.run = Some((val, val)),
        }
    }

    fn into_bitmap(mut self) -> RoaringBitmap {
        if let Some((s, e)) = self.run.take() {
            if s == e {
                self.bm.insert(s);
            } else {
                self.bm.insert_range(s..=e);
            }
        }
        self.bm
    }
}

fn persist_bitmap_global_marks_in_tx(
    tx: &Transaction<'_>,
    current: &GlobalMarks,
    set_bms: [RoaringBitmap; 4],
    clear_bms: [RoaringBitmap; 4],
) -> Result<BulkGlobalUpdate, StoreError> {
    let total_edits: u64 =
        set_bms.iter().map(RoaringBitmap::len).sum::<u64>()
            + clear_bms.iter().map(RoaringBitmap::len).sum::<u64>();
    if total_edits == 0 {
        return Ok(BulkGlobalUpdate::Journal(Vec::new()));
    }
    if total_edits <= 4096 {
        let sets: [Vec<u32>; 4] =
            std::array::from_fn(|i| set_bms[i].iter().collect());
        let clears: [Vec<u32>; 4] =
            std::array::from_fn(|i| clear_bms[i].iter().collect());
        return Ok(BulkGlobalUpdate::Journal(
            write_global_marks_journal_in_tx(tx, sets, clears)?,
        ));
    }
    let seq = read_marks_seq(tx)? + 1;
    let mut next_gm = current.clone();
    for kind in GlobalMarkKind::ALL {
        let idx = kind as usize;
        if !set_bms[idx].is_empty() {
            *next_gm.bitmap_mut(kind) |= &set_bms[idx];
        }
        if !clear_bms[idx].is_empty() {
            *next_gm.bitmap_mut(kind) -= &clear_bms[idx];
        }
    }
    next_gm.set_seq(seq);
    persist_global_marks_snapshot(tx, &next_gm)?;
    tx.execute(
        concat!(
            "INSERT INTO meta(key, value) ",
            "VALUES ('marks_seq', ?1) ",
            "ON CONFLICT(key) DO UPDATE SET ",
            "value = excluded.value",
        ),
        [seq],
    )?;
    Ok(BulkGlobalUpdate::Snapshot(next_gm))
}

enum BulkGlobalUpdate {
    Journal(PendingJournal),
    Snapshot(GlobalMarks),
}

fn insert_runs(bm: &mut RoaringBitmap, vals: &[u32]) {
    let mut i = 0;
    while i < vals.len() {
        let start = vals[i];
        let mut end = start;
        i += 1;
        while i < vals.len() && vals[i] == end.saturating_add(1) {
            end = vals[i];
            i += 1;
        }
        if start == end {
            bm.insert(start);
        } else {
            bm.insert_range(start..=end);
        }
    }
}

fn remove_runs(bm: &mut RoaringBitmap, vals: &[u32]) {
    let mut i = 0;
    while i < vals.len() {
        let start = vals[i];
        let mut end = start;
        i += 1;
        while i < vals.len() && vals[i] == end.saturating_add(1) {
            end = vals[i];
            i += 1;
        }
        if start == end {
            bm.remove(start);
        } else {
            bm.remove_range(start..=end);
        }
    }
}

fn persist_bulk_global_marks_in_tx(
    tx: &Transaction<'_>,
    current: &GlobalMarks,
    sets: [Vec<u32>; 4],
    clears: [Vec<u32>; 4],
) -> Result<BulkGlobalUpdate, StoreError> {
    let total_edits: usize = sets.iter().map(Vec::len).sum::<usize>()
        + clears.iter().map(Vec::len).sum::<usize>();
    if total_edits == 0 {
        return Ok(BulkGlobalUpdate::Journal(Vec::new()));
    }
    if total_edits <= 4096 {
        return Ok(BulkGlobalUpdate::Journal(
            write_global_marks_journal_in_tx(tx, sets, clears)?,
        ));
    }
    let seq = read_marks_seq(tx)? + 1;
    let mut next_gm = current.clone();
    for kind in GlobalMarkKind::ALL {
        let idx = kind as usize;
        if !sets[idx].is_empty() {
            insert_runs(next_gm.bitmap_mut(kind), &sets[idx]);
        }
        if !clears[idx].is_empty() {
            remove_runs(next_gm.bitmap_mut(kind), &clears[idx]);
        }
    }
    next_gm.set_seq(seq);
    persist_global_marks_snapshot(tx, &next_gm)?;
    tx.execute(
        concat!(
            "INSERT INTO meta(key, value) ",
            "VALUES ('marks_seq', ?1) ",
            "ON CONFLICT(key) DO UPDATE SET ",
            "value = excluded.value",
        ),
        [seq],
    )?;
    Ok(BulkGlobalUpdate::Snapshot(next_gm))
}

fn write_global_marks_journal_in_tx(
    tx: &Transaction<'_>,
    mut sets: [Vec<u32>; 4],
    mut clears: [Vec<u32>; 4],
) -> Result<PendingJournal, StoreError> {
    let mut seq = read_marks_seq(tx)?;
    let mut pending = Vec::new();
    let mut ins = tx.prepare_cached(concat!(
        "INSERT INTO global_marks_journal(seq, kind, op, aids) ",
        "VALUES (?1, ?2, ?3, ?4)"
    ))?;

    for kind in GlobalMarkKind::ALL {
        let idx = kind as usize;
        if !sets[idx].is_empty() {
            seq += 1;
            let blob = encode_aids_blob(&sets[idx]);
            ins.execute((
                seq,
                kind.as_i64(),
                JournalOp::Set as i64,
                &blob,
            ))?;
            pending.push((
                seq,
                kind,
                JournalOp::Set,
                std::mem::take(&mut sets[idx]),
            ));
        }
        if !clears[idx].is_empty() {
            seq += 1;
            let blob = encode_aids_blob(&clears[idx]);
            ins.execute((
                seq,
                kind.as_i64(),
                JournalOp::Clear as i64,
                &blob,
            ))?;
            pending.push((
                seq,
                kind,
                JournalOp::Clear,
                std::mem::take(&mut clears[idx]),
            ));
        }
    }

    if !pending.is_empty() {
        tx.execute(
            concat!(
                "INSERT INTO meta(key, value) ",
                "VALUES ('marks_seq', ?1) ",
                "ON CONFLICT(key) DO UPDATE SET ",
                "value = excluded.value",
            ),
            [seq],
        )?;
    }

    Ok(pending)
}

fn ensure_group_with_level_in_tx(
    tx: &Transaction<'_>,
    server_id: i64,
    name: &str,
    kind: i64,
    level: i64,
) -> Result<i64, StoreError> {
    tx.execute(
        concat!(
            "INSERT OR IGNORE INTO group_info(",
            "server, name, kind, level, pos",
            ") VALUES (?1, ?2, ?3, ?4, ",
            "COALESCE((SELECT MAX(pos) + 1 FROM group_info), 1))"
        ),
        (server_id, name, kind, level),
    )?;
    let id: i64 = tx.query_row(
        "SELECT id FROM group_info WHERE server = ?1 AND name = ?2",
        (server_id, name),
        |r| r.get(0),
    )?;
    Ok(id)
}

fn apply_marks_in_tx(
    tx: &Transaction<'_>,
    group: GroupId,
    nums: &[u32],
    op: MarkOp,
) -> Result<(MarkUpdateResult, HashSet<i64>), StoreError> {
    let (server_id, server_kind, epoch): (i64, String, i64) = tx
        .query_row(
            concat!(
                "SELECT f.server, a.kind, f.epoch ",
                "FROM group_info f JOIN server a ",
                "ON a.id = f.server WHERE f.id = ?1"
            ),
            [group.get()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .ok_or_else(|| {
            StoreError::NotFound(format!("group {}", group.get()))
        })?;

    let (kind, set_bit) = op.target();
    let (_, mut version, mut bm) =
        load_group_mark_bitmap(tx, group.get(), kind)?;

    for &n in nums {
        if set_bit {
            bm.insert(n);
        } else {
            bm.remove(n);
        }
    }
    version += 1;
    write_group_mark_bitmap(
        tx,
        group.get(),
        kind,
        epoch,
        version,
        &bm,
    )?;

    let unread = if kind == ArticleMark::Read {
        let new_unread =
            compute_group_unread(tx, group.get(), epoch, &bm)?;
        tx.execute(
            "UPDATE group_info SET unread = ?1 WHERE id = ?2",
            (new_unread, group.get()),
        )?;
        new_unread
    } else {
        tx.query_row(
            "SELECT unread FROM group_info WHERE id = ?1",
            [group.get()],
            |r| r.get(0),
        )?
    };

    let mut affected_aids = HashSet::new();
    if matches!(
        kind,
        ArticleMark::Read
            | ArticleMark::Ticked
            | ArticleMark::Dormant
    ) {
        let mut stmt = tx.prepare_cached(concat!(
            "SELECT aid FROM group_article ",
            "WHERE grp = ?1 AND epoch = ?2 AND artnum = ?3"
        ))?;
        for &n in nums {
            if let Some(aid) = stmt
                .query_row((group.get(), epoch, i64::from(n)), |r| {
                    r.get::<_, i64>(0)
                })
                .optional()?
            {
                affected_aids.insert(aid);
            }
        }
    }

    // Propagate Read/Unread marks across sibling NNTP groups sharing
    // an `aid` (crossposted via Xref), while keeping
    // IMAP and other servers strictly group-local.
    let mut xref: Vec<(i64, i64)> = Vec::new();
    if MarksPropagation::for_server_kind(&server_kind)
        .propagates_read_across_groups()
        && kind == ArticleMark::Read
        && !affected_aids.is_empty()
    {
        let mut sib_nums: HashMap<i64, (i64, Vec<u32>)> =
            HashMap::new();
        {
            let mut sib_stmt = tx.prepare_cached(concat!(
                "SELECT m.grp, f.epoch, m.artnum ",
                "FROM group_article m ",
                "JOIN group_info f ON f.id = m.grp ",
                "AND f.epoch = m.epoch ",
                "WHERE m.aid = ?1 AND f.server = ?2 ",
                "AND m.grp <> ?3"
            ))?;
            for &aid in &affected_aids {
                let rows = sib_stmt.query_map(
                    (aid, server_id, group.get()),
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    },
                )?;
                for row in rows {
                    let (sfid, sepoch, snum_i64) = row?;
                    if let Ok(snum) = u32::try_from(snum_i64) {
                        sib_nums
                            .entry(sfid)
                            .or_insert_with(|| (sepoch, Vec::new()))
                            .1
                            .push(snum);
                    }
                }
            }
        }

        for (sfid, (sepoch, snums)) in sib_nums {
            let (_, mut sver, mut sbm) =
                load_group_mark_bitmap(tx, sfid, ArticleMark::Read)?;
            for snum in snums {
                if set_bit {
                    sbm.insert(snum);
                } else {
                    sbm.remove(snum);
                }
            }
            sver += 1;
            write_group_mark_bitmap(
                tx,
                sfid,
                ArticleMark::Read,
                sepoch,
                sver,
                &sbm,
            )?;
            let sib_unread =
                compute_group_unread(tx, sfid, sepoch, &sbm)?;
            tx.execute(
                "UPDATE group_info SET unread = ?1 WHERE id = ?2",
                (sib_unread, sfid),
            )?;
            xref.push((sfid, sib_unread));
        }
    }

    Ok((
        MarkUpdateResult {
            group_id: group.get(),
            unread,
            version,
            affected_nums: nums.len(),
            xref,
        },
        affected_aids,
    ))
}

fn write_group_mark_bitmap(
    tx: &Transaction<'_>,
    group_id: i64,
    kind: ArticleMark,
    epoch: i64,
    version: i64,
    bm: &RoaringBitmap,
) -> Result<(), StoreError> {
    let blob = serialize_bitmap(bm)?;
    tx.execute(
        concat!(
            "INSERT INTO mark(",
            "grp, kind, epoch, bitmap, version",
            ") VALUES (?1, ?2, ?3, ?4, ?5) ",
            "ON CONFLICT(grp, kind) DO UPDATE SET ",
            "epoch = excluded.epoch, ",
            "bitmap = excluded.bitmap, ",
            "version = excluded.version",
        ),
        (group_id, kind as i64, epoch, blob, version),
    )?;
    Ok(())
}

fn write_sync_range_bitmap(
    tx: &Transaction<'_>,
    group_id: i64,
    kind: SyncRange,
    epoch: i64,
    version: i64,
    bm: &RoaringBitmap,
) -> Result<(), StoreError> {
    let blob = serialize_bitmap(bm)?;
    tx.execute(
        concat!(
            "INSERT INTO sync_range(",
            "grp, kind, epoch, bitmap, version",
            ") VALUES (?1, ?2, ?3, ?4, ?5) ",
            "ON CONFLICT(grp, kind) DO UPDATE SET ",
            "epoch = excluded.epoch, ",
            "bitmap = excluded.bitmap, ",
            "version = excluded.version",
        ),
        (group_id, kind as i64, epoch, blob, version),
    )?;
    Ok(())
}

fn upsert_pack_in_tx(
    tx: &Transaction<'_>,
    meta: &PackMetaUpdate,
) -> Result<(), StoreError> {
    tx.execute(
        concat!(
            "INSERT INTO pack(",
            "id, pool, generation, path, dict, level, state, ",
            "frames, bytes, live_frames, live_bytes, created, sealed",
            ") VALUES (",
            "?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13",
            ") ON CONFLICT(id) DO UPDATE SET ",
            "state = excluded.state, ",
            "frames = excluded.frames, ",
            "bytes = excluded.bytes, ",
            "live_frames = excluded.live_frames, ",
            "live_bytes = excluded.live_bytes, ",
            "sealed = COALESCE(excluded.sealed, pack.sealed)"
        ),
        (
            i64::from(meta.pack_id.get()),
            meta.pool,
            meta.generation,
            &meta.path,
            meta.dict_id,
            meta.level,
            meta.state,
            meta.frames,
            meta.bytes,
            meta.live_frames,
            meta.live_bytes,
            now_unix_secs(),
            meta.sealed,
        ),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;

    use nnus_pack::{PackDict, PackWriter, Pool, RecordKind};

    use super::*;
    use crate::StoreReader;

    #[test]
    fn cloned_store_writer_handles_share_single_writer_thread()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-writer-clone-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w1 = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let w2 = w1.clone();
        let sid = w1
            .ensure_server("nntp", "srv", "{}")
            .map_err(|e| e.to_string())?;
        drop(w1);
        let gid = w2
            .ensure_group(sid, "comp.test", 0)
            .map_err(|e| e.to_string())?;
        assert!(gid.get() > 0);
        w2.shutdown().map_err(|e| e.to_string())?;

        let rdr =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let v = rdr.verify().map_err(|e| e.to_string())?;
        assert!(v.ok);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn nntp_xref_read_propagates_while_imap_stays_group_local()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-store-xref-prop-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;

        // 1. NNTP server: crossposted article across g.a and g.b.
        let nntp_acc = w
            .ensure_server("nntp", "nntp-local", "{}")
            .map_err(|e| e.to_string())?;
        let row_a = OverviewRow::from_fields(
            "g.a",
            10,
            "Cross".to_owned(),
            "Alice".to_owned(),
            "",
            "<cross@nntp>",
            "bad-ref-token",
            Some(100),
            Some(5),
        )
        .ok_or_else(|| "row_a".to_owned())?;
        let row_b = OverviewRow::from_fields(
            "g.b",
            20,
            "Cross".to_owned(),
            "Alice".to_owned(),
            "",
            "<cross@nntp>",
            "",
            Some(100),
            Some(5),
        )
        .ok_or_else(|| "row_b".to_owned())?;
        let _ = w
            .import_overviews(nntp_acc, vec![row_a, row_b])
            .map_err(|e| e.to_string())?;

        // index_queue(op=1) must be enqueued on overview import.
        let iq_count: i64 = w
            .with_write_tx(|tx| {
                Ok(tx.query_row(
                    "SELECT count(*) FROM index_queue WHERE op = 1",
                    [],
                    |r| r.get(0),
                )?)
            })
            .map_err(|e| e.to_string())?;
        assert!(iq_count >= 1);

        let fa = w
            .ensure_group(nntp_acc, "g.a", 0)
            .map_err(|e| e.to_string())?;
        let fb = w
            .ensure_group(nntp_acc, "g.b", 0)
            .map_err(|e| e.to_string())?;

        // Marking read in g.a must propagate to g.b and set ReadAll.
        let _ = w
            .apply_marks(fa, vec![10], MarkOp::Read)
            .map_err(|e| e.to_string())?;
        let gm = w.global_marks().map_err(|e| e.to_string())?;
        assert_eq!(gm.bitmap(GlobalMarkKind::ReadAll).len(), 1);

        // 2. IMAP server: same aid in INBOX and Archive stays local.
        let imap_acc = w
            .ensure_server("imap", "imap-main", "{}")
            .map_err(|e| e.to_string())?;
        let fin = w
            .ensure_group(imap_acc, "INBOX", 1)
            .map_err(|e| e.to_string())?;
        let far = w
            .ensure_group(imap_acc, "Archive", 1)
            .map_err(|e| e.to_string())?;
        let aid_im = w
            .insert_message_with_hash(
                mid_hash("m@imap"),
                "m@imap",
                Some("Mail"),
                Some("Bob"),
                Some(1_766_700_000),
                1,
            )
            .map_err(|e| e.to_string())?;
        w.add_group_article(fin, Epoch::new(0), 1, aid_im, 0)
            .map_err(|e| e.to_string())?;
        w.add_group_article(far, Epoch::new(0), 2, aid_im, 0)
            .map_err(|e| e.to_string())?;
        let _ = w
            .apply_marks(fin, vec![1], MarkOp::Read)
            .map_err(|e| e.to_string())?;
        // Archive copy stays unread -> ReadAll must NOT have aid_im.
        let gm2 = w.global_marks().map_err(|e| e.to_string())?;
        assert!(
            !gm2.bitmap(GlobalMarkKind::ReadAll)
                .contains(aid_im.get() as u32)
        );

        // 3. mark_group_ranges writes to sync_range independently of
        //    user article marks (ArticleMark vs SyncRange split).
        w.mark_group_ranges(fa, SyncRange::OvSynced, vec![(1, 5)])
            .map_err(|e| e.to_string())?;

        // 4. add_group_article ON CONFLICT updates displaced old_aid.
        let aid_old = w
            .insert_message_with_hash(
                mid_hash("old@imap"),
                "old@imap",
                Some("Old"),
                Some("Bob"),
                Some(1_766_700_001),
                1,
            )
            .map_err(|e| e.to_string())?;
        let aid_new = w
            .insert_message_with_hash(
                mid_hash("new@imap"),
                "new@imap",
                Some("New"),
                Some("Bob"),
                Some(1_766_700_002),
                1,
            )
            .map_err(|e| e.to_string())?;
        w.add_group_article(fin, Epoch::new(0), 99, aid_old, 1)
            .map_err(|e| e.to_string())?;
        assert!(
            w.global_marks()
                .map_err(|e| e.to_string())?
                .bitmap(GlobalMarkKind::ReadAll)
                .contains(aid_old.get() as u32)
        );
        w.add_group_article(fin, Epoch::new(0), 99, aid_new, 0)
            .map_err(|e| e.to_string())?;
        assert!(
            !w.global_marks()
                .map_err(|e| e.to_string())?
                .bitmap(GlobalMarkKind::ReadAll)
                .contains(aid_old.get() as u32)
        );

        let fb_unread: i64 = w
            .with_write_tx(move |tx| {
                Ok(tx.query_row(
                    "SELECT unread FROM group_info WHERE id = ?1",
                    [fb.get()],
                    |r| r.get(0),
                )?)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(fb_unread, 0);

        w.shutdown().map_err(|e| e.to_string())?;

        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let v = r.verify().map_err(|e| e.to_string())?;
        assert!(v.ok, "verify failed: {v:?}");
        assert_eq!(v.unread_mismatches, 0);
        assert!(v.global_marks_exact);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn startup_recovery_repairs_dictionary_open_packfile()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-store-recovery-dict-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let samples: Vec<Vec<u8>> = (0..32)
            .map(|i| {
                format!("From: u{i}@ex\r\n\r\nbody sample {i}\r\n")
                    .into_bytes()
            })
            .collect();
        let dict = PackDict::train(1, "cache", &samples, 16_384)
            .map_err(|e| e.to_string())?;
        let dict_path = dir.join("cache.zdict");
        fs::write(&dict_path, dict.bytes())
            .map_err(|e| e.to_string())?;

        let pack_path = dir.join("pack-00000001.nnpk");
        let pid = PackId::new(1).map_err(|e| e.to_string())?;
        let mut pw = PackWriter::create(
            &pack_path,
            Pool::Cache,
            pid,
            Some(&dict),
        )
        .map_err(|e| e.to_string())?;
        let rec = pw
            .append(Aid::new(1), RecordKind::ArticleRaw, &samples[0])
            .map_err(|e| e.to_string())?;
        pw.sync().map_err(|e| e.to_string())?;
        let clean_len = pw.current_offset();
        drop(pw);

        // Append torn trailing garbage bytes.
        {
            let mut f = OpenOptions::new()
                .append(true)
                .open(&pack_path)
                .map_err(|e| e.to_string())?;
            f.write_all(&[0xDEu8; 19]).map_err(|e| e.to_string())?;
        }

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        w.ensure_zdict_row(
            1,
            "cache",
            &[1u8; 32],
            &dict_path.display().to_string(),
            32,
        )
        .map_err(|e| e.to_string())?;
        w.upsert_pack_meta(PackMetaUpdate {
            pack_id: pid,
            pool: Pool::Cache as i64,
            generation: 1,
            path: pack_path.display().to_string(),
            dict_id: 1,
            level: 3,
            state: 0,
            frames: 2,
            bytes: (clean_len + 19) as i64,
            live_frames: 2,
            live_bytes: i64::from(rec.comp_len),
            sealed: None,
        })
        .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;

        // Reopen triggers startup recovery with dictionary loaded.
        let w2 = StoreWriter::open_with_pack_repair(
            &db,
            Some(Arc::new(nnus_pack::PackFsckRepairer)),
        )
        .map_err(|e| e.to_string())?;
        let rep = w2.recovery_report();
        assert_eq!(rep.open_packs_checked, 1);
        assert_eq!(rep.open_packs_repaired, 1);
        let (frames, bytes, live_bytes): (i64, i64, i64) = w2
            .with_write_tx(|tx| {
                Ok(tx.query_row(
                    concat!(
                        "SELECT frames, bytes, live_bytes ",
                        "FROM pack WHERE id = 1"
                    ),
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(frames, 1);
        assert_eq!(bytes, clean_len as i64);
        assert!(live_bytes <= bytes);
        w2.shutdown().map_err(|e| e.to_string())?;

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn startup_recovery_handles_fresh_open_pack_and_uncommitted_seal()
    -> Result<(), String> {
        use nnus_pack::{
            PackDict, PackError, PackWriter, Pool, RecordKind,
        };

        let dir = std::env::temp_dir().join(format!(
            "nnus-recovery-fresh-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        // 1. PackWriter::create flushes 64-byte header immediately so
        //    crash before first sync never leaves a 0-byte file.
        let p1 = dir.join("pk-000001.nnpk");
        let pid1 = PackId::new(1).map_err(|e| e.to_string())?;
        let pw1 = PackWriter::create(&p1, Pool::Cache, pid1, None)
            .map_err(|e| e.to_string())?;
        assert_eq!(
            fs::metadata(&p1).map_err(|e| e.to_string())?.len(),
            64
        );
        // Simulate SIGKILL (drop without calling sync).
        drop(pw1);

        // 2. PackWriter rejects dict_id == 0.
        let bad_dict = PackDict::from_bytes(0, "bad", vec![1u8; 64]);
        let p_bad = dir.join("bad.nnpk");
        assert!(matches!(
            PackWriter::create(
                &p_bad,
                Pool::Cache,
                pid1,
                Some(&bad_dict)
            ),
            Err(PackError::InvalidDictId)
        ));

        // 3. Sealed on disk before SQLite state=1 commit reconciles.
        let p2 = dir.join("pk-000002.nnpk");
        let pid2 = PackId::new(2).map_err(|e| e.to_string())?;
        let mut pw2 =
            PackWriter::create(&p2, Pool::Cache, pid2, None)
                .map_err(|e| e.to_string())?;
        let _ = pw2
            .append(Aid::new(1), RecordKind::ArticleRaw, b"hello\r\n")
            .map_err(|e| e.to_string())?;
        let seal_rep = pw2.seal().map_err(|e| e.to_string())?;

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
            .map_err(|e| e.to_string())?;
        // register_zdict must reject sentinel zero hash and assign
        // positive IDs for real dictionaries.
        assert!(matches!(
            w.register_zdict("cache", [0u8; 32], "/tmp/d", 10),
            Err(StoreError::InvalidInput(_))
        ));
        let did = w
            .register_zdict("cache", [7u8; 32], "/tmp/d", 10)
            .map_err(|e| e.to_string())?;
        assert!(did >= 1);

        w.upsert_pack_meta(PackMetaUpdate {
            pack_id: pid1,
            pool: Pool::Cache as i64,
            generation: 1,
            path: p1.display().to_string(),
            dict_id: 0,
            level: 3,
            state: 0,
            frames: 0,
            bytes: 64,
            live_frames: 0,
            live_bytes: 0,
            sealed: None,
        })
        .map_err(|e| e.to_string())?;
        w.upsert_pack_meta(PackMetaUpdate {
            pack_id: pid2,
            pool: Pool::Cache as i64,
            generation: 1,
            path: p2.display().to_string(),
            dict_id: 0,
            level: 3,
            state: 0,
            frames: 1,
            bytes: seal_rep.file_size as i64,
            live_frames: 1,
            live_bytes: 100,
            sealed: None,
        })
        .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;

        let w2 = StoreWriter::open_with_pack_repair(
            &db,
            Some(Arc::new(nnus_pack::PackFsckRepairer)),
        )
        .map_err(|e| e.to_string())?;
        let st2: i64 = w2
            .with_write_tx(|tx| {
                Ok(tx.query_row(
                    "SELECT state FROM pack WHERE id = 2",
                    [],
                    |r| r.get(0),
                )?)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(
            st2, 1,
            "recovery must reconcile sealed pack to state=1"
        );
        w2.shutdown().map_err(|e| e.to_string())?;

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn epoch_rotation_isolates_marks_and_delete_cleans_keywords()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-epoch-marks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let acct = w
            .ensure_server("imap", "mail", "{}")
            .map_err(|e| e.to_string())?;
        let gid = w
            .ensure_group(acct, "INBOX", 0)
            .map_err(|e| e.to_string())?;
        let a1 = w
            .insert_message_with_hash(
                101,
                "m1@ex",
                Some("One"),
                Some("A"),
                Some(1000),
                1,
            )
            .map_err(|e| e.to_string())?;
        w.add_group_article(gid, Epoch::new(0), 1, a1, 0)
            .map_err(|e| e.to_string())?;
        w.with_write_tx(move |tx| {
            tx.execute(
                concat!(
                    "INSERT INTO keyword(id, server, name) ",
                    "VALUES (1, ?1, '$Important')"
                ),
                [acct.get()],
            )?;
            tx.execute(
                concat!(
                    "INSERT INTO group_article_kw(",
                    "grp, epoch, artnum, kw",
                    ") VALUES (?1, 0, 1, 1)"
                ),
                [gid.get()],
            )?;
            Ok(())
        })
        .map_err(|e| e.to_string())?;
        w.apply_marks(gid, vec![1], MarkOp::Read)
            .map_err(|e| e.to_string())?;
        assert!(
            w.global_marks()
                .map_err(|e| e.to_string())?
                .bitmap(GlobalMarkKind::ReadAll)
                .contains(a1.get() as u32)
        );

        let del_n = w
            .delete_group_articles(gid, Epoch::new(0), vec![1])
            .map_err(|e| e.to_string())?;
        assert_eq!(del_n, 1);
        let kw_left: i64 = w
            .with_write_tx(|tx| {
                Ok(tx.query_row(
                    "SELECT COUNT(*) FROM group_article_kw",
                    [],
                    |r| r.get(0),
                )?)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(kw_left, 0);

        w.rotate_group_epoch(gid, Epoch::new(1))
            .map_err(|e| e.to_string())?;
        let a2 = w
            .insert_message_with_hash(
                102,
                "m2@ex",
                Some("Two"),
                Some("B"),
                Some(2000),
                1,
            )
            .map_err(|e| e.to_string())?;
        w.add_group_article(gid, Epoch::new(1), 1, a2, 0)
            .map_err(|e| e.to_string())?;
        assert!(
            !w.global_marks()
                .map_err(|e| e.to_string())?
                .bitmap(GlobalMarkKind::ReadAll)
                .contains(a2.get() as u32),
            "old epoch Read mark leaked into new epoch"
        );
        let unread: i64 = w
            .with_write_tx(move |tx| {
                Ok(tx.query_row(
                    "SELECT unread FROM group_info WHERE id = ?1",
                    [gid.get()],
                    |r| r.get(0),
                )?)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(unread, 1);
        w.shutdown().map_err(|e| e.to_string())?;

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn startup_recovery_marks_zero_byte_pack_dead_and_reconciles()
    -> Result<(), String> {
        use nnus_pack::{PackWriter, Pool, RecordKind};

        let dir = std::env::temp_dir().join(format!(
            "nnus-recovery-dead-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        // Pack 1: 0-byte unreferenced open file -> recovery must mark
        // dead (`PACK_STATE_DEAD`) and remove from disk.
        let p1 = dir.join("pk-000001.nnpk");
        fs::write(&p1, b"").map_err(|e| e.to_string())?;
        let pid1 = PackId::new(1).map_err(|e| e.to_string())?;

        // Pack 2: valid open pack with 2 synced frames whose
        // SQLite row was still at frames=0, bytes=64 before crash.
        let p2 = dir.join("pk-000002.nnpk");
        let pid2 = PackId::new(2).map_err(|e| e.to_string())?;
        let mut pw2 =
            PackWriter::create(&p2, Pool::Cache, pid2, None)
                .map_err(|e| e.to_string())?;
        let _ = pw2
            .append(Aid::new(1), RecordKind::ArticleRaw, b"a\r\n")
            .map_err(|e| e.to_string())?;
        let _ = pw2
            .append(Aid::new(2), RecordKind::ArticleRaw, b"b\r\n")
            .map_err(|e| e.to_string())?;
        pw2.sync().map_err(|e| e.to_string())?;
        let disk_len2 = pw2.current_offset() as i64;
        drop(pw2);

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
            .map_err(|e| e.to_string())?;
        w.upsert_pack_meta(PackMetaUpdate {
            pack_id: pid1,
            pool: Pool::Cache as i64,
            generation: 1,
            path: p1.display().to_string(),
            dict_id: 0,
            level: 3,
            state: 0,
            frames: 0,
            bytes: 0,
            live_frames: 0,
            live_bytes: 0,
            sealed: None,
        })
        .map_err(|e| e.to_string())?;
        w.upsert_pack_meta(PackMetaUpdate {
            pack_id: pid2,
            pool: Pool::Cache as i64,
            generation: 1,
            path: p2.display().to_string(),
            dict_id: 0,
            level: 3,
            state: 0,
            frames: 0,
            bytes: 64,
            live_frames: 0,
            live_bytes: 0,
            sealed: None,
        })
        .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;

        let w2 = StoreWriter::open_with_pack_repair(
            &db,
            Some(Arc::new(nnus_pack::PackFsckRepairer)),
        )
        .map_err(|e| e.to_string())?;
        assert!(!p1.exists(), "0-byte unreferenced pack not removed");
        let (st1, frames2, bytes2): (i64, i64, i64) = w2
            .with_write_tx(|tx| {
                let s1: i64 = tx.query_row(
                    "SELECT state FROM pack WHERE id = 1",
                    [],
                    |r| r.get(0),
                )?;
                let (f2, b2): (i64, i64) = tx.query_row(
                    "SELECT frames, bytes FROM pack WHERE id = 2",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                Ok((s1, f2, b2))
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(st1, 3, "0-byte pack must be marked dead (3)");
        assert_eq!(frames2, 2, "synced frames not reconciled");
        assert_eq!(bytes2, disk_len2, "pack bytes not reconciled");
        w2.shutdown().map_err(|e| e.to_string())?;

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn group_article_displacement_clears_marks_and_enqueues_reindex()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-disp-idx-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let acct = w
            .ensure_server("imap", "mail", "{}")
            .map_err(|e| e.to_string())?;
        let gid = w
            .ensure_group(acct, "INBOX", 0)
            .map_err(|e| e.to_string())?;
        let a_old = w
            .insert_message_with_hash(
                mid_hash("old@ex"),
                "old@ex",
                Some("Old"),
                Some("A"),
                Some(1000),
                1,
            )
            .map_err(|e| e.to_string())?;
        let a_new = w
            .insert_message_with_hash(
                mid_hash("new@ex"),
                "new@ex",
                Some("New"),
                Some("B"),
                Some(2000),
                1,
            )
            .map_err(|e| e.to_string())?;

        // Attach a_old as Read + Expirable + keyword at num=99.
        w.add_group_article(gid, Epoch::new(0), 99, a_old, 1)
            .map_err(|e| e.to_string())?;
        w.apply_marks(gid, vec![99], MarkOp::Expirable)
            .map_err(|e| e.to_string())?;
        w.with_write_tx(move |tx| {
            tx.execute(
                concat!(
                    "INSERT INTO keyword(id, server, name) ",
                    "VALUES (1, ?1, '$Star')"
                ),
                [acct.get()],
            )?;
            tx.execute(
                concat!(
                    "INSERT INTO group_article_kw(",
                    "grp, epoch, artnum, kw",
                    ") VALUES (?1, 0, 99, 1)"
                ),
                [gid.get()],
            )?;
            tx.execute("DELETE FROM index_queue", [])?;
            Ok(())
        })
        .map_err(|e| e.to_string())?;

        // Displace num=99 with a_new (sflags=0, unread).
        w.add_group_article(gid, Epoch::new(0), 99, a_new, 0)
            .map_err(|e| e.to_string())?;

        let gm = w.global_marks().map_err(|e| e.to_string())?;
        assert!(
            !gm.bitmap(GlobalMarkKind::ReadAll)
                .contains(a_new.get() as u32),
            "displaced Read mark leaked onto a_new"
        );
        let (unread, kw_cnt, iq_cnt, exp_still_set): (
            i64,
            i64,
            i64,
            bool,
        ) = w
            .with_write_tx(move |tx| {
                let u: i64 = tx.query_row(
                    "SELECT unread FROM group_info WHERE id = ?1",
                    [gid.get()],
                    |r| r.get(0),
                )?;
                let k: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM group_article_kw",
                    [],
                    |r| r.get(0),
                )?;
                let q: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM index_queue",
                    [],
                    |r| r.get(0),
                )?;
                let (_, _, exp_bm) = load_group_mark_bitmap(
                    tx,
                    gid.get(),
                    ArticleMark::Expirable,
                )?;
                Ok((u, k, q, exp_bm.contains(99)))
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(unread, 1);
        assert_eq!(kw_cnt, 0);
        assert!(!exp_still_set, "displaced Expirable mark leaked");
        assert!(iq_cnt >= 2, "expected index_queue for both aids");

        // Rotating epoch clears server/overview watermarks and
        // enqueues index_queue updates for deactivated rows.
        w.update_group_watermarks(
            gid,
            Some(1),
            Some(100),
            Some(100),
            Some(1),
            Some(100),
        )
        .map_err(|e| e.to_string())?;
        w.with_write_tx(|tx| {
            tx.execute("DELETE FROM index_queue", [])?;
            Ok(())
        })
        .map_err(|e| e.to_string())?;
        w.rotate_group_epoch(gid, Epoch::new(1))
            .map_err(|e| e.to_string())?;
        let (srv_lo, srv_hi, srv_cnt, ov_low, ov_high, iq_rot): (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            Option<i64>,
            i64,
            i64,
        ) = w
            .with_write_tx(move |tx| {
                let (sl, sh, sc, ol, oh) = tx.query_row(
                    concat!(
                        "SELECT active_low, active_high, ",
                        "active_count, ov_low, ov_high ",
                        "FROM group_info WHERE id = ?1"
                    ),
                    [gid.get()],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                        ))
                    },
                )?;
                let iq: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM index_queue",
                    [],
                    |r| r.get(0),
                )?;
                Ok((sl, sh, sc, ol, oh, iq))
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(srv_lo, None);
        assert_eq!(srv_hi, None);
        assert_eq!(srv_cnt, None);
        assert_eq!(ov_low, None);
        assert_eq!(ov_high, 0);
        assert!(iq_rot >= 1, "rotate_group_epoch missed index_queue");

        // Remap epoch clears server/overview watermarks and enqueues
        // index_queue for dropped/added group_articles.
        w.add_group_article(gid, Epoch::new(1), 5, a_old, 0)
            .map_err(|e| e.to_string())?;
        w.update_group_watermarks(
            gid,
            Some(5),
            Some(50),
            Some(46),
            Some(5),
            Some(50),
        )
        .map_err(|e| e.to_string())?;
        w.with_write_tx(|tx| {
            tx.execute("DELETE FROM index_queue", [])?;
            Ok(())
        })
        .map_err(|e| e.to_string())?;
        let _ = w
            .remap_group_epoch(
                gid,
                Epoch::new(2),
                vec![(1, "<new@ex>".to_owned())],
            )
            .map_err(|e| e.to_string())?;
        let (r_sl, r_sh, r_sc, r_iq): (
            Option<i64>,
            Option<i64>,
            Option<i64>,
            i64,
        ) = w
            .with_write_tx(move |tx| {
                let (sl, sh, sc) = tx.query_row(
                    concat!(
                        "SELECT active_low, active_high, ",
                        "active_count ",
                        "FROM group_info WHERE id = ?1"
                    ),
                    [gid.get()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?;
                let iq: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM index_queue",
                    [],
                    |r| r.get(0),
                )?;
                Ok((sl, sh, sc, iq))
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(r_sl, None);
        assert_eq!(r_sh, None);
        assert_eq!(r_sc, None);
        assert_eq!(r_iq, 2, "remap missed dropped/added index_queue");

        w.shutdown().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn forgotten_messages_skip_reindex_and_restore_on_reimport()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-forgotten-iq-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let acct = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let row1 = OverviewRow::from_fields(
            "g.one",
            1,
            "Original Subject".to_owned(),
            "Alice <a@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:00:00 +0000",
            "<fg@ex>",
            "",
            Some(100),
            Some(5),
        )
        .ok_or_else(|| "bad overview row1".to_owned())?;
        let _ = w
            .import_overviews(acct, vec![row1])
            .map_err(|e| e.to_string())?;

        // Transition message to Forgotten (xflags |= 4, NULL headers)
        // and drain index_queue.
        let gid1: GroupId = w
            .with_write_tx(|tx| {
                tx.execute(
                    concat!(
                        "UPDATE article SET xflags = xflags | 4, ",
                        "subject = NULL, author = NULL, refs = NULL ",
                        "WHERE mid = 'fg@ex'"
                    ),
                    [],
                )?;
                tx.execute("DELETE FROM index_queue", [])?;
                let id: i64 = tx.query_row(
                    "SELECT id FROM group_info WHERE name = 'g.one'",
                    [],
                    |r| r.get(0),
                )?;
                Ok(GroupId::new(id))
            })
            .map_err(|e| e.to_string())?;

        // Epoch rotation touching a forgotten row must NOT enqueue
        // `index_queue(op = 1)` with NULL headers.
        w.rotate_group_epoch(gid1, Epoch::new(1))
            .map_err(|e| e.to_string())?;
        let iq_after_rot: i64 = w
            .with_write_tx(|tx| {
                Ok(tx.query_row(
                    "SELECT COUNT(*) FROM index_queue",
                    [],
                    |r| r.get(0),
                )?)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(
            iq_after_rot, 0,
            "forgotten row with NULL headers leaked into index_queue"
        );

        // Crossposted overview re-import restores headers, clears
        // xflags.forgotten, and enqueues exactly one op=1 entry.
        let row2 = OverviewRow::from_fields(
            "g.two",
            7,
            "Restored Subject".to_owned(),
            "Alice <a@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:00:00 +0000",
            "<fg@ex>",
            "",
            Some(100),
            Some(5),
        )
        .ok_or_else(|| "bad overview row2".to_owned())?;
        let _ = w
            .import_overviews(acct, vec![row2])
            .map_err(|e| e.to_string())?;
        let (xflags, subj, iq_after_reimport): (
            i64,
            Option<String>,
            i64,
        ) = w
            .with_write_tx(move |tx| {
                let (xf, sj): (i64, Option<String>) = tx.query_row(
                    concat!(
                        "SELECT xflags, subject FROM article ",
                        "WHERE mid = 'fg@ex'"
                    ),
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let iq: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM index_queue WHERE op = 1",
                    [],
                    |r| r.get(0),
                )?;
                Ok((xf, sj, iq))
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(xflags & (1 << 2), 0);
        assert_eq!(subj.as_deref(), Some("Restored Subject"));
        assert_eq!(iq_after_reimport, 1);

        w.shutdown().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn import_overviews_crosspost_forgotten_clears_read_all()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-forgotten-crosspost-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let acct = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let row1 = OverviewRow::from_fields(
            "g.one",
            1,
            "Original Subject".to_owned(),
            "Alice <a@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:00:00 +0000",
            "<fg-read@ex>",
            "",
            Some(100),
            Some(5),
        )
        .ok_or_else(|| "bad overview row1".to_owned())?;
        let _ = w
            .import_overviews(acct, vec![row1])
            .map_err(|e| e.to_string())?;

        let (gid1, aid): (GroupId, Aid) = w
            .with_write_tx(|tx| {
                let gid: i64 = tx.query_row(
                    "SELECT id FROM group_info WHERE name = 'g.one'",
                    [],
                    |r| r.get(0),
                )?;
                let id: i64 = tx.query_row(
                    "SELECT id FROM article WHERE mid = 'fg-read@ex'",
                    [],
                    |r| r.get(0),
                )?;
                Ok((GroupId::new(gid), Aid::new(id)))
            })
            .map_err(|e| e.to_string())?;

        // Mark read in g.one -> ReadAll must contain aid.
        let _ = w
            .apply_marks(gid1, vec![1], MarkOp::Read)
            .map_err(|e| e.to_string())?;
        assert!(
            w.global_marks()
                .map_err(|e| e.to_string())?
                .bitmap(GlobalMarkKind::ReadAll)
                .contains(aid.get() as u32)
        );

        // Transition message to Forgotten (state=1, xflags |= 4).
        w.with_write_tx(move |tx| {
            tx.execute(
                concat!(
                    "UPDATE article SET xflags = xflags | 4, ",
                    "subject = NULL, author = NULL, refs = NULL ",
                    "WHERE id = ?1"
                ),
                [aid.get()],
            )?;
            tx.execute("DELETE FROM index_queue", [])?;
            Ok(())
        })
        .map_err(|e| e.to_string())?;

        // Crosspost an unread copy into g.two: must restore headers,
        // write index_queue(op=1), and clear global_marks[ReadAll].
        let row2 = OverviewRow::from_fields(
            "g.two",
            7,
            "Restored Crosspost".to_owned(),
            "Alice <a@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:00:00 +0000",
            "<fg-read@ex>",
            "",
            Some(100),
            Some(5),
        )
        .ok_or_else(|| "bad overview row2".to_owned())?;
        let _ = w
            .import_overviews(acct, vec![row2])
            .map_err(|e| e.to_string())?;

        assert!(
            !w.global_marks()
                .map_err(|e| e.to_string())?
                .bitmap(GlobalMarkKind::ReadAll)
                .contains(aid.get() as u32),
            "ReadAll must clear after unread crosspost"
        );
        let (xflags, subj, iq_ops): (i64, Option<String>, Vec<i64>) =
            w.with_write_tx(move |tx| {
                let (xf, sj): (i64, Option<String>) = tx.query_row(
                    concat!(
                        "SELECT xflags, subject FROM article ",
                        "WHERE id = ?1"
                    ),
                    [aid.get()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let mut stmt = tx.prepare(concat!(
                    "SELECT op FROM index_queue ",
                    "WHERE aid = ?1 ORDER BY seq"
                ))?;
                let ops: Vec<i64> = stmt
                    .query_map([aid.get()], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                Ok((xf, sj, ops))
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(xflags & (1 << 2), 0);
        assert_eq!(subj.as_deref(), Some("Restored Crosspost"));
        assert_eq!(iq_ops, vec![1]);

        w.shutdown().map_err(|e| e.to_string())?;
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let v = r.verify().map_err(|e| e.to_string())?;
        assert!(v.ok, "verify failed: {:?}", v.errors);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn import_overviews_sparse_upgrade_enqueues_and_keeps_unread()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-sparse-iq-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let acct = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let created = w
            .ensure_sparse(vec!["ph-upg@ex".to_owned()])
            .map_err(|e| e.to_string())?;
        assert_eq!(created, 1);

        let aid: Aid = w
            .with_write_tx(|tx| {
                tx.execute(
                    concat!(
                        "UPDATE article SET xflags = xflags | 1 ",
                        "WHERE mid = 'ph-upg@ex'"
                    ),
                    [],
                )?;
                let id: i64 = tx.query_row(
                    "SELECT id FROM article WHERE mid = 'ph-upg@ex'",
                    [],
                    |r| r.get(0),
                )?;
                Ok(Aid::new(id))
            })
            .map_err(|e| e.to_string())?;

        let row = OverviewRow::from_fields(
            "g.one",
            3,
            "Referred Sparse".to_owned(),
            "Bob <b@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:05:00 +0000",
            "<ph-upg@ex>",
            "",
            Some(120),
            Some(6),
        )
        .ok_or_else(|| "bad overview row".to_owned())?;
        let _ = w
            .import_overviews(acct, vec![row])
            .map_err(|e| e.to_string())?;

        assert!(
            !w.global_marks()
                .map_err(|e| e.to_string())?
                .bitmap(GlobalMarkKind::ReadAll)
                .contains(aid.get() as u32),
            "upgraded unread sparse must not be in ReadAll"
        );
        let (state, xflags, subj, author, iq_ops): (
            i64,
            i64,
            Option<String>,
            Option<String>,
            Vec<i64>,
        ) = w
            .with_write_tx(move |tx| {
                let row: (i64, i64, Option<String>, Option<String>) =
                    tx.query_row(
                        concat!(
                            "SELECT state, xflags, subject, author ",
                            "FROM article WHERE id = ?1"
                        ),
                        [aid.get()],
                        |r| {
                            Ok((
                                r.get(0)?,
                                r.get(1)?,
                                r.get(2)?,
                                r.get(3)?,
                            ))
                        },
                    )?;
                let mut stmt = tx.prepare(concat!(
                    "SELECT op FROM index_queue ",
                    "WHERE aid = ?1 ORDER BY seq"
                ))?;
                let ops: Vec<i64> = stmt
                    .query_map([aid.get()], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                Ok((row.0, row.1, row.2, row.3, ops))
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(state, 1);
        assert_eq!(xflags & XFLAG_REMOTE_ABSENT, 0);
        assert_eq!(subj.as_deref(), Some("Referred Sparse"));
        assert_eq!(author.as_deref(), Some("Bob <b@ex>"));
        assert_eq!(iq_ops, vec![1]);

        w.shutdown().map_err(|e| e.to_string())?;
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let v = r.verify().map_err(|e| e.to_string())?;
        assert!(v.ok, "verify failed: {:?}", v.errors);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn forgotten_excluded_from_batch_fetch_and_included_in_refer()
    -> Result<(), String> {
        use crate::reader::FetchSelector;

        let dir = std::env::temp_dir().join(format!(
            "nnus-forgotten-fetch-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let acct = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let r1 = OverviewRow::from_fields(
            "g.one",
            1,
            "Forgotten Subject".to_owned(),
            "Alice <a@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:00:00 +0000",
            "<fg-body@ex>",
            "",
            Some(100),
            Some(5),
        )
        .ok_or_else(|| "bad row 1".to_owned())?;
        let r2 = OverviewRow::from_fields(
            "g.one",
            2,
            "Normal Subject".to_owned(),
            "Bob <b@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:01:00 +0000",
            "<norm-body@ex>",
            "",
            Some(120),
            Some(6),
        )
        .ok_or_else(|| "bad row 2".to_owned())?;
        let _ = w
            .import_overviews(acct, vec![r1, r2])
            .map_err(|e| e.to_string())?;

        let (gid, fg_aid, norm_aid): (GroupId, Aid, Aid) = w
            .with_write_tx(|tx| {
                let gid: i64 = tx.query_row(
                    "SELECT id FROM group_info WHERE name = 'g.one'",
                    [],
                    |r| r.get(0),
                )?;
                let fg: i64 = tx.query_row(
                    "SELECT id FROM article WHERE mid = 'fg-body@ex'",
                    [],
                    |r| r.get(0),
                )?;
                let nm: i64 = tx.query_row(
                    concat!(
                        "SELECT id FROM article ",
                        "WHERE mid = 'norm-body@ex'"
                    ),
                    [],
                    |r| r.get(0),
                )?;
                tx.execute(
                    concat!(
                        "UPDATE article SET xflags = xflags | 4, ",
                        "subject = NULL, author = NULL, refs = NULL ",
                        "WHERE id = ?1"
                    ),
                    [fg],
                )?;
                tx.execute("DELETE FROM index_queue", [])?;
                Ok((GroupId::new(gid), Aid::new(fg), Aid::new(nm)))
            })
            .map_err(|e| e.to_string())?;

        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        for sel in [
            FetchSelector::Recent(10),
            FetchSelector::All,
            FetchSelector::Aids(vec![fg_aid, norm_aid]),
        ] {
            let targets = reader
                .pending_body_targets(gid, &sel)
                .map_err(|e| e.to_string())?;
            assert_eq!(
                targets.len(),
                1,
                "forgotten row leaked into {sel:?}: {targets:?}"
            );
            assert_eq!(targets[0].aid, norm_aid);
        }

        // Refer ancestor chain must include the forgotten row itself.
        let chain = reader
            .sparse_ancestor_chain(fg_aid, 16)
            .map_err(|e| e.to_string())?;
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].aid, fg_aid);
        drop(reader);

        // Even if called directly, record_fetched_bodies must refuse
        // to promote a Forgotten row without header restoration.
        let loc = PackLoc::new(
            nnus_core::PackId::new(1).map_err(|e| e.to_string())?,
            64,
        )
        .map_err(|e| e.to_string())?;
        let changed = w
            .record_fetched_bodies(
                vec![FetchedBodyUpdate {
                    aid: fg_aid,
                    loc,
                    body_h: [0xAB; 16],
                    bytes: 100,
                    mime_class: Some(0),
                    extra: None,
                }],
                None,
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(
            changed, 0,
            "record_fetched_bodies mutated forgotten"
        );

        let (st, xf, loc_raw, iq_cnt): (i64, i64, Option<i64>, i64) =
            w.with_write_tx(move |tx| {
                let (s, x, l): (i64, i64, Option<i64>) = tx
                    .query_row(
                        concat!(
                            "SELECT state, xflags, loc ",
                            "FROM article WHERE id = ?1"
                        ),
                        [fg_aid.get()],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )?;
                let iq: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM index_queue",
                    [],
                    |r| r.get(0),
                )?;
                Ok((s, x, l, iq))
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(st, 1);
        assert_eq!(xf & (1 << 2), 1 << 2);
        assert!(loc_raw.is_none());
        assert_eq!(iq_cnt, 0);

        w.shutdown().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn store_open_rejects_empty_path() {
        let w_err = StoreWriter::open(Path::new(""));
        assert!(matches!(w_err, Err(StoreError::InvalidInput(_))));
        let r_err = StoreReader::open(Path::new(""));
        assert!(matches!(r_err, Err(StoreError::InvalidInput(_))));
    }

    #[test]
    fn cache_pack_dir_hint_strips_generation_subdir()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-cache-hint-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
            .map_err(|e| e.to_string())?;
        let cache_root = dir.join("cache");
        let pack_path = cache_root.join("g1").join("pk-000001.nnpk");
        w.upsert_pack_meta(PackMetaUpdate {
            pack_id: PackId::new(1).map_err(|e| e.to_string())?,
            pool: 1,
            generation: 1,
            dict_id: 0,
            level: 3,
            state: 0,
            path: pack_path.to_string_lossy().into_owned(),
            frames: 1,
            bytes: 128,
            live_frames: 1,
            live_bytes: 128,
            sealed: None,
        })
        .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;

        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        assert_eq!(
            r.cache_pack_dir_hint().map_err(|e| e.to_string())?,
            Some(cache_root)
        );
        drop(r);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn ensure_server_updates_config_and_rejects_kind_mismatch()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-server-kind-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let id1 = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let cfg = r#"{"endpoint":"127.0.0.1:1119"}"#;
        let id2 = w
            .ensure_server("nntp", "local-nntp", cfg)
            .map_err(|e| e.to_string())?;
        assert_eq!(id1, id2);

        // Placeholder "{}" later must NOT wipe real config.
        let id3 = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        assert_eq!(id1, id3);

        let stored_cfg: String = w
            .with_write_tx(move |tx| {
                Ok(tx.query_row(
                    "SELECT config FROM server WHERE id = ?1",
                    [id1.get()],
                    |r| r.get(0),
                )?)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(stored_cfg, cfg);

        // Mismatched kind for existing server name must error.
        let bad = w.ensure_server("imap", "local-nntp", "{}");
        assert!(matches!(bad, Err(StoreError::InvalidInput(_))));

        w.shutdown().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn restore_forgotten_sets_malformed_and_requires_state1()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-restore-fg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let acct = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let r1 = OverviewRow::from_fields(
            "g.one",
            1,
            "S1".to_owned(),
            "A <a@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:00:00 +0000",
            "<fg-malf@ex>",
            "",
            Some(100),
            Some(4),
        )
        .ok_or_else(|| "bad row 1".to_owned())?;
        let r2 = OverviewRow::from_fields(
            "g.one",
            2,
            "S2".to_owned(),
            "B <b@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:01:00 +0000",
            "<cached-nonfg@ex>",
            "",
            Some(100),
            Some(4),
        )
        .ok_or_else(|| "bad row 2".to_owned())?;
        let _ = w
            .import_overviews(acct, vec![r1, r2])
            .map_err(|e| e.to_string())?;

        w.with_write_tx(|tx| {
            tx.execute(
                concat!(
                    "UPDATE article SET xflags = xflags | 4, ",
                    "subject = NULL, author = NULL, refs = NULL, ",
                    "thread_flags = 0 WHERE mid = 'fg-malf@ex'"
                ),
                [],
            )?;
            // Simulate a corrupt state=2 row with bit 2 set;
            // restore_forgotten_overviews must ignore state != 1.
            tx.execute(
                concat!(
                    "UPDATE article SET state = ?1, ",
                    "xflags = xflags | ?2 ",
                    "WHERE mid = 'cached-nonfg@ex'"
                ),
                (ArticleState::Fetched.as_i64(), XFLAG_FORGOTTEN),
            )?;
            Ok(())
        })
        .map_err(|e| e.to_string())?;

        let mut rr1 = OverviewRow::from_fields(
            "g.one",
            1,
            "Restored".to_owned(),
            "A <a@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:00:00 +0000",
            "<fg-malf@ex>",
            "not-a-valid-ref <ok@ex>",
            Some(100),
            Some(4),
        )
        .ok_or_else(|| "bad rr1".to_owned())?;
        rr1.refs_malformed = true;
        let rr2 = OverviewRow::from_fields(
            "g.one",
            2,
            "ShouldSkip".to_owned(),
            "B <b@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:01:00 +0000",
            "<cached-nonfg@ex>",
            "",
            Some(100),
            Some(4),
        )
        .ok_or_else(|| "bad rr2".to_owned())?;

        let restored = w
            .restore_forgotten_overviews(vec![rr1, rr2])
            .map_err(|e| e.to_string())?;
        assert_eq!(restored, 1);

        let (tf1, xf1, subj2): (i64, i64, Option<String>) = w
            .with_write_tx(|tx| {
                let (tf, xf): (i64, i64) = tx.query_row(
                    concat!(
                        "SELECT thread_flags, xflags FROM article ",
                        "WHERE mid = 'fg-malf@ex'"
                    ),
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let s2: Option<String> = tx.query_row(
                    concat!(
                        "SELECT subject FROM article ",
                        "WHERE mid = 'cached-nonfg@ex'"
                    ),
                    [],
                    |r| r.get(0),
                )?;
                Ok((tf, xf, s2))
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(xf1 & (1 << 2), 0);
        assert_ne!(tf1 & (1 << 3), 0);
        assert_eq!(subj2.as_deref(), Some("S2"));

        w.shutdown().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn remap_group_epoch_rejects_same_epoch_and_skips_sparse()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-epoch-remap-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let acct = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let r1 = OverviewRow::from_fields(
            "g.rm",
            10,
            "Forgotten Real".to_owned(),
            "A <a@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:00:00 +0000",
            "<real-fg@ex>",
            "",
            Some(100),
            Some(4),
        )
        .ok_or_else(|| "bad row".to_owned())?;
        let _ = w
            .import_overviews(acct, vec![r1])
            .map_err(|e| e.to_string())?;
        let _ = w
            .ensure_sparse(vec!["ghost-remap@ex".to_owned()])
            .map_err(|e| e.to_string())?;

        let gid: GroupId = w
            .with_write_tx(|tx| {
                tx.execute(
                    concat!(
                        "UPDATE article SET xflags = xflags | 4, ",
                        "subject = NULL, author = NULL, refs = NULL ",
                        "WHERE mid = 'real-fg@ex'"
                    ),
                    [],
                )?;
                let id: i64 = tx.query_row(
                    "SELECT id FROM group_info WHERE name = 'g.rm'",
                    [],
                    |r| r.get(0),
                )?;
                Ok(GroupId::new(id))
            })
            .map_err(|e| e.to_string())?;

        // Same-epoch remap must be rejected.
        let same_err = w.remap_group_epoch(
            gid,
            Epoch::new(0),
            vec![(1, "<real-fg@ex>".to_owned())],
        );
        assert!(matches!(same_err, Err(StoreError::InvalidInput(_))));

        // Epoch 1 remap skips state=0 sparse, remaps state=1 row.
        let rep = w
            .remap_group_epoch(
                gid,
                Epoch::new(1),
                vec![
                    (1, "<ghost-remap@ex>".to_owned()),
                    (2, "<real-fg@ex>".to_owned()),
                ],
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(rep.remapped_articles, 1);

        w.shutdown().map_err(|e| e.to_string())?;
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let v = r.verify().map_err(|e| e.to_string())?;
        assert!(v.ok, "verify failed: {:?}", v.errors);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn group_levels_kill_yank_and_group_list_boundaries()
    -> Result<(), String> {
        use crate::state::{
            LEVEL_DEFAULT_UNSUBSCRIBED, LEVEL_SUBSCRIBED_MAX,
            LEVEL_ZOMBIE, is_group_subscribed,
        };

        let dir = std::env::temp_dir().join(format!(
            "nnus-group-levels-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let srv = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let g_sub = w
            .ensure_group(srv, "g.sub", 0)
            .map_err(|e| e.to_string())?;
        let g_unsub = w
            .ensure_group_with_level(
                srv,
                "g.unsub",
                0,
                LEVEL_DEFAULT_UNSUBSCRIBED,
            )
            .map_err(|e| e.to_string())?;
        let g_zomb = w
            .ensure_group_with_level(srv, "g.zombie", 0, LEVEL_ZOMBIE)
            .map_err(|e| e.to_string())?;

        // Invalid levels must be rejected.
        assert!(w.set_group_level(g_sub, 0).is_err());
        assert!(w.set_group_level(g_sub, 10).is_err());
        assert!(
            w.ensure_group_with_level(srv, "g.bad", 0, 0).is_err()
        );

        // Add two articles to g.sub and tick one so group_list
        // counts unread & ticked accurately.
        let a1 = w
            .insert_message_with_hash(
                mid_hash("lv1@ex"),
                "lv1@ex",
                Some("S1"),
                Some("A"),
                Some(10),
                1,
            )
            .map_err(|e| e.to_string())?;
        let a2 = w
            .insert_message_with_hash(
                mid_hash("lv2@ex"),
                "lv2@ex",
                Some("S2"),
                Some("A"),
                Some(20),
                1,
            )
            .map_err(|e| e.to_string())?;
        w.add_group_article(g_sub, Epoch::new(0), 1, a1, 0)
            .map_err(|e| e.to_string())?;
        w.add_group_article(g_sub, Epoch::new(0), 2, a2, 0)
            .map_err(|e| e.to_string())?;
        w.apply_marks(g_sub, vec![1], MarkOp::Tick)
            .map_err(|e| e.to_string())?;

        // Kill & yank roundtrip preserves original level.
        let prev =
            w.kill_group(g_unsub).map_err(|e| e.to_string())?;
        assert_eq!(prev, LEVEL_DEFAULT_UNSUBSCRIBED);
        let restored = w
            .yank_group(g_unsub, Some(prev))
            .map_err(|e| e.to_string())?;
        assert_eq!(restored, LEVEL_DEFAULT_UNSUBSCRIBED);

        // Kill g_zomb and verify level filtering via StoreReader.
        let prev_z =
            w.kill_group(g_zomb).map_err(|e| e.to_string())?;
        assert_eq!(prev_z, LEVEL_ZOMBIE);

        w.shutdown().map_err(|e| e.to_string())?;
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;

        let sub_only = r
            .group_list(LEVEL_SUBSCRIBED_MAX, true)
            .map_err(|e| e.to_string())?;
        assert_eq!(sub_only.len(), 1);
        assert_eq!(sub_only[0].name, "g.sub");
        assert_eq!(sub_only[0].level, 3);
        assert!(sub_only[0].subscribed);
        assert_eq!(sub_only[0].unread, 2);
        assert_eq!(sub_only[0].ticked, 1);

        let no_cnt = r
            .group_list(LEVEL_SUBSCRIBED_MAX, false)
            .map_err(|e| e.to_string())?;
        assert_eq!(no_cnt[0].ticked, 0);

        let all = r
            .group_list(LEVEL_KILLED, true)
            .map_err(|e| e.to_string())?;
        assert_eq!(all.len(), 3);
        assert!(is_group_subscribed(all[0].level));
        assert!(!is_group_subscribed(all[1].level));
        assert_eq!(all[2].level, LEVEL_KILLED);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn topics_enforce_acyclicity_ordering_and_reparent_on_delete()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-topics-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let srv = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let g1 = w
            .ensure_group(srv, "g.one", 0)
            .map_err(|e| e.to_string())?;
        let g2 = w
            .ensure_group(srv, "g.two", 0)
            .map_err(|e| e.to_string())?;

        let root = w
            .topic_create("Root", None, 0)
            .map_err(|e| e.to_string())?;
        let child = w
            .topic_create("Child", Some(root), 10)
            .map_err(|e| e.to_string())?;
        let grand = w
            .topic_create("Grand", Some(child), 5)
            .map_err(|e| e.to_string())?;

        // Direct self-cycle and 3-node cycle must be rejected.
        assert!(w.topic_indent(root, Some(root), None).is_err());
        assert!(w.topic_indent(root, Some(grand), None).is_err());
        assert!(w.topic_create("   ", None, 0).is_err());

        w.topic_rename(child, "Emacs").map_err(|e| e.to_string())?;
        w.topic_move_group(g2, Some(child), 1)
            .map_err(|e| e.to_string())?;
        w.topic_move_group(g1, Some(child), 2)
            .map_err(|e| e.to_string())?;
        w.topic_set_hidden(grand, true).map_err(|e| e.to_string())?;

        w.shutdown().map_err(|e| e.to_string())?;
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let list = r.topic_list().map_err(|e| e.to_string())?;
        assert_eq!(list.len(), 3);
        let emacs = list
            .iter()
            .find(|t| t.id == child)
            .ok_or("missing Emacs topic")?;
        assert_eq!(emacs.name, "Emacs");
        assert_eq!(emacs.group_ids, vec![g2.get(), g1.get()]);
        let gnode = list
            .iter()
            .find(|t| t.id == grand)
            .ok_or("missing Grand topic")?;
        assert!(gnode.hidden);
        drop(r);

        // Deleting `child` re-parents `grand` to `root` and migrates
        // `child`'s member groups back to `root`.
        let w2 = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        w2.topic_delete(child).map_err(|e| e.to_string())?;
        w2.shutdown().map_err(|e| e.to_string())?;

        let r2 = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let v = r2.verify().map_err(|e| e.to_string())?;
        assert!(v.ok, "verify failed: {:?}", v.errors);
        let list2 = r2.topic_list().map_err(|e| e.to_string())?;
        assert_eq!(list2.len(), 2);
        let gnode2 = list2
            .iter()
            .find(|t| t.id == grand)
            .ok_or("missing reparented Grand")?;
        assert_eq!(gnode2.parent, Some(root));
        let root2 = list2
            .iter()
            .find(|t| t.id == root)
            .ok_or("missing Root topic")?;
        assert_eq!(root2.group_ids, vec![g2.get(), g1.get()]);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn topic_batch_move_copy_indent_dir_and_toggle_hidden()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-topic-ops-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let srv = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let g1 = w
            .ensure_group(srv, "g.alpha", 0)
            .map_err(|e| e.to_string())?;
        let g2 = w
            .ensure_group(srv, "g.beta", 0)
            .map_err(|e| e.to_string())?;

        let t1 = w
            .topic_create("Emacs", None, 0)
            .map_err(|e| e.to_string())?;
        let t2 = w
            .topic_create("Rust", None, 0)
            .map_err(|e| e.to_string())?;
        // Duplicate topic name rejected cleanly.
        assert!(matches!(
            w.topic_create("Emacs", None, 0),
            Err(StoreError::InvalidInput(_))
        ));
        // Cannot indent first top-level topic or unindent top-level.
        assert!(matches!(
            w.topic_indent_dir(t1, 1),
            Err(StoreError::InvalidInput(_))
        ));
        assert!(matches!(
            w.topic_indent_dir(t1, -1),
            Err(StoreError::InvalidInput(_))
        ));
        // Indent t2 under preceding sibling t1, then unindent back.
        let p =
            w.topic_indent_dir(t2, 1).map_err(|e| e.to_string())?;
        assert_eq!(p, Some(t1));
        let p2 =
            w.topic_indent_dir(t2, -1).map_err(|e| e.to_string())?;
        assert_eq!(p2, None);

        // Move g1,g2 to t1, copy g1 to t2 (multi-topic), then remove
        // g1 only from t1.
        let moved = w
            .topic_move_groups(&[g1, g2], None, Some(t1), false)
            .map_err(|e| e.to_string())?;
        assert_eq!(moved, vec![g1, g2]);
        w.topic_move_groups(&[g1], None, Some(t2), true)
            .map_err(|e| e.to_string())?;
        w.topic_move_groups(&[g1], Some(t1), None, false)
            .map_err(|e| e.to_string())?;

        // Toggle hidden: false -> true -> false -> explicit true.
        assert!(
            w.topic_toggle_hidden(t1, None)
                .map_err(|e| e.to_string())?
        );
        assert!(
            !w.topic_toggle_hidden(t1, None)
                .map_err(|e| e.to_string())?
        );
        assert!(
            w.topic_toggle_hidden(t1, Some(true))
                .map_err(|e| e.to_string())?
        );

        w.shutdown().map_err(|e| e.to_string())?;
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let (topics, members) =
            r.topic_list_wire().map_err(|e| e.to_string())?;
        assert_eq!(topics.len(), 2);
        assert_eq!(members.len(), 2);
        let emacs = topics
            .iter()
            .find(|t| t.id == t1)
            .ok_or("missing Emacs")?;
        assert!(emacs.hidden);
        assert_eq!(emacs.group_ids, vec![g2.get()]);
        let rust = topics
            .iter()
            .find(|t| t.id == t2)
            .ok_or("missing Rust")?;
        assert_eq!(rust.group_ids, vec![g1.get()]);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn batch_mark_catchup_thread_and_same_subject_propagate_xref()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-batch-marks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let srv = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let ga = w
            .ensure_group(srv, "g.alpha", 0)
            .map_err(|e| e.to_string())?;
        let gb = w
            .ensure_group(srv, "g.beta", 0)
            .map_err(|e| e.to_string())?;

        // Build a 3-article thread (1 -> 2 -> 3) + unrelated 4,
        // crossposting article 2 into g.beta as #20.
        let mk_row = |num: u32, mid: &str, subj: &str| {
            let norm = normalize_subject(subj);
            OverviewRow {
                group_name: "g.alpha".to_owned(),
                artnum: num,
                mid: mid.to_owned(),
                mid_h: mid_hash(mid),
                subject: subj.to_owned(),
                subj_h: subj_hash(&norm),
                author: "A <a@ex>".to_owned(),
                date: Some(1_766_700_000 + i64::from(num)),
                bytes: Some(100),
                lines: Some(3),
                refs: None,
                ref_mids: Vec::new(),
                refs_malformed: false,
                sflags: 0,
            }
        };
        w.import_overviews(
            srv,
            vec![
                mk_row(1, "batch-1@ex", "Topic One"),
                mk_row(2, "batch-2@ex", "Re: Topic One"),
                mk_row(3, "batch-3@ex", "Re: [PATCH] Subthread"),
                mk_row(4, "batch-4@ex", "Other Topic"),
                mk_row(5, "batch-5@ex", "Re: Topic One"),
            ],
        )
        .map_err(|e| e.to_string())?;

        // Wire thread parent/root (1 <- 2 <- 3) and crosspost 2.
        let (a1, a2, a3, a4, a5) = w
            .with_write_tx(|tx| {
                let get = |m: &str| -> Result<i64, StoreError> {
                    Ok(tx.query_row(
                        "SELECT id FROM article WHERE mid = ?1",
                        [m],
                        |r| r.get(0),
                    )?)
                };
                let (a1, a2, a3, a4, a5) = (
                    get("batch-1@ex")?,
                    get("batch-2@ex")?,
                    get("batch-3@ex")?,
                    get("batch-4@ex")?,
                    get("batch-5@ex")?,
                );
                tx.execute(
                    concat!(
                        "UPDATE article SET parent = ?1, root = ?1 ",
                        "WHERE id = ?2"
                    ),
                    (a1, a2),
                )?;
                tx.execute(
                    concat!(
                        "UPDATE article SET parent = ?1, root = ?2 ",
                        "WHERE id = ?3"
                    ),
                    (a2, a1, a3),
                )?;
                Ok((a1, a2, a3, a4, a5))
            })
            .map_err(|e| e.to_string())?;
        w.add_group_article(gb, Epoch::new(0), 20, Aid::new(a2), 0)
            .map_err(|e| e.to_string())?;

        // 1. mark_thread on subnode a2 marks {2, 3} read and Xref-
        //    propagates a2 to g.beta (#20).
        let mt = w
            .mark_thread(ga, Aid::new(a2), MarkOp::Read)
            .map_err(|e| e.to_string())?;
        assert_eq!(mt.affected_nums, 2);
        assert_eq!(mt.unread, 3);
        let gm1 = w.global_marks().map_err(|e| e.to_string())?;
        assert!(
            gm1.bitmap(GlobalMarkKind::ReadAll).contains(a2 as u32)
        );
        assert!(
            gm1.bitmap(GlobalMarkKind::ReadAll).contains(a3 as u32)
        );
        assert!(
            !gm1.bitmap(GlobalMarkKind::ReadAll).contains(a1 as u32)
        );

        // 2. mark_same_subject on a1 ("Topic One") matches {1, 2, 5}
        //    with MarkOp::Tick.
        let ms = w
            .mark_same_subject(ga, Aid::new(a1), MarkOp::Tick)
            .map_err(|e| e.to_string())?;
        assert_eq!(ms.affected_nums, 3);
        let gm2 = w.global_marks().map_err(|e| e.to_string())?;
        assert!(
            gm2.bitmap(GlobalMarkKind::TickedAny).contains(a1 as u32)
        );
        assert!(
            gm2.bitmap(GlobalMarkKind::TickedAny).contains(a5 as u32)
        );
        assert!(
            !gm2.bitmap(GlobalMarkKind::TickedAny)
                .contains(a4 as u32)
        );

        // Mark #4 dormant and run catchup_group(all = false): must
        // preserve ticked (#1, #5) and dormant (#4), marking 0 new.
        w.apply_marks(ga, vec![4], MarkOp::Dormant)
            .map_err(|e| e.to_string())?;
        let cu_soft =
            w.catchup_group(ga, false).map_err(|e| e.to_string())?;
        assert_eq!(cu_soft.affected_nums, 0);
        assert_eq!(cu_soft.unread, 3);

        // Untick #5 so it becomes plain unread; soft catchup marks
        // only #5 read while keeping #1 (ticked) & #4 (dormant).
        w.apply_marks(ga, vec![5], MarkOp::Untick)
            .map_err(|e| e.to_string())?;
        let cu_soft2 =
            w.catchup_group(ga, false).map_err(|e| e.to_string())?;
        assert_eq!(cu_soft2.affected_nums, 1);
        assert_eq!(cu_soft2.unread, 2);

        // 3. catchup_group(all = true) marks ALL remaining read and
        //    clears Ticked & Dormant.
        let cu_all =
            w.catchup_group(ga, true).map_err(|e| e.to_string())?;
        assert_eq!(cu_all.affected_nums, 2);
        assert_eq!(cu_all.unread, 0);
        let gm3 = w.global_marks().map_err(|e| e.to_string())?;
        assert_eq!(gm3.bitmap(GlobalMarkKind::ReadAll).len(), 5);
        assert_eq!(gm3.bitmap(GlobalMarkKind::TickedAny).len(), 0);
        assert_eq!(gm3.bitmap(GlobalMarkKind::DormantAny).len(), 0);

        w.shutdown().map_err(|e| e.to_string())?;
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let v = r.verify().map_err(|e| e.to_string())?;
        assert!(v.ok, "verify failed: {:?}", v.errors);
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn extended_group_marks_stay_local_and_extra_persists()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-ext-marks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let srv = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let grp = w
            .ensure_group(srv, "g.ext", 0)
            .map_err(|e| e.to_string())?;
        let aid = w
            .insert_message_with_hash(
                mid_hash("ext1@ex"),
                "ext1@ex",
                Some("Ext"),
                Some("Author"),
                Some(100),
                1,
            )
            .map_err(|e| e.to_string())?;
        w.add_group_article(grp, Epoch::new(0), 1, aid, 0)
            .map_err(|e| e.to_string())?;

        let gm_before =
            w.global_marks().map_err(|e| e.to_string())?;
        for (set_op, clr_op) in [
            (MarkOp::Seen, MarkOp::Unseen),
            (MarkOp::Forwarded, MarkOp::Unforwarded),
            (MarkOp::Saved, MarkOp::Unsaved),
            (MarkOp::Downloadable, MarkOp::Undownloadable),
        ] {
            w.apply_marks(grp, vec![1], set_op)
                .map_err(|e| e.to_string())?;
            let gm_mid =
                w.global_marks().map_err(|e| e.to_string())?;
            assert_eq!(gm_mid, gm_before);
            w.apply_marks(grp, vec![1], clr_op)
                .map_err(|e| e.to_string())?;
            let gm_after =
                w.global_marks().map_err(|e| e.to_string())?;
            assert_eq!(gm_after, gm_before);
        }
        w.apply_marks(grp, vec![1], MarkOp::Seen)
            .map_err(|e| e.to_string())?;

        // Record fetched body with extra JSON and verify roundtrip.
        let loc = PackLoc::new(
            PackId::new(1).map_err(|e| e.to_string())?,
            64,
        )
        .map_err(|e| e.to_string())?;
        let extra_json =
            r#"{"to":"dev@ex.org","cc":"ops@ex.org"}"#.to_owned();
        let n = w
            .record_fetched_bodies(
                vec![FetchedBodyUpdate {
                    aid,
                    loc,
                    body_h: [0x11; 16],
                    bytes: 64,
                    mime_class: Some(0),
                    extra: Some(extra_json.clone()),
                }],
                None,
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(n, 1);

        w.shutdown().map_err(|e| e.to_string())?;
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let v = r.verify().map_err(|e| e.to_string())?;
        assert!(v.ok, "verify failed: {:?}", v.errors);
        let rec = r
            .article_record(aid)
            .map_err(|e| e.to_string())?
            .ok_or("missing article")?;
        assert_eq!(rec.extra.as_deref(), Some(extra_json.as_str()));
        let (_, _, seen_bm) = r
            .with_conn(|c| {
                load_group_mark_bitmap(
                    c,
                    grp.get(),
                    ArticleMark::Seen,
                )
            })
            .map_err(|e| e.to_string())?;
        assert!(seen_bm.contains(1));

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn persist_group_descriptions_rejects_empty_path_and_updates()
    -> Result<(), String> {
        let empty = persist_group_descriptions(
            Path::new(""),
            "nntp",
            "local-nntp",
            "{}",
            &[],
            1,
        );
        assert!(empty.is_err());

        let dir = std::env::temp_dir().join(format!(
            "nnus-persist-desc-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sid = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        w.ensure_group(sid, "comp.lang.rust", 0)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;

        // Kind mismatch against built-in local server must fail.
        let mismatch = persist_group_descriptions(
            &db,
            "nntp",
            "local",
            "{}",
            &[],
            100,
        );
        assert!(mismatch.is_err());

        let updated = persist_group_descriptions(
            &db,
            "nntp",
            "local-nntp",
            r#"{"endpoint":"127.0.0.1:1119"}"#,
            &[(
                "comp.lang.rust".to_owned(),
                "Rust language discussion".to_owned(),
            )],
            12345,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(updated, 1);

        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let rows = reader
            .group_descriptions(
                Some("local-nntp"),
                Some("comp.lang.rust"),
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].description.as_deref(),
            Some("Rust language discussion")
        );
        assert_eq!(rows[0].desc_fetched, Some(12345));

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn group_management_ordering_sort_and_clear_data_roundtrip()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-store-group-mgt-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let srv = w
            .ensure_server("nntp", "srv-a", "{}")
            .map_err(|e| e.to_string())?;
        let srv_b = w
            .ensure_server("nntp", "srv-b", "{}")
            .map_err(|e| e.to_string())?;

        let g_z = w
            .ensure_group_with_level(srv, "z.group", 0, 3)
            .map_err(|e| e.to_string())?;
        let g_a = w
            .ensure_group_with_level(srv, "a.group", 0, 2)
            .map_err(|e| e.to_string())?;
        let g_m = w
            .ensure_group_with_level(srv_b, "m.group", 0, 4)
            .map_err(|e| e.to_string())?;

        // Toggle subscription (3 -> 6 -> 3).
        let toggled = w
            .set_groups_level(&[g_z], None, true)
            .map_err(|e| e.to_string())?;
        assert_eq!(toggled, vec![(g_z, LEVEL_DEFAULT_UNSUBSCRIBED)]);
        let toggled2 = w
            .set_groups_level(&[g_z], None, true)
            .map_err(|e| e.to_string())?;
        assert_eq!(toggled2, vec![(g_z, LEVEL_DEFAULT_SUBSCRIBED)]);

        // Subscribe zombie group on srv-a.
        let _ = w
            .upsert_active_groups(
                srv,
                vec![ActiveGroupEntry {
                    name: "b.zombie".to_owned(),
                    low: 1,
                    high: 10,
                    status: "y".to_owned(),
                }],
                100,
            )
            .map_err(|e| e.to_string())?;
        let sub = w
            .subscribe_groups("srv-a", &["b.zombie".to_owned()], 3)
            .map_err(|e| e.to_string())?;
        assert_eq!(sub.len(), 1);
        assert_eq!(sub[0].1, "b.zombie");
        assert_eq!(sub[0].2, 3);

        // Sort alphabetically and verify group_list_wire follows pos.
        let _ = w
            .sort_groups(GroupSortKey::Alphabet, false, None)
            .map_err(|e| e.to_string())?;
        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let names: Vec<String> = reader
            .group_list_wire(1, 9)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(
            names,
            vec!["a.group", "b.zombie", "m.group", "z.group"]
        );

        // Subset sort reverses only [g_a, g_z] inside their slots.
        let _ = w
            .sort_groups(
                GroupSortKey::Alphabet,
                true,
                Some(&[g_a, g_z]),
            )
            .map_err(|e| e.to_string())?;
        let names_sub: Vec<String> = reader
            .group_list_wire(1, 9)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(
            names_sub,
            vec!["z.group", "b.zombie", "m.group", "a.group"]
        );

        // Move g_m up by 1 (transpose with b.zombie).
        let _ = w
            .move_group(g_m, Some(-1), None)
            .map_err(|e| e.to_string())?;
        let names_mv: Vec<String> = reader
            .group_list_wire(1, 9)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(
            names_mv,
            vec!["z.group", "m.group", "b.zombie", "a.group"]
        );

        // Kill g_m and yank it back before g_z.
        let killed = w
            .kill_groups(Some(&[g_m]), None, None)
            .map_err(|e| e.to_string())?;
        assert_eq!(killed, vec![(g_m, 4)]);
        let yanked = w
            .yank_groups_before(&killed, Some(g_z))
            .map_err(|e| e.to_string())?;
        assert_eq!(yanked, vec![(g_m, 4, 1)]);
        let names_yank: Vec<String> = reader
            .group_list_wire(1, 9)
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(
            names_yank,
            vec!["m.group", "z.group", "b.zombie", "a.group"]
        );

        // Catchup (c vs C) and clear_group_data (M-c) with crosspost.
        let rows = vec![
            OverviewRow::from_fields(
                "a.group",
                1,
                "One".to_owned(),
                "u@x".to_owned(),
                "",
                "<one@x>",
                "",
                Some(10),
                Some(1),
            )
            .ok_or("row 1")?,
            OverviewRow::from_fields(
                "a.group",
                2,
                "Two".to_owned(),
                "u@x".to_owned(),
                "",
                "<two@x>",
                "",
                Some(10),
                Some(1),
            )
            .ok_or("row 2")?,
            OverviewRow::from_fields(
                "z.group",
                10,
                "One".to_owned(),
                "u@x".to_owned(),
                "",
                "<one@x>",
                "",
                Some(10),
                Some(1),
            )
            .ok_or("row 3")?,
        ];
        let _ = w
            .import_overviews(srv, rows)
            .map_err(|e| e.to_string())?;
        let _ = w
            .apply_marks(g_a, vec![2], MarkOp::Tick)
            .map_err(|e| e.to_string())?;

        // `c` marks #1 read (and crosspost in z.group), preserves #2.
        let c1 =
            w.catchup_group(g_a, false).map_err(|e| e.to_string())?;
        assert_eq!(c1.unread, 1);
        let vr1 = reader.verify().map_err(|e| e.to_string())?;
        assert!(vr1.ok, "verify after c failed: {vr1:?}");

        // `C` marks #2 read and clears tick.
        let c2 =
            w.catchup_group(g_a, true).map_err(|e| e.to_string())?;
        assert_eq!(c2.unread, 0);
        let vr2 = reader.verify().map_err(|e| e.to_string())?;
        assert!(vr2.ok, "verify after C failed: {vr2:?}");

        // `M-c` clears all marks in g_a, restoring unread = 2.
        let cl =
            w.clear_group_data(g_a).map_err(|e| e.to_string())?;
        assert_eq!(cl.unread, 2);
        let vr3 = reader.verify().map_err(|e| e.to_string())?;
        assert!(vr3.ok, "verify after M-c failed: {vr3:?}");

        w.shutdown().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn upsert_40k_active_groups_is_linear_and_preserves_existing()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-40k-active-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sid = w
            .upsert_server_config("nntp", "remote", r#"{"host":"a"}"#)
            .map_err(|e| e.to_string())?;
        let sid_same = w
            .upsert_server_config("nntp", "remote", r#"{"host":"b"}"#)
            .map_err(|e| e.to_string())?;
        assert_eq!(sid, sid_same);

        // Pre-subscribe one group and verify its level and pos stay
        // intact when 40,000 remote active groups arrive.
        let sub_gid = w
            .ensure_group_with_level(sid, "comp.group.00010", 0, 2)
            .map_err(|e| e.to_string())?;
        let pre_pos: i64 = StoreReader::open(&db)
            .map_err(|e| e.to_string())?
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT pos FROM group_info WHERE id = ?1",
                    [sub_gid.get()],
                    |r| r.get(0),
                )?)
            })
            .map_err(|e| e.to_string())?;

        let entries: Vec<ActiveGroupEntry> = (0..40_000usize)
            .map(|i| ActiveGroupEntry {
                name: format!("comp.group.{i:05}"),
                low: 1,
                high: i64::try_from(i + 10).unwrap_or(10),
                status: if i % 5 == 0 {
                    "m".to_owned()
                } else {
                    "y".to_owned()
                },
            })
            .collect();

        let started = std::time::Instant::now();
        let n = w
            .upsert_active_groups(sid, entries, 1_700_000_000)
            .map_err(|e| e.to_string())?;
        let elapsed_ms = started.elapsed().as_secs_f64() * 1e3;
        assert_eq!(n, 40_000);
        assert!(
            elapsed_ms <= 150.0,
            "40k upsert took {elapsed_ms:.1} ms > 150 ms"
        );

        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let (lv, pos, distinct_pos, total_cnt): (i64, i64, i64, i64) =
            reader
                .with_conn(|c| {
                    let (l, p): (i64, i64) = c.query_row(
                        concat!(
                            "SELECT level, pos FROM group_info ",
                            "WHERE id = ?1"
                        ),
                        [sub_gid.get()],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?;
                    let dp: i64 = c.query_row(
                        "SELECT COUNT(DISTINCT pos) FROM group_info",
                        [],
                        |r| r.get(0),
                    )?;
                    let tc: i64 = c.query_row(
                        "SELECT COUNT(*) FROM group_info",
                        [],
                        |r| r.get(0),
                    )?;
                    Ok((l, p, dp, tc))
                })
                .map_err(|e| e.to_string())?;
        assert_eq!(lv, 2);
        assert_eq!(pos, pre_pos);
        assert_eq!(total_cnt, 40_000);
        assert_eq!(distinct_pos, 40_000);

        let servers =
            reader.server_list().map_err(|e| e.to_string())?;
        let rem = servers
            .iter()
            .find(|s| s.name == "remote")
            .ok_or("missing remote server")?;
        assert_eq!(rem.group_count, 40_000);
        assert_eq!(rem.subscribed_count, 1);

        let page = reader
            .group_browse_page(sid, Some("comp.group.0001*"), 0, 5)
            .map_err(|e| e.to_string())?;
        assert_eq!(page.total, 10);
        assert_eq!(page.rows.len(), 5);
        assert_eq!(page.rows[0].name, "comp.group.00010");
        assert_eq!(page.rows[0].level, 2);
        assert_eq!(page.rows[1].name, "comp.group.00011");
        assert_eq!(page.rows[1].level, LEVEL_ZOMBIE);

        w.shutdown().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn server_state_delete_if_unused_and_compact()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-srv-lifecycle-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let s_empty = w
            .upsert_server_config("nntp", "empty-srv", "{}")
            .map_err(|e| e.to_string())?;
        let s_used = w
            .upsert_server_config("nntp", "used-srv", "{}")
            .map_err(|e| e.to_string())?;
        w.ensure_group(s_used, "comp.test", 0)
            .map_err(|e| e.to_string())?;

        w.update_server_state(s_used, crate::SERVER_STATE_DISABLED)
            .map_err(|e| e.to_string())?;

        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let row = r
            .server_by_id(s_used)
            .map_err(|e| e.to_string())?
            .ok_or("missing used-srv")?;
        assert_eq!(row.state, crate::SERVER_STATE_DISABLED);
        assert_eq!(
            r.server_by_name("used-srv")
                .map_err(|e| e.to_string())?
                .map(|s| s.id),
            Some(s_used.get())
        );

        assert!(
            w.delete_server_if_unused(s_empty)
                .map_err(|e| e.to_string())?
        );
        assert!(
            !w.delete_server_if_unused(s_used)
                .map_err(|e| e.to_string())?
        );
        assert!(
            r.server_by_id(s_empty)
                .map_err(|e| e.to_string())?
                .is_none()
        );
        let kept = r
            .server_by_id(s_used)
            .map_err(|e| e.to_string())?
            .ok_or("used-srv should remain disabled")?;
        assert_eq!(kept.state, crate::SERVER_STATE_DISABLED);

        let local = r
            .server_by_name("local")
            .map_err(|e| e.to_string())?
            .ok_or("missing local")?;
        assert!(
            w.delete_server_if_unused(ServerId::new(local.id))
                .is_err()
        );

        let _ = w.compact_store().map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn ephemeral_server_cascade_delete_and_promotion()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-ephemeral-gc-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;

        // 1. Create ephemeral foreign server with zombie groups,
        //    marks, sync ranges, and topic membership, then cascade
        //    delete it cleanly.
        let eph1 = w
            .upsert_ephemeral_server(
                "nntp",
                "foreign-a",
                r#"{"host":"a.example"}"#,
                true,
            )
            .map_err(|e| e.to_string())?;
        let entries = vec![
            ActiveGroupEntry {
                name: "comp.a".to_owned(),
                low: 1,
                high: 10,
                status: "y".to_owned(),
            },
            ActiveGroupEntry {
                name: "comp.b".to_owned(),
                low: 1,
                high: 20,
                status: "m".to_owned(),
            },
        ];
        w.upsert_active_groups(eph1, entries.clone(), 1_700_000_000)
            .map_err(|e| e.to_string())?;
        let tid = w
            .topic_create("TempTopic", None, 1)
            .map_err(|e| e.to_string())?;
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let srv_row = r
            .server_by_id(eph1)
            .map_err(|e| e.to_string())?
            .ok_or("missing eph1")?;
        assert!(srv_row.ephemeral);
        assert_eq!(srv_row.active_fetched, Some(1_700_000_000));
        let gids: Vec<GroupId> = r
            .group_list_wire(1, 9)
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|g| g.server_id == eph1.get())
            .map(|g| GroupId::new(g.gid))
            .collect();
        assert_eq!(gids.len(), 2);
        w.topic_move_group(gids[0], Some(tid), 1)
            .map_err(|e| e.to_string())?;
        w.mark_group_ranges(
            gids[0],
            SyncRange::OvSynced,
            vec![(1, 5)],
        )
        .map_err(|e| e.to_string())?;

        assert!(
            w.delete_ephemeral_server_if_unsubscribed(eph1)
                .map_err(|e| e.to_string())?
        );
        assert!(
            r.server_by_id(eph1)
                .map_err(|e| e.to_string())?
                .is_none()
        );
        assert!(r.verify().map_err(|e| e.to_string())?.ok);

        // 2. Subscribing any group auto-promotes ephemeral -> 0.
        let eph2 = w
            .upsert_ephemeral_server(
                "nntp",
                "foreign-b",
                r#"{"host":"b.example"}"#,
                true,
            )
            .map_err(|e| e.to_string())?;
        w.upsert_active_groups(eph2, entries.clone(), 1_700_000_001)
            .map_err(|e| e.to_string())?;
        w.subscribe_groups("foreign-b", &["comp.a".to_owned()], 3)
            .map_err(|e| e.to_string())?;
        let promoted = r
            .server_by_id(eph2)
            .map_err(|e| e.to_string())?
            .ok_or("missing eph2")?;
        assert!(!promoted.ephemeral);
        assert!(
            !w.delete_ephemeral_server_if_unsubscribed(eph2)
                .map_err(|e| e.to_string())?
        );

        // 3. Startup sweep deletes unsubscribed ephemeral servers
        //    only and preserves promoted/normal ones.
        let eph3 = w
            .upsert_ephemeral_server(
                "nntp",
                "foreign-c",
                r#"{"host":"c.example"}"#,
                true,
            )
            .map_err(|e| e.to_string())?;
        w.upsert_active_groups(eph3, entries, 1_700_000_002)
            .map_err(|e| e.to_string())?;
        let swept =
            w.sweep_ephemeral_servers().map_err(|e| e.to_string())?;
        assert_eq!(swept, 1);
        assert!(
            r.server_by_id(eph3)
                .map_err(|e| e.to_string())?
                .is_none()
        );
        assert!(
            r.server_by_id(eph2)
                .map_err(|e| e.to_string())?
                .is_some()
        );
        assert!(r.verify().map_err(|e| e.to_string())?.ok);

        w.shutdown().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn bogus_subscribed_groups_detects_x_and_same_second_vanished()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-bogus-same-sec-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sid = w
            .upsert_server_config("nntp", "srv", "{}")
            .map_err(|e| e.to_string())?;

        // Pass 1 at t = 1_700_000_100: all three groups exist.
        w.upsert_active_groups(
            sid,
            vec![
                ActiveGroupEntry {
                    name: "comp.live".to_owned(),
                    low: 1,
                    high: 10,
                    status: "y".to_owned(),
                },
                ActiveGroupEntry {
                    name: "comp.gone".to_owned(),
                    low: 1,
                    high: 10,
                    status: "y".to_owned(),
                },
                ActiveGroupEntry {
                    name: "comp.x".to_owned(),
                    low: 1,
                    high: 10,
                    status: "x".to_owned(),
                },
            ],
            1_700_000_100,
        )
        .map_err(|e| e.to_string())?;
        w.subscribe_groups(
            "srv",
            &[
                "comp.live".to_owned(),
                "comp.gone".to_owned(),
                "comp.x".to_owned(),
            ],
            3,
        )
        .map_err(|e| e.to_string())?;

        // Pass 2 within the EXACT SAME wall-clock second: comp.gone
        // disappeared from LIST ACTIVE.
        w.upsert_active_groups(
            sid,
            vec![
                ActiveGroupEntry {
                    name: "comp.live".to_owned(),
                    low: 1,
                    high: 10,
                    status: "y".to_owned(),
                },
                ActiveGroupEntry {
                    name: "comp.x".to_owned(),
                    low: 1,
                    high: 10,
                    status: "x".to_owned(),
                },
            ],
            1_700_000_100,
        )
        .map_err(|e| e.to_string())?;

        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let bogus = r
            .bogus_subscribed_groups(Some(sid))
            .map_err(|e| e.to_string())?;
        let names: Vec<&str> =
            bogus.iter().map(|(_, _, n)| n.as_str()).collect();
        assert_eq!(names, vec!["comp.gone", "comp.x"]);

        w.shutdown().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn merge_seen_bitmap_unions_idempotently() -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-merge-seen-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sid = w
            .ensure_server("nntp", "srv", "{}")
            .map_err(|e| e.to_string())?;
        let gid = w
            .ensure_group(sid, "comp.seen", 0)
            .map_err(|e| e.to_string())?;

        let mut bm = RoaringBitmap::new();
        bm.insert_range(1..=100);
        let added1 = w
            .merge_seen_bitmap(gid, bm.clone())
            .map_err(|e| e.to_string())?;
        assert_eq!(added1, 100);

        // Second identical merge is a zero-delta no-op.
        let added2 = w
            .merge_seen_bitmap(gid, bm)
            .map_err(|e| e.to_string())?;
        assert_eq!(added2, 0);

        let mut extra = RoaringBitmap::new();
        extra.insert_range(50..=150);
        let added3 = w
            .merge_seen_bitmap(gid, extra)
            .map_err(|e| e.to_string())?;
        assert_eq!(added3, 50);

        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let report = r.verify().map_err(|e| e.to_string())?;
        assert!(report.ok, "verify failed: {report:?}");

        w.shutdown().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn apply_mark_batch_exclusivity_xref_and_verify()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-mark-batch-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;

        let nntp = w
            .ensure_server("nntp", "news", "{}")
            .map_err(|e| e.to_string())?;
        let ga = w
            .ensure_group(nntp, "comp.a", 0)
            .map_err(|e| e.to_string())?;
        let gb = w
            .ensure_group(nntp, "comp.b", 0)
            .map_err(|e| e.to_string())?;

        let aid1 = w
            .insert_message_with_hash(
                mid_hash("m1@ex"),
                "m1@ex",
                Some("One"),
                Some("Alice"),
                Some(1_766_800_001),
                1,
            )
            .map_err(|e| e.to_string())?;
        let aid2 = w
            .insert_message_with_hash(
                mid_hash("m2@ex"),
                "m2@ex",
                Some("Two"),
                Some("Bob"),
                Some(1_766_800_002),
                1,
            )
            .map_err(|e| e.to_string())?;
        w.add_group_article(ga, Epoch::new(0), 1, aid1, 0)
            .map_err(|e| e.to_string())?;
        w.add_group_article(gb, Epoch::new(0), 10, aid1, 0)
            .map_err(|e| e.to_string())?;
        w.add_group_article(ga, Epoch::new(0), 2, aid2, 0)
            .map_err(|e| e.to_string())?;

        let a1 = aid1.get() as u32;
        let a2 = aid2.get() as u32;

        // Secondary mark `Replied` survives primary mark transitions.
        let r_rep = w
            .apply_mark_batch(ga, vec![a1], MarkAction::Replied)
            .map_err(|e| e.to_string())?;
        assert_eq!(r_rep.unread, 2);
        assert!(r_rep.xref.is_empty());

        // Expirable sets both Expirable and Read, propagating Read
        // to NNTP Xref sibling `gb`.
        let r_exp = w
            .apply_mark_batch(ga, vec![a1], MarkAction::Expirable)
            .map_err(|e| e.to_string())?;
        assert_eq!(r_exp.unread, 1);
        assert_eq!(r_exp.xref, vec![(gb.get(), 0)]);
        assert_eq!(r_exp.xref_aids, vec![(gb.get(), vec![a1])]);
        assert!(
            w.global_marks()
                .map_err(|e| e.to_string())?
                .bitmap(GlobalMarkKind::ReadAll)
                .contains(a1)
        );

        // Tick clears Read + Expirable and propagates Unread to `gb`.
        let r_tick = w
            .apply_mark_batch(ga, vec![a1], MarkAction::Tick)
            .map_err(|e| e.to_string())?;
        assert_eq!(r_tick.unread, 2);
        assert_eq!(r_tick.xref, vec![(gb.get(), 1)]);
        let gm = w.global_marks().map_err(|e| e.to_string())?;
        assert!(!gm.bitmap(GlobalMarkKind::ReadAll).contains(a1));
        assert!(gm.bitmap(GlobalMarkKind::TickedAny).contains(a1));

        // Clear clears primary marks (Ticked) while keeping Replied.
        let r_clr = w
            .apply_mark_batch(ga, vec![a1, a2], MarkAction::Clear)
            .map_err(|e| e.to_string())?;
        assert_eq!(r_clr.unread, 2);
        let gm2 = w.global_marks().map_err(|e| e.to_string())?;
        assert!(!gm2.bitmap(GlobalMarkKind::TickedAny).contains(a1));

        let rep_present: bool = w
            .with_write_tx(move |tx| {
                let (_, _, bm) = load_group_mark_bitmap(
                    tx,
                    ga.get(),
                    ArticleMark::Replied,
                )?;
                Ok(bm.contains(1))
            })
            .map_err(|e| e.to_string())?;
        assert!(rep_present);

        w.shutdown().map_err(|e| e.to_string())?;
        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let v = reader.verify().map_err(|e| e.to_string())?;
        assert!(v.ok, "verify failed: {v:?}");
        assert_eq!(v.unread_mismatches, 0);
        assert!(v.global_marks_exact);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn mark_article_selected_preserves_protected_and_propagates_xref()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-sel-marks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;

        let nntp = w
            .ensure_server("nntp", "news", "{}")
            .map_err(|e| e.to_string())?;
        let ga = w
            .ensure_group(nntp, "comp.a", 0)
            .map_err(|e| e.to_string())?;
        let gb = w
            .ensure_group(nntp, "comp.b", 0)
            .map_err(|e| e.to_string())?;

        let aid1 = w
            .insert_message_with_hash(
                mid_hash("s1@ex"),
                "s1@ex",
                Some("Plain"),
                Some("Alice"),
                Some(1_766_800_001),
                1,
            )
            .map_err(|e| e.to_string())?;
        let aid2 = w
            .insert_message_with_hash(
                mid_hash("s2@ex"),
                "s2@ex",
                Some("Ticked"),
                Some("Bob"),
                Some(1_766_800_002),
                1,
            )
            .map_err(|e| e.to_string())?;
        w.add_group_article(ga, Epoch::new(0), 1, aid1, 0)
            .map_err(|e| e.to_string())?;
        w.add_group_article(gb, Epoch::new(0), 10, aid1, 0)
            .map_err(|e| e.to_string())?;
        w.add_group_article(ga, Epoch::new(0), 2, aid2, 0)
            .map_err(|e| e.to_string())?;

        let a1 = aid1.get() as u32;
        let a2 = aid2.get() as u32;

        // Tick aid2 before selecting it.
        let _ = w
            .apply_mark_batch(ga, vec![a2], MarkAction::Tick)
            .map_err(|e| e.to_string())?;

        // Selecting plain unread aid1 marks Read + Seen and Xref.
        let r1 = w
            .mark_article_selected(ga, a1)
            .map_err(|e| e.to_string())?;
        assert!(r1.marked_read);
        assert!(r1.unread_changed);
        assert_eq!(r1.unread, 1);
        assert_eq!(r1.xref, vec![(gb.get(), 0)]);
        assert!(
            w.global_marks()
                .map_err(|e| e.to_string())?
                .bitmap(GlobalMarkKind::ReadAll)
                .contains(a1)
        );

        // Selecting ticked aid2 preserves Ticked and unread count
        // while marking Seen.
        let r2 = w
            .mark_article_selected(ga, a2)
            .map_err(|e| e.to_string())?;
        assert!(!r2.marked_read);
        assert!(!r2.unread_changed);
        assert_eq!(r2.unread, 1);
        let (ticked_ok, seen_ok): (bool, bool) = w
            .with_write_tx(move |tx| {
                let (_, _, tbm) = load_group_mark_bitmap(
                    tx,
                    ga.get(),
                    ArticleMark::Ticked,
                )?;
                let (_, _, sbm) = load_group_mark_bitmap(
                    tx,
                    ga.get(),
                    ArticleMark::Seen,
                )?;
                Ok((tbm.contains(2), sbm.contains(2)))
            })
            .map_err(|e| e.to_string())?;
        assert!(ticked_ok);
        assert!(seen_ok);

        w.shutdown().map_err(|e| e.to_string())?;
        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let v = reader.verify().map_err(|e| e.to_string())?;
        assert!(v.ok, "verify failed: {v:?}");
        assert_eq!(v.unread_mismatches, 0);
        assert!(v.global_marks_exact);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn persist_migration_expiry_50pct_forgotten_and_crash_recovery()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-store-persist-expire-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;

        let sid = w
            .ensure_server("nntp", "test-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let gid = w
            .ensure_group(sid, "comp.expire.test", 0)
            .map_err(|e| e.to_string())?;
        let rows: Vec<OverviewRow> = (1..=6u32)
            .filter_map(|n| {
                OverviewRow::from_fields(
                    "comp.expire.test",
                    n,
                    format!("Subject {n}"),
                    format!("User{n} <u{n}@example.org>"),
                    &format!("Mon, 0{n} Dec 2025 00:00:00 +0000"),
                    &format!("<exp-{n}@example.org>"),
                    "",
                    Some(200),
                    Some(5),
                )
            })
            .collect();
        w.import_overviews(sid, rows).map_err(|e| e.to_string())?;

        // Mark #1,#2 read, #3 ticked, #4 expirable, #5 dormant.
        w.apply_marks(gid, vec![1, 2], MarkOp::Read)
            .map_err(|e| e.to_string())?;
        w.apply_marks(gid, vec![3], MarkOp::Tick)
            .map_err(|e| e.to_string())?;
        w.apply_marks(gid, vec![4], MarkOp::Expirable)
            .map_err(|e| e.to_string())?;
        w.apply_marks(gid, vec![4], MarkOp::Read)
            .map_err(|e| e.to_string())?;
        w.apply_marks(gid, vec![5], MarkOp::Dormant)
            .map_err(|e| e.to_string())?;

        // Store all 6 bodies in a cache pack with mime_class = 0x05.
        w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
            .map_err(|e| e.to_string())?;
        let cache_pid =
            w.allocate_next_pack_id().map_err(|e| e.to_string())?;
        let cache_path = dir.join("cache/g1/pk-000001.nnpk");
        let mut cw = PackWriter::create(
            &cache_path,
            Pool::Cache,
            cache_pid,
            None,
        )
        .map_err(|e| e.to_string())?;
        let rdr =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let mut updates = Vec::new();
        let mut comps = Vec::new();
        let mut aids = Vec::new();
        let mut locs = Vec::new();
        let mut live_bytes = 0i64;
        for n in 1..=6u32 {
            let aid = Aid::new(
                rdr.lookup_by_mid(&format!("exp-{n}@example.org"))
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "missing msg".to_owned())?
                    .aid,
            );
            let body = format!("Body text for article {n}\r\n");
            let rec = cw
                .append(aid, RecordKind::ArticleRaw, body.as_bytes())
                .map_err(|e| e.to_string())?;
            live_bytes += i64::from(rec.comp_len);
            aids.push(aid);
            locs.push(rec.loc);
            comps.push(i64::from(rec.comp_len));
            updates.push(FetchedBodyUpdate {
                aid,
                loc: rec.loc,
                body_h: [n as u8; 16],
                bytes: body.len() as i64,
                mime_class: Some(0x05),
                extra: None,
            });
        }
        let seal_rep = cw.seal().map_err(|e| e.to_string())?;
        w.record_fetched_bodies(
            updates,
            Some(PackMetaUpdate {
                pack_id: cache_pid,
                pool: Pool::Cache as i64,
                generation: 1,
                path: cache_path.display().to_string(),
                dict_id: 0,
                level: 3,
                state: crate::PACK_STATE_SEALED,
                frames: 6,
                bytes: seal_rep.file_size as i64,
                live_frames: 6,
                live_bytes,
                sealed: Some(1_700_100_000),
            }),
        )
        .map_err(|e| e.to_string())?;

        // Snapshot read bitmap bytes BEFORE migration and expiry.
        let read_blob_before: Vec<u8> = w
            .with_write_tx(move |tx| {
                let (_, _, bm) = load_group_mark_bitmap(
                    tx,
                    gid.get(),
                    ArticleMark::Read,
                )?;
                serialize_bitmap(&bm)
            })
            .map_err(|e| e.to_string())?;
        let ov_blob_before: Vec<u8> = w
            .with_write_tx(move |tx| {
                let (_, _, bm) = load_sync_range_bitmap(
                    tx,
                    gid.get(),
                    SyncRange::OvSynced,
                )?;
                serialize_bitmap(&bm)
            })
            .map_err(|e| e.to_string())?;

        // Migrate aid #6 to Pool::Persistent (state=3).
        let pers_pid =
            w.allocate_next_pack_id().map_err(|e| e.to_string())?;
        let pers_path = dir.join("persistent/2026/pk-000002.nnpk");
        let mut pw = PackWriter::create(
            &pers_path,
            Pool::Persistent,
            pers_pid,
            None,
        )
        .map_err(|e| e.to_string())?;
        let p_rec = pw
            .append(
                aids[5],
                RecordKind::ArticleRaw,
                b"Body text for article 6\r\n",
            )
            .map_err(|e| e.to_string())?;
        pw.sync().map_err(|e| e.to_string())?;
        w.migrate_article_locs(
            vec![ArticleLocMigration {
                aid: aids[5],
                old_loc: Some(locs[5]),
                old_comp_bytes: comps[5],
                new_loc: p_rec.loc,
                new_state: ArticleState::Persistent,
                new_body_h: None,
                new_bytes: None,
                new_mime_class: None,
                new_extra: None,
                clear_forgotten: false,
                index_op: None,
            }],
            TargetPackUpdate::Upsert(PackMetaUpdate {
                pack_id: pers_pid,
                pool: Pool::Persistent as i64,
                generation: 0,
                path: pers_path.display().to_string(),
                dict_id: 0,
                level: 3,
                state: crate::PACK_STATE_OPEN,
                frames: 1,
                bytes: pw.current_offset() as i64,
                live_frames: 1,
                live_bytes: i64::from(p_rec.comp_len),
                sealed: None,
            }),
        )
        .map_err(|e| e.to_string())?;
        drop(pw);

        assert!(
            w.global_marks()
                .map_err(|e| e.to_string())?
                .bitmap(GlobalMarkKind::Persistent)
                .contains(aids[5].get() as u32)
        );
        assert!(
            rdr.persistent_group_ids()
                .map_err(|e| e.to_string())?
                .contains(&gid.get())
        );

        // Try expiring ALL 6 bodies: #3 (ticked), #5 (dormant), #6
        // (persistent) MUST be protected; #1,#2,#4 (50%) expire!
        let exp_items: Vec<ExpireBodyItem> = (0..6)
            .map(|i| ExpireBodyItem {
                aid: aids[i],
                old_loc: if i == 5 { p_rec.loc } else { locs[i] },
                comp_bytes: comps[i],
            })
            .collect();
        let expired = w
            .expire_article_bodies(exp_items)
            .map_err(|e| e.to_string())?;
        assert_eq!(expired, 3);

        // Read bitmap MUST be byte-exact after 50% eviction!
        let read_blob_after: Vec<u8> = w
            .with_write_tx(move |tx| {
                let (_, _, bm) = load_group_mark_bitmap(
                    tx,
                    gid.get(),
                    ArticleMark::Read,
                )?;
                serialize_bitmap(&bm)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(read_blob_before, read_blob_after);

        // Check mime_class on expired #1 and index_queue(op=3).
        let a1_rec = rdr
            .article_record(aids[0])
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing a1".to_owned())?;
        assert_eq!(a1_rec.state, ArticleState::Overview.as_i64());
        assert!(a1_rec.loc.is_none());
        assert_eq!(a1_rec.mime_class, Some(0x05));

        // Forget #1 (now Overview); #3, #5, and #6 stay protected.
        let forgot = w
            .forget_article_headers(vec![
                aids[0], aids[2], aids[4], aids[5],
            ])
            .map_err(|e| e.to_string())?;
        assert_eq!(forgot, 1);
        let a1_f = rdr
            .article_record(aids[0])
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing a1".to_owned())?;
        assert_eq!(a1_f.xflags & XFLAG_FORGOTTEN, XFLAG_FORGOTTEN);
        let a1_id = aids[0].get();
        let (subj_opt, auth_opt): (Option<String>, Option<String>) =
            w.with_write_tx(move |tx| {
                Ok(tx.query_row(
                    concat!(
                        "SELECT subject, author FROM article ",
                        "WHERE id = ?1"
                    ),
                    [a1_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .map_err(|e| e.to_string())?;
        assert!(subj_opt.is_none());
        assert!(auth_opt.is_none());

        // ov_synced must remain byte-for-byte identical!
        let ov_blob_after: Vec<u8> = w
            .with_write_tx(move |tx| {
                let (_, _, bm) = load_sync_range_bitmap(
                    tx,
                    gid.get(),
                    SyncRange::OvSynced,
                )?;
                serialize_bitmap(&bm)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(ov_blob_before, ov_blob_after);

        let iq =
            rdr.index_queue_entries().map_err(|e| e.to_string())?;
        assert!(iq.iter().any(|&(_, a, op)| a == aids[0] && op == 3));
        assert!(iq.iter().any(|&(_, a, op)| a == aids[0] && op == 4));

        // Simulate kill -9 mid-persist by appending garbage bytes to
        // the open persistent pack without committing SQLite, then
        // reopen StoreWriter so startup recovery truncates cleanly.
        w.shutdown().map_err(|e| e.to_string())?;
        {
            let mut f = OpenOptions::new()
                .append(true)
                .open(&pers_path)
                .map_err(|e| e.to_string())?;
            f.write_all(&[0xde, 0xad, 0xbe, 0xef, 0x11, 0x22, 0x33])
                .map_err(|e| e.to_string())?;
            f.sync_data().map_err(|e| e.to_string())?;
        }
        let w2 = StoreWriter::open_with_pack_repair(
            &db,
            Some(Arc::new(nnus_pack::PackFsckRepairer)),
        )
        .map_err(|e| e.to_string())?;
        assert!(w2.recovery_report().open_packs_repaired >= 1);
        w2.shutdown().map_err(|e| e.to_string())?;

        let rdr2 =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let v = rdr2.verify().map_err(|e| e.to_string())?;
        assert!(v.ok, "verify failed: {v:?}");
        assert!(v.global_marks_exact);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn index_queue_seq_stays_monotonic_after_full_prune_and_reopen()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-store-iq-mono-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sid = w
            .ensure_server("nntp", "srv", "{}")
            .map_err(|e| e.to_string())?;
        let _gid = w
            .ensure_group(sid, "comp.test", 0)
            .map_err(|e| e.to_string())?;
        let mk = |n: u32, mid: &str| OverviewRow {
            group_name: "comp.test".to_owned(),
            artnum: n,
            subject: format!("Subj {n}"),
            author: "Alice <a@t>".to_owned(),
            date: Some(1_700_000_000 + i64::from(n)),
            mid: mid.to_owned(),
            mid_h: mid_hash(mid),
            refs: None,
            ref_mids: Vec::new(),
            refs_malformed: false,
            subj_h: None,
            bytes: Some(128),
            lines: Some(4),
            sflags: 0,
        };
        let _ = w
            .import_overviews(
                sid,
                vec![mk(1, "<iq-m1@t>"), mk(2, "<iq-m2@t>")],
            )
            .map_err(|e| e.to_string())?;
        let rdr =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let before =
            rdr.index_queue_entries().map_err(|e| e.to_string())?;
        assert_eq!(before.len(), 2);
        let high = before[1].0;
        assert!(high >= 2);
        let pruned =
            w.prune_index_queue(high).map_err(|e| e.to_string())?;
        assert_eq!(pruned, 2);
        assert!(
            rdr.index_queue_entries()
                .map_err(|e| e.to_string())?
                .is_empty()
        );
        w.shutdown().map_err(|e| e.to_string())?;

        let w2 = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let _ = w2
            .import_overviews(sid, vec![mk(3, "<iq-m3@t>")])
            .map_err(|e| e.to_string())?;
        let after =
            rdr.index_queue_entries().map_err(|e| e.to_string())?;
        assert_eq!(after.len(), 1);
        assert!(
            after[0].0 > high,
            "expected seq > {high}, got {}",
            after[0].0
        );
        w2.shutdown().map_err(|e| e.to_string())?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
