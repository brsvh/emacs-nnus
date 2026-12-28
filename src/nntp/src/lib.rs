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

//! Async pipelined NNTP client, TLS/DEFLATE transport, and bounded
//! connection pool (L1).
//!
//! Supports RFC 3977 pipelined `OVER`/`HDR`/`ARTICLE`, RFC 4642
//! fail-closed `STARTTLS` (with `382` plaintext-injection guard),
//! implicit NNTPS, RFC 4643 TLS-gated `AUTHINFO USER/PASS`, RFC 8054
//! `COMPRESS DEFLATE`, Linux `TCP_QUICKACK`, and cancel-safe pooled
//! connections ([`ServerPool`], [`PooledConn`]).
//!
//! Enforces double insurance against accidental writes to read-only
//! NNTP archives:
//!
//! 1. **Compile-time typestate**: [`NntpClient<ReadOnly>`] does not
//!    implement [`NntpClient::<ReadWrite>::post`].
//! 2. **Transport verb whitelist**: [`validate_readonly_command`]
//!    permits only read-only NNTP verbs and rejects posting/transfer
//!    commands before any bytes are written.
//!
//! # Examples
//!
//! ```rust,compile_fail
//! use nnus_nntp::{NntpClient, ReadOnly};
//!
//! let mut client: NntpClient<ReadOnly> =
//!     NntpClient::new_readonly("127.0.0.1:1119");
//! let _ = client.post(b"From: a@b\r\n\r\nhello\r\n");
//! ```
//!
//! ```
//! use nnus_nntp::validate_readonly_command;
//!
//! assert!(validate_readonly_command("OVER 1-100").is_ok());
//! assert!(validate_readonly_command("POST").is_err());
//! ```

mod overview;
mod platform;
mod pool;
mod tls;
mod transport;

use std::io;
use std::marker::PhantomData;

use nnus_core::AuthError;
use thiserror::Error;

pub use overview::{
    OverviewField, OverviewFmt, RawOverview, parse_over_line,
    parse_xref,
};
pub use pool::{PoolFuture, PooledConn, ServerPool};
pub use transport::{
    ActiveGroup, ArticleResult, Capabilities, DEFAULT_IO_TIMEOUT,
    GroupInfo, MAX_IN_FLIGHT_DEFAULT, NewsgroupDescription, NntpConn,
    NntpConnectConfig, OverBatchOutput, VerbAudit,
};

mod private {
    pub trait Sealed {}
}

/// Sealed client capability marker trait.
pub trait Mode: private::Sealed {}

/// Read-only NNTP client mode (default).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadOnly;

impl private::Sealed for ReadOnly {}
impl Mode for ReadOnly {}

/// Read-write NNTP client mode (used for outbound `POST` targets).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadWrite;

impl private::Sealed for ReadWrite {}
impl Mode for ReadWrite {}

