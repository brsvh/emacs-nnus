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

//! Dual-track raw article body resolver (`.nnpk` packfiles and local
//! Maildir message files) shared by `nnusd`, `nnusctl`, lifecycle
//! persistence, and `nnus-index`.

use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;

use nnus_core::{Aid, GroupId, PackId, PackLoc, expand_tilde_path};
use nnus_index::RawBodyReader;
use nnus_maildir::{
    MaildirError, MaildirSubdir, ReadMessageOutcome,
    read_message_with_relocate,
};
use nnus_pack::{PackDict, PackReader};
use nnus_store::{
    IndexArticleRow, MaildirBodyLocation, MaildirEntryHit,
    MaildirEntryRefresh, StoreReader, StoreWriter,
};

use crate::SyncError;

const MAX_CACHED_PACK_READERS: usize = 16;

/// Dual-track local body reader resolving `.nnpk` packfiles first
/// (`article.loc`) and falling back to local Maildir files
/// (`maildir_entry`) with lock-free `ENOENT` prefix relocation.
pub struct BodyResolver {
    pack_readers: HashMap<u32, PackReader>,
    folder_paths: HashMap<i64, PathBuf>,
    writer: Option<StoreWriter>,
}

impl fmt::Debug for BodyResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BodyResolver")
            .field("cached_packs", &self.pack_readers.len())
            .field("cached_folders", &self.folder_paths.len())
            .field("has_writer", &self.writer.is_some())
            .finish()
    }
}

impl Default for BodyResolver {
    fn default() -> Self {
        Self::new()
    }
}

impl BodyResolver {
    /// Construct a read-only [`BodyResolver`] without write-back of
    /// relocated Maildir paths.
    #[must_use]
    pub fn new() -> Self {
        Self {
            pack_readers: HashMap::new(),
            folder_paths: HashMap::new(),
            writer: None,
        }
    }

    /// Construct a [`BodyResolver`] that opportunistically refreshes
    /// cached `maildir_entry` filenames in SQLite after `ENOENT`
    /// relocation succeeds.
    #[must_use]
    pub fn with_writer(writer: StoreWriter) -> Self {
        Self {
            pack_readers: HashMap::new(),
            folder_paths: HashMap::new(),
            writer: Some(writer),
        }
    }

    /// Resolve a Maildir server's root directory from redacted
    /// `server.config` JSON, expanding leading `~/` via `$HOME`.
    #[must_use]
    pub fn resolve_maildir_root(
        server_config_json: &str,
    ) -> Option<PathBuf> {
        let val: serde_json::Value =
            serde_json::from_str(server_config_json).ok()?;
        let raw = val.get("path")?.as_str()?.trim();
        if raw.is_empty() {
            return None;
        }
        expand_tilde_path(raw).ok()
    }

    /// Resolve a Maildir folder directory from redacted
    /// `server.config` JSON and `maildir_folder_state.rel_path`.
    ///
    /// When `rel_path` is already absolute (used by managed Maildir
    /// archive folders under `$XDG_DATA_HOME/nnus/maildir/`), returns
    /// it directly without consulting `server.config.path`.
    #[must_use]
    pub fn resolve_maildir_folder_path(
        server_config_json: &str,
        rel_path: &str,
    ) -> Option<PathBuf> {
        let rel = rel_path.trim();
        let rel_p = std::path::Path::new(rel);
        if rel_p.is_absolute() {
            return Some(rel_p.to_path_buf());
        }
        let root = Self::resolve_maildir_root(server_config_json)?;
        if rel.is_empty() || rel == "." {
            Some(root)
        } else {
            Some(root.join(rel))
        }
    }

    /// Read raw RFC 5322 bytes for `aid`, querying `article.loc`
    /// first and falling back to live `maildir_entry` locations.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError`] on SQLite, packfile, or unexpected
    /// filesystem I/O error.  Returns `Ok(None)` when no local copy
    /// exists (including when a cached Maildir entry vanished on
    /// disk).
    pub fn read_raw_for_aid(
        &mut self,
        store: &StoreReader,
        aid: Aid,
        size_hint: Option<u64>,
    ) -> Result<Option<Vec<u8>>, SyncError> {
        let Some(hint_row) = store.article_loc_hint(aid)? else {
            return Ok(None);
        };
        let hint = size_hint.or(hint_row.bytes);
        self.read_raw_with_loc(store, aid, hint_row.loc, hint)
    }

