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

//! Tantivy index lifecycle, crash-safe `index_queue` worker, full
//! rebuild with SQLite `LIKE` fallback, and search execution.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use nnus_core::{Aid, PackId};
use nnus_mime::MimeClass;
use nnus_pack::{PackDict, PackReader};
use nnus_store::{
    ArticleState, IndexArticleRow, StoreReader, XFLAG_FORGOTTEN,
};
use serde::{Deserialize, Serialize};
use tantivy::directory::MmapDirectory;
use tantivy::{
    Index, IndexReader, IndexWriter, ReloadPolicy, TantivyDocument,
    Term,
};
use tracing::warn;

use crate::error::IndexError;
use crate::query::{
    SearchOutcome, SearchRequest, SearchScope, execute_search,
    parse_search_query,
};
use crate::schema::{
    IndexSchema, MCLASS_UNKNOWN, TIER_BODY, TIER_HEADER,
};
use crate::tokenizer::{
    extract_searchable_body, register_tokenizers,
};

const QUEUE_BATCH_LIMIT: usize = 10_000;
const REBUILD_BATCH_LIMIT: usize = 10_000;
const INCREMENTAL_WRITER_HEAP: usize = 15_000_000;
const REBUILD_WRITER_HEAP: usize = 50_000_000;
const MAX_CACHED_PACK_READERS: usize = 16;

#[derive(Debug, Serialize, Deserialize)]
struct CommitPayload {
    seq: i64,
}

/// Summary status returned by [`SearchIndex::status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IndexStatus {
    /// Filesystem directory holding Tantivy segments.
    pub index_dir: PathBuf,
    /// Total live indexed documents.
    pub docs: u64,
    /// Live documents at header-only tier (`tier == 0`).
    pub header_docs: u64,
    /// Live documents with indexed body + identifiers (`tier == 1`).
    pub body_docs: u64,
    /// Total on-disk bytes inside `index_dir`.
    pub index_bytes: u64,
    /// Highest `index_queue.seq` durably committed to Tantivy.
    pub applied_seq: i64,
    /// Pending rows remaining in SQLite `index_queue`.
    pub queue_pending: u64,
    /// True while a full rebuild is in progress.
    pub rebuilding: bool,
    /// True when the index directory was freshly initialized or
    /// recovered and needs an initial rebuild.
    pub needs_rebuild: bool,
}

/// Summary returned by [`SearchIndex::sync_from_queue`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct SyncIndexReport {
    /// Queue entries consumed across all drained batches.
    pub entries_processed: usize,
    /// Documents added or updated (header-only or body tier).
    pub docs_upserted: usize,
    /// Documents upgraded with decoded body and code identifiers.
    pub bodies_indexed: usize,
    /// Documents removed from the index.
    pub docs_deleted: usize,
    /// Latest committed `index_queue.seq`.
    pub applied_seq: i64,
}

/// Summary returned by [`SearchIndex::rebuild_full`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct RebuildIndexReport {
    /// Total articles indexed into the fresh index.
    pub docs_indexed: usize,
    /// Subset indexed at body tier (`tier == 1`).
    pub bodies_indexed: usize,
    /// Queue watermark committed into the index payload.
    pub applied_seq: i64,
    /// Final index directory size in bytes.
    pub index_bytes: u64,
}

/// Thread-safe handle to the Tantivy full-text index.
pub struct SearchIndex {
    index_dir: PathBuf,
    index: Index,
    schema: IndexSchema,
    reader: IndexReader,
    writer_lock: Mutex<()>,
    applied_seq: AtomicI64,
    rebuilding: AtomicBool,
    needs_rebuild: AtomicBool,
}

impl fmt::Debug for SearchIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SearchIndex")
            .field("index_dir", &self.index_dir)
            .field(
                "applied_seq",
                &self.applied_seq.load(Ordering::Relaxed),
            )
            .field(
                "rebuilding",
                &self.rebuilding.load(Ordering::Relaxed),
            )
            .field(
                "needs_rebuild",
                &self.needs_rebuild.load(Ordering::Relaxed),
            )
            .finish()
    }
}

struct RebuildFlagGuard<'a>(&'a AtomicBool);

impl Drop for RebuildFlagGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Strategy for loading raw RFC 5322 article bytes during Tantivy
/// body-tier indexing (`TIER_BODY`).
///
/// The default [`PackBodyReader`] resolves `.nnpk` packfiles via
/// `article.loc`; higher layers (such as `nnus-sync::BodyResolver`)
/// implement this trait to transparently read both `.nnpk` and
/// external/managed Maildir files.
pub trait RawBodyReader {
    /// Read raw RFC 5322 bytes for `row`, returning `None` if no
    /// local body is currently readable.
    fn read_raw(
        &mut self,
        store: &StoreReader,
        row: &IndexArticleRow,
    ) -> Option<Vec<u8>>;
}

/// Default [`RawBodyReader`] resolving `.nnpk` packfiles via
/// `article.loc` with a bounded [`PackReader`] cache.
pub struct PackBodyReader {
    readers: HashMap<u32, PackReader>,
}

impl fmt::Debug for PackBodyReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PackBodyReader")
            .field("cached_readers", &self.readers.len())
            .finish()
    }
}

impl Default for PackBodyReader {
    fn default() -> Self {
        Self::new()
    }
}

impl PackBodyReader {
    /// Construct an empty `.nnpk` body reader cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            readers: HashMap::new(),
        }
    }
}

impl RawBodyReader for PackBodyReader {
    fn read_raw(
        &mut self,
        store: &StoreReader,
        row: &IndexArticleRow,
    ) -> Option<Vec<u8>> {
        let loc = row.loc?;
        let pid_u32 = loc.pack_id().get();
        if !self.readers.contains_key(&pid_u32) {
            if self.readers.len() >= MAX_CACHED_PACK_READERS {
                self.readers.clear();
            }
            let pack_loc = store
                .pack_location(PackId::new(pid_u32).ok()?)
                .ok()??;
            let dict = match pack_loc.dict_path {
                Some(ref dp) if pack_loc.dict_id > 0 => {
                    PackDict::load(
                        pack_loc.dict_id,
                        &pack_loc.dict_scope,
                        dp,
                    )
                    .ok()
                }
                _ => None,
            };
            let pr = PackReader::open(&pack_loc.path, dict.as_ref())
                .ok()?;
            self.readers.insert(pid_u32, pr);
        }
        let pr = self.readers.get(&pid_u32)?;
        pr.read_loc(loc, row.bytes).ok().map(|r| r.raw)
    }
}

