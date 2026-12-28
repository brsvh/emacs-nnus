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

//! RSS 0.9/1.0/2.0, Atom 0.3/1.0, and JSON Feed 1.0/1.1 parser
//! backed by `feed-rs` with deterministic fallback entry IDs.

use xxhash_rust::xxh3::{xxh3_64, xxh3_128};

use crate::FeedError;

/// Parsed syndication feed metadata and entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFeed {
    /// Human-readable feed title, if present.
    pub title: Option<String>,
    /// Feed subtitle or description, if present.
    pub description: Option<String>,
    /// Alternate website link for the feed, if present.
    pub link: Option<String>,
    /// Server-advised polling TTL in seconds (converted from minutes
    /// in RSS `<ttl>`), if present.
    pub ttl_secs: Option<u64>,
    /// Parsed entries in feed order.
    pub entries: Vec<ParsedEntry>,
}

/// One normalized syndication entry ready for diffing and RFC 5322
/// synthesis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedEntry {
    /// Stable entry GUID (from `<id>`/`<guid>` or deterministic
    /// fallback digest when omitted by the publisher).
    pub guid: String,
    /// `xxh3_64` hash of `guid` (matches `feed_item.guid_h`).
    pub guid_hash: i64,
    /// Entry title (may be empty if the publisher omitted one).
    pub title: String,
    /// Comma-joined entry authors (may be empty).
    pub author: String,
    /// Canonical entry permalink, if available.
    pub link: Option<String>,
    /// Published Unix timestamp in seconds (`0` if omitted).
    pub published: i64,
    /// Last-updated Unix timestamp in seconds (`0` if omitted).
    pub updated: i64,
    /// Entry body payload (HTML or plain text according to
    /// `is_html`).
    pub content_html: String,
    /// Whether `content_html` should be synthesized as `text/html`
    /// rather than `text/plain`.
    pub is_html: bool,
    /// Deterministic `xxh3_64` digest over title, author, link, and
    /// content used to detect entry revisions across polls.
    pub content_hash: i64,
    /// Normalized category/tag labels attached to the entry.
    pub categories: Vec<String>,
}