    /// Read raw RFC 5322 bytes for `aid` when `article.loc` is
    /// already known.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError`] on packfile, SQLite, or Maildir I/O
    /// error.
    pub fn read_raw_with_loc(
        &mut self,
        store: &StoreReader,
        aid: Aid,
        loc: Option<PackLoc>,
        size_hint: Option<u64>,
    ) -> Result<Option<Vec<u8>>, SyncError> {
        if let Some(pack_loc) = loc {
            let raw =
                self.read_from_pack(store, pack_loc, size_hint)?;
            return Ok(Some(raw));
        }
        // Fast path: index-only `maildir_entry` lookup + cached
        // per-group folder path (avoids 4-table JOIN and JSON/tilde
        // parsing on hot random reads and Tantivy bulk indexing).
        if let Some(hit) = store.maildir_entry_hit_for_aid(aid)? {
            if let Some(raw) =
                self.read_from_maildir_hit(store, &hit)?
            {
                return Ok(Some(raw));
            }
            // Fallback across any remaining Maildir folders holding
            // the same Message-ID.
            let md_locs =
                store.maildir_body_locations_for_aid(aid)?;
            for md in md_locs {
                if md.group_id == hit.group_id
                    && md.artnum == hit.artnum
                {
                    continue;
                }
                if let Some(raw) = self.read_from_maildir(&md)? {
                    return Ok(Some(raw));
                }
            }
        }
        Ok(None)
    }

    fn cached_folder_path(
        &mut self,
        store: &StoreReader,
        group_id: GroupId,
    ) -> Result<Option<PathBuf>, SyncError> {
        if let Some(p) = self.folder_paths.get(&group_id.get()) {
            return Ok(Some(p.clone()));
        }
        let Some((cfg_json, rel_path)) =
            store.maildir_folder_root_info(group_id)?
        else {
            return Ok(None);
        };
        let Some(resolved) =
            Self::resolve_maildir_folder_path(&cfg_json, &rel_path)
        else {
            return Ok(None);
        };
        self.folder_paths.insert(group_id.get(), resolved.clone());
        Ok(Some(resolved))
    }

    fn read_from_maildir_hit(
        &mut self,
        store: &StoreReader,
        hit: &MaildirEntryHit,
    ) -> Result<Option<Vec<u8>>, SyncError> {
        let Some(folder_path) =
            self.cached_folder_path(store, hit.group_id)?
        else {
            return Ok(None);
        };
        let Some(subdir) =
            MaildirSubdir::from_str_subdir(&hit.subdir)
        else {
            return Ok(None);
        };
        match read_message_with_relocate(
            &folder_path,
            subdir,
            &hit.filename,
            &hit.base_prefix,
        ) {
            Ok(ReadMessageOutcome::Direct(raw)) => Ok(Some(raw)),
            Ok(ReadMessageOutcome::Relocated(rel)) => {
                if let Some(ref writer) = self.writer {
                    let uid_i64 =
                        rel.uid.and_then(|u| i64::try_from(u).ok());
                    let _ = writer.refresh_maildir_entry_location(
                        MaildirEntryRefresh {
                            group_id: hit.group_id,
                            epoch: hit.epoch,
                            artnum: hit.artnum,
                            subdir: rel.subdir.as_str().to_owned(),
                            filename: rel.filename,
                            uid: uid_i64,
                            disk_flags: rel.disk_flags,
                            size: rel.size,
                            mtime_ns: rel.mtime_ns,
                        },
                    );
                }
                Ok(Some(rel.bytes))
            }
            Err(MaildirError::EntryNotFound { .. }) => Ok(None),
            Err(err) => Err(SyncError::Maildir(err)),
        }
    }

