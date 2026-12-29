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

//! SSRF-hardened HTTP(S) and local-file feed fetcher using `hyper`,
//! `tokio-rustls` (`ring`), and bounded `flate2` decompression.
//!
//! # Invariants
//!
//! - Zero OpenSSL/CMake/`aws-lc-sys` dependencies (`rustls` + `ring`
//!   only).
//! - DNS resolution and IP validation run on **every** redirect hop
//!   before opening a TCP socket, and the socket connects directly
//!   to the validated `SocketAddr` list (eliminating DNS rebinding).
//! - Both raw HTTP response frames and decompressed gzip/deflate
//!   payloads enforce a strict byte ceiling (`max_body_bytes`).

use std::io::Read as _;
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::time::Duration;

use flate2::read::{GzDecoder, ZlibDecoder};
use http::header::{
    ACCEPT, ACCEPT_ENCODING, CACHE_CONTROL, CONNECTION,
    CONTENT_ENCODING, CONTENT_TYPE, ETAG, HOST, IF_MODIFIED_SINCE,
    IF_NONE_MATCH, LAST_MODIFIED, LOCATION, USER_AGENT,
};
use http::{Request, StatusCode};
use http_body_util::{BodyExt as _, Empty};
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use rustls::crypto::{CryptoProvider, ring};
use rustls::version::{TLS12, TLS13};
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::{CertificateDer, ServerName};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use url::Url;
use xxhash_rust::xxh3::xxh3_64;

use crate::FeedError;
use crate::ssrf::{
    FeedSource, FetchOrigin, SsrfPolicy, parse_feed_source,
    resolve_and_validate_addrs,
};

/// Default maximum feed document size (raw and decompressed: 8 MiB).
pub const DEFAULT_MAX_FEED_BYTES: usize = 8 * 1024 * 1024;

/// Default maximum HTTP redirect hops per fetch.
pub const DEFAULT_MAX_REDIRECTS: usize = 5;

/// Default TCP + TLS connect timeout.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default end-to-end HTTP request timeout.
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// Default HTTP `User-Agent` header sent on outbound feed fetches.
pub const DEFAULT_USER_AGENT: &str = concat!(
    "nnus/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/brsvh/emacs-nnus)"
);

/// Conditional GET validators supplied on incremental feed polls.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchHeaders {
    /// Previously stored `ETag` validator.
    pub etag: Option<String>,
    /// Previously stored `Last-Modified` validator.
    pub last_modified: Option<String>,
}

/// Outcome of a conditional feed fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchOutcome {
    /// Server returned `304 Not Modified` (or local file digest
    /// matched the previous poll).
    NotModified {
        /// Effective final URL after redirects.
        final_url: String,
        /// Updated `ETag`, if returned.
        etag: Option<String>,
        /// Updated `Last-Modified`, if returned.
        last_modified: Option<String>,
        /// Parsed `Cache-Control: max-age` seconds, if present.
        cache_max_age_secs: Option<u64>,
    },
    /// Server (or local file) returned a document body.
    Fetched(FetchedDocument),
}

/// Successfully fetched document bytes and HTTP metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedDocument {
    /// Effective final URL after redirects.
    pub final_url: String,
    /// Raw `Content-Type` header, if present.
    pub content_type: Option<String>,
    /// Decompressed document bytes (bounded by `max_body_bytes`).
    pub body: Vec<u8>,
    /// `ETag` validator, if present.
    pub etag: Option<String>,
    /// `Last-Modified` validator, if present.
    pub last_modified: Option<String>,
    /// Parsed `Cache-Control: max-age` seconds, if present.
    pub cache_max_age_secs: Option<u64>,
    /// Permanent redirect target (`301`/`308`), when encountered.
    pub permanent_redirect_url: Option<String>,
}

/// Async feed HTTP(S) and local-file client with SSRF enforcement.
#[derive(Clone)]
pub struct FeedHttpClient {
    policy: SsrfPolicy,
    custom_roots: Option<Arc<Vec<CertificateDer<'static>>>>,
    tls_connector: Arc<OnceLock<TlsConnector>>,
    connect_timeout: Duration,
    request_timeout: Duration,
    max_body_bytes: usize,
    max_redirects: usize,
    user_agent: String,
}

