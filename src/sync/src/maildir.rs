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

//! External Maildir [`ServerBackend`], incremental scanner, and
//! lossless Maildir export/import routines.
//!
//! # Read-Only and Zero-Copy Invariants
//!
//! - Mounted `kind = "maildir"` servers are scanned in place without
//!   copying message bodies into `.nnpk`, moving unread files out of
//!   `new/`, or deleting/renaming any user mail files.
//! - Unchanged folders short-circuit via two `stat(2)` calls against
//!   persisted `maildir_folder_state.{cur_mtime_ns, new_mtime_ns}`.
//! - Changed folders enumerate filenames without per-file `stat(2)`
//!   and only read bodies of newly discovered messages.
//! - External flag updates apply strictly as deltas against cached
//!   `maildir_entry.disk_flags`, so locally applied `Read` marks
//!   never revert on rescan.

mod managed;
mod transfer;

pub(crate) use managed::transfer_marks_to_maildir_flags;
pub use managed::{
    deliver_to_managed_maildir, managed_maildir_folder_path,
};
pub use transfer::{
    MaildirExportReport, MaildirImportOptions, MaildirImportReport,
    export_group_to_maildir, import_maildir_to_pack,
};

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use nnus_core::{
    Epoch, GroupId, MaildirDeleteMode, MaildirLayout, ServerKind,
    expand_tilde_path, now_unix_secs,
};
use nnus_maildir::{
    MaildirSubdir, ScannedName, discover_folders, find_entry_meta,
    scan_folder_names, stat_file_meta, stat_folder_mtimes,
};
use nnus_nntp::VerbAudit;
use nnus_store::{
    ActiveGroupEntry, GroupKind, LEVEL_DEFAULT_SUBSCRIBED,
    LEVEL_SUBSCRIBED_MAX, MaildirEntryRow, MaildirNewEntry,
    MaildirRemovedEntry, MaildirScanCommit, MaildirUpdatedEntry,
    StoreReader, StoreWriter, mid_hash,
};
use nnus_thread::{ReferredStitchItem, stitch_referred_articles};
use serde::Serialize;
use xxhash_rust::xxh3::xxh3_128;

use crate::SyncError;
use crate::backend::{
    BackendCapabilities, BackendFuture, BackendMidFetchResult,
    BackendServerRef, ServerBackend,
};
use crate::nntp::{
    NntpRuntime, ServerTestReport, classify_extra,
    parse_rfc5322_headers,
};

/// Resolved local Maildir server root and layout parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMaildirServer {
    /// Configured logical server name.
    pub server_name: String,
    /// Expanded absolute root directory path.
    pub root_path: PathBuf,
    /// Folder discovery layout (`Auto`, `Nested`, or `Maildirpp`).
    pub layout: MaildirLayout,
    /// Deletion behavior (`TrashFlag` or `Unlink`).
    pub delete_mode: MaildirDeleteMode,
    /// True when writes to this Maildir tree are disabled.
    pub read_only: bool,
    /// Redacted server configuration JSON for `server.config`.
    pub redacted_config_json: String,
}

/// Summary returned after scanning one or more Maildir folders.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MaildirSyncReport {
    /// Logical Maildir server name.
    pub server: String,
    /// Folders whose directories were scanned.
    pub groups_scanned: usize,
    /// Folders fast-skipped via unchanged `cur`/`new` nanosecond
    /// `mtime`.
    pub groups_skipped: usize,
    /// Newly discovered messages committed.
    pub added: usize,
    /// Existing messages updated after external filename/flag change.
    pub updated: usize,
    /// Vanished messages removed from SQLite sidecar and group.
    pub removed: usize,
}