    fn read_from_pack(
        &mut self,
        store: &StoreReader,
        loc: PackLoc,
        size_hint: Option<u64>,
    ) -> Result<Vec<u8>, SyncError> {
        let pid_u32 = loc.pack_id().get();
        if !self.pack_readers.contains_key(&pid_u32) {
            if self.pack_readers.len() >= MAX_CACHED_PACK_READERS {
                self.pack_readers.clear();
            }
            let pid = PackId::new(pid_u32)?;
            let Some(ploc) = store.pack_location(pid)? else {
                return Err(SyncError::InvalidArg(format!(
                    "pack {pid_u32} not registered"
                )));
            };
            let dict = match ploc.dict_path {
                Some(ref dp) if ploc.dict_id > 0 => {
                    Some(PackDict::load(
                        ploc.dict_id,
                        &ploc.dict_scope,
                        dp,
                    )?)
                }
                _ => None,
            };
            let pr = PackReader::open(&ploc.path, dict.as_ref())?;
            self.pack_readers.insert(pid_u32, pr);
        }
        let pr =
            self.pack_readers.get(&pid_u32).ok_or_else(|| {
                SyncError::Task(
                    "missing cached pack reader".to_owned(),
                )
            })?;
        let rec = pr.read_loc(loc, size_hint)?;
        Ok(rec.raw)
    }

    fn read_from_maildir(
        &self,
        loc: &MaildirBodyLocation,
    ) -> Result<Option<Vec<u8>>, SyncError> {
        let Some(folder_path) = Self::resolve_maildir_folder_path(
            &loc.server_config,
            &loc.rel_path,
        ) else {
            return Ok(None);
        };
        let Some(subdir) =
            MaildirSubdir::from_str_subdir(&loc.subdir)
        else {
            return Ok(None);
        };
        match read_message_with_relocate(
            &folder_path,
            subdir,
            &loc.filename,
            &loc.base_prefix,
        ) {
            Ok(ReadMessageOutcome::Direct(raw)) => Ok(Some(raw)),
            Ok(ReadMessageOutcome::Relocated(rel)) => {
                if let Some(ref writer) = self.writer {
                    let uid_i64 =
                        rel.uid.and_then(|u| i64::try_from(u).ok());
                    let _ = writer.refresh_maildir_entry_location(
                        MaildirEntryRefresh {
                            group_id: loc.group_id,
                            epoch: loc.epoch,
                            artnum: loc.artnum,
                            subdir: rel.subdir.as_str().to_owned(),
                            filename: rel.filename,
                            uid: uid_i64,
                            disk_flags: rel.disk_flags,
                            size: rel.size,
                            mtime_ns: rel.mtime_ns,
                        },
                    );
                }
                Ok(Some(rel.bytes))
            }
            Err(MaildirError::EntryNotFound { .. }) => Ok(None),
            Err(err) => Err(SyncError::Maildir(err)),
        }
    }
}