impl std::fmt::Debug for FeedHttpClient {
    fn fmt(
        &self,
        f: &mut std::fmt::Formatter<'_>,
    ) -> std::fmt::Result {
        f.debug_struct("FeedHttpClient")
            .field("policy", &self.policy)
            .field("connect_timeout", &self.connect_timeout)
            .field("request_timeout", &self.request_timeout)
            .field("max_body_bytes", &self.max_body_bytes)
            .field("max_redirects", &self.max_redirects)
            .field("user_agent", &self.user_agent)
            .finish()
    }
}

impl Default for FeedHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl FeedHttpClient {
    /// Construct a production client with strict SSRF protection
    /// (blocking loopback, private, link-local, CGNAT, and ULA IPs)
    /// and lazy system CA root loading.
    #[must_use]
    pub fn new() -> Self {
        Self {
            policy: SsrfPolicy::strict(),
            custom_roots: None,
            tls_connector: Arc::new(OnceLock::new()),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_body_bytes: DEFAULT_MAX_FEED_BYTES,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
        }
    }

    /// Construct a client for automated tests against local mock
    /// HTTP/HTTPS servers.
    #[must_use]
    pub fn with_test_policy(
        allow_loopback: bool,
        custom_roots: Option<Vec<CertificateDer<'static>>>,
    ) -> Self {
        Self {
            policy: if allow_loopback {
                SsrfPolicy::allow_loopback_for_tests()
            } else {
                SsrfPolicy::strict()
            },
            custom_roots: custom_roots.map(Arc::new),
            tls_connector: Arc::new(OnceLock::new()),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            max_body_bytes: DEFAULT_MAX_FEED_BYTES,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            user_agent: DEFAULT_USER_AGENT.to_owned(),
        }
    }

    /// Override connect and total request timeouts.
    #[must_use]
    pub fn with_timeouts(
        mut self,
        connect: Duration,
        request: Duration,
    ) -> Self {
        self.connect_timeout = connect;
        self.request_timeout = request;
        self
    }

    /// Override the raw and decompressed body byte limit.
    #[must_use]
    pub fn with_max_body_bytes(mut self, limit: usize) -> Self {
        self.max_body_bytes = limit.max(1024);
        self
    }

    /// Fetch a feed or HTML page from `raw_source` under `origin`.
    ///
    /// # Errors
    ///
    /// Returns [`FeedError`] on invalid source, SSRF violation,
    /// redirect overflow, HTTP status error, timeout, size overflow,
    /// decompression failure, or I/O error.
    ///
    /// # Cancellation
    ///
    /// Dropping the returned future immediately cancels in-flight
    /// DNS resolution, TCP/TLS handshake, or body streaming without
    /// leaving background tasks holding sockets open.
    pub async fn fetch(
        &self,
        raw_source: &str,
        origin: FetchOrigin,
        cond: &FetchHeaders,
    ) -> Result<FetchOutcome, FeedError> {
        match parse_feed_source(raw_source, origin)? {
            FeedSource::LocalFile(path) => {
                self.fetch_local(&path, raw_source, cond).await
            }
            FeedSource::Http(url) => tokio::time::timeout(
                self.request_timeout,
                self.fetch_http_loop(url, cond),
            )
            .await
            .map_err(|_| {
                FeedError::Timeout(format!(
                    "exceeded {}s timeout for {raw_source}",
                    self.request_timeout.as_secs()
                ))
            })?,
        }
    }

    async fn fetch_local(
        &self,
        path: &std::path::Path,
        raw_source: &str,
        cond: &FetchHeaders,
    ) -> Result<FetchOutcome, FeedError> {
        let path_owned = path.to_path_buf();
        let limit = self.max_body_bytes;
        let body = tokio::task::spawn_blocking(move || {
            let pre_meta = std::fs::metadata(&path_owned)?;
            if !pre_meta.is_file() {
                return Err(FeedError::InvalidSource(format!(
                    "local feed path '{}' is not a regular file",
                    path_owned.display()
                )));
            }
            let file = std::fs::File::open(&path_owned)?;
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(FeedError::InvalidSource(format!(
                    "local feed path '{}' is not a regular file",
                    path_owned.display()
                )));
            }
            if meta.len() > limit as u64 {
                return Err(FeedError::BodyTooLarge { limit });
            }
            let mut buf =
                Vec::with_capacity((meta.len() as usize).min(limit));
            let mut limited =
                file.take((limit as u64).saturating_add(1));
            let _ = limited.read_to_end(&mut buf)?;
            if buf.len() > limit {
                return Err(FeedError::BodyTooLarge { limit });
            }
            Ok(buf)
        })
        .await
        .map_err(|err| FeedError::Http(err.to_string()))??;

