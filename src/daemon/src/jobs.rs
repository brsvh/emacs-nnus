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

//! Per-server singleflight background job coordinator and optional
//! periodic refresh scheduler for `nnusd`.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use nnus_proto::JobStateEvent;
use nnus_store::ServerRow;
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::debug;

use crate::errors::map_store_err;
use crate::events::EventHub;
use crate::groups::submit_server_sync_job;
use crate::servers::submit_server_active_job;
use crate::state::DaemonState;

/// Distinct categories of background server jobs coordinated by
/// [`JobCoordinator`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ServerJobKind {
    /// Server open/connectivity probe (`server.open`).
    ServerOpen,
    /// Active group list discovery (`LIST ACTIVE`).
    ServerActive,
    /// Newsgroup description fetch (`LIST NEWSGROUPS`).
    GroupDescribe,
    /// Overview synchronization (`sync.now` / periodic auto-sync).
    SyncOverview,
    /// Historical group backfill (`group.backfill`).
    GroupBackfill,
    /// On-demand ancestor, thread, or Message-ID referral
    /// (`article.refer`).
    ArticleRefer,
    /// Declarative Agent batch body fetch (`agent.fetch`).
    AgentFetch,
    /// Local cache/header expiry and compaction (`expire.run`).
    Expire,
    /// On-demand download for uncached `article.persist` (`*`).
    PersistFetch,
    /// Syndication feed discovery and conditional-GET poll
    /// (`feed.add` / periodic feed refresh).
    FeedPoll,
    /// Writable mailbox expunge (`group.expunge`).
    Expunge,
}

impl ServerJobKind {
    /// Return the canonical kebab-case wire name for this job kind.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ServerOpen => "server-open",
            Self::ServerActive => "server-active",
            Self::GroupDescribe => "group-describe",
            Self::SyncOverview => "sync",
            Self::GroupBackfill => "backfill",
            Self::ArticleRefer => "refer",
            Self::AgentFetch => "agent-fetch",
            Self::Expire => "expire",
            Self::PersistFetch => "persist-fetch",
            Self::FeedPoll => "feed-poll",
            Self::Expunge => "expunge",
        }
    }
}

type SingleflightKey = (i64, ServerJobKind, Option<String>);

/// Coordinates background job IDs, per-(server, kind, scope)
/// singleflight deduplication, and per-server sync serialization so
/// independent servers execute in parallel without colliding.
#[derive(Debug)]
pub(crate) struct JobCoordinator {
    next_job_id: AtomicU64,
    in_flight: Arc<StdMutex<HashMap<SingleflightKey, u64>>>,
    server_sync_locks: StdMutex<HashMap<i64, Arc<AsyncMutex<()>>>>,
}

struct InFlightGuard {
    map: Arc<StdMutex<HashMap<SingleflightKey, u64>>>,
    key: SingleflightKey,
    job: u64,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = match self.map.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if guard.get(&self.key) == Some(&self.job) {
            guard.remove(&self.key);
        }
    }
}

impl JobCoordinator {
    /// Construct a fresh [`JobCoordinator`].
    pub(crate) fn new() -> Self {
        Self {
            next_job_id: AtomicU64::new(1),
            in_flight: Arc::new(StdMutex::new(HashMap::new())),
            server_sync_locks: StdMutex::new(HashMap::new()),
        }
    }