/// Errors produced by `nnus-nntp`.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum NntpError {
    /// A command line was empty or contained embedded CRLF injection.
    #[error("malformed NNTP command line")]
    MalformedCommand,

    /// Non-whitelisted or write verb attempted in read-only mode.
    #[error("NNTP verb '{0}' is forbidden in read-only mode")]
    ForbiddenVerb(String),

    /// Network transport is not yet wired in the typestate handle.
    #[error("NNTP network transport is not connected")]
    NotConnected,

    /// Underlying TCP socket I/O error.
    #[error("NNTP I/O error: {0}")]
    Io(#[from] io::Error),

    /// Server closed the TCP connection unexpectedly mid-response.
    #[error("unexpected EOF from NNTP server")]
    UnexpectedEof,

    /// TCP connect, read, or write exceeded the configured I/O
    /// deadline.
    #[error("NNTP I/O operation timed out")]
    Timeout,

    /// Server response exceeded the safety cap on status-line or
    /// multiline payload length.
    #[error("NNTP response exceeded {limit}-byte limit")]
    ResponseTooLarge {
        /// Hard cap in bytes that was exceeded.
        limit: usize,
    },

    /// Connection suffered a mid-pipeline or framing error and can
    /// no longer be reused safely.
    #[error("NNTP connection poisoned by earlier framing error")]
    ConnectionPoisoned,

    /// Server rejected `OVER` (`500`/`501`), triggering fallback.
    #[error("NNTP server does not support OVER")]
    OverUnsupported,

    /// Unexpected NNTP status line from server.
    #[error("unexpected NNTP status {code}: {line}")]
    Protocol {
        /// Three-digit NNTP response code (`0` if unparseable).
        code: u16,
        /// Full response line returned by server.
        line: String,
    },

    /// TLS handshake, certificate, or `STARTTLS` negotiation error.
    #[error("NNTP TLS error: {0}")]
    Tls(String),

    /// Credential lookup or server authentication failure.
    #[error("NNTP authentication error: {0}")]
    Auth(#[from] AuthError),

    /// Refused to transmit `AUTHINFO` over unencrypted TCP.
    #[error(
        "refusing AUTHINFO over plaintext TCP without explicit opt-in"
    )]
    InsecureAuthDisallowed,

    /// RFC 8054 `COMPRESS DEFLATE` negotiation or codec failure.
    #[error("NNTP compression error: {0}")]
    Compression(String),
}

/// Read-only NNTP command whitelist permitted on read-only archives.
const READONLY_VERBS: &[&str] = &[
    "ARTICLE",
    "AUTHINFO",
    "BODY",
    "CAPABILITIES",
    "COMPRESS",
    "GROUP",
    "HDR",
    "HEAD",
    "LIST",
    "MODE",
    "OVER",
    "QUIT",
    "STARTTLS",
    "STAT",
    "XHDR",
    "XOVER",
];

/// Validate a single NNTP command line against the read-only verb
/// whitelist.
///
/// # Errors
///
/// Returns [`NntpError::MalformedCommand`] for empty lines or lines
/// containing CR/LF, and [`NntpError::ForbiddenVerb`] for any command
/// outside the read-only whitelist (including `POST`, `IHAVE`,
/// `TAKETHIS`, `CHECK`, and `XBATCH`).
pub fn validate_readonly_command(
    line: &str,
) -> Result<(), NntpError> {
    if line.is_empty() || line.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(NntpError::MalformedCommand);
    }

    let mut parts = line.split_ascii_whitespace();
    let Some(raw_verb) = parts.next() else {
        return Err(NntpError::MalformedCommand);
    };
    let verb = raw_verb.to_ascii_uppercase();

    if !READONLY_VERBS.contains(&verb.as_str()) {
        return Err(NntpError::ForbiddenVerb(verb));
    }

    if verb == "MODE" {
        let arg = parts.next().map(str::to_ascii_uppercase);
        if arg.as_deref() != Some("READER") || parts.next().is_some()
        {
            return Err(NntpError::ForbiddenVerb(format!(
                "MODE {}",
                arg.unwrap_or_default()
            )));
        }
    }

    if verb == "COMPRESS" {
        let arg = parts.next().map(str::to_ascii_uppercase);
        if arg.as_deref() != Some("DEFLATE") || parts.next().is_some()
        {
            return Err(NntpError::ForbiddenVerb(format!(
                "COMPRESS {}",
                arg.unwrap_or_default()
            )));
        }
    }

    if verb == "STARTTLS" && parts.next().is_some() {
        return Err(NntpError::ForbiddenVerb(
            "STARTTLS <args>".to_owned(),
        ));
    }

    if verb == "AUTHINFO" {
        let sub = parts.next().map(str::to_ascii_uppercase);
        match sub.as_deref() {
            Some("USER" | "PASS") => {
                if parts.next().is_none() {
                    return Err(NntpError::MalformedCommand);
                }
            }
            _ => {
                return Err(NntpError::ForbiddenVerb(format!(
                    "AUTHINFO {}",
                    sub.unwrap_or_default()
                )));
            }
        }
    }

    Ok(())
}