impl SearchIndex {
    /// Open an existing Tantivy index in `index_dir` or create a new
    /// one with the canonical schema.
    ///
    /// If `index_dir` is empty or corrupted, recreates a clean index
    /// and sets [`SearchIndex::needs_rebuild`] to `true`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] if `index_dir` is empty or cannot be
    /// initialized on disk.
    pub fn open_or_create(
        index_dir: &Path,
    ) -> Result<Self, IndexError> {
        if index_dir.as_os_str().is_empty() {
            return Err(IndexError::InvalidInput(
                "index directory path cannot be empty".to_owned(),
            ));
        }
        fs::create_dir_all(index_dir)?;

        let mut needs_rebuild = false;
        let (index, schema, applied_seq) =
            match try_open_existing(index_dir) {
                Ok(Some(opened)) => opened,
                Ok(None) => {
                    needs_rebuild = true;
                    create_fresh_index(index_dir)?
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        dir = %index_dir.display(),
                        concat!(
                            "corrupted or incompatible search ",
                            "index; recreating"
                        )
                    );
                    clear_dir_contents(index_dir)?;
                    needs_rebuild = true;
                    create_fresh_index(index_dir)?
                }
            };

        register_tokenizers(&index);
        let reader = index
            .reader_builder()
            .reload_policy(ReloadPolicy::Manual)
            .try_into()?;

