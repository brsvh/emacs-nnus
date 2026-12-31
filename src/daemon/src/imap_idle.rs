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

//! Background RFC 2177 IMAP `IDLE` push supervisor for `nnusd`.
//!
//! # Security and Non-Blocking Invariants
//!
//! - Every silent background `IDLE` watcher checks
//!   `NntpRuntime::allows_background_auth` before connecting so cold
//!   interactive `pass`/`gpg` servers never silently trigger
//!   `pinentry` focus grabs.
//! - Watchers immediately cancel on global unplug (`J j`), server
//!   close/deny, configuration reload, or daemon shutdown.
//! - Incoming `EXISTS`/`EXPUNGE`/`FETCH` notifications trigger
//!   debounced singleflight `SyncOverview` jobs without blocking any
//!   UDS request handler or `StoreWriter`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use nnus_core::GroupId;
use nnus_imap::{ExamineOptions, IdleOutcome, ImapConn};
use nnus_proto::SyncProgressEvent;
use nnus_store::{LEVEL_SUBSCRIBED_MAX, ServerRow};
use nnus_sync::{
    ResolvedImapServer, resolve_imap_server, sync_imap_mailbox,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::errors::map_store_err;
use crate::jobs::ServerJobKind;
use crate::state::DaemonState;

const IDLE_DEBOUNCE: Duration = Duration::from_millis(150);
const INITIAL_BACKOFF: Duration = Duration::from_secs(2);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

struct IdleTaskHandle {
    cancel_tx: watch::Sender<bool>,
    join: JoinHandle<()>,
}

/// RAII guard registering `(server_id, mailbox)` in
/// [`DaemonState::mark_imap_idle`] while an IMAP `IDLE` loop is
/// active and unregistering it on drop without holding any lock
/// across `.await`.
struct IdleActiveGuard {
    state: Arc<DaemonState>,
    sid: i64,
    mailbox: String,
}

impl IdleActiveGuard {
    fn enter(
        state: &Arc<DaemonState>,
        sid: i64,
        mailbox: String,
    ) -> Self {
        state.mark_imap_idle(sid, &mailbox);
        Self {
            state: Arc::clone(state),
            sid,
            mailbox,
        }
    }
}

impl Drop for IdleActiveGuard {
    fn drop(&mut self) {
        self.state.clear_imap_idle(self.sid, &self.mailbox);
    }
}

/// Submit a singleflight background incremental sync job for one
/// IMAP mailbox group, emitting `sync.progress`, `group.counts`,
/// `view.grew`, and Tantivy index dirty notifications on completion.
pub(crate) fn submit_imap_mailbox_sync(
    state: &Arc<DaemonState>,
    sid: i64,
    server_name: String,
    server_config: String,
    gid: GroupId,
    mailbox: String,
) -> Option<u64> {
    let resolved = resolve_imap_server(
        state.nntp(),
        &server_name,
        Some(&server_config),
    )
    .ok()?;
    let pool = resolved.pool_in(state.nntp());
    let st = Arc::clone(state);
    let events = Arc::clone(&state.events);
    let job = state.jobs.submit_singleflight(
        sid,
        ServerJobKind::SyncOverview,
        Some(mailbox.clone()),
        events,
        move |job_id| async move {
            let lock = st.jobs.server_sync_lock(sid);
            let _guard = lock.lock().await;
            let writer = match st.shared_writer().await {
                Ok(w) => w,
                Err(err) => {
                    st.set_server_runtime_state(
                        sid,
                        "error",
                        Some(err.clone()),
                    );
                    return Err(err);
                }
            };
            match sync_imap_mailbox(
                &writer,
                st.store.reader_pool(),
                &resolved,
                Some(&pool),
                gid,
                &mailbox,
                None,
            )
            .await
            {
                Ok(rep) => {
                    st.set_server_runtime_state(sid, "opened", None);
                    st.record_group_sync(gid);
                    st.events.emit_sync_progress(
                        SyncProgressEvent {
                            server: server_name,
                            group: mailbox,
                            phase: "imap".to_owned(),
                            done: 1,
                            total: 1,
                        },
                        true,
                    );
                    st.emit_counts_for_groups(&[gid.get()], true)
                        .await;
                    crate::views::notify_group_updated(&st, gid)
                        .await;
                    st.notify_index_dirty();
                    Ok(Some(
                        (rep.added + rep.flags_updated + rep.vanished)
                            as u64,
                    ))
                }
                Err(err) => {
                    warn!(
                        job = job_id,
                        group = %mailbox,
                        error = %err,
                        "IMAP mailbox sync failed"
                    );
                    st.set_server_runtime_state(
                        sid,
                        "error",
                        Some(err.to_string()),
                    );
                    Err(err.to_string())
                }
            }
        },
    );
    Some(job)
}

/// Spawn the background IMAP `IDLE` supervisor task.
pub(crate) fn spawn_imap_idle_supervisor(
    state: Arc<DaemonState>,
    mut reload_rx: watch::Receiver<u64>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut active: HashMap<(i64, String), IdleTaskHandle> =
            HashMap::new();
        reconcile_watchers(&state, &mut active).await;

        loop {
            tokio::select! {
                changed = shutdown_rx.changed() => {
                    if changed.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
                changed = reload_rx.changed() => {
                    if changed.is_ok() {
                        reconcile_watchers(&state, &mut active).await;
                    }
                }
            }
        }

        stop_all_watchers(&mut active).await;
    })
}

