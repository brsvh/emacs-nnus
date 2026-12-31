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

//! Shared `nnusd` runtime state: single-writer/pooled-reader store
//! handles, protocol backends, dedicated workers, and policy state.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex as StdMutex, Weak};

use nnus_core::{Aid, GroupId, now_unix_secs};
use nnus_index::SearchIndex;
use nnus_pack::PackFsckRepairer;
use nnus_proto::{RpcErrorCode, ServerStateEvent};
use nnus_store::{
    SERVER_STATE_DISABLED, SERVER_STATE_ERROR, SERVER_STATE_OFFLINE,
    StoreError, StoreReader, StoreReaderPool, StoreWriter,
};
use nnus_sync::{
    BackendHub, FeedHttpClient, NntpRuntime, TransferContext,
};
use tokio::sync::{Mutex as AsyncMutex, Notify, watch};

use crate::errors::map_store_err;
use crate::events::EventHub;
use crate::jobs::JobCoordinator;
use crate::rpc::MethodRegistry;
use crate::stage::StageManager;
use crate::views::ViewManager;

const DEFAULT_READER_POOL_SIZE: usize = 16;

/// Thread-safe group kill-ring history (`(gid, prev_level)` batches)
/// backing `group.kill` and `group.yank`.
pub(crate) type KillRing = Arc<StdMutex<Vec<Vec<(i64, i64)>>>>;

/// Deferred background maintenance closure executed by the
/// single-threaded maintenance worker.
pub(crate) struct MaintTask(pub(crate) Box<dyn FnOnce() + Send>);

impl fmt::Debug for MaintTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MaintTask")
    }
}

/// In-memory runtime connection state and last error for one server.
#[derive(Debug, Clone)]
pub(crate) struct ServerRuntimeInfo {
    pub(crate) state: String,
    pub(crate) last_error: Option<String>,
}

/// Unified single-writer and warm-reader-pool handles for `nnusd`.
///
/// All production SQLite writes in `nnusd` flow through the single
/// lazy-initialized [`StoreWriter`], and all reads flow through the
/// shared [`StoreReaderPool`].
#[derive(Debug, Clone)]
pub(crate) struct StoreHandles {
    meta_db_file: Arc<PathBuf>,
    writer: Arc<StdMutex<Option<StoreWriter>>>,
    readers: StoreReaderPool,
}

impl StoreHandles {
    /// Create lazy-initialized reader pool and writer handles for
    /// `meta_db_file`.
    pub(crate) fn new(
        meta_db_file: PathBuf,
        initial_writer: Option<StoreWriter>,
    ) -> Self {
        let readers = StoreReaderPool::new(
            meta_db_file.clone(),
            DEFAULT_READER_POOL_SIZE,
        );
        Self {
            meta_db_file: Arc::new(meta_db_file),
            writer: Arc::new(StdMutex::new(initial_writer)),
            readers,
        }
    }

    /// Return the configured `meta.sqlite` file path.
    pub(crate) fn db_path(&self) -> &Path {
        &self.meta_db_file
    }

    /// Return the shared read-only SQLite connection pool.
    pub(crate) fn reader_pool(&self) -> &StoreReaderPool {
        &self.readers
    }

    /// Return a cheap clone of the daemon's sole [`StoreWriter`],
    /// lazily initializing the database with pack crash-recovery on
    /// first use.
    pub(crate) fn writer(
        &self,
    ) -> Result<StoreWriter, (RpcErrorCode, String)> {
        let mut guard = self.writer.lock().map_err(|_| {
            (
                RpcErrorCode::InternalError,
                "store writer lock poisoned".to_owned(),
            )
        })?;
        if let Some(ref w) = *guard {
            return Ok(w.clone());
        }
        let w = StoreWriter::open_with_pack_repair(
            &self.meta_db_file,
            Some(Arc::new(PackFsckRepairer)),
        )
        .map_err(map_store_err)?;
        *guard = Some(w.clone());
        Ok(w)
    }

    /// Execute a blocking write closure on the daemon's sole
    /// [`StoreWriter`].
    pub(crate) fn with_writer<F, T>(
        &self,
        f: F,
    ) -> Result<T, (RpcErrorCode, String)>
    where
        F: FnOnce(&StoreWriter) -> Result<T, StoreError>,
    {
        let writer = self.writer()?;
        f(&writer).map_err(map_store_err)
    }