/// Resolve a Maildir server's expanded root path and layout from
/// live `config.toml` (preferred) or stored `server.config` JSON.
///
/// # Errors
///
/// Returns [`SyncError::InvalidArg`] if the server is not a valid
/// Maildir server or has no resolvable `path`.
pub fn resolve_maildir_server(
    runtime: &NntpRuntime,
    server_name: &str,
    fallback_db_config: Option<&str>,
) -> Result<ResolvedMaildirServer, SyncError> {
    let cfg = runtime.config();
    if let Some(srv) = cfg.servers.get(server_name) {
        if srv.kind != ServerKind::Maildir {
            return Err(SyncError::InvalidArg(format!(
                "server '{server_name}' is not a maildir server"
            )));
        }
        let root_path =
            srv.resolved_maildir_path()?.ok_or_else(|| {
                SyncError::InvalidArg(format!(
                    "maildir server '{server_name}' is missing 'path'"
                ))
            })?;
        let redacted_config_json =
            srv.to_redacted_json(&cfg.general)?;
        return Ok(ResolvedMaildirServer {
            server_name: server_name.to_owned(),
            root_path,
            layout: srv.effective_layout(),
            delete_mode: srv.effective_delete_mode(),
            read_only: srv.effective_read_only(),
            redacted_config_json,
        });
    }

    let raw_json = fallback_db_config.ok_or_else(|| {
        SyncError::InvalidArg(format!(
            "maildir server '{server_name}' not found in config"
        ))
    })?;
    let val: serde_json::Value = serde_json::from_str(raw_json)?;
    let raw_path = val
        .get("path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            SyncError::InvalidArg(format!(
                "maildir server '{server_name}' is missing 'path'"
            ))
        })?;
    let root_path = expand_tilde_path(raw_path)?;
    let layout = match val.get("layout").and_then(|v| v.as_str()) {
        Some("nested") => MaildirLayout::Nested,
        Some("maildirpp") => MaildirLayout::Maildirpp,
        _ => MaildirLayout::Auto,
    };
    let delete_mode =
        match val.get("delete_mode").and_then(|v| v.as_str()) {
            Some("unlink") => MaildirDeleteMode::Unlink,
            _ => MaildirDeleteMode::TrashFlag,
        };
    let read_only = val
        .get("read_only")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    Ok(ResolvedMaildirServer {
        server_name: server_name.to_owned(),
        root_path,
        layout,
        delete_mode,
        read_only,
        redacted_config_json: raw_json.to_owned(),
    })
}

/// Read-only local Maildir implementation of [`ServerBackend`].
#[derive(Debug, Clone)]
pub struct MaildirBackend {
    runtime: Arc<NntpRuntime>,
}

impl MaildirBackend {
    /// Construct a [`MaildirBackend`] sharing live `config.toml`
    /// state with `runtime`.
    #[must_use]
    pub fn new(runtime: Arc<NntpRuntime>) -> Self {
        Self { runtime }
    }
}

impl ServerBackend for MaildirBackend {
    fn kind(&self) -> ServerKind {
        ServerKind::Maildir
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            active_list: true,
            descriptions: false,
            refer_by_mid: false,
        }
    }

    fn probe_server<'a>(
        &'a self,
        server: BackendServerRef<'a>,
    ) -> BackendFuture<'a, ServerTestReport> {
        let rt = Arc::clone(&self.runtime);
        let name = server.server_name.to_owned();
        let cfg = server.stored_config_json.map(str::to_owned);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let start = Instant::now();
                let resolved = resolve_maildir_server(
                    &rt,
                    &name,
                    cfg.as_deref(),
                )?;
                if !resolved.root_path.is_dir() {
                    return Err(SyncError::InvalidArg(format!(
                        "maildir root '{}' does not exist",
                        resolved.root_path.display()
                    )));
                }
                let _folders = discover_folders(
                    &resolved.root_path,
                    resolved.layout,
                )?;
                Ok(ServerTestReport {
                    server: resolved.server_name,
                    host: resolved.root_path.display().to_string(),
                    port: 0,
                    tls_mode: "none".to_owned(),
                    tls_version: None,
                    authenticated: false,
                    compression_active: false,
                    implementation: Some("maildir".to_owned()),
                    has_over: false,
                    has_hdr: false,
                    has_xref: false,
                    has_starttls: false,
                    has_compress_deflate: false,
                    elapsed_secs: start.elapsed().as_secs_f64(),
                    strictly_readonly: resolved.read_only,
                    audit: VerbAudit::default(),
                })
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))?
        })
    }

    fn fetch_active_entries<'a>(
        &'a self,
        server: BackendServerRef<'a>,
    ) -> BackendFuture<'a, Vec<ActiveGroupEntry>> {
        let rt = Arc::clone(&self.runtime);
        let name = server.server_name.to_owned();
        let cfg = server.stored_config_json.map(str::to_owned);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let resolved = resolve_maildir_server(
                    &rt,
                    &name,
                    cfg.as_deref(),
                )?;
                let folders = discover_folders(
                    &resolved.root_path,
                    resolved.layout,
                )?;
                Ok(folders
                    .into_iter()
                    .map(|f| ActiveGroupEntry {
                        name: f.name,
                        low: 1,
                        high: 0,
                        status: "y".to_owned(),
                    })
                    .collect())
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))?
        })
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
        let out = mids.iter().map(|m| (m.clone(), None)).collect();
        Box::pin(
            async move { Ok(BackendMidFetchResult { results: out }) },
        )
    }
}