        let etag = format!("\"local-{:016x}\"", xxh3_64(&body));
        if cond.etag.as_deref() == Some(etag.as_str()) {
            return Ok(FetchOutcome::NotModified {
                final_url: raw_source.to_owned(),
                etag: Some(etag),
                last_modified: None,
                cache_max_age_secs: None,
            });
        }
        Ok(FetchOutcome::Fetched(FetchedDocument {
            final_url: raw_source.to_owned(),
            content_type: None,
            body,
            etag: Some(etag),
            last_modified: None,
            cache_max_age_secs: None,
            permanent_redirect_url: None,
        }))
    }

    async fn fetch_http_loop(
        &self,
        mut url: Url,
        cond: &FetchHeaders,
    ) -> Result<FetchOutcome, FeedError> {
        let mut permanent_redirect_url: Option<String> = None;

        for hop in 0..=self.max_redirects {
            let (host, addrs) =
                resolve_and_validate_addrs(&url, self.policy).await?;
            let resp = self
                .send_single_http(&url, &host, &addrs, cond)
                .await?;
            let status = resp.status();

            if status == StatusCode::NOT_MODIFIED {
                return Ok(FetchOutcome::NotModified {
                    final_url: url.to_string(),
                    etag: header_str(resp.headers(), ETAG)
                        .or_else(|| cond.etag.clone()),
                    last_modified: header_str(
                        resp.headers(),
                        LAST_MODIFIED,
                    )
                    .or_else(|| cond.last_modified.clone()),
                    cache_max_age_secs: header_str(
                        resp.headers(),
                        CACHE_CONTROL,
                    )
                    .as_deref()
                    .and_then(parse_cache_control_max_age),
                });
            }

            if matches!(
                status,
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) {
                if hop >= self.max_redirects {
                    return Err(FeedError::TooManyRedirects {
                        limit: self.max_redirects,
                    });
                }
                let loc = header_str(resp.headers(), LOCATION)
                    .ok_or_else(|| {
                        FeedError::Http(format!(
                            concat!(
                                "redirect {0} missing Location ",
                                "header for {1}"
                            ),
                            status, url
                        ))
                    })?;
                let next_url = url.join(&loc).map_err(|err| {
                    FeedError::InvalidSource(format!(
                        "invalid redirect Location '{loc}': {err}"
                    ))
                })?;
                let FeedSource::Http(validated_next) =
                    parse_feed_source(
                        next_url.as_str(),
                        FetchOrigin::Redirect,
                    )?
                else {
                    return Err(FeedError::SsrfBlocked(format!(
                        "redirect to non-HTTP target '{next_url}'"
                    )));
                };
                if matches!(
                    status,
                    StatusCode::MOVED_PERMANENTLY
                        | StatusCode::PERMANENT_REDIRECT
                ) {
                    permanent_redirect_url =
                        Some(validated_next.to_string());
                }
                url = validated_next;
                continue;
            }

            if !status.is_success() {
                return Err(FeedError::HttpStatus {
                    status: status.as_u16(),
                    url: url.to_string(),
                });
            }

            let content_type =
                header_str(resp.headers(), CONTENT_TYPE);
            let content_encoding =
                header_str(resp.headers(), CONTENT_ENCODING);
            let etag = header_str(resp.headers(), ETAG);
            let last_modified =
                header_str(resp.headers(), LAST_MODIFIED);
            let cache_max_age_secs =
                header_str(resp.headers(), CACHE_CONTROL)
                    .as_deref()
                    .and_then(parse_cache_control_max_age);

            let raw_body =
                collect_bounded_body(resp, self.max_body_bytes)
                    .await?;
            let body = decode_content_encoding(
                raw_body,
                content_encoding.as_deref(),
                self.max_body_bytes,
            )?;

            return Ok(FetchOutcome::Fetched(FetchedDocument {
                final_url: url.to_string(),
                content_type,
                body,
                etag,
                last_modified,
                cache_max_age_secs,
                permanent_redirect_url,
            }));
        }

        Err(FeedError::TooManyRedirects {
            limit: self.max_redirects,
        })
    }

    async fn send_single_http(
        &self,
        url: &Url,
        host: &str,
        addrs: &[std::net::SocketAddr],
        cond: &FetchHeaders,
    ) -> Result<http::Response<hyper::body::Incoming>, FeedError>
    {
        let tcp = tokio::time::timeout(
            self.connect_timeout,
            TcpStream::connect(addrs),
        )
        .await
        .map_err(|_| {
            FeedError::Timeout(format!(
                "connect timed out for {host}"
            ))
        })??;
        let _ = tcp.set_nodelay(true);

        let stream = if url.scheme() == "https" {
            let connector = self.tls_connector()?;
            let sni = server_name_for_host(host)?;
            let tls = tokio::time::timeout(
                self.connect_timeout,
                connector.connect(sni, tcp),
            )
            .await
            .map_err(|_| {
                FeedError::Timeout(format!(
                    "TLS handshake timed out for {host}"
                ))
            })?
            .map_err(|err| FeedError::Tls(err.to_string()))?;
            HttpStream::Tls(Box::new(tls))
        } else {
            HttpStream::Plain(tcp)
        };

        let io = TokioIo::new(stream);
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake(io)
                .await
                .map_err(|err| FeedError::Http(err.to_string()))?;
        let driver = tokio::spawn(async move {
            let _ = conn.await;
        });

        let host_hdr = format_host_header(url, host);
        let path_and_query = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_owned(),
        };
        let mut req_builder = Request::builder()
            .method("GET")
            .uri(path_and_query)
            .header(HOST, host_hdr)
            .header(USER_AGENT, &self.user_agent)
            .header(
                ACCEPT,
                concat!(
                    "application/atom+xml, application/rss+xml, ",
                    "application/feed+json, application/xml;q=0.9, ",
                    "text/xml;q=0.9, text/html;q=0.7, */*;q=0.5"
                ),
            )
            .header(ACCEPT_ENCODING, "gzip, deflate")
            .header(CONNECTION, "close");

        if let Some(ref etag) = cond.etag
            && !etag.trim().is_empty()
        {
            req_builder = req_builder.header(IF_NONE_MATCH, etag);
        }
        if let Some(ref lm) = cond.last_modified
            && !lm.trim().is_empty()
        {
            req_builder = req_builder.header(IF_MODIFIED_SINCE, lm);
        }
        let req = req_builder
            .body(Empty::<Bytes>::new())
            .map_err(|err| FeedError::Http(err.to_string()))?;

        let res = sender
            .send_request(req)
            .await
            .map_err(|err| FeedError::Http(err.to_string()));
        if res.is_err() {
            driver.abort();
        }
        res
    }

    fn tls_connector(&self) -> Result<&TlsConnector, FeedError> {
        if let Some(conn) = self.tls_connector.get() {
            return Ok(conn);
        }
        let built =
            build_tls_connector(self.custom_roots.as_deref())?;
        Ok(self.tls_connector.get_or_init(|| built))
    }
}

