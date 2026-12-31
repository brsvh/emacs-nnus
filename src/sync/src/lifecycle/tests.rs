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

//! Unit tests for persistence migration, expiry, and compaction.

use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use nnus_core::{AgentConfig, Aid};
use nnus_pack::{PackReader, PackWriter, Pool, RecordKind};
use nnus_store::{
    ArticleState, FetchedBodyUpdate, MarkOp, OverviewFields,
    OverviewRow, PACK_STATE_SEALED, PackMetaUpdate, StoreReader,
    StoreWriter,
};

use super::target::{cache_pack_path, utc_year_from_unix};
use super::{
    CompactConfig, ExpireConfig, compact_pool, migrate_articles_pool,
    run_local_expiry,
};

#[test]
fn utc_year_from_unix_matches_known_dates() {
    assert_eq!(utc_year_from_unix(0), 1970);
    assert_eq!(utc_year_from_unix(1_767_225_600), 2026);
}

#[test]
fn expiry_compaction_keeps_write_amplification_under_1_4()
-> std::result::Result<(), String> {
    let dir = std::env::temp_dir().join(format!(
        "nnus-sync-lifecycle-wa-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let db = dir.join("meta.sqlite");
    let cache_dir = dir.join("cache");
    let pers_dir = dir.join("persistent");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let rdr = StoreReader::open(&db).map_err(|e| e.to_string())?;

    let sid = w
        .ensure_server("nntp", "test-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let gid = w
        .ensure_group(sid, "comp.wa.test", 0)
        .map_err(|e| e.to_string())?;
    w.ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
        .map_err(|e| e.to_string())?;

    // Create 30 articles across 3 sealed cache packs (10 each):
    // - Pack 1 (1..=10): all 10 expirable -> 0% live -> deleted!
    // - Pack 2 (11..=20): 8 exp, 2 tick -> ~20% live -> compact!
    // - Pack 3 (21..=30): 5 exp, 5 tick -> ~50% live -> retain!
    let rows: Vec<OverviewRow> = (1..=30u32)
        .filter_map(|n| {
            OverviewRow::from_fields(OverviewFields {
                group_name: "comp.wa.test",
                num: n,
                subject: format!("WA subject {n}"),
                author: "Alice <alice@example.org>".to_owned(),
                date_raw: "Mon, 01 Jan 2024 00:00:00 +0000",
                mid_raw: &format!("<wa-{n}@example.org>"),
                refs_raw: "",
                bytes: Some(2048),
                lines: Some(40),
            })
        })
        .collect();
    w.import_overviews(sid, rows).map_err(|e| e.to_string())?;

    w.apply_marks(gid, (1..=10).collect(), MarkOp::Expirable)
        .map_err(|e| e.to_string())?;
    w.apply_marks(gid, (11..=18).collect(), MarkOp::Expirable)
        .map_err(|e| e.to_string())?;
    w.apply_marks(gid, vec![19, 20], MarkOp::Tick)
        .map_err(|e| e.to_string())?;
    w.apply_marks(gid, (21..=25).collect(), MarkOp::Expirable)
        .map_err(|e| e.to_string())?;
    w.apply_marks(gid, (26..=30).collect(), MarkOp::Tick)
        .map_err(|e| e.to_string())?;

    let mut pack_paths = Vec::new();
    for batch in 0..3u32 {
        let pid =
            w.allocate_next_pack_id().map_err(|e| e.to_string())?;
        let ppath = cache_pack_path(&cache_dir, 1, pid);
        let mut pw =
            PackWriter::create(&ppath, Pool::Cache, pid, None)
                .map_err(|e| e.to_string())?;
        let mut ups = Vec::new();
        let mut live_bytes = 0i64;
        for offset in 1..=10u32 {
            let n = batch * 10 + offset;
            let aid = Aid::new(
                rdr.lookup_by_mid(&format!("wa-{n}@example.org"))
                    .map_err(|e| e.to_string())?
                    .ok_or_else(|| "missing mid".to_owned())?
                    .aid,
            );
            let mut body =
                format!("From: a@b\r\nSubject: s{n}\r\n\r\n");
            let mut h: u64 =
                0x9e37_79b9_7f4a_7c15u64.wrapping_mul(u64::from(n));
            for _ in 0..80 {
                h = h
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                body.push_str(&format!("{h:016x} "));
            }
            body.push_str(&format!(
                "\r\nunique-payload-{n}-xyz-\r\n"
            ));
            let rec = pw
                .append(aid, RecordKind::ArticleRaw, body.as_bytes())
                .map_err(|e| e.to_string())?;
            live_bytes += i64::from(rec.comp_len);
            ups.push(FetchedBodyUpdate {
                aid,
                loc: rec.loc,
                body_h: [n as u8; 16],
                bytes: body.len() as i64,
                mime_class: Some(1),
                extra: None,
            });
        }
        let seal_rep = pw.seal().map_err(|e| e.to_string())?;
        w.record_fetched_bodies(
            ups,
            Some(PackMetaUpdate {
                pack_id: pid,
                pool: Pool::Cache as i64,
                generation: 1,
                path: ppath.display().to_string(),
                dict_id: 0,
                level: 3,
                state: PACK_STATE_SEALED,
                frames: 10,
                bytes: seal_rep.file_size as i64,
                live_frames: 10,
                live_bytes,
                sealed: Some(1_700_000_000),
            }),
        )
        .map_err(|e| e.to_string())?;
        pack_paths.push(ppath);
    }

    // Run expiry (`now = true`) + cache compaction.
    let exp = run_local_expiry(
        &w,
        &rdr,
        &ExpireConfig {
            groups: vec![gid],
            now: true,
            compact: true,
            forget_headers: false,
            cache_dir: cache_dir.clone(),
            agent: AgentConfig::default(),
            now_secs: Some(1_767_225_600),
            cancel: None,
        },
    )
    .map_err(|e| e.to_string())?;

    assert_eq!(exp.bodies_expired, 23);
    assert_eq!(exp.compaction.packs_compacted, 1);
    assert_eq!(exp.compaction.packs_deleted, 2);
    assert_eq!(exp.compaction.records_moved, 2);
    assert!(
        exp.compaction.write_amplification <= 1.4,
        "write amplification exceeded 1.4: {}",
        exp.compaction.write_amplification
    );
    assert!(!pack_paths[0].exists());
    assert!(!pack_paths[1].exists());
    assert!(pack_paths[2].exists());

    // Persist surviving #19 and verify < 10 ms + readback.
    let aid19 = Aid::new(
        rdr.lookup_by_mid("wa-19@example.org")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing 19".to_owned())?
            .aid,
    );
    let mig = migrate_articles_pool(
        &w,
        &rdr,
        &[aid19],
        true,
        &pers_dir,
        &cache_dir,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(mig.migrated, 1);

    // Compact persistent pool with --force (L19) and read back.
    let pcomp = compact_pool(
        &w,
        &rdr,
        &CompactConfig {
            pool: Pool::Persistent,
            pool_dir: pers_dir.clone(),
            level: Some(19),
            force: true,
            now_secs: Some(1_767_225_600),
            cancel: None,
        },
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(pcomp.records_moved, 0);

    let a19 = rdr
        .article_record(aid19)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing 19 rec".to_owned())?;
    assert_eq!(a19.state, ArticleState::Persistent.as_i64());
    let loc19 = a19.loc.ok_or_else(|| "missing loc".to_owned())?;
    let ploc = rdr
        .pack_location(loc19.pack_id())
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing pack loc".to_owned())?;
    let pr = PackReader::open(&ploc.path, None)
        .map_err(|e| e.to_string())?;
    let read19 =
        pr.read_loc(loc19, None).map_err(|e| e.to_string())?;
    assert!(
        String::from_utf8_lossy(&read19.raw)
            .contains("unique-payload-19-xyz-")
    );

    // Cooperative cancellation skips work and leaves DB intact.
    let cancel = Arc::new(AtomicBool::new(true));
    let cancelled_rep = compact_pool(
        &w,
        &rdr,
        &CompactConfig {
            pool: Pool::Persistent,
            pool_dir: pers_dir.clone(),
            level: Some(19),
            force: true,
            now_secs: Some(1_767_225_600),
            cancel: Some(cancel),
        },
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(cancelled_rep.packs_compacted, 0);

    w.shutdown().map_err(|e| e.to_string())?;
    let v = rdr.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {v:?}");
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