/// Incrementally scan a single Maildir folder into `meta.sqlite` and
/// stitch threads for newly discovered messages.
///
/// Short-circuits via two `stat(2)` calls when `cur/` and `new/`
/// nanosecond `mtime` values match `maildir_folder_state` (unless
/// `force` is `true`).
///
/// # Errors
///
/// Returns [`SyncError`] if the folder cannot be located, read, or
/// committed to SQLite.
pub fn sync_maildir_folder(
    writer: &StoreWriter,
    reader: &StoreReader,
    resolved: &ResolvedMaildirServer,
    group_id: GroupId,
    group_name: &str,
    force: bool,
) -> Result<MaildirSyncReport, SyncError> {
    let mut report = MaildirSyncReport {
        server: resolved.server_name.clone(),
        ..MaildirSyncReport::default()
    };

    let cached_state = reader.maildir_folder_state(group_id)?;
    let rel_path = resolve_folder_rel_path(
        resolved,
        group_name,
        cached_state.as_ref().map(|s| s.rel_path.as_str()),
    )?;
    let folder_path = join_rel_path(&resolved.root_path, &rel_path);

    if !force
        && let Some(ref st) = cached_state
        && let Ok(mtimes) = stat_folder_mtimes(&folder_path)
        && mtimes.cur_mtime_ns == st.cur_mtime_ns
        && mtimes.new_mtime_ns == st.new_mtime_ns
    {
        report.groups_skipped = 1;
        return Ok(report);
    }

    let (mtimes, scanned) = scan_folder_names(&folder_path)?;
    let epoch = reader.group_sync_state(group_id)?.epoch;
    let existing = reader
        .maildir_entries_for_group(group_id, Epoch::new(epoch))?;

    let diff = diff_scanned_folder(&folder_path, &existing, scanned)?;

    let now = now_unix_secs();
    let stitch_meta: Vec<(Vec<String>, bool)> = diff
        .added
        .iter()
        .map(|a| (a.ref_mids.clone(), a.refs_malformed))
        .collect();

    let scan_res = writer.commit_maildir_scan(MaildirScanCommit {
        group_id,
        rel_path,
        cur_mtime_ns: mtimes.cur_mtime_ns,
        new_mtime_ns: mtimes.new_mtime_ns,
        scanned_at: now,
        added: diff.added,
        updated: diff.updated,
        removed: diff.removed,
    })?;

    if !scan_res.added_aids.is_empty() {
        let items: Vec<ReferredStitchItem> = scan_res
            .added_aids
            .iter()
            .zip(stitch_meta)
            .filter(|(_, (refs, mal))| !refs.is_empty() || *mal)
            .map(|(&aid, (ref_mids, refs_malformed))| {
                ReferredStitchItem {
                    aid,
                    ref_mids,
                    refs_malformed,
                }
            })
            .collect();
        if !items.is_empty() {
            let _ = stitch_referred_articles(writer, &items)?;
        }
    }

    report.groups_scanned = 1;
    report.added = scan_res.added;
    report.updated = scan_res.updated;
    report.removed = scan_res.removed;
    Ok(report)
}