enum HttpStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl AsyncRead for HttpStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for HttpStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

#[expect(
    deprecated,
    reason = "ring avoids cmake and aws-lc-sys in Nix sandboxes"
)]
fn ring_crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(ring::default_provider())
}

fn build_tls_connector(
    custom_roots: Option<&Vec<CertificateDer<'static>>>,
) -> Result<TlsConnector, FeedError> {
    let mut roots = RootCertStore::empty();
    if let Some(certs) = custom_roots {
        let (added, _) =
            roots.add_parsable_certificates(certs.iter().cloned());
        if added == 0 {
            return Err(FeedError::Tls(
                "custom TLS root store contains no valid certs"
                    .to_owned(),
            ));
        }
    } else {
        let loaded = rustls_native_certs::load_native_certs();
        let (added, _) =
            roots.add_parsable_certificates(loaded.certs);
        if added == 0 {
            return Err(FeedError::Tls(
                "no system CA root certificates available".to_owned(),
            ));
        }
    }

    let cfg =
        ClientConfig::builder_with_provider(ring_crypto_provider())
            .with_protocol_versions(&[&TLS13, &TLS12])
            .map_err(|err| FeedError::Tls(err.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(cfg)))
}

fn server_name_for_host(
    host: &str,
) -> Result<ServerName<'static>, FeedError> {
    let clean = host.trim().trim_matches(['[', ']']).to_owned();
    ServerName::try_from(clean).map_err(|err| {
        FeedError::Tls(format!("invalid TLS server name: {err}"))
    })
}