async fn load_imap_servers(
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
    .into_iter()
    .filter(|s| s.kind == "imap" && !s.ephemeral)
    .collect()
}

async fn reconcile_watchers(
    state: &Arc<DaemonState>,
    active: &mut HashMap<(i64, String), IdleTaskHandle>,
) {
    let mut desired: HashMap<
        (i64, String),
        (ServerRow, ResolvedImapServer),
    > = HashMap::new();

    if state.is_plugged() {
        for srv in load_imap_servers(state).await {
            if state.is_server_network_blocked(srv.id, srv.state) {
                continue;
            }
            if !state
                .nntp()
                .allows_background_auth(&srv.name, Some(&srv.config))
            {
                debug!(
                    server = %srv.name,
                    "skipping IMAP IDLE due to background_auth gate"
                );
                continue;
            }
            let Ok(resolved) = resolve_imap_server(
                state.nntp(),
                &srv.name,
                Some(&srv.config),
            ) else {
                continue;
            };
            if !resolved.idle {
                continue;
            }
            for mb in &resolved.idle_mailboxes {
                desired.insert(
                    (srv.id, mb.clone()),
                    (srv.clone(), resolved.clone()),
                );
            }
        }
    }

    // Stop any watcher no longer desired.
    let stale_keys: Vec<(i64, String)> = active
        .keys()
        .filter(|k| !desired.contains_key(*k))
        .cloned()
        .collect();
    for key in stale_keys {
        if let Some(h) = active.remove(&key) {
            let _ = h.cancel_tx.send(true);
            let _ =
                tokio::time::timeout(Duration::from_secs(2), h.join)
                    .await;
        }
    }

    // Spawn watchers for newly desired (server, mailbox) pairs.
    for (key, (srv, resolved)) in desired {
        if active.contains_key(&key) {
            continue;
        }
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let st = Arc::clone(state);
        let mb = key.1.clone();
        let join = tokio::spawn(run_idle_loop(
            st, srv, resolved, mb, cancel_rx,
        ));
        active.insert(key, IdleTaskHandle { cancel_tx, join });
    }
}

async fn stop_all_watchers(
    active: &mut HashMap<(i64, String), IdleTaskHandle>,
) {
    for (_, h) in active.drain() {
        let _ = h.cancel_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(2), h.join)
            .await;
    }
}

