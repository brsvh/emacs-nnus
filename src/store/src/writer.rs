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

mod cmd;
mod engine;
mod feed;
mod group;
mod group_data;
mod group_order;
mod imap;
mod lifecycle;
mod maildir;
mod marks;
mod marks_bulk;
mod marks_global;
mod oplog;
mod overview;
mod pack;
mod server;
mod topic;
mod transfer;
mod types;

#[cfg(test)]
mod tests;

use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use nnus_core::PackRepairer;
use rusqlite::{Connection, Transaction};

use cmd::{Reply, WriteCmd};
use engine::WriterEngine;

use crate::StoreError;
use crate::marks::GlobalMarks;
use crate::recovery::{RecoveryReport, recover_connection};
use crate::schema::init_schema;

pub use imap::{
    ImapFlagChange, ImapNewMessage, ImapSyncBatch,
    ImapSyncBatchResult,
};
pub use oplog::{MaildirWritebackCommit, MaildirWritebackRename};
pub use transfer::{
    AttachArticleRequest, AttachArticleResult, AttachMaildirEntry,
    AttachNewMessage, AttachPackUpdate, DeleteGroupResult,
    RemoveArticlesResult,
};
pub use types::{
    ActiveGroupEntry, ArticleLocMigration, EpochRemapResult,
    ExpireBodyItem, FeedGroupUpsert, FeedNewEntry, FeedPollCommit,
    FeedPollCommitResult, FeedStateUpdate, FeedUpdatedEntry,
    FetchedBodyUpdate, ImportBatchResult, MaildirEntryRefresh,
    MaildirNewEntry, MaildirRemovedEntry, MaildirScanCommit,
    MaildirScanResult, MaildirUpdatedEntry, MarkBatchResult,
    MarkUpdateResult, OverviewFields, OverviewRow, PackMetaUpdate,
    ReferredArticleUpdate, SelectArticleResult, TargetPackUpdate,
    parse_overview_tsv_line, persist_group_descriptions,
};

const WRITER_QUEUE_CAP: usize = 64;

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
    /// Open or create `db_path`, initialize all 25 `STRICT` tables,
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

    /// Open or create `db_path`, initialize all 25 `STRICT` tables,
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