    /// Execute a blocking closure requiring both the sole
    /// [`StoreWriter`] and a warm pooled [`StoreReader`].
    pub(crate) fn with_writer_and_reader<F, T>(
        &self,
        f: F,
    ) -> Result<T, (RpcErrorCode, String)>
    where
        F: FnOnce(
            &StoreWriter,
            &StoreReader,
        ) -> Result<T, (RpcErrorCode, String)>,
    {
        let writer = self.writer()?;
        self.with_reader(|reader| f(&writer, reader))
    }

    /// Execute a blocking read closure using a warm pooled
    /// [`StoreReader`], initializing the database once if absent.
    pub(crate) fn with_reader<F, T>(
        &self,
        f: F,
    ) -> Result<T, (RpcErrorCode, String)>
    where
        F: FnOnce(&StoreReader) -> Result<T, (RpcErrorCode, String)>,
    {
        if !self.meta_db_file.exists() {
            let _ = self.writer()?;
        }
        let mut out_err: Option<(RpcErrorCode, String)> = None;
        let res =
            self.readers.with_reader(|reader| match f(reader) {
                Ok(v) => Ok(Some(v)),
                Err(e) => {
                    out_err = Some(e);
                    Ok(None)
                }
            });
        match res {
            Ok(Some(v)) => Ok(v),
            Ok(None) => Err(out_err.unwrap_or_else(|| {
                (
                    RpcErrorCode::InternalError,
                    "reader closure failed".to_owned(),
                )
            })),
            Err(e) => Err((
                RpcErrorCode::StoreError,
                format!("failed opening store: {e}"),
            )),
        }
    }

    /// Drop idle pooled readers and shut down the writer thread.
    pub(crate) fn shutdown(&self) {
        self.readers.clear_idle();
        if let Ok(mut guard) = self.writer.lock()
            && let Some(w) = guard.take()
        {
            let _ = w.shutdown();
        }
    }
}

/// Dedicated background search-index and maintenance worker handles.
#[derive(Debug)]
pub(crate) struct WorkerHub {
    pub(crate) search_index: Arc<StdMutex<Option<Arc<SearchIndex>>>>,
    pub(crate) index_wakeup: Arc<(StdMutex<bool>, Condvar)>,
    pub(crate) oplog_wakeup: Arc<Notify>,
    pub(crate) oplog_drain_lock: Arc<AsyncMutex<()>>,
    pub(crate) shutdown_flag: Arc<AtomicBool>,
    pub(crate) maint_tx:
        StdMutex<Option<std::sync::mpsc::SyncSender<MaintTask>>>,
}

impl WorkerHub {
    /// Create a worker hub holding the shutdown flag, index wakeup
    /// channel, oplog drainer notifier, and optional maintenance
    /// thread sender.
    pub(crate) fn new(
        maint_tx: Option<std::sync::mpsc::SyncSender<MaintTask>>,
    ) -> Self {
        Self {
            search_index: Arc::new(StdMutex::new(None)),
            index_wakeup: Arc::new((
                StdMutex::new(false),
                Condvar::new(),
            )),
            oplog_wakeup: Arc::new(Notify::new()),
            oplog_drain_lock: Arc::new(AsyncMutex::new(())),
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            maint_tx: StdMutex::new(maint_tx),
        }
    }
}

/// Mutable runtime policy and server-status state for `nnusd`.
#[derive(Debug)]
pub(crate) struct RuntimePolicyState {
    pub(crate) config_reload_tx: watch::Sender<u64>,
    pub(crate) kill_ring: KillRing,
    pub(crate) show_empty_topics: Arc<AtomicBool>,
    pub(crate) plugged: Arc<AtomicBool>,
    pub(crate) server_rt:
        Arc<StdMutex<HashMap<i64, ServerRuntimeInfo>>>,
    pub(crate) group_last_sync: Arc<StdMutex<HashMap<i64, i64>>>,
    pub(crate) idle_active: Arc<StdMutex<HashSet<(i64, String)>>>,
}