/// Scan subscribed folders (or a single explicit folder) for a
/// configured Maildir server.
///
/// When `group_filter` is `Some(name)`, ensures that folder exists
/// at default subscribed level `3` and scans it.  When `group_filter`
/// is `None` and the server has zero groups in `group_info`,
/// discovers all folders at level `3` before scanning.
///
/// # Errors
///
/// Returns [`SyncError`] on discovery, filesystem, or SQLite failure.
pub fn sync_maildir_server(
    writer: &StoreWriter,
    reader: &StoreReader,
    resolved: &ResolvedMaildirServer,
    group_filter: Option<&str>,
    force: bool,
) -> Result<MaildirSyncReport, SyncError> {
    let sid = writer.upsert_server_config(
        "maildir",
        &resolved.server_name,
        &resolved.redacted_config_json,
    )?;
    let mailbox_kind = GroupKind::Mailbox as i64;

    let targets: Vec<(GroupId, String)> =
        if let Some(target_name) = group_filter {
            let gid = writer.ensure_group_with_level(
                sid,
                target_name,
                mailbox_kind,
                LEVEL_DEFAULT_SUBSCRIBED,
            )?;
            vec![(gid, target_name.to_owned())]
        } else {
            let all_on_server: Vec<_> = reader
                .group_list(nnus_store::LEVEL_KILLED, false)?
                .into_iter()
                .filter(|g| g.server_id == sid.get())
                .collect();
            if all_on_server.is_empty() {
                let folders = discover_folders(
                    &resolved.root_path,
                    resolved.layout,
                )?;
                let mut created = Vec::with_capacity(folders.len());
                for f in folders {
                    let gid = writer.ensure_group_with_level(
                        sid,
                        &f.name,
                        mailbox_kind,
                        LEVEL_DEFAULT_SUBSCRIBED,
                    )?;
                    created.push((gid, f.name));
                }
                created
            } else {
                all_on_server
                    .into_iter()
                    .filter(|g| g.level <= LEVEL_SUBSCRIBED_MAX)
                    .map(|g| (GroupId::new(g.id), g.name))
                    .collect()
            }
        };

    let mut total = MaildirSyncReport {
        server: resolved.server_name.clone(),
        ..MaildirSyncReport::default()
    };
    for (gid, gname) in targets {
        let rep = sync_maildir_folder(
            writer, reader, resolved, gid, &gname, force,
        )?;
        total.groups_scanned += rep.groups_scanned;
        total.groups_skipped += rep.groups_skipped;
        total.added += rep.added;
        total.updated += rep.updated;
        total.removed += rep.removed;
    }
    Ok(total)
}

fn join_rel_path(root: &Path, rel: &str) -> PathBuf {
    let trimmed = rel.trim();
    if trimmed.is_empty() || trimmed == "." {
        root.to_path_buf()
    } else {
        root.join(trimmed)
    }
}

fn resolve_folder_rel_path(
    resolved: &ResolvedMaildirServer,
    group_name: &str,
    cached_rel: Option<&str>,
) -> Result<String, SyncError> {
    if let Some(rel) = cached_rel {
        let p = join_rel_path(&resolved.root_path, rel);
        if p.join("cur").is_dir() && p.join("new").is_dir() {
            return Ok(rel.to_owned());
        }
    }
    let folders =
        discover_folders(&resolved.root_path, resolved.layout)?;
    if let Some(found) =
        folders.into_iter().find(|f| f.name == group_name)
    {
        return Ok(found.rel_path);
    }
    Err(SyncError::InvalidArg(format!(
        "maildir folder '{}' not found under '{}'",
        group_name,
        resolved.root_path.display()
    )))
}

struct FolderScanDiff {
    added: Vec<MaildirNewEntry>,
    updated: Vec<MaildirUpdatedEntry>,
    removed: Vec<MaildirRemovedEntry>,
}

