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

//! Async linear-time pipelined NNTP transport (`NntpConn<M>`) with
//! Linux `TCP_QUICKACK`, `LIST OVERVIEW.FMT` preflight, pipelined
//! `OVER` / `HDR` fallback, and read-only verb auditing.

use std::collections::BTreeMap;
use std::fmt;
use std::io;
use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use flate2::{
    Compress, Compression, Decompress, FlushCompress, FlushDecompress,
};
use nnus_core::{
    AuthError, AuthMode, CompressMode, CredentialSource,
    GeneralConfig, ServerConfig, TlsMode,
};
use rustls_pki_types::CertificateDer;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tracing::{debug, warn};
use zeroize::Zeroize;

use crate::overview::{OverviewFmt, RawOverview, parse_over_line};
use crate::platform::enable_quickack;
use crate::tls::{
    build_tls_connector, format_protocol_version,
    server_name_for_host,
};
use crate::{Mode, NntpError, ReadOnly, validate_readonly_command};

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

enum BaseStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
    Upgrading,
}

impl fmt::Debug for BaseStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(_) => f.write_str("BaseStream::Plain"),
            Self::Tls(_) => f.write_str("BaseStream::Tls"),
            Self::Upgrading => f.write_str("BaseStream::Upgrading"),
        }
    }
}

impl BaseStream {
    fn tcp_ref(&self) -> Option<&TcpStream> {
        match self {
            Self::Plain(s) => Some(s),
            Self::Tls(s) => Some(s.get_ref().0),
            Self::Upgrading => None,
        }
    }

    const fn is_tls(&self) -> bool {
        matches!(self, Self::Tls(_))
    }

    fn tls_version(&self) -> Option<String> {
        match self {
            Self::Tls(s) => format_protocol_version(
                s.get_ref().1.protocol_version(),
            ),
            Self::Plain(_) | Self::Upgrading => None,
        }
    }

    async fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(dst).await,
            Self::Tls(s) => s.read(dst).await,
            Self::Upgrading => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream is upgrading",
            )),
        }
    }

    async fn write_all_and_flush(
        &mut self,
        src: &[u8],
    ) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.write_all(src).await,
            Self::Tls(s) => {
                s.write_all(src).await?;
                s.flush().await
            }
            Self::Upgrading => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "stream is upgrading",
            )),
        }
    }
}

struct DeflateCodec {
    compressor: Compress,
    decompressor: Decompress,
    raw_in: Vec<u8>,
    raw_pos: usize,
    read_scratch: Vec<u8>,
    write_scratch: Vec<u8>,
}

impl fmt::Debug for DeflateCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeflateCodec")
            .field("buffered_in", &(self.raw_in.len() - self.raw_pos))
            .finish()
    }
}

impl DeflateCodec {
    fn new(leftover: Vec<u8>) -> Self {
        // RFC 8054 raw DEFLATE stream (zlib_header = false).
        Self {
            compressor: Compress::new(Compression::default(), false),
            decompressor: Decompress::new(false),
            raw_in: leftover,
            raw_pos: 0,
            read_scratch: vec![0u8; 64 * 1024],
            write_scratch: vec![0u8; 8192],
        }
    }

    fn compress_sync(
        &mut self,
        plain: &[u8],
    ) -> Result<Vec<u8>, NntpError> {
        let mut out = Vec::with_capacity(plain.len() + 16);
        let mut in_pos = 0usize;
        let tmp_len = self.write_scratch.len();

        loop {
            let before_in = self.compressor.total_in();
            let before_out = self.compressor.total_out();
            let _status = self
                .compressor
                .compress(
                    &plain[in_pos..],
                    &mut self.write_scratch,
                    FlushCompress::Sync,
                )
                .map_err(|e| NntpError::Compression(e.to_string()))?;
            let consumed =
                (self.compressor.total_in() - before_in) as usize;
            let produced =
                (self.compressor.total_out() - before_out) as usize;
            in_pos += consumed;
            out.extend_from_slice(&self.write_scratch[..produced]);
            if in_pos >= plain.len() && produced < tmp_len {
                break;
            }
        }
        Ok(out)
    }

    fn inflate_step(
        &mut self,
        dst: &mut Vec<u8>,
        max_out: usize,
    ) -> Result<usize, NntpError> {
        if self.raw_pos >= self.raw_in.len() {
            return Ok(0);
        }
        let cap = max_out.clamp(4096, READ_CHUNK_BYTES);
        let old_len = dst.len();
        dst.resize(old_len + cap, 0);
        let before_in = self.decompressor.total_in();
        let before_out = self.decompressor.total_out();
        let res = self.decompressor.decompress(
            &self.raw_in[self.raw_pos..],
            &mut dst[old_len..],
            FlushDecompress::Sync,
        );
        let consumed =
            (self.decompressor.total_in() - before_in) as usize;
        let produced =
            (self.decompressor.total_out() - before_out) as usize;
        self.raw_pos += consumed;
        if self.raw_pos == self.raw_in.len() {
            self.raw_in.clear();
            self.raw_pos = 0;
        } else if self.raw_pos >= 1024 * 1024 {
            self.raw_in.drain(..self.raw_pos);
            self.raw_pos = 0;
        }
        dst.truncate(old_len + produced);
        if let Err(err) = res {
            return Err(NntpError::Compression(err.to_string()));
        }
        Ok(produced)
    }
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

    fn arm_quickack(&self) {
        if let Some(tcp) = self.stream.tcp_ref() {
            enable_quickack(tcp);
        }
    }

    fn compact_if_needed(&mut self) {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= COMPACT_THRESHOLD_BYTES {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    async fn read_more(&mut self) -> Result<usize, NntpError> {
        if self.deflate.is_some() {
            return self.read_more_deflate().await;
        }
        self.arm_quickack();
        let read_res = tokio::time::timeout(
            self.io_timeout,
            self.stream.read(&mut self.read_scratch),
        )
        .await;
        let n = match read_res {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                self.poisoned = true;
                return Err(NntpError::Io(e));
            }
            Err(_) => {
                self.poisoned = true;
                return Err(NntpError::Timeout);
            }
        };
        self.arm_quickack();
        if n == 0 {
            self.poisoned = true;
            return Err(NntpError::UnexpectedEof);
        }
        self.buf.extend_from_slice(&self.read_scratch[..n]);
        Ok(n)
    }

    async fn read_more_deflate(
        &mut self,
    ) -> Result<usize, NntpError> {
        loop {
            if let Some(codec) = self.deflate.as_mut() {
                match codec
                    .inflate_step(&mut self.buf, READ_CHUNK_BYTES)
                {
                    Ok(n) if n > 0 => return Ok(n),
                    Ok(_) => {}
                    Err(err) => {
                        self.poisoned = true;
                        return Err(err);
                    }
                }
            }

            self.arm_quickack();
            let Some(codec) = self.deflate.as_mut() else {
                return Err(NntpError::ConnectionPoisoned);
            };
            let read_res = tokio::time::timeout(
                self.io_timeout,
                self.stream.read(&mut codec.read_scratch),
            )
            .await;
            let n = match read_res {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    self.poisoned = true;
                    return Err(NntpError::Io(e));
                }
                Err(_) => {
                    self.poisoned = true;
                    return Err(NntpError::Timeout);
                }
            };
            self.arm_quickack();
            if n == 0 {
                self.poisoned = true;
                return Err(NntpError::UnexpectedEof);
            }
            if let Some(codec) = self.deflate.as_mut() {
                codec
                    .raw_in
                    .extend_from_slice(&codec.read_scratch[..n]);
            }
        }
    }

