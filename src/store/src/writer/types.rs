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

//! Write-side input/output DTOs and TSV overview parser.

use std::fs;
use std::path::Path;

use nnus_core::{Aid, Epoch, GroupId, PackId, PackLoc};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

use crate::StoreError;
use crate::hash::{
    mid_hash, normalize_mid, parse_refs_tokens,
    parse_rfc2822_timestamp, subj_hash,
};
use crate::schema::init_schema;
use crate::state::ArticleState;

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

/// Target pack update for
/// [`crate::StoreWriter::migrate_article_locs`].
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

/// Relocation cache refresh applied after an `ENOENT` filename
/// lookup finds a renamed/moved Maildir message file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaildirEntryRefresh {
    /// Group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Active group epoch.
    pub epoch: Epoch,
    /// Article number inside `(group_id, epoch)`.
    pub artnum: u32,
    /// Relocated subdirectory (`"cur"` or `"new"`).
    pub subdir: String,
    /// Updated complete Maildir filename.
    pub filename: String,
    /// Optional numeric `,U=<uid>` token.
    pub uid: Option<i64>,
    /// Canonical `:2,<flags>` string observed on disk.
    pub disk_flags: String,
    /// Message byte size on disk.
    pub size: i64,
    /// File modification timestamp in Unix nanoseconds.
    pub mtime_ns: i64,
}

/// Newly discovered Maildir message ready for atomic scan commit.
#[derive(Debug, Clone)]
pub struct MaildirNewEntry {
    /// Subdirectory (`"cur"` or `"new"`).
    pub subdir: String,
    /// Complete Maildir filename inside `subdir`.
    pub filename: String,
    /// Prefix before `:2,` preserving `,U=`, `,FMD5=`, `,S=` tokens.
    pub base_prefix: String,
    /// Optional numeric `,U=<uid>` token.
    pub uid: Option<i64>,
    /// Canonical `:2,<flags>` string observed on disk.
    pub disk_flags: String,
    /// Raw RFC 5322 byte size on disk.
    pub size: i64,
    /// File modification timestamp in Unix nanoseconds.
    pub mtime_ns: i64,
    /// Normalized `Message-ID` (or deterministic fallback ID).
    pub mid: String,
    /// `XXH3-64` hash of normalized `mid`.
    pub mid_h: i64,
    /// Decoded UTF-8 subject line.
    pub subject: String,
    /// Decoded UTF-8 author line.
    pub author: String,
    /// Parsed `Date` UTC Unix timestamp (seconds), if valid.
    pub date: Option<i64>,
    /// Packed little-endian `u64` `mid_h` `References` BLOB.
    pub refs: Option<Vec<u8>>,
    /// Ordered, deduplicated normalized `References` `Message-ID`s.
    pub ref_mids: Vec<String>,
    /// True if raw `References` contained any malformed token.
    pub refs_malformed: bool,
    /// Subject hash populated only when `refs` is `None`.
    pub subj_h: Option<i64>,
    /// Message line count.
    pub lines: Option<i64>,
    /// Optional 8-bit `article.mime_class` bitmask.
    pub mime_class: Option<i64>,
    /// Optional JSON extra headers (`to`, `cc`, `keywords`).
    pub extra: Option<String>,
    /// Optional `XXH3-128` hash of raw RFC 5322 bytes.
    pub body_h: Option<[u8; 16]>,
}

/// Existing Maildir entry whose subdir, filename, or flags changed
/// externally on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaildirUpdatedEntry {
    /// Existing local article number.
    pub artnum: u32,
    /// Existing global article identifier.
    pub aid: Aid,
    /// Updated subdirectory (`"cur"` or `"new"`).
    pub subdir: String,
    /// Updated complete Maildir filename.
    pub filename: String,
    /// Optional numeric `,U=<uid>` token.
    pub uid: Option<i64>,
    /// Previously cached canonical `:2,<flags>` baseline string.
    pub old_disk_flags: String,
    /// Newly observed canonical `:2,<flags>` string.
    pub new_disk_flags: String,
    /// Message byte size on disk.
    pub size: i64,
    /// File modification timestamp in Unix nanoseconds.
    pub mtime_ns: i64,
}

/// Maildir entry that vanished from both `cur/` and `new/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaildirRemovedEntry {
    /// Existing local article number to remove.
    pub artnum: u32,
    /// Existing global article identifier.
    pub aid: Aid,
}

