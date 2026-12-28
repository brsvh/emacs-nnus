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

//! RSS, Atom, and JSON Feed client, HTML auto-discovery, OPML
//! import/export, and deterministic RFC 5322 message synthesis (L1,
//! zero `unsafe`).
//!
//! `nnus-feed` lives in Layer 1 alongside `nnus-nntp`,
//! `nnus-maildir`, `nnus-pack`, and `nnus-mime`, depending only on
//! `nnus-core` within the workspace.
//!
//! # Invariants
//!
//! - Zero `unsafe` code and zero OpenSSL/`aws-lc-sys`/CMake
//!   dependencies (`rustls` + `ring` only).
//! - Outbound HTTP(S) requests validate **every** resolved IP address
//!   before opening a TCP socket and connect directly to the
//!   validated socket addresses, blocking loopback, RFC 1918,
//!   link-local, CGNAT, ULA, and IPv4-mapped private targets.
//! - Local `file://` URLs and paths are accepted only for
//!   [`FetchOrigin::UserExplicit`]; HTTP redirects and HTML
//!   `<link rel="alternate">` discovery can never jump to `file://`.
//! - Entry pseudo-`Message-ID` values use the first 20 bytes of
//!   `SHA-256(guid)` scoped by group ID:
//!   `<sha256_20(guid)@feed-<gid>.nnus.invalid>`.
//!
//! # Examples
//!
//! ```
//! use nnus_core::GroupId;
//! use nnus_feed::{feed_message_id, parse_feed};
//!
//! let xml = br#"<?xml version="1.0"?>
//! <rss version="2.0"><channel>
//!   <title>Demo</title>
//!   <item><guid>id-1</guid><title>Hello</title></item>
//! </channel></rss>"#;
//! let feed = parse_feed(xml, None)?;
//! assert_eq!(feed.entries.len(), 1);
//! let mid = feed_message_id(GroupId::new(7), &feed.entries[0].guid);
//! assert!(mid.ends_with("@feed-7.nnus.invalid>"));
//! # Ok::<(), nnus_feed::FeedError>(())
//! ```

pub mod discover;
pub mod error;
pub mod http;
pub mod opml;
pub mod parse;
pub mod ssrf;
pub mod synth;

pub use discover::{
    DiscoveredFeed, discover_feed_links, looks_like_html,
};
pub use error::FeedError;
pub use http::{
    DEFAULT_CONNECT_TIMEOUT, DEFAULT_MAX_FEED_BYTES,
    DEFAULT_MAX_REDIRECTS, DEFAULT_REQUEST_TIMEOUT,
    DEFAULT_USER_AGENT, FeedHttpClient, FetchHeaders, FetchOutcome,
    FetchedDocument, parse_cache_control_max_age,
};
pub use opml::{OpmlEntry, parse_opml, write_opml};
pub use parse::{ParsedEntry, ParsedFeed, parse_feed};
pub use ssrf::{
    FeedSource, FetchOrigin, SsrfPolicy, is_public_ip,
    parse_feed_source, resolve_and_validate_addrs, validate_ip,
};
pub use synth::{
    SynthesizedArticle, default_group_slug, feed_message_id,
    feed_message_id_hash, synthesize_rfc5322,
};