fn format_host_header(url: &Url, host: &str) -> String {
    let formatted_host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    match url.port() {
        Some(port) => format!("{formatted_host}:{port}"),
        None => formatted_host,
    }
}

fn header_str(
    headers: &http::HeaderMap,
    name: http::header::HeaderName,
) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Extract `max-age=<secs>` from an HTTP `Cache-Control` header.
#[must_use]
pub fn parse_cache_control_max_age(value: &str) -> Option<u64> {
    for part in value.split(',') {
        let trimmed = part.trim();
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("max-age") {
            let digits = v.trim().trim_matches('"');
            if let Ok(secs) = digits.parse::<u64>() {
                return Some(secs);
            }
        }
    }
    None
}

async fn collect_bounded_body(
    resp: http::Response<hyper::body::Incoming>,
    limit: usize,
) -> Result<Vec<u8>, FeedError> {
    let mut body = resp.into_body();
    let mut out = Vec::new();
    while let Some(frame_res) = body.frame().await {
        let frame = frame_res
            .map_err(|err| FeedError::Http(err.to_string()))?;
        if let Some(chunk) = frame.data_ref() {
            if out.len().saturating_add(chunk.len()) > limit {
                return Err(FeedError::BodyTooLarge { limit });
            }
            out.extend_from_slice(chunk);
        }
    }
    Ok(out)
}