    /// Allocate a monotonically increasing job identifier.
    pub(crate) fn next_id(&self) -> u64 {
        self.next_job_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Return the per-server async serialization lock used by
    /// overview sync and historical backfill on `sid`.
    pub(crate) fn server_sync_lock(
        &self,
        sid: i64,
    ) -> Arc<AsyncMutex<()>> {
        let mut guard = match self.server_sync_locks.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        Arc::clone(
            guard
                .entry(sid)
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }

    /// Submit a singleflight background job keyed by
    /// `(sid, kind, scope)`.
    ///
    /// If an identical job (or a broader unscoped `scope = None` job
    /// of the same `(sid, kind)`) is already in flight, returns the
    /// existing job identifier without spawning a duplicate task.
    pub(crate) fn submit_singleflight<F, Fut>(
        &self,
        sid: i64,
        kind: ServerJobKind,
        scope: Option<String>,
        events: Arc<EventHub>,
        task_fn: F,
    ) -> u64
    where
        F: FnOnce(u64) -> Fut + Send + 'static,
        Fut: Future<Output = Result<Option<u64>, String>>
            + Send
            + 'static,
    {
        let key = (sid, kind, scope.clone());
        let job = {
            let mut guard = match self.in_flight.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            if scope.is_some()
                && let Some(&broad) = guard.get(&(sid, kind, None))
            {
                return broad;
            }
            if let Some(&existing) = guard.get(&key) {
                return existing;
            }
            let id = self.next_id();
            guard.insert(key.clone(), id);
            id
        };

        let sid_opt = (sid > 0).then_some(sid);
        events.emit_job_state(JobStateEvent {
            job,
            kind: kind.as_str().to_owned(),
            state: "queued".to_owned(),
            error: None,
            server_id: sid_opt,
            count: None,
        });

        let map = Arc::clone(&self.in_flight);
        tokio::spawn(async move {
            let guard = InFlightGuard { map, key, job };
            events.emit_job_state(JobStateEvent {
                job,
                kind: kind.as_str().to_owned(),
                state: "running".to_owned(),
                error: None,
                server_id: sid_opt,
                count: None,
            });
            let outcome = task_fn(job).await;
            // Release singleflight slot before emitting terminal
            // event so clients reacting to `done` can re-trigger
            // immediately without hitting a stale slot.
            drop(guard);
            match outcome {
                Ok(count) => {
                    events.emit_job_state(JobStateEvent {
                        job,
                        kind: kind.as_str().to_owned(),
                        state: "done".to_owned(),
                        error: None,
                        server_id: sid_opt,
                        count,
                    });
                }
                Err(err) => {
                    events.emit_job_state(JobStateEvent {
                        job,
                        kind: kind.as_str().to_owned(),
                        state: "failed".to_owned(),
                        error: Some(err),
                        server_id: sid_opt,
                        count: None,
                    });
                }
            }
        });

        job
    }
}

async fn load_servers_snapshot(
    state: &Arc<DaemonState>,
) -> Vec<ServerRow> {
    if !state.db_path().exists() {
        return Vec::new();
    }
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        store
            .with_reader(|r| r.server_list().map_err(map_store_err))
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default()
}

async fn rebuild_schedule(
    state: &Arc<DaemonState>,
    prev: &HashMap<(i64, ServerJobKind), (u64, Instant)>,
) -> HashMap<(i64, ServerJobKind), (u64, Instant)> {
    let servers = load_servers_snapshot(state).await;
    let now = Instant::now();
    let mut next = HashMap::new();
    for srv in servers {
        if !matches!(srv.kind.as_str(), "nntp" | "imap")
            || srv.ephemeral
        {
            continue;
        }
        let pol = state.nntp().effective_policies(&srv.name);
        for (kind, interval) in [
            (
                ServerJobKind::SyncOverview,
                pol.auto_sync_interval_secs,
            ),
            (
                ServerJobKind::ServerActive,
                pol.auto_active_interval_secs,
            ),
        ] {
            if interval == 0 {
                continue;
            }
            let due = match prev.get(&(srv.id, kind)) {
                Some(&(old_iv, old_due)) if old_iv == interval => {
                    old_due
                }
                _ => now + Duration::from_secs(interval),
            };
            next.insert((srv.id, kind), (interval, due));
        }
    }
    next
}

/// Spawn the optional daemon periodic scheduler.
///
/// Remains completely dormant (zero wakeups) when all configured
/// `auto_sync_interval_secs` and `auto_active_interval_secs` values
/// are `0`.  Re-evaluates immediately whenever `reload_rx` ticks.
pub(crate) fn spawn_periodic_scheduler(
    state: Arc<DaemonState>,
    mut reload_rx: watch::Receiver<u64>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut schedule =
            rebuild_schedule(&state, &HashMap::new()).await;
        let mut next_feed_due =
            compute_next_feed_instant(&state).await;
        loop {
            let earliest_srv =
                schedule.values().map(|(_, due)| *due).min();
            let earliest = match (earliest_srv, next_feed_due) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            match earliest {
                Some(deadline) => {
                    tokio::select! {
                        changed = shutdown_rx.changed() => {
                            if changed.is_err()
                                || *shutdown_rx.borrow()
                            {
                                break;
                            }
                        }
                        changed = reload_rx.changed() => {
                            if changed.is_ok() {
                                schedule = rebuild_schedule(
                                    &state,
                                    &schedule,
                                )
                                .await;
                                next_feed_due =
                                    compute_next_feed_instant(&state)
                                        .await;
                            }
                        }
                        () = tokio::time::sleep_until(deadline) => {
                            fire_due_timers(
                                &state,
                                &mut schedule,
                            )
                            .await;
                            if next_feed_due
                                .is_some_and(|d| d <= Instant::now())
                            {
                                crate::feeds::poll_due_feeds(&state)
                                    .await;
                                next_feed_due =
                                    compute_next_feed_instant(&state)
                                        .await;
                            }
                        }
                    }
                }
                None => {
                    tokio::select! {
                        changed = shutdown_rx.changed() => {
                            if changed.is_err()
                                || *shutdown_rx.borrow()
                            {
                                break;
                            }
                        }
                        changed = reload_rx.changed() => {
                            if changed.is_ok() {
                                schedule = rebuild_schedule(
                                    &state,
                                    &schedule,
                                )
                                .await;
                                next_feed_due =
                                    compute_next_feed_instant(&state)
                                        .await;
                            }
                        }
                    }
                }
            }
        }
    })
}