async fn run_idle_loop(
    state: Arc<DaemonState>,
    srv: ServerRow,
    resolved: ResolvedImapServer,
    mailbox: String,
    mut cancel_rx: watch::Receiver<bool>,
) {
    let renew = Duration::from_secs(resolved.idle_renew_secs.max(30));
    let mut backoff = INITIAL_BACKOFF;

    loop {
        if *cancel_rx.borrow()
            || state.is_server_network_blocked(srv.id, srv.state)
        {
            return;
        }

        let mut conn = match ImapConn::connect_readonly_configured(
            resolved.connect.clone(),
            resolved.auth.clone(),
        )
        .await
        {
            Ok(c) => {
                backoff = INITIAL_BACKOFF;
                c
            }
            Err(err) => {
                debug!(
                    server = %srv.name,
                    mailbox = %mailbox,
                    error = %err,
                    "IMAP IDLE connect failed; backing off"
                );
                if sleep_or_cancel(backoff, &mut cancel_rx).await {
                    return;
                }
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };

        if !conn.capabilities().idle {
            debug!(
                server = %srv.name,
                "IMAP server does not advertise IDLE; watcher exiting"
            );
            let _ = conn.logout().await;
            return;
        }

        let ex_opts = ExamineOptions {
            condstore: conn.capabilities().condstore,
            qresync: None,
        };
        if let Err(err) = conn.examine(&mailbox, &ex_opts).await {
            debug!(
                server = %srv.name,
                mailbox = %mailbox,
                error = %err,
                "IMAP IDLE EXAMINE failed; backing off"
            );
            let _ = conn.logout().await;
            if sleep_or_cancel(backoff, &mut cancel_rx).await {
                return;
            }
            backoff = (backoff * 2).min(MAX_BACKOFF);
            continue;
        }

        let _idle_guard =
            IdleActiveGuard::enter(&state, srv.id, mailbox.clone());
        loop {
            match conn.idle(renew, &mut cancel_rx).await {
                Ok(
                    IdleOutcome::Exists(_)
                    | IdleOutcome::Expunge(_)
                    | IdleOutcome::FetchChanged,
                ) => {
                    if sleep_or_cancel(IDLE_DEBOUNCE, &mut cancel_rx)
                        .await
                    {
                        let _ = conn.logout().await;
                        return;
                    }
                    trigger_mailbox_sync_if_subscribed(
                        &state, &srv, &mailbox,
                    )
                    .await;
                }
                Ok(IdleOutcome::TimedOut) => {
                    // RFC 2177 periodic IDLE renewal.
                }
                Ok(IdleOutcome::Cancelled) => {
                    let _ = conn.logout().await;
                    return;
                }
                Ok(IdleOutcome::ServerBye(_)) | Err(_) => {
                    break;
                }
                Ok(_) => {}
            }
        }

        if sleep_or_cancel(backoff, &mut cancel_rx).await {
            return;
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

async fn trigger_mailbox_sync_if_subscribed(
    state: &Arc<DaemonState>,
    srv: &ServerRow,
    mailbox: &str,
) {
    let store = state.store.clone();
    let sid = srv.id;
    let mb_name = mailbox.to_owned();
    let gid_opt = tokio::task::spawn_blocking(move || {
        store
            .with_reader(|r| {
                r.group_list(LEVEL_SUBSCRIBED_MAX, false)
                    .map_err(map_store_err)
            })
            .ok()
            .and_then(|rows| {
                rows.into_iter()
                    .find(|g| g.server_id == sid && g.name == mb_name)
                    .map(|g| GroupId::new(g.id))
            })
    })
    .await
    .ok()
    .flatten();

    if let Some(gid) = gid_opt {
        let _ = submit_imap_mailbox_sync(
            state,
            srv.id,
            srv.name.clone(),
            srv.config.clone(),
            gid,
            mailbox.to_owned(),
        );
    }
}

async fn sleep_or_cancel(
    dur: Duration,
    cancel_rx: &mut watch::Receiver<bool>,
) -> bool {
    tokio::select! {
        changed = cancel_rx.changed() => {
            changed.is_err() || *cancel_rx.borrow()
        }
        () = tokio::time::sleep(dur) => false,
    }
}
