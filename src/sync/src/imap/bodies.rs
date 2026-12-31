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

//! On-demand single-article and batch IMAP `BODY.PEEK[]` downloads
//! into `.nnpk` `Pool::Cache` without ever modifying server `\Seen`.

use std::collections::HashMap;
use std::path::Path;
use std::time::Instant;

use nnus_core::{Aid, GroupId};
use nnus_imap::{ExamineOptions, ImapConn, ImapPool};
use nnus_nntp::VerbAudit as NntpVerbAudit;
use nnus_store::{
    ArticleState, FetchedBodyUpdate, StoreReaderPool, StoreWriter,
    XFLAG_FORGOTTEN,
};
use xxhash_rust::xxh3::xxh3_128;

use super::ResolvedImapServer;
use crate::SyncError;
use crate::nntp::{
    ArticleDownload, BodyFetchReport, CachePackRoller,
};

/// Maximum UIDs fetched per `UID FETCH ... BODY.PEEK[]` batch.
const BODY_FETCH_CHUNK: usize = 100;

/// Download one uncached IMAP article body via `EXAMINE` +
/// `UID FETCH <uid> (BODY.PEEK[])` without holding [`StoreWriter`]
/// or packfile locks across network I/O.
///
/// The returned [`ArticleDownload`] plugs directly into
/// [`crate::persist_downloaded_article`].
///
/// # Cancellation
///
/// Cancel-safe: dropping the future discards the in-flight socket.
///
/// # Errors
///
/// Returns [`SyncError`] on network, protocol, or store failure.
pub async fn download_imap_article(
    readers: &StoreReaderPool,
    aid: Aid,
    resolved: &ResolvedImapServer,
    pool: Option<&ImapPool>,
    mailbox: &str,
    uid: u32,
) -> Result<ArticleDownload, SyncError> {
    let rp = readers.clone();
    let rec_opt = tokio::task::spawn_blocking(move || {
        rp.with_reader(|r| r.article_record(aid))
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;
    let Some(rec) = rec_opt else {
        return Ok(ArticleDownload::NotFound);
    };
    if rec.loc.is_some() {
        return Ok(ArticleDownload::AlreadyCached);
    }

    let mb = mailbox.to_owned();
    let bodies = if let Some(p) = pool {
        p.with_retry(move |conn| {
            let mb_ref = mb.clone();
            Box::pin(async move {
                let _ = conn
                    .examine(&mb_ref, &ExamineOptions::default())
                    .await?;
                conn.uid_fetch_bodies(&[uid]).await
            })
        })
        .await?
    } else {
        let mut conn = ImapConn::connect_readonly_configured(
            resolved.connect.clone(),
            resolved.auth.clone(),
        )
        .await?;
        let _ = conn.examine(&mb, &ExamineOptions::default()).await?;
        let res = conn.uid_fetch_bodies(&[uid]).await?;
        let _ = conn.logout().await;
        res
    };

    let Some(fetched) = bodies.into_iter().next() else {
        return Ok(ArticleDownload::RemoteAbsent);
    };

    let needs_header_upgrade = rec.state
        == ArticleState::Sparse.as_i64()
        || (rec.xflags & XFLAG_FORGOTTEN) != 0;

    Ok(ArticleDownload::Downloaded {
        mid: rec.mid,
        raw: fetched.raw,
        needs_header_upgrade,
    })
}

/// Target mailbox, article set, and cache directory for
/// [`fetch_imap_bodies`].
#[derive(Debug)]
pub struct ImapBodyFetchRequest<'a> {
    /// Target mailbox group identifier (`group_info.id`).
    pub group_id: GroupId,
    /// Remote IMAP mailbox name (`EXAMINE`).
    pub mailbox: &'a str,
    /// Candidate article identifiers to download when uncached.
    pub aids: &'a [Aid],
    /// Local `.nnpk` cache pack directory.
    pub cache_dir: &'a Path,
}

/// Batch-download uncached IMAP bodies for `req.aids` inside
/// `req.group_id` via `BODY.PEEK[]`, flushing compressed frames
/// into `.nnpk` `Pool::Cache` with `fdatasync` before committing
/// `loc` and `body_h` into SQLite.
///
/// # Cancellation
///
/// Dropping the future between chunks poisons and discards any active
/// pooled IMAP socket; previously flushed chunks remain safely
/// committed in SQLite.
///
/// # Errors
///
/// Returns [`SyncError`] on network, packfile, or store failure.
pub async fn fetch_imap_bodies(
    writer: &StoreWriter,
    readers: &StoreReaderPool,
    resolved: &ResolvedImapServer,
    pool: Option<&ImapPool>,
    req: &ImapBodyFetchRequest<'_>,
) -> Result<BodyFetchReport, SyncError> {
    let group_id = req.group_id;
    let mailbox = req.mailbox;
    let aids = req.aids;
    let cache_dir = req.cache_dir;
    let started = Instant::now();
    let rp = readers.clone();
    let aids_owned = aids.to_vec();
    let pending: Vec<(Aid, u32)> =
        tokio::task::spawn_blocking(move || {
            rp.with_reader(|r| {
                r.imap_pending_body_uids(group_id, &aids_owned)
            })
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

    let planned = pending.len();
    if planned == 0 {
        return Ok(BodyFetchReport {
            group: mailbox.to_owned(),
            planned: 0,
            fetched: 0,
            missing: 0,
            raw_bytes: 0,
            comp_bytes: 0,
            packs_written: 0,
            secs: started.elapsed().as_secs_f64(),
            articles_per_sec: 0.0,
            audit: NntpVerbAudit::default(),
        });
    }

    let uid_to_aid: HashMap<u32, Aid> =
        pending.iter().map(|&(aid, uid)| (uid, aid)).collect();
    let all_uids: Vec<u32> =
        pending.iter().map(|&(_, uid)| uid).collect();

    let mb = mailbox.to_owned();
    let (downloaded, audit_verbs) = if let Some(p) = pool {
        p.with_retry(move |conn| {
            let mb_ref = mb.clone();
            let uids_ref = all_uids.clone();
            Box::pin(async move {
                let _ = conn
                    .examine(&mb_ref, &ExamineOptions::default())
                    .await?;
                let mut all = Vec::with_capacity(uids_ref.len());
                for chunk in uids_ref.chunks(BODY_FETCH_CHUNK) {
                    let mut part =
                        conn.uid_fetch_bodies(chunk).await?;
                    all.append(&mut part);
                }
                Ok((all, conn.audit().verbs().to_vec()))
            })
        })
        .await?
    } else {
        let mut conn = ImapConn::connect_readonly_configured(
            resolved.connect.clone(),
            resolved.auth.clone(),
        )
        .await?;
        let _ = conn.examine(&mb, &ExamineOptions::default()).await?;
        let mut all = Vec::with_capacity(all_uids.len());
        for chunk in all_uids.chunks(BODY_FETCH_CHUNK) {
            let mut part = conn.uid_fetch_bodies(chunk).await?;
            all.append(&mut part);
        }
        let verbs = conn.audit().verbs().to_vec();
        let _ = conn.logout().await;
        (all, verbs)
    };

    let w = writer.clone();
    let cdir = cache_dir.to_path_buf();
    let (fetched, raw_bytes, comp_bytes, packs_written) =
        tokio::task::spawn_blocking(move || {
            let mut roller = CachePackRoller::open(&w, &cdir, None)?;
            let mut updates = Vec::with_capacity(downloaded.len());
            let mut total_raw = 0u64;
            let mut total_comp = 0u64;

            for item in downloaded {
                let Some(&aid) = uid_to_aid.get(&item.uid) else {
                    continue;
                };
                let rec = roller.append(&w, aid, &item.raw)?;
                let body_h = xxh3_128(&item.raw).to_le_bytes();
                let mime_class = Some(i64::from(
                    nnus_mime::classify_raw(&item.raw).bits(),
                ));
                total_raw += item.raw.len() as u64;
                total_comp += u64::from(rec.comp_len);
                updates.push(FetchedBodyUpdate {
                    aid,
                    loc: rec.loc,
                    body_h,
                    bytes: item.raw.len() as i64,
                    mime_class,
                    extra: None,
                });
                if roller.needs_roll() {
                    let meta = roller.seal_active()?;
                    let batch = std::mem::take(&mut updates);
                    w.record_fetched_bodies(batch, meta)?;
                }
            }

            let count = updates.len();
            if !updates.is_empty() {
                let meta = roller.sync_current()?;
                w.record_fetched_bodies(updates, meta)?;
            }
            Ok::<_, SyncError>((
                count,
                total_raw,
                total_comp,
                roller.packs_created(),
            ))
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

    let mut audit = NntpVerbAudit::default();
    for v in audit_verbs {
        audit.record(&v);
    }
    let secs = started.elapsed().as_secs_f64();
    let rate = if secs > 0.0 {
        fetched as f64 / secs
    } else {
        0.0
    };
    Ok(BodyFetchReport {
        group: mailbox.to_owned(),
        planned,
        fetched,
        missing: planned.saturating_sub(fetched),
        raw_bytes,
        comp_bytes,
        packs_written,
        secs,
        articles_per_sec: rate,
        audit,
    })
}
