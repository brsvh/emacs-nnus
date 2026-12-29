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

//! Syndication feed orchestration: [`FeedBackend`], declarative
//! `[[feeds]]` synchronization, OPML import/export, and concurrent
//! conditional-GET polling.

mod poll;

use nnus_core::{
    DEFAULT_FEED_INTERVAL_SECS, FeedConfig, GroupId,
    MIN_REMOTE_FEED_INTERVAL_SECS, ServerKind,
};
use nnus_feed::{
    FetchOrigin, OpmlEntry, default_group_slug, parse_feed_source,
    parse_opml, write_opml,
};
use nnus_store::{
    ActiveGroupEntry, FeedGroupUpsert, LEVEL_DEFAULT_SUBSCRIBED,
    StoreReader, StoreWriter,
};
use serde::{Deserialize, Serialize};

use crate::SyncError;
use crate::backend::{
    BackendCapabilities, BackendFuture, BackendMidFetchResult,
    BackendServerRef, ServerBackend,
};
use crate::nntp::ServerTestReport;

pub use poll::{
    DEFAULT_FEED_POLL_CONCURRENCY, FeedPollReport, poll_feed_group,
    poll_feeds_concurrent,
};

/// Feed-specific parameters serialized under `{"feed": {...}}` in
/// `group_info.params`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedGroupParams {
    /// Effective feed URL (`https://...`, `http://...`, `file://...`)
    /// or user-explicit local filesystem path.
    pub url: String,
    /// Optional website URL (from OPML `htmlUrl` or HTML discovery).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_url: Option<String>,
    /// Configured poll interval in seconds.
    #[serde(default = "default_interval_secs")]
    pub interval_secs: u64,
    /// Whether updated entries clear `ArticleMark::Read` (default
    /// `false`).
    #[serde(default)]
    pub refresh_unread_on_update: bool,
    /// Whether the user explicitly chose the group name (prevents
    /// automatic renaming from discovered feed `<title>`).
    #[serde(default)]
    pub explicit_name: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ParamsWrapper {
    feed: FeedGroupParams,
}

const fn default_interval_secs() -> u64 {
    DEFAULT_FEED_INTERVAL_SECS
}

/// Return `true` when `raw` refers to a user-explicit local file
/// source (`file://...`, absolute path, or `~/...`).
#[must_use]
pub fn is_local_feed_url(raw: &str) -> bool {
    let trimmed = raw.trim();
    trimmed.starts_with("file://")
        || trimmed.starts_with('/')
        || trimmed.starts_with("~/")
        || trimmed == "~"
}

/// Effective poll interval applying the 900-second floor to remote
/// `http(s)://` feeds.
#[must_use]
pub fn effective_feed_interval_secs(
    url: &str,
    requested: Option<u64>,
) -> u64 {
    let raw = requested.unwrap_or(DEFAULT_FEED_INTERVAL_SECS);
    if is_local_feed_url(url) {
        raw.max(1)
    } else {
        raw.max(MIN_REMOTE_FEED_INTERVAL_SECS)
    }
}

/// Decode `{"feed": {...}}` from `group_info.params`, if present.
#[must_use]
pub fn parse_feed_group_params(
    raw: Option<&str>,
) -> Option<FeedGroupParams> {
    let s = raw?;
    serde_json::from_str::<ParamsWrapper>(s)
        .ok()
        .map(|w| w.feed)
}

/// Encode [`FeedGroupParams`] as `{"feed": {...}}` JSON for
/// `group_info.params`.
///
/// # Errors
///
/// Returns [`SyncError::Json`] if serialization fails.
pub fn encode_feed_group_params(
    params: &FeedGroupParams,
) -> Result<String, SyncError> {
    Ok(serde_json::to_string(&ParamsWrapper {
        feed: params.clone(),
    })?)
}