impl RuntimePolicyState {
    /// Create runtime policy state initialized with `initial_plugged`
    /// and the config-reload watch broadcaster.
    pub(crate) fn new(
        config_reload_tx: watch::Sender<u64>,
        initial_plugged: bool,
    ) -> Self {
        Self {
            config_reload_tx,
            kill_ring: Arc::new(StdMutex::new(Vec::new())),
            show_empty_topics: Arc::new(AtomicBool::new(true)),
            plugged: Arc::new(AtomicBool::new(initial_plugged)),
            server_rt: Arc::new(StdMutex::new(HashMap::new())),
            group_last_sync: Arc::new(StdMutex::new(HashMap::new())),
            idle_active: Arc::new(StdMutex::new(HashSet::new())),
        }
    }
}

/// Shared runtime state owned by `nnusd` across all IPC sessions and
/// background workers.
#[derive(Debug)]
pub(crate) struct DaemonState {
    pub(crate) store: StoreHandles,
    pub(crate) backends: BackendHub,
    pub(crate) feed_client: FeedHttpClient,
    pub(crate) workers: WorkerHub,
    pub(crate) policy: RuntimePolicyState,
    pub(crate) cache_pack_dir: PathBuf,
    pub(crate) persistent_dir: PathBuf,
    pub(crate) index_dir: PathBuf,
    pub(crate) config_file: PathBuf,
    pub(crate) stage: Arc<StageManager>,
    pub(crate) restore_lock: Arc<AsyncMutex<()>>,
    pub(crate) article_fetch_locks:
        Arc<StdMutex<HashMap<i64, Weak<AsyncMutex<()>>>>>,
    pub(crate) jobs: Arc<JobCoordinator>,
    pub(crate) events: Arc<EventHub>,
    pub(crate) views: Arc<ViewManager>,
    pub(crate) registry: MethodRegistry,
}

impl DaemonState {
    #[cfg(test)]
    pub(crate) fn new_for_tests(
        dir: &Path,
        stage: Arc<StageManager>,
    ) -> Self {
        Self::new_for_tests_with_registry(
            dir,
            stage,
            MethodRegistry::default_registry(),
        )
    }

    #[cfg(test)]
    pub(crate) fn new_for_tests_with_registry(
        dir: &Path,
        stage: Arc<StageManager>,
        registry: MethodRegistry,
    ) -> Self {
        let (config_reload_tx, _) = watch::channel(0u64);
        let nntp = Arc::new(NntpRuntime::new(
            nnus_core::NnusConfig::default(),
        ));
        Self {
            store: StoreHandles::new(dir.join("meta.sqlite"), None),
            backends: BackendHub::with_nntp(nntp),
            feed_client: FeedHttpClient::new(),
            workers: WorkerHub::new(None),
            policy: RuntimePolicyState::new(config_reload_tx, true),
            cache_pack_dir: dir.join("cache"),
            persistent_dir: dir.join("persistent"),
            index_dir: dir.join("index"),
            config_file: dir.join("config.toml"),
            stage,
            restore_lock: Arc::new(AsyncMutex::new(())),
            article_fetch_locks: Arc::new(StdMutex::new(
                HashMap::new(),
            )),
            jobs: Arc::new(JobCoordinator::new()),
            events: Arc::new(EventHub::new()),
            views: Arc::new(ViewManager::new()),
            registry,
        }
    }

    pub(crate) fn nntp(&self) -> &Arc<NntpRuntime> {
        self.backends.nntp_runtime()
    }

    /// Return the configured `meta.sqlite` file path.
    pub(crate) fn db_path(&self) -> &Path {
        self.store.db_path()
    }

    /// Record the current UTC Unix timestamp as the last completed
    /// sync time for `group_id`.
    pub(crate) fn record_group_sync(&self, group_id: GroupId) {
        let mut guard = match self.policy.group_last_sync.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.insert(group_id.get(), now_unix_secs());
    }

    /// Return the last recorded in-memory sync Unix timestamp for
    /// `group_id`, if any.
    pub(crate) fn last_group_sync(
        &self,
        group_id: GroupId,
    ) -> Option<i64> {
        let guard = match self.policy.group_last_sync.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.get(&group_id.get()).copied()
    }

