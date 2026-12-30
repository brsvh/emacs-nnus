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

//! Read-only WAL SQLite reader pool handle and query submodule index.

mod article;
mod feed;
mod group;
mod imap;
mod index;
mod maildir;
mod marks;
pub(crate) mod oplog;
mod pack;
mod server;
mod topic;
mod types;
mod verify;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OpenFlags};

use crate::StoreError;
use crate::schema::apply_pragmas;

pub use imap::{ImapArticleLocation, ImapGroupSyncState};
pub use oplog::{
    GroupOplogSummary, OPLOG_ROW_FAILED, OPLOG_ROW_PENDING,
};
pub use types::{
    AgentFetchCandidate, ArticleLocHint, ArticleLocRow,
    ArticleOrigin, ArticleRecord, ArticleRevRow, BodyLocator,
    BrowseGroupPage, BrowseGroupRow, DbStats, ExpiryCandidateRow,
    FeedGroupRow, FeedItemRow, FeedStateRow, FetchSelector,
    GlobalMarkCounts, GroupDescription, GroupEpochInfo,
    GroupExportEntry, GroupSummary, GroupSyncState, GroupSyncTarget,
    GroupViewMeta, GroupWireRow, IndexArticleRow, IndexQueueEntry,
    IndexQueueStats, MaildirBodyLocation, MaildirEntryHit,
    MaildirEntryRow, MaildirFolderStateRow, MessageLookup,
    PackFileLocation, PackRow, PendingBodyTarget, PrimaryGroupInfo,
    ReferArticleInfo, ReferServerRow, ServerRow, SparseCandidate,
    SummaryRow, TableStat, TopicMemberRecord, TopicRecord,
    TopicWireList, VerifyReport,
};

/// Read-only WAL handle to `meta.sqlite`.
pub struct StoreReader {
    pub(crate) path: PathBuf,
    pub(crate) conn: Connection,
}

impl fmt::Debug for StoreReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreReader")
            .field("path", &self.path)
            .finish()
    }
}

impl StoreReader {
    /// Open `db_path` in read-only WAL mode.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Sqlite`] if the file cannot be opened.
    pub fn open(db_path: &Path) -> Result<Self, StoreError> {
        if db_path.as_os_str().is_empty() {
            return Err(StoreError::InvalidInput(
                "database path cannot be empty".to_owned(),
            ));
        }
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        apply_pragmas(&conn, true)?;
        Ok(Self {
            path: db_path.to_path_buf(),
            conn,
        })
    }

    /// Run a read-only query closure against the underlying WAL
    /// connection (`query_only = ON`).
    ///
    /// # Errors
    ///
    /// Propagates any [`StoreError`] returned by `f`.
    pub fn with_conn<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&Connection) -> Result<T, StoreError>,
    {
        f(&self.conn)
    }
}

/// Thread-safe pool of warm read-only WAL [`StoreReader`] handles.
///
/// Checking out a reader reuses an idle connection when available
/// and lazily opens a fresh connection otherwise; connections return
/// to the pool only after `Ok` closures so errored handles are
/// discarded.
#[derive(Clone)]
pub struct StoreReaderPool {
    db_path: Arc<PathBuf>,
    max_idle: usize,
    idle: Arc<Mutex<Vec<StoreReader>>>,
}

impl fmt::Debug for StoreReaderPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreReaderPool")
            .field("db_path", &self.db_path)
            .field("max_idle", &self.max_idle)
            .finish_non_exhaustive()
    }
}

impl StoreReaderPool {
    /// Create a pool backed by `db_path` retaining up to `max_idle`
    /// warm readers.
    #[must_use]
    pub fn new(db_path: impl Into<PathBuf>, max_idle: usize) -> Self {
        Self {
            db_path: Arc::new(db_path.into()),
            max_idle: max_idle.max(1),
            idle: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Return the database path served by this pool.
    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Execute `f` with a checked-out [`StoreReader`], returning the
    /// reader to the pool if `f` succeeds and capacity remains.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError`] when opening a reader fails or `f`
    /// returns an error.
    pub fn with_reader<F, T>(&self, f: F) -> Result<T, StoreError>
    where
        F: FnOnce(&StoreReader) -> Result<T, StoreError>,
    {
        self.try_with_reader(f)
    }

    /// Execute `f` with a checked-out [`StoreReader`] using a custom
    /// error type `E: From<StoreError>`.
    ///
    /// # Errors
    ///
    /// Returns `E` when opening a reader fails or `f` returns an
    /// error.
    pub fn try_with_reader<F, T, E>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&StoreReader) -> Result<T, E>,
        E: From<StoreError>,
    {
        let pooled = self.idle.lock().ok().and_then(|mut g| g.pop());
        let reader = match pooled {
            Some(r) => r,
            None => StoreReader::open(&self.db_path)?,
        };
        let out = f(&reader);
        if out.is_ok()
            && let Ok(mut g) = self.idle.lock()
            && g.len() < self.max_idle
        {
            g.push(reader);
        }
        out
    }

    /// Drop all idle cached reader connections.
    pub fn clear_idle(&self) {
        if let Ok(mut g) = self.idle.lock() {
            g.clear();
        }
    }
}
