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

//! Lossless Maildir export and import routines backed by
//! [`BodyResolver`] and crash-safe `.nnpk` commits.

use std::fs;
use std::path::{Path, PathBuf};

use nnus_core::{Aid, GroupId};
use nnus_maildir::{
    MaildirFlags, MaildirSubdir, deliver_atomic, ensure_maildir_dirs,
    generate_unique_base, is_maildir_dir, scan_folder_names,
};
use nnus_pack::Pool;
use nnus_store::{
    BUILTIN_LOCAL_SERVER, FetchedBodyUpdate, GroupKind,
    LEVEL_DEFAULT_SUBSCRIBED, MarkOp, OverviewRow, StoreReader,
    StoreWriter, mid_hash,
};
use nnus_thread::import_and_stitch_overviews;
use serde::Serialize;
use xxhash_rust::xxh3::xxh3_128;

use crate::SyncError;
use crate::body::BodyResolver;
use crate::lifecycle::store_downloaded_persistent_articles;
use crate::nntp::{
    CachePackRoller, classify_extra, parse_rfc5322_headers,
};

/// Summary returned by [`export_group_to_maildir`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MaildirExportReport {
    /// Exported group database ID.
    pub group_id: i64,
    /// Exported group name.
    pub group: String,
    /// Destination Maildir directory.
    pub dest: PathBuf,
    /// Number of messages atomically written to `cur/`.
    pub exported: usize,
    /// Number of overview-only/missing-body articles skipped.
    pub skipped_no_body: usize,
    /// Total raw RFC 5322 bytes written.
    pub total_bytes: u64,
}

/// Options controlling [`import_maildir_to_pack`].
#[derive(Debug, Clone)]
pub struct MaildirImportOptions {
    /// Source Maildir folder containing `cur/` and `new/`.
    pub src_dir: PathBuf,
    /// Target logical server name (defaults to `"local"`).
    pub server_name: String,
    /// Target group name inside `server_name`.
    pub group_name: String,
    /// Target `.nnpk` pool (`Pool::Persistent` or `Pool::Cache`).
    pub pool: Pool,
    /// Persistent `.nnpk` directory (used when `pool == Persistent`).
    pub persistent_dir: PathBuf,
    /// Cache `.nnpk` directory (used when `pool == Cache`).
    pub cache_dir: PathBuf,
    /// Optional Zstd dictionary file for cache pool imports.
    pub dict_path: Option<PathBuf>,
    /// Unlink imported source files ONLY after pack `fdatasync` and
    /// SQLite `COMMIT` both succeed.
    pub consume: bool,
}

/// Summary returned by [`import_maildir_to_pack`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MaildirImportReport {
    /// Source Maildir folder scanned.
    pub src: PathBuf,
    /// Target server name.
    pub server: String,
    /// Target group name.
    pub group: String,
    /// Target pool label (`"persistent"` or `"cache"`).
    pub pool: String,
    /// Messages imported into `.nnpk` and SQLite.
    pub imported: usize,
    /// Source files unlinked (non-zero only when `consume == true`).
    pub consumed_files: usize,
    /// Total raw RFC 5322 bytes imported.
    pub total_bytes: u64,
}

/// Export all locally readable messages in `group_id` to standard
/// Maildir directory `dest_dir` with atomic `tmp/ -> fdatasync ->
/// cur/<base>:2,<flags>` delivery.
///
/// Works transparently whether the group's bodies reside in `.nnpk`
/// (`Pool::Cache` or `Pool::Persistent`) or in another Maildir.
/// Never modifies or deletes source articles.
///
/// # Errors
///
/// Returns [`SyncError`] on SQLite, body read, or Maildir I/O error.
pub fn export_group_to_maildir(
    reader: &StoreReader,
    group_id: GroupId,
    group_name: &str,
    dest_dir: &Path,
) -> Result<MaildirExportReport, SyncError> {
    ensure_maildir_dirs(dest_dir)?;
    let entries = reader.group_export_entries(group_id)?;
    let mut resolver = BodyResolver::new();
    let mut report = MaildirExportReport {
        group_id: group_id.get(),
        group: group_name.to_owned(),
        dest: dest_dir.to_path_buf(),
        ..MaildirExportReport::default()
    };

    for (seq, entry) in entries.into_iter().enumerate() {
        let Some(raw) =
            resolver.read_raw_for_aid(reader, entry.aid, None)?
        else {
            report.skipped_no_body += 1;
            continue;
        };
        let flags = MaildirFlags {
            seen: entry.read,
            flagged: entry.ticked,
            replied: entry.replied,
            passed: entry.forwarded,
            ..MaildirFlags::default()
        };
        let base = generate_unique_base(seq as u64 + 1);
        let _fname = deliver_atomic(
            dest_dir,
            MaildirSubdir::Cur,
            &base,
            &flags,
            &raw,
        )?;
        report.exported += 1;
        report.total_bytes =
            report.total_bytes.saturating_add(raw.len() as u64);
    }

    Ok(report)
}