/// Split an optional `/`-delimited topic string into clean nested
/// topic segments.
#[must_use]
pub fn parse_topic_path(topic: Option<&str>) -> Vec<String> {
    let Some(raw) = topic else {
        return Vec::new();
    };
    raw.split('/')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Virtual [`ServerBackend`] for the built-in `"feeds"`
/// (`kind = 'feed'`) server.
#[derive(Debug, Default, Clone, Copy)]
pub struct FeedBackend;

impl ServerBackend for FeedBackend {
    fn kind(&self) -> ServerKind {
        ServerKind::Feed
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            active_list: false,
            descriptions: false,
            refer_by_mid: false,
        }
    }

    fn probe_server<'a>(
        &'a self,
        server: BackendServerRef<'a>,
    ) -> BackendFuture<'a, ServerTestReport> {
        let name = server.server_name.to_owned();
        Box::pin(async move {
            Ok(ServerTestReport {
                server: name,
                host: "feeds".to_owned(),
                port: 0,
                tls_mode: "https".to_owned(),
                tls_version: None,
                authenticated: false,
                compression_active: false,
                implementation: Some("nnus-feed".to_owned()),
                has_over: false,
                has_hdr: false,
                has_xref: false,
                has_starttls: false,
                has_compress_deflate: false,
                elapsed_secs: 0.0,
                strictly_readonly: true,
                audit: nnus_nntp::VerbAudit::default(),
            })
        })
    }

    fn fetch_active_entries<'a>(
        &'a self,
        _server: BackendServerRef<'a>,
    ) -> BackendFuture<'a, Vec<ActiveGroupEntry>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn fetch_descriptions<'a>(
        &'a self,
        _server: BackendServerRef<'a>,
        _wildmat: Option<&'a str>,
    ) -> BackendFuture<'a, Vec<(String, String)>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn fetch_mids<'a>(
        &'a self,
        _server: BackendServerRef<'a>,
        mids: &'a [String],
    ) -> BackendFuture<'a, BackendMidFetchResult> {
        let results =
            mids.iter().map(|m| (m.clone(), None)).collect();
        Box::pin(async move { Ok(BackendMidFetchResult { results }) })
    }
}

/// Options for registering or updating a feed group in SQLite.
#[derive(Debug, Clone)]
pub struct AddFeedOptions {
    /// Feed URL (`https://...`, `http://...`, `file://...`) or
    /// explicit local path.
    pub url: String,
    /// Optional explicit logical group name.
    pub name: Option<String>,
    /// Optional website URL (`htmlUrl`).
    pub html_url: Option<String>,
    /// Optional poll interval in seconds.
    pub interval_secs: Option<u64>,
    /// Optional subscription level (`1..=9`, default `3`).
    pub level: Option<i64>,
    /// Optional nested topic hierarchy.
    pub topic_path: Vec<String>,
    /// Whether updated entries clear `ArticleMark::Read`.
    pub refresh_unread_on_update: bool,
}

/// Result returned after registering a feed group in SQLite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisteredFeedGroup {
    /// Feed group identifier.
    pub group_id: GroupId,
    /// Resulting group name in `group_info`.
    pub name: String,
    /// Effective feed parameters stored in `group_info.params`.
    pub params: FeedGroupParams,
    /// True if a new group row was created; false if an existing
    /// subscription for the same URL was updated.
    pub created: bool,
}

/// Validate `opts.url` under [`FetchOrigin::UserExplicit`] and
/// register or update its `GroupKind::Feed` row in SQLite without
/// performing network I/O.
///
/// # Errors
///
/// Returns [`SyncError::Feed`] on invalid/disallowed URL or
/// [`SyncError::Store`] on SQLite failure.
pub fn register_feed_group(
    writer: &StoreWriter,
    reader: &StoreReader,
    opts: &AddFeedOptions,
) -> Result<RegisteredFeedGroup, SyncError> {
    let url_trimmed = opts.url.trim();
    let _ =
        parse_feed_source(url_trimmed, FetchOrigin::UserExplicit)?;

    let existing = reader.find_feed_group_by_url(url_trimmed)?;
    let existing_params = existing
        .as_ref()
        .and_then(|g| parse_feed_group_params(Some(&g.params)));

    let explicit_name =
        opts.name.as_ref().is_some_and(|n| !n.trim().is_empty());
    let desired_name = if let Some(ref n) = opts.name
        && !n.trim().is_empty()
    {
        n.trim().to_owned()
    } else if let Some(ref g) = existing {
        g.name.clone()
    } else {
        default_group_slug(None, url_trimmed)
    };

    let interval_secs = effective_feed_interval_secs(
        url_trimmed,
        opts.interval_secs.or_else(|| {
            existing_params.as_ref().map(|p| p.interval_secs)
        }),
    );
    let params = FeedGroupParams {
        url: url_trimmed.to_owned(),
        html_url: opts
            .html_url
            .clone()
            .or_else(|| existing_params.and_then(|p| p.html_url)),
        interval_secs,
        refresh_unread_on_update: opts.refresh_unread_on_update,
        explicit_name,
    };
    let params_json = encode_feed_group_params(&params)?;
    let level = opts.level.unwrap_or(LEVEL_DEFAULT_SUBSCRIBED);

    let gid = writer.upsert_feed_group(FeedGroupUpsert {
        name: desired_name.clone(),
        params_json,
        level,
        description: None,
        topic_path: opts.topic_path.clone(),
        existing_group: existing.as_ref().map(|g| g.group_id),
        rename_if_existing: explicit_name,
    })?;

    let final_name = reader
        .group_view_meta(gid)?
        .map_or(desired_name, |m| m.group_name);
    Ok(RegisteredFeedGroup {
        group_id: gid,
        name: final_name,
        params,
        created: existing.is_none(),
    })
}