    async fn write_wire(
        &mut self,
        plain: &[u8],
    ) -> Result<(), NntpError> {
        let mut compressed_opt =
            if let Some(codec) = self.deflate.as_mut() {
                match codec.compress_sync(plain) {
                    Ok(buf) => Some(buf),
                    Err(err) => {
                        self.poisoned = true;
                        return Err(err);
                    }
                }
            } else {
                None
            };
        let payload = compressed_opt.as_deref().unwrap_or(plain);
        let res = tokio::time::timeout(
            self.io_timeout,
            self.stream.write_all_and_flush(payload),
        )
        .await;
        if let Some(mut c) = compressed_opt.take() {
            c.zeroize();
        }
        match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                self.poisoned = true;
                Err(NntpError::Io(e))
            }
            Err(_) => {
                self.poisoned = true;
                Err(NntpError::Timeout)
            }
        }
    }

    /// Read one CRLF-terminated status line in linear time.
    async fn read_status_line(
        &mut self,
    ) -> Result<(u16, String, u64), NntpError> {
        self.compact_if_needed();
        let mut scan = self.pos;
        loop {
            if let Some(rel) = find_crlf(&self.buf[scan..]) {
                let end = scan + rel;
                let line_bytes = end + 2 - self.pos;
                if line_bytes > MAX_STATUS_LINE_BYTES {
                    self.poisoned = true;
                    return Err(NntpError::ResponseTooLarge {
                        limit: MAX_STATUS_LINE_BYTES,
                    });
                }
                let bytes_len = line_bytes as u64;
                let line =
                    String::from_utf8_lossy(&self.buf[self.pos..end])
                        .into_owned();
                self.pos = end + 2;
                let code =
                    parse_status_code(&line).inspect_err(|_| {
                        self.poisoned = true;
                    })?;
                return Ok((code, line, bytes_len));
            }
            if self.buf.len() - self.pos > MAX_STATUS_LINE_BYTES {
                self.poisoned = true;
                return Err(NntpError::ResponseTooLarge {
                    limit: MAX_STATUS_LINE_BYTES,
                });
            }
            scan = self.buf.len().saturating_sub(1);
            self.read_more().await?;
        }
    }

    /// Read one dot-terminated multiline block in linear time without
    /// copying the payload, invoking `visit` on each dot-unstuffed
    /// line and returning total wire bytes consumed.
    async fn read_multiline_lines<F>(
        &mut self,
        mut visit: F,
    ) -> Result<u64, NntpError>
    where
        F: FnMut(&[u8]),
    {
        let mut scan = self.pos;
        loop {
            let start = self.pos;
            if self.buf.len() >= start + 3
                && &self.buf[start..start + 3] == b".\r\n"
            {
                self.pos = start + 3;
                return Ok(3);
            }
            let search_from = scan.saturating_sub(4).max(start);
            if let Some(rel) = find_dot_term(&self.buf[search_from..])
            {
                let term_at = search_from + rel;
                let content_end = term_at + 2;
                let consumed_len = term_at + 5 - start;
                if consumed_len > MAX_MULTILINE_BYTES {
                    self.poisoned = true;
                    return Err(NntpError::ResponseTooLarge {
                        limit: MAX_MULTILINE_BYTES,
                    });
                }
                let consumed = consumed_len as u64;
                visit_unstuffed_lines(
                    &self.buf[start..content_end],
                    &mut visit,
                );
                self.pos = term_at + 5;
                self.compact_if_needed();
                return Ok(consumed);
            }
            if self.buf.len() - start > MAX_MULTILINE_BYTES {
                self.poisoned = true;
                return Err(NntpError::ResponseTooLarge {
                    limit: MAX_MULTILINE_BYTES,
                });
            }
            scan = self.buf.len();
            self.read_more().await?;
        }
    }

    /// Read one dot-terminated multiline block in linear time and
    /// return exact dot-unstuffed raw RFC 5322 bytes (CRLF intact)
    /// plus total wire bytes consumed.
    async fn read_multiline_unstuffed(
        &mut self,
    ) -> Result<(Vec<u8>, u64), NntpError> {
        let mut scan = self.pos;
        loop {
            let start = self.pos;
            if self.buf.len() >= start + 3
                && &self.buf[start..start + 3] == b".\r\n"
            {
                self.pos = start + 3;
                return Ok((Vec::new(), 3));
            }
            let search_from = scan.saturating_sub(4).max(start);
            if let Some(rel) = find_dot_term(&self.buf[search_from..])
            {
                let term_at = search_from + rel;
                let content_end = term_at + 2;
                let consumed_len = term_at + 5 - start;
                if consumed_len > MAX_MULTILINE_BYTES {
                    self.poisoned = true;
                    return Err(NntpError::ResponseTooLarge {
                        limit: MAX_MULTILINE_BYTES,
                    });
                }
                let consumed = consumed_len as u64;
                let raw =
                    unstuff_raw_block(&self.buf[start..content_end]);
                self.pos = term_at + 5;
                self.compact_if_needed();
                return Ok((raw, consumed));
            }
            if self.buf.len() - start > MAX_MULTILINE_BYTES {
                self.poisoned = true;
                return Err(NntpError::ResponseTooLarge {
                    limit: MAX_MULTILINE_BYTES,
                });
            }
            scan = self.buf.len();
            self.read_more().await?;
        }
    }
}

impl NntpConn<ReadOnly> {
    /// Connect to `endpoint` in strict read-only mode, negotiate
    /// `MODE READER`, `CAPABILITIES`, and `LIST OVERVIEW.FMT`.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if TCP connect, handshake, or protocol
    /// validation fails.
    pub async fn connect_readonly(
        endpoint: impl Into<String>,
    ) -> Result<Self, NntpError> {
        Self::connect_readonly_with_timeout(
            endpoint,
            DEFAULT_IO_TIMEOUT,
        )
        .await
    }

    /// Connect to `endpoint` in strict read-only mode with an
    /// explicit per-operation I/O timeout.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if TCP connect, timeout, handshake, or
    /// protocol validation fails.
    pub async fn connect_readonly_with_timeout(
        endpoint: impl Into<String>,
        io_timeout: Duration,
    ) -> Result<Self, NntpError> {
        let ep = endpoint.into();
        let cfg = NntpConnectConfig::plain_endpoint(&ep, io_timeout)?;
        Self::connect_readonly_configured(cfg, None).await
    }

    /// Connect in strict read-only mode using full TLS, `STARTTLS`,
    /// `AUTHINFO`, and RFC 8054 `COMPRESS DEFLATE` negotiation.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if TCP/TLS connect, `STARTTLS` upgrade,
    /// authentication, compression, or handshake fails.
    pub async fn connect_readonly_configured(
        config: NntpConnectConfig,
        auth: Option<Arc<dyn CredentialSource>>,
    ) -> Result<Self, NntpError> {
        let endpoint = config.endpoint();
        let io_timeout = config.io_timeout;
        let tcp = tokio::time::timeout(
            io_timeout,
            TcpStream::connect(&endpoint),
        )
        .await
        .map_err(|_| NntpError::Timeout)??;
        tcp.set_nodelay(true)?;
        enable_quickack(&tcp);

        let stream = match config.tls {
            TlsMode::Implicit => {
                let connector = build_tls_connector(
                    config.custom_roots.as_deref(),
                )?;
                let server_name = server_name_for_host(&config.host)?;
                let tls_stream = tokio::time::timeout(
                    io_timeout,
                    connector.connect(server_name, tcp),
                )
                .await
                .map_err(|_| NntpError::Timeout)?
                .map_err(|err| NntpError::Tls(err.to_string()))?;
                BaseStream::Tls(Box::new(tls_stream))
            }
            TlsMode::Starttls | TlsMode::None | _ => {
                BaseStream::Plain(tcp)
            }
        };

        let mut caps = Capabilities {
            tls_version: stream.tls_version(),
            ..Capabilities::default()
        };
        let mut conn = Self {
            config,
            endpoint,
            stream,
            deflate: None,
            auth,
            buf: Vec::with_capacity(READ_CHUNK_BYTES),
            read_scratch: vec![0u8; READ_CHUNK_BYTES],
            pos: 0,
            caps: Capabilities::default(),
            audit: VerbAudit::default(),
            io_timeout,
            poisoned: false,
            in_flight: false,
            _mode: PhantomData,
        };
        conn.caps.tls_version = caps.tls_version.take();

        // 1. Read server greeting banner (200 or 201).
        let (code, line, _) = conn.read_status_line().await?;
        if code != 200 && code != 201 {
            return Err(NntpError::Protocol { code, line });
        }

        // 2. When STARTTLS is requested, check CAPABILITIES and
        //    upgrade before sending MODE READER or credentials.
        if conn.config.tls == TlsMode::Starttls {
            let saw_caps = conn.query_capabilities().await?;
            if saw_caps && !conn.caps.has_starttls {
                conn.poisoned = true;
                return Err(NntpError::Tls(
                    "server does not advertise STARTTLS".to_owned(),
                ));
            }
            conn.upgrade_starttls().await?;
            let _ = conn.query_capabilities().await?;
            conn.negotiate_mode_reader().await?;
        } else {
            // Plain or implicit TLS: MODE READER then CAPABILITIES
            // (preserving exact wire order for local archives/mocks).
            conn.negotiate_mode_reader().await?;
            let _ = conn.query_capabilities().await?;
        }

        // 3. Proactive AUTHINFO (strictly before COMPRESS DEFLATE).
        if conn.config.auth_mode == Some(AuthMode::Proactive)
            && conn.auth.is_some()
        {
            conn.authenticate_with_retry().await?;
            let _ = conn.query_capabilities().await?;
        }

        // 4. Post-auth (or anonymous) RFC 8054 COMPRESS DEFLATE.
        //    Never compress before OnDemand AUTHINFO completes.
        if conn.can_enable_compression_now() {
            conn.maybe_enable_compression().await?;
        }

        // 5. Preflight LIST OVERVIEW.FMT (with OnDemand 480 retry).
        conn.preflight_overview_fmt().await?;

        Ok(conn)
    }