fn diff_scanned_folder(
    folder_path: &Path,
    existing: &[MaildirEntryRow],
    scanned: Vec<ScannedName>,
) -> Result<FolderScanDiff, SyncError> {
    let mut exact_map: HashMap<(&str, &str), usize> =
        HashMap::with_capacity(existing.len());
    let mut prefix_map: HashMap<&str, Vec<usize>> =
        HashMap::with_capacity(existing.len());
    for (idx, row) in existing.iter().enumerate() {
        exact_map.insert(
            (row.subdir.as_str(), row.filename.as_str()),
            idx,
        );
        prefix_map
            .entry(row.base_prefix.as_str())
            .or_default()
            .push(idx);
    }

    let mut matched: HashSet<usize> =
        HashSet::with_capacity(existing.len());
    let mut unmatched_scanned: Vec<ScannedName> = Vec::new();

    // Pass 1: exact (subdir, filename) matches require zero disk I/O.
    // Ignore Maildir files carrying the `T` (trashed) flag so
    // locally deleted messages awaiting `group.expunge` never
    // resurrect on rescan.
    for item in scanned {
        if item.disk_flags.contains('T') {
            continue;
        }
        if let Some(&idx) = exact_map
            .get(&(item.subdir.as_str(), item.filename.as_str()))
            && matched.insert(idx)
        {
            continue;
        }
        unmatched_scanned.push(item);
    }

    let mut updated = Vec::new();
    let mut added = Vec::new();

    // Pass 2: match renamed/flagged entries by `base_prefix`; only
    // read full bytes for genuinely new messages.
    for item in unmatched_scanned {
        let mut reused_idx: Option<usize> = None;
        if let Some(candidates) =
            prefix_map.get(item.base_prefix.as_str())
        {
            for &idx in candidates {
                if matched.insert(idx) {
                    reused_idx = Some(idx);
                    break;
                }
            }
        }
        let file_path = folder_path
            .join(item.subdir.as_str())
            .join(&item.filename);

        if let Some(idx) = reused_idx {
            let old = &existing[idx];
            let (size, mtime_ns) = stat_file_meta(&file_path)
                .unwrap_or((old.size, old.mtime_ns));
            updated.push(MaildirUpdatedEntry {
                artnum: old.artnum,
                aid: old.aid,
                subdir: item.subdir.as_str().to_owned(),
                filename: item.filename,
                uid: item.uid.and_then(|u| i64::try_from(u).ok()),
                old_disk_flags: old.disk_flags.clone(),
                new_disk_flags: item.disk_flags,
                size,
                mtime_ns,
            });
            continue;
        }

        let Ok(raw) = fs::read(&file_path) else {
            // File vanished concurrently between readdir and read.
            continue;
        };
        let (size, mtime_ns) = stat_file_meta(&file_path)
            .unwrap_or((raw.len() as i64, 0));
        added.push(parse_new_maildir_entry(
            item, &raw, size, mtime_ns,
        ));
    }

    // Re-verify unmatched existing entries on disk before declaring
    // them removed: POSIX `readdir`/`getdents64` may omit a file
    // undergoing a concurrent same-folder `rename(2)` (from our
    // async `sync_oplog` drainer or `offlineimap`/`mbsync`).
    let mut removed = Vec::new();
    for (idx, row) in existing.iter().enumerate() {
        if matched.contains(&idx) {
            continue;
        }
        let subdir = MaildirSubdir::from_str_subdir(&row.subdir)
            .unwrap_or(MaildirSubdir::Cur);
        if let Ok(Some(live)) = find_entry_meta(
            folder_path,
            subdir,
            &row.filename,
            &row.base_prefix,
        ) && !live.disk_flags.contains('T')
        {
            if live.subdir.as_str() != row.subdir
                || live.filename != row.filename
                || live.disk_flags != row.disk_flags
            {
                updated.push(MaildirUpdatedEntry {
                    artnum: row.artnum,
                    aid: row.aid,
                    subdir: live.subdir.as_str().to_owned(),
                    filename: live.filename,
                    uid: live.uid.and_then(|u| i64::try_from(u).ok()),
                    old_disk_flags: row.disk_flags.clone(),
                    new_disk_flags: live.disk_flags,
                    size: live.size,
                    mtime_ns: live.mtime_ns,
                });
            }
            continue;
        }
        removed.push(MaildirRemovedEntry {
            artnum: row.artnum,
            aid: row.aid,
        });
    }

    Ok(FolderScanDiff {
        added,
        updated,
        removed,
    })
}

