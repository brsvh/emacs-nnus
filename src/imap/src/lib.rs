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

//! Async read-only IMAP4rev1/IMAP4rev2 protocol client (L1, zero
//! `unsafe`, zero OpenSSL/CMake).
//!
//! `nnus-imap` implements an RFC 3501 / RFC 9051 client with support
//! for `STARTTLS`, implicit TLS (`rustls` + `ring`), RFC 4978
//! `COMPRESS=DEFLATE`, RFC 4616 `AUTHENTICATE PLAIN` + `LOGIN`,
//! RFC 7162 `CONDSTORE`/`QRESYNC`, RFC 2177 `IDLE`, RFC 5819
//! `LIST-STATUS`, RFC 6154 `SPECIAL-USE`, Modified UTF-7 mailbox
//! names, and Gmail `X-GM-EXT-1` (`X-GM-MSGID` / `X-GM-LABELS`).
//!
//! # Read-Only Double Insurance
//!
//! - **Compile-time typestate**: [`ImapConn<ReadOnly>`] exposes only
//!   read-only inspection commands (`EXAMINE`, `BODY.PEEK[...]`,
//!   `LIST`, `STATUS`, `UID SEARCH`, `IDLE`, `NOOP`, `LOGOUT`).
//! - **Transport verb whitelist**: [`ImapConn`] validates every
//!   outgoing command against [`READONLY_ALLOWED_VERBS`] and rejects
//!   any mutating verb (including `SELECT`, `STORE`, `COPY`, `MOVE`,
//!   `EXPUNGE`, `APPEND`, `CREATE`, `DELETE`, `RENAME`, and
//!   non-peeking `BODY[]`).
//!
//! # Examples
//!
//! ```
//! use nnus_imap::{format_uid_set, parse_uid_set};
//!
//! let encoded = format_uid_set(&[1, 2, 3, 7, 10, 11]);
//! assert_eq!(encoded, "1:3,7,10:11");
//! assert_eq!(parse_uid_set(&encoded), vec![1, 2, 3, 7, 10, 11]);
//! ```

mod codec;
mod pool;
mod tls;
mod transport;
mod types;

use std::fmt;
use std::io;
use std::time::Duration;

use nnus_core::{AuthError, AuthMode, CompressMode, TlsMode};
use rustls_pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use codec::{
    decode_modified_utf7, encode_modified_utf7,
    parse_imap_internaldate,
};
pub use pool::{
    ImapPool, ImapPoolFuture, ImapRwPool, ImapRwPoolFuture,
    PooledImapConn, PooledImapRwConn,
};
pub use transport::{
    AppendResult, CopyMoveResult, ExamineOptions, FetchHeaderOptions,
    ImapConn, StoreFlagAction, StoreResult,
};
pub use types::{
    IMAP_FLAG_ANSWERED, IMAP_FLAG_DELETED, IMAP_FLAG_DRAFT,
    IMAP_FLAG_FLAGGED, IMAP_FLAG_SEEN, IdleOutcome, ImapAddress,
    ImapBodyFetch, ImapCapabilities, ImapEnvelope, ImapFlagUpdate,
    ImapFlags, ImapHeaderSummary, MailboxEntry, MailboxStatus,
    SelectedMailbox, format_uid_set, parse_uid_set,
};

/// Default per-command I/O timeout for IMAP operations (30 s).
pub const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Default number of UIDs fetched per `UID FETCH` command chunk.
pub const DEFAULT_FETCH_BATCH_SIZE: usize = 1_000;

/// Maximum single IMAP literal payload allowed (64 MiB).
pub const MAX_LITERAL_BYTES: usize = 64 * 1024 * 1024;

/// Strictly allowed IMAP verbs on a [`ReadOnly`] connection.
pub const READONLY_ALLOWED_VERBS: &[&str] = &[
    "CAPABILITY",
    "STARTTLS",
    "AUTHENTICATE",
    "LOGIN",
    "COMPRESS",
    "ENABLE",
    "NAMESPACE",
    "LIST",
    "LSUB",
    "STATUS",
    "EXAMINE",
    "UID FETCH",
    "UID SEARCH",
    "IDLE",
    "DONE",
    "NOOP",
    "LOGOUT",
];

/// Errors returned by IMAP transport, authentication, and codec
/// operations.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum ImapError {
    /// Underlying TCP/TLS socket I/O error.
    #[error("imap I/O error: {0}")]
    Io(#[from] io::Error),

    /// Remote peer closed the connection unexpectedly.
    #[error("imap server closed connection unexpectedly")]
    UnexpectedEof,

    /// Operation exceeded its configured timeout.
    #[error("imap operation timed out")]
    Timeout,

    /// TLS configuration, certificate verification, or handshake
    /// failure.
    #[error("imap TLS error: {0}")]
    Tls(String),

    /// RFC 4978 DEFLATE compression or decompression error.
    #[error("imap compression error: {0}")]
    Compression(String),

    /// Authentication or credential resolution failure.
    #[error("imap authentication error: {0}")]
    Auth(#[from] AuthError),

    /// Server rejected a command with tagged `NO` or `BAD`, or sent
    /// malformed protocol data.
    #[error("imap protocol error ({status}): {text}")]
    Protocol {
        /// IMAP response status (`NO`, `BAD`, `BYE`, or `SYNTAX`).
        status: String,
        /// Server response text or diagnostic detail.
        text: String,
    },

    /// Attempted to send a command forbidden on a [`ReadOnly`]
    /// connection.
    #[error("forbidden IMAP verb on read-only connection: {verb}")]
    ForbiddenVerb {
        /// Rejected verb name.
        verb: String,
    },

    /// Outgoing command arguments failed syntax/injection checks.
    #[error("malformed IMAP command arguments: {0}")]
    MalformedCommand(String),

    /// Response line or literal exceeded safety limits.
    #[error("imap response exceeded limit of {limit} bytes")]
    ResponseTooLarge {
        /// Hard byte ceiling that was breached.
        limit: usize,
    },

    /// Connection was poisoned by a prior error or mid-command
    /// cancellation and cannot be reused.
    #[error("imap connection is poisoned and must be closed")]
    ConnectionPoisoned,
}

/// Sealed marker trait distinguishing read-only and read-write IMAP
/// connections.
pub trait Mode: private::Sealed + Send + Sync + 'static {
    /// Return `true` when mutating IMAP verbs are forbidden.
    fn is_readonly() -> bool;
}

