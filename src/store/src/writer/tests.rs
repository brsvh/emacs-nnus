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

use std::fs::{self, OpenOptions};
use std::io::Write;

use nnus_core::{Aid, Epoch, GroupId, PackId, PackLoc, ServerId};
use nnus_pack::{PackDict, PackWriter, Pool, RecordKind};
use roaring::RoaringBitmap;

use super::*;
use crate::recovery::{
    load_group_mark_bitmap, load_sync_range_bitmap,
};
use crate::{
    ArticleMark, ArticleState, GlobalMarkKind, GroupSortKey,
    LEVEL_DEFAULT_SUBSCRIBED, LEVEL_DEFAULT_UNSUBSCRIBED,
    LEVEL_KILLED, LEVEL_ZOMBIE, MarkAction, MarkOp, StoreReader,
    SyncRange, XFLAG_FORGOTTEN, XFLAG_REMOTE_ABSENT, mid_hash,
    normalize_subject, serialize_bitmap, subj_hash,
};

#[test]
fn cloned_store_writer_handles_share_single_writer_thread()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-writer-clone-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w1 = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let w2 = w1.clone();
    let sid = w1
        .ensure_server("nntp", "srv", "{}")
        .map_err(|e| e.to_string())?;
    drop(w1);
    let gid = w2
        .ensure_group(sid, "comp.test", 0)
        .map_err(|e| e.to_string())?;
    assert!(gid.get() > 0);
    w2.shutdown().map_err(|e| e.to_string())?;

    let rdr = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = rdr.verify().map_err(|e| e.to_string())?;
    assert!(v.ok);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn nntp_xref_read_propagates_while_imap_stays_group_local()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-store-xref-prop-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;

    // 1. NNTP server: crossposted article across g.a and g.b.
    let nntp_acc = w
        .ensure_server("nntp", "nntp-local", "{}")
        .map_err(|e| e.to_string())?;
    let row_a = OverviewRow::from_fields(OverviewFields {
        group_name: "g.a",
        num: 10,
        subject: "Cross".to_owned(),
        author: "Alice".to_owned(),
        date_raw: "",
        mid_raw: "<cross@nntp>",
        refs_raw: "bad-ref-token",
        bytes: Some(100),
        lines: Some(5),
    })
    .ok_or_else(|| "row_a".to_owned())?;
    let row_b = OverviewRow::from_fields(OverviewFields {
        group_name: "g.b",
        num: 20,
        subject: "Cross".to_owned(),
        author: "Alice".to_owned(),
        date_raw: "",
        mid_raw: "<cross@nntp>",
        refs_raw: "",
        bytes: Some(100),
        lines: Some(5),
    })
    .ok_or_else(|| "row_b".to_owned())?;
    let _ = w
        .import_overviews(nntp_acc, vec![row_a, row_b])
        .map_err(|e| e.to_string())?;

    // index_queue(op=1) must be enqueued on overview import.
    let iq_count: i64 = w
        .with_write_tx(|tx| {
            Ok(tx.query_row(
                "SELECT count(*) FROM index_queue WHERE op = 1",
                [],
                |r| r.get(0),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert!(iq_count >= 1);

    let fa = w
        .ensure_group(nntp_acc, "g.a", 0)
        .map_err(|e| e.to_string())?;
    let fb = w
        .ensure_group(nntp_acc, "g.b", 0)
        .map_err(|e| e.to_string())?;

    // Marking read in g.a must propagate to g.b and set ReadAll.
    let _ = w
        .apply_marks(fa, vec![10], MarkOp::Read)
        .map_err(|e| e.to_string())?;
    let gm = w.global_marks().map_err(|e| e.to_string())?;
    assert_eq!(gm.bitmap(GlobalMarkKind::ReadAll).len(), 1);

    // 2. IMAP server: same aid in INBOX and Archive stays local.
    let imap_acc = w
        .ensure_server("imap", "imap-main", "{}")
        .map_err(|e| e.to_string())?;
    let fin = w
        .ensure_group(imap_acc, "INBOX", 1)
        .map_err(|e| e.to_string())?;
    let far = w
        .ensure_group(imap_acc, "Archive", 1)
        .map_err(|e| e.to_string())?;
    let aid_im = w
        .insert_message_with_hash(
            mid_hash("m@imap"),
            "m@imap",
            Some("Mail"),
            Some("Bob"),
            Some(1_766_700_000),
            1,
        )
        .map_err(|e| e.to_string())?;
    w.add_group_article(fin, Epoch::new(0), 1, aid_im, 0)
        .map_err(|e| e.to_string())?;
    w.add_group_article(far, Epoch::new(0), 2, aid_im, 0)
        .map_err(|e| e.to_string())?;
    let _ = w
        .apply_marks(fin, vec![1], MarkOp::Read)
        .map_err(|e| e.to_string())?;
    // Archive copy stays unread -> ReadAll must NOT have aid_im.
    let gm2 = w.global_marks().map_err(|e| e.to_string())?;
    assert!(
        !gm2.bitmap(GlobalMarkKind::ReadAll)
            .contains(aid_im.get() as u32)
    );

    // 3. mark_group_ranges writes to sync_range independently of
    //    user article marks (ArticleMark vs SyncRange split).
    w.mark_group_ranges(fa, SyncRange::OvSynced, vec![(1, 5)])
        .map_err(|e| e.to_string())?;

    // 4. add_group_article ON CONFLICT updates displaced old_aid.
    let aid_old = w
        .insert_message_with_hash(
            mid_hash("old@imap"),
            "old@imap",
            Some("Old"),
            Some("Bob"),
            Some(1_766_700_001),
            1,
        )
        .map_err(|e| e.to_string())?;
    let aid_new = w
        .insert_message_with_hash(
            mid_hash("new@imap"),
            "new@imap",
            Some("New"),
            Some("Bob"),
            Some(1_766_700_002),
            1,
        )
        .map_err(|e| e.to_string())?;
    w.add_group_article(fin, Epoch::new(0), 99, aid_old, 1)
        .map_err(|e| e.to_string())?;
    assert!(
        w.global_marks()
            .map_err(|e| e.to_string())?
            .bitmap(GlobalMarkKind::ReadAll)
            .contains(aid_old.get() as u32)
    );
    w.add_group_article(fin, Epoch::new(0), 99, aid_new, 0)
        .map_err(|e| e.to_string())?;
    assert!(
        !w.global_marks()
            .map_err(|e| e.to_string())?
            .bitmap(GlobalMarkKind::ReadAll)
            .contains(aid_old.get() as u32)
    );

    let fb_unread: i64 = w
        .with_write_tx(move |tx| {
            Ok(tx.query_row(
                "SELECT unread FROM group_info WHERE id = ?1",
                [fb.get()],
                |r| r.get(0),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(fb_unread, 0);

    w.shutdown().map_err(|e| e.to_string())?;

    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = r.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {v:?}");
    assert_eq!(v.unread_mismatches, 0);
    assert!(v.global_marks_exact);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn startup_recovery_repairs_dictionary_open_packfile()
-> Result<(), String> {
    let dir = std::env::temp_dir().join(format!(
        "nnus-store-recovery-dict-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let samples: Vec<Vec<u8>> = (0..32)
        .map(|i| {
            format!("From: u{i}@ex\r\n\r\nbody sample {i}\r\n")
                .into_bytes()
        })
        .collect();
    let dict = PackDict::train(1, "cache", &samples, 16_384)
        .map_err(|e| e.to_string())?;
    let dict_path = dir.join("cache.zdict");
    fs::write(&dict_path, dict.bytes()).map_err(|e| e.to_string())?;

    let pack_path = dir.join("pack-00000001.nnpk");
    let pid = PackId::new(1).map_err(|e| e.to_string())?;
    let mut pw =
        PackWriter::create(&pack_path, Pool::Cache, pid, Some(&dict))
            .map_err(|e| e.to_string())?;
    let rec = pw
        .append(Aid::new(1), RecordKind::ArticleRaw, &samples[0])
        .map_err(|e| e.to_string())?;
    pw.sync().map_err(|e| e.to_string())?;
    let clean_len = pw.current_offset();
    drop(pw);

    // Append torn trailing garbage bytes.
    {
        let mut f = OpenOptions::new()
            .append(true)
            .open(&pack_path)
            .map_err(|e| e.to_string())?;
        f.write_all(&[0xDEu8; 19]).map_err(|e| e.to_string())?;
    }

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    w.ensure_zdict_row(
        1,
        "cache",
        &[1u8; 32],
        &dict_path.display().to_string(),
        32,
    )
    .map_err(|e| e.to_string())?;
    w.upsert_pack_meta(PackMetaUpdate {
        pack_id: pid,
        pool: Pool::Cache as i64,
        generation: 1,
        path: pack_path.display().to_string(),
        dict_id: 1,
        level: 3,
        state: 0,
        frames: 2,
        bytes: (clean_len + 19) as i64,
        live_frames: 2,
        live_bytes: i64::from(rec.comp_len),
        sealed: None,
    })
    .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    // Reopen triggers startup recovery with dictionary loaded.
    let w2 = StoreWriter::open_with_pack_repair(
        &db,
        Some(Arc::new(nnus_pack::PackFsckRepairer)),
    )
    .map_err(|e| e.to_string())?;
    let rep = w2.recovery_report();
    assert_eq!(rep.open_packs_checked, 1);
    assert_eq!(rep.open_packs_repaired, 1);
    let (frames, bytes, live_bytes): (i64, i64, i64) = w2
        .with_write_tx(|tx| {
            Ok(tx.query_row(
                concat!(
                    "SELECT frames, bytes, live_bytes ",
                    "FROM pack WHERE id = 1"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(frames, 1);
    assert_eq!(bytes, clean_len as i64);
    assert!(live_bytes <= bytes);
    w2.shutdown().map_err(|e| e.to_string())?;

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn startup_recovery_handles_fresh_open_pack_and_uncommitted_seal()
-> Result<(), String> {
    use nnus_pack::{
        PackDict, PackError, PackWriter, Pool, RecordKind,
    };

    let dir = std::env::temp_dir()
        .join(format!("nnus-recovery-fresh-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    // 1. PackWriter::create flushes 64-byte header immediately so
    //    crash before first sync never leaves a 0-byte file.
    let p1 = dir.join("pk-000001.nnpk");
    let pid1 = PackId::new(1).map_err(|e| e.to_string())?;
    let pw1 = PackWriter::create(&p1, Pool::Cache, pid1, None)
        .map_err(|e| e.to_string())?;
    assert_eq!(
        fs::metadata(&p1).map_err(|e| e.to_string())?.len(),
        64
    );
    // Simulate SIGKILL (drop without calling sync).
    drop(pw1);

    // 2. PackWriter rejects dict_id == 0.
    let bad_dict = PackDict::from_bytes(0, "bad", vec![1u8; 64]);
    let p_bad = dir.join("bad.nnpk");
    assert!(matches!(
        PackWriter::create(
            &p_bad,
            Pool::Cache,
            pid1,
            Some(&bad_dict)
        ),
        Err(PackError::InvalidDictId)
    ));

    // 3. Sealed on disk before SQLite state=1 commit reconciles.
    let p2 = dir.join("pk-000002.nnpk");
    let pid2 = PackId::new(2).map_err(|e| e.to_string())?;
    let mut pw2 = PackWriter::create(&p2, Pool::Cache, pid2, None)
        .map_err(|e| e.to_string())?;
    let _ = pw2
        .append(Aid::new(1), RecordKind::ArticleRaw, b"hello\r\n")
        .map_err(|e| e.to_string())?;
    let seal_rep = pw2.seal().map_err(|e| e.to_string())?;

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
        .map_err(|e| e.to_string())?;
    // register_zdict must reject sentinel zero hash and assign
    // positive IDs for real dictionaries.
    assert!(matches!(
        w.register_zdict("cache", [0u8; 32], "/tmp/d", 10),
        Err(StoreError::InvalidInput(_))
    ));
    let did = w
        .register_zdict("cache", [7u8; 32], "/tmp/d", 10)
        .map_err(|e| e.to_string())?;
    assert!(did >= 1);

    w.upsert_pack_meta(PackMetaUpdate {
        pack_id: pid1,
        pool: Pool::Cache as i64,
        generation: 1,
        path: p1.display().to_string(),
        dict_id: 0,
        level: 3,
        state: 0,
        frames: 0,
        bytes: 64,
        live_frames: 0,
        live_bytes: 0,
        sealed: None,
    })
    .map_err(|e| e.to_string())?;
    w.upsert_pack_meta(PackMetaUpdate {
        pack_id: pid2,
        pool: Pool::Cache as i64,
        generation: 1,
        path: p2.display().to_string(),
        dict_id: 0,
        level: 3,
        state: 0,
        frames: 1,
        bytes: seal_rep.file_size as i64,
        live_frames: 1,
        live_bytes: 100,
        sealed: None,
    })
    .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    let w2 = StoreWriter::open_with_pack_repair(
        &db,
        Some(Arc::new(nnus_pack::PackFsckRepairer)),
    )
    .map_err(|e| e.to_string())?;
    let st2: i64 = w2
        .with_write_tx(|tx| {
            Ok(tx.query_row(
                "SELECT state FROM pack WHERE id = 2",
                [],
                |r| r.get(0),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(
        st2, 1,
        "recovery must reconcile sealed pack to state=1"
    );
    w2.shutdown().map_err(|e| e.to_string())?;

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn epoch_rotation_isolates_marks_and_delete_cleans_keywords()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-epoch-marks-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = w
        .ensure_server("imap", "mail", "{}")
        .map_err(|e| e.to_string())?;
    let gid = w
        .ensure_group(acct, "INBOX", 0)
        .map_err(|e| e.to_string())?;
    let a1 = w
        .insert_message_with_hash(
            101,
            "m1@ex",
            Some("One"),
            Some("A"),
            Some(1000),
            1,
        )
        .map_err(|e| e.to_string())?;
    w.add_group_article(gid, Epoch::new(0), 1, a1, 0)
        .map_err(|e| e.to_string())?;
    w.with_write_tx(move |tx| {
        tx.execute(
            concat!(
                "INSERT INTO keyword(id, server, name) ",
                "VALUES (1, ?1, '$Important')"
            ),
            [acct.get()],
        )?;
        tx.execute(
            concat!(
                "INSERT INTO group_article_kw(",
                "grp, epoch, artnum, kw",
                ") VALUES (?1, 0, 1, 1)"
            ),
            [gid.get()],
        )?;
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    w.apply_marks(gid, vec![1], MarkOp::Read)
        .map_err(|e| e.to_string())?;
    assert!(
        w.global_marks()
            .map_err(|e| e.to_string())?
            .bitmap(GlobalMarkKind::ReadAll)
            .contains(a1.get() as u32)
    );

    let del_n = w
        .delete_group_articles(gid, Epoch::new(0), vec![1])
        .map_err(|e| e.to_string())?;
    assert_eq!(del_n, 1);
    let kw_left: i64 = w
        .with_write_tx(|tx| {
            Ok(tx.query_row(
                "SELECT COUNT(*) FROM group_article_kw",
                [],
                |r| r.get(0),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(kw_left, 0);

    w.rotate_group_epoch(gid, Epoch::new(1))
        .map_err(|e| e.to_string())?;
    let a2 = w
        .insert_message_with_hash(
            102,
            "m2@ex",
            Some("Two"),
            Some("B"),
            Some(2000),
            1,
        )
        .map_err(|e| e.to_string())?;
    w.add_group_article(gid, Epoch::new(1), 1, a2, 0)
        .map_err(|e| e.to_string())?;
    assert!(
        !w.global_marks()
            .map_err(|e| e.to_string())?
            .bitmap(GlobalMarkKind::ReadAll)
            .contains(a2.get() as u32),
        "old epoch Read mark leaked into new epoch"
    );
    let unread: i64 = w
        .with_write_tx(move |tx| {
            Ok(tx.query_row(
                "SELECT unread FROM group_info WHERE id = ?1",
                [gid.get()],
                |r| r.get(0),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(unread, 1);
    w.shutdown().map_err(|e| e.to_string())?;

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn startup_recovery_marks_zero_byte_pack_dead_and_reconciles()
-> Result<(), String> {
    use nnus_pack::{PackWriter, Pool, RecordKind};

    let dir = std::env::temp_dir()
        .join(format!("nnus-recovery-dead-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    // Pack 1: 0-byte unreferenced open file -> recovery must mark
    // dead (`PACK_STATE_DEAD`) and remove from disk.
    let p1 = dir.join("pk-000001.nnpk");
    fs::write(&p1, b"").map_err(|e| e.to_string())?;
    let pid1 = PackId::new(1).map_err(|e| e.to_string())?;

    // Pack 2: valid open pack with 2 synced frames whose
    // SQLite row was still at frames=0, bytes=64 before crash.
    let p2 = dir.join("pk-000002.nnpk");
    let pid2 = PackId::new(2).map_err(|e| e.to_string())?;
    let mut pw2 = PackWriter::create(&p2, Pool::Cache, pid2, None)
        .map_err(|e| e.to_string())?;
    let _ = pw2
        .append(Aid::new(1), RecordKind::ArticleRaw, b"a\r\n")
        .map_err(|e| e.to_string())?;
    let _ = pw2
        .append(Aid::new(2), RecordKind::ArticleRaw, b"b\r\n")
        .map_err(|e| e.to_string())?;
    pw2.sync().map_err(|e| e.to_string())?;
    let disk_len2 = pw2.current_offset() as i64;
    drop(pw2);

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
        .map_err(|e| e.to_string())?;
    w.upsert_pack_meta(PackMetaUpdate {
        pack_id: pid1,
        pool: Pool::Cache as i64,
        generation: 1,
        path: p1.display().to_string(),
        dict_id: 0,
        level: 3,
        state: 0,
        frames: 0,
        bytes: 0,
        live_frames: 0,
        live_bytes: 0,
        sealed: None,
    })
    .map_err(|e| e.to_string())?;
    w.upsert_pack_meta(PackMetaUpdate {
        pack_id: pid2,
        pool: Pool::Cache as i64,
        generation: 1,
        path: p2.display().to_string(),
        dict_id: 0,
        level: 3,
        state: 0,
        frames: 0,
        bytes: 64,
        live_frames: 0,
        live_bytes: 0,
        sealed: None,
    })
    .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    let w2 = StoreWriter::open_with_pack_repair(
        &db,
        Some(Arc::new(nnus_pack::PackFsckRepairer)),
    )
    .map_err(|e| e.to_string())?;
    assert!(!p1.exists(), "0-byte unreferenced pack not removed");
    let (st1, frames2, bytes2): (i64, i64, i64) = w2
        .with_write_tx(|tx| {
            let s1: i64 = tx.query_row(
                "SELECT state FROM pack WHERE id = 1",
                [],
                |r| r.get(0),
            )?;
            let (f2, b2): (i64, i64) = tx.query_row(
                "SELECT frames, bytes FROM pack WHERE id = 2",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((s1, f2, b2))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(st1, 3, "0-byte pack must be marked dead (3)");
    assert_eq!(frames2, 2, "synced frames not reconciled");
    assert_eq!(bytes2, disk_len2, "pack bytes not reconciled");
    w2.shutdown().map_err(|e| e.to_string())?;

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn group_article_displacement_clears_marks_and_enqueues_reindex()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-disp-idx-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = w
        .ensure_server("imap", "mail", "{}")
        .map_err(|e| e.to_string())?;
    let gid = w
        .ensure_group(acct, "INBOX", 0)
        .map_err(|e| e.to_string())?;
    let a_old = w
        .insert_message_with_hash(
            mid_hash("old@ex"),
            "old@ex",
            Some("Old"),
            Some("A"),
            Some(1000),
            1,
        )
        .map_err(|e| e.to_string())?;
    let a_new = w
        .insert_message_with_hash(
            mid_hash("new@ex"),
            "new@ex",
            Some("New"),
            Some("B"),
            Some(2000),
            1,
        )
        .map_err(|e| e.to_string())?;

    // Attach a_old as Read + Expirable + keyword at num=99.
    w.add_group_article(gid, Epoch::new(0), 99, a_old, 1)
        .map_err(|e| e.to_string())?;
    w.apply_marks(gid, vec![99], MarkOp::Expirable)
        .map_err(|e| e.to_string())?;
    w.with_write_tx(move |tx| {
        tx.execute(
            concat!(
                "INSERT INTO keyword(id, server, name) ",
                "VALUES (1, ?1, '$Star')"
            ),
            [acct.get()],
        )?;
        tx.execute(
            concat!(
                "INSERT INTO group_article_kw(",
                "grp, epoch, artnum, kw",
                ") VALUES (?1, 0, 99, 1)"
            ),
            [gid.get()],
        )?;
        tx.execute("DELETE FROM index_queue", [])?;
        Ok(())
    })
    .map_err(|e| e.to_string())?;

    // Displace num=99 with a_new (sflags=0, unread).
    w.add_group_article(gid, Epoch::new(0), 99, a_new, 0)
        .map_err(|e| e.to_string())?;

    let gm = w.global_marks().map_err(|e| e.to_string())?;
    assert!(
        !gm.bitmap(GlobalMarkKind::ReadAll)
            .contains(a_new.get() as u32),
        "displaced Read mark leaked onto a_new"
    );
    let (unread, kw_cnt, iq_cnt, exp_still_set): (
        i64,
        i64,
        i64,
        bool,
    ) = w
        .with_write_tx(move |tx| {
            let u: i64 = tx.query_row(
                "SELECT unread FROM group_info WHERE id = ?1",
                [gid.get()],
                |r| r.get(0),
            )?;
            let k: i64 = tx.query_row(
                "SELECT COUNT(*) FROM group_article_kw",
                [],
                |r| r.get(0),
            )?;
            let q: i64 = tx.query_row(
                "SELECT COUNT(*) FROM index_queue",
                [],
                |r| r.get(0),
            )?;
            let (_, _, exp_bm) = load_group_mark_bitmap(
                tx,
                gid.get(),
                ArticleMark::Expirable,
            )?;
            Ok((u, k, q, exp_bm.contains(99)))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(unread, 1);
    assert_eq!(kw_cnt, 0);
    assert!(!exp_still_set, "displaced Expirable mark leaked");
    assert!(iq_cnt >= 2, "expected index_queue for both aids");

    // Rotating epoch clears server/overview watermarks and
    // enqueues index_queue updates for deactivated rows.
    w.update_group_watermarks(
        gid,
        Some(1),
        Some(100),
        Some(100),
        Some(1),
        Some(100),
    )
    .map_err(|e| e.to_string())?;
    w.with_write_tx(|tx| {
        tx.execute("DELETE FROM index_queue", [])?;
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    w.rotate_group_epoch(gid, Epoch::new(1))
        .map_err(|e| e.to_string())?;
    let (srv_lo, srv_hi, srv_cnt, ov_low, ov_high, iq_rot): (
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        i64,
        i64,
    ) = w
        .with_write_tx(move |tx| {
            let (sl, sh, sc, ol, oh) = tx.query_row(
                concat!(
                    "SELECT active_low, active_high, ",
                    "active_count, ov_low, ov_high ",
                    "FROM group_info WHERE id = ?1"
                ),
                [gid.get()],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                    ))
                },
            )?;
            let iq: i64 = tx.query_row(
                "SELECT COUNT(*) FROM index_queue",
                [],
                |r| r.get(0),
            )?;
            Ok((sl, sh, sc, ol, oh, iq))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(srv_lo, None);
    assert_eq!(srv_hi, None);
    assert_eq!(srv_cnt, None);
    assert_eq!(ov_low, None);
    assert_eq!(ov_high, 0);
    assert!(iq_rot >= 1, "rotate_group_epoch missed index_queue");

    // Remap epoch clears server/overview watermarks and enqueues
    // index_queue for dropped/added group_articles.
    w.add_group_article(gid, Epoch::new(1), 5, a_old, 0)
        .map_err(|e| e.to_string())?;
    w.update_group_watermarks(
        gid,
        Some(5),
        Some(50),
        Some(46),
        Some(5),
        Some(50),
    )
    .map_err(|e| e.to_string())?;
    w.with_write_tx(|tx| {
        tx.execute("DELETE FROM index_queue", [])?;
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    let _ = w
        .remap_group_epoch(
            gid,
            Epoch::new(2),
            vec![(1, "<new@ex>".to_owned())],
        )
        .map_err(|e| e.to_string())?;
    let (r_sl, r_sh, r_sc, r_iq): (
        Option<i64>,
        Option<i64>,
        Option<i64>,
        i64,
    ) = w
        .with_write_tx(move |tx| {
            let (sl, sh, sc) = tx.query_row(
                concat!(
                    "SELECT active_low, active_high, ",
                    "active_count ",
                    "FROM group_info WHERE id = ?1"
                ),
                [gid.get()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let iq: i64 = tx.query_row(
                "SELECT COUNT(*) FROM index_queue",
                [],
                |r| r.get(0),
            )?;
            Ok((sl, sh, sc, iq))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(r_sl, None);
    assert_eq!(r_sh, None);
    assert_eq!(r_sc, None);
    assert_eq!(r_iq, 2, "remap missed dropped/added index_queue");

    w.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn forgotten_messages_skip_reindex_and_restore_on_reimport()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-forgotten-iq-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let row1 = OverviewRow::from_fields(OverviewFields {
        group_name: "g.one",
        num: 1,
        subject: "Original Subject".to_owned(),
        author: "Alice <a@ex>".to_owned(),
        date_raw: "Fri, 26 Dec 2026 07:00:00 +0000",
        mid_raw: "<fg@ex>",
        refs_raw: "",
        bytes: Some(100),
        lines: Some(5),
    })
    .ok_or_else(|| "bad overview row1".to_owned())?;
    let _ = w
        .import_overviews(acct, vec![row1])
        .map_err(|e| e.to_string())?;

    // Transition message to Forgotten (xflags |= 4, NULL headers)
    // and drain index_queue.
    let gid1: GroupId = w
        .with_write_tx(|tx| {
            tx.execute(
                concat!(
                    "UPDATE article SET xflags = xflags | 4, ",
                    "subject = NULL, author = NULL, refs = NULL ",
                    "WHERE mid = 'fg@ex'"
                ),
                [],
            )?;
            tx.execute("DELETE FROM index_queue", [])?;
            let id: i64 = tx.query_row(
                "SELECT id FROM group_info WHERE name = 'g.one'",
                [],
                |r| r.get(0),
            )?;
            Ok(GroupId::new(id))
        })
        .map_err(|e| e.to_string())?;

    // Epoch rotation touching a forgotten row must NOT enqueue
    // `index_queue(op = 1)` with NULL headers.
    w.rotate_group_epoch(gid1, Epoch::new(1))
        .map_err(|e| e.to_string())?;
    let iq_after_rot: i64 = w
        .with_write_tx(|tx| {
            Ok(tx.query_row(
                "SELECT COUNT(*) FROM index_queue",
                [],
                |r| r.get(0),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(
        iq_after_rot, 0,
        "forgotten row with NULL headers leaked into index_queue"
    );

    // Crossposted overview re-import restores headers, clears
    // xflags.forgotten, and enqueues exactly one op=1 entry.
    let row2 = OverviewRow::from_fields(OverviewFields {
        group_name: "g.two",
        num: 7,
        subject: "Restored Subject".to_owned(),
        author: "Alice <a@ex>".to_owned(),
        date_raw: "Fri, 26 Dec 2026 07:00:00 +0000",
        mid_raw: "<fg@ex>",
        refs_raw: "",
        bytes: Some(100),
        lines: Some(5),
    })
    .ok_or_else(|| "bad overview row2".to_owned())?;
    let _ = w
        .import_overviews(acct, vec![row2])
        .map_err(|e| e.to_string())?;
    let (xflags, subj, iq_after_reimport): (
        i64,
        Option<String>,
        i64,
    ) = w
        .with_write_tx(move |tx| {
            let (xf, sj): (i64, Option<String>) = tx.query_row(
                concat!(
                    "SELECT xflags, subject FROM article ",
                    "WHERE mid = 'fg@ex'"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let iq: i64 = tx.query_row(
                "SELECT COUNT(*) FROM index_queue WHERE op = 1",
                [],
                |r| r.get(0),
            )?;
            Ok((xf, sj, iq))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(xflags & (1 << 2), 0);
    assert_eq!(subj.as_deref(), Some("Restored Subject"));
    assert_eq!(iq_after_reimport, 1);

    w.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn import_overviews_crosspost_forgotten_clears_read_all()
-> Result<(), String> {
    let dir = std::env::temp_dir().join(format!(
        "nnus-forgotten-crosspost-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let row1 = OverviewRow::from_fields(OverviewFields {
        group_name: "g.one",
        num: 1,
        subject: "Original Subject".to_owned(),
        author: "Alice <a@ex>".to_owned(),
        date_raw: "Fri, 26 Dec 2026 07:00:00 +0000",
        mid_raw: "<fg-read@ex>",
        refs_raw: "",
        bytes: Some(100),
        lines: Some(5),
    })
    .ok_or_else(|| "bad overview row1".to_owned())?;
    let _ = w
        .import_overviews(acct, vec![row1])
        .map_err(|e| e.to_string())?;

    let (gid1, aid): (GroupId, Aid) = w
        .with_write_tx(|tx| {
            let gid: i64 = tx.query_row(
                "SELECT id FROM group_info WHERE name = 'g.one'",
                [],
                |r| r.get(0),
            )?;
            let id: i64 = tx.query_row(
                "SELECT id FROM article WHERE mid = 'fg-read@ex'",
                [],
                |r| r.get(0),
            )?;
            Ok((GroupId::new(gid), Aid::new(id)))
        })
        .map_err(|e| e.to_string())?;

    // Mark read in g.one -> ReadAll must contain aid.
    let _ = w
        .apply_marks(gid1, vec![1], MarkOp::Read)
        .map_err(|e| e.to_string())?;
    assert!(
        w.global_marks()
            .map_err(|e| e.to_string())?
            .bitmap(GlobalMarkKind::ReadAll)
            .contains(aid.get() as u32)
    );

    // Transition message to Forgotten (state=1, xflags |= 4).
    w.with_write_tx(move |tx| {
        tx.execute(
            concat!(
                "UPDATE article SET xflags = xflags | 4, ",
                "subject = NULL, author = NULL, refs = NULL ",
                "WHERE id = ?1"
            ),
            [aid.get()],
        )?;
        tx.execute("DELETE FROM index_queue", [])?;
        Ok(())
    })
    .map_err(|e| e.to_string())?;

    // Crosspost an unread copy into g.two: must restore headers,
    // write index_queue(op=1), and clear global_marks[ReadAll].
    let row2 = OverviewRow::from_fields(OverviewFields {
        group_name: "g.two",
        num: 7,
        subject: "Restored Crosspost".to_owned(),
        author: "Alice <a@ex>".to_owned(),
        date_raw: "Fri, 26 Dec 2026 07:00:00 +0000",
        mid_raw: "<fg-read@ex>",
        refs_raw: "",
        bytes: Some(100),
        lines: Some(5),
    })
    .ok_or_else(|| "bad overview row2".to_owned())?;
    let _ = w
        .import_overviews(acct, vec![row2])
        .map_err(|e| e.to_string())?;

    assert!(
        !w.global_marks()
            .map_err(|e| e.to_string())?
            .bitmap(GlobalMarkKind::ReadAll)
            .contains(aid.get() as u32),
        "ReadAll must clear after unread crosspost"
    );
    let (xflags, subj, iq_ops): (i64, Option<String>, Vec<i64>) = w
        .with_write_tx(move |tx| {
            let (xf, sj): (i64, Option<String>) = tx.query_row(
                concat!(
                    "SELECT xflags, subject FROM article ",
                    "WHERE id = ?1"
                ),
                [aid.get()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let mut stmt = tx.prepare(concat!(
                "SELECT op FROM index_queue ",
                "WHERE aid = ?1 ORDER BY seq"
            ))?;
            let ops: Vec<i64> = stmt
                .query_map([aid.get()], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            Ok((xf, sj, ops))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(xflags & (1 << 2), 0);
    assert_eq!(subj.as_deref(), Some("Restored Crosspost"));
    assert_eq!(iq_ops, vec![1]);

    w.shutdown().map_err(|e| e.to_string())?;
    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = r.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {:?}", v.errors);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn import_overviews_sparse_upgrade_enqueues_and_keeps_unread()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-sparse-iq-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let created = w
        .ensure_sparse(vec!["ph-upg@ex".to_owned()])
        .map_err(|e| e.to_string())?;
    assert_eq!(created, 1);

    let aid: Aid = w
        .with_write_tx(|tx| {
            tx.execute(
                concat!(
                    "UPDATE article SET xflags = xflags | 1 ",
                    "WHERE mid = 'ph-upg@ex'"
                ),
                [],
            )?;
            let id: i64 = tx.query_row(
                "SELECT id FROM article WHERE mid = 'ph-upg@ex'",
                [],
                |r| r.get(0),
            )?;
            Ok(Aid::new(id))
        })
        .map_err(|e| e.to_string())?;

    let row = OverviewRow::from_fields(OverviewFields {
        group_name: "g.one",
        num: 3,
        subject: "Referred Sparse".to_owned(),
        author: "Bob <b@ex>".to_owned(),
        date_raw: "Fri, 26 Dec 2026 07:05:00 +0000",
        mid_raw: "<ph-upg@ex>",
        refs_raw: "",
        bytes: Some(120),
        lines: Some(6),
    })
    .ok_or_else(|| "bad overview row".to_owned())?;
    let _ = w
        .import_overviews(acct, vec![row])
        .map_err(|e| e.to_string())?;

    assert!(
        !w.global_marks()
            .map_err(|e| e.to_string())?
            .bitmap(GlobalMarkKind::ReadAll)
            .contains(aid.get() as u32),
        "upgraded unread sparse must not be in ReadAll"
    );
    let (state, xflags, subj, author, iq_ops): (
        i64,
        i64,
        Option<String>,
        Option<String>,
        Vec<i64>,
    ) = w
        .with_write_tx(move |tx| {
            let row: (i64, i64, Option<String>, Option<String>) = tx
                .query_row(
                    concat!(
                        "SELECT state, xflags, subject, author ",
                        "FROM article WHERE id = ?1"
                    ),
                    [aid.get()],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                        ))
                    },
                )?;
            let mut stmt = tx.prepare(concat!(
                "SELECT op FROM index_queue ",
                "WHERE aid = ?1 ORDER BY seq"
            ))?;
            let ops: Vec<i64> = stmt
                .query_map([aid.get()], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            Ok((row.0, row.1, row.2, row.3, ops))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(state, 1);
    assert_eq!(xflags & XFLAG_REMOTE_ABSENT, 0);
    assert_eq!(subj.as_deref(), Some("Referred Sparse"));
    assert_eq!(author.as_deref(), Some("Bob <b@ex>"));
    assert_eq!(iq_ops, vec![1]);

    w.shutdown().map_err(|e| e.to_string())?;
    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = r.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {:?}", v.errors);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn forgotten_excluded_from_batch_fetch_and_included_in_refer()
-> Result<(), String> {
    use crate::reader::FetchSelector;

    let dir = std::env::temp_dir()
        .join(format!("nnus-forgotten-fetch-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let r1 = OverviewRow::from_fields(OverviewFields {
        group_name: "g.one",
        num: 1,
        subject: "Forgotten Subject".to_owned(),
        author: "Alice <a@ex>".to_owned(),
        date_raw: "Fri, 26 Dec 2026 07:00:00 +0000",
        mid_raw: "<fg-body@ex>",
        refs_raw: "",
        bytes: Some(100),
        lines: Some(5),
    })
    .ok_or_else(|| "bad row 1".to_owned())?;
    let r2 = OverviewRow::from_fields(OverviewFields {
        group_name: "g.one",
        num: 2,
        subject: "Normal Subject".to_owned(),
        author: "Bob <b@ex>".to_owned(),
        date_raw: "Fri, 26 Dec 2026 07:01:00 +0000",
        mid_raw: "<norm-body@ex>",
        refs_raw: "",
        bytes: Some(120),
        lines: Some(6),
    })
    .ok_or_else(|| "bad row 2".to_owned())?;
    let _ = w
        .import_overviews(acct, vec![r1, r2])
        .map_err(|e| e.to_string())?;

    let (gid, fg_aid, norm_aid): (GroupId, Aid, Aid) = w
        .with_write_tx(|tx| {
            let gid: i64 = tx.query_row(
                "SELECT id FROM group_info WHERE name = 'g.one'",
                [],
                |r| r.get(0),
            )?;
            let fg: i64 = tx.query_row(
                "SELECT id FROM article WHERE mid = 'fg-body@ex'",
                [],
                |r| r.get(0),
            )?;
            let nm: i64 = tx.query_row(
                concat!(
                    "SELECT id FROM article ",
                    "WHERE mid = 'norm-body@ex'"
                ),
                [],
                |r| r.get(0),
            )?;
            tx.execute(
                concat!(
                    "UPDATE article SET xflags = xflags | 4, ",
                    "subject = NULL, author = NULL, refs = NULL ",
                    "WHERE id = ?1"
                ),
                [fg],
            )?;
            tx.execute("DELETE FROM index_queue", [])?;
            Ok((GroupId::new(gid), Aid::new(fg), Aid::new(nm)))
        })
        .map_err(|e| e.to_string())?;

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    for sel in [
        FetchSelector::Recent(10),
        FetchSelector::All,
        FetchSelector::Aids(vec![fg_aid, norm_aid]),
    ] {
        let targets = reader
            .pending_body_targets(gid, &sel)
            .map_err(|e| e.to_string())?;
        assert_eq!(
            targets.len(),
            1,
            "forgotten row leaked into {sel:?}: {targets:?}"
        );
        assert_eq!(targets[0].aid, norm_aid);
    }

    // Refer ancestor chain must include the forgotten row itself.
    let chain = reader
        .sparse_ancestor_chain(fg_aid, 16)
        .map_err(|e| e.to_string())?;
    assert_eq!(chain.len(), 1);
    assert_eq!(chain[0].aid, fg_aid);
    drop(reader);

    // Even if called directly, record_fetched_bodies must refuse
    // to promote a Forgotten row without header restoration.
    let loc = PackLoc::new(
        nnus_core::PackId::new(1).map_err(|e| e.to_string())?,
        64,
    )
    .map_err(|e| e.to_string())?;
    let changed = w
        .record_fetched_bodies(
            vec![FetchedBodyUpdate {
                aid: fg_aid,
                loc,
                body_h: [0xAB; 16],
                bytes: 100,
                mime_class: Some(0),
                extra: None,
            }],
            None,
        )
        .map_err(|e| e.to_string())?;
    assert_eq!(changed, 0, "record_fetched_bodies mutated forgotten");

    let (st, xf, loc_raw, iq_cnt): (i64, i64, Option<i64>, i64) = w
        .with_write_tx(move |tx| {
            let (s, x, l): (i64, i64, Option<i64>) = tx.query_row(
                concat!(
                    "SELECT state, xflags, loc ",
                    "FROM article WHERE id = ?1"
                ),
                [fg_aid.get()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let iq: i64 = tx.query_row(
                "SELECT COUNT(*) FROM index_queue",
                [],
                |r| r.get(0),
            )?;
            Ok((s, x, l, iq))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(st, 1);
    assert_eq!(xf & (1 << 2), 1 << 2);
    assert!(loc_raw.is_none());
    assert_eq!(iq_cnt, 0);

    w.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn store_open_rejects_empty_path() {
    let w_err = StoreWriter::open(Path::new(""));
    assert!(matches!(w_err, Err(StoreError::InvalidInput(_))));
    let r_err = StoreReader::open(Path::new(""));
    assert!(matches!(r_err, Err(StoreError::InvalidInput(_))));
}

#[test]
fn cache_pack_dir_hint_strips_generation_subdir()
-> std::result::Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-cache-hint-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
        .map_err(|e| e.to_string())?;
    let cache_root = dir.join("cache");
    let pack_path = cache_root.join("g1").join("pk-000001.nnpk");
    w.upsert_pack_meta(PackMetaUpdate {
        pack_id: PackId::new(1).map_err(|e| e.to_string())?,
        pool: 1,
        generation: 1,
        dict_id: 0,
        level: 3,
        state: 0,
        path: pack_path.to_string_lossy().into_owned(),
        frames: 1,
        bytes: 128,
        live_frames: 1,
        live_bytes: 128,
        sealed: None,
    })
    .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    assert_eq!(
        r.cache_pack_dir_hint().map_err(|e| e.to_string())?,
        Some(cache_root)
    );
    drop(r);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn ensure_server_updates_config_and_rejects_kind_mismatch()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-server-kind-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let id1 = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let cfg = r#"{"endpoint":"127.0.0.1:119"}"#;
    let id2 = w
        .ensure_server("nntp", "local-nntp", cfg)
        .map_err(|e| e.to_string())?;
    assert_eq!(id1, id2);

    // Placeholder "{}" later must NOT wipe real config.
    let id3 = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    assert_eq!(id1, id3);

    let stored_cfg: String = w
        .with_write_tx(move |tx| {
            Ok(tx.query_row(
                "SELECT config FROM server WHERE id = ?1",
                [id1.get()],
                |r| r.get(0),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(stored_cfg, cfg);

    // Mismatched kind for existing server name must error.
    let bad = w.ensure_server("imap", "local-nntp", "{}");
    assert!(matches!(bad, Err(StoreError::InvalidInput(_))));

    w.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn restore_forgotten_sets_malformed_and_requires_state1()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-restore-fg-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let r1 = OverviewRow::from_fields(OverviewFields {
        group_name: "g.one",
        num: 1,
        subject: "S1".to_owned(),
        author: "A <a@ex>".to_owned(),
        date_raw: "Fri, 26 Dec 2026 07:00:00 +0000",
        mid_raw: "<fg-malf@ex>",
        refs_raw: "",
        bytes: Some(100),
        lines: Some(4),
    })
    .ok_or_else(|| "bad row 1".to_owned())?;
    let r2 = OverviewRow::from_fields(OverviewFields {
        group_name: "g.one",
        num: 2,
        subject: "S2".to_owned(),
        author: "B <b@ex>".to_owned(),
        date_raw: "Fri, 26 Dec 2026 07:01:00 +0000",
        mid_raw: "<cached-nonfg@ex>",
        refs_raw: "",
        bytes: Some(100),
        lines: Some(4),
    })
    .ok_or_else(|| "bad row 2".to_owned())?;
    let _ = w
        .import_overviews(acct, vec![r1, r2])
        .map_err(|e| e.to_string())?;

    w.with_write_tx(|tx| {
        tx.execute(
            concat!(
                "UPDATE article SET xflags = xflags | 4, ",
                "subject = NULL, author = NULL, refs = NULL, ",
                "thread_flags = 0 WHERE mid = 'fg-malf@ex'"
            ),
            [],
        )?;
        // Simulate a corrupt state=2 row with bit 2 set;
        // restore_forgotten_overviews must ignore state != 1.
        tx.execute(
            concat!(
                "UPDATE article SET state = ?1, ",
                "xflags = xflags | ?2 ",
                "WHERE mid = 'cached-nonfg@ex'"
            ),
            (ArticleState::Fetched.as_i64(), XFLAG_FORGOTTEN),
        )?;
        Ok(())
    })
    .map_err(|e| e.to_string())?;

    let mut rr1 = OverviewRow::from_fields(OverviewFields {
        group_name: "g.one",
        num: 1,
        subject: "Restored".to_owned(),
        author: "A <a@ex>".to_owned(),
        date_raw: "Fri, 26 Dec 2026 07:00:00 +0000",
        mid_raw: "<fg-malf@ex>",
        refs_raw: "not-a-valid-ref <ok@ex>",
        bytes: Some(100),
        lines: Some(4),
    })
    .ok_or_else(|| "bad rr1".to_owned())?;
    rr1.refs_malformed = true;
    let rr2 = OverviewRow::from_fields(OverviewFields {
        group_name: "g.one",
        num: 2,
        subject: "ShouldSkip".to_owned(),
        author: "B <b@ex>".to_owned(),
        date_raw: "Fri, 26 Dec 2026 07:01:00 +0000",
        mid_raw: "<cached-nonfg@ex>",
        refs_raw: "",
        bytes: Some(100),
        lines: Some(4),
    })
    .ok_or_else(|| "bad rr2".to_owned())?;

    let restored = w
        .restore_forgotten_overviews(vec![rr1, rr2])
        .map_err(|e| e.to_string())?;
    assert_eq!(restored, 1);

    let (tf1, xf1, subj2): (i64, i64, Option<String>) = w
        .with_write_tx(|tx| {
            let (tf, xf): (i64, i64) = tx.query_row(
                concat!(
                    "SELECT thread_flags, xflags FROM article ",
                    "WHERE mid = 'fg-malf@ex'"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let s2: Option<String> = tx.query_row(
                concat!(
                    "SELECT subject FROM article ",
                    "WHERE mid = 'cached-nonfg@ex'"
                ),
                [],
                |r| r.get(0),
            )?;
            Ok((tf, xf, s2))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(xf1 & (1 << 2), 0);
    assert_ne!(tf1 & (1 << 3), 0);
    assert_eq!(subj2.as_deref(), Some("S2"));

    w.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn remap_group_epoch_rejects_same_epoch_and_skips_sparse()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-epoch-remap-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let r1 = OverviewRow::from_fields(OverviewFields {
        group_name: "g.rm",
        num: 10,
        subject: "Forgotten Real".to_owned(),
        author: "A <a@ex>".to_owned(),
        date_raw: "Fri, 26 Dec 2026 07:00:00 +0000",
        mid_raw: "<real-fg@ex>",
        refs_raw: "",
        bytes: Some(100),
        lines: Some(4),
    })
    .ok_or_else(|| "bad row".to_owned())?;
    let _ = w
        .import_overviews(acct, vec![r1])
        .map_err(|e| e.to_string())?;
    let _ = w
        .ensure_sparse(vec!["ghost-remap@ex".to_owned()])
        .map_err(|e| e.to_string())?;

    let gid: GroupId = w
        .with_write_tx(|tx| {
            tx.execute(
                concat!(
                    "UPDATE article SET xflags = xflags | 4, ",
                    "subject = NULL, author = NULL, refs = NULL ",
                    "WHERE mid = 'real-fg@ex'"
                ),
                [],
            )?;
            let id: i64 = tx.query_row(
                "SELECT id FROM group_info WHERE name = 'g.rm'",
                [],
                |r| r.get(0),
            )?;
            Ok(GroupId::new(id))
        })
        .map_err(|e| e.to_string())?;

    // Same-epoch remap must be rejected.
    let same_err = w.remap_group_epoch(
        gid,
        Epoch::new(0),
        vec![(1, "<real-fg@ex>".to_owned())],
    );
    assert!(matches!(same_err, Err(StoreError::InvalidInput(_))));

    // Epoch 1 remap skips state=0 sparse, remaps state=1 row.
    let rep = w
        .remap_group_epoch(
            gid,
            Epoch::new(1),
            vec![
                (1, "<ghost-remap@ex>".to_owned()),
                (2, "<real-fg@ex>".to_owned()),
            ],
        )
        .map_err(|e| e.to_string())?;
    assert_eq!(rep.remapped_articles, 1);

    w.shutdown().map_err(|e| e.to_string())?;
    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = r.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {:?}", v.errors);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn group_levels_kill_yank_and_group_list_boundaries()
-> Result<(), String> {
    use crate::state::{
        LEVEL_DEFAULT_UNSUBSCRIBED, LEVEL_SUBSCRIBED_MAX,
        LEVEL_ZOMBIE, is_group_subscribed,
    };

    let dir = std::env::temp_dir()
        .join(format!("nnus-group-levels-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let srv = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let g_sub =
        w.ensure_group(srv, "g.sub", 0).map_err(|e| e.to_string())?;
    let g_unsub = w
        .ensure_group_with_level(
            srv,
            "g.unsub",
            0,
            LEVEL_DEFAULT_UNSUBSCRIBED,
        )
        .map_err(|e| e.to_string())?;
    let g_zomb = w
        .ensure_group_with_level(srv, "g.zombie", 0, LEVEL_ZOMBIE)
        .map_err(|e| e.to_string())?;

    // Invalid levels must be rejected.
    assert!(w.set_group_level(g_sub, 0).is_err());
    assert!(w.set_group_level(g_sub, 10).is_err());
    assert!(w.ensure_group_with_level(srv, "g.bad", 0, 0).is_err());

    // Add two articles to g.sub and tick one so group_list
    // counts unread & ticked accurately.
    let a1 = w
        .insert_message_with_hash(
            mid_hash("lv1@ex"),
            "lv1@ex",
            Some("S1"),
            Some("A"),
            Some(10),
            1,
        )
        .map_err(|e| e.to_string())?;
    let a2 = w
        .insert_message_with_hash(
            mid_hash("lv2@ex"),
            "lv2@ex",
            Some("S2"),
            Some("A"),
            Some(20),
            1,
        )
        .map_err(|e| e.to_string())?;
    w.add_group_article(g_sub, Epoch::new(0), 1, a1, 0)
        .map_err(|e| e.to_string())?;
    w.add_group_article(g_sub, Epoch::new(0), 2, a2, 0)
        .map_err(|e| e.to_string())?;
    w.apply_marks(g_sub, vec![1], MarkOp::Tick)
        .map_err(|e| e.to_string())?;

    // Kill & yank roundtrip preserves original level.
    let prev = w.kill_group(g_unsub).map_err(|e| e.to_string())?;
    assert_eq!(prev, LEVEL_DEFAULT_UNSUBSCRIBED);
    let restored = w
        .yank_group(g_unsub, Some(prev))
        .map_err(|e| e.to_string())?;
    assert_eq!(restored, LEVEL_DEFAULT_UNSUBSCRIBED);

    // Kill g_zomb and verify level filtering via StoreReader.
    let prev_z = w.kill_group(g_zomb).map_err(|e| e.to_string())?;
    assert_eq!(prev_z, LEVEL_ZOMBIE);

    w.shutdown().map_err(|e| e.to_string())?;
    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;

    let sub_only = r
        .group_list(LEVEL_SUBSCRIBED_MAX, true)
        .map_err(|e| e.to_string())?;
    assert_eq!(sub_only.len(), 1);
    assert_eq!(sub_only[0].name, "g.sub");
    assert_eq!(sub_only[0].level, 3);
    assert!(sub_only[0].subscribed);
    assert_eq!(sub_only[0].unread, 2);
    assert_eq!(sub_only[0].ticked, 1);

    let no_cnt = r
        .group_list(LEVEL_SUBSCRIBED_MAX, false)
        .map_err(|e| e.to_string())?;
    assert_eq!(no_cnt[0].ticked, 0);

    let all = r
        .group_list(LEVEL_KILLED, true)
        .map_err(|e| e.to_string())?;
    assert_eq!(all.len(), 3);
    assert!(is_group_subscribed(all[0].level));
    assert!(!is_group_subscribed(all[1].level));
    assert_eq!(all[2].level, LEVEL_KILLED);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn topics_enforce_acyclicity_ordering_and_reparent_on_delete()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-topics-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let srv = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let g1 =
        w.ensure_group(srv, "g.one", 0).map_err(|e| e.to_string())?;
    let g2 =
        w.ensure_group(srv, "g.two", 0).map_err(|e| e.to_string())?;

    let root =
        w.topic_create("Root", None, 0).map_err(|e| e.to_string())?;
    let child = w
        .topic_create("Child", Some(root), 10)
        .map_err(|e| e.to_string())?;
    let grand = w
        .topic_create("Grand", Some(child), 5)
        .map_err(|e| e.to_string())?;

    // Direct self-cycle and 3-node cycle must be rejected.
    assert!(w.topic_indent(root, Some(root), None).is_err());
    assert!(w.topic_indent(root, Some(grand), None).is_err());
    assert!(w.topic_create("   ", None, 0).is_err());

    w.topic_rename(child, "Emacs").map_err(|e| e.to_string())?;
    w.topic_move_group(g2, Some(child), 1)
        .map_err(|e| e.to_string())?;
    w.topic_move_group(g1, Some(child), 2)
        .map_err(|e| e.to_string())?;
    w.topic_set_hidden(grand, true).map_err(|e| e.to_string())?;

    w.shutdown().map_err(|e| e.to_string())?;
    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let list = r.topic_list().map_err(|e| e.to_string())?;
    assert_eq!(list.len(), 3);
    let emacs = list
        .iter()
        .find(|t| t.id == child)
        .ok_or("missing Emacs topic")?;
    assert_eq!(emacs.name, "Emacs");
    assert_eq!(emacs.group_ids, vec![g2.get(), g1.get()]);
    let gnode = list
        .iter()
        .find(|t| t.id == grand)
        .ok_or("missing Grand topic")?;
    assert!(gnode.hidden);
    drop(r);

    // Deleting `child` re-parents `grand` to `root` and migrates
    // `child`'s member groups back to `root`.
    let w2 = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    w2.topic_delete(child).map_err(|e| e.to_string())?;
    w2.shutdown().map_err(|e| e.to_string())?;

    let r2 = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = r2.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {:?}", v.errors);
    let list2 = r2.topic_list().map_err(|e| e.to_string())?;
    assert_eq!(list2.len(), 2);
    let gnode2 = list2
        .iter()
        .find(|t| t.id == grand)
        .ok_or("missing reparented Grand")?;
    assert_eq!(gnode2.parent, Some(root));
    let root2 = list2
        .iter()
        .find(|t| t.id == root)
        .ok_or("missing Root topic")?;
    assert_eq!(root2.group_ids, vec![g2.get(), g1.get()]);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn topic_batch_move_copy_indent_dir_and_toggle_hidden()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-topic-ops-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let srv = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let g1 = w
        .ensure_group(srv, "g.alpha", 0)
        .map_err(|e| e.to_string())?;
    let g2 = w
        .ensure_group(srv, "g.beta", 0)
        .map_err(|e| e.to_string())?;

    let t1 = w
        .topic_create("Emacs", None, 0)
        .map_err(|e| e.to_string())?;
    let t2 =
        w.topic_create("Rust", None, 0).map_err(|e| e.to_string())?;
    // Duplicate topic name rejected cleanly.
    assert!(matches!(
        w.topic_create("Emacs", None, 0),
        Err(StoreError::InvalidInput(_))
    ));
    // Cannot indent first top-level topic or unindent top-level.
    assert!(matches!(
        w.topic_indent_dir(t1, 1),
        Err(StoreError::InvalidInput(_))
    ));
    assert!(matches!(
        w.topic_indent_dir(t1, -1),
        Err(StoreError::InvalidInput(_))
    ));
    // Indent t2 under preceding sibling t1, then unindent back.
    let p = w.topic_indent_dir(t2, 1).map_err(|e| e.to_string())?;
    assert_eq!(p, Some(t1));
    let p2 = w.topic_indent_dir(t2, -1).map_err(|e| e.to_string())?;
    assert_eq!(p2, None);

    // Move g1,g2 to t1, copy g1 to t2 (multi-topic), then remove
    // g1 only from t1.
    let moved = w
        .topic_move_groups(&[g1, g2], None, Some(t1), false)
        .map_err(|e| e.to_string())?;
    assert_eq!(moved, vec![g1, g2]);
    w.topic_move_groups(&[g1], None, Some(t2), true)
        .map_err(|e| e.to_string())?;
    w.topic_move_groups(&[g1], Some(t1), None, false)
        .map_err(|e| e.to_string())?;

    // Toggle hidden: false -> true -> false -> explicit true.
    assert!(
        w.topic_toggle_hidden(t1, None).map_err(|e| e.to_string())?
    );
    assert!(
        !w.topic_toggle_hidden(t1, None).map_err(|e| e.to_string())?
    );
    assert!(
        w.topic_toggle_hidden(t1, Some(true))
            .map_err(|e| e.to_string())?
    );

    w.shutdown().map_err(|e| e.to_string())?;
    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let (topics, members) =
        r.topic_list_wire().map_err(|e| e.to_string())?;
    assert_eq!(topics.len(), 2);
    assert_eq!(members.len(), 2);
    let emacs =
        topics.iter().find(|t| t.id == t1).ok_or("missing Emacs")?;
    assert!(emacs.hidden);
    assert_eq!(emacs.group_ids, vec![g2.get()]);
    let rust =
        topics.iter().find(|t| t.id == t2).ok_or("missing Rust")?;
    assert_eq!(rust.group_ids, vec![g1.get()]);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn batch_mark_catchup_thread_and_same_subject_propagate_xref()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-batch-marks-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let srv = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let ga = w
        .ensure_group(srv, "g.alpha", 0)
        .map_err(|e| e.to_string())?;
    let gb = w
        .ensure_group(srv, "g.beta", 0)
        .map_err(|e| e.to_string())?;

    // Build a 3-article thread (1 -> 2 -> 3) + unrelated 4,
    // crossposting article 2 into g.beta as #20.
    let mk_row = |num: u32, mid: &str, subj: &str| {
        let norm = normalize_subject(subj);
        OverviewRow {
            group_name: "g.alpha".to_owned(),
            artnum: num,
            mid: mid.to_owned(),
            mid_h: mid_hash(mid),
            subject: subj.to_owned(),
            subj_h: subj_hash(&norm),
            author: "A <a@ex>".to_owned(),
            date: Some(1_766_700_000 + i64::from(num)),
            bytes: Some(100),
            lines: Some(3),
            refs: None,
            ref_mids: Vec::new(),
            refs_malformed: false,
            sflags: 0,
        }
    };
    w.import_overviews(
        srv,
        vec![
            mk_row(1, "batch-1@ex", "Topic One"),
            mk_row(2, "batch-2@ex", "Re: Topic One"),
            mk_row(3, "batch-3@ex", "Re: [PATCH] Subthread"),
            mk_row(4, "batch-4@ex", "Other Topic"),
            mk_row(5, "batch-5@ex", "Re: Topic One"),
        ],
    )
    .map_err(|e| e.to_string())?;

    // Wire thread parent/root (1 <- 2 <- 3) and crosspost 2.
    let (a1, a2, a3, a4, a5) = w
        .with_write_tx(|tx| {
            let get = |m: &str| -> Result<i64, StoreError> {
                Ok(tx.query_row(
                    "SELECT id FROM article WHERE mid = ?1",
                    [m],
                    |r| r.get(0),
                )?)
            };
            let (a1, a2, a3, a4, a5) = (
                get("batch-1@ex")?,
                get("batch-2@ex")?,
                get("batch-3@ex")?,
                get("batch-4@ex")?,
                get("batch-5@ex")?,
            );
            tx.execute(
                concat!(
                    "UPDATE article SET parent = ?1, root = ?1 ",
                    "WHERE id = ?2"
                ),
                (a1, a2),
            )?;
            tx.execute(
                concat!(
                    "UPDATE article SET parent = ?1, root = ?2 ",
                    "WHERE id = ?3"
                ),
                (a2, a1, a3),
            )?;
            Ok((a1, a2, a3, a4, a5))
        })
        .map_err(|e| e.to_string())?;
    w.add_group_article(gb, Epoch::new(0), 20, Aid::new(a2), 0)
        .map_err(|e| e.to_string())?;

    // 1. mark_thread on subnode a2 marks {2, 3} read and Xref-
    //    propagates a2 to g.beta (#20).
    let mt = w
        .mark_thread(ga, Aid::new(a2), MarkOp::Read)
        .map_err(|e| e.to_string())?;
    assert_eq!(mt.affected_nums, 2);
    assert_eq!(mt.unread, 3);
    let gm1 = w.global_marks().map_err(|e| e.to_string())?;
    assert!(gm1.bitmap(GlobalMarkKind::ReadAll).contains(a2 as u32));
    assert!(gm1.bitmap(GlobalMarkKind::ReadAll).contains(a3 as u32));
    assert!(!gm1.bitmap(GlobalMarkKind::ReadAll).contains(a1 as u32));

    // 2. mark_same_subject on a1 ("Topic One") matches {1, 2, 5}
    //    with MarkOp::Tick.
    let ms = w
        .mark_same_subject(ga, Aid::new(a1), MarkOp::Tick)
        .map_err(|e| e.to_string())?;
    assert_eq!(ms.affected_nums, 3);
    let gm2 = w.global_marks().map_err(|e| e.to_string())?;
    assert!(
        gm2.bitmap(GlobalMarkKind::TickedAny).contains(a1 as u32)
    );
    assert!(
        gm2.bitmap(GlobalMarkKind::TickedAny).contains(a5 as u32)
    );
    assert!(
        !gm2.bitmap(GlobalMarkKind::TickedAny).contains(a4 as u32)
    );

    // Mark #4 dormant and run catchup_group(all = false): must
    // preserve ticked (#1, #5) and dormant (#4), marking 0 new.
    w.apply_marks(ga, vec![4], MarkOp::Dormant)
        .map_err(|e| e.to_string())?;
    let cu_soft =
        w.catchup_group(ga, false).map_err(|e| e.to_string())?;
    assert_eq!(cu_soft.affected_nums, 0);
    assert_eq!(cu_soft.unread, 3);

    // Untick #5 so it becomes plain unread; soft catchup marks
    // only #5 read while keeping #1 (ticked) & #4 (dormant).
    w.apply_marks(ga, vec![5], MarkOp::Untick)
        .map_err(|e| e.to_string())?;
    let cu_soft2 =
        w.catchup_group(ga, false).map_err(|e| e.to_string())?;
    assert_eq!(cu_soft2.affected_nums, 1);
    assert_eq!(cu_soft2.unread, 2);

    // 3. catchup_group(all = true) marks ALL remaining read and
    //    clears Ticked & Dormant.
    let cu_all =
        w.catchup_group(ga, true).map_err(|e| e.to_string())?;
    assert_eq!(cu_all.affected_nums, 2);
    assert_eq!(cu_all.unread, 0);
    let gm3 = w.global_marks().map_err(|e| e.to_string())?;
    assert_eq!(gm3.bitmap(GlobalMarkKind::ReadAll).len(), 5);
    assert_eq!(gm3.bitmap(GlobalMarkKind::TickedAny).len(), 0);
    assert_eq!(gm3.bitmap(GlobalMarkKind::DormantAny).len(), 0);

    w.shutdown().map_err(|e| e.to_string())?;
    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = r.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {:?}", v.errors);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn extended_group_marks_stay_local_and_extra_persists()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-ext-marks-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let srv = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let grp =
        w.ensure_group(srv, "g.ext", 0).map_err(|e| e.to_string())?;
    let aid = w
        .insert_message_with_hash(
            mid_hash("ext1@ex"),
            "ext1@ex",
            Some("Ext"),
            Some("Author"),
            Some(100),
            1,
        )
        .map_err(|e| e.to_string())?;
    w.add_group_article(grp, Epoch::new(0), 1, aid, 0)
        .map_err(|e| e.to_string())?;

    let gm_before = w.global_marks().map_err(|e| e.to_string())?;
    for (set_op, clr_op) in [
        (MarkOp::Seen, MarkOp::Unseen),
        (MarkOp::Forwarded, MarkOp::Unforwarded),
        (MarkOp::Saved, MarkOp::Unsaved),
        (MarkOp::Downloadable, MarkOp::Undownloadable),
    ] {
        w.apply_marks(grp, vec![1], set_op)
            .map_err(|e| e.to_string())?;
        let gm_mid = w.global_marks().map_err(|e| e.to_string())?;
        assert_eq!(gm_mid, gm_before);
        w.apply_marks(grp, vec![1], clr_op)
            .map_err(|e| e.to_string())?;
        let gm_after = w.global_marks().map_err(|e| e.to_string())?;
        assert_eq!(gm_after, gm_before);
    }
    w.apply_marks(grp, vec![1], MarkOp::Seen)
        .map_err(|e| e.to_string())?;

    // Record fetched body with extra JSON and verify roundtrip.
    let loc =
        PackLoc::new(PackId::new(1).map_err(|e| e.to_string())?, 64)
            .map_err(|e| e.to_string())?;
    let extra_json =
        r#"{"to":"dev@ex.org","cc":"ops@ex.org"}"#.to_owned();
    let n = w
        .record_fetched_bodies(
            vec![FetchedBodyUpdate {
                aid,
                loc,
                body_h: [0x11; 16],
                bytes: 64,
                mime_class: Some(0),
                extra: Some(extra_json.clone()),
            }],
            None,
        )
        .map_err(|e| e.to_string())?;
    assert_eq!(n, 1);

    w.shutdown().map_err(|e| e.to_string())?;
    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = r.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {:?}", v.errors);
    let rec = r
        .article_record(aid)
        .map_err(|e| e.to_string())?
        .ok_or("missing article")?;
    assert_eq!(rec.extra.as_deref(), Some(extra_json.as_str()));
    let (_, _, seen_bm) = r
        .with_conn(|c| {
            load_group_mark_bitmap(c, grp.get(), ArticleMark::Seen)
        })
        .map_err(|e| e.to_string())?;
    assert!(seen_bm.contains(1));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn persist_group_descriptions_rejects_empty_path_and_updates()
-> Result<(), String> {
    let empty = persist_group_descriptions(
        Path::new(""),
        "nntp",
        "local-nntp",
        "{}",
        &[],
        1,
    );
    assert!(empty.is_err());

    let dir = std::env::temp_dir()
        .join(format!("nnus-persist-desc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let sid = w
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    w.ensure_group(sid, "comp.lang.rust", 0)
        .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    // Kind mismatch against built-in local server must fail.
    let mismatch = persist_group_descriptions(
        &db,
        "nntp",
        "local",
        "{}",
        &[],
        100,
    );
    assert!(mismatch.is_err());

    let updated = persist_group_descriptions(
        &db,
        "nntp",
        "local-nntp",
        r#"{"endpoint":"127.0.0.1:119"}"#,
        &[(
            "comp.lang.rust".to_owned(),
            "Rust language discussion".to_owned(),
        )],
        12345,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(updated, 1);

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let rows = reader
        .group_descriptions(
            Some("local-nntp"),
            Some("comp.lang.rust"),
        )
        .map_err(|e| e.to_string())?;
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0].description.as_deref(),
        Some("Rust language discussion")
    );
    assert_eq!(rows[0].desc_fetched, Some(12345));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn group_management_ordering_sort_and_clear_data_roundtrip()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-store-group-mgt-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let srv = w
        .ensure_server("nntp", "srv-a", "{}")
        .map_err(|e| e.to_string())?;
    let srv_b = w
        .ensure_server("nntp", "srv-b", "{}")
        .map_err(|e| e.to_string())?;

    let g_z = w
        .ensure_group_with_level(srv, "z.group", 0, 3)
        .map_err(|e| e.to_string())?;
    let g_a = w
        .ensure_group_with_level(srv, "a.group", 0, 2)
        .map_err(|e| e.to_string())?;
    let g_m = w
        .ensure_group_with_level(srv_b, "m.group", 0, 4)
        .map_err(|e| e.to_string())?;

    // Toggle subscription (3 -> 6 -> 3).
    let toggled = w
        .set_groups_level(&[g_z], None, true)
        .map_err(|e| e.to_string())?;
    assert_eq!(toggled, vec![(g_z, LEVEL_DEFAULT_UNSUBSCRIBED)]);
    let toggled2 = w
        .set_groups_level(&[g_z], None, true)
        .map_err(|e| e.to_string())?;
    assert_eq!(toggled2, vec![(g_z, LEVEL_DEFAULT_SUBSCRIBED)]);

    // Subscribe zombie group on srv-a.
    let _ = w
        .upsert_active_groups(
            srv,
            vec![ActiveGroupEntry {
                name: "b.zombie".to_owned(),
                low: 1,
                high: 10,
                status: "y".to_owned(),
            }],
            100,
        )
        .map_err(|e| e.to_string())?;
    let sub = w
        .subscribe_groups("srv-a", &["b.zombie".to_owned()], 3)
        .map_err(|e| e.to_string())?;
    assert_eq!(sub.len(), 1);
    assert_eq!(sub[0].1, "b.zombie");
    assert_eq!(sub[0].2, 3);

    // Sort alphabetically and verify group_list_wire follows pos.
    let _ = w
        .sort_groups(GroupSortKey::Alphabet, false, None)
        .map_err(|e| e.to_string())?;
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let names: Vec<String> = reader
        .group_list_wire(1, 9)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(
        names,
        vec!["a.group", "b.zombie", "m.group", "z.group"]
    );

    // Subset sort reverses only [g_a, g_z] inside their slots.
    let _ = w
        .sort_groups(GroupSortKey::Alphabet, true, Some(&[g_a, g_z]))
        .map_err(|e| e.to_string())?;
    let names_sub: Vec<String> = reader
        .group_list_wire(1, 9)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(
        names_sub,
        vec!["z.group", "b.zombie", "m.group", "a.group"]
    );

    // Move g_m up by 1 (transpose with b.zombie).
    let _ = w
        .move_group(g_m, Some(-1), None)
        .map_err(|e| e.to_string())?;
    let names_mv: Vec<String> = reader
        .group_list_wire(1, 9)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(
        names_mv,
        vec!["z.group", "m.group", "b.zombie", "a.group"]
    );

    // Kill g_m and yank it back before g_z.
    let killed = w
        .kill_groups(Some(&[g_m]), None, None)
        .map_err(|e| e.to_string())?;
    assert_eq!(killed, vec![(g_m, 4)]);
    let yanked = w
        .yank_groups_before(&killed, Some(g_z))
        .map_err(|e| e.to_string())?;
    assert_eq!(yanked, vec![(g_m, 4, 1)]);
    let names_yank: Vec<String> = reader
        .group_list_wire(1, 9)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(
        names_yank,
        vec!["m.group", "z.group", "b.zombie", "a.group"]
    );

    // Catchup (c vs C) and clear_group_data (M-c) with crosspost.
    let rows = vec![
        OverviewRow::from_fields(OverviewFields {
            group_name: "a.group",
            num: 1,
            subject: "One".to_owned(),
            author: "u@x".to_owned(),
            date_raw: "",
            mid_raw: "<one@x>",
            refs_raw: "",
            bytes: Some(10),
            lines: Some(1),
        })
        .ok_or("row 1")?,
        OverviewRow::from_fields(OverviewFields {
            group_name: "a.group",
            num: 2,
            subject: "Two".to_owned(),
            author: "u@x".to_owned(),
            date_raw: "",
            mid_raw: "<two@x>",
            refs_raw: "",
            bytes: Some(10),
            lines: Some(1),
        })
        .ok_or("row 2")?,
        OverviewRow::from_fields(OverviewFields {
            group_name: "z.group",
            num: 10,
            subject: "One".to_owned(),
            author: "u@x".to_owned(),
            date_raw: "",
            mid_raw: "<one@x>",
            refs_raw: "",
            bytes: Some(10),
            lines: Some(1),
        })
        .ok_or("row 3")?,
    ];
    let _ =
        w.import_overviews(srv, rows).map_err(|e| e.to_string())?;
    let _ = w
        .apply_marks(g_a, vec![2], MarkOp::Tick)
        .map_err(|e| e.to_string())?;

    // `c` marks #1 read (and crosspost in z.group), preserves #2.
    let c1 =
        w.catchup_group(g_a, false).map_err(|e| e.to_string())?;
    assert_eq!(c1.unread, 1);
    let vr1 = reader.verify().map_err(|e| e.to_string())?;
    assert!(vr1.ok, "verify after c failed: {vr1:?}");

    // `C` marks #2 read and clears tick.
    let c2 = w.catchup_group(g_a, true).map_err(|e| e.to_string())?;
    assert_eq!(c2.unread, 0);
    let vr2 = reader.verify().map_err(|e| e.to_string())?;
    assert!(vr2.ok, "verify after C failed: {vr2:?}");

    // `M-c` clears all marks in g_a, restoring unread = 2.
    let cl = w.clear_group_data(g_a).map_err(|e| e.to_string())?;
    assert_eq!(cl.unread, 2);
    let vr3 = reader.verify().map_err(|e| e.to_string())?;
    assert!(vr3.ok, "verify after M-c failed: {vr3:?}");

    w.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn upsert_40k_active_groups_is_linear_and_preserves_existing()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-40k-active-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let sid = w
        .upsert_server_config("nntp", "remote", r#"{"host":"a"}"#)
        .map_err(|e| e.to_string())?;
    let sid_same = w
        .upsert_server_config("nntp", "remote", r#"{"host":"b"}"#)
        .map_err(|e| e.to_string())?;
    assert_eq!(sid, sid_same);

    // Pre-subscribe one group and verify its level and pos stay
    // intact when 40,000 remote active groups arrive.
    let sub_gid = w
        .ensure_group_with_level(sid, "comp.group.00010", 0, 2)
        .map_err(|e| e.to_string())?;
    let pre_pos: i64 = StoreReader::open(&db)
        .map_err(|e| e.to_string())?
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT pos FROM group_info WHERE id = ?1",
                [sub_gid.get()],
                |r| r.get(0),
            )?)
        })
        .map_err(|e| e.to_string())?;

    let entries: Vec<ActiveGroupEntry> = (0..40_000usize)
        .map(|i| ActiveGroupEntry {
            name: format!("comp.group.{i:05}"),
            low: 1,
            high: i64::try_from(i + 10).unwrap_or(10),
            status: if i % 5 == 0 {
                "m".to_owned()
            } else {
                "y".to_owned()
            },
        })
        .collect();

    let started = std::time::Instant::now();
    let n = w
        .upsert_active_groups(sid, entries, 1_700_000_000)
        .map_err(|e| e.to_string())?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1e3;
    assert_eq!(n, 40_000);
    assert!(
        elapsed_ms <= 150.0,
        "40k upsert took {elapsed_ms:.1} ms > 150 ms"
    );

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let (lv, pos, distinct_pos, total_cnt): (i64, i64, i64, i64) =
        reader
            .with_conn(|c| {
                let (l, p): (i64, i64) = c.query_row(
                    concat!(
                        "SELECT level, pos FROM group_info ",
                        "WHERE id = ?1"
                    ),
                    [sub_gid.get()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                let dp: i64 = c.query_row(
                    "SELECT COUNT(DISTINCT pos) FROM group_info",
                    [],
                    |r| r.get(0),
                )?;
                let tc: i64 = c.query_row(
                    "SELECT COUNT(*) FROM group_info",
                    [],
                    |r| r.get(0),
                )?;
                Ok((l, p, dp, tc))
            })
            .map_err(|e| e.to_string())?;
    assert_eq!(lv, 2);
    assert_eq!(pos, pre_pos);
    assert_eq!(total_cnt, 40_000);
    assert_eq!(distinct_pos, 40_000);

    let servers = reader.server_list().map_err(|e| e.to_string())?;
    let rem = servers
        .iter()
        .find(|s| s.name == "remote")
        .ok_or("missing remote server")?;
    assert_eq!(rem.group_count, 40_000);
    assert_eq!(rem.subscribed_count, 1);

    let page = reader
        .group_browse_page(sid, Some("comp.group.0001*"), 0, 5)
        .map_err(|e| e.to_string())?;
    assert_eq!(page.total, 10);
    assert_eq!(page.rows.len(), 5);
    assert_eq!(page.rows[0].name, "comp.group.00010");
    assert_eq!(page.rows[0].level, 2);
    assert_eq!(page.rows[1].name, "comp.group.00011");
    assert_eq!(page.rows[1].level, LEVEL_ZOMBIE);

    w.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn server_state_delete_if_unused_and_compact() -> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-srv-lifecycle-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let s_empty = w
        .upsert_server_config("nntp", "empty-srv", "{}")
        .map_err(|e| e.to_string())?;
    let s_used = w
        .upsert_server_config("nntp", "used-srv", "{}")
        .map_err(|e| e.to_string())?;
    w.ensure_group(s_used, "comp.test", 0)
        .map_err(|e| e.to_string())?;

    w.update_server_state(s_used, crate::SERVER_STATE_DISABLED)
        .map_err(|e| e.to_string())?;

    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let row = r
        .server_by_id(s_used)
        .map_err(|e| e.to_string())?
        .ok_or("missing used-srv")?;
    assert_eq!(row.state, crate::SERVER_STATE_DISABLED);
    assert_eq!(
        r.server_by_name("used-srv")
            .map_err(|e| e.to_string())?
            .map(|s| s.id),
        Some(s_used.get())
    );

    assert!(
        w.delete_server_if_unused(s_empty)
            .map_err(|e| e.to_string())?
    );
    assert!(
        !w.delete_server_if_unused(s_used)
            .map_err(|e| e.to_string())?
    );
    assert!(
        r.server_by_id(s_empty)
            .map_err(|e| e.to_string())?
            .is_none()
    );
    let kept = r
        .server_by_id(s_used)
        .map_err(|e| e.to_string())?
        .ok_or("used-srv should remain disabled")?;
    assert_eq!(kept.state, crate::SERVER_STATE_DISABLED);

    let local = r
        .server_by_name("local")
        .map_err(|e| e.to_string())?
        .ok_or("missing local")?;
    assert!(
        w.delete_server_if_unused(ServerId::new(local.id)).is_err()
    );

    let _ = w.compact_store().map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn ephemeral_server_cascade_delete_and_promotion()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-ephemeral-gc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;

    // 1. Create ephemeral foreign server with zombie groups,
    //    marks, sync ranges, and topic membership, then cascade
    //    delete it cleanly.
    let eph1 = w
        .upsert_ephemeral_server(
            "nntp",
            "foreign-a",
            r#"{"host":"a.example"}"#,
            true,
        )
        .map_err(|e| e.to_string())?;
    let entries = vec![
        ActiveGroupEntry {
            name: "comp.a".to_owned(),
            low: 1,
            high: 10,
            status: "y".to_owned(),
        },
        ActiveGroupEntry {
            name: "comp.b".to_owned(),
            low: 1,
            high: 20,
            status: "m".to_owned(),
        },
    ];
    w.upsert_active_groups(eph1, entries.clone(), 1_700_000_000)
        .map_err(|e| e.to_string())?;
    let tid = w
        .topic_create("TempTopic", None, 1)
        .map_err(|e| e.to_string())?;
    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let srv_row = r
        .server_by_id(eph1)
        .map_err(|e| e.to_string())?
        .ok_or("missing eph1")?;
    assert!(srv_row.ephemeral);
    assert_eq!(srv_row.active_fetched, Some(1_700_000_000));
    let gids: Vec<GroupId> = r
        .group_list_wire(1, 9)
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|g| g.server_id == eph1.get())
        .map(|g| GroupId::new(g.gid))
        .collect();
    assert_eq!(gids.len(), 2);
    w.topic_move_group(gids[0], Some(tid), 1)
        .map_err(|e| e.to_string())?;
    w.mark_group_ranges(gids[0], SyncRange::OvSynced, vec![(1, 5)])
        .map_err(|e| e.to_string())?;

    assert!(
        w.delete_ephemeral_server_if_unsubscribed(eph1)
            .map_err(|e| e.to_string())?
    );
    assert!(
        r.server_by_id(eph1).map_err(|e| e.to_string())?.is_none()
    );
    assert!(r.verify().map_err(|e| e.to_string())?.ok);

    // 2. Subscribing any group auto-promotes ephemeral -> 0.
    let eph2 = w
        .upsert_ephemeral_server(
            "nntp",
            "foreign-b",
            r#"{"host":"b.example"}"#,
            true,
        )
        .map_err(|e| e.to_string())?;
    w.upsert_active_groups(eph2, entries.clone(), 1_700_000_001)
        .map_err(|e| e.to_string())?;
    w.subscribe_groups("foreign-b", &["comp.a".to_owned()], 3)
        .map_err(|e| e.to_string())?;
    let promoted = r
        .server_by_id(eph2)
        .map_err(|e| e.to_string())?
        .ok_or("missing eph2")?;
    assert!(!promoted.ephemeral);
    assert!(
        !w.delete_ephemeral_server_if_unsubscribed(eph2)
            .map_err(|e| e.to_string())?
    );

    // 3. Startup sweep deletes unsubscribed ephemeral servers
    //    only and preserves promoted/normal ones.
    let eph3 = w
        .upsert_ephemeral_server(
            "nntp",
            "foreign-c",
            r#"{"host":"c.example"}"#,
            true,
        )
        .map_err(|e| e.to_string())?;
    w.upsert_active_groups(eph3, entries, 1_700_000_002)
        .map_err(|e| e.to_string())?;
    let swept =
        w.sweep_ephemeral_servers().map_err(|e| e.to_string())?;
    assert_eq!(swept, 1);
    assert!(
        r.server_by_id(eph3).map_err(|e| e.to_string())?.is_none()
    );
    assert!(
        r.server_by_id(eph2).map_err(|e| e.to_string())?.is_some()
    );
    assert!(r.verify().map_err(|e| e.to_string())?.ok);

    w.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn bogus_subscribed_groups_detects_x_and_same_second_vanished()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-bogus-same-sec-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let sid = w
        .upsert_server_config("nntp", "srv", "{}")
        .map_err(|e| e.to_string())?;

    // Pass 1 at t = 1_700_000_100: all three groups exist.
    w.upsert_active_groups(
        sid,
        vec![
            ActiveGroupEntry {
                name: "comp.live".to_owned(),
                low: 1,
                high: 10,
                status: "y".to_owned(),
            },
            ActiveGroupEntry {
                name: "comp.gone".to_owned(),
                low: 1,
                high: 10,
                status: "y".to_owned(),
            },
            ActiveGroupEntry {
                name: "comp.x".to_owned(),
                low: 1,
                high: 10,
                status: "x".to_owned(),
            },
        ],
        1_700_000_100,
    )
    .map_err(|e| e.to_string())?;
    w.subscribe_groups(
        "srv",
        &[
            "comp.live".to_owned(),
            "comp.gone".to_owned(),
            "comp.x".to_owned(),
        ],
        3,
    )
    .map_err(|e| e.to_string())?;

    // Pass 2 within the EXACT SAME wall-clock second: comp.gone
    // disappeared from LIST ACTIVE.
    w.upsert_active_groups(
        sid,
        vec![
            ActiveGroupEntry {
                name: "comp.live".to_owned(),
                low: 1,
                high: 10,
                status: "y".to_owned(),
            },
            ActiveGroupEntry {
                name: "comp.x".to_owned(),
                low: 1,
                high: 10,
                status: "x".to_owned(),
            },
        ],
        1_700_000_100,
    )
    .map_err(|e| e.to_string())?;

    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let bogus = r
        .bogus_subscribed_groups(Some(sid))
        .map_err(|e| e.to_string())?;
    let names: Vec<&str> =
        bogus.iter().map(|(_, _, n)| n.as_str()).collect();
    assert_eq!(names, vec!["comp.gone", "comp.x"]);

    w.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn merge_seen_bitmap_unions_idempotently() -> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-merge-seen-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let sid = w
        .ensure_server("nntp", "srv", "{}")
        .map_err(|e| e.to_string())?;
    let gid = w
        .ensure_group(sid, "comp.seen", 0)
        .map_err(|e| e.to_string())?;

    let mut bm = RoaringBitmap::new();
    bm.insert_range(1..=100);
    let added1 = w
        .merge_seen_bitmap(gid, bm.clone())
        .map_err(|e| e.to_string())?;
    assert_eq!(added1, 100);

    // Second identical merge is a zero-delta no-op.
    let added2 =
        w.merge_seen_bitmap(gid, bm).map_err(|e| e.to_string())?;
    assert_eq!(added2, 0);

    let mut extra = RoaringBitmap::new();
    extra.insert_range(50..=150);
    let added3 =
        w.merge_seen_bitmap(gid, extra).map_err(|e| e.to_string())?;
    assert_eq!(added3, 50);

    let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let report = r.verify().map_err(|e| e.to_string())?;
    assert!(report.ok, "verify failed: {report:?}");

    w.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn apply_mark_batch_exclusivity_xref_and_verify()
-> std::result::Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-mark-batch-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;

    let nntp = w
        .ensure_server("nntp", "news", "{}")
        .map_err(|e| e.to_string())?;
    let ga = w
        .ensure_group(nntp, "comp.a", 0)
        .map_err(|e| e.to_string())?;
    let gb = w
        .ensure_group(nntp, "comp.b", 0)
        .map_err(|e| e.to_string())?;

    let aid1 = w
        .insert_message_with_hash(
            mid_hash("m1@ex"),
            "m1@ex",
            Some("One"),
            Some("Alice"),
            Some(1_766_800_001),
            1,
        )
        .map_err(|e| e.to_string())?;
    let aid2 = w
        .insert_message_with_hash(
            mid_hash("m2@ex"),
            "m2@ex",
            Some("Two"),
            Some("Bob"),
            Some(1_766_800_002),
            1,
        )
        .map_err(|e| e.to_string())?;
    w.add_group_article(ga, Epoch::new(0), 1, aid1, 0)
        .map_err(|e| e.to_string())?;
    w.add_group_article(gb, Epoch::new(0), 10, aid1, 0)
        .map_err(|e| e.to_string())?;
    w.add_group_article(ga, Epoch::new(0), 2, aid2, 0)
        .map_err(|e| e.to_string())?;

    let a1 = aid1.get() as u32;
    let a2 = aid2.get() as u32;

    // Secondary mark `Replied` survives primary mark transitions.
    let r_rep = w
        .apply_mark_batch(ga, vec![a1], MarkAction::Replied)
        .map_err(|e| e.to_string())?;
    assert_eq!(r_rep.unread, 2);
    assert!(r_rep.xref.is_empty());

    // Expirable sets both Expirable and Read, propagating Read
    // to NNTP Xref sibling `gb`.
    let r_exp = w
        .apply_mark_batch(ga, vec![a1], MarkAction::Expirable)
        .map_err(|e| e.to_string())?;
    assert_eq!(r_exp.unread, 1);
    assert_eq!(r_exp.xref, vec![(gb.get(), 0)]);
    assert_eq!(r_exp.xref_aids, vec![(gb.get(), vec![a1])]);
    assert!(
        w.global_marks()
            .map_err(|e| e.to_string())?
            .bitmap(GlobalMarkKind::ReadAll)
            .contains(a1)
    );

    // Tick clears Read + Expirable and propagates Unread to `gb`.
    let r_tick = w
        .apply_mark_batch(ga, vec![a1], MarkAction::Tick)
        .map_err(|e| e.to_string())?;
    assert_eq!(r_tick.unread, 2);
    assert_eq!(r_tick.xref, vec![(gb.get(), 1)]);
    let gm = w.global_marks().map_err(|e| e.to_string())?;
    assert!(!gm.bitmap(GlobalMarkKind::ReadAll).contains(a1));
    assert!(gm.bitmap(GlobalMarkKind::TickedAny).contains(a1));

    // Clear clears primary marks (Ticked) while keeping Replied.
    let r_clr = w
        .apply_mark_batch(ga, vec![a1, a2], MarkAction::Clear)
        .map_err(|e| e.to_string())?;
    assert_eq!(r_clr.unread, 2);
    let gm2 = w.global_marks().map_err(|e| e.to_string())?;
    assert!(!gm2.bitmap(GlobalMarkKind::TickedAny).contains(a1));

    let rep_present: bool = w
        .with_write_tx(move |tx| {
            let (_, _, bm) = load_group_mark_bitmap(
                tx,
                ga.get(),
                ArticleMark::Replied,
            )?;
            Ok(bm.contains(1))
        })
        .map_err(|e| e.to_string())?;
    assert!(rep_present);

    w.shutdown().map_err(|e| e.to_string())?;
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = reader.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {v:?}");
    assert_eq!(v.unread_mismatches, 0);
    assert!(v.global_marks_exact);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn mark_article_selected_preserves_protected_and_propagates_xref()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-sel-marks-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;

    let nntp = w
        .ensure_server("nntp", "news", "{}")
        .map_err(|e| e.to_string())?;
    let ga = w
        .ensure_group(nntp, "comp.a", 0)
        .map_err(|e| e.to_string())?;
    let gb = w
        .ensure_group(nntp, "comp.b", 0)
        .map_err(|e| e.to_string())?;

    let aid1 = w
        .insert_message_with_hash(
            mid_hash("s1@ex"),
            "s1@ex",
            Some("Plain"),
            Some("Alice"),
            Some(1_766_800_001),
            1,
        )
        .map_err(|e| e.to_string())?;
    let aid2 = w
        .insert_message_with_hash(
            mid_hash("s2@ex"),
            "s2@ex",
            Some("Ticked"),
            Some("Bob"),
            Some(1_766_800_002),
            1,
        )
        .map_err(|e| e.to_string())?;
    w.add_group_article(ga, Epoch::new(0), 1, aid1, 0)
        .map_err(|e| e.to_string())?;
    w.add_group_article(gb, Epoch::new(0), 10, aid1, 0)
        .map_err(|e| e.to_string())?;
    w.add_group_article(ga, Epoch::new(0), 2, aid2, 0)
        .map_err(|e| e.to_string())?;

    let a1 = aid1.get() as u32;
    let a2 = aid2.get() as u32;

    // Tick aid2 before selecting it.
    let _ = w
        .apply_mark_batch(ga, vec![a2], MarkAction::Tick)
        .map_err(|e| e.to_string())?;

    // Selecting plain unread aid1 marks Read + Seen and Xref.
    let r1 =
        w.mark_article_selected(ga, a1).map_err(|e| e.to_string())?;
    assert!(r1.marked_read);
    assert!(r1.unread_changed);
    assert_eq!(r1.unread, 1);
    assert_eq!(r1.xref, vec![(gb.get(), 0)]);
    assert!(
        w.global_marks()
            .map_err(|e| e.to_string())?
            .bitmap(GlobalMarkKind::ReadAll)
            .contains(a1)
    );

    // Selecting ticked aid2 preserves Ticked and unread count
    // while marking Seen.
    let r2 =
        w.mark_article_selected(ga, a2).map_err(|e| e.to_string())?;
    assert!(!r2.marked_read);
    assert!(!r2.unread_changed);
    assert_eq!(r2.unread, 1);
    let (ticked_ok, seen_ok): (bool, bool) = w
        .with_write_tx(move |tx| {
            let (_, _, tbm) = load_group_mark_bitmap(
                tx,
                ga.get(),
                ArticleMark::Ticked,
            )?;
            let (_, _, sbm) = load_group_mark_bitmap(
                tx,
                ga.get(),
                ArticleMark::Seen,
            )?;
            Ok((tbm.contains(2), sbm.contains(2)))
        })
        .map_err(|e| e.to_string())?;
    assert!(ticked_ok);
    assert!(seen_ok);

    w.shutdown().map_err(|e| e.to_string())?;
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = reader.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {v:?}");
    assert_eq!(v.unread_mismatches, 0);
    assert!(v.global_marks_exact);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn persist_migration_expiry_50pct_forgotten_and_crash_recovery()
-> Result<(), String> {
    let dir = std::env::temp_dir().join(format!(
        "nnus-store-persist-expire-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;

    let sid = w
        .ensure_server("nntp", "test-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let gid = w
        .ensure_group(sid, "comp.expire.test", 0)
        .map_err(|e| e.to_string())?;
    let rows: Vec<OverviewRow> = (1..=6u32)
        .filter_map(|n| {
            OverviewRow::from_fields(OverviewFields {
                group_name: "comp.expire.test",
                num: n,
                subject: format!("Subject {n}"),
                author: format!("User{n} <u{n}@example.org>"),
                date_raw: &format!(
                    "Mon, 0{n} Dec 2025 00:00:00 +0000"
                ),
                mid_raw: &format!("<exp-{n}@example.org>"),
                refs_raw: "",
                bytes: Some(200),
                lines: Some(5),
            })
        })
        .collect();
    w.import_overviews(sid, rows).map_err(|e| e.to_string())?;

    // Mark #1,#2 read, #3 ticked, #4 expirable, #5 dormant.
    w.apply_marks(gid, vec![1, 2], MarkOp::Read)
        .map_err(|e| e.to_string())?;
    w.apply_marks(gid, vec![3], MarkOp::Tick)
        .map_err(|e| e.to_string())?;
    w.apply_marks(gid, vec![4], MarkOp::Expirable)
        .map_err(|e| e.to_string())?;
    w.apply_marks(gid, vec![4], MarkOp::Read)
        .map_err(|e| e.to_string())?;
    w.apply_marks(gid, vec![5], MarkOp::Dormant)
        .map_err(|e| e.to_string())?;

    // Store all 6 bodies in a cache pack with mime_class = 0x05.
    w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
        .map_err(|e| e.to_string())?;
    let cache_pid =
        w.allocate_next_pack_id().map_err(|e| e.to_string())?;
    let cache_path = dir.join("cache/g1/pk-000001.nnpk");
    let mut cw =
        PackWriter::create(&cache_path, Pool::Cache, cache_pid, None)
            .map_err(|e| e.to_string())?;
    let rdr = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let mut updates = Vec::new();
    let mut comps = Vec::new();
    let mut aids = Vec::new();
    let mut locs = Vec::new();
    let mut live_bytes = 0i64;
    for n in 1..=6u32 {
        let aid = Aid::new(
            rdr.lookup_by_mid(&format!("exp-{n}@example.org"))
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "missing msg".to_owned())?
                .aid,
        );
        let body = format!("Body text for article {n}\r\n");
        let rec = cw
            .append(aid, RecordKind::ArticleRaw, body.as_bytes())
            .map_err(|e| e.to_string())?;
        live_bytes += i64::from(rec.comp_len);
        aids.push(aid);
        locs.push(rec.loc);
        comps.push(i64::from(rec.comp_len));
        updates.push(FetchedBodyUpdate {
            aid,
            loc: rec.loc,
            body_h: [n as u8; 16],
            bytes: body.len() as i64,
            mime_class: Some(0x05),
            extra: None,
        });
    }
    let seal_rep = cw.seal().map_err(|e| e.to_string())?;
    w.record_fetched_bodies(
        updates,
        Some(PackMetaUpdate {
            pack_id: cache_pid,
            pool: Pool::Cache as i64,
            generation: 1,
            path: cache_path.display().to_string(),
            dict_id: 0,
            level: 3,
            state: crate::PACK_STATE_SEALED,
            frames: 6,
            bytes: seal_rep.file_size as i64,
            live_frames: 6,
            live_bytes,
            sealed: Some(1_700_100_000),
        }),
    )
    .map_err(|e| e.to_string())?;

    // Snapshot read bitmap bytes BEFORE migration and expiry.
    let read_blob_before: Vec<u8> = w
        .with_write_tx(move |tx| {
            let (_, _, bm) = load_group_mark_bitmap(
                tx,
                gid.get(),
                ArticleMark::Read,
            )?;
            serialize_bitmap(&bm)
        })
        .map_err(|e| e.to_string())?;
    let ov_blob_before: Vec<u8> = w
        .with_write_tx(move |tx| {
            let (_, _, bm) = load_sync_range_bitmap(
                tx,
                gid.get(),
                SyncRange::OvSynced,
            )?;
            serialize_bitmap(&bm)
        })
        .map_err(|e| e.to_string())?;

    // Migrate aid #6 to Pool::Persistent (state=3).
    let pers_pid =
        w.allocate_next_pack_id().map_err(|e| e.to_string())?;
    let pers_path = dir.join("persistent/2026/pk-000002.nnpk");
    let mut pw = PackWriter::create(
        &pers_path,
        Pool::Persistent,
        pers_pid,
        None,
    )
    .map_err(|e| e.to_string())?;
    let p_rec = pw
        .append(
            aids[5],
            RecordKind::ArticleRaw,
            b"Body text for article 6\r\n",
        )
        .map_err(|e| e.to_string())?;
    pw.sync().map_err(|e| e.to_string())?;
    w.migrate_article_locs(
        vec![ArticleLocMigration {
            aid: aids[5],
            old_loc: Some(locs[5]),
            old_comp_bytes: comps[5],
            new_loc: p_rec.loc,
            new_state: ArticleState::Persistent,
            new_body_h: None,
            new_bytes: None,
            new_mime_class: None,
            new_extra: None,
            clear_forgotten: false,
            index_op: None,
        }],
        TargetPackUpdate::Upsert(PackMetaUpdate {
            pack_id: pers_pid,
            pool: Pool::Persistent as i64,
            generation: 0,
            path: pers_path.display().to_string(),
            dict_id: 0,
            level: 3,
            state: crate::PACK_STATE_OPEN,
            frames: 1,
            bytes: pw.current_offset() as i64,
            live_frames: 1,
            live_bytes: i64::from(p_rec.comp_len),
            sealed: None,
        }),
    )
    .map_err(|e| e.to_string())?;
    drop(pw);

    assert!(
        w.global_marks()
            .map_err(|e| e.to_string())?
            .bitmap(GlobalMarkKind::Persistent)
            .contains(aids[5].get() as u32)
    );
    assert!(
        rdr.persistent_group_ids()
            .map_err(|e| e.to_string())?
            .contains(&gid.get())
    );

    // Try expiring ALL 6 bodies: #3 (ticked), #5 (dormant), #6
    // (persistent) MUST be protected; #1,#2,#4 (50%) expire!
    let exp_items: Vec<ExpireBodyItem> = (0..6)
        .map(|i| ExpireBodyItem {
            aid: aids[i],
            old_loc: if i == 5 { p_rec.loc } else { locs[i] },
            comp_bytes: comps[i],
        })
        .collect();
    let expired = w
        .expire_article_bodies(exp_items)
        .map_err(|e| e.to_string())?;
    assert_eq!(expired, 3);

    // Read bitmap MUST be byte-exact after 50% eviction!
    let read_blob_after: Vec<u8> = w
        .with_write_tx(move |tx| {
            let (_, _, bm) = load_group_mark_bitmap(
                tx,
                gid.get(),
                ArticleMark::Read,
            )?;
            serialize_bitmap(&bm)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(read_blob_before, read_blob_after);

    // Check mime_class on expired #1 and index_queue(op=3).
    let a1_rec = rdr
        .article_record(aids[0])
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing a1".to_owned())?;
    assert_eq!(a1_rec.state, ArticleState::Overview.as_i64());
    assert!(a1_rec.loc.is_none());
    assert_eq!(a1_rec.mime_class, Some(0x05));

    // Forget #1 (now Overview); #3, #5, and #6 stay protected.
    let forgot = w
        .forget_article_headers(vec![
            aids[0], aids[2], aids[4], aids[5],
        ])
        .map_err(|e| e.to_string())?;
    assert_eq!(forgot, 1);
    let a1_f = rdr
        .article_record(aids[0])
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing a1".to_owned())?;
    assert_eq!(a1_f.xflags & XFLAG_FORGOTTEN, XFLAG_FORGOTTEN);
    let a1_id = aids[0].get();
    let (subj_opt, auth_opt): (Option<String>, Option<String>) = w
        .with_write_tx(move |tx| {
            Ok(tx.query_row(
                concat!(
                    "SELECT subject, author FROM article ",
                    "WHERE id = ?1"
                ),
                [a1_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert!(subj_opt.is_none());
    assert!(auth_opt.is_none());

    // ov_synced must remain byte-for-byte identical!
    let ov_blob_after: Vec<u8> = w
        .with_write_tx(move |tx| {
            let (_, _, bm) = load_sync_range_bitmap(
                tx,
                gid.get(),
                SyncRange::OvSynced,
            )?;
            serialize_bitmap(&bm)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(ov_blob_before, ov_blob_after);

    let iq = rdr.index_queue_entries().map_err(|e| e.to_string())?;
    assert!(iq.iter().any(|&(_, a, op)| a == aids[0] && op == 3));
    assert!(iq.iter().any(|&(_, a, op)| a == aids[0] && op == 4));

    // Simulate kill -9 mid-persist by appending garbage bytes to
    // the open persistent pack without committing SQLite, then
    // reopen StoreWriter so startup recovery truncates cleanly.
    w.shutdown().map_err(|e| e.to_string())?;
    {
        let mut f = OpenOptions::new()
            .append(true)
            .open(&pers_path)
            .map_err(|e| e.to_string())?;
        f.write_all(&[0xde, 0xad, 0xbe, 0xef, 0x11, 0x22, 0x33])
            .map_err(|e| e.to_string())?;
        f.sync_data().map_err(|e| e.to_string())?;
    }
    let w2 = StoreWriter::open_with_pack_repair(
        &db,
        Some(Arc::new(nnus_pack::PackFsckRepairer)),
    )
    .map_err(|e| e.to_string())?;
    assert!(w2.recovery_report().open_packs_repaired >= 1);
    w2.shutdown().map_err(|e| e.to_string())?;

    let rdr2 = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = rdr2.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {v:?}");
    assert!(v.global_marks_exact);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn index_queue_seq_stays_monotonic_after_full_prune_and_reopen()
-> Result<(), String> {
    let dir = std::env::temp_dir()
        .join(format!("nnus-store-iq-mono-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let sid = w
        .ensure_server("nntp", "srv", "{}")
        .map_err(|e| e.to_string())?;
    let _gid = w
        .ensure_group(sid, "comp.test", 0)
        .map_err(|e| e.to_string())?;
    let mk = |n: u32, mid: &str| OverviewRow {
        group_name: "comp.test".to_owned(),
        artnum: n,
        subject: format!("Subj {n}"),
        author: "Alice <a@t>".to_owned(),
        date: Some(1_700_000_000 + i64::from(n)),
        mid: mid.to_owned(),
        mid_h: mid_hash(mid),
        refs: None,
        ref_mids: Vec::new(),
        refs_malformed: false,
        subj_h: None,
        bytes: Some(128),
        lines: Some(4),
        sflags: 0,
    };
    let _ = w
        .import_overviews(
            sid,
            vec![mk(1, "<iq-m1@t>"), mk(2, "<iq-m2@t>")],
        )
        .map_err(|e| e.to_string())?;
    let rdr = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let before =
        rdr.index_queue_entries().map_err(|e| e.to_string())?;
    assert_eq!(before.len(), 2);
    let high = before[1].0;
    assert!(high >= 2);
    let pruned =
        w.prune_index_queue(high).map_err(|e| e.to_string())?;
    assert_eq!(pruned, 2);
    assert!(
        rdr.index_queue_entries()
            .map_err(|e| e.to_string())?
            .is_empty()
    );
    w.shutdown().map_err(|e| e.to_string())?;

    let w2 = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let _ = w2
        .import_overviews(sid, vec![mk(3, "<iq-m3@t>")])
        .map_err(|e| e.to_string())?;
    let after =
        rdr.index_queue_entries().map_err(|e| e.to_string())?;
    assert_eq!(after.len(), 1);
    assert!(
        after[0].0 > high,
        "expected seq > {high}, got {}",
        after[0].0
    );
    w2.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn group_wire_projection_and_maildir_bytes_skip_article_scan()
-> Result<(), String> {
    use crate::{
        GroupKind, NewOplogEntry, OplogCompletion, OplogOp,
        OplogState,
    };
    let dir = std::env::temp_dir()
        .join(format!("nnus-store-grp-proj-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;

    let imap_sid = w
        .ensure_server("imap", "fastmail", r#"{"host":"imap.ex"}"#)
        .map_err(|e| e.to_string())?;
    let inbox = w
        .ensure_group(imap_sid, "INBOX", GroupKind::Mailbox.as_i64())
        .map_err(|e| e.to_string())?;
    w.set_group_params(
        inbox,
        Some(concat!(
            r#"{"special_use":"\\Inbox","#,
            r#""subject_fallback":false,"visible":true}"#,
        )),
    )
    .map_err(|e| e.to_string())?;

    let feed_sid = w
        .ensure_server("feed", "feeds", "{}")
        .map_err(|e| e.to_string())?;
    let fg = w
        .ensure_group(
            feed_sid,
            "broken.rss",
            GroupKind::Feed.as_i64(),
        )
        .map_err(|e| e.to_string())?;
    w.upsert_feed_state(FeedStateUpdate {
        group_id: fg,
        etag: None,
        last_modified: None,
        last_fetch: 1_767_000_100,
        next_fetch: 1_767_001_000,
        http_status: Some(404),
        error: Some("HTTP 404 Not Found".to_owned()),
    })
    .map_err(|e| e.to_string())?;

    let md_sid = w
        .ensure_server("maildir", "work-md", r#"{"path":"/mail"}"#)
        .map_err(|e| e.to_string())?;
    let md_gid = w
        .ensure_group(md_sid, "INBOX", GroupKind::Mailbox.as_i64())
        .map_err(|e| e.to_string())?;
    w.commit_maildir_scan(MaildirScanCommit {
        group_id: md_gid,
        rel_path: "INBOX".to_owned(),
        cur_mtime_ns: 100,
        new_mtime_ns: 100,
        scanned_at: 1_767_000_200,
        added: vec![
            MaildirNewEntry {
                subdir: "cur".to_owned(),
                filename: "1700.P1Q1,U=1:2,S".to_owned(),
                base_prefix: "1700.P1Q1,U=1".to_owned(),
                uid: Some(1),
                disk_flags: "S".to_owned(),
                size: 4096,
                mtime_ns: 100,
                mid: "md-1@ex".to_owned(),
                mid_h: mid_hash("md-1@ex"),
                subject: "One".to_owned(),
                author: "Alice <a@ex>".to_owned(),
                date: Some(1_767_000_000),
                refs: None,
                ref_mids: Vec::new(),
                refs_malformed: false,
                subj_h: None,
                lines: Some(10),
                mime_class: None,
                extra: None,
                body_h: None,
            },
            MaildirNewEntry {
                subdir: "new".to_owned(),
                filename: "1701.P2Q2,U=2".to_owned(),
                base_prefix: "1701.P2Q2,U=2".to_owned(),
                uid: Some(2),
                disk_flags: String::new(),
                size: 2048,
                mtime_ns: 101,
                mid: "md-2@ex".to_owned(),
                mid_h: mid_hash("md-2@ex"),
                subject: "Two".to_owned(),
                author: "Bob <b@ex>".to_owned(),
                date: Some(1_767_000_010),
                refs: None,
                ref_mids: Vec::new(),
                refs_malformed: false,
                subj_h: None,
                lines: Some(5),
                mime_class: None,
                extra: None,
                body_h: None,
            },
        ],
        updated: Vec::new(),
        removed: Vec::new(),
    })
    .map_err(|e| e.to_string())?;

    // Enqueue 3 sync_oplog rows: 1 pending, 1 failed, 1 done.
    let seqs = w
        .enqueue_oplog(vec![
            NewOplogEntry {
                group_id: inbox,
                epoch: Epoch::new(0),
                artnum: 1,
                op: OplogOp::AddFlags,
                arg: Some("S".to_owned()),
                base_modseq: None,
            },
            NewOplogEntry {
                group_id: inbox,
                epoch: Epoch::new(0),
                artnum: 2,
                op: OplogOp::AddFlags,
                arg: Some("F".to_owned()),
                base_modseq: None,
            },
            NewOplogEntry {
                group_id: inbox,
                epoch: Epoch::new(0),
                artnum: 3,
                op: OplogOp::RemoveFlags,
                arg: Some("S".to_owned()),
                base_modseq: None,
            },
        ])
        .map_err(|e| e.to_string())?;
    let _ = w
        .complete_oplog_batch(vec![
            OplogCompletion {
                seq: seqs[1],
                state: OplogState::Failed,
                error: Some("server rejected".to_owned()),
                increment_tries: true,
            },
            OplogCompletion {
                seq: seqs[2],
                state: OplogState::Done,
                error: None,
                increment_tries: false,
            },
        ])
        .map_err(|e| e.to_string())?;

    let rdr = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let wire =
        rdr.group_list_wire(1, 9).map_err(|e| e.to_string())?;
    assert_eq!(wire.len(), 3);

    let r_imap = wire
        .iter()
        .find(|r| r.gid == inbox.get())
        .ok_or("imap group missing")?;
    assert_eq!(r_imap.server_name, "fastmail");
    assert_eq!(r_imap.server_kind, "imap");
    assert!(
        r_imap
            .params
            .as_deref()
            .is_some_and(|p| p.contains("Inbox"))
    );

    let r_feed = wire
        .iter()
        .find(|r| r.gid == fg.get())
        .ok_or("feed group missing")?;
    assert_eq!(r_feed.server_kind, "feed");
    assert_eq!(r_feed.feed_http_status, Some(404));
    assert_eq!(
        r_feed.feed_error.as_deref(),
        Some("HTTP 404 Not Found")
    );
    assert_eq!(r_feed.feed_last_fetch, Some(1_767_000_100));

    let r_md = wire
        .iter()
        .find(|r| r.gid == md_gid.get())
        .ok_or("maildir group missing")?;
    assert_eq!(r_md.server_kind, "maildir");
    assert_eq!(r_md.maildir_last_scan, Some(1_767_000_200));

    let counts =
        rdr.oplog_group_counts().map_err(|e| e.to_string())?;
    assert_eq!(counts.get(&inbox.get()), Some(&(1, 1)));
    assert_eq!(counts.len(), 1);

    let mbytes =
        rdr.maildir_group_bytes().map_err(|e| e.to_string())?;
    assert_eq!(mbytes.get(&md_gid.get()), Some(&6144));
    assert_eq!(mbytes.len(), 1);

    // Verify EXPLAIN QUERY PLAN never scans `article` or
    // `group_article`.
    let raw_conn =
        Connection::open(&db).map_err(|e| e.to_string())?;
    let queries = [
        concat!(
            "EXPLAIN QUERY PLAN ",
            "SELECT g.id, g.server, s.name, s.kind, fs.error, ",
            "mfs.last_scan FROM group_info g ",
            "JOIN server s ON s.id = g.server ",
            "LEFT JOIN feed_state fs ON fs.grp = g.id ",
            "LEFT JOIN maildir_folder_state mfs ON mfs.grp = g.id ",
            "WHERE g.level >= 1 AND g.level <= 5 ORDER BY g.pos, g.id"
        ),
        concat!(
            "EXPLAIN QUERY PLAN ",
            "SELECT me.grp, COALESCE(SUM(me.size), 0) ",
            "FROM maildir_entry me ",
            "JOIN group_info g ",
            "  ON g.id = me.grp AND g.epoch = me.epoch ",
            "GROUP BY me.grp"
        ),
    ];
    for q in queries {
        let mut stmt =
            raw_conn.prepare(q).map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        while let Some(r) = rows.next().map_err(|e| e.to_string())? {
            let detail: String =
                r.get(3).map_err(|e| e.to_string())?;
            assert!(
                !detail.contains("article"),
                "unexpected article scan in query plan: {detail}"
            );
        }
    }

    w.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