/// Transactional input batch for
/// [`crate::StoreWriter::commit_maildir_scan`].
#[derive(Debug, Clone)]
pub struct MaildirScanCommit {
    /// Target Maildir group identifier.
    pub group_id: GroupId,
    /// Relative folder path beneath the Maildir server root.
    pub rel_path: String,
    /// Nanosecond `mtime` of `<folder>/cur` captured at scan time.
    pub cur_mtime_ns: i64,
    /// Nanosecond `mtime` of `<folder>/new` captured at scan time.
    pub new_mtime_ns: i64,
    /// Scan completion Unix timestamp (seconds).
    pub scanned_at: i64,
    /// Newly discovered messages to insert.
    pub added: Vec<MaildirNewEntry>,
    /// Existing messages whose filename/subdir/flags changed.
    pub updated: Vec<MaildirUpdatedEntry>,
    /// Existing messages removed from disk.
    pub removed: Vec<MaildirRemovedEntry>,
}

/// Summary returned after committing one Maildir folder scan.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MaildirScanResult {
    /// Number of newly inserted entries.
    pub added: usize,
    /// Number of existing entries updated in place.
    pub updated: usize,
    /// Number of vanished entries removed.
    pub removed: usize,
    /// Updated `group_info.unread` count.
    pub unread: i64,
    /// Global `Aid` values newly added during this scan.
    pub added_aids: Vec<Aid>,
}

/// Request to create or update a syndication feed group under the
/// built-in `"feeds"` (`kind = 'feed'`) server.
#[derive(Debug, Clone)]
pub struct FeedGroupUpsert {
    /// Desired logical group name.
    pub name: String,
    /// Serialized JSON `group_info.params` (`{"feed":{...}}`).
    pub params_json: String,
    /// Subscription level (`1..=9`).
    pub level: i64,
    /// Optional feed subtitle/description.
    pub description: Option<String>,
    /// Optional nested topic hierarchy to create and attach this
    /// feed group into.
    pub topic_path: Vec<String>,
    /// Existing feed group identifier when updating an already-known
    /// feed URL.
    pub existing_group: Option<GroupId>,
    /// Whether `name` may rename `existing_group` if no collision
    /// occurs.
    pub rename_if_existing: bool,
}

/// Update payload for the `feed_state` table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedStateUpdate {
    /// Target feed group identifier.
    pub group_id: GroupId,
    /// Latest `ETag` validator, if any.
    pub etag: Option<String>,
    /// Latest `Last-Modified` validator, if any.
    pub last_modified: Option<String>,
    /// Poll attempt Unix timestamp.
    pub last_fetch: i64,
    /// Earliest scheduled Unix timestamp for the next poll.
    pub next_fetch: i64,
    /// HTTP status code (`200`, `304`, error status), if any.
    pub http_status: Option<i64>,
    /// Error summary string, or `None` after a clean poll.
    pub error: Option<String>,
}

/// Newly synthesized feed entry ready for atomic SQLite commit after
/// its `.nnpk` frame has been flushed with `fdatasync`.
#[derive(Debug, Clone)]
pub struct FeedNewEntry {
    /// Feed entry GUID string.
    pub guid: String,
    /// `xxh3_64` hash of `guid`.
    pub guid_h: i64,
    /// 8-byte little-endian `content_hash` digest.
    pub content_h: [u8; 8],
    /// Entry updated Unix timestamp.
    pub updated: i64,
    /// Normalized pseudo-`Message-ID` (without angle brackets).
    pub mid: String,
    /// `xxh3_64` hash of `mid`.
    pub mid_h: i64,
    /// Sanitized UTF-8 subject.
    pub subject: String,
    /// Sanitized UTF-8 author.
    pub author: String,
    /// Effective Unix timestamp.
    pub date: i64,
    /// Raw RFC 5322 byte length.
    pub bytes: i64,
    /// Raw RFC 5322 line count.
    pub lines: i64,
    /// Optional 8-bit `article.mime_class` bitmask.
    pub mime_class: Option<i64>,
    /// Optional JSON extra headers.
    pub extra: Option<String>,
    /// Flushed `.nnpk` `Pool::Cache` location.
    pub loc: PackLoc,
    /// `XXH3-128` hash of raw RFC 5322 bytes.
    pub body_h: [u8; 16],
}

/// Updated feed entry whose `content_h` changed since the previous
/// poll, ready to append an `article_rev` snapshot and advance
/// `article.loc`.
#[derive(Debug, Clone)]
pub struct FeedUpdatedEntry {
    /// Feed entry GUID string.
    pub guid: String,
    /// `xxh3_64` hash of `guid`.
    pub guid_h: i64,
    /// Existing global `article.id`.
    pub aid: Aid,
    /// New 8-byte little-endian `content_hash` digest.
    pub content_h: [u8; 8],
    /// Entry updated Unix timestamp.
    pub updated: i64,
    /// Updated UTF-8 subject.
    pub subject: String,
    /// Updated UTF-8 author.
    pub author: String,
    /// Updated Unix timestamp.
    pub date: i64,
    /// New raw RFC 5322 byte length.
    pub bytes: i64,
    /// New raw RFC 5322 line count.
    pub lines: i64,
    /// Optional 8-bit `article.mime_class` bitmask.
    pub mime_class: Option<i64>,
    /// Optional JSON extra headers.
    pub extra: Option<String>,
    /// Newly flushed `.nnpk` `Pool::Cache` location.
    pub new_loc: PackLoc,
    /// `XXH3-128` hash of the updated raw RFC 5322 bytes.
    pub new_body_h: [u8; 16],
}