mod private {
    pub trait Sealed {}
    impl Sealed for super::ReadOnly {}
    impl Sealed for super::ReadWrite {}
}

/// Compile-time capability marker for strictly read-only IMAP
/// sessions.
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadOnly;

impl Mode for ReadOnly {
    fn is_readonly() -> bool {
        true
    }
}

/// Compile-time capability marker for writable IMAP sessions
/// (`SELECT`, `UID STORE`, `UID COPY`, `UID MOVE`, `EXPUNGE`,
/// `APPEND`, `CREATE`, `RENAME`, `DELETE`).
#[derive(Debug, Clone, Copy, Default)]
pub struct ReadWrite;

impl Mode for ReadWrite {
    fn is_readonly() -> bool {
        false
    }
}

/// Audit log of IMAP command verbs sent over a session (arguments
/// and credentials are never recorded).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VerbAudit {
    verbs: Vec<String>,
}

impl VerbAudit {
    /// Record an outgoing IMAP verb (uppercased, without arguments).
    pub fn record(&mut self, verb: &str) {
        self.verbs.push(verb.to_ascii_uppercase());
    }

    /// Borrow all recorded verbs in chronological order.
    #[must_use]
    pub fn verbs(&self) -> &[String] {
        &self.verbs
    }

    /// Return `true` when every recorded verb is in
    /// [`READONLY_ALLOWED_VERBS`].
    #[must_use]
    pub fn is_strictly_readonly(&self) -> bool {
        self.verbs
            .iter()
            .all(|v| READONLY_ALLOWED_VERBS.contains(&v.as_str()))
    }
}

/// Connection parameters for establishing an IMAP session.
#[derive(Clone)]
pub struct ImapConnectConfig {
    /// Logical server name (used for credential resolution).
    pub server_name: String,
    /// Target hostname or IP literal.
    pub host: String,
    /// Target TCP port (`993`, `143`, or custom loopback port).
    pub port: u16,
    /// TLS negotiation mode (`implicit`, `starttls`, or `none`).
    pub tls: TlsMode,
    /// RFC 4978 `COMPRESS=DEFLATE` negotiation policy.
    pub compress: CompressMode,
    /// Explicit opt-in allowing `PLAIN`/`LOGIN` over plaintext TCP.
    pub allow_insecure_auth: bool,
    /// Authentication trigger mode (`proactive` or `on-demand`).
    pub auth_mode: AuthMode,
    /// Per-command I/O timeout.
    pub io_timeout: Duration,
    /// Optional custom root certificates (for offline TLS mock
    /// servers in Nix sandboxes without system CAs).
    pub custom_roots: Option<Vec<CertificateDer<'static>>>,
}

impl fmt::Debug for ImapConnectConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImapConnectConfig")
            .field("server_name", &self.server_name)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("tls", &self.tls)
            .field("compress", &self.compress)
            .field("allow_insecure_auth", &self.allow_insecure_auth)
            .field("auth_mode", &self.auth_mode)
            .field("io_timeout", &self.io_timeout)
            .field("custom_roots", &self.custom_roots.is_some())
            .finish()
    }
}

impl ImapConnectConfig {
    /// Create a plain loopback test configuration without TLS or
    /// compression.
    #[must_use]
    pub fn plain(
        server_name: impl Into<String>,
        host: impl Into<String>,
        port: u16,
    ) -> Self {
        Self {
            server_name: server_name.into(),
            host: host.into(),
            port,
            tls: TlsMode::None,
            compress: CompressMode::Off,
            allow_insecure_auth: true,
            auth_mode: AuthMode::Proactive,
            io_timeout: DEFAULT_IO_TIMEOUT,
            custom_roots: None,
        }
    }

    /// Format the `host:port` TCP endpoint string (bracketing IPv6
    /// literals).
    #[must_use]
    pub fn endpoint(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Summary report returned by probing an IMAP server's capabilities
/// and transport state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImapProbeReport {
    /// Formatted `host:port` endpoint.
    pub endpoint: String,
    /// Whether TLS is active on the connection.
    pub tls_active: bool,
    /// Negotiated TLS version string (e.g. `"TLSv1.3"`).
    pub tls_version: Option<String>,
    /// Whether RFC 4978 `COMPRESS=DEFLATE` is active.
    pub compress_active: bool,
    /// Whether the session authenticated with credentials (or
    /// `PREAUTH`).
    pub authenticated: bool,
    /// Parsed server capabilities.
    pub capabilities: ImapCapabilities,
}
