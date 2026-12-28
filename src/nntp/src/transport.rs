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

//! Read-only NNTP client connection core, configuration, audit state,
//! and submodule index.

mod commands;
mod handshake;
mod stream;
mod wire;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::fmt;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use nnus_core::{
    AuthMode, CompressMode, CredentialSource, GeneralConfig,
    ServerConfig, TlsMode,
};
use rustls_pki_types::CertificateDer;
use serde::{Deserialize, Serialize};

use stream::{BaseStream, DeflateCodec};
use wire::split_host_port;

use crate::overview::{OverviewFmt, RawOverview};
use crate::{Mode, NntpError, ReadOnly};

/// Default maximum in-flight pipelined commands.
pub const MAX_IN_FLIGHT_DEFAULT: usize = 64;

/// Default connect/read/write timeout for NNTP sockets.
pub const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(30);

const READ_CHUNK_BYTES: usize = 256 * 1024;
const COMPACT_THRESHOLD_BYTES: usize = 16 * 1024 * 1024;
const MAX_STATUS_LINE_BYTES: usize = 4 * 1024;
const MAX_MULTILINE_BYTES: usize = 128 * 1024 * 1024;

/// Per-session verb audit counters proving read-only compliance.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct VerbAudit {
    /// Count of each normalized command verb transmitted.
    pub counts: BTreeMap<String, u64>,
}

impl VerbAudit {
    /// Record one transmitted NNTP command line.
    pub fn record(&mut self, cmd: &str) {
        let mut parts = cmd.split_ascii_whitespace();
        let Some(v) = parts.next() else {
            return;
        };
        let key = match v.to_ascii_uppercase().as_str() {
            "MODE" => {
                let sub = parts
                    .next()
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_default();
                format!("MODE {sub}")
            }
            "LIST" => {
                let sub = parts
                    .next()
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_default();
                if sub.is_empty() {
                    "LIST".to_owned()
                } else {
                    format!("LIST {sub}")
                }
            }
            "AUTHINFO" => {
                let sub = parts
                    .next()
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_default();
                if sub.is_empty() {
                    "AUTHINFO".to_owned()
                } else {
                    format!("AUTHINFO {sub}")
                }
            }
            "COMPRESS" => {
                let sub = parts
                    .next()
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_default();
                if sub.is_empty() {
                    "COMPRESS".to_owned()
                } else {
                    format!("COMPRESS {sub}")
                }
            }
            other => other.to_owned(),
        };
        *self.counts.entry(key).or_insert(0) += 1;
    }

    /// Merge another audit summary into `self`.
    pub fn merge(&mut self, other: &Self) {
        for (k, &v) in &other.counts {
            *self.counts.entry(k.clone()).or_insert(0) += v;
        }
    }

    /// True if no write/transfer verb was ever recorded.
    #[must_use]
    pub fn is_strictly_readonly(&self) -> bool {
        !self.counts.keys().any(|k| {
            matches!(
                k.as_str(),
                "POST"
                    | "IHAVE"
                    | "TAKETHIS"
                    | "CHECK"
                    | "XBATCH"
                    | "MODE STREAM"
            )
        })
    }
}