fn parse_new_maildir_entry(
    item: ScannedName,
    raw: &[u8],
    size: i64,
    mtime_ns: i64,
) -> MaildirNewEntry {
    let body_hash = xxh3_128(raw);
    let body_h = body_hash.to_le_bytes();
    let fallback_mid =
        format!("{body_hash:032x}@maildir.nnus.invalid");
    let parsed = parse_rfc5322_headers(raw, &fallback_mid);
    let mid = if parsed.mid.is_empty() {
        fallback_mid
    } else {
        parsed.mid
    };
    let (mime_class, extra) = classify_extra(raw);
    MaildirNewEntry {
        subdir: item.subdir.as_str().to_owned(),
        filename: item.filename,
        base_prefix: item.base_prefix,
        uid: item.uid.and_then(|u| i64::try_from(u).ok()),
        disk_flags: item.disk_flags,
        size,
        mtime_ns,
        mid_h: mid_hash(&mid),
        mid,
        subject: parsed.subject,
        author: parsed.author,
        date: parsed.date,
        refs: parsed.refs_blob,
        ref_mids: parsed.ref_mids,
        refs_malformed: parsed.refs_malformed,
        subj_h: parsed.subj_h,
        lines: Some(parsed.lines),
        mime_class,
        extra,
        body_h: Some(body_h),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use nnus_maildir::{MaildirFlags, MaildirSubdir, deliver_atomic};
    use nnus_store::{MarkAction, StoreReader, StoreWriter};

    use super::*;

    #[test]
    fn maildir_sync_fast_skip_delta_threads_and_missing_mid()
    -> Result<(), Box<dyn std::error::Error>> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "nnus-md-sync-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("mail");
        let inbox = root.join("INBOX");

        let msg1 = concat!(
            "From: Alice <a@example.org>\r\n",
            "Subject: Thread Root\r\n",
            "Message-ID: <root@example.org>\r\n",
            "Date: Mon, 01 Jan 2024 10:00:00 +0000\r\n",
            "\r\n",
            "Root body.\r\n"
        )
        .as_bytes();
        let msg2 = concat!(
            "From: Bob <b@example.org>\r\n",
            "Subject: Re: Thread Root\r\n",
            "In-Reply-To: <root@example.org>\r\n",
            "Date: Mon, 01 Jan 2024 10:05:00 +0000\r\n",
            "\r\n",
            "Reply without explicit Message-ID.\r\n"
        )
        .as_bytes();

        let f1 = deliver_atomic(
            &inbox,
            MaildirSubdir::New,
            "1700000001.M1,U=1",
            &MaildirFlags::default(),
            msg1,
        )?;
        let _f2 = deliver_atomic(
            &inbox,
            MaildirSubdir::Cur,
            "1700000002.M2,U=2",
            &MaildirFlags {
                seen: true,
                ..MaildirFlags::default()
            },
            msg2,
        )?;

        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db)?;
        let reader = StoreReader::open(&db)?;
        let resolved = ResolvedMaildirServer {
            server_name: "local-mail".to_owned(),
            root_path: root.clone(),
            layout: MaildirLayout::Auto,
            delete_mode: MaildirDeleteMode::TrashFlag,
            read_only: false,
            redacted_config_json: serde_json::json!({
                "path": root.display().to_string()
            })
            .to_string(),
        };

        // 1. Initial sync discovers INBOX at level 3 (2 messages).
        let rep1 =
            sync_maildir_server(&w, &reader, &resolved, None, false)?;
        assert_eq!(rep1.groups_scanned, 1);
        assert_eq!(rep1.added, 2);
        // Unread file in new/ must NEVER be moved to cur/.
        assert!(inbox.join("new").join(&f1).exists());

        // Thread stitching must link msg2 under msg1!
        let root_aid = reader
            .lookup_by_mid("<root@example.org>")?
            .ok_or("missing root")?
            .aid;
        let groups = reader.group_list(9, false)?;
        let gid = GroupId::new(groups[0].id);
        let rows = reader.summary_window(gid, 0, 10)?;
        assert_eq!(rows.len(), 2);
        let child_aid = rows
            .iter()
            .find(|r| r.aid != root_aid)
            .ok_or("missing child")?
            .aid;
        let child_rec = reader
            .article_record(nnus_core::Aid::new(child_aid))?
            .ok_or("missing child rec")?;
        assert_eq!(child_rec.parent, Some(root_aid));
        assert!(child_rec.mid.ends_with("@maildir.nnus.invalid"));

        // 2. Immediate re-sync hits mtime fast-skip!
        let rep2 =
            sync_maildir_server(&w, &reader, &resolved, None, false)?;
        assert_eq!(rep2.groups_skipped, 1);
        assert_eq!(rep2.groups_scanned, 0);

        // 3. Mark msg1 read in SQLite, then externally flag it F
        //    (without S): Delta sync preserves local Read and sets
        //    Ticked!
        let root_u32 = u32::try_from(root_aid)?;
        w.apply_mark_batch(gid, vec![root_u32], MarkAction::Read)?;
        fs::rename(
            inbox.join("new").join(&f1),
            inbox.join("cur").join("1700000001.M1,U=1:2,F"),
        )?;
        let rep3 =
            sync_maildir_server(&w, &reader, &resolved, None, true)?;
        assert_eq!(rep3.updated, 1);
        let unread_after: i64 = reader.with_conn(|c| {
            Ok(c.query_row(
                "SELECT unread FROM group_info WHERE id = ?1",
                [gid.get()],
                |r| r.get(0),
            )?)
        })?;
        assert_eq!(unread_after, 0);

        let ver = reader.verify()?;
        assert!(ver.ok, "verify errors: {:?}", ver.errors);

        w.shutdown()?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn diff_scanned_folder_rescues_concurrent_rename_skip()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-md-readdir-rescue-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let base1 = "1735000001.M1P1.h,U=1";
        let base2 = "1735000002.M2P1.h,U=2";
        let base3 = "1735000003.M3P1.h,U=3";
        deliver_atomic(
            &dir,
            MaildirSubdir::Cur,
            base1,
            &MaildirFlags {
                seen: true,
                ..MaildirFlags::default()
            },
            b"From: a@b\r\nSubject: Live\r\n\r\nBody\r\n",
        )?;
        deliver_atomic(
            &dir,
            MaildirSubdir::Cur,
            base2,
            &MaildirFlags {
                trashed: true,
                ..MaildirFlags::default()
            },
            b"From: a@b\r\nSubject: Trashed\r\n\r\nBody\r\n",
        )?;
        // base3 is genuinely absent on disk.

        let existing = vec![
            MaildirEntryRow {
                group_id: GroupId::new(1),
                epoch: Epoch::new(0),
                artnum: 1,
                aid: nnus_core::Aid::new(1),
                subdir: "cur".to_owned(),
                filename: format!("{base1}:2,"),
                base_prefix: base1.to_owned(),
                uid: Some(1),
                disk_flags: String::new(),
                size: 32,
                mtime_ns: 0,
            },
            MaildirEntryRow {
                group_id: GroupId::new(1),
                epoch: Epoch::new(0),
                artnum: 2,
                aid: nnus_core::Aid::new(2),
                subdir: "cur".to_owned(),
                filename: format!("{base2}:2,"),
                base_prefix: base2.to_owned(),
                uid: Some(2),
                disk_flags: String::new(),
                size: 32,
                mtime_ns: 0,
            },
            MaildirEntryRow {
                group_id: GroupId::new(1),
                epoch: Epoch::new(0),
                artnum: 3,
                aid: nnus_core::Aid::new(3),
                subdir: "cur".to_owned(),
                filename: format!("{base3}:2,"),
                base_prefix: base3.to_owned(),
                uid: Some(3),
                disk_flags: String::new(),
                size: 32,
                mtime_ns: 0,
            },
        ];

        // Simulate a `readdir` pass that skipped all three entries.
        let diff = diff_scanned_folder(&dir, &existing, Vec::new())?;
        assert_eq!(diff.updated.len(), 1);
        assert_eq!(diff.updated[0].artnum, 1);
        assert_eq!(diff.updated[0].new_disk_flags, "S");
        assert_eq!(diff.removed.len(), 2);
        let rem_nums: Vec<u32> =
            diff.removed.iter().map(|r| r.artnum).collect();
        assert_eq!(rem_nums, vec![2, 3]);

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