    fn can_enable_compression_now(&self) -> bool {
        if self.deflate.is_some() {
            return false;
        }
        self.auth.is_none() || self.caps.authenticated
    }

    async fn query_capabilities(
        &mut self,
    ) -> Result<bool, NntpError> {
        self.send_readonly_one("CAPABILITIES").await?;
        let (ccode, _cline, _) = self.read_status_line().await?;
        let tls_version = self.stream.tls_version();
        let compression_active = self.deflate.is_some();
        let authenticated = self.caps.authenticated;
        let overview_fmt = self.caps.overview_fmt.clone();

        if ccode == 101 {
            let mut cap_lines = Vec::new();
            self.read_multiline_lines(|l| {
                cap_lines
                    .push(String::from_utf8_lossy(l).into_owned());
            })
            .await?;
            let mut fresh = Capabilities {
                tls_version,
                compression_active,
                authenticated,
                overview_fmt,
                ..Capabilities::default()
            };
            parse_capabilities(&cap_lines, &mut fresh);
            self.caps = fresh;
            Ok(true)
        } else {
            self.caps.has_over = true;
            self.caps.has_hdr = true;
            self.caps.has_reader = true;
            self.caps.tls_version = tls_version;
            self.caps.compression_active = compression_active;
            self.caps.authenticated = authenticated;
            Ok(false)
        }
    }

    async fn negotiate_mode_reader(
        &mut self,
    ) -> Result<(), NntpError> {
        self.send_readonly_one("MODE READER").await?;
        let (mcode, mline, _) = self.read_status_line().await?;
        if mcode == 480
            && self.auth.is_some()
            && !self.caps.authenticated
        {
            self.authenticate_with_retry().await?;
            self.send_readonly_one("MODE READER").await?;
            let (rcode, rline, _) = self.read_status_line().await?;
            if rcode != 200 && rcode != 201 && rcode != 500 {
                return Err(NntpError::Protocol {
                    code: rcode,
                    line: rline,
                });
            }
            return Ok(());
        }
        if mcode != 200 && mcode != 201 && mcode != 500 {
            return Err(NntpError::Protocol {
                code: mcode,
                line: mline,
            });
        }
        Ok(())
    }

    async fn upgrade_starttls(&mut self) -> Result<(), NntpError> {
        self.send_readonly_one("STARTTLS").await?;
        let (code, line, _) = self.read_status_line().await?;
        if code != 382 {
            self.poisoned = true;
            return Err(NntpError::Tls(format!(
                "STARTTLS rejected with status {code}: {line}"
            )));
        }
        // Anti-injection check (RFC 4642): no plaintext bytes may be
        // queued after the 382 response prior to TLS negotiation.
        if self.pos != self.buf.len() {
            self.poisoned = true;
            return Err(NntpError::Tls(
                "unexpected plaintext bytes after STARTTLS 382"
                    .to_owned(),
            ));
        }
        self.buf.clear();
        self.pos = 0;

        let connector =
            build_tls_connector(self.config.custom_roots.as_deref())?;
        let server_name = server_name_for_host(&self.config.host)?;
        let prev = std::mem::replace(
            &mut self.stream,
            BaseStream::Upgrading,
        );
        let BaseStream::Plain(tcp) = prev else {
            self.poisoned = true;
            return Err(NntpError::Tls(
                "STARTTLS attempted on non-plain stream".to_owned(),
            ));
        };
        let tls_res = tokio::time::timeout(
            self.io_timeout,
            connector.connect(server_name, tcp),
        )
        .await;
        let tls_stream = match tls_res {
            Ok(Ok(s)) => s,
            Ok(Err(err)) => {
                self.poisoned = true;
                return Err(NntpError::Tls(err.to_string()));
            }
            Err(_) => {
                self.poisoned = true;
                return Err(NntpError::Timeout);
            }
        };
        self.stream = BaseStream::Tls(Box::new(tls_stream));
        self.caps.tls_version = self.stream.tls_version();
        debug!(
            server = %self.config.server_name,
            tls = ?self.caps.tls_version,
            "STARTTLS upgrade complete"
        );
        Ok(())
    }

    async fn authenticate_with_retry(
        &mut self,
    ) -> Result<(), NntpError> {
        if !self.is_tls() && !self.config.allow_insecure_auth {
            self.poisoned = true;
            return Err(NntpError::InsecureAuthDisallowed);
        }
        let Some(source) = self.auth.clone() else {
            return Err(NntpError::Auth(AuthError::NotConfigured(
                self.config.server_name.clone(),
            )));
        };

        for attempt in 0..2u8 {
            let creds =
                source.resolve(&self.config.server_name).await?;
            let cred_gen = creds.generation();
            match self
                .try_authinfo_user_pass(
                    creds.username(),
                    creds.password().expose(),
                )
                .await
            {
                Ok(()) => {
                    self.caps.authenticated = true;
                    return Ok(());
                }
                Err(AuthAttemptError::Rejected) if attempt == 0 => {
                    source
                        .invalidate(
                            &self.config.server_name,
                            cred_gen,
                        )
                        .await;
                    debug!(
                        server = %self.config.server_name,
                        "AUTHINFO rejected; refreshing once"
                    );
                }
                Err(AuthAttemptError::Rejected) => {
                    self.poisoned = true;
                    return Err(NntpError::Auth(
                        AuthError::AuthenticationFailed(
                            self.config.server_name.clone(),
                        ),
                    ));
                }
                Err(AuthAttemptError::Transport(err)) => {
                    return Err(err);
                }
            }
        }
        self.poisoned = true;
        Err(NntpError::Auth(AuthError::AuthenticationFailed(
            self.config.server_name.clone(),
        )))
    }

