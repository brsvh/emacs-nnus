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

//! Broadcast event hub with per-topic/key rate limiting (`<= 2 Hz`).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nnus_proto::{
    ArticleReferredEvent, EventEnvelope, FrameKind, GroupCountsEvent,
    GroupDescriptionsEvent, JobStateEvent, RawFrame,
    ServerStateEvent, SyncProgressEvent, ViewGrewEvent,
};
use serde::Serialize;
use tokio::sync::broadcast;

const EVENT_CHANNEL_CAPACITY: usize = 256;
const MIN_EMIT_INTERVAL: Duration = Duration::from_millis(500);

/// Broadcasts unsolicited `KIND = 'e'` daemon events to connected
/// sessions without blocking producers on slow clients.
#[derive(Debug)]
pub(crate) struct EventHub {
    tx: broadcast::Sender<RawFrame>,
    last_emit: Mutex<HashMap<(String, String), Instant>>,
}

impl EventHub {
    /// Construct a new [`EventHub`].
    pub(crate) fn new() -> Self {
        let (tx, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Self {
            tx,
            last_emit: Mutex::new(HashMap::new()),
        }
    }

    /// Subscribe a client connection to daemon event frames.
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<RawFrame> {
        self.tx.subscribe()
    }

    /// Encode and broadcast an unsolicited event frame immediately.
    pub(crate) fn emit<T: Serialize>(
        &self,
        topic: &str,
        payload: &T,
    ) {
        let Ok(p) = serde_json::to_value(payload) else {
            return;
        };
        let env = EventEnvelope {
            m: topic.to_owned(),
            p,
        };
        let Ok(frame) =
            RawFrame::from_json(FrameKind::Event, &env, Vec::new())
        else {
            return;
        };
        let _ = self.tx.send(frame);
    }

    fn allow_rate(
        &self,
        topic: &str,
        key: &str,
        force: bool,
    ) -> bool {
        let now = Instant::now();
        let Ok(mut map) = self.last_emit.lock() else {
            return true;
        };
        let k = (topic.to_owned(), key.to_owned());
        if !force
            && let Some(&prev) = map.get(&k)
            && now.duration_since(prev) < MIN_EMIT_INTERVAL
        {
            return false;
        }
        map.insert(k, now);
        true
    }

    /// Broadcast a `group.counts` update (rate-limited per group
    /// unless `force` is `true`).
    pub(crate) fn emit_group_counts(
        &self,
        rows: Vec<(i64, i64, u64, u64)>,
        force: bool,
    ) {
        if rows.is_empty() {
            return;
        }
        let filtered: Vec<(i64, i64, u64, u64)> = rows
            .into_iter()
            .filter(|r| {
                self.allow_rate(
                    "group.counts",
                    &r.0.to_string(),
                    force,
                )
            })
            .collect();
        if !filtered.is_empty() {
            self.emit(
                "group.counts",
                &GroupCountsEvent { rows: filtered },
            );
        }
    }

    /// Broadcast a `sync.progress` update (rate-limited per
    /// `server:group:phase` unless `force` is `true`).
    pub(crate) fn emit_sync_progress(
        &self,
        ev: SyncProgressEvent,
        force: bool,
    ) {
        let key = format!("{}:{}:{}", ev.server, ev.group, ev.phase);
        if self.allow_rate("sync.progress", &key, force) {
            self.emit("sync.progress", &ev);
        }
    }

    /// Broadcast a `job.state` lifecycle transition (never dropped by
    /// rate limiting).
    pub(crate) fn emit_job_state(&self, ev: JobStateEvent) {
        self.emit("job.state", &ev);
    }

    /// Broadcast a `server.state` lifecycle transition (never dropped
    /// by rate limiting).
    pub(crate) fn emit_server_state(&self, ev: ServerStateEvent) {
        self.emit("server.state", &ev);
    }

    /// Broadcast a `group.descriptions` update (never dropped by rate
    /// limiting).
    pub(crate) fn emit_group_descriptions(
        &self,
        ev: GroupDescriptionsEvent,
    ) {
        self.emit("group.descriptions", &ev);
    }

    /// Broadcast a `view.grew` snapshot update (never dropped by rate
    /// limiting).
    pub(crate) fn emit_view_grew(&self, ev: ViewGrewEvent) {
        self.emit("view.grew", &ev);
    }

    /// Broadcast an `article.referred` completion event (never
    /// dropped by rate limiting).
    pub(crate) fn emit_article_referred(
        &self,
        ev: ArticleReferredEvent,
    ) {
        self.emit("article.referred", &ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_throttles_bursts_and_honors_force() {
        let hub = EventHub::new();
        let mut rx = hub.subscribe();

        hub.emit_group_counts(vec![(1, 10, 2, 100)], false);
        hub.emit_group_counts(vec![(1, 9, 2, 100)], false);
        hub.emit_group_counts(vec![(1, 8, 2, 100)], true);

        let f1 = rx.try_recv();
        let f2 = rx.try_recv();
        let f3 = rx.try_recv();
        assert!(f1.is_ok());
        assert!(f2.is_ok());
        assert!(f3.is_err());
    }
}
