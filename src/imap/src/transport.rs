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

//! Async IMAP4rev1/IMAP4rev2 transport, handshake, command, and
//! `IDLE` implementation.

mod commands;
mod handshake;
mod idle;
mod stream;
mod wire;
mod write;

pub use write::{
    AppendResult, CopyMoveResult, StoreFlagAction, StoreResult,
};

use std::fmt;
use std::marker::PhantomData;
use std::time::Duration;

use stream::{BaseStream, DeflateCodec};

use crate::{ImapCapabilities, ImapProbeReport, Mode, VerbAudit};

pub(super) const READ_CHUNK_BYTES: usize = 64 * 1024;
pub(super) const COMPACT_THRESHOLD_BYTES: usize = 1024 * 1024;
pub(super) const MAX_LINE_BYTES: usize = 1024 * 1024;
pub(super) const MAX_SEGMENTS_PER_LINE: usize = 64;

/// Options controlling `EXAMINE` extension parameters (`CONDSTORE`
/// or `QRESYNC`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExamineOptions {
    /// Request `CONDSTORE` metadata (`HIGHESTMODSEQ`) on `EXAMINE`.
    pub condstore: bool,
    /// Optional `(uidvalidity, last_known_modseq)` pair for RFC 7162
    /// `EXAMINE mailbox (QRESYNC (uidvalidity modseq))`.
    pub qresync: Option<(u32, u64)>,
}

/// Options controlling optional items requested in `UID FETCH`
/// header sync.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchHeaderOptions {
    /// Include `MODSEQ` in the fetch item list (`CONDSTORE`).
    pub include_modseq: bool,
    /// Include `X-GM-MSGID` and `X-GM-LABELS` (`X-GM-EXT-1`).
    pub include_gmail: bool,
}

/// Cancel-safe asynchronous IMAP connection parameterized by
/// compile-time [`Mode`].
///
/// Dropping a future mid-command leaves `in_flight = true`, causing
/// [`Self::is_poisoned`] to report `true` so [`crate::ImapPool`]
/// closes the socket rather than returning a desynchronized stream.
pub struct ImapConn<M: Mode> {
    stream: BaseStream,
    deflate: Option<DeflateCodec>,
    buf: Vec<u8>,
    pos: usize,
    read_scratch: Vec<u8>,
    tag_seq: u64,
    io_timeout: Duration,
    endpoint: String,
    caps: ImapCapabilities,
    utf8_enabled: bool,
    authenticated: bool,
    audit: VerbAudit,
    poisoned: bool,
    in_flight: bool,
    _mode: PhantomData<M>,
}

impl<M: Mode> fmt::Debug for ImapConn<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImapConn")
            .field("endpoint", &self.endpoint)
            .field("tls", &self.stream.is_tls())
            .field("compress", &self.deflate.is_some())
            .field("authenticated", &self.authenticated)
            .field("poisoned", &self.is_poisoned())
            .finish()
    }
}

impl<M: Mode> ImapConn<M> {
    /// Borrow the server's parsed capabilities.
    #[must_use]
    pub const fn capabilities(&self) -> &ImapCapabilities {
        &self.caps
    }

    /// Borrow the read-only verb audit trail for this connection.
    #[must_use]
    pub const fn audit(&self) -> &VerbAudit {
        &self.audit
    }

    /// Return whether TLS encryption is active on the stream.
    #[must_use]
    pub const fn is_tls(&self) -> bool {
        self.stream.is_tls()
    }

    /// Return whether RFC 4978 `COMPRESS=DEFLATE` is active.
    #[must_use]
    pub const fn is_compressed(&self) -> bool {
        self.deflate.is_some()
    }

    /// Return whether the connection is authenticated (or
    /// `PREAUTH`).
    #[must_use]
    pub const fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    /// Return `true` if a prior error or in-flight cancellation
    /// poisoned this connection.
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.poisoned || self.in_flight
    }

    /// Snapshot connection transport and capability metadata for
    /// server probing diagnostics.
    #[must_use]
    pub fn probe_report(&self) -> ImapProbeReport {
        ImapProbeReport {
            endpoint: self.endpoint.clone(),
            tls_active: self.stream.is_tls(),
            tls_version: self.stream.tls_version(),
            compress_active: self.deflate.is_some(),
            authenticated: self.authenticated,
            capabilities: self.caps.clone(),
        }
    }

    pub(super) fn next_tag(&mut self) -> String {
        self.tag_seq = self.tag_seq.wrapping_add(1);
        format!("A{:04}", self.tag_seq)
    }
}