    /// Snapshot all in-memory group last-sync timestamps under a
    /// short lock.
    pub(crate) fn snapshot_group_last_sync(
        &self,
    ) -> HashMap<i64, i64> {
        let guard = match self.policy.group_last_sync.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    /// Record that `(sid, mailbox)` currently has an active RFC 2177
    /// IMAP `IDLE` watcher.
    pub(crate) fn mark_imap_idle(&self, sid: i64, mailbox: &str) {
        let mut guard = match self.policy.idle_active.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.insert((sid, mailbox.to_owned()));
    }

    /// Remove `(sid, mailbox)` from the active IMAP `IDLE` watcher
    /// set.
    pub(crate) fn clear_imap_idle(&self, sid: i64, mailbox: &str) {
        let mut guard = match self.policy.idle_active.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.remove(&(sid, mailbox.to_owned()));
    }

    /// Snapshot the active `(server_id, mailbox)` IMAP `IDLE` set
    /// under a short lock.
    pub(crate) fn snapshot_imap_idle(
        &self,
    ) -> HashSet<(i64, String)> {
        let guard = match self.policy.idle_active.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    pub(crate) async fn shared_writer(
        &self,
    ) -> Result<StoreWriter, String> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.writer())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|(_, msg)| msg)
    }

    pub(crate) fn notify_index_dirty(&self) {
        let (lock, cvar) = &*self.workers.index_wakeup;
        if let Ok(mut dirty) = lock.lock() {
            *dirty = true;
            cvar.notify_one();
        }
    }

    pub(crate) fn notify_oplog_dirty(&self) {
        self.workers.oplog_wakeup.notify_one();
    }

    pub(crate) async fn transfer_context(
        &self,
    ) -> Result<TransferContext, (RpcErrorCode, String)> {
        let store = self.store.clone();
        let writer =
            tokio::task::spawn_blocking(move || store.writer())
                .await
                .map_err(|e| {
                    (RpcErrorCode::InternalError, e.to_string())
                })??;
        let data_dir = self
            .persistent_dir
            .parent()
            .or_else(|| self.db_path().parent())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        Ok(TransferContext {
            runtime: Arc::clone(self.nntp()),
            writer,
            reader_pool: self.store.reader_pool().clone(),
            data_dir,
            persistent_dir: self.persistent_dir.clone(),
            cache_dir: self.cache_pack_dir.clone(),
        })
    }

    /// Run a heavy maintenance closure (expiry/compaction) on the
    /// dedicated `nnus-maint-worker` OS thread instead of Tokio's
    /// foreground `spawn_blocking` pool.
    pub(crate) async fn run_on_maint_worker<F, T>(
        &self,
        f: F,
    ) -> Result<T, String>
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let tx_opt = match self.workers.maint_tx.lock() {
            Ok(g) => g.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        if let Some(tx) = tx_opt {
            let (rtx, rrx) = tokio::sync::oneshot::channel();
            let job = MaintTask(Box::new(move || {
                let _ = rtx.send(f());
            }));
            let sent = tokio::task::spawn_blocking(move || {
                tx.send(job).is_ok()
            })
            .await
            .unwrap_or(false);
            if !sent {
                return Err("maintenance worker closed".to_owned());
            }
            rrx.await
                .map_err(|_| "maintenance worker stopped".to_owned())
        } else {
            tokio::task::spawn_blocking(f)
                .await
                .map_err(|e| format!("maintenance task failed: {e}"))
        }
    }

    pub(crate) fn notify_config_reload(&self) {
        self.policy.config_reload_tx.send_modify(|v| {
            *v = v.wrapping_add(1);
        });
    }

    pub(crate) fn is_plugged(&self) -> bool {
        self.policy.plugged.load(Ordering::Acquire)
    }

    pub(crate) fn set_plugged(&self, plugged: bool) {
        self.policy.plugged.store(plugged, Ordering::Release);
    }

    pub(crate) fn effective_server_state(
        &self,
        sid: i64,
        kind: &str,
        db_state: i64,
    ) -> (String, Option<String>) {
        if kind == "local" {
            return ("opened".to_owned(), None);
        }
        let guard = match self.policy.server_rt.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(info) = guard.get(&sid) {
            return (info.state.clone(), info.last_error.clone());
        }
        let st = match db_state {
            SERVER_STATE_DISABLED => "denied",
            SERVER_STATE_OFFLINE => "offline",
            SERVER_STATE_ERROR => "error",
            _ => "closed",
        };
        (st.to_owned(), None)
    }

    pub(crate) fn is_server_denied(
        &self,
        sid: i64,
        db_state: i64,
    ) -> bool {
        let guard = match self.policy.server_rt.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(info) = guard.get(&sid) {
            return info.state == "denied";
        }
        db_state == SERVER_STATE_DISABLED
    }

    pub(crate) fn is_server_explicitly_offline(
        &self,
        sid: i64,
        db_state: i64,
    ) -> bool {
        let guard = match self.policy.server_rt.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(info) = guard.get(&sid) {
            return info.state == "offline";
        }
        db_state == SERVER_STATE_OFFLINE
    }

    pub(crate) fn is_server_network_blocked(
        &self,
        sid: i64,
        db_state: i64,
    ) -> bool {
        !self.is_plugged()
            || self.is_server_denied(sid, db_state)
            || self.is_server_explicitly_offline(sid, db_state)
    }

    /// Return whether operations for server `sid` of `kind` are
    /// currently blocked.
    ///
    /// Local `maildir` and `local` servers already reside on disk and
    /// ignore global network `unplugged` mode (`J j`), respecting
    /// only per-server `denied` or explicit `offline` state.
    pub(crate) fn is_server_blocked_for_kind(
        &self,
        sid: i64,
        kind: &str,
        db_state: i64,
    ) -> bool {
        if matches!(kind, "maildir" | "local") {
            self.is_server_denied(sid, db_state)
                || self.is_server_explicitly_offline(sid, db_state)
        } else {
            self.is_server_network_blocked(sid, db_state)
        }
    }

    /// Return whether a feed group under server `sid` is blocked by
    /// server state or global unplugged mode.
    ///
    /// User-explicit local `file://` feeds remain pollable while
    /// unplugged (`J j`), respecting only explicit server `denied`
    /// or `offline` status.
    pub(crate) fn is_feed_group_blocked(
        &self,
        sid: i64,
        db_state: i64,
        is_local: bool,
    ) -> bool {
        if is_local {
            self.is_server_denied(sid, db_state)
                || self.is_server_explicitly_offline(sid, db_state)
        } else {
            self.is_server_network_blocked(sid, db_state)
        }
    }

    pub(crate) fn set_server_runtime_state(
        &self,
        sid: i64,
        state: &str,
        last_error: Option<String>,
    ) {
        self.set_server_runtime_state_with_meta(
            sid, state, last_error, None, None, None,
        );
    }

    pub(crate) fn set_server_runtime_state_with_meta(
        &self,
        sid: i64,
        state: &str,
        last_error: Option<String>,
        groups: Option<i64>,
        caps: Option<serde_json::Value>,
        active_fetched: Option<i64>,
    ) {
        {
            let mut guard = match self.policy.server_rt.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.insert(
                sid,
                ServerRuntimeInfo {
                    state: state.to_owned(),
                    last_error: last_error.clone(),
                },
            );
        }
        self.events.emit_server_state(ServerStateEvent {
            server_id: sid,
            state: state.to_owned(),
            error: last_error,
            groups,
            caps,
            active_fetched,
        });
    }

    pub(crate) fn clear_server_runtime_state(&self, sid: i64) {
        let mut guard = match self.policy.server_rt.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.remove(&sid);
    }

    pub(crate) fn article_fetch_lock(
        &self,
        aid: Aid,
    ) -> Arc<AsyncMutex<()>> {
        let mut guard = match self.article_fetch_locks.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(weak) = guard.get(&aid.get())
            && let Some(lock) = weak.upgrade()
        {
            return lock;
        }
        if guard.len() > 256 {
            guard.retain(|_, w| w.strong_count() > 0);
        }
        let lock = Arc::new(AsyncMutex::new(()));
        guard.insert(aid.get(), Arc::downgrade(&lock));
        lock
    }

    /// Re-query unread/ticked/total counts for `gids` via the warm
    /// reader pool and emit a `group.counts` event.
    pub(crate) async fn emit_counts_for_groups(
        &self,
        gids: &[i64],
        force: bool,
    ) {
        let store = self.store.clone();
        let want: Vec<i64> = gids.to_vec();
        let loaded = tokio::task::spawn_blocking(move || {
            store
                .with_reader(|reader| {
                    let all = reader
                        .group_list_wire(1, 9)
                        .map_err(map_store_err)?;
                    let rows: Vec<(i64, i64, u64, u64)> = all
                        .into_iter()
                        .filter(|g| want.contains(&g.gid))
                        .map(|g| (g.gid, g.unread, g.ticked, g.total))
                        .collect();
                    Ok(rows)
                })
                .ok()
        })
        .await;

        if let Ok(Some(rows)) = loaded {
            self.events.emit_group_counts(rows, force);
        }
    }
}