/// Synchronize declarative `[[feeds]]` entries from `config.toml`
/// into `meta.sqlite` without performing network I/O.
///
/// # Errors
///
/// Returns [`SyncError`] if any entry fails validation or SQLite
/// write.
pub fn sync_declarative_feeds_to_store(
    writer: &StoreWriter,
    reader: &StoreReader,
    feeds: &[FeedConfig],
) -> Result<usize, SyncError> {
    let mut count = 0usize;
    for cfg in feeds {
        let opts = AddFeedOptions {
            url: cfg.url.clone(),
            name: cfg.name.clone(),
            html_url: None,
            interval_secs: cfg.interval_secs,
            level: cfg.level,
            topic_path: parse_topic_path(cfg.topic.as_deref()),
            refresh_unread_on_update: cfg.refresh_unread_on_update,
        };
        let _ = register_feed_group(writer, reader, &opts)?;
        count += 1;
    }
    Ok(count)
}

/// Options controlling OPML subscription import.
#[derive(Debug, Clone)]
pub struct OpmlImportOptions {
    /// Subscription level for newly imported feed groups (`1..=9`).
    pub level: i64,
    /// Optional poll interval override in seconds.
    pub interval_secs: Option<u64>,
    /// When `true` (default), nested `<outline>` folder hierarchies
    /// are mapped onto `nnus` Topics.
    pub map_topics: bool,
}

impl Default for OpmlImportOptions {
    fn default() -> Self {
        Self {
            level: LEVEL_DEFAULT_SUBSCRIBED,
            interval_secs: None,
            map_topics: true,
        }
    }
}

/// Summary returned after importing an OPML subscription document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct OpmlImportReport {
    /// Total feed outlines parsed from the OPML file.
    pub total: usize,
    /// Newly created feed groups.
    pub added: usize,
    /// Existing feed groups updated in place.
    pub updated: usize,
    /// Outlines skipped due to invalid/disallowed URLs.
    pub skipped: usize,
    /// Resulting `(gid, name, url)` list for imported feeds.
    pub groups: Vec<(i64, String, String)>,
}

/// Import an OPML 1.0/2.0 XML document into SQLite feed groups and
/// optional Topic folders (zero network I/O).
///
/// # Errors
///
/// Returns [`SyncError::Feed`] on malformed OPML or
/// [`SyncError::Store`] on SQLite write failure.
pub fn import_opml_to_store(
    writer: &StoreWriter,
    reader: &StoreReader,
    xml_bytes: &[u8],
    opts: &OpmlImportOptions,
) -> Result<OpmlImportReport, SyncError> {
    let entries = parse_opml(xml_bytes)?;
    let mut report = OpmlImportReport {
        total: entries.len(),
        ..OpmlImportReport::default()
    };
    for entry in entries {
        let topic_path = if opts.map_topics {
            entry.folder_path
        } else {
            Vec::new()
        };
        let add_opts = AddFeedOptions {
            url: entry.url,
            name: entry.title,
            html_url: entry.html_url,
            interval_secs: opts.interval_secs,
            level: Some(opts.level),
            topic_path,
            refresh_unread_on_update: false,
        };
        match register_feed_group(writer, reader, &add_opts) {
            Ok(reg) => {
                if reg.created {
                    report.added += 1;
                } else {
                    report.updated += 1;
                }
                report.groups.push((
                    reg.group_id.get(),
                    reg.name,
                    reg.params.url,
                ));
            }
            Err(SyncError::Feed(_)) => {
                report.skipped += 1;
            }
            Err(other) => return Err(other),
        }
    }
    Ok(report)
}

/// Export all feed groups from `meta.sqlite` into a UTF-8 OPML 2.0
/// document, preserving Topic hierarchies as nested `<outline>`
/// folders.
///
/// # Errors
///
/// Returns [`SyncError`] on SQLite read or XML serialization error.
pub fn export_opml_from_store(
    reader: &StoreReader,
    title: &str,
) -> Result<String, SyncError> {
    let rows = reader.list_feed_groups()?;
    let mut entries = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(params) = parse_feed_group_params(Some(&row.params))
        else {
            continue;
        };
        entries.push(OpmlEntry {
            url: params.url,
            title: Some(row.name),
            html_url: params.html_url,
            folder_path: row.topic_path,
        });
    }
    Ok(write_opml(title, &entries)?)
}