/// Parsed server `CAPABILITIES` snapshot (cached in `server.caps`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct Capabilities {
    /// Server `IMPLEMENTATION` string if advertised.
    pub implementation: Option<String>,
    /// True if server advertises `OVER` (assumed on legacy servers).
    pub has_over: bool,
    /// True if server advertises `HDR`.
    pub has_hdr: bool,
    /// True if server advertises `READER`.
    pub has_reader: bool,
    /// True if `LIST` includes `OVERVIEW.FMT`.
    pub has_list_overview_fmt: bool,
    /// True if server advertises `STARTTLS`.
    #[serde(default)]
    pub has_starttls: bool,
    /// True if server advertises `COMPRESS DEFLATE`.
    #[serde(default)]
    pub has_compress_deflate: bool,
    /// True if server advertises `AUTHINFO USER`.
    #[serde(default)]
    pub has_authinfo_user: bool,
    /// Advertised SASL mechanism names, if any.
    #[serde(default)]
    pub sasl_mechanisms: Vec<String>,
    /// Negotiated TLS version string (e.g. `"TLSv1.3"`, `"TLSv1.2"`).
    #[serde(default)]
    pub tls_version: Option<String>,
    /// True if RFC 8054 `COMPRESS DEFLATE` is active on this session.
    #[serde(default)]
    pub compression_active: bool,
    /// True if `AUTHINFO` succeeded on this session.
    #[serde(default)]
    pub authenticated: bool,
    /// Raw capability lines returned by `CAPABILITIES`.
    pub raw: Vec<String>,
    /// Parsed `LIST OVERVIEW.FMT` column mapping.
    pub overview_fmt: OverviewFmt,
}

/// Parameters controlling a read-only NNTP connection handshake.
#[derive(Clone)]
pub struct NntpConnectConfig {
    /// Logical server name used for credential lookup.
    pub server_name: String,
    /// Target hostname or IP literal.
    pub host: String,
    /// Target TCP port.
    pub port: u16,
    /// Transport encryption policy.
    pub tls: TlsMode,
    /// RFC 8054 compression policy.
    pub compress: CompressMode,
    /// Explicitly allow `AUTHINFO` over unencrypted TCP.
    pub allow_insecure_auth: bool,
    /// Authentication timing when credentials are supplied.
    pub auth_mode: Option<AuthMode>,
    /// Per-operation socket I/O timeout.
    pub io_timeout: Duration,
    /// Optional custom TLS root certificates for offline tests.
    pub custom_roots: Option<Vec<CertificateDer<'static>>>,
}

impl fmt::Debug for NntpConnectConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NntpConnectConfig")
            .field("server_name", &self.server_name)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("tls", &self.tls)
            .field("compress", &self.compress)
            .field("allow_insecure_auth", &self.allow_insecure_auth)
            .field("auth_mode", &self.auth_mode)
            .field("io_timeout", &self.io_timeout)
            .field(
                "custom_roots_count",
                &self.custom_roots.as_ref().map(Vec::len),
            )
            .finish()
    }
}

impl NntpConnectConfig {
    /// Build connection parameters from a validated [`ServerConfig`].
    #[must_use]
    pub fn from_server_config(
        server_name: impl Into<String>,
        server: &ServerConfig,
        general: &GeneralConfig,
    ) -> Self {
        Self {
            server_name: server_name.into(),
            host: server.host.clone(),
            port: server.effective_port(),
            tls: server.effective_tls(),
            compress: server.effective_compress(),
            allow_insecure_auth: server.allow_insecure_auth,
            auth_mode: server.auth.as_ref().map(|a| a.mode()),
            io_timeout: Duration::from_secs(
                server.effective_io_timeout_secs(general),
            ),
            custom_roots: None,
        }
    }

    /// Build plaintext anonymous parameters from `host:port`.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError::MalformedCommand`] if `endpoint` lacks a
    /// valid host or numeric port.
    pub fn plain_endpoint(
        endpoint: &str,
        io_timeout: Duration,
    ) -> Result<Self, NntpError> {
        let (host, port) = split_host_port(endpoint)?;
        Ok(Self {
            server_name: endpoint.to_owned(),
            host,
            port,
            tls: TlsMode::None,
            compress: CompressMode::Off,
            allow_insecure_auth: false,
            auth_mode: None,
            io_timeout,
            custom_roots: None,
        })
    }

    /// Return the formatted `host:port` address string.
    #[must_use]
    pub fn endpoint(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Attach custom TLS root certificates for offline tests.
    #[must_use]
    pub fn with_custom_roots(
        mut self,
        roots: Vec<CertificateDer<'static>>,
    ) -> Self {
        self.custom_roots = Some(roots);
        self
    }
}

/// Result of `GROUP <name>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupInfo {
    /// Newsgroup name.
    pub name: String,
    /// Estimated article count.
    pub count: u64,
    /// Lowest valid article number on server.
    pub low: u64,
    /// Highest valid article number on server.
    pub high: u64,
}