/// Typestate-guarded NNTP client handle.
#[derive(Debug)]
pub struct NntpClient<M: Mode = ReadOnly> {
    endpoint: String,
    _mode: PhantomData<M>,
}

impl<M: Mode> NntpClient<M> {
    /// Return the configured server endpoint string.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }
}

impl NntpClient<ReadOnly> {
    /// Create a read-only NNTP client handle targeting `endpoint`.
    #[must_use]
    pub fn new_readonly(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            _mode: PhantomData,
        }
    }

    /// Validate a command line for read-only transport submission.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if the command violates the read-only
    /// whitelist.
    pub fn check_command(&self, line: &str) -> Result<(), NntpError> {
        validate_readonly_command(line)
    }

    /// Open a live async read-only NNTP connection to this client's
    /// endpoint.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future mid-handshake closes the TCP
    /// socket without leaking shared state.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if connecting or handshaking fails.
    pub async fn connect(
        &self,
    ) -> Result<NntpConn<ReadOnly>, NntpError> {
        NntpConn::connect_readonly(self.endpoint.clone()).await
    }
}

impl NntpClient<ReadWrite> {
    /// Create a read-write NNTP client handle targeting `endpoint`.
    #[must_use]
    pub fn new_readwrite(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            _mode: PhantomData,
        }
    }

    /// Post an article payload (only in [`ReadWrite`] mode).
    ///
    /// # Errors
    ///
    /// Always returns [`NntpError::NotConnected`] in the placeholder.
    pub fn post(&mut self, _article: &[u8]) -> Result<(), NntpError> {
        Err(NntpError::NotConnected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readonly_whitelist_allows_read_commands() {
        let allowed = [
            "CAPABILITIES",
            "mode reader",
            "LIST ACTIVE",
            "LIST NEWSGROUPS",
            "LIST NEWSGROUPS comp.*",
            "LIST OVERVIEW.FMT",
            "GROUP comp.lang.rust",
            "OVER 1-500",
            "XOVER 1-500",
            "HDR Message-ID 1-100",
            "XHDR Subject 1-100",
            "HEAD <a@b>",
            "BODY 42",
            "ARTICLE <a@b>",
            "STAT <a@b>",
            "STARTTLS",
            "AUTHINFO USER alice",
            "AUTHINFO PASS secret",
            "COMPRESS DEFLATE",
            "QUIT",
        ];
        let client = NntpClient::new_readonly("127.0.0.1:1119");
        assert_eq!(client.endpoint(), "127.0.0.1:1119");
        for cmd in allowed {
            assert!(
                client.check_command(cmd).is_ok(),
                "expected allowed: {cmd}"
            );
        }
    }

    #[test]
    fn readonly_whitelist_blocks_write_and_injected_commands() {
        let blocked = [
            "POST",
            "post",
            "IHAVE <a@b>",
            "TAKETHIS <a@b>",
            "CHECK <a@b>",
            "XBATCH 1024",
            "MODE STREAM",
            "COMPRESS ZSTD",
            "STARTTLS extra",
            "AUTHINFO GENERIC foo",
            "AUTHINFO USER",
            "AUTHINFO PASS",
            "CAPABILITIES\r\nPOST",
            "GROUP a\0b",
            "GROUP a\x7fb",
            "",
        ];
        for cmd in blocked {
            assert!(
                validate_readonly_command(cmd).is_err(),
                "expected blocked: {cmd:?}"
            );
        }
    }

    #[test]
    fn readwrite_client_exposes_post() {
        let mut client = NntpClient::new_readwrite("127.0.0.1:19999");
        assert!(matches!(
            client.post(b"From: a@b\r\n\r\nhi\r\n"),
            Err(NntpError::NotConnected)
        ));
    }
}
