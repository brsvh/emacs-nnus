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

//! Unit and concurrency regression tests for article move, copy,
//! delete, import, and pack write serialization.

use std::fs;
use std::sync::Arc;

use nnus_pack::Pool;

use crate::body::BodyResolver;

use nnus_core::{
    AgentCategoryConfig, AgentConfig, BodyStorage, NnusConfig,
};
use nnus_maildir::{MaildirFlags, MaildirSubdir, deliver_atomic};
use nnus_store::{
    MarkAction, MarkOp, StoreReader, StoreReaderPool, StoreWriter,
};

use super::*;
use crate::lifecycle::run_writable_mail_expiry;
use crate::maildir::{resolve_maildir_server, sync_maildir_server};
use crate::oplog::drain_pending_oplog;

#[tokio::test]
async fn maildir_writeback_archive_managed_and_expiry_work()
-> Result<(), SyncError> {
    let root = std::env::temp_dir()
        .join(format!("nnus-sync-xfer-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let md_root = root.join("maildir");
    let data_dir = root.join("data");
    let pers_dir = data_dir.join("persistent");
    let cache_dir = root.join("cache");
    fs::create_dir_all(&pers_dir)?;
    fs::create_dir_all(&cache_dir)?;

    let raw1 = concat!(
        "From: alice@example.org\r\n",
        "Message-ID: <m1@example.org>\r\n",
        "Date: Thu, 01 Jan 1970 00:10:00 +0000\r\n",
        "Subject: First\r\n\r\nBody one\r\n"
    );
    let raw2 = concat!(
        "From: bob@example.org\r\n",
        "Message-ID: <m2@example.org>\r\n",
        "Date: Thu, 01 Jan 1970 00:10:00 +0000\r\n",
        "Subject: Second\r\n\r\nBody two\r\n"
    );
    let base1 = "1700000001.M1P1.host,U=11,FMD5=abcdef01";
    let base2 = "1700000002.M2P1.host,U=12,FMD5=abcdef02";
    deliver_atomic(
        &md_root,
        MaildirSubdir::Cur,
        base1,
        &MaildirFlags::parse_str("a"),
        raw1.as_bytes(),
    )?;
    deliver_atomic(
        &md_root,
        MaildirSubdir::Cur,
        base2,
        &MaildirFlags::default(),
        raw2.as_bytes(),
    )?;

    let toml_src = format!(
        concat!(
            "[servers.home-mail]\n",
            "kind = \"maildir\"\n",
            "path = \"{}\"\n",
            "layout = \"nested\"\n",
            "read_only = false\n"
        ),
        md_root.display()
    );
    let cfg = NnusConfig::parse_toml(&toml_src)?;
    let runtime = Arc::new(NntpRuntime::new(cfg));
    let db = data_dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db)?;
    let reader_pool = StoreReaderPool::new(&db, 4);
    let ctx = TransferContext {
        runtime: Arc::clone(&runtime),
        writer: writer.clone(),
        reader_pool: reader_pool.clone(),
        data_dir: data_dir.clone(),
        persistent_dir: pers_dir.clone(),
        cache_dir: cache_dir.clone(),
    };

    let resolved =
        resolve_maildir_server(&runtime, "home-mail", None)?;
    let r = StoreReader::open(&db)?;
    sync_maildir_server(&writer, &r, &resolved, None, false)?;
    let inbox_gid = r
        .resolve_group_on_server("INBOX", Some("home-mail"))?
        .ok_or_else(|| {
            SyncError::InvalidArg("missing INBOX".to_owned())
        })?;
    let aid1 = Aid::new(
        r.lookup_by_mid("<m1@example.org>")?
            .ok_or_else(|| {
                SyncError::InvalidArg("missing m1".to_owned())
            })?
            .aid,
    );
    let aid2 = Aid::new(
        r.lookup_by_mid("<m2@example.org>")?
            .ok_or_else(|| {
                SyncError::InvalidArg("missing m2".to_owned())
            })?
            .aid,
    );

    // 1. Mark m1 read + ticked -> drains sync_oplog preserving
    // `,U=11,FMD5=abcdef01` and custom lowercase `a`.
    let aid1_u32 = u32::try_from(aid1.get()).unwrap_or(0);
    writer.apply_mark_batch(
        inbox_gid,
        vec![aid1_u32],
        MarkAction::Read,
    )?;
    let drained = drain_pending_oplog(
        &runtime,
        &writer,
        &reader_pool,
        Some(inbox_gid),
    )
    .await?;
    assert_eq!(drained.rows_completed, 1);
    assert!(
        md_root.join("cur").join(format!("{base1}:2,Sa")).is_file()
    );

    // Next Maildir scan fast-skips cleanly with zero echo.
    let rescan =
        sync_maildir_server(&writer, &r, &resolved, None, false)?;
    assert_eq!(rescan.groups_skipped, 1);

    // 2. Cross-backend archive move:
    // Maildir -> local:archive.2026 (.nnpk).
    let moved = execute_article_move(
        &ctx,
        inbox_gid,
        &[aid1],
        "local:archive.2026",
    )
    .await?;
    assert_eq!(moved.count, 1);
    let mut resolver = BodyResolver::new();
    let archived_raw = resolver
        .read_raw_for_aid(&r, aid1, None)?
        .unwrap_or_default();
    assert_eq!(archived_raw, raw1.as_bytes());
    // Source Maildir oplog marks original `:2,STa` (trash-flag).
    let d2 = drain_pending_oplog(
        &runtime,
        &writer,
        &reader_pool,
        Some(inbox_gid),
    )
    .await?;
    assert_eq!(d2.rows_completed, 1);
    assert!(
        md_root.join("cur").join(format!("{base1}:2,STa")).is_file()
    );
    // `G x` expunges trashed file.
    let exp = expunge_writable_group(&ctx, inbox_gid).await?;
    assert_eq!(exp.expunged, 1);

    // 3. Writable mail E-expiry archives m2 to managed Maildir
    // when general.body_storage = Maildir.
    let mut cfg2 = runtime.config();
    cfg2.general.body_storage = BodyStorage::Maildir;
    runtime.replace_config(cfg2);
    let pairs =
        r.group_article_artnums_for_aids(inbox_gid, &[aid2])?;
    writer.apply_marks(
        inbox_gid,
        vec![pairs[0].1],
        MarkOp::Expirable,
    )?;
    let mut agent = AgentConfig::default();
    agent.categories.insert(
        "default".to_owned(),
        AgentCategoryConfig {
            mail_expiry_action: nnus_core::MailExpiryAction::Move,
            mail_expiry_group: Some(
                "local:managed-archive".to_owned(),
            ),
            expirable_wait_days: 0,
            ..AgentCategoryConfig::default()
        },
    );
    let mrep = run_writable_mail_expiry(
        &ctx,
        &agent,
        &[inbox_gid],
        true,
        None,
    )
    .await?;
    assert_eq!(mrep.mail_archived, 1);
    let managed_gid = r
        .resolve_group_on_server("managed-archive", Some("local"))?
        .ok_or_else(|| {
            SyncError::InvalidArg("missing managed".to_owned())
        })?;
    assert_eq!(r.group_article_count(managed_gid)?, 1);
    let mut resolver2 = BodyResolver::new();
    assert_eq!(
        resolver2.read_raw_for_aid(&r, aid2, None)?,
        Some(raw2.as_bytes().to_vec())
    );

    // 4. Writable group lifecycle: create, rename, delete guard.
    let created =
        create_writable_group(&ctx, "home-mail", "Work/Temp", None)
            .await?;
    let renamed =
        rename_writable_group(&ctx, created.group_id, "Work/Old")
            .await?;
    assert_eq!(renamed.old_name, "Work/Temp");
    let deleted =
        delete_writable_group(&ctx, created.group_id, false).await?;
    assert_eq!(deleted.group_id, created.group_id);

    // Non-empty delete without force fails with GroupNotEmpty.
    let err = delete_writable_group(&ctx, managed_gid, false).await;
    assert!(matches!(err, Err(SyncError::GroupNotEmpty(_))));

    writer.shutdown()?;
    let _ = fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn concurrent_persistent_moves_never_corrupt_open_pack()
-> Result<(), SyncError> {
    let root = std::env::temp_dir()
        .join(format!("nnus-sync-conc-pack-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let md_root = root.join("maildir");
    let data_dir = root.join("data");
    let pers_dir = data_dir.join("persistent");
    let cache_dir = root.join("cache");
    fs::create_dir_all(&pers_dir)?;
    fs::create_dir_all(&cache_dir)?;

    let mut expected_bodies = Vec::new();
    for i in 0..16usize {
        let pad = "x".repeat(256 + i * 37);
        let body = format!(
            concat!(
                "From: user{i}@example.org\r\n",
                "Message-ID: <conc-{i}@example.org>\r\n",
                "Date: Thu, 01 Jan 2026 00:10:00 +0000\r\n",
                "Subject: Conc {i}\r\n\r\n",
                "UniqueConcurrentPayload-{i}-{pad}\r\n"
            ),
            i = i,
            pad = pad
        );
        deliver_atomic(
            &md_root,
            MaildirSubdir::Cur,
            &format!("17000001{i:02}.M{i}P1.host,U={}", i + 1),
            &MaildirFlags::default(),
            body.as_bytes(),
        )?;
        expected_bodies.push(body);
    }

    let toml_src = format!(
        concat!(
            "[servers.conc-md]\n",
            "kind = \"maildir\"\n",
            "path = \"{}\"\n",
            "layout = \"nested\"\n",
            "read_only = false\n"
        ),
        md_root.display()
    );
    let cfg = NnusConfig::parse_toml(&toml_src)?;
    let runtime = Arc::new(NntpRuntime::new(cfg));
    let db = data_dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db)?;
    let reader_pool = StoreReaderPool::new(&db, 8);
    let ctx = TransferContext {
        runtime: Arc::clone(&runtime),
        writer: writer.clone(),
        reader_pool: reader_pool.clone(),
        data_dir: data_dir.clone(),
        persistent_dir: pers_dir.clone(),
        cache_dir: cache_dir.clone(),
    };

    let resolved = resolve_maildir_server(&runtime, "conc-md", None)?;
    let r = StoreReader::open(&db)?;
    sync_maildir_server(&writer, &r, &resolved, None, false)?;
    let inbox_gid = r
        .resolve_group_on_server("INBOX", Some("conc-md"))?
        .ok_or_else(|| {
            SyncError::InvalidArg("missing INBOX".to_owned())
        })?;
    let mut aids = Vec::new();
    for i in 0..16usize {
        let aid = r
            .lookup_by_mid(&format!("<conc-{i}@example.org>"))?
            .ok_or_else(|| {
                SyncError::InvalidArg("missing mid".to_owned())
            })?
            .aid;
        aids.push(Aid::new(aid));
    }

    // Launch 8 concurrent moves into the same Pool::Persistent
    // packfile simultaneously.
    let mut set = tokio::task::JoinSet::new();
    for chunk in aids.chunks(2) {
        let c = ctx.clone();
        let batch = chunk.to_vec();
        set.spawn(async move {
            execute_article_move(
                &c,
                inbox_gid,
                &batch,
                "local:concurrent-archive",
            )
            .await
        });
    }
    while let Some(joined) = set.join_next().await {
        let rep =
            joined.map_err(|e| SyncError::Task(e.to_string()))??;
        assert_eq!(rep.count, 2);
    }

    // Every persistent `.nnpk` must pass fsck and every moved
    // article must decode its exact original payload.
    let packs = r.list_packs(Some(Pool::Persistent as i64), None)?;
    assert!(!packs.is_empty());
    for pk in &packs {
        let rep = nnus_pack::fsck_pack(
            &pk.path,
            None,
            nnus_pack::FsckOptions { repair_open: false },
        )?;
        assert!(
            rep.ok,
            "pack {:?} corrupted: {:?}",
            pk.path, rep.detail
        );
    }

    let mut resolver = BodyResolver::new();
    for (i, aid) in aids.iter().enumerate() {
        let got = resolver
            .read_raw_for_aid(&r, *aid, None)?
            .unwrap_or_default();
        assert_eq!(got, expected_bodies[i].as_bytes());
    }

    writer.shutdown()?;
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