        Ok(Self {
            index_dir: index_dir.to_path_buf(),
            index,
            schema,
            reader,
            writer_lock: Mutex::new(()),
            applied_seq: AtomicI64::new(applied_seq),
            rebuilding: AtomicBool::new(false),
            needs_rebuild: AtomicBool::new(needs_rebuild),
        })
    }

    /// Return the directory path of this index.
    #[must_use]
    pub fn index_dir(&self) -> &Path {
        &self.index_dir
    }

    /// Return the highest `index_queue.seq` durably committed.
    #[must_use]
    pub fn applied_seq(&self) -> i64 {
        self.applied_seq.load(Ordering::Acquire)
    }

    /// Return whether a full rebuild is currently running.
    #[must_use]
    pub fn is_rebuilding(&self) -> bool {
        self.rebuilding.load(Ordering::Acquire)
    }

    /// Return whether the index needs an initial or recovery rebuild.
    #[must_use]
    pub fn needs_rebuild(&self) -> bool {
        self.needs_rebuild.load(Ordering::Acquire)
    }

    /// Collect current document counts, tier breakdown, on-disk size,
    /// and pending queue statistics.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on store or Tantivy reader failure.
    pub fn status(
        &self,
        store: &StoreReader,
    ) -> Result<IndexStatus, IndexError> {
        let _ = self.reader.reload();
        let searcher = self.reader.searcher();
        let mut header_docs = 0u64;
        let mut body_docs = 0u64;
        for seg in searcher.segment_readers() {
            let tier_col = seg.fast_fields().u64("tier")?;
            for doc in 0..seg.max_doc() {
                if seg.is_deleted(doc) {
                    continue;
                }
                if tier_col.first(doc).unwrap_or(0) >= TIER_BODY {
                    body_docs += 1;
                } else {
                    header_docs += 1;
                }
            }
        }
        let qstats = store.index_queue_stats()?;
        Ok(IndexStatus {
            index_dir: self.index_dir.clone(),
            docs: header_docs + body_docs,
            header_docs,
            body_docs,
            index_bytes: dir_size_bytes(&self.index_dir),
            applied_seq: self.applied_seq(),
            queue_pending: qstats.pending,
            rebuilding: self.is_rebuilding(),
            needs_rebuild: self.needs_rebuild(),
        })
    }

    /// Drain all pending `index_queue` entries with `seq >
    /// applied_seq` idempotently into Tantivy, commit with payload
    /// `{"seq": max_seq}`, and reload the reader.
    ///
    /// Callers may subsequently prune `index_queue` up to
    /// `report.applied_seq` without holding the SQLite writer lock
    /// across Tantivy I/O.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on SQLite, pack, or Tantivy failure.
    pub fn sync_from_queue(
        &self,
        store: &StoreReader,
        force_merge: bool,
    ) -> Result<SyncIndexReport, IndexError> {
        let mut reader = PackBodyReader::new();
        self.sync_from_queue_inner(
            store,
            force_merge,
            None,
            1,
            &mut reader,
        )
    }

    /// Like [`SearchIndex::sync_from_queue`], using a caller-supplied
    /// [`RawBodyReader`] (e.g. dual-track `.nnpk` + Maildir
    /// resolver).
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on SQLite, body read, or Tantivy
    /// failure.
    pub fn sync_from_queue_with_reader(
        &self,
        store: &StoreReader,
        force_merge: bool,
        body_reader: &mut dyn RawBodyReader,
    ) -> Result<SyncIndexReport, IndexError> {
        self.sync_from_queue_inner(
            store,
            force_merge,
            None,
            1,
            body_reader,
        )
    }

    /// Like [`SearchIndex::sync_from_queue`], checking `cancel`
    /// between batches so daemon shutdown stops promptly without
    /// spawning excess indexing threads.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on SQLite, pack, or Tantivy failure.
    pub fn sync_from_queue_cancellable(
        &self,
        store: &StoreReader,
        force_merge: bool,
        cancel: &AtomicBool,
    ) -> Result<SyncIndexReport, IndexError> {
        let mut reader = PackBodyReader::new();
        self.sync_from_queue_inner(
            store,
            force_merge,
            Some(cancel),
            1,
            &mut reader,
        )
    }

    /// Like [`SearchIndex::sync_from_queue_cancellable`], using a
    /// caller-supplied [`RawBodyReader`].
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on SQLite, body read, or Tantivy
    /// failure.
    pub fn sync_from_queue_cancellable_with_reader(
        &self,
        store: &StoreReader,
        force_merge: bool,
        cancel: &AtomicBool,
        body_reader: &mut dyn RawBodyReader,
    ) -> Result<SyncIndexReport, IndexError> {
        self.sync_from_queue_inner(
            store,
            force_merge,
            Some(cancel),
            1,
            body_reader,
        )
    }

    fn sync_from_queue_inner(
        &self,
        store: &StoreReader,
        force_merge: bool,
        cancel: Option<&AtomicBool>,
        writer_threads: usize,
        body_reader: &mut dyn RawBodyReader,
    ) -> Result<SyncIndexReport, IndexError> {
        let _guard = match self.writer_lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        let mut report = SyncIndexReport {
            applied_seq: self.applied_seq(),
            ..SyncIndexReport::default()
        };
        let mut idx_writer: Option<IndexWriter> = None;

        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                break;
            }
            let cur_seq = self.applied_seq();
            let batch = store
                .index_queue_after(cur_seq, QUEUE_BATCH_LIMIT)?;
            if batch.is_empty() {
                break;
            }
            let max_seq =
                batch.last().map_or(cur_seq, |entry| entry.seq);
            report.entries_processed += batch.len();

            // Coalesce multiple queue operations for the same `aid`
            // within this batch (last operation wins).
            let mut latest_op: HashMap<i64, i64> =
                HashMap::with_capacity(batch.len());
            for entry in &batch {
                latest_op.insert(entry.aid.get(), entry.op);
            }
            let mut aids: Vec<Aid> =
                latest_op.keys().copied().map(Aid::new).collect();
            aids.sort_unstable_by_key(|a| a.get());

            let rows = store.index_articles_by_aids(&aids)?;
            let row_map: HashMap<i64, IndexArticleRow> =
                rows.into_iter().map(|r| (r.aid.get(), r)).collect();

            let iw = match idx_writer {
                Some(ref mut w) => w,
                None => {
                    let w = self.index.writer_with_num_threads(
                        writer_threads.max(1),
                        INCREMENTAL_WRITER_HEAP,
                    )?;
                    cleanup_uncommitted_index_files(
                        &self.index_dir,
                        &self.index,
                        &self.reader,
                        &w,
                    );
                    idx_writer.insert(w)
                }
            };

            for aid in &aids {
                let Some(&op) = latest_op.get(&aid.get()) else {
                    continue;
                };
                if let Ok(aid_u64) = u64::try_from(aid.get()) {
                    iw.delete_term(Term::from_field_u64(
                        self.schema.aid,
                        aid_u64,
                    ));
                }
                let Some(row) = row_map.get(&aid.get()) else {
                    report.docs_deleted += 1;
                    continue;
                };
                if op == 4 || !is_indexable_row(row) {
                    report.docs_deleted += 1;
                    continue;
                }
                let allow_body = op != 3
                    && row.state >= ArticleState::Fetched.as_i64();
                let (doc, indexed_body) = build_document(
                    &self.schema,
                    store,
                    body_reader,
                    row,
                    allow_body,
                );
                iw.add_document(doc)?;
                report.docs_upserted += 1;
                if indexed_body {
                    report.bodies_indexed += 1;
                }
            }

            let mut prepared = iw.prepare_commit()?;
            let payload = serde_json::to_string(&CommitPayload {
                seq: max_seq,
            })?;
            prepared.set_payload(&payload);
            prepared.commit()?;

            self.applied_seq.store(max_seq, Ordering::Release);
            self.needs_rebuild.store(false, Ordering::Release);
            report.applied_seq = max_seq;

            self.reader.reload()?;

            if batch.len() < QUEUE_BATCH_LIMIT {
                break;
            }
        }

        if force_merge
            && !cancel.is_some_and(|c| c.load(Ordering::Acquire))
        {
            let iw = match idx_writer {
                Some(ref mut w) => w,
                None => {
                    let w = self.index.writer_with_num_threads(
                        writer_threads.max(1),
                        INCREMENTAL_WRITER_HEAP,
                    )?;
                    cleanup_uncommitted_index_files(
                        &self.index_dir,
                        &self.index,
                        &self.reader,
                        &w,
                    );
                    idx_writer.insert(w)
                }
            };
            merge_all_segments(&self.index, &self.reader, iw)?;
        } else if let Some(ref mut iw) = idx_writer {
            self.reader.reload()?;
            let _ = iw.garbage_collect_files().wait();
        }

        if let Some(w) = idx_writer {
            let _ = w.wait_merging_threads();
        }
        Ok(report)
    }

    /// Rebuild the entire Tantivy index from SQLite `article` +
    /// `.nnpk` packfiles, committing the pre-scan `index_queue`
    /// watermark and catching up any concurrent writes afterward.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on SQLite, pack, or Tantivy failure.
    pub fn rebuild_full(
        &self,
        store: &StoreReader,
        force_merge: bool,
    ) -> Result<RebuildIndexReport, IndexError> {
        let mut reader = PackBodyReader::new();
        self.rebuild_full_with_reader(store, force_merge, &mut reader)
    }

    /// Like [`SearchIndex::rebuild_full`], using a caller-supplied
    /// [`RawBodyReader`].
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on SQLite, body read, or Tantivy
    /// failure.
    pub fn rebuild_full_with_reader(
        &self,
        store: &StoreReader,
        force_merge: bool,
        body_reader: &mut dyn RawBodyReader,
    ) -> Result<RebuildIndexReport, IndexError> {
        let Some(report) = self.rebuild_full_inner(
            store,
            force_merge,
            false,
            None,
            None,
            body_reader,
        )?
        else {
            return Ok(RebuildIndexReport {
                docs_indexed: 0,
                bodies_indexed: 0,
                applied_seq: self.applied_seq(),
                index_bytes: dir_size_bytes(&self.index_dir),
            });
        };

        // Drain any writes committed concurrently during rebuild.
        let sync_rep = self.sync_from_queue_with_reader(
            store,
            false,
            body_reader,
        )?;
        Ok(RebuildIndexReport {
            docs_indexed: report.docs_indexed
                + sync_rep.docs_upserted,
            bodies_indexed: report.bodies_indexed
                + sync_rep.bodies_indexed,
            applied_seq: sync_rep.applied_seq,
            index_bytes: dir_size_bytes(&self.index_dir),
        })
    }

    fn rebuild_full_inner(
        &self,
        store: &StoreReader,
        force_merge: bool,
        only_if_needed: bool,
        cancel: Option<&AtomicBool>,
        writer_threads: Option<usize>,
        body_reader: &mut dyn RawBodyReader,
    ) -> Result<Option<RebuildIndexReport>, IndexError> {
        let _guard = match self.writer_lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Ok(None);
        }
        if only_if_needed
            && !self.needs_rebuild.load(Ordering::Acquire)
        {
            return Ok(None);
        }

        let high_seq =
            store.index_queue_stats()?.max_seq.unwrap_or(0);
        let first_batch =
            store.index_articles_batch(0, REBUILD_BATCH_LIMIT)?;
        // Only flip `rebuilding` (routing concurrent queries to the
        // SQLite `LIKE` fallback) when the corpus is large enough
        // to span multiple batches; tiny databases finish rebuilding
        // in tens of milliseconds without exposing transient empty
        // `LIKE` fallback results to immediate startup queries.
        let _flag = if first_batch.len() >= REBUILD_BATCH_LIMIT {
            self.rebuilding.store(true, Ordering::Release);
            Some(RebuildFlagGuard(&self.rebuilding))
        } else {
            None
        };

        let mut iw: IndexWriter = match writer_threads {
            Some(n) => self.index.writer_with_num_threads(
                n.max(1),
                REBUILD_WRITER_HEAP,
            )?,
            None => self.index.writer(REBUILD_WRITER_HEAP)?,
        };
        cleanup_uncommitted_index_files(
            &self.index_dir,
            &self.index,
            &self.reader,
            &iw,
        );
        iw.delete_all_documents()?;

        let mut after_aid = 0i64;
        let mut docs_indexed = 0usize;
        let mut bodies_indexed = 0usize;
        let mut rows = first_batch;

        while !rows.is_empty() {
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                drop(iw);
                return Ok(None);
            }
            let batch_len = rows.len();
            for row in &rows {
                after_aid = row.aid.get();
                if !is_indexable_row(row) {
                    continue;
                }
                let allow_body =
                    row.state >= ArticleState::Fetched.as_i64();
                let (doc, has_body) = build_document(
                    &self.schema,
                    store,
                    body_reader,
                    row,
                    allow_body,
                );
                iw.add_document(doc)?;
                docs_indexed += 1;
                if has_body {
                    bodies_indexed += 1;
                }
            }
            if batch_len < REBUILD_BATCH_LIMIT {
                break;
            }
            rows = store.index_articles_batch(
                after_aid,
                REBUILD_BATCH_LIMIT,
            )?;
        }

        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            drop(iw);
            return Ok(None);
        }

        let mut prepared = iw.prepare_commit()?;
        let payload =
            serde_json::to_string(&CommitPayload { seq: high_seq })?;
        prepared.set_payload(&payload);
        prepared.commit()?;
        let _ = iw.wait_merging_threads();

        if force_merge {
            let mut mw: IndexWriter = match writer_threads {
                Some(n) => self.index.writer_with_num_threads(
                    n.max(1),
                    INCREMENTAL_WRITER_HEAP,
                )?,
                None => self.index.writer(INCREMENTAL_WRITER_HEAP)?,
            };
            merge_all_segments(&self.index, &self.reader, &mut mw)?;
            let _ = mw.wait_merging_threads();
        } else {
            self.reader.reload()?;
            if let Ok(mw) =
                self.index.writer_with_num_threads::<TantivyDocument>(
                    1,
                    INCREMENTAL_WRITER_HEAP,
                )
            {
                let _ = mw.garbage_collect_files().wait();
            }
        }

        self.applied_seq.store(high_seq, Ordering::Release);
        self.needs_rebuild.store(false, Ordering::Release);
        self.reader.reload()?;

        Ok(Some(RebuildIndexReport {
            docs_indexed,
            bodies_indexed,
            applied_seq: high_seq,
            index_bytes: dir_size_bytes(&self.index_dir),
        }))
    }

    /// Execute a search query, transparently falling back to SQLite
    /// `LIKE` header search if a full rebuild is in progress.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on invalid query syntax, Tantivy
    /// error, or SQLite query failure.
    pub fn search(
        &self,
        store: &StoreReader,
        req: &SearchRequest,
    ) -> Result<SearchOutcome, IndexError> {
        let parsed = parse_search_query(&req.query)?;

        let fallback_needed = self.is_rebuilding()
            || (self.needs_rebuild()
                && !store.index_articles_batch(0, 1)?.is_empty());
        if fallback_needed {
            let scope_groups = match &req.scope {
                SearchScope::All => None,
                SearchScope::Groups(gs) => Some(gs.clone()),
                SearchScope::Server(sid) => {
                    Some(store.group_ids_for_server(*sid)?)
                }
            };
            let mut aids = store.like_search_fallback(
                &parsed.fallback_terms,
                scope_groups.as_deref(),
                req.limit,
            )?;
            if let Some(ref within) = req.within_aids {
                aids.retain(|a| within.contains(*a));
            }
            let total = aids.len();
            let unindexed = req
                .within_aids
                .as_ref()
                .map_or(1, |w| usize::try_from(w.len()).unwrap_or(1));
            return Ok(SearchOutcome {
                aids,
                total_matches: total,
                truncated: false,
                partial: true,
                unindexed,
                scores: std::collections::HashMap::new(),
                used_like_fallback: true,
            });
        }

        let searcher = self.reader.searcher();
        execute_search(&searcher, &self.schema, store, &parsed, req)
    }

    /// Trigger a full rebuild if `needs_rebuild` is set and the DB
    /// contains articles; otherwise replay pending `index_queue`
    /// rows from `applied_seq`.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on SQLite, pack, or Tantivy failure.
    pub fn recover_or_sync(
        &self,
        store: &StoreReader,
    ) -> Result<SyncIndexReport, IndexError> {
        let mut reader = PackBodyReader::new();
        self.recover_or_sync_inner(store, None, None, &mut reader)
    }

    /// Like [`SearchIndex::recover_or_sync`], using a caller-supplied
    /// [`RawBodyReader`].
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on SQLite, body read, or Tantivy
    /// failure.
    pub fn recover_or_sync_with_reader(
        &self,
        store: &StoreReader,
        body_reader: &mut dyn RawBodyReader,
    ) -> Result<SyncIndexReport, IndexError> {
        self.recover_or_sync_inner(store, None, None, body_reader)
    }

    /// Background daemon variant of [`SearchIndex::recover_or_sync`]
    /// constrained to a single indexing thread and checking `cancel`
    /// between batches.
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on SQLite, pack, or Tantivy failure.
    pub fn recover_or_sync_cancellable(
        &self,
        store: &StoreReader,
        cancel: &AtomicBool,
    ) -> Result<SyncIndexReport, IndexError> {
        let mut reader = PackBodyReader::new();
        self.recover_or_sync_inner(
            store,
            Some(cancel),
            Some(1),
            &mut reader,
        )
    }

    /// Like [`SearchIndex::recover_or_sync_cancellable`], using a
    /// caller-supplied [`RawBodyReader`].
    ///
    /// # Errors
    ///
    /// Returns [`IndexError`] on SQLite, body read, or Tantivy
    /// failure.
    pub fn recover_or_sync_cancellable_with_reader(
        &self,
        store: &StoreReader,
        cancel: &AtomicBool,
        body_reader: &mut dyn RawBodyReader,
    ) -> Result<SyncIndexReport, IndexError> {
        self.recover_or_sync_inner(
            store,
            Some(cancel),
            Some(1),
            body_reader,
        )
    }

    fn recover_or_sync_inner(
        &self,
        store: &StoreReader,
        cancel: Option<&AtomicBool>,
        writer_threads: Option<usize>,
        body_reader: &mut dyn RawBodyReader,
    ) -> Result<SyncIndexReport, IndexError> {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Ok(SyncIndexReport {
                applied_seq: self.applied_seq(),
                ..SyncIndexReport::default()
            });
        }
        if self.needs_rebuild() {
            let has_articles =
                !store.index_articles_batch(0, 1)?.is_empty();
            if has_articles {
                if let Some(rep) = self.rebuild_full_inner(
                    store,
                    false,
                    true,
                    cancel,
                    writer_threads,
                    body_reader,
                )? {
                    let sync_rep = self.sync_from_queue_inner(
                        store,
                        false,
                        cancel,
                        writer_threads.unwrap_or(1),
                        body_reader,
                    )?;
                    return Ok(SyncIndexReport {
                        entries_processed: rep.docs_indexed
                            + sync_rep.entries_processed,
                        docs_upserted: rep.docs_indexed
                            + sync_rep.docs_upserted,
                        bodies_indexed: rep.bodies_indexed
                            + sync_rep.bodies_indexed,
                        docs_deleted: sync_rep.docs_deleted,
                        applied_seq: sync_rep.applied_seq,
                    });
                }
                if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                    return Ok(SyncIndexReport {
                        applied_seq: self.applied_seq(),
                        ..SyncIndexReport::default()
                    });
                }
            } else {
                self.needs_rebuild.store(false, Ordering::Release);
            }
        }
        self.sync_from_queue_inner(
            store,
            false,
            cancel,
            writer_threads.unwrap_or(1),
            body_reader,
        )
    }
}

