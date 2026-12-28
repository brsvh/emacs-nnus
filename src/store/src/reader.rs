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
mod group;
mod index;
mod marks;
mod pack;
mod server;
mod topic;
mod types;
mod verify;

use std::fmt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};

use crate::StoreError;
use crate::schema::apply_pragmas;

pub use types::{
    AgentFetchCandidate, ArticleLocRow, ArticleOrigin, ArticleRecord,
    BrowseGroupPage, BrowseGroupRow, DbStats, ExpiryCandidateRow,
    FetchSelector, GlobalMarkCounts, GroupDescription,
    GroupEpochInfo, GroupSummary, GroupSyncState, GroupSyncTarget,
    GroupViewMeta, GroupWireRow, IndexArticleRow, IndexQueueEntry,
    IndexQueueStats, MessageLookup, PackFileLocation, PackRow,
    PendingBodyTarget, PrimaryGroupInfo, ReferArticleInfo,
    ReferServerRow, ServerRow, SparseCandidate, SummaryRow,
    TableStat, TopicMemberRecord, TopicRecord, TopicWireList,
    VerifyReport,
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