/// Parse raw RSS, Atom, or JSON Feed bytes into a [`ParsedFeed`].
///
/// Registers a deterministic `xxh3_128` fallback ID generator so
/// entries lacking `<id>`/`<guid>` never receive random UUIDs across
/// daemon restarts or consecutive polls.
///
/// # Errors
///
/// Returns [`FeedError::Parse`] when the document is not valid RSS,
/// Atom, or JSON Feed.
pub fn parse_feed(
    bytes: &[u8],
    base_uri: Option<&str>,
) -> Result<ParsedFeed, FeedError> {
    let mut builder = feed_rs::parser::Builder::new()
        .id_generator(deterministic_id);
    if let Some(uri) = base_uri {
        builder = builder.base_uri(Some(uri));
    }
    let parser = builder.build();
    let feed = parser
        .parse(bytes)
        .map_err(|err| FeedError::Parse(err.to_string()))?;

    let title = feed
        .title
        .map(|t| t.content.trim().to_owned())
        .filter(|s| !s.is_empty());
    let description = feed
        .description
        .map(|d| d.content.trim().to_owned())
        .filter(|s| !s.is_empty());
    let link = pick_primary_link(&feed.links);
    let ttl_secs = feed
        .ttl
        .filter(|&m| m > 0)
        .map(|mins| u64::from(mins).saturating_mul(60));

    let mut entries = Vec::with_capacity(feed.entries.len());
    for entry in feed.entries {
        let guid = entry.id.trim().to_owned();
        if guid.is_empty() {
            continue;
        }
        let guid_hash = xxh3_64(guid.as_bytes()) as i64;
        let entry_title = entry
            .title
            .map(|t| t.content.trim().to_owned())
            .unwrap_or_default();
        let author = entry
            .authors
            .into_iter()
            .filter_map(|p| {
                let name = p.name.trim().to_owned();
                if !name.is_empty() {
                    Some(name)
                } else {
                    p.email.map(|e| e.trim().to_owned())
                }
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        let entry_link = pick_primary_link(&entry.links);
        let published =
            entry.published.map_or(0, |dt| dt.timestamp());
        let updated =
            entry.updated.map_or(published, |dt| dt.timestamp());
        let (content_html, is_html) =
            extract_body(entry.content, entry.summary);
        let content_hash = compute_content_hash(
            &entry_title,
            &author,
            entry_link.as_deref(),
            &content_html,
        );
        let categories = entry
            .categories
            .into_iter()
            .map(|c| c.label.unwrap_or(c.term))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect();

        entries.push(ParsedEntry {
            guid,
            guid_hash,
            title: entry_title,
            author,
            link: entry_link,
            published,
            updated,
            content_html,
            is_html,
            content_hash,
            categories,
        });
    }

    Ok(ParsedFeed {
        title,
        description,
        link,
        ttl_secs,
        entries,
    })
}

fn deterministic_id(
    links: &[feed_rs::model::Link],
    title: &Option<feed_rs::model::Text>,
    uri: Option<&str>,
) -> String {
    let mut material = String::new();
    if let Some(base) = uri {
        material.push_str(base.trim());
    }
    material.push('\0');
    if let Some(link) = pick_primary_link(links) {
        material.push_str(link.trim_end_matches('/'));
    }
    material.push('\0');
    if let Some(t) = title {
        material.push_str(t.content.trim());
    }
    let digest = xxh3_128(material.as_bytes());
    format!("nnus-fallback:{digest:032x}")
}

fn pick_primary_link(
    links: &[feed_rs::model::Link],
) -> Option<String> {
    links
        .iter()
        .find(|l| {
            l.rel
                .as_deref()
                .is_none_or(|r| r.eq_ignore_ascii_case("alternate"))
                && !l.href.trim().is_empty()
        })
        .or_else(|| links.iter().find(|l| !l.href.trim().is_empty()))
        .map(|l| l.href.trim().to_owned())
}

fn extract_body(
    content: Option<feed_rs::model::Content>,
    summary: Option<feed_rs::model::Text>,
) -> (String, bool) {
    if let Some(c) = content
        && let Some(body) = c.body
        && !body.trim().is_empty()
    {
        let subtype = c.content_type.subty().as_str();
        let is_html = subtype.eq_ignore_ascii_case("html")
            || subtype.eq_ignore_ascii_case("xhtml")
            || body.contains('<');
        return (body, is_html);
    }
    if let Some(s) = summary
        && !s.content.trim().is_empty()
    {
        let subtype = s.content_type.subty().as_str();
        let is_html = subtype.eq_ignore_ascii_case("html")
            || subtype.eq_ignore_ascii_case("xhtml")
            || s.content.contains('<');
        return (s.content, is_html);
    }
    (String::new(), false)
}

fn compute_content_hash(
    title: &str,
    author: &str,
    link: Option<&str>,
    body: &str,
) -> i64 {
    let mut buf = String::with_capacity(
        title.len()
            + author.len()
            + link.map_or(0, str::len)
            + body.len()
            + 4,
    );
    buf.push_str(title);
    buf.push('\0');
    buf.push_str(author);
    buf.push('\0');
    if let Some(l) = link {
        buf.push_str(l);
    }
    buf.push('\0');
    buf.push_str(body);
    xxh3_64(buf.as_bytes()) as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rss_atom_and_json_feed_with_stable_fallback_ids()
    -> Result<(), FeedError> {
        let rss = br#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
    <title>Sample RSS</title>
    <link>https://example.org/</link>
    <ttl>30</ttl>
    <item>
        <title>No GUID Item</title>
        <link>https://example.org/p1</link>
        <description><![CDATA[<p>Hello RSS</p>]]></description>
    </item>
</channel></rss>"#;
        let p1 =
            parse_feed(rss, Some("https://example.org/rss.xml"))?;
        let p2 =
            parse_feed(rss, Some("https://example.org/rss.xml"))?;
        assert_eq!(p1.title.as_deref(), Some("Sample RSS"));
        assert_eq!(p1.ttl_secs, Some(1800));
        assert_eq!(p1.entries.len(), 1);
        assert_eq!(p1.entries[0].guid, p2.entries[0].guid);
        assert!(p1.entries[0].guid.starts_with("nnus-fallback:"));
        assert!(p1.entries[0].is_html);

        let atom = br#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
    <title>Sample Atom</title>
    <id>urn:uuid:feed-1</id>
    <updated>2026-01-01T00:00:00Z</updated>
    <entry>
        <title>Atom Entry</title>
        <id>urn:uuid:entry-1</id>
        <author><name>Bob</name></author>
        <link href="https://example.org/a1"/>
        <updated>2026-01-01T12:00:00Z</updated>
        <content type="html">&lt;p&gt;Atom body&lt;/p&gt;</content>
    </entry>
</feed>"#;
        let pa = parse_feed(atom, None)?;
        assert_eq!(pa.title.as_deref(), Some("Sample Atom"));
        assert_eq!(pa.entries[0].guid, "urn:uuid:entry-1");
        assert_eq!(pa.entries[0].author, "Bob");

        let json_feed = br#"{
    "version": "https://jsonfeed.org/version/1.1",
    "title": "Sample JSON Feed",
    "home_page_url": "https://example.org/",
    "items": [{
        "id": "jf-1",
        "url": "https://example.org/j1",
        "title": "JSON Post",
        "content_html": "<p>JSON body</p>",
        "authors": [{"name": "Carol"}]
    }]
}"#;
        let pj = parse_feed(json_feed, None)?;
        assert_eq!(pj.title.as_deref(), Some("Sample JSON Feed"));
        assert_eq!(pj.entries[0].guid, "jf-1");
        assert_eq!(pj.entries[0].author, "Carol");
        assert!(pj.entries[0].is_html);
        Ok(())
    }
}
