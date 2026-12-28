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

//! Error taxonomy for RSS / Atom / JSON Feed fetching and parsing.

use thiserror::Error;

/// Errors produced by [`crate`] when fetching, discovering,
/// parsing, or synthesizing syndication feeds and OPML documents.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum FeedError {
    /// Source URL or local path is syntactically invalid.
    #[error("invalid feed source: {0}")]
    InvalidSource(String),
    /// Request blocked by SSRF scheme or IP address validation.
    #[error("feed request blocked by SSRF policy: {0}")]
    SsrfBlocked(String),
    /// Redirect chain exceeded the configured hop limit.
    #[error("feed redirect limit exceeded (max {limit} hops)")]
    TooManyRedirects {
        /// Maximum permitted redirect hops.
        limit: usize,
    },
    /// Response or local file exceeded the configured byte cap.
    #[error("feed body exceeded maximum size of {limit} bytes")]
    BodyTooLarge {
        /// Maximum permitted payload size in bytes.
        limit: usize,
    },
    /// Network connect or transfer timed out.
    #[error("feed request timed out: {0}")]
    Timeout(String),
    /// TLS configuration or handshake failed.
    #[error("feed TLS error: {0}")]
    Tls(String),
    /// Remote HTTP server returned a non-2xx/304 status code.
    #[error("feed HTTP status {status} for {url}")]
    HttpStatus {
        /// HTTP status code returned by the server.
        status: u16,
        /// Effective request URL.
        url: String,
    },
    /// Low-level HTTP transport or framing error.
    #[error("feed HTTP transport error: {0}")]
    Http(String),
    /// Filesystem or socket I/O error.
    #[error("feed I/O error: {0}")]
    Io(#[from] std::io::Error),
    /// Response decompression error (invalid gzip/deflate stream).
    #[error("feed decompression error: {0}")]
    Decompress(String),
    /// Feed document failed RSS / Atom / JSON Feed parsing.
    #[error("feed parse error: {0}")]
    Parse(String),
    /// HTML document contained no usable feed discovery links.
    #[error("no feed link discovered at {0}")]
    DiscoveryNotFound(String),
    /// OPML document could not be parsed or serialized.
    #[error("OPML error: {0}")]
    Opml(String),
}