/// Single newsgroup entry returned by `LIST ACTIVE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveGroup {
    /// Newsgroup name.
    pub name: String,
    /// Server high watermark.
    pub high: u64,
    /// Server low watermark.
    pub low: u64,
    /// Posting status flag (`y`, `n`, `m`, ...).
    pub status: String,
}

/// Single newsgroup description returned by RFC 3977
/// `LIST NEWSGROUPS`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewsgroupDescription {
    /// Canonical newsgroup name.
    pub name: String,
    /// Short human-readable newsgroup description.
    pub description: String,
}

/// Output of one pipelined overview fetch call.
#[derive(Debug, Clone, Default)]
pub struct OverBatchOutput {
    /// Decoded overview rows received across all requested ranges.
    pub rows: Vec<RawOverview>,
    /// Raw payload bytes read from the wire for this batch.
    pub wire_bytes: u64,
    /// True if `HDR` fallback was used instead of `OVER`.
    pub used_hdr_fallback: bool,
}

/// Outcome of a single `ARTICLE <num>` or `ARTICLE <Message-ID>`
/// command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArticleResult {
    /// Server returned `220` with dot-unstuffed raw RFC 5322 bytes.
    Found {
        /// Exact unmodified RFC 5322 bytes (CRLF preserved).
        raw: Vec<u8>,
        /// Raw wire bytes consumed for status + payload.
        wire_bytes: u64,
    },
    /// Server returned `423` (no such article number) or `430` (no
    /// such article by Message-ID).
    NotFound {
        /// Three-digit NNTP response code (`423` or `430`).
        code: u16,
        /// Raw wire bytes consumed for the status line.
        wire_bytes: u64,
    },
}

/// Active async NNTP connection with typestate mode guard `M`.
#[derive(Debug)]
pub struct NntpConn<M: Mode = ReadOnly> {
    config: NntpConnectConfig,
    endpoint: String,
    stream: BaseStream,
    deflate: Option<DeflateCodec>,
    auth: Option<Arc<dyn CredentialSource>>,
    buf: Vec<u8>,
    read_scratch: Vec<u8>,
    pos: usize,
    caps: Capabilities,
    audit: VerbAudit,
    io_timeout: Duration,
    poisoned: bool,
    in_flight: bool,
    _mode: PhantomData<M>,
}

impl<M: Mode> NntpConn<M> {
    /// Connected remote endpoint string.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Negotiated capabilities and `OVERVIEW.FMT` layout.
    #[must_use]
    pub const fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    /// True if TLS is active on this connection.
    #[must_use]
    pub const fn is_tls(&self) -> bool {
        self.stream.is_tls()
    }

    /// True if RFC 8054 `COMPRESS DEFLATE` is active on this session.
    #[must_use]
    pub const fn is_compressed(&self) -> bool {
        self.deflate.is_some()
    }

    /// Current transmitted command verb audit counters.
    #[must_use]
    pub const fn audit(&self) -> &VerbAudit {
        &self.audit
    }

    /// Take and reset transmitted command verb audit counters.
    ///
    /// Useful when returning a persistent connection to a
    /// [`crate::ServerPool`] so each operation reports its own audit.
    #[must_use]
    pub fn take_audit(&mut self) -> VerbAudit {
        std::mem::take(&mut self.audit)
    }

    /// Update the per-operation socket I/O timeout.
    pub const fn set_io_timeout(&mut self, timeout: Duration) {
        self.io_timeout = timeout;
    }

    /// True if a prior framing, timeout, cancellation, or
    /// mid-pipeline error left the stream unusable.
    #[must_use]
    pub const fn is_poisoned(&self) -> bool {
        self.poisoned || self.in_flight
    }
}
