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

//! RFC 2177 `IDLE` push wait implementation with cooperative
//! cancellation and clean `DONE` termination.

use std::time::Duration;

use tokio::sync::watch;

use super::ImapConn;
use crate::codec::parse::{parse_idle_untagged, parse_tagged_reply};
use crate::{IdleOutcome, ImapError, ReadOnly};

/// Bounded drain timeout waiting for the server's tagged `OK` after
/// sending `DONE\r\n`.
const IDLE_DONE_TIMEOUT: Duration = Duration::from_secs(5);

impl ImapConn<ReadOnly> {
    /// Enter RFC 2177 `IDLE` on the currently examined mailbox until
    /// the server pushes a change (`EXISTS`/`EXPUNGE`/`FETCH`),
    /// `renew_after` elapses, or `cancel_rx` turns `true`.
    ///
    /// Always sends `DONE\r\n` and consumes the tagged `OK` before
    /// returning so the connection remains reusable unless the
    /// remote peer closed or timed out.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the returned future leaves
    /// `in_flight = true`, ensuring [`Self::is_poisoned`] reports
    /// `true` and the socket is discarded.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] if `IDLE` is unsupported, rejected, or
    /// the connection fails during the wait or `DONE` handshake.
    pub async fn idle(
        &mut self,
        renew_after: Duration,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<IdleOutcome, ImapError> {
        if !self.caps.idle {
            return Err(ImapError::Protocol {
                status: "UNSUPPORTED".to_owned(),
                text: "server does not advertise IDLE".to_owned(),
            });
        }
        if *cancel_rx.borrow() {
            return Ok(IdleOutcome::Cancelled);
        }

        self.audit_and_check_verb("IDLE", None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(format!("{tag} IDLE\r\n").as_bytes())
            .await?;

        // Wait for `+ idling` continuation (handling any unsolicited
        // untagged lines that raced with IDLE).
        let mut early_outcome: Option<IdleOutcome> = None;
        loop {
            let line = self.read_response_line().await?;
            let txt = line.lossy_text();
            if txt.starts_with('+') {
                break;
            }
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                return Err(ImapError::Protocol {
                    status: reply.status,
                    text: reply.text,
                });
            }
            if early_outcome.is_none() {
                early_outcome = parse_idle_untagged(&line);
            }
        }

        let outcome = if let Some(ev) = early_outcome {
            ev
        } else {
            self.wait_idle_event(renew_after, cancel_rx).await?
        };

        if matches!(outcome, IdleOutcome::ServerBye(_)) {
            self.poisoned = true;
            self.in_flight = false;
            return Ok(outcome);
        }

        // Exit IDLE cleanly via `DONE` and drain until tagged reply.
        self.audit_and_check_verb("DONE", None)?;
        self.write_wire(b"DONE\r\n").await?;
        loop {
            let line = self
                .read_response_line_with_timeout(IDLE_DONE_TIMEOUT)
                .await?;
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status != "OK" {
                    self.poisoned = true;
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                return Ok(outcome);
            }
        }
    }

    async fn wait_idle_event(
        &mut self,
        renew_after: Duration,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<IdleOutcome, ImapError> {
        let deadline = tokio::time::Instant::now() + renew_after;
        loop {
            if self.has_buffered_line() {
                let line = self
                    .read_response_line_with_timeout(
                        IDLE_DONE_TIMEOUT,
                    )
                    .await?;
                if let Some(ev) = parse_idle_untagged(&line) {
                    return Ok(ev);
                }
                continue;
            }

            let remaining = deadline.saturating_duration_since(
                tokio::time::Instant::now(),
            );
            if remaining.is_zero() {
                return Ok(IdleOutcome::TimedOut);
            }

            let read_timeout = remaining + Duration::from_secs(5);
            tokio::select! {
                changed = cancel_rx.changed() => {
                    if changed.is_err() || *cancel_rx.borrow() {
                        return Ok(IdleOutcome::Cancelled);
                    }
                }
                () = tokio::time::sleep(remaining) => {
                    return Ok(IdleOutcome::TimedOut);
                }
                res = self.read_more_with_timeout(read_timeout) => {
                    res?;
                }
            }
        }
    }
}