impl RawBodyReader for BodyResolver {
    fn read_raw(
        &mut self,
        store: &StoreReader,
        row: &IndexArticleRow,
    ) -> Option<Vec<u8>> {
        self.read_raw_with_loc(store, row.aid, row.loc, row.bytes)
            .ok()
            .flatten()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use nnus_index::{SearchIndex, SearchRequest};
    use nnus_maildir::{MaildirFlags, MaildirSubdir, deliver_atomic};
    use nnus_store::{
        MaildirNewEntry, MaildirScanCommit, StoreReader, StoreWriter,
        mid_hash,
    };

    use super::*;

    #[test]
    fn resolver_reads_relocates_and_indexes_maildir_body()
    -> Result<(), Box<dyn std::error::Error>> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = std::env::temp_dir().join(format!(
            "nnus-body-resolver-{}-{nanos}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        let root = dir.join("maildir");
        let inbox_dir = root.join("INBOX");
        let raw = concat!(
            "From: Alice <a@example.org>\r\n",
            "Subject: Maildir Index Check\r\n",
            "Message-ID: <md-idx@example.org>\r\n",
            "\r\n",
            "UniqueMaildirToken_42 in body.\r\n"
        )
        .as_bytes();
        let fname = deliver_atomic(
            &inbox_dir,
            MaildirSubdir::New,
            "1700000000.M1,U=5",
            &MaildirFlags::default(),
            raw,
        )?;

        let db = dir.join("meta.sqlite");
        let w = StoreWriter::open(&db)?;
        let cfg_json = serde_json::json!({
            "path": root.display().to_string()
        })
        .to_string();
        let sid = w.ensure_server("maildir", "md", &cfg_json)?;
        let gid = w.ensure_group(sid, "INBOX", 1)?;
        let scan = w.commit_maildir_scan(MaildirScanCommit {
            group_id: gid,
            rel_path: "INBOX".to_owned(),
            cur_mtime_ns: 1,
            new_mtime_ns: 1,
            scanned_at: 100,
            added: vec![MaildirNewEntry {
                subdir: "new".to_owned(),
                filename: fname.clone(),
                base_prefix: "1700000000.M1,U=5".to_owned(),
                uid: Some(5),
                disk_flags: String::new(),
                size: raw.len() as i64,
                mtime_ns: 1,
                mid: "md-idx@example.org".to_owned(),
                mid_h: mid_hash("md-idx@example.org"),
                subject: "Maildir Index Check".to_owned(),
                author: "Alice <a@example.org>".to_owned(),
                date: Some(1_700_000_000),
                refs: None,
                ref_mids: Vec::new(),
                refs_malformed: false,
                subj_h: None,
                lines: Some(5),
                mime_class: Some(0),
                extra: None,
                body_h: None,
            }],
            updated: Vec::new(),
            removed: Vec::new(),
        })?;
        let aid = scan.added_aids[0];

        // Externally move new/ -> cur/:2,S to trigger ENOENT
        // relocation during BodyResolver read!
        let moved_name = "1700000000.M1,U=5:2,S";
        fs::rename(
            inbox_dir.join("new").join(&fname),
            inbox_dir.join("cur").join(moved_name),
        )?;

        let reader = StoreReader::open(&db)?;
        let mut resolver = BodyResolver::with_writer(w.clone());
        let got = resolver
            .read_raw_for_aid(&reader, aid, None)?
            .ok_or("body missing")?;
        assert_eq!(got, raw);

        // Cache refresh must have updated maildir_entry to cur/:2,S.
        let entries = reader.maildir_entries_for_group(
            gid,
            nnus_core::Epoch::new(0),
        )?;
        assert_eq!(entries[0].subdir, "cur");
        assert_eq!(entries[0].filename, moved_name);

        // Tantivy indexes the Maildir body directly via BodyResolver.
        let idx = SearchIndex::open_or_create(&dir.join("index"))?;
        let rep = idx.rebuild_full_with_reader(
            &reader,
            false,
            &mut resolver,
        )?;
        assert_eq!(rep.docs_indexed, 1);
        assert_eq!(rep.bodies_indexed, 1);

        let hits = idx.search(
            &reader,
            &SearchRequest::global("body:UniqueMaildirToken_42"),
        )?;
        assert_eq!(hits.aids.len(), 1);
        assert_eq!(i64::from(hits.aids[0]), aid.get());

        // Persist (*) copies Maildir raw bytes into Pool::Persistent
        // without deleting or modifying the external Maildir file.
        w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)?;
        let pers_dir = dir.join("persistent");
        let cache_dir = dir.join("cache");
        let p_rep = crate::migrate_articles_pool(
            &w,
            &reader,
            &[aid],
            true,
            &pers_dir,
            &cache_dir,
        )?;
        assert_eq!(p_rep.migrated, 1);
        assert!(inbox_dir.join("cur").join(moved_name).exists());
        let art_p = reader
            .article_locs(&[aid])?
            .pop()
            .ok_or("missing persisted article")?;
        assert_eq!(art_p.state, 3);
        assert!(art_p.loc.is_some());

        // Unpersist (M-*) releases Pool::Persistent back to
        // state=Fetched, loc=None without creating a cache pack.
        let u_rep = crate::migrate_articles_pool(
            &w,
            &reader,
            &[aid],
            false,
            &pers_dir,
            &cache_dir,
        )?;
        assert_eq!(u_rep.migrated, 1);
        let art_u = reader
            .article_locs(&[aid])?
            .pop()
            .ok_or("missing unpersisted article")?;
        assert_eq!(art_u.state, 2);
        assert!(art_u.loc.is_none());
        assert!(reader.list_packs(Some(1), None)?.is_empty());

        // Expiry skips external Maildir completely.
        let exp_rep = crate::run_local_expiry(
            &w,
            &reader,
            &crate::ExpireConfig {
                groups: vec![gid],
                now: true,
                forget_headers: true,
                compact: false,
                cache_dir,
                agent: nnus_core::AgentConfig::default(),
                now_secs: Some(9_999_999_999),
                cancel: None,
            },
        )?;
        assert_eq!(exp_rep.groups, 0);
        assert_eq!(exp_rep.bodies_expired, 0);
        assert!(inbox_dir.join("cur").join(moved_name).exists());

        let ver = reader.verify()?;
        assert!(ver.ok, "verify errors: {:?}", ver.errors);

        w.shutdown()?;
        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