/// Atomic feed poll commit bundle (applied after all `.nnpk` frames
/// are written and `fdatasync`'d).
#[derive(Debug, Clone)]
pub struct FeedPollCommit {
    /// Target feed group identifier.
    pub group_id: GroupId,
    /// Poll completion Unix timestamp.
    pub fetched_at: i64,
    /// When `true`, updated entries clear `ArticleMark::Read`; when
    /// `false` (default), existing read marks are preserved.
    pub refresh_unread_on_update: bool,
    /// Optional discovered feed title to replace a placeholder name.
    pub new_name: Option<String>,
    /// Optional updated `group_info.params` JSON (e.g. after `301`/
    /// `308` permanent redirect or HTML discovery).
    pub new_params_json: Option<String>,
    /// Optional feed subtitle/description.
    pub description: Option<String>,
    /// Newly added entries.
    pub new_entries: Vec<FeedNewEntry>,
    /// Revised entries that produce `article_rev` snapshots.
    pub updated_entries: Vec<FeedUpdatedEntry>,
    /// Updated `feed_state` row.
    pub state: FeedStateUpdate,
    /// Optional `.nnpk` cache pack metadata update.
    pub pack_meta: Option<PackMetaUpdate>,
}

/// Summary returned after [`crate::StoreWriter::commit_feed_poll`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct FeedPollCommitResult {
    /// Target feed group identifier.
    pub group_id: i64,
    /// Number of newly inserted entries.
    pub added: usize,
    /// Number of updated entries that appended revisions.
    pub updated: usize,
    /// Resulting unread count for the group.
    pub unread: i64,
    /// Resulting total active-epoch article count.
    pub total: i64,
    /// Updated `meta.marks_seq` sequence number.
    pub marks_seq: i64,
    /// Newly added or updated `Aid` values.
    pub affected_aids: Vec<Aid>,
}

/// Decoded 9-column RFC 3977 overview fields passed to
/// [`OverviewRow::from_fields`].
#[derive(Debug, Clone)]
pub struct OverviewFields<'a> {
    /// Owning group or mailbox name.
    pub group_name: &'a str,
    /// Group-scoped article number.
    pub num: u32,
    /// Decoded UTF-8 subject line.
    pub subject: String,
    /// Decoded UTF-8 author (`From`) line.
    pub author: String,
    /// Raw RFC 2822 `Date` header value.
    pub date_raw: &'a str,
    /// Raw `Message-ID` header value.
    pub mid_raw: &'a str,
    /// Raw `References` header value.
    pub refs_raw: &'a str,
    /// Optional raw article byte length.
    pub bytes: Option<i64>,
    /// Optional article line count.
    pub lines: Option<i64>,
}

impl OverviewRow {
    /// Build an [`OverviewRow`] directly from decoded header fields.
    #[must_use]
    pub fn from_fields(fields: OverviewFields<'_>) -> Option<Self> {
        let group = fields.group_name.trim();
        let norm_mid = normalize_mid(fields.mid_raw);
        if group.is_empty() || norm_mid.is_empty() {
            return None;
        }
        let m_hash = mid_hash(norm_mid);
        let parsed_refs = parse_refs_tokens(fields.refs_raw, m_hash);
        let s_hash = if parsed_refs.blob.is_none() {
            subj_hash(&fields.subject)
        } else {
            None
        };

        Some(Self {
            group_name: group.to_owned(),
            artnum: fields.num,
            subject: fields.subject,
            author: fields.author,
            date: parse_rfc2822_timestamp(fields.date_raw),
            mid: norm_mid.to_owned(),
            mid_h: m_hash,
            refs: parsed_refs.blob,
            ref_mids: parsed_refs.mids,
            refs_malformed: parsed_refs.malformed,
            subj_h: s_hash,
            bytes: fields.bytes,
            lines: fields.lines,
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

    OverviewRow::from_fields(OverviewFields {
        group_name: group,
        num,
        subject,
        author,
        date_raw,
        mid_raw,
        refs_raw,
        bytes,
        lines,
    })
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