/// Import all messages from Maildir `opts.src_dir` (`cur/` and
/// `new/`) into local `.nnpk` packfiles and `meta.sqlite`, preserving
/// `:2,<flags>` (`S`, `F`, `R`, `P`) and stitching JWZ threads.
///
/// When `opts.consume` is `false` (the default), source files are
/// never modified or removed.  When `opts.consume` is `true`, source
/// files are unlinked strictly AFTER pack `fdatasync` and SQLite
/// `COMMIT` succeed.
///
/// # Errors
///
/// Returns [`SyncError`] if `src_dir` is not a valid Maildir or if
/// pack/SQLite commits fail (in which case zero source files are
/// unlinked).
pub fn import_maildir_to_pack(
    writer: &StoreWriter,
    reader: &StoreReader,
    opts: &MaildirImportOptions,
) -> Result<MaildirImportReport, SyncError> {
    if !is_maildir_dir(&opts.src_dir) {
        return Err(SyncError::InvalidArg(format!(
            "'{}' is not a valid Maildir (missing cur/ or new/)",
            opts.src_dir.display()
        )));
    }
    let (_, scanned) = scan_folder_names(&opts.src_dir)?;
    let pool_label = match opts.pool {
        Pool::Persistent => "persistent",
        Pool::Cache => "cache",
    };

    let srv_kind = if opts.server_name == BUILTIN_LOCAL_SERVER {
        "local"
    } else {
        reader.server_by_name(&opts.server_name)?.map_or(
            "local",
            |s| match s.kind.as_str() {
                "nntp" => "nntp",
                "imap" => "imap",
                "feed" => "feed",
                "maildir" => "maildir",
                _ => "local",
            },
        )
    };
    let sid =
        writer.ensure_server(srv_kind, &opts.server_name, "{}")?;
    let grp_kind = if opts.server_name == BUILTIN_LOCAL_SERVER
        && opts.pool == Pool::Persistent
    {
        GroupKind::Archive as i64
    } else {
        GroupKind::Mailbox as i64
    };
    let gid = writer.ensure_group_with_level(
        sid,
        &opts.group_name,
        grp_kind,
        LEVEL_DEFAULT_SUBSCRIBED,
    )?;

    if scanned.is_empty() {
        return Ok(MaildirImportReport {
            src: opts.src_dir.clone(),
            server: opts.server_name.clone(),
            group: opts.group_name.clone(),
            pool: pool_label.to_owned(),
            ..MaildirImportReport::default()
        });
    }

    let mut next_num: u32 = reader.with_conn(|c| {
        let n: i64 = c.query_row(
            "SELECT next_num FROM group_info WHERE id = ?1",
            [gid.get()],
            |r| r.get(0),
        )?;
        let max_ga: i64 = c.query_row(
            concat!(
                "SELECT COALESCE(MAX(artnum), 0) ",
                "FROM group_article ga ",
                "JOIN group_info g ",
                "  ON g.id = ga.grp AND g.epoch = ga.epoch ",
                "WHERE ga.grp = ?1"
            ),
            [gid.get()],
            |r| r.get(0),
        )?;
        Ok(u32::try_from(n.max(max_ga + 1)).unwrap_or(1))
    })?;

    let mut ov_rows = Vec::with_capacity(scanned.len());
    let mut raw_items: Vec<(String, Vec<u8>, PathBuf)> =
        Vec::with_capacity(scanned.len());
    let mut replied_nums = Vec::new();
    let mut forwarded_nums = Vec::new();
    let mut total_bytes = 0u64;

    for item in scanned {
        let file_path = opts
            .src_dir
            .join(item.subdir.as_str())
            .join(&item.filename);
        let raw = fs::read(&file_path)?;
        let artnum = next_num;
        next_num = next_num.saturating_add(1);

        let body_hash = xxh3_128(&raw);
        let fallback_mid =
            format!("{body_hash:032x}@maildir.nnus.invalid");
        let parsed = parse_rfc5322_headers(&raw, &fallback_mid);
        let mid = if parsed.mid.is_empty() {
            fallback_mid
        } else {
            parsed.mid
        };
        let mut sflags = 0i64;
        if item.disk_flags.contains('S') {
            sflags |= 1;
        }
        if item.disk_flags.contains('F') {
            sflags |= 4;
        }
        if item.disk_flags.contains('R') {
            replied_nums.push(artnum);
        }
        if item.disk_flags.contains('P') {
            forwarded_nums.push(artnum);
        }
        ov_rows.push(OverviewRow {
            group_name: opts.group_name.clone(),
            artnum,
            subject: parsed.subject,
            author: parsed.author,
            date: parsed.date,
            mid_h: mid_hash(&mid),
            mid: mid.clone(),
            refs: parsed.refs_blob,
            ref_mids: parsed.ref_mids,
            refs_malformed: parsed.refs_malformed,
            subj_h: parsed.subj_h,
            bytes: Some(raw.len() as i64),
            lines: Some(parsed.lines),
            sflags,
        });
        total_bytes = total_bytes.saturating_add(raw.len() as u64);
        raw_items.push((mid, raw, file_path));
    }

    let _ = import_and_stitch_overviews(writer, sid, ov_rows)?;

    if !replied_nums.is_empty() {
        let _ =
            writer.apply_marks(gid, replied_nums, MarkOp::Replied)?;
    }
    if !forwarded_nums.is_empty() {
        let _ = writer.apply_marks(
            gid,
            forwarded_nums,
            MarkOp::Forwarded,
        )?;
    }

    let next_num_i64 = i64::from(next_num);
    writer.with_write_tx(move |tx| {
        tx.execute(
            "UPDATE group_info SET next_num = ?1 WHERE id = ?2",
            (next_num_i64, gid.get()),
        )?;
        Ok(())
    })?;

    writer.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)?;
    let mut aid_raws = Vec::with_capacity(raw_items.len());
    let mut source_paths = Vec::with_capacity(raw_items.len());
    for (mid, raw, path) in raw_items {
        if let Some(found) = reader.lookup_by_mid(&mid)? {
            aid_raws.push((Aid::new(found.aid), raw));
            source_paths.push(path);
        }
    }

    match opts.pool {
        Pool::Persistent => {
            let _ = store_downloaded_persistent_articles(
                writer,
                reader,
                &aid_raws,
                &opts.persistent_dir,
            )?;
        }
        Pool::Cache => {
            let mut roller = CachePackRoller::open(
                writer,
                &opts.cache_dir,
                opts.dict_path.as_deref(),
            )?;
            let mut updates = Vec::with_capacity(aid_raws.len());
            for (aid, raw) in &aid_raws {
                if roller.needs_roll() {
                    let sealed = roller.seal_active()?;
                    if !updates.is_empty() || sealed.is_some() {
                        let _ = writer.record_fetched_bodies(
                            std::mem::take(&mut updates),
                            sealed,
                        )?;
                    }
                }
                let rec = roller.append(writer, *aid, raw)?;
                let (mime_class, extra) = classify_extra(raw);
                updates.push(FetchedBodyUpdate {
                    aid: *aid,
                    loc: rec.loc,
                    body_h: xxh3_128(raw).to_le_bytes(),
                    bytes: raw.len() as i64,
                    mime_class,
                    extra,
                });
            }
            let pack_meta = roller.sync_current()?;
            if !updates.is_empty() || pack_meta.is_some() {
                let _ = writer
                    .record_fetched_bodies(updates, pack_meta)?;
            }
        }
    }

    // Consume source files strictly AFTER pack fdatasync + SQLite
    // COMMIT succeeded above.
    let mut consumed_files = 0usize;
    if opts.consume {
        for path in &source_paths {
            if fs::remove_file(path).is_ok() {
                consumed_files += 1;
            }
        }
    }

    Ok(MaildirImportReport {
        src: opts.src_dir.clone(),
        server: opts.server_name.clone(),
        group: opts.group_name.clone(),
        pool: pool_label.to_owned(),
        imported: aid_raws.len(),
        consumed_files,
        total_bytes,
    })
}