fn try_open_existing(
    index_dir: &Path,
) -> Result<Option<(Index, IndexSchema, i64)>, IndexError> {
    let meta_path = index_dir.join("meta.json");
    if !meta_path.exists() {
        return Ok(None);
    }
    let dir = MmapDirectory::open(index_dir).map_err(|e| {
        IndexError::InvalidInput(format!(
            "cannot open index directory: {e}"
        ))
    })?;
    let index = Index::open(dir)?;
    let Some(schema) = IndexSchema::from_existing(index.schema())
    else {
        return Err(IndexError::InvalidInput(
            "search index schema mismatch".to_owned(),
        ));
    };
    let metas = index.load_metas()?;
    let applied_seq = match metas.payload {
        Some(ref raw) => {
            let parsed: CommitPayload = serde_json::from_str(raw)?;
            parsed.seq
        }
        None => 0,
    };
    Ok(Some((index, schema, applied_seq)))
}

fn create_fresh_index(
    index_dir: &Path,
) -> Result<(Index, IndexSchema, i64), IndexError> {
    let schema = IndexSchema::build();
    let dir = MmapDirectory::open(index_dir).map_err(|e| {
        IndexError::InvalidInput(format!(
            "cannot create index directory: {e}"
        ))
    })?;
    let index = Index::create(
        dir,
        schema.schema.clone(),
        tantivy::IndexSettings::default(),
    )?;
    Ok((index, schema, 0))
}

