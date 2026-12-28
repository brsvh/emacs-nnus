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

//! HTML `<link rel="alternate">` syndication feed auto-discovery
//! powered by `html5ever`.
//!
//! # Security
//!
//! Every discovered URL is resolved against `base_url` and passed
//! through [`parse_feed_source`] with
//! [`FetchOrigin::AutoDiscovery`], rejecting `file://`,
//! `javascript:`, and any non-HTTP(S) scheme before returning.

use std::cell::RefCell;
use std::collections::HashSet;

use html5ever::tendril::StrTendril;
use html5ever::tokenizer::{
    BufferQueue, TagKind, Token, TokenSink, TokenSinkResult,
    Tokenizer, TokenizerOpts,
};
use url::Url;

use crate::ssrf::{FeedSource, FetchOrigin, parse_feed_source};

/// One discovered syndication link extracted from an HTML document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredFeed {
    /// Absolute `http://` or `https://` feed URL.
    pub url: String,
    /// Optional `title` attribute from the `<link>` tag.
    pub title: Option<String>,
    /// Normalized lowercase MIME type from the `type` attribute.
    pub mime_type: String,
}

/// Return `true` when `content_type` or leading payload bytes look
/// like an HTML page (eligible for feed auto-discovery).
#[must_use]
pub fn looks_like_html(
    content_type: Option<&str>,
    body: &[u8],
) -> bool {
    if let Some(ct) = content_type {
        let essence = ct
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if essence == "text/html"
            || essence == "application/xhtml+xml"
        {
            return true;
        }
    }
    let sample = std::str::from_utf8(&body[..body.len().min(512)])
        .unwrap_or("")
        .trim_start()
        .to_ascii_lowercase();
    sample.starts_with("<!doctype html")
        || sample.starts_with("<html")
        || sample.contains("<head")
}

/// Discover `<link rel="alternate">` syndication feeds in `html`.
///
/// Returned links are deduplicated and ordered by preference:
/// Atom > JSON Feed > RSS > generic XML.  Any non-HTTP(S) target
/// (such as `file://`) is silently rejected.
#[must_use]
pub fn discover_feed_links(
    html: &[u8],
    base_url: &Url,
) -> Vec<DiscoveredFeed> {
    let text = String::from_utf8_lossy(html);
    let sink = LinkSink {
        base_url: base_url.clone(),
        found: RefCell::new(Vec::new()),
        seen: RefCell::new(HashSet::new()),
    };
    let tokenizer = Tokenizer::new(sink, TokenizerOpts::default());
    let queue = BufferQueue::default();
    queue.push_back(StrTendril::from(text.as_ref()));
    let _ = tokenizer.feed(&queue);
    tokenizer.end();

    let mut ranked = tokenizer.sink.found.into_inner();
    ranked.sort_by_key(|(prio, _)| *prio);
    ranked.into_iter().map(|(_, item)| item).collect()
}

struct LinkSink {
    base_url: Url,
    found: RefCell<Vec<(u8, DiscoveredFeed)>>,
    seen: RefCell<HashSet<String>>,
}

impl TokenSink for LinkSink {
    type Handle = ();

    fn process_token(
        &self,
        token: Token,
        _line_number: u64,
    ) -> TokenSinkResult<Self::Handle> {
        let Token::TagToken(tag) = token else {
            return TokenSinkResult::Continue;
        };
        if tag.kind != TagKind::StartTag {
            return TokenSinkResult::Continue;
        }
        let tag_name: &str = tag.name.as_ref();
        if !tag_name.eq_ignore_ascii_case("link") {
            return TokenSinkResult::Continue;
        }

        let mut rel: Option<String> = None;
        let mut mime: Option<String> = None;
        let mut href: Option<String> = None;
        let mut title: Option<String> = None;

        for attr in &tag.attrs {
            let name: &str = attr.name.local.as_ref();
            let val = attr.value.as_ref().trim();
            if val.is_empty() {
                continue;
            }
            if name.eq_ignore_ascii_case("rel") {
                rel = Some(val.to_owned());
            } else if name.eq_ignore_ascii_case("type") {
                mime = Some(val.to_owned());
            } else if name.eq_ignore_ascii_case("href") {
                href = Some(val.to_owned());
            } else if name.eq_ignore_ascii_case("title") {
                title = Some(val.to_owned());
            }
        }

        let Some(rel_val) = rel else {
            return TokenSinkResult::Continue;
        };
        let is_alternate = rel_val
            .split_ascii_whitespace()
            .any(|tok| tok.eq_ignore_ascii_case("alternate"));
        if !is_alternate {
            return TokenSinkResult::Continue;
        }

        let Some(mime_raw) = mime else {
            return TokenSinkResult::Continue;
        };
        let mime_norm = mime_raw
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let Some(priority) = feed_mime_priority(&mime_norm) else {
            return TokenSinkResult::Continue;
        };

        let Some(href_val) = href else {
            return TokenSinkResult::Continue;
        };
        let Ok(resolved) = self.base_url.join(&href_val) else {
            return TokenSinkResult::Continue;
        };
        // Security gate: disallow file:// and non-HTTP(S) schemes in
        // discovered <link> targets.
        let Ok(FeedSource::Http(safe_url)) = parse_feed_source(
            resolved.as_str(),
            FetchOrigin::AutoDiscovery,
        ) else {
            return TokenSinkResult::Continue;
        };

        let url_str = safe_url.to_string();
        if self.seen.borrow_mut().insert(url_str.clone()) {
            self.found.borrow_mut().push((
                priority,
                DiscoveredFeed {
                    url: url_str,
                    title,
                    mime_type: mime_norm,
                },
            ));
        }
        TokenSinkResult::Continue
    }
}

fn feed_mime_priority(mime: &str) -> Option<u8> {
    match mime {
        "application/atom+xml" => Some(0),
        "application/feed+json" => Some(1),
        "application/rss+xml" => Some(2),
        "application/rdf+xml" => Some(3),
        "application/xml" | "text/xml" => Some(4),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_prioritized_feed_links_and_blocks_file_hrefs() {
        let html = br#"<!doctype html>
<html>
<head>
    <link rel="stylesheet" href="/style.css">
    <link rel="alternate" type="application/rss+xml"
        title="RSS" href="/rss.xml">
    <link rel="alternate" type="application/atom+xml"
        title="Atom" href="atom.xml">
    <link rel="alternate" type="application/feed+json"
        title="JSON" href="https://cdn.example.org/feed.json">
    <link rel="alternate" type="application/atom+xml"
        title="Evil" href="file:///etc/passwd">
</head>
<body><p>Blog</p></body>
</html>"#;
        let Ok(base) = Url::parse("https://blog.example.org/posts/")
        else {
            return;
        };
        let links = discover_feed_links(html, &base);
        assert_eq!(links.len(), 3);
        assert_eq!(
            links[0].url,
            "https://blog.example.org/posts/atom.xml"
        );
        assert_eq!(links[1].url, "https://cdn.example.org/feed.json");
        assert_eq!(links[2].url, "https://blog.example.org/rss.xml");
        assert!(links.iter().all(|l| !l.url.starts_with("file:")));
    }
}