async fn compute_next_feed_instant(
    state: &Arc<DaemonState>,
) -> Option<Instant> {
    let due_unix =
        crate::feeds::next_feed_poll_unix_secs(state).await?;
    let now_unix = nnus_core::now_unix_secs();
    let wait_secs = u64::try_from(due_unix.saturating_sub(now_unix))
        .unwrap_or(0)
        .max(1);
    Some(Instant::now() + Duration::from_secs(wait_secs))
}

async fn fire_due_timers(
    state: &Arc<DaemonState>,
    schedule: &mut HashMap<(i64, ServerJobKind), (u64, Instant)>,
) {
    let now = Instant::now();
    let mut due_keys = Vec::new();
    for (&key, (iv, due)) in schedule.iter_mut() {
        if *due <= now {
            due_keys.push(key);
            *due = now + Duration::from_secs(*iv);
        }
    }
    if due_keys.is_empty() {
        return;
    }

    let servers: HashMap<i64, ServerRow> =
        load_servers_snapshot(state)
            .await
            .into_iter()
            .map(|s| (s.id, s))
            .collect();

    for (sid, kind) in due_keys {
        let Some(srv) = servers.get(&sid) else {
            continue;
        };
        if !matches!(srv.kind.as_str(), "nntp" | "imap" | "maildir")
            || srv.ephemeral
            || state.is_server_blocked_for_kind(
                srv.id, &srv.kind, srv.state,
            )
        {
            continue;
        }
        if matches!(srv.kind.as_str(), "nntp" | "imap")
            && !state
                .nntp()
                .allows_background_auth(&srv.name, Some(&srv.config))
        {
            debug!(
                server = %srv.name,
                kind = kind.as_str(),
                "skipping periodic job due to background_auth gate"
            );
            continue;
        }
        match kind {
            ServerJobKind::ServerActive => {
                let _ = submit_server_active_job(
                    Arc::clone(state),
                    srv.clone(),
                    None,
                );
            }
            ServerJobKind::SyncOverview => {
                let _ = submit_server_sync_job(
                    Arc::clone(state),
                    srv.clone(),
                );
            }
            _ => {}
        }
    }
}