    async fn try_authinfo_user_pass(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<(), AuthAttemptError> {
        let mut user_cmd = format!("AUTHINFO USER {username}");
        let res =
            self.send_readonly_one_sensitive(&mut user_cmd).await;
        if let Err(err) = res {
            return Err(AuthAttemptError::Transport(err));
        }
        let (ucode, uline, _) = self
            .read_status_line()
            .await
            .map_err(AuthAttemptError::Transport)?;
        match ucode {
            281 => return Ok(()),
            381 => {}
            481 | 482 | 502 => {
                return Err(AuthAttemptError::Rejected);
            }
            _ => {
                self.poisoned = true;
                return Err(AuthAttemptError::Transport(
                    NntpError::Protocol {
                        code: ucode,
                        line: uline,
                    },
                ));
            }
        }

        let mut pass_cmd = format!("AUTHINFO PASS {password}");
        let pres =
            self.send_readonly_one_sensitive(&mut pass_cmd).await;
        if let Err(err) = pres {
            return Err(AuthAttemptError::Transport(err));
        }
        let (pcode, pline, _) = self
            .read_status_line()
            .await
            .map_err(AuthAttemptError::Transport)?;
        match pcode {
            281 => Ok(()),
            481 | 482 | 502 => Err(AuthAttemptError::Rejected),
            _ => {
                self.poisoned = true;
                Err(AuthAttemptError::Transport(
                    NntpError::Protocol {
                        code: pcode,
                        line: pline,
                    },
                ))
            }
        }
    }

    async fn maybe_enable_compression(
        &mut self,
    ) -> Result<(), NntpError> {
        if self.deflate.is_some() {
            return Ok(());
        }
        match self.config.compress {
            CompressMode::Off => return Ok(()),
            CompressMode::Auto if !self.caps.has_compress_deflate => {
                return Ok(());
            }
            CompressMode::On if !self.caps.has_compress_deflate => {
                self.poisoned = true;
                return Err(NntpError::Compression(
                    "server does not advertise COMPRESS DEFLATE"
                        .to_owned(),
                ));
            }
            CompressMode::Auto | CompressMode::On | _ => {}
        }

        self.send_readonly_one("COMPRESS DEFLATE").await?;
        let (code, line, _) = self.read_status_line().await?;
        if code == 206 {
            let leftover = self.buf[self.pos..].to_vec();
            self.buf.clear();
            self.pos = 0;
            self.deflate = Some(DeflateCodec::new(leftover));
            self.caps.compression_active = true;
            debug!(
                server = %self.config.server_name,
                "RFC 8054 COMPRESS DEFLATE activated"
            );
            return Ok(());
        }
        if self.config.compress == CompressMode::On {
            self.poisoned = true;
            return Err(NntpError::Compression(format!(
                "COMPRESS DEFLATE rejected with {code}: {line}"
            )));
        }
        warn!(
            server = %self.config.server_name,
            code,
            "COMPRESS DEFLATE declined in auto mode; staying plain"
        );
        Ok(())
    }

    async fn handle_on_demand_480(
        &mut self,
    ) -> Result<bool, NntpError> {
        if self.caps.authenticated || self.auth.is_none() {
            return Ok(false);
        }
        self.authenticate_with_retry().await?;
        let _ = self.query_capabilities().await?;
        if self.can_enable_compression_now() {
            self.maybe_enable_compression().await?;
        }
        Ok(true)
    }

    async fn preflight_overview_fmt(
        &mut self,
    ) -> Result<(), NntpError> {
        self.send_readonly_one("LIST OVERVIEW.FMT").await?;
        let (mut fcode, _fline, _) = self.read_status_line().await?;
        if fcode == 480 && self.handle_on_demand_480().await? {
            self.send_readonly_one("LIST OVERVIEW.FMT").await?;
            let (rc, _rl, _) = self.read_status_line().await?;
            fcode = rc;
        }
        if fcode == 215 {
            let mut strs = Vec::new();
            self.read_multiline_lines(|l| {
                strs.push(String::from_utf8_lossy(l).into_owned());
            })
            .await?;
            self.caps.overview_fmt = OverviewFmt::parse(&strs);
        } else {
            self.caps.overview_fmt = OverviewFmt::default();
        }
        Ok(())
    }

    async fn send_readonly_one(
        &mut self,
        cmd: &str,
    ) -> Result<(), NntpError> {
        if self.poisoned {
            return Err(NntpError::ConnectionPoisoned);
        }
        validate_readonly_command(cmd)?;
        self.audit.record(cmd);
        let mut wire = Vec::with_capacity(cmd.len() + 2);
        wire.extend_from_slice(cmd.as_bytes());
        wire.extend_from_slice(b"\r\n");
        self.write_wire(&wire).await
    }

    async fn send_readonly_one_sensitive(
        &mut self,
        cmd: &mut String,
    ) -> Result<(), NntpError> {
        if self.poisoned {
            cmd.zeroize();
            return Err(NntpError::ConnectionPoisoned);
        }
        let valid = validate_readonly_command(cmd);
        if let Err(err) = valid {
            cmd.zeroize();
            return Err(err);
        }
        self.audit.record(cmd);
        let mut wire = Vec::with_capacity(cmd.len() + 2);
        wire.extend_from_slice(cmd.as_bytes());
        wire.extend_from_slice(b"\r\n");
        cmd.zeroize();
        let res = self.write_wire(&wire).await;
        wire.zeroize();
        res
    }

    async fn send_readonly_batch(
        &mut self,
        cmds: &[String],
    ) -> Result<(), NntpError> {
        if self.poisoned {
            return Err(NntpError::ConnectionPoisoned);
        }
        let mut total_len = 0usize;
        for cmd in cmds {
            validate_readonly_command(cmd)?;
            total_len += cmd.len() + 2;
        }
        let mut wire = Vec::with_capacity(total_len);
        for cmd in cmds {
            self.audit.record(cmd);
            wire.extend_from_slice(cmd.as_bytes());
            wire.extend_from_slice(b"\r\n");
        }
        self.write_wire(&wire).await
    }

    /// Re-query `CAPABILITIES` on an open connection to verify wire
    /// liveness and refresh advertised server extensions.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O, timeout, or protocol failure.
    pub async fn refresh_capabilities(
        &mut self,
    ) -> Result<Capabilities, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        self.in_flight = true;
        let res = self.query_capabilities().await;
        self.in_flight = false;
        let _ = res?;
        Ok(self.caps.clone())
    }

    /// List active newsgroups via `LIST ACTIVE`.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O or protocol failure.
    pub async fn list_active(
        &mut self,
    ) -> Result<Vec<ActiveGroup>, NntpError> {
        self.list_active_wildmat(None).await
    }