fn decode_content_encoding(
    raw: Vec<u8>,
    encoding: Option<&str>,
    limit: usize,
) -> Result<Vec<u8>, FeedError> {
    let Some(enc) = encoding else {
        return Ok(raw);
    };
    let enc_norm = enc.trim().to_ascii_lowercase();
    if enc_norm.is_empty() || enc_norm == "identity" {
        return Ok(raw);
    }
    let cap = (limit as u64).saturating_add(1);
    let mut out = Vec::new();
    match enc_norm.as_str() {
        "gzip" | "x-gzip" => {
            let mut dec = GzDecoder::new(raw.as_slice()).take(cap);
            dec.read_to_end(&mut out).map_err(|err| {
                FeedError::Decompress(err.to_string())
            })?;
        }
        "deflate" => {
            let mut dec = ZlibDecoder::new(raw.as_slice()).take(cap);
            dec.read_to_end(&mut out).map_err(|err| {
                FeedError::Decompress(err.to_string())
            })?;
        }
        other => {
            return Err(FeedError::Decompress(format!(
                "unsupported Content-Encoding '{other}'"
            )));
        }
    }
    if out.len() > limit {
        return Err(FeedError::BodyTooLarge { limit });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    async fn spawn_raw_http_server(
        responses: Vec<String>,
    ) -> std::io::Result<std::net::SocketAddr> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move {
            for resp in responses {
                let Ok((mut sock, _)) = listener.accept().await
                else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            }
        });
        Ok(addr)
    }

    #[tokio::test]
    async fn blocks_loopback_under_strict_policy_and_file_redirect()
    -> Result<(), Box<dyn std::error::Error>> {
        let addr = spawn_raw_http_server(vec![
            concat!(
                "HTTP/1.1 302 Found\r\n",
                "Location: file:///etc/passwd\r\n",
                "Content-Length: 0\r\n\r\n"
            )
            .to_owned(),
        ])
        .await?;

        let strict = FeedHttpClient::new();
        let strict_res = strict
            .fetch(
                &format!("http://{addr}/feed.xml"),
                FetchOrigin::UserExplicit,
                &FetchHeaders::default(),
            )
            .await;
        assert!(matches!(strict_res, Err(FeedError::SsrfBlocked(_))));

        // Even with loopback allowed for tests, redirecting to
        // file:// MUST be blocked.
        let test_client =
            FeedHttpClient::with_test_policy(true, None);
        let redir_res = test_client
            .fetch(
                &format!("http://{addr}/feed.xml"),
                FetchOrigin::UserExplicit,
                &FetchHeaders::default(),
            )
            .await;
        assert!(matches!(redir_res, Err(FeedError::SsrfBlocked(_))));
        Ok(())
    }

    #[tokio::test]
    async fn blocks_redirects_to_special_ipv6_ranges()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut responses = Vec::new();
        for status in [
            "301 Moved Permanently",
            "302 Found",
            "303 See Other",
            "307 Temporary Redirect",
            "308 Permanent Redirect",
        ] {
            for target in [
                "http://[2002:7f00:0001::1]/secret",
                "http://[fec0::1]/secret",
                "http://[2001:0000::1]/secret",
            ] {
                responses.push(format!(
                    concat!(
                        "HTTP/1.1 {0}\r\n",
                        "Location: {1}\r\n",
                        "Content-Length: 0\r\n\r\n"
                    ),
                    status, target
                ));
            }
        }
        let count = responses.len();
        let addr = spawn_raw_http_server(responses).await?;
        let client = FeedHttpClient::with_test_policy(true, None);
        for _ in 0..count {
            let res = client
                .fetch(
                    &format!("http://{addr}/feed.xml"),
                    FetchOrigin::UserExplicit,
                    &FetchHeaders::default(),
                )
                .await;
            assert!(
                matches!(res, Err(FeedError::SsrfBlocked(_))),
                "expected SsrfBlocked, got {res:?}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn handles_conditional_304_and_gzip_bomb_cap()
    -> Result<(), Box<dyn std::error::Error>> {
        let addr = spawn_raw_http_server(vec![
            concat!(
                "HTTP/1.1 304 Not Modified\r\n",
                "ETag: \"v1\"\r\n",
                "Cache-Control: public, max-age=1200\r\n",
                "\r\n"
            )
            .to_owned(),
        ])
        .await?;

        let client = FeedHttpClient::with_test_policy(true, None);
        let outcome = client
            .fetch(
                &format!("http://{addr}/atom.xml"),
                FetchOrigin::UserExplicit,
                &FetchHeaders {
                    etag: Some("\"v1\"".to_owned()),
                    last_modified: None,
                },
            )
            .await?;
        assert!(matches!(
            outcome,
            FetchOutcome::NotModified {
                cache_max_age_secs: Some(1200),
                ..
            }
        ));

        // Verify decompression bomb cap rejects oversized gzip.
        let mut enc = flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        );
        std::io::Write::write_all(&mut enc, &vec![b'A'; 16_384])?;
        let compressed = enc.finish()?;
        assert!(compressed.len() < 1024);
        let err =
            decode_content_encoding(compressed, Some("gzip"), 4096);
        assert!(matches!(
            err,
            Err(FeedError::BodyTooLarge { limit: 4096 })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn fetches_https_with_custom_root_cert_and_ring()
    -> Result<(), Box<dyn std::error::Error>> {
        let cert = rcgen::generate_simple_self_signed(vec![
            "127.0.0.1".to_owned(),
            "localhost".to_owned(),
        ])?;
        let cert_der: CertificateDer<'static> =
            cert.cert.der().clone();
        let key_der = rustls_pki_types::PrivateKeyDer::Pkcs8(
            cert.key_pair.serialize_der().into(),
        );
        let server_cfg = rustls::ServerConfig::builder_with_provider(
            ring_crypto_provider(),
        )
        .with_protocol_versions(&[&TLS13, &TLS12])?
        .with_no_client_auth()
        .with_single_cert(vec![cert_der.clone()], key_der)?;
        let acceptor =
            tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move {
            if let Ok((tcp, _)) = listener.accept().await
                && let Ok(mut tls) = acceptor.accept(tcp).await
            {
                let mut buf = [0u8; 1024];
                let _ = tls.read(&mut buf).await;
                let body = "<feed/>";
                let resp = format!(
                    concat!(
                        "HTTP/1.1 200 OK\r\n",
                        "Content-Type: application/atom+xml\r\n",
                        "Content-Length: {0}\r\n\r\n{1}"
                    ),
                    body.len(),
                    body
                );
                let _ = tls.write_all(resp.as_bytes()).await;
                let _ = tls.shutdown().await;
            }
        });

        let client = FeedHttpClient::with_test_policy(
            true,
            Some(vec![cert_der]),
        );
        let outcome = client
            .fetch(
                &format!("https://{addr}/atom.xml"),
                FetchOrigin::UserExplicit,
                &FetchHeaders::default(),
            )
            .await?;
        match outcome {
            FetchOutcome::Fetched(doc) => {
                assert_eq!(doc.body, b"<feed/>");
                assert_eq!(
                    doc.content_type.as_deref(),
                    Some("application/atom+xml")
                );
            }
            FetchOutcome::NotModified { .. } => {
                return Err("unexpected 304".into());
            }
        }
        Ok(())
    }
}