fn clear_dir_contents(dir: &Path) -> Result<(), IndexError> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

/// Purge uncommitted segment and delete files left behind by an
/// abrupt crash (`SIGKILL`) before `meta.json` advanced.
///
/// Must be called while the caller holds `IndexWriter` (Tantivy's
/// exclusive writer lock) and before `prepare_commit()` allocates
/// new opstamps.  Any `<seg>.<opstamp>.del` with `opstamp >
/// metas.opstamp` is guaranteed uncommitted and invisible to live
/// searchers, so removing it prevents permanent `FileAlreadyExists`
/// failures on the next commit.
fn cleanup_uncommitted_index_files(
    index_dir: &Path,
    index: &Index,
    reader: &IndexReader,
    iw: &IndexWriter,
) {
    let _ = reader.reload();
    let _ = iw.garbage_collect_files().wait();
    let Ok(metas) = index.load_metas() else {
        return;
    };
    let committed_opstamp = metas.opstamp;
    let Ok(entries) = fs::read_dir(index_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let os = entry.file_name();
        let Some(name) = os.to_str() else {
            continue;
        };
        let Some(stem) = name.strip_suffix(".del") else {
            continue;
        };
        let Some((_, op_str)) = stem.rsplit_once('.') else {
            continue;
        };
        if let Ok(op) = op_str.parse::<u64>()
            && op > committed_opstamp
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn is_indexable_row(row: &IndexArticleRow) -> bool {
    if row.state <= ArticleState::Sparse.as_i64() {
        return false;
    }
    if (row.xflags & XFLAG_FORGOTTEN) != 0 {
        return false;
    }
    row.subject.is_some() || row.author.is_some()
}

fn build_document(
    schema: &IndexSchema,
    store: &StoreReader,
    body_reader: &mut dyn RawBodyReader,
    row: &IndexArticleRow,
    allow_body: bool,
) -> (TantivyDocument, bool) {
    let mut doc = TantivyDocument::default();
    if let Ok(aid_u64) = u64::try_from(row.aid.get()) {
        doc.add_u64(schema.aid, aid_u64);
    }
    for &gid in &row.groups {
        if let Ok(v) = u64::try_from(gid) {
            doc.add_u64(schema.group, v);
        }
    }
    for &sid in &row.servers {
        if let Ok(v) = u64::try_from(sid) {
            doc.add_u64(schema.server, v);
        }
    }
    doc.add_i64(schema.date, row.date.unwrap_or(0));

    if let Some(ref subj) = row.subject
        && !subj.is_empty()
    {
        doc.add_text(schema.subject, subj);
    }
    if let Some(ref from) = row.author
        && !from.is_empty()
    {
        doc.add_text(schema.from, from);
    }
    if let Some(ref extra) = row.extra {
        let to_text = extract_extra_recipients(extra);
        if !to_text.is_empty() {
            doc.add_text(schema.to, &to_text);
        }
    }

    if let Some(bits) = row.mime_class {
        let mc = MimeClass::from_bits(bits);
        for bit in mc.bit_positions() {
            doc.add_u64(schema.mclass, u64::from(bit));
        }
    } else {
        doc.add_u64(schema.mclass, MCLASS_UNKNOWN);
    }

    let mut indexed_body = false;
    if allow_body && let Some(raw) = body_reader.read_raw(store, row)
    {
        let (body, ident) = extract_searchable_body(&raw);
        if !body.is_empty() {
            doc.add_text(schema.body, &body);
        }
        if !ident.is_empty() {
            doc.add_text(schema.ident, &ident);
        }
        doc.add_u64(schema.tier, TIER_BODY);
        indexed_body = true;
    } else {
        doc.add_u64(schema.tier, TIER_HEADER);
    }

    (doc, indexed_body)
}

fn extract_extra_recipients(extra_json: &str) -> String {
    let Ok(val) =
        serde_json::from_str::<serde_json::Value>(extra_json)
    else {
        return String::new();
    };
    let mut parts = Vec::new();
    for key in ["to", "cc"] {
        if let Some(s) = val.get(key).and_then(|v| v.as_str())
            && !s.trim().is_empty()
        {
            parts.push(s.trim());
        }
    }
    parts.join(" ")
}

fn merge_all_segments(
    index: &Index,
    reader: &IndexReader,
    writer: &mut IndexWriter,
) -> Result<(), IndexError> {
    let segs = index.searchable_segment_ids()?;
    if segs.len() > 1 {
        let _ = writer.merge(&segs).wait();
    }
    reader.reload()?;
    let _ = writer.garbage_collect_files().wait();
    Ok(())
}

fn dir_size_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            total = total.saturating_add(dir_size_bytes(&path));
        } else if let Ok(meta) = entry.metadata() {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use nnus_mime::classify_raw;
    use nnus_pack::{PackWriter, Pool, RecordKind};
    use nnus_store::{
        ExpireBodyItem, FetchedBodyUpdate, MarkOp, OverviewFields,
        OverviewRow, PackMetaUpdate, StoreWriter,
    };

    use super::*;
    use crate::query::SearchMode;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "nnus-index-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn queue_replay_cjk_ident_patch_and_scoped_is_unread()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_dir("full");
        let db_path = dir.join("meta.sqlite");
        let idx_dir = dir.join("index");
        let pack_dir = dir.join("cache");
        fs::create_dir_all(&pack_dir)?;

        let writer = StoreWriter::open(&db_path)?;
        let reader = StoreReader::open(&db_path)?;
        let sid = writer.ensure_server("nntp", "test-nntp", "{}")?;
        let g1 = writer.ensure_group(sid, "comp.lang.rust", 0)?;
        let g2 = writer.ensure_group(sid, "comp.emacs.cjk", 0)?;

        let r1 = OverviewRow::from_fields(OverviewFields {
            group_name: "comp.lang.rust",
            num: 1,
            subject: "Patch for json_parse_buffer".to_owned(),
            author: "Alice <alice@gnu.org>".to_owned(),
            date_raw: "Mon, 12 Jan 2026 10:00:00 +0000",
            mid_raw: "<m1@example.org>",
            refs_raw: "",
            bytes: Some(400),
            lines: Some(12),
        });
        let r2 = OverviewRow::from_fields(OverviewFields {
            group_name: "comp.emacs.cjk",
            num: 1,
            subject: "中文搜索测试主题".to_owned(),
            author: "Bob <bob@example.org>".to_owned(),
            date_raw: "Tue, 13 Jan 2026 10:00:00 +0000",
            mid_raw: "<m2@example.org>",
            refs_raw: "",
            bytes: Some(200),
            lines: Some(8),
        });
        // Cross-posted article in both g1 and g2.
        let r3_g1 = OverviewRow::from_fields(OverviewFields {
            group_name: "comp.lang.rust",
            num: 2,
            subject: "Crossposted thread".to_owned(),
            author: "Carol <carol@example.org>".to_owned(),
            date_raw: "Wed, 14 Jan 2026 10:00:00 +0000",
            mid_raw: "<m3@example.org>",
            refs_raw: "",
            bytes: Some(200),
            lines: Some(6),
        });
        let r3_g2 = OverviewRow::from_fields(OverviewFields {
            group_name: "comp.emacs.cjk",
            num: 2,
            subject: "Crossposted thread".to_owned(),
            author: "Carol <carol@example.org>".to_owned(),
            date_raw: "Wed, 14 Jan 2026 10:00:00 +0000",
            mid_raw: "<m3@example.org>",
            refs_raw: "",
            bytes: Some(200),
            lines: Some(6),
        });
        let rows: Vec<OverviewRow> =
            [r1, r2, r3_g1, r3_g2].into_iter().flatten().collect();
        assert!(writer.import_overviews(sid, rows).is_ok());

        let aid1 = reader
            .lookup_by_mid("<m1@example.org>")
            .ok()
            .flatten()
            .map_or(0, |m| m.aid);
        let aid2 = reader
            .lookup_by_mid("<m2@example.org>")
            .ok()
            .flatten()
            .map_or(0, |m| m.aid);
        let aid3 = reader
            .lookup_by_mid("<m3@example.org>")
            .ok()
            .flatten()
            .map_or(0, |m| m.aid);
        assert!(aid1 > 0 && aid2 > 0 && aid3 > 0);

        // Fetch body with unified diff + code identifier for aid1.
        let raw_patch = concat!(
            "From: Alice <alice@gnu.org>\r\n",
            "To: Dev List <dev@gnu.org>\r\n",
            "Subject: Patch for json_parse_buffer\r\n",
            "Message-ID: <m1@example.org>\r\n",
            "\r\n",
            "> Quoted old line ignored_quote_token\r\n",
            "\r\n",
            "Fix in parser::decode_stream:\r\n",
            "diff --git a/src/a.rs b/src/a.rs\r\n",
            "--- a/src/a.rs\r\n",
            "+++ b/src/a.rs\r\n",
            "@@ -1,2 +1,2 @@\r\n",
            "-old_fn();\r\n",
            "+json_parse_buffer();\r\n"
        );
        writer.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)?;
        let pack_id = writer.allocate_next_pack_id()?;
        let pack_path = pack_dir.join("p1.nnpk");
        let mut pw = PackWriter::create(
            &pack_path,
            Pool::Cache,
            pack_id,
            None,
        )?;
        let appended = pw.append(
            Aid::new(aid1),
            RecordKind::ArticleRaw,
            raw_patch.as_bytes(),
        )?;
        pw.sync()?;
        let mc = classify_raw(raw_patch.as_bytes());
        let pack_meta = PackMetaUpdate {
            pack_id,
            pool: 1,
            generation: 1,
            path: pack_path.to_string_lossy().into_owned(),
            dict_id: 0,
            level: 3,
            state: 0,
            frames: 1,
            bytes: i64::try_from(pw.current_offset()).unwrap_or(0),
            live_frames: 1,
            live_bytes: i64::from(appended.comp_len),
            sealed: None,
        };
        writer.record_fetched_bodies(
            vec![FetchedBodyUpdate {
                aid: Aid::new(aid1),
                loc: appended.loc,
                body_h: [1u8; 16],
                bytes: i64::try_from(raw_patch.len()).unwrap_or(0),
                mime_class: Some(i64::from(mc.bits())),
                extra: Some(
                    r#"{"to":"Dev List <dev@gnu.org>"}"#.to_owned(),
                ),
            }],
            Some(pack_meta),
        )?;

        let idx = SearchIndex::open_or_create(&idx_dir)?;
        let rep = idx.sync_from_queue(&reader, false)?;
        let _ = writer.prune_index_queue(rep.applied_seq)?;
        assert_eq!(rep.docs_upserted, 3);
        assert_eq!(rep.bodies_indexed, 1);

        // 1. CJK bigram phrase search.
        let cjk_res =
            idx.search(&reader, &SearchRequest::global("中文搜索"))?;
        assert_eq!(
            cjk_res.aids,
            vec![u32::try_from(aid2).unwrap_or(0)]
        );

        // 2. Code identifier + has:patch + quote stripping + to:.
        let ident_res = idx.search(
            &reader,
            &SearchRequest::global(concat!(
                "ident:parser::decode_stream ",
                "has:patch to:dev@gnu.org"
            )),
        )?;
        assert_eq!(
            ident_res.aids,
            vec![u32::try_from(aid1).unwrap_or(0)]
        );
        let quote_res = idx.search(
            &reader,
            &SearchRequest::global("body:ignored_quote_token"),
        )?;
        assert!(quote_res.aids.is_empty());

        // 3. Exact mid: query via SQLite index.
        let mid_res = idx.search(
            &reader,
            &SearchRequest::global("mid:<m2@example.org>"),
        )?;
        assert_eq!(
            mid_res.aids,
            vec![u32::try_from(aid2).unwrap_or(0)]
        );

        // 4. Date range via fast field.
        let date_res = idx.search(
            &reader,
            &SearchRequest::global("date:2026-01-13..2026-01-13"),
        )?;
        assert_eq!(
            date_res.aids,
            vec![u32::try_from(aid2).unwrap_or(0)]
        );

        // 5. Divergent read state between g1 (read) and g2 (unread).
        writer.apply_marks(g1, vec![2], MarkOp::Read)?;
        writer.with_write_tx(move |tx| {
            tx.execute(
                "DELETE FROM mark WHERE grp = ?1 AND kind = 0",
                [g2.get()],
            )?;
            Ok(())
        })?;
        writer.apply_marks(g2, vec![1], MarkOp::Read)?;

        let g1_unread = idx.search(
            &reader,
            &SearchRequest {
                query: "is:unread".to_owned(),
                scope: SearchScope::Groups(vec![g1]),
                mode: SearchMode::General,
                limit: 100,
                within_aids: None,
                compute_scores: false,
            },
        )?;
        assert!(
            g1_unread
                .aids
                .contains(&u32::try_from(aid1).unwrap_or(0))
        );
        assert!(
            !g1_unread
                .aids
                .contains(&u32::try_from(aid3).unwrap_or(0))
        );

        let g2_unread = idx.search(
            &reader,
            &SearchRequest {
                query: "is:unread".to_owned(),
                scope: SearchScope::Groups(vec![g2]),
                mode: SearchMode::General,
                limit: 100,
                within_aids: None,
                compute_scores: false,
            },
        )?;
        assert_eq!(
            g2_unread.aids,
            vec![u32::try_from(aid3).unwrap_or(0)]
        );

        // 6. within_aids BodyOnly reports partial + unindexed.
        let mut within = crate::AidFilter::new();
        within.insert(u32::try_from(aid1).unwrap_or(0));
        within.insert(u32::try_from(aid2).unwrap_or(0));
        within.insert(u32::try_from(aid3).unwrap_or(0));
        let body_lim = idx.search(
            &reader,
            &SearchRequest {
                query: "json_parse_buffer".to_owned(),
                scope: SearchScope::All,
                mode: SearchMode::BodyOnly,
                limit: 100,
                within_aids: Some(within),
                compute_scores: false,
            },
        )?;
        assert_eq!(
            body_lim.aids,
            vec![u32::try_from(aid1).unwrap_or(0)]
        );
        assert!(body_lim.partial);
        assert_eq!(body_lim.unindexed, 2);

        // 7. Crash replay idempotency: duplicate queue entries yield
        //    zero duplicate docs after reopen.
        let cur_seq = idx.applied_seq();
        writer.with_write_tx(move |tx| {
            tx.execute(
                "INSERT INTO index_queue(aid, op) VALUES (?1, 2)",
                [aid1],
            )?;
            tx.execute(
                "INSERT INTO index_queue(aid, op) VALUES (?1, 1)",
                [aid2],
            )?;
            Ok(())
        })?;
        drop(idx);
        let idx2 = SearchIndex::open_or_create(&idx_dir)?;
        assert_eq!(idx2.applied_seq(), cur_seq);
        let rep2 = idx2.sync_from_queue(&reader, false)?;
        let _ = writer.prune_index_queue(rep2.applied_seq)?;
        let st = idx2.status(&reader)?;
        assert_eq!(st.docs, 3);
        assert_eq!(st.body_docs, 1);
        assert_eq!(st.header_docs, 2);

        // 8. Expiring body (op = 3 drop_body) demotes to tier = 0
        //    while preserving `has:patch` (`mclass`).
        writer.expire_article_bodies(vec![ExpireBodyItem {
            aid: Aid::new(aid1),
            old_loc: appended.loc,
            comp_bytes: i64::from(appended.comp_len),
        }])?;
        let rep3 = idx2.sync_from_queue(&reader, false)?;
        let _ = writer.prune_index_queue(rep3.applied_seq)?;
        let st_exp = idx2.status(&reader)?;
        assert_eq!(st_exp.docs, 3);
        assert_eq!(st_exp.body_docs, 0);
        assert_eq!(st_exp.header_docs, 3);
        let patch_after = idx2
            .search(&reader, &SearchRequest::global("has:patch"))?;
        assert_eq!(
            patch_after.aids,
            vec![u32::try_from(aid1).unwrap_or(0)]
        );
        let ident_after = idx2.search(
            &reader,
            &SearchRequest::global("ident:parser::decode_stream"),
        )?;
        assert!(ident_after.aids.is_empty());

        // 9. Forgetting header (op = 4 delete) removes doc.
        writer.forget_article_headers(vec![Aid::new(aid2)])?;
        let rep4 = idx2.sync_from_queue(&reader, false)?;
        let _ = writer.prune_index_queue(rep4.applied_seq)?;
        let st_del = idx2.status(&reader)?;
        assert_eq!(st_del.docs, 2);

        // 10. Full rebuild matches exact live document count, and
        //     unclassified overview rows index MCLASS_UNKNOWN (255).
        let rb = idx2.rebuild_full(&reader, true)?;
        let _ = writer.prune_index_queue(rb.applied_seq)?;
        assert_eq!(rb.docs_indexed, 2);
        assert_eq!(rb.bodies_indexed, 0);
        let searcher = idx2.reader.searcher();
        let unk_freq = searcher.doc_freq(&Term::from_field_u64(
            idx2.schema.mclass,
            MCLASS_UNKNOWN,
        ))?;
        assert_eq!(unk_freq, 1);

        // 11. Cooperative cancellation exits cleanly without work.
        let cancelled = AtomicBool::new(true);
        let cancel_rep =
            idx2.recover_or_sync_cancellable(&reader, &cancelled)?;
        assert_eq!(cancel_rep.entries_processed, 0);

        // 12. Fresh empty index (`needs_rebuild == true`) on a
        //     non-empty store falls back to SQLite `LIKE` search
        //     with `partial = true` and `used_like_fallback = true`.
        let cold_dir = dir.join("index-cold");
        let cold_idx = SearchIndex::open_or_create(&cold_dir)?;
        assert!(cold_idx.needs_rebuild());
        assert!(!cold_idx.is_rebuilding());
        let fb = cold_idx
            .search(&reader, &SearchRequest::global("Crossposted"))?;
        assert!(fb.partial);
        assert!(fb.used_like_fallback);
        assert_eq!(fb.aids, vec![u32::try_from(aid3).unwrap_or(0)]);

        // 13. BM25 `compute_scores` produces normalized 1..=100
        //     scores on positive text queries (both bounded and
        //     bitmap collectors) and stays empty for mark-only or
        //     non-scoring requests.
        let mut req_text = SearchRequest::global("Crossposted");
        req_text.compute_scores = true;
        let scored_bounded = idx2.search(&reader, &req_text)?;
        assert!(!scored_bounded.used_like_fallback);
        assert_eq!(
            scored_bounded
                .scores
                .get(&u32::try_from(aid3).unwrap_or(0))
                .copied(),
            Some(100)
        );

        let mut req_bitmap = SearchRequest {
            query: "Crossposted".to_owned(),
            scope: SearchScope::Groups(vec![g2]),
            mode: SearchMode::General,
            limit: 100,
            within_aids: None,
            compute_scores: true,
        };
        let scored_bitmap = idx2.search(&reader, &req_bitmap)?;
        assert_eq!(
            scored_bitmap
                .scores
                .get(&u32::try_from(aid3).unwrap_or(0))
                .copied(),
            Some(100)
        );

        req_bitmap.query = "is:unread".to_owned();
        let mark_only = idx2.search(&reader, &req_bitmap)?;
        assert!(mark_only.scores.is_empty());

        let no_scores = idx2
            .search(&reader, &SearchRequest::global("Crossposted"))?;
        assert!(no_scores.scores.is_empty());

        let _ = writer.shutdown();
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn crash_orphaned_del_files_are_cleaned_before_commit()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = temp_dir("crash-del");
        let db_path = dir.join("meta.sqlite");
        let idx_dir = dir.join("index");

        let writer = StoreWriter::open(&db_path)?;
        let reader = StoreReader::open(&db_path)?;
        let sid = writer.ensure_server("nntp", "test-nntp", "{}")?;
        let _g = writer.ensure_group(sid, "comp.crash", 0)?;
        let r1 = OverviewRow::from_fields(OverviewFields {
            group_name: "comp.crash",
            num: 1,
            subject: "Crash recovery article".to_owned(),
            author: "Alice <alice@gnu.org>".to_owned(),
            date_raw: "Mon, 12 Jan 2026 10:00:00 +0000",
            mid_raw: "<crash1@example.org>",
            refs_raw: "",
            bytes: Some(120),
            lines: Some(4),
        });
        let rows: Vec<OverviewRow> = r1.into_iter().collect();
        writer.import_overviews(sid, rows)?;

        let idx = SearchIndex::open_or_create(&idx_dir)?;
        let rep = idx.sync_from_queue(&reader, false)?;
        assert_eq!(rep.docs_upserted, 1);

        // Simulate SIGKILL mid-commit leaving uncommitted `.del`
        // files at future opstamps (both tracked in `.managed.json`
        // and untracked on disk).
        let metas = idx.index.load_metas()?;
        let seg_uuid = metas
            .segments
            .first()
            .ok_or("missing segment")?
            .id()
            .uuid_string();
        let next_op1 = metas.opstamp + 1;
        let next_op2 = metas.opstamp + 2;
        let orphan1 = format!("{seg_uuid}.{next_op1}.del");
        let orphan2 = format!("{seg_uuid}.{next_op2}.del");
        fs::write(idx_dir.join(&orphan1), b"partial-del-1")?;
        fs::write(idx_dir.join(&orphan2), b"partial-del-2")?;
        let managed_path = idx_dir.join(".managed.json");
        if managed_path.is_file() {
            let mut list: Vec<String> = serde_json::from_str(
                &fs::read_to_string(&managed_path)?,
            )?;
            list.push(orphan1.clone());
            fs::write(&managed_path, serde_json::to_string(&list)?)?;
        }
        drop(idx);

        // Enqueue an update (which deletes + re-adds `aid1`,
        // allocating `next_op1`/`next_op2`) and reopen.
        let aid1 = reader
            .lookup_by_mid("<crash1@example.org>")?
            .ok_or("missing aid1")?
            .aid;
        writer.with_write_tx(move |tx| {
            tx.execute(
                "INSERT INTO index_queue(aid, op) VALUES (?1, 1)",
                [aid1],
            )?;
            Ok(())
        })?;

        let idx2 = SearchIndex::open_or_create(&idx_dir)?;
        let rep2 = idx2.sync_from_queue(&reader, false)?;
        assert_eq!(rep2.docs_upserted, 1);
        assert_eq!(idx2.status(&reader)?.docs, 1);

        let _ = writer.shutdown();
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