    /// List active newsgroups via RFC 3977 `LIST ACTIVE [wildmat]`.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on invalid wildmat argument, I/O error,
    /// or non-`215` status response.
    pub async fn list_active_wildmat(
        &mut self,
        wildmat: Option<&str>,
    ) -> Result<Vec<ActiveGroup>, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        let cmd = match wildmat.map(str::trim) {
            Some(pat) if !pat.is_empty() => {
                if pat.bytes().any(|b| b <= 0x20 || b == 0x7f) {
                    return Err(NntpError::MalformedCommand);
                }
                format!("LIST ACTIVE {pat}")
            }
            _ => "LIST ACTIVE".to_owned(),
        };
        self.in_flight = true;
        self.send_readonly_one(&cmd).await?;
        let (mut code, mut line, _) = self.read_status_line().await?;
        if code == 480 && self.handle_on_demand_480().await? {
            self.send_readonly_one(&cmd).await?;
            let (rc, rl, _) = self.read_status_line().await?;
            code = rc;
            line = rl;
        }
        if code != 215 {
            self.in_flight = false;
            return Err(NntpError::Protocol { code, line });
        }
        let mut groups = Vec::new();
        self.read_multiline_lines(|l| {
            let text = String::from_utf8_lossy(l);
            let mut parts = text.split_ascii_whitespace();
            let Some(name) = parts.next() else {
                return;
            };
            let Some(high) =
                parts.next().and_then(|s| s.parse::<u64>().ok())
            else {
                return;
            };
            let Some(low) =
                parts.next().and_then(|s| s.parse::<u64>().ok())
            else {
                return;
            };
            let status = parts.next().unwrap_or("y").to_owned();
            groups.push(ActiveGroup {
                name: name.to_owned(),
                high,
                low,
                status,
            });
        })
        .await?;
        self.in_flight = false;
        Ok(groups)
    }

    /// Fetch newsgroup descriptions via RFC 3977 §7.6.6
    /// `LIST NEWSGROUPS [wildmat]`.
    ///
    /// Never issues non-whitelisted legacy `XGTITLE` on a
    /// [`ReadOnly`] connection.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on invalid wildmat argument, I/O error,
    /// or non-`215` status response.
    pub async fn list_newsgroups(
        &mut self,
        wildmat: Option<&str>,
    ) -> Result<Vec<NewsgroupDescription>, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        let cmd = match wildmat {
            Some(pat) => {
                validate_token_arg(pat)?;
                format!("LIST NEWSGROUPS {pat}")
            }
            None => "LIST NEWSGROUPS".to_owned(),
        };
        self.in_flight = true;
        self.send_readonly_one(&cmd).await?;
        let (mut code, mut line, _) = self.read_status_line().await?;
        if code == 480 && self.handle_on_demand_480().await? {
            self.send_readonly_one(&cmd).await?;
            let (rc, rl, _) = self.read_status_line().await?;
            code = rc;
            line = rl;
        }
        if code != 215 {
            self.in_flight = false;
            return Err(NntpError::Protocol { code, line });
        }
        let mut out = Vec::new();
        self.read_multiline_lines(|raw| {
            let text = String::from_utf8_lossy(raw);
            let trimmed = text.trim_start_matches([' ', '\t']);
            if trimmed.is_empty() {
                return;
            }
            let (name, desc) = match trimmed.find([' ', '\t']) {
                Some(idx) => (&trimmed[..idx], trimmed[idx..].trim()),
                None => (trimmed, ""),
            };
            if !name.is_empty() {
                out.push(NewsgroupDescription {
                    name: name.to_owned(),
                    description: desc.to_owned(),
                });
            }
        })
        .await?;
        self.in_flight = false;
        Ok(out)
    }

    /// Select a newsgroup via `GROUP <group>`.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if the group does not exist (`411`) or
    /// I/O fails.
    pub async fn select_group(
        &mut self,
        group: &str,
    ) -> Result<GroupInfo, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        validate_token_arg(group)?;
        let cmd = format!("GROUP {group}");
        self.in_flight = true;
        self.send_readonly_one(&cmd).await?;
        let (mut code, mut line, _) = self.read_status_line().await?;
        if code == 480 && self.handle_on_demand_480().await? {
            self.send_readonly_one(&cmd).await?;
            let (rc, rl, _) = self.read_status_line().await?;
            code = rc;
            line = rl;
        }
        if code != 211 {
            self.in_flight = false;
            return Err(NntpError::Protocol { code, line });
        }
        self.in_flight = false;
        let mut parts = line.split_ascii_whitespace();
        let _code = parts.next();
        let count = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let low = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let high = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        Ok(GroupInfo {
            name: group.to_owned(),
            count,
            low,
            high,
        })
    }

    /// Fetch overview records for `ranges` using pipelined `OVER`
    /// (up to `max_in_flight` commands in flight, capped at 64),
    /// automatically falling back to pipelined `HDR` over declared
    /// `OVERVIEW.FMT` fields if `OVER` is unsupported (`500`).
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O or unrecoverable protocol error.
    pub async fn fetch_overviews(
        &mut self,
        ranges: &[(u32, u32)],
        max_in_flight: usize,
    ) -> Result<OverBatchOutput, NntpError> {
        if ranges.is_empty() {
            return Ok(OverBatchOutput::default());
        }
        if !self.caps.has_over {
            return self
                .hdr_overviews_pipelined(ranges, max_in_flight)
                .await;
        }
        match self.over_pipelined(ranges, max_in_flight).await {
            Ok(out) => Ok(out),
            Err(NntpError::OverUnsupported) => {
                self.caps.has_over = false;
                self.hdr_overviews_pipelined(ranges, max_in_flight)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    /// Execute pipelined `OVER a-b` commands for `ranges`.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError::OverUnsupported`] if the server replies
    /// `500` or `501`, or [`NntpError`] on I/O or protocol failure.
    pub async fn over_pipelined(
        &mut self,
        ranges: &[(u32, u32)],
        max_in_flight: usize,
    ) -> Result<OverBatchOutput, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        let window = max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);
        let mut out = OverBatchOutput::default();
        let fmt = self.caps.overview_fmt.clone();

        for chunk in ranges.chunks(window) {
            let cmds: Vec<String> = chunk
                .iter()
                .map(|&(lo, hi)| format!("OVER {lo}-{hi}"))
                .collect();
            self.in_flight = true;
            self.send_readonly_batch(&cmds).await?;

            let mut over_unsupported = false;
            for _ in chunk {
                let (code, line, slen) =
                    self.read_status_line().await?;
                out.wire_bytes += slen;
                match code {
                    224 => {
                        let mlen = self
                            .read_multiline_lines(|l| {
                                if let Some(ov) =
                                    parse_over_line(l, &fmt)
                                {
                                    out.rows.push(ov);
                                }
                            })
                            .await?;
                        out.wire_bytes += mlen;
                    }
                    420 | 423 => {
                        // Empty range or no articles in range.
                    }
                    500 | 501 => {
                        over_unsupported = true;
                    }
                    _ => {
                        self.poisoned = true;
                        return Err(NntpError::Protocol {
                            code,
                            line,
                        });
                    }
                }
            }
            self.in_flight = false;
            if over_unsupported {
                return Err(NntpError::OverUnsupported);
            }
        }

        Ok(out)
    }

    /// Fetch a single overview/header field across `ranges` via
    /// pipelined `HDR <field> a-b` (used for numbering-reset
    /// `HDR Message-ID` remapping and `500` `OVER` fallback).
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O or protocol error.
    pub async fn hdr_field_pipelined(
        &mut self,
        field: &str,
        ranges: &[(u32, u32)],
        max_in_flight: usize,
    ) -> Result<(Vec<(u32, String)>, u64), NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        validate_token_arg(field)?;
        let window = max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);
        let mut pairs = Vec::new();
        let mut wire_bytes = 0u64;

        for chunk in ranges.chunks(window) {
            let cmds: Vec<String> = chunk
                .iter()
                .map(|&(lo, hi)| format!("HDR {field} {lo}-{hi}"))
                .collect();
            self.in_flight = true;
            self.send_readonly_batch(&cmds).await?;

            for _ in chunk {
                let (code, line, slen) =
                    self.read_status_line().await?;
                wire_bytes += slen;
                match code {
                    225 => {
                        let mlen = self
                            .read_multiline_lines(|l| {
                                if let Some((num, val)) =
                                    parse_hdr_line(l)
                                {
                                    pairs.push((num, val));
                                }
                            })
                            .await?;
                        wire_bytes += mlen;
                    }
                    420 | 423 | 430 => {}
                    _ => {
                        self.poisoned = true;
                        return Err(NntpError::Protocol {
                            code,
                            line,
                        });
                    }
                }
            }
            self.in_flight = false;
        }

        Ok((pairs, wire_bytes))
    }

    /// Fallback overview fetch using pipelined `HDR` exclusively for
    /// fields declared in `LIST OVERVIEW.FMT` (never requests missing
    /// fields such as undeclared `Xref`).
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O or protocol error.
    pub async fn hdr_overviews_pipelined(
        &mut self,
        ranges: &[(u32, u32)],
        max_in_flight: usize,
    ) -> Result<OverBatchOutput, NntpError> {
        let fields: Vec<String> = self
            .caps
            .overview_fmt
            .fallback_hdr_fields()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut by_num: BTreeMap<u32, RawOverview> = BTreeMap::new();
        let mut wire_bytes = 0u64;

        for field in &fields {
            let (pairs, nb) = self
                .hdr_field_pipelined(field, ranges, max_in_flight)
                .await?;
            wire_bytes += nb;
            let key = field.to_ascii_lowercase();
            for (num, val) in pairs {
                let entry = by_num.entry(num).or_insert_with(|| {
                    RawOverview {
                        num,
                        subject: String::new(),
                        from: String::new(),
                        date: String::new(),
                        message_id: String::new(),
                        references: String::new(),
                        bytes: None,
                        lines: None,
                        xref: None,
                    }
                });
                match key.as_str() {
                    "subject" => entry.subject = val,
                    "from" => entry.from = val,
                    "date" => entry.date = val,
                    "message-id" => entry.message_id = val,
                    "references" => entry.references = val,
                    ":bytes" | "bytes" => {
                        entry.bytes = val.trim().parse::<i64>().ok();
                    }
                    ":lines" | "lines" => {
                        entry.lines = val.trim().parse::<i64>().ok();
                    }
                    "xref" if !val.is_empty() => {
                        entry.xref = Some(val);
                    }
                    _ => {}
                }
            }
        }

        Ok(OverBatchOutput {
            rows: by_num.into_values().collect(),
            wire_bytes,
            used_hdr_fallback: true,
        })
    }

    /// Fetch full raw RFC 5322 articles by article number in the
    /// currently selected group using pipelined `ARTICLE <num>`
    /// waves (default 400 per wave, capped 1..=500).
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O or unexpected protocol status.
    pub async fn article_by_num_pipelined(
        &mut self,
        nums: &[u32],
        batch_size: usize,
    ) -> Result<Vec<(u32, ArticleResult)>, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        if nums.is_empty() {
            return Ok(Vec::new());
        }
        let window = batch_size.clamp(1, 500);
        let mut out = Vec::with_capacity(nums.len());

        for chunk in nums.chunks(window) {
            let cmds: Vec<String> = chunk
                .iter()
                .map(|&n| format!("ARTICLE {n}"))
                .collect();
            self.in_flight = true;
            self.send_readonly_batch(&cmds).await?;

            for &num in chunk {
                let (code, line, slen) =
                    self.read_status_line().await?;
                match code {
                    220 => {
                        let (raw, mlen) =
                            self.read_multiline_unstuffed().await?;
                        out.push((
                            num,
                            ArticleResult::Found {
                                raw,
                                wire_bytes: slen + mlen,
                            },
                        ));
                    }
                    420 | 423 | 430 => {
                        out.push((
                            num,
                            ArticleResult::NotFound {
                                code,
                                wire_bytes: slen,
                            },
                        ));
                    }
                    _ => {
                        self.poisoned = true;
                        return Err(NntpError::Protocol {
                            code,
                            line,
                        });
                    }
                }
            }
            self.in_flight = false;
        }
        Ok(out)
    }

    /// Fetch one raw RFC 5322 article by `Message-ID`
    /// (`ARTICLE <mid>`).
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on malformed ID, I/O, or protocol error.
    pub async fn article_by_mid(
        &mut self,
        mid: &str,
    ) -> Result<ArticleResult, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        let bracketed = format_bracketed_mid(mid)?;
        let cmd = format!("ARTICLE {bracketed}");
        self.in_flight = true;
        self.send_readonly_one(&cmd).await?;
        let (mut code, mut line, mut slen) =
            self.read_status_line().await?;
        if code == 480 && self.handle_on_demand_480().await? {
            self.send_readonly_one(&cmd).await?;
            let (rc, rl, rs) = self.read_status_line().await?;
            code = rc;
            line = rl;
            slen = rs;
        }
        match code {
            220 => {
                let (raw, mlen) =
                    self.read_multiline_unstuffed().await?;
                self.in_flight = false;
                Ok(ArticleResult::Found {
                    raw,
                    wire_bytes: slen + mlen,
                })
            }
            420 | 423 | 430 => {
                self.in_flight = false;
                Ok(ArticleResult::NotFound {
                    code,
                    wire_bytes: slen,
                })
            }
            _ => {
                self.poisoned = true;
                Err(NntpError::Protocol { code, line })
            }
        }
    }

    /// Fetch multiple raw RFC 5322 articles by `Message-ID` in
    /// pipelined waves (e.g. one RTT per depth level during `refer`).
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on malformed ID, I/O, or protocol error.
    pub async fn article_by_mid_pipelined(
        &mut self,
        mids: &[String],
        max_in_flight: usize,
    ) -> Result<Vec<(String, ArticleResult)>, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        if mids.is_empty() {
            return Ok(Vec::new());
        }
        let window = max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);
        let mut out = Vec::with_capacity(mids.len());

        for chunk in mids.chunks(window) {
            let mut cmds = Vec::with_capacity(chunk.len());
            for mid in chunk {
                let b = format_bracketed_mid(mid)?;
                cmds.push(format!("ARTICLE {b}"));
            }
            self.in_flight = true;
            self.send_readonly_batch(&cmds).await?;

            for mid in chunk {
                let (code, line, slen) =
                    self.read_status_line().await?;
                match code {
                    220 => {
                        let (raw, mlen) =
                            self.read_multiline_unstuffed().await?;
                        out.push((
                            mid.clone(),
                            ArticleResult::Found {
                                raw,
                                wire_bytes: slen + mlen,
                            },
                        ));
                    }
                    420 | 423 | 430 => {
                        out.push((
                            mid.clone(),
                            ArticleResult::NotFound {
                                code,
                                wire_bytes: slen,
                            },
                        ));
                    }
                    _ => {
                        self.poisoned = true;
                        return Err(NntpError::Protocol {
                            code,
                            line,
                        });
                    }
                }
            }
            self.in_flight = false;
        }
        Ok(out)
    }

    /// Gracefully send `QUIT` and return the session verb audit.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if writing `QUIT` fails.
    pub async fn quit(mut self) -> Result<VerbAudit, NntpError> {
        if !self.is_poisoned() {
            let _ = self.send_readonly_one("QUIT").await;
            let _ = self.read_status_line().await;
        }
        Ok(self.audit)
    }
}

fn validate_token_arg(arg: &str) -> Result<(), NntpError> {
    if arg.is_empty() || arg.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(NntpError::MalformedCommand);
    }
    Ok(())
}

fn format_bracketed_mid(raw: &str) -> Result<String, NntpError> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(trimmed)
        .trim();
    if inner.is_empty()
        || inner
            .bytes()
            .any(|b| b == b'<' || b == b'>' || b <= 0x20 || b == 0x7f)
    {
        return Err(NntpError::MalformedCommand);
    }
    Ok(format!("<{inner}>"))
}

fn unstuff_raw_block(raw: &[u8]) -> Vec<u8> {
    let has_stuffed = raw.starts_with(b"..")
        || raw.windows(4).any(|w| w == b"\r\n..");
    if !has_stuffed {
        return raw.to_vec();
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut start = 0usize;
    while start < raw.len() {
        let end = find_crlf(&raw[start..])
            .map_or(raw.len(), |rel| start + rel);
        let mut line = &raw[start..end];
        if line.starts_with(b"..") {
            line = &line[1..];
        }
        out.extend_from_slice(line);
        if end + 2 <= raw.len() {
            out.extend_from_slice(b"\r\n");
            start = end + 2;
        } else {
            start = raw.len();
        }
    }
    out
}

fn find_crlf(hay: &[u8]) -> Option<usize> {
    let mut i = 0usize;
    let end = hay.len().saturating_sub(1);
    while i < end {
        if hay[i] == b'\r' && hay[i + 1] == b'\n' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_dot_term(hay: &[u8]) -> Option<usize> {
    if hay.len() < 5 {
        return None;
    }
    let mut i = 2usize;
    let limit = hay.len() - 2;
    while i < limit {
        if hay[i] == b'.'
            && hay[i - 2] == b'\r'
            && hay[i - 1] == b'\n'
            && hay[i + 1] == b'\r'
            && hay[i + 2] == b'\n'
        {
            return Some(i - 2);
        }
        i += 1;
    }
    None
}

fn parse_status_code(line: &str) -> Result<u16, NntpError> {
    let prefix =
        line.get(0..3).ok_or_else(|| NntpError::Protocol {
            code: 0,
            line: line.to_owned(),
        })?;
    prefix.parse::<u16>().map_err(|_| NntpError::Protocol {
        code: 0,
        line: line.to_owned(),
    })
}

fn visit_unstuffed_lines<F: FnMut(&[u8])>(raw: &[u8], visit: &mut F) {
    let mut start = 0usize;
    while start < raw.len() {
        let end = find_crlf(&raw[start..])
            .map_or(raw.len(), |rel| start + rel);
        let mut line = &raw[start..end];
        if line.starts_with(b"..") {
            line = &line[1..];
        }
        visit(line);
        start = if end + 2 <= raw.len() {
            end + 2
        } else {
            raw.len()
        };
    }
}

fn parse_hdr_line(line: &[u8]) -> Option<(u32, String)> {
    let split = line
        .iter()
        .position(|&b| b == b' ' || b == b'\t')
        .unwrap_or(line.len());
    let num = std::str::from_utf8(&line[..split])
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    let rest = if split < line.len() {
        &line[split + 1..]
    } else {
        b""
    };
    Some((num, String::from_utf8_lossy(rest).into_owned()))
}

enum AuthAttemptError {
    Rejected,
    Transport(NntpError),
}

fn split_host_port(
    endpoint: &str,
) -> Result<(String, u16), NntpError> {
    let trimmed = endpoint.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((host, port_part)) = rest.split_once("]:") else {
            return Err(NntpError::MalformedCommand);
        };
        let port = port_part
            .parse::<u16>()
            .map_err(|_| NntpError::MalformedCommand)?;
        if host.is_empty() || port == 0 {
            return Err(NntpError::MalformedCommand);
        }
        return Ok((host.to_owned(), port));
    }
    let Some((host, port_part)) = trimmed.rsplit_once(':') else {
        return Err(NntpError::MalformedCommand);
    };
    let port = port_part
        .parse::<u16>()
        .map_err(|_| NntpError::MalformedCommand)?;
    if host.is_empty() || port == 0 {
        return Err(NntpError::MalformedCommand);
    }
    Ok((host.to_owned(), port))
}

fn parse_capabilities(lines: &[String], caps: &mut Capabilities) {
    for l in lines {
        let text = l.trim().to_owned();
        if text.is_empty() {
            continue;
        }
        let mut parts = text.split_ascii_whitespace();
        let Some(head) = parts.next() else {
            continue;
        };
        match head.to_ascii_uppercase().as_str() {
            "IMPLEMENTATION" => {
                let rest: Vec<&str> = parts.collect();
                if !rest.is_empty() {
                    caps.implementation = Some(rest.join(" "));
                }
            }
            "OVER" => caps.has_over = true,
            "HDR" => caps.has_hdr = true,
            "READER" => caps.has_reader = true,
            "STARTTLS" => caps.has_starttls = true,
            "COMPRESS" => {
                for tok in parts {
                    if tok.eq_ignore_ascii_case("DEFLATE") {
                        caps.has_compress_deflate = true;
                    }
                }
            }
            "AUTHINFO" => {
                for tok in parts {
                    if tok.eq_ignore_ascii_case("USER") {
                        caps.has_authinfo_user = true;
                    }
                }
            }
            "SASL" => {
                for tok in parts {
                    caps.sasl_mechanisms
                        .push(tok.to_ascii_uppercase());
                }
            }
            "LIST" => {
                for tok in parts {
                    if tok.eq_ignore_ascii_case("OVERVIEW.FMT") {
                        caps.has_list_overview_fmt = true;
                    }
                }
            }
            _ => {}
        }
        caps.raw.push(text);
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    use super::*;

    async fn handshake_ok(
        sock: &mut tokio::net::TcpStream,
    ) -> Result<(), std::io::Error> {
        sock.write_all(b"200 mock ready\r\n").await?;
        let mut reader = BufReader::new(sock);
        let mut line = String::new();
        for _ in 0..3 {
            line.clear();
            let _ = reader.read_line(&mut line).await?;
            let up = line.trim().to_ascii_uppercase();
            if up == "MODE READER" {
                reader
                    .get_mut()
                    .write_all(b"200 reader ok\r\n")
                    .await?;
            } else if up == "CAPABILITIES" {
                reader
                    .get_mut()
                    .write_all(
                        concat!(
                            "101 caps\r\nVERSION 2\r\n",
                            "OVER\r\nHDR\r\n.\r\n"
                        )
                        .as_bytes(),
                    )
                    .await?;
            } else if up == "LIST OVERVIEW.FMT" {
                reader
                    .get_mut()
                    .write_all(b"215 fmt\r\nSubject:\r\n.\r\n")
                    .await?;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn stalled_server_times_out_and_poisons_conn()
    -> Result<(), String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .to_string();

        let srv = tokio::spawn(async move {
            let Ok((_sock, _)) = listener.accept().await else {
                return;
            };
            tokio::time::sleep(Duration::from_secs(2)).await;
        });

        let err = NntpConn::connect_readonly_with_timeout(
            addr,
            Duration::from_millis(80),
        )
        .await;
        assert!(matches!(err, Err(NntpError::Timeout)));
        srv.abort();
        Ok(())
    }

    #[tokio::test]
    async fn oversized_status_line_rejected_without_oom()
    -> Result<(), String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .to_string();

        let srv = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut junk = vec![b'A'; MAX_STATUS_LINE_BYTES + 256];
            junk.extend_from_slice(b"\r\n");
            let _ = sock.write_all(&junk).await;
        });

        let err = NntpConn::connect_readonly_with_timeout(
            addr,
            Duration::from_secs(2),
        )
        .await;
        assert!(matches!(
            err,
            Err(NntpError::ResponseTooLarge {
                limit: MAX_STATUS_LINE_BYTES
            })
        ));
        let _ = srv.await;
        Ok(())
    }

    #[tokio::test]
    async fn pipeline_430_and_unexpected_error_poisons_stream()
    -> Result<(), String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .to_string();

        let srv = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            if handshake_ok(&mut sock).await.is_err() {
                return;
            }
            let mut reader = BufReader::new(&mut sock);
            let mut line = String::new();
            // 1. HDR returns 430 -> accepted as empty.
            line.clear();
            let _ = reader.read_line(&mut line).await;
            let _ = reader
                .get_mut()
                .write_all(b"430 no such article\r\n")
                .await;
            // 2. Two pipelined ARTICLE <mid>: first 420, second 220.
            line.clear();
            let _ = reader.read_line(&mut line).await;
            line.clear();
            let _ = reader.read_line(&mut line).await;
            let _ = reader
                .get_mut()
                .write_all(
                    concat!(
                        "420 no current article\r\n",
                        "220 0 <ok@ex>\r\nFrom: a@b\r\n\r\n",
                        "hi\r\n.\r\n"
                    )
                    .as_bytes(),
                )
                .await;
            // 3. Two pipelined ARTICLE <mid>: first 503 error ->
            //    poisons connection before reading second reply.
            line.clear();
            let _ = reader.read_line(&mut line).await;
            line.clear();
            let _ = reader.read_line(&mut line).await;
            let _ = reader
                .get_mut()
                .write_all(b"503 server fault\r\n430 leftover\r\n")
                .await;
        });

        let mut conn = NntpConn::connect_readonly_with_timeout(
            addr,
            Duration::from_secs(2),
        )
        .await
        .map_err(|e| e.to_string())?;

        // Whitespace injection in group/field must fail locally.
        assert!(matches!(
            conn.select_group("comp.lang POST").await,
            Err(NntpError::MalformedCommand)
        ));
        assert!(matches!(
            conn.hdr_field_pipelined("Subject POST", &[(1, 1)], 1)
                .await,
            Err(NntpError::MalformedCommand)
        ));

        let (hdrs, _) = conn
            .hdr_field_pipelined("Message-ID", &[(1, 5)], 4)
            .await
            .map_err(|e| e.to_string())?;
        assert!(hdrs.is_empty());

        let arts = conn
            .article_by_mid_pipelined(
                &["<miss@ex>".to_owned(), "<ok@ex>".to_owned()],
                4,
            )
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(arts.len(), 2);
        assert!(matches!(
            arts[0].1,
            ArticleResult::NotFound { code: 420, .. }
        ));
        assert!(matches!(arts[1].1, ArticleResult::Found { .. }));

        let fail = conn
            .article_by_mid_pipelined(
                &["<bad1@ex>".to_owned(), "<bad2@ex>".to_owned()],
                4,
            )
            .await;
        assert!(matches!(
            fail,
            Err(NntpError::Protocol { code: 503, .. })
        ));
        assert!(conn.is_poisoned());

        let reuse = conn.select_group("comp.lang.rust").await;
        assert!(matches!(reuse, Err(NntpError::ConnectionPoisoned)));
        let _ = conn.quit().await;
        let _ = srv.await;
        Ok(())
    }

    #[tokio::test]
    async fn list_newsgroups_parses_descriptions_and_rejects_bad_arg()
    -> Result<(), String> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .to_string();

        let srv = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            if handshake_ok(&mut sock).await.is_err() {
                return;
            }
            let mut reader = BufReader::new(&mut sock);
            let mut line = String::new();
            // 1. LIST NEWSGROUPS
            line.clear();
            let _ = reader.read_line(&mut line).await;
            assert_eq!(line.trim(), "LIST NEWSGROUPS");
            let _ = reader
                .get_mut()
                .write_all(
                    concat!(
                        "215 Descriptions follow\r\n",
                        "comp.lang.rust\tRust language\r\n",
                        "gnu.emacs.help   GNU Emacs help  \r\n",
                        "empty.desc\r\n",
                        ".\r\n"
                    )
                    .as_bytes(),
                )
                .await;
            // 2. LIST NEWSGROUPS comp.*
            line.clear();
            let _ = reader.read_line(&mut line).await;
            assert_eq!(line.trim(), "LIST NEWSGROUPS comp.*");
            let _ = reader
                .get_mut()
                .write_all(
                    concat!(
                        "215 Descriptions follow\r\n",
                        "comp.lang.rust Rust language discussion\r\n",
                        ".\r\n"
                    )
                    .as_bytes(),
                )
                .await;
            // 3. QUIT
            line.clear();
            let _ = reader.read_line(&mut line).await;
            let _ = reader.get_mut().write_all(b"205 bye\r\n").await;
        });

        let mut conn = NntpConn::connect_readonly_with_timeout(
            addr,
            Duration::from_secs(2),
        )
        .await
        .map_err(|e| e.to_string())?;

        // Whitespace in wildmat must be rejected locally.
        assert!(matches!(
            conn.list_newsgroups(Some("comp.* POST")).await,
            Err(NntpError::MalformedCommand)
        ));

        let all = conn
            .list_newsgroups(None)
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].name, "comp.lang.rust");
        assert_eq!(all[0].description, "Rust language");
        assert_eq!(all[1].name, "gnu.emacs.help");
        assert_eq!(all[1].description, "GNU Emacs help");
        assert_eq!(all[2].name, "empty.desc");
        assert_eq!(all[2].description, "");

        let filtered = conn
            .list_newsgroups(Some("comp.*"))
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].name, "comp.lang.rust");

        let audit = conn.quit().await.map_err(|e| e.to_string())?;
        assert!(audit.is_strictly_readonly());
        assert_eq!(audit.counts.get("LIST NEWSGROUPS"), Some(&2));
        let _ = srv.await;
        Ok(())
    }

    #[tokio::test]
    async fn article_by_mid_retries_once_after_on_demand_480()
    -> Result<(), String> {
        use nnus_core::{AuthFuture, AuthMode, CredentialSource};
        use nnus_core::{Credentials, SecretString};

        #[derive(Debug)]
        struct StaticCreds;
        impl CredentialSource for StaticCreds {
            fn resolve<'a>(
                &'a self,
                _server: &'a str,
            ) -> AuthFuture<
                'a,
                Result<Credentials, nnus_core::AuthError>,
            > {
                Box::pin(async {
                    Ok(Credentials::new(
                        "reader".to_owned(),
                        SecretString::new("s3cr3t".to_owned()),
                        1,
                    ))
                })
            }

            fn invalidate<'a>(
                &'a self,
                _server: &'a str,
                _failed_generation: u64,
            ) -> AuthFuture<'a, ()> {
                Box::pin(async {})
            }
        }

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let local_addr =
            listener.local_addr().map_err(|e| e.to_string())?;

        let srv = tokio::spawn(async move {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            if handshake_ok(&mut sock).await.is_err() {
                return;
            }
            let mut reader = BufReader::new(&mut sock);
            let mut line = String::new();
            // 1. First ARTICLE triggers 480 auth required.
            line.clear();
            let _ = reader.read_line(&mut line).await;
            assert_eq!(line.trim(), "ARTICLE <need-auth@ex>");
            let _ = reader
                .get_mut()
                .write_all(b"480 Authentication required\r\n")
                .await;
            // 2. AUTHINFO USER / PASS.
            line.clear();
            let _ = reader.read_line(&mut line).await;
            assert_eq!(line.trim(), "AUTHINFO USER reader");
            let _ = reader
                .get_mut()
                .write_all(b"381 Password required\r\n")
                .await;
            line.clear();
            let _ = reader.read_line(&mut line).await;
            assert_eq!(line.trim(), "AUTHINFO PASS s3cr3t");
            let _ = reader
                .get_mut()
                .write_all(b"281 Authentication accepted\r\n")
                .await;
            // 3. Post-auth CAPABILITIES refresh.
            line.clear();
            let _ = reader.read_line(&mut line).await;
            assert_eq!(line.trim(), "CAPABILITIES");
            let _ = reader
                .get_mut()
                .write_all(
                    concat!(
                        "101 caps\r\nVERSION 2\r\n",
                        "OVER\r\nHDR\r\n.\r\n"
                    )
                    .as_bytes(),
                )
                .await;
            // 4. Retried ARTICLE succeeds with 220.
            line.clear();
            let _ = reader.read_line(&mut line).await;
            assert_eq!(line.trim(), "ARTICLE <need-auth@ex>");
            let _ = reader
                .get_mut()
                .write_all(
                    concat!(
                        "220 0 <need-auth@ex>\r\n",
                        "From: a@b\r\nSubject: ok\r\n\r\n",
                        "authed body\r\n.\r\n"
                    )
                    .as_bytes(),
                )
                .await;
            // 5. QUIT.
            line.clear();
            let _ = reader.read_line(&mut line).await;
            let _ = reader.get_mut().write_all(b"205 bye\r\n").await;
        });

        let cfg = NntpConnectConfig {
            server_name: "auth480".to_owned(),
            host: "127.0.0.1".to_owned(),
            port: local_addr.port(),
            tls: nnus_core::TlsMode::None,
            compress: nnus_core::CompressMode::Off,
            allow_insecure_auth: true,
            auth_mode: Some(AuthMode::OnDemand),
            io_timeout: Duration::from_secs(2),
            custom_roots: None,
        };
        let auth: Arc<dyn CredentialSource> = Arc::new(StaticCreds);
        let mut conn =
            NntpConn::connect_readonly_configured(cfg, Some(auth))
                .await
                .map_err(|e| e.to_string())?;
        let res = conn
            .article_by_mid("<need-auth@ex>")
            .await
            .map_err(|e| e.to_string())?;
        match res {
            ArticleResult::Found { raw, .. } => {
                assert!(
                    String::from_utf8_lossy(&raw)
                        .contains("authed body")
                );
            }
            ArticleResult::NotFound { .. } => {
                return Err(
                    "expected Found after 480 retry".to_owned()
                );
            }
        }
        let audit = conn.quit().await.map_err(|e| e.to_string())?;
        assert!(audit.is_strictly_readonly());
        assert_eq!(audit.counts.get("ARTICLE"), Some(&2));
        assert_eq!(audit.counts.get("AUTHINFO USER"), Some(&1));
        assert_eq!(audit.counts.get("AUTHINFO PASS"), Some(&1));
        let _ = srv.await;
        Ok(())
    }
}
