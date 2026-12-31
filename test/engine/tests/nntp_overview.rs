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

//! Integration fault-injection tests against `mock_nntp` and
//! opt-in `NNUS_LIVE_NNTP_ENDPOINT` read-only audit E2E test.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use nnus_nntp::ServerPool;
use nnus_store::{MarkOp, StoreReader, StoreWriter};
use nnus_sync::{
    ActiveListSyncReport, BackfillConfig, BackfillReport,
    OverviewSyncReport, ResolvedNntpServer, SyncConfig, SyncError,
};
use nnus_test_support::harness::{find_nnusctl, with_test_store};
use nnus_test_support::mock_nntp::{
    MockArticle, MockGroup, MockNntpServer, MockNntpState,
};

async fn sync_nntp_overviews(
    db: &Path,
    cfg: &SyncConfig,
) -> Result<OverviewSyncReport, SyncError> {
    with_test_store(db, |w, r| async move {
        nnus_sync::sync_nntp_overviews(&w, &r, cfg).await
    })
    .await
}

async fn backfill_nntp_group(
    db: &Path,
    cfg: &BackfillConfig,
) -> Result<BackfillReport, SyncError> {
    with_test_store(db, |w, r| async move {
        nnus_sync::backfill_nntp_group(&w, &r, cfg).await
    })
    .await
}

async fn sync_nntp_active_list(
    db: &Path,
    resolved: &ResolvedNntpServer,
    pool: Option<&ServerPool>,
) -> Result<ActiveListSyncReport, SyncError> {
    with_test_store(db, |w, _r| async move {
        nnus_sync::sync_nntp_active_list(&w, resolved, pool).await
    })
    .await
}

fn temp_dir(label: &str) -> Result<PathBuf, String> {
    nnus_test_support::harness::temp_dir("nntp-ov", label)
}

fn sample_article(num: u32, id_tag: u32) -> MockArticle {
    let refs = if id_tag > 1 && !id_tag.is_multiple_of(3) {
        format!("<art-{}@mock.ex>", id_tag - 1)
    } else {
        String::new()
    };
    MockArticle {
        num,
        subject: format!("Mock post {id_tag}"),
        from: "Alice <alice@mock.ex>".to_owned(),
        date: format!(
            "Fri, 25 Dec 2026 12:{:02}:{:02} +0000",
            (id_tag / 60) % 60,
            id_tag % 60
        ),
        message_id: format!("<art-{id_tag}@mock.ex>"),
        references: refs,
        bytes: 1024,
        lines: 20,
        xref: Some(format!("mock g.test:{num}")),
    }
}

#[tokio::test]
async fn mock_missing_xref_and_over_500_hdr_fallback()
-> Result<(), String> {
    let dir = temp_dir("xref-500")?;

    // Case 1: OVERVIEW.FMT omits Xref:full -> zero HDR Xref!
    let mut st1 = MockNntpState {
        overview_fmt: vec![
            "Subject:".to_owned(),
            "From:".to_owned(),
            "Date:".to_owned(),
            "Message-ID:".to_owned(),
            "References:".to_owned(),
            ":bytes".to_owned(),
            ":lines".to_owned(),
        ],
        ..Default::default()
    };
    let mut arts = BTreeMap::new();
    for i in 1..=20u32 {
        arts.insert(i, sample_article(i, i));
    }
    st1.groups.insert(
        "g.noxref".to_owned(),
        MockGroup {
            low: 1,
            high: 20,
            status: None,
            description: None,
            articles: arts.clone(),
        },
    );

    let srv1 = MockNntpServer::start(st1)
        .await
        .map_err(|e| e.to_string())?;
    let db1 = dir.join("noxref.sqlite");
    let mut cfg1 = SyncConfig::new(srv1.endpoint(), "mock1");
    cfg1.group = Some("g.noxref".to_owned());
    let rep1 = sync_nntp_overviews(&db1, &cfg1)
        .await
        .map_err(|e| e.to_string())?;
    assert!(!rep1.has_xref);
    assert!(!rep1.used_hdr_fallback);
    assert_eq!(rep1.rows_downloaded, 20);
    assert!(rep1.invariants_ok);
    assert!(rep1.audit.is_strictly_readonly());
    assert!(
        !srv1
            .commands()
            .iter()
            .any(|c| c.to_ascii_uppercase().starts_with("HDR")),
        "unexpected HDR command when OVER succeeded: {:?}",
        srv1.commands()
    );

    // Case 2: Server rejects OVER with 500 -> automatic HDR fallback,
    // still NEVER requesting undeclared Xref!
    let mut st2 = MockNntpState {
        overview_fmt: vec![
            "Subject:".to_owned(),
            "From:".to_owned(),
            "Date:".to_owned(),
            "Message-ID:".to_owned(),
            "References:".to_owned(),
            ":bytes".to_owned(),
            ":lines".to_owned(),
        ],
        reject_over_500: true,
        ..Default::default()
    };
    st2.groups.insert(
        "g.hdrfb".to_owned(),
        MockGroup {
            low: 1,
            high: 20,
            status: None,
            description: None,
            articles: arts,
        },
    );
    let srv2 = MockNntpServer::start(st2)
        .await
        .map_err(|e| e.to_string())?;
    let db2 = dir.join("hdrfb.sqlite");
    let mut cfg2 = SyncConfig::new(srv2.endpoint(), "mock2");
    cfg2.group = Some("g.hdrfb".to_owned());
    let rep2 = sync_nntp_overviews(&db2, &cfg2)
        .await
        .map_err(|e| e.to_string())?;
    assert!(rep2.used_hdr_fallback);
    assert_eq!(rep2.rows_downloaded, 20);
    assert_eq!(rep2.messages_inserted, 20);
    assert!(rep2.invariants_ok);
    assert!(
        !srv2.commands().iter().any(|c| {
            c.to_ascii_uppercase().starts_with("HDR XREF")
        }),
        "must not query undeclared HDR Xref: {:?}",
        srv2.commands()
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn mock_holes_out_of_order_rising_low_and_epoch_reset()
-> Result<(), String> {
    let dir = temp_dir("holes-reset")?;
    let db = dir.join("meta.sqlite");

    // Build group with 30% holes (skip every num % 10 in 0, 3, 7)
    // and out-of-order responses.
    let mut st = MockNntpState {
        out_of_order: true,
        ..Default::default()
    };
    let mut arts = BTreeMap::new();
    for num in 101..=200u32 {
        if matches!(num % 10, 0 | 3 | 7) {
            continue;
        }
        arts.insert(num, sample_article(num, num));
    }
    let expected_initial = arts.len();
    st.groups.insert(
        "g.holes".to_owned(),
        MockGroup {
            low: 101,
            high: 200,
            status: None,
            description: None,
            articles: arts,
        },
    );

    let srv =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;
    let mut cfg = SyncConfig::new(srv.endpoint(), "mock");
    cfg.group = Some("g.holes".to_owned());

    // 1. Initial sync with 30% holes & out-of-order rows.
    let rep1 = sync_nntp_overviews(&db, &cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(rep1.rows_downloaded, expected_initial);
    assert_eq!(rep1.messages_inserted, expected_initial);
    assert!(rep1.invariants_ok);

    // Re-sync immediately: holes are already in OvSynced -> 0 rows!
    srv.clear_commands();
    let rep_noop = sync_nntp_overviews(&db, &cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(rep_noop.rows_downloaded, 0);
    assert!(
        !srv.commands()
            .iter()
            .any(|c| c.to_ascii_uppercase().starts_with("OVER")),
        "holes should not trigger re-fetch: {:?}",
        srv.commands()
    );

    // Mark articles 111, 121, 131 as Read before epoch reset.
    {
        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let gid = reader
            .resolve_group("g.holes")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing g.holes".to_owned())?;
        writer
            .apply_marks(gid, vec![111, 121, 131], MarkOp::Read)
            .map_err(|e| e.to_string())?;
        writer.shutdown().map_err(|e| e.to_string())?;
    }

    // 2. Simulate rising active_low (101 -> 120): ServerGone set.
    srv.mutate(|s| {
        if let Some(g) = s.groups.get_mut("g.holes") {
            g.low = 120;
            g.articles.retain(|&k, _| k >= 120);
        }
    });
    let _rep_low = sync_nntp_overviews(&db, &cfg)
        .await
        .map_err(|e| e.to_string())?;
    {
        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let gid = reader
            .resolve_group("g.holes")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing g.holes".to_owned())?;
        let fs = reader
            .group_sync_state(gid)
            .map_err(|e| e.to_string())?;
        assert!(fs.server_gone.contains(101));
        assert!(fs.server_gone.contains(119));
        assert!(!fs.server_gone.contains(120));
    }

    // 3. Simulate server numbering reset (high drops from 200 -> 144,
    //    with new low=130 > old active_low=120 to verify stale
    //    old-epoch `active_low` never pollutes new `ServerGone`).
    //    Renumber articles 121, 131, 141 to 130, 131, 132 plus new
    //    articles 133..=144 (15 total).
    srv.mutate(|s| {
        let mut new_arts = BTreeMap::new();
        new_arts.insert(130, sample_article(130, 121));
        new_arts.insert(131, sample_article(131, 131));
        new_arts.insert(132, sample_article(132, 141));
        for n in 133..=144u32 {
            new_arts.insert(n, sample_article(n, 500 + n));
        }
        s.groups.insert(
            "g.holes".to_owned(),
            MockGroup {
                low: 130,
                high: 144,
                status: None,
                description: None,
                articles: new_arts,
            },
        );
    });
    srv.clear_commands();
    let rep_reset = sync_nntp_overviews(&db, &cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(rep_reset.epoch_remaps.len(), 1);
    let remap = &rep_reset.epoch_remaps[0];
    assert_eq!(remap.old_epoch, 0);
    assert_eq!(remap.new_epoch, 1);
    assert_eq!(remap.remapped_articles, 3);
    // 121 & 131 migrated Read; 111 was pruned -> dropped.
    assert_eq!(remap.marks_migrated, 2);
    assert_eq!(remap.marks_dropped, 1);
    assert!(
        srv.commands().iter().any(|c| {
            c.to_ascii_uppercase().starts_with("HDR MESSAGE-ID")
        }),
        "expected HDR Message-ID on reset"
    );

    // Verify new epoch active marks, archived kind=100 bitmap, old
    // epoch coexistence, and full db verify!
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let ver = reader.verify().map_err(|e| e.to_string())?;
    assert!(ver.ok, "db verify failed after reset: {:?}", ver.errors);
    let (old_cnt, new_cnt, old_epoch_cnt): (i64, i64, i64) = reader
        .with_conn(|c| {
            let o: i64 = c.query_row(
                "SELECT count(*) FROM group_article WHERE epoch = 0",
                [],
                |r| r.get(0),
            )?;
            let n: i64 = c.query_row(
                "SELECT count(*) FROM group_article WHERE epoch = 1",
                [],
                |r| r.get(0),
            )?;
            let a: i64 = c.query_row(
                "SELECT count(*) FROM mark WHERE kind = 100",
                [],
                |r| r.get(0),
            )?;
            Ok((o, n, a))
        })
        .map_err(|e| e.to_string())?;
    assert!(old_cnt > 0);
    assert_eq!(new_cnt, 15);
    assert_eq!(old_epoch_cnt, 1);

    // New epoch 1 must NOT inherit old-epoch ServerGone [120..=129].
    let gid = reader
        .resolve_group("g.holes")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing g.holes".to_owned())?;
    let fs_new =
        reader.group_sync_state(gid).map_err(|e| e.to_string())?;
    assert!(
        fs_new.server_gone.is_empty(),
        "stale active_low polluted new epoch ServerGone: {:?}",
        fs_new.server_gone
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn mock_backfill_past_srv_low_and_refetch_forgotten()
-> Result<(), String> {
    let dir = temp_dir("backfill")?;
    let db = dir.join("meta.sqlite");

    let mut st = MockNntpState::default();
    let mut arts = BTreeMap::new();
    for num in 50..=100u32 {
        arts.insert(num, sample_article(num, num));
    }
    st.groups.insert(
        "g.hist".to_owned(),
        MockGroup {
            low: 50,
            high: 100,
            status: None,
            description: None,
            articles: arts,
        },
    );
    let srv =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;

    // Seed a sliding-window state where only 81..=100 were synced.
    {
        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let acct = writer
            .ensure_server("nntp", "mock", "{}")
            .map_err(|e| e.to_string())?;
        let gid = writer
            .ensure_group(acct, "g.hist", 0)
            .map_err(|e| e.to_string())?;
        let rows: Vec<_> = (81..=100u32)
            .filter_map(|n| {
                let a = sample_article(n, n);
                nnus_store::OverviewRow::from_fields(
                    nnus_store::OverviewFields {
                        group_name: "g.hist",
                        num: n,
                        subject: a.subject,
                        author: a.from,
                        date_raw: &a.date,
                        mid_raw: &a.message_id,
                        refs_raw: &a.references,
                        bytes: Some(a.bytes),
                        lines: Some(a.lines),
                    },
                )
            })
            .collect();
        writer
            .import_overviews(acct, rows)
            .map_err(|e| e.to_string())?;
        writer
            .update_group_watermarks(
                gid,
                Some(50),
                Some(100),
                Some(51),
                Some(81),
                Some(100),
            )
            .map_err(|e| e.to_string())?;
        writer.shutdown().map_err(|e| e.to_string())?;
    }

    // Backfill 40 downward from 80 -> crosses active_low=50 (41..=49
    // marked server_gone, 50..=80 fetched).
    let bf_cfg = BackfillConfig {
        endpoint: srv.endpoint(),
        server_name: "mock".to_owned(),
        group: "g.hist".to_owned(),
        count: 40,
        refetch_forgotten: false,
        over_batch_size: 100,
        max_in_flight: 16,
        connect: None,
        auth: None,
        pool: None,
    };
    let rep1 = backfill_nntp_group(&db, &bf_cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(rep1.rows_fetched, 31);
    assert_eq!(rep1.server_gone_marked, 9);
    assert!(rep1.reached_srv_low);
    assert_eq!(rep1.new_ov_low, Some(50));

    // Second backfill from ov_low=50 -> must not loop, 0 fetched.
    let rep2 = backfill_nntp_group(&db, &bf_cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(rep2.rows_fetched, 0);
    assert!(rep2.reached_srv_low);

    // Mark articles 90..=92 as forgotten (xflags |= 4, NULL headers),
    // verify regular sync does NOT refetch them, then verify
    // --refetch-forgotten restores them and queues index_queue op=1.
    {
        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        writer
            .with_write_tx(|tx| {
                tx.execute(
                    concat!(
                        "UPDATE article SET xflags = xflags | 4, ",
                        "subject = NULL, author = NULL, refs = NULL ",
                        "WHERE mid IN ('art-90@mock.ex', ",
                        "'art-91@mock.ex', 'art-92@mock.ex')"
                    ),
                    [],
                )?;
                Ok(())
            })
            .map_err(|e| e.to_string())?;
        writer.shutdown().map_err(|e| e.to_string())?;
    }

    let mut sync_cfg = SyncConfig::new(srv.endpoint(), "mock");
    sync_cfg.group = Some("g.hist".to_owned());
    let reg = sync_nntp_overviews(&db, &sync_cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(reg.rows_downloaded, 0);

    let iq_before: i64 = StoreReader::open(&db)
        .map_err(|e| e.to_string())?
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT count(*) FROM index_queue WHERE op = 1",
                [],
                |r| r.get(0),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(iq_before, 51);

    let fg_cfg = BackfillConfig {
        refetch_forgotten: true,
        count: 0,
        ..bf_cfg
    };
    let fg_rep = backfill_nntp_group(&db, &fg_cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(fg_rep.restored_forgotten, 3);

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let (still_fg, iq_cnt): (i64, i64) = reader
        .with_conn(|c| {
            let fg: i64 = c.query_row(
                concat!(
                    "SELECT count(*) FROM article ",
                    "WHERE (xflags & 4) <> 0"
                ),
                [],
                |r| r.get(0),
            )?;
            let iq: i64 = c.query_row(
                "SELECT count(*) FROM index_queue WHERE op = 1",
                [],
                |r| r.get(0),
            )?;
            Ok((fg, iq))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(still_fg, 0);
    assert_eq!(iq_cnt - iq_before, 3);

    // Verify combining `count > 0` AND `refetch_forgotten = true`
    // executes both historical backfill and forgotten restoration.
    {
        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let gid = StoreReader::open(&db)
            .map_err(|e| e.to_string())?
            .resolve_group("g.hist")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing g.hist".to_owned())?;
        writer
            .with_write_tx(move |tx| {
                tx.execute(
                    concat!(
                        "UPDATE article SET xflags = xflags | 4, ",
                        "subject = NULL, author = NULL, refs = NULL ",
                        "WHERE mid = 'art-95@mock.ex'"
                    ),
                    [],
                )?;
                tx.execute(
                    "UPDATE group_info SET ov_low = 70 WHERE id = ?1",
                    [gid.get()],
                )?;
                Ok(())
            })
            .map_err(|e| e.to_string())?;
        writer.shutdown().map_err(|e| e.to_string())?;
    }
    let combo_cfg = BackfillConfig {
        refetch_forgotten: true,
        count: 5,
        ..fg_cfg
    };
    let combo_rep = backfill_nntp_group(&db, &combo_cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(combo_rep.restored_forgotten, 1);
    assert_eq!(combo_rep.new_ov_low, Some(65));

    // Exercise nnusctl bench nntp --read-only --suite overview CLI.
    if let Some(nnusctl) = find_nnusctl() {
        let ep = srv.endpoint();
        let out = tokio::task::spawn_blocking(move || {
            Command::new(&nnusctl)
                .args([
                    "bench",
                    "nntp",
                    &ep,
                    "--read-only",
                    "--suite",
                    "overview",
                    "--json",
                ])
                .output()
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        assert!(
            out.status.success(),
            "bench nntp failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let val: serde_json::Value =
            serde_json::from_slice(&out.stdout)
                .map_err(|e| e.to_string())?;
        assert_eq!(val["rows"], 51);
        assert_eq!(val["strictly_readonly"], true);
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn partial_bulk_sync_failure_still_threads_committed_groups()
-> Result<(), String> {
    let dir = temp_dir("partial-bulk")?;
    let db = dir.join("meta.sqlite");

    // group.a has a 3-message thread (1 <- 2 <- 3); group.b fails on
    // OVER during the first bulk sync, then succeeds on retry.
    let mut st = MockNntpState::default();
    let mut ga = BTreeMap::new();
    let mut a1 = sample_article(1, 1);
    a1.references = String::new();
    let mut a2 = sample_article(2, 2);
    a2.references = "<art-1@mock.ex>".to_owned();
    let mut a3 = sample_article(3, 3);
    a3.references = "<art-1@mock.ex> <art-2@mock.ex>".to_owned();
    ga.insert(1, a1);
    ga.insert(2, a2);
    ga.insert(3, a3);

    let mut gb = BTreeMap::new();
    gb.insert(1, sample_article(1, 10));
    gb.insert(2, sample_article(2, 11));

    st.groups.insert(
        "group.a".to_owned(),
        MockGroup {
            low: 1,
            high: 3,
            status: None,
            description: None,
            articles: ga,
        },
    );
    st.groups.insert(
        "group.b".to_owned(),
        MockGroup {
            low: 1,
            high: 2,
            status: None,
            description: None,
            articles: gb,
        },
    );
    st.fail_over_group = Some("group.b".to_owned());

    let srv =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking({
        let p = db.clone();
        move || -> Result<(), String> {
            let w =
                StoreWriter::open(&p).map_err(|e| e.to_string())?;
            let s = w
                .ensure_server("nntp", "mock", "{}")
                .map_err(|e| e.to_string())?;
            w.ensure_group(s, "group.a", 0)
                .map_err(|e| e.to_string())?;
            w.ensure_group(s, "group.b", 0)
                .map_err(|e| e.to_string())?;
            w.shutdown().map_err(|e| e.to_string())?;
            Ok(())
        }
    })
    .await
    .map_err(|e| e.to_string())??;
    let mut cfg = SyncConfig::new(srv.endpoint(), "mock");
    cfg.max_conns = 1;

    // First bulk sync commits group.a (larger) then fails on group.b.
    let first = sync_nntp_overviews(&db, &cfg).await;
    assert!(first.is_err(), "expected failure on group.b");

    // Clear fault and retry -> incremental sync of group.b only.
    srv.mutate(|s| s.fail_over_group = None);
    let second = sync_nntp_overviews(&db, &cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert!(second.invariants_ok);

    // group.a's 3-message thread must be threaded (NOT flat roots)!
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let (a1_id, a2_par, a3_par, a3_root): (
        i64,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    ) = reader
        .with_conn(|c| {
            let id1: i64 = c.query_row(
                "SELECT id FROM article WHERE mid = 'art-1@mock.ex'",
                [],
                |r| r.get(0),
            )?;
            let p2: Option<i64> = c.query_row(
                concat!(
                    "SELECT parent FROM article ",
                    "WHERE mid = 'art-2@mock.ex'"
                ),
                [],
                |r| r.get(0),
            )?;
            let (p3, r3): (Option<i64>, Option<i64>) = c.query_row(
                concat!(
                    "SELECT parent, root FROM article ",
                    "WHERE mid = 'art-3@mock.ex'"
                ),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok((id1, p2, p3, r3))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(a2_par, Some(a1_id), "group.a art-2 left unthreaded");
    assert!(a3_par.is_some(), "group.a art-3 left unthreaded");
    assert_eq!(a3_root, Some(a1_id));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn backfill_refetch_forgotten_stitches_provisional_override()
-> Result<(), String> {
    let dir = temp_dir("bf-fg-stitch")?;
    let db = dir.join("meta.sqlite");

    // G (1) <- P (2) <- F (3, refs=[G, P]) <- C (4, refs=[G, F])
    let mut g = MockGroup {
        low: 1,
        high: 4,
        ..Default::default()
    };
    g.articles.insert(
        1,
        MockArticle {
            num: 1,
            subject: "Root".to_owned(),
            from: "A <a@ex>".to_owned(),
            date: "Fri, 26 Dec 2026 01:00:00 +0000".to_owned(),
            message_id: "<bf-g@ex>".to_owned(),
            references: String::new(),
            bytes: 100,
            lines: 4,
            xref: None,
        },
    );
    g.articles.insert(
        2,
        MockArticle {
            num: 2,
            subject: "Re: Root".to_owned(),
            from: "B <b@ex>".to_owned(),
            date: "Fri, 26 Dec 2026 02:00:00 +0000".to_owned(),
            message_id: "<bf-p@ex>".to_owned(),
            references: "<bf-g@ex>".to_owned(),
            bytes: 100,
            lines: 4,
            xref: None,
        },
    );
    g.articles.insert(
        3,
        MockArticle {
            num: 3,
            subject: "Re: Root".to_owned(),
            from: "C <c@ex>".to_owned(),
            date: "Fri, 26 Dec 2026 03:00:00 +0000".to_owned(),
            message_id: "<bf-f@ex>".to_owned(),
            references: "<bf-g@ex> <bf-p@ex>".to_owned(),
            bytes: 100,
            lines: 4,
            xref: None,
        },
    );
    g.articles.insert(
        4,
        MockArticle {
            num: 4,
            subject: "Re: Root".to_owned(),
            from: "D <d@ex>".to_owned(),
            date: "Fri, 26 Dec 2026 04:00:00 +0000".to_owned(),
            message_id: "<bf-c@ex>".to_owned(),
            references: "<bf-g@ex> <bf-f@ex>".to_owned(),
            bytes: 100,
            lines: 4,
            xref: None,
        },
    );

    let mut st = MockNntpState::default();
    st.groups.insert("g.bf".to_owned(), g);
    let srv =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;

    let mut cfg = SyncConfig::new(srv.endpoint(), "mock");
    cfg.group = Some("g.bf".to_owned());
    cfg.max_conns = 1;
    let rep = sync_nntp_overviews(&db, &cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert!(rep.invariants_ok);

    // Mark F Forgotten and run full rethread -> C infers provisional
    // parent F -> G.
    let (aid_g, aid_p, aid_f): (i64, i64, i64) =
        tokio::task::spawn_blocking({
            let p = db.clone();
            move || -> Result<(i64, i64, i64), String> {
                let w = StoreWriter::open(&p)
                    .map_err(|e| e.to_string())?;
                let ids = w
                    .with_write_tx(|tx| {
                        let g_id: i64 = tx.query_row(
                            concat!(
                                "SELECT id FROM article ",
                                "WHERE mid = 'bf-g@ex'"
                            ),
                            [],
                            |r| r.get(0),
                        )?;
                        let p_id: i64 = tx.query_row(
                            concat!(
                                "SELECT id FROM article ",
                                "WHERE mid = 'bf-p@ex'"
                            ),
                            [],
                            |r| r.get(0),
                        )?;
                        let f_id: i64 = tx.query_row(
                            concat!(
                                "SELECT id FROM article ",
                                "WHERE mid = 'bf-f@ex'"
                            ),
                            [],
                            |r| r.get(0),
                        )?;
                        tx.execute(
                            concat!(
                                "UPDATE article ",
                                "SET xflags = xflags | 4, ",
                                "subject = NULL, author = NULL, ",
                                "refs = NULL WHERE id = ?1"
                            ),
                            [f_id],
                        )?;
                        Ok((g_id, p_id, f_id))
                    })
                    .map_err(|e| e.to_string())?;
                let rr = nnus_thread::rethread(&w, None)
                    .map_err(|e| e.to_string())?;
                assert!(rr.invariants.ok);
                w.shutdown().map_err(|e| e.to_string())?;
                Ok(ids)
            }
        })
        .await
        .map_err(|e| e.to_string())??;

    // Confirm F is provisionally attached to G before backfill.
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let pre_par: Option<i64> = reader
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT parent FROM article WHERE id = ?1",
                [aid_f],
                |r| r.get(0),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(pre_par, Some(aid_g));
    drop(reader);

    // Backfill --refetch-forgotten must restore headers AND stitch F
    // onto its authoritative parent P.
    let bf_cfg = BackfillConfig {
        endpoint: srv.endpoint(),
        server_name: "mock".to_owned(),
        group: "g.bf".to_owned(),
        count: 0,
        refetch_forgotten: true,
        over_batch_size: 100,
        max_in_flight: 4,
        connect: None,
        auth: None,
        pool: None,
    };
    let bf_rep = backfill_nntp_group(&db, &bf_cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(bf_rep.restored_forgotten, 1);

    let reader2 =
        StoreReader::open(&db).map_err(|e| e.to_string())?;
    let (post_par, post_tf): (Option<i64>, i64) = reader2
        .with_conn(|c| {
            Ok(c.query_row(
                concat!(
                    "SELECT parent, thread_flags FROM article ",
                    "WHERE id = ?1"
                ),
                [aid_f],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(post_par, Some(aid_p));
    assert_eq!(post_tf & (1 << 4), 0);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

/// Live read-only audit E2E test against an opt-in NNTP server
/// configured via `NNUS_LIVE_NNTP_ENDPOINT`.
#[tokio::test]
#[ignore = "requires NNUS_LIVE_NNTP_ENDPOINT read-only archive"]
async fn live_readonly_overviews_and_audit() -> Result<(), String> {
    let endpoint =
        std::env::var("NNUS_LIVE_NNTP_ENDPOINT").map_err(|_| {
            "set NNUS_LIVE_NNTP_ENDPOINT to a read-only NNTP server"
                .to_owned()
        })?;
    let ctl = find_nnusctl()
        .ok_or_else(|| "missing built nnusctl binary".to_owned())?;
    let out = Command::new(ctl)
        .args([
            "bench",
            "nntp",
            &endpoint,
            "--read-only",
            "--suite",
            "overview",
            "--conns",
            "4",
            "--batch",
            "1000",
            "--json",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        out.status.success(),
        "overview bench failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rep: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(rep["strictly_readonly"].as_bool(), Some(true));
    assert!(rep["rows"].as_u64().unwrap_or(0) > 0);
    let secs = rep["secs"].as_f64().unwrap_or(f64::INFINITY);
    assert!(secs <= 15.0, "download took {secs:.2}s > 15s");
    assert!(
        rep["audit"]["counts"].get("HDR").is_none(),
        "live overview bench should use OVER, not HDR: {}",
        rep["audit"]
    );
    Ok(())
}

#[tokio::test]
async fn list_active_persists_all_six_status_flags_and_zombie_level()
-> Result<(), String> {
    use nnus_store::{
        LEVEL_DEFAULT_SUBSCRIBED, LEVEL_KILLED, LEVEL_SUBSCRIBED_MAX,
        LEVEL_ZOMBIE, PostingPolicy,
    };

    let dir = temp_dir("active-status-zombie")?;
    let db = dir.join("meta.sqlite");

    // Pre-subscribe one group before full-server LIST ACTIVE sync.
    tokio::task::spawn_blocking({
        let p = db.clone();
        move || -> Result<(), String> {
            let w =
                StoreWriter::open(&p).map_err(|e| e.to_string())?;
            let s = w
                .ensure_server("nntp", "mock", "{}")
                .map_err(|e| e.to_string())?;
            w.ensure_group(s, "g.open", 0)
                .map_err(|e| e.to_string())?;
            w.shutdown().map_err(|e| e.to_string())?;
            Ok(())
        }
    })
    .await
    .map_err(|e| e.to_string())??;

    let mut st = MockNntpState::default();
    let specs = [
        ("g.open", "y"),
        ("g.mod", "m"),
        ("g.ro", "n"),
        ("g.unavail", "x"),
        ("g.junk", "j"),
        ("g.alias", "=g.open"),
        ("g.explicit", "m"),
    ];
    for (idx, (name, flag)) in specs.iter().enumerate() {
        let mut g = MockGroup {
            low: 1,
            high: 1,
            status: Some((*flag).to_owned()),
            ..Default::default()
        };
        g.articles.insert(
            1,
            MockArticle {
                num: 1,
                subject: format!("Subj {name}"),
                from: "A <a@ex>".to_owned(),
                date: "Fri, 26 Dec 2026 01:00:00 +0000".to_owned(),
                message_id: format!("<act-{idx}@ex>"),
                references: String::new(),
                bytes: 80,
                lines: 2,
                xref: None,
            },
        );
        st.groups.insert((*name).to_owned(), g);
    }

    let srv =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;

    // 1. Explicit `--group g.explicit` creates at level 3 and
    //    and records its `active_status = "m"`.
    let mut exp_cfg = SyncConfig::new(srv.endpoint(), "mock");
    exp_cfg.group = Some("g.explicit".to_owned());
    exp_cfg.max_conns = 1;
    sync_nntp_overviews(&db, &exp_cfg)
        .await
        .map_err(|e| e.to_string())?;

    // 2. Active-list discovery persists the other 5 unknown groups
    //    as level 8 (zombie), preserving g.open and g.explicit at
    //    level 3, without downloading any overviews.
    let resolved = ResolvedNntpServer::from_plain_endpoint(
        "mock",
        &srv.endpoint(),
    )
    .map_err(|e| e.to_string())?;
    let act_rep = sync_nntp_active_list(&db, &resolved, None)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(act_rep.groups_discovered, 7);
    assert!(act_rep.strictly_readonly);

    // 3. Overview sync with `group: None` must sync ONLY subscribed
    //    (`level <= 5`) groups (g.open + g.explicit) and NEVER pull
    //    overviews for the 5 zombie (`level = 8`) groups.
    let mut full_cfg = SyncConfig::new(srv.endpoint(), "mock");
    full_cfg.max_conns = 1;
    let ov_rep = sync_nntp_overviews(&db, &full_cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(ov_rep.groups_synced, 2);
    assert_eq!(ov_rep.rows_downloaded, 1);

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let sub = reader
        .group_list(LEVEL_SUBSCRIBED_MAX, true)
        .map_err(|e| e.to_string())?;
    let sub_names: Vec<&str> =
        sub.iter().map(|g| g.name.as_str()).collect();
    assert_eq!(sub_names, vec!["g.open", "g.explicit"]);

    let all = reader
        .group_list(LEVEL_KILLED, true)
        .map_err(|e| e.to_string())?;
    assert_eq!(all.len(), 7);
    for g in &all {
        assert!(
            g.first_seen.is_some(),
            "missing first_seen on {}",
            g.name
        );
        match g.name.as_str() {
            "g.open" => {
                assert_eq!(g.level, LEVEL_DEFAULT_SUBSCRIBED);
                assert_eq!(g.active_status.as_deref(), Some("y"));
                assert_eq!(g.posting, PostingPolicy::Allowed);
            }
            "g.explicit" => {
                assert_eq!(g.level, LEVEL_DEFAULT_SUBSCRIBED);
                assert_eq!(g.active_status.as_deref(), Some("m"));
                assert_eq!(g.posting, PostingPolicy::Moderated);
            }
            "g.mod" => {
                assert_eq!(g.level, LEVEL_ZOMBIE);
                assert_eq!(g.active_status.as_deref(), Some("m"));
                assert_eq!(g.posting, PostingPolicy::Moderated);
            }
            "g.ro" => {
                assert_eq!(g.level, LEVEL_ZOMBIE);
                assert_eq!(g.active_status.as_deref(), Some("n"));
                assert_eq!(g.posting, PostingPolicy::Prohibited);
            }
            "g.unavail" => {
                assert_eq!(g.level, LEVEL_ZOMBIE);
                assert_eq!(g.active_status.as_deref(), Some("x"));
                assert_eq!(g.posting, PostingPolicy::Prohibited);
            }
            "g.junk" => {
                assert_eq!(g.level, LEVEL_ZOMBIE);
                assert_eq!(g.active_status.as_deref(), Some("j"));
                assert_eq!(g.posting, PostingPolicy::Prohibited);
            }
            "g.alias" => {
                assert_eq!(g.level, LEVEL_ZOMBIE);
                assert_eq!(
                    g.active_status.as_deref(),
                    Some("=g.open")
                );
                assert_eq!(
                    g.posting,
                    PostingPolicy::Alias("g.open".to_owned())
                );
            }
            other => return Err(format!("unexpected group {other}")),
        }
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn list_newsgroups_describe_refresh_and_offline_cache()
-> Result<(), String> {
    let dir = temp_dir("group-describe")?;
    let db = dir.join("meta.sqlite");

    let mut st = MockNntpState::default();
    for (idx, (name, desc)) in [
        ("g.alpha", Some("Alpha discussion group")),
        ("g.beta", Some("Beta announcements")),
        ("g.nodesc", None),
    ]
    .iter()
    .enumerate()
    {
        let mut g = MockGroup {
            low: 1,
            high: 1,
            description: desc.map(str::to_owned),
            ..Default::default()
        };
        g.articles.insert(
            1,
            MockArticle {
                num: 1,
                subject: format!("Welcome {name}"),
                from: "A <a@ex>".to_owned(),
                date: "Fri, 26 Dec 2026 01:00:00 +0000".to_owned(),
                message_id: format!("<desc-{idx}@ex>"),
                references: String::new(),
                bytes: 60,
                lines: 2,
                xref: None,
            },
        );
        st.groups.insert((*name).to_owned(), g);
    }

    let srv =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;
    let resolved = ResolvedNntpServer::from_plain_endpoint(
        "mock",
        &srv.endpoint(),
    )
    .map_err(|e| e.to_string())?;
    sync_nntp_active_list(&db, &resolved, None)
        .await
        .map_err(|e| e.to_string())?;

    let nnusctl = {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .ok_or_else(|| "missing workspace root".to_owned())?;
        let candidate = root.join("target/debug/nnusctl");
        if candidate.is_file() {
            candidate
        } else {
            let _ = fs::remove_dir_all(&dir);
            return Ok(());
        }
    };

    srv.clear_commands();
    let out_refresh = tokio::task::spawn_blocking({
        let bin = nnusctl.clone();
        let db_arg = db.clone();
        move || {
            std::process::Command::new(&bin)
                .args([
                    "group",
                    "describe",
                    "--refresh",
                    "--json",
                    "--db",
                ])
                .arg(&db_arg)
                .output()
        }
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    assert!(
        out_refresh.status.success(),
        "describe --refresh failed: {}",
        String::from_utf8_lossy(&out_refresh.stderr)
    );
    assert!(out_refresh.stderr.is_empty());
    let val: serde_json::Value =
        serde_json::from_slice(&out_refresh.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(val["from_cache"], false);
    assert_eq!(val["fetched_rows"], 2);
    assert_eq!(val["updated"], 2);
    assert_eq!(val["strictly_readonly"], true);

    let cmds = srv.commands();
    assert!(
        cmds.iter().any(|c| c == "LIST NEWSGROUPS"),
        "expected LIST NEWSGROUPS in {cmds:?}"
    );
    assert!(
        !cmds.iter().any(|c| c.starts_with("XGTITLE")),
        "XGTITLE must never be sent on ReadOnly connection: {cmds:?}"
    );

    // Stop server completely to prove non-refresh reads pure cache.
    drop(srv);
    let out_cached = std::process::Command::new(&nnusctl)
        .args(["group", "describe", "--json", "--db"])
        .arg(&db)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        out_cached.status.success(),
        "offline describe failed: {}",
        String::from_utf8_lossy(&out_cached.stderr)
    );
    assert!(out_cached.stderr.is_empty());
    let cached: serde_json::Value =
        serde_json::from_slice(&out_cached.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(cached["from_cache"], true);
    let groups = cached["groups"]
        .as_array()
        .ok_or_else(|| "missing groups array".to_owned())?;
    assert_eq!(groups.len(), 3);
    let alpha = groups
        .iter()
        .find(|g| g["name"] == "g.alpha")
        .ok_or_else(|| "missing g.alpha".to_owned())?;
    assert_eq!(alpha["description"], "Alpha discussion group");
    assert!(alpha["desc_fetched"].as_i64().is_some());

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn overview_depth_sliding_window_and_incremental_head_sync()
-> Result<(), String> {
    let dir = temp_dir("ov-depth")?;
    let db = dir.join("meta.sqlite");

    let mut st = MockNntpState::default();
    let mut arts = BTreeMap::new();
    for n in 1..=500u32 {
        arts.insert(n, sample_article(n, n));
    }
    st.groups.insert(
        "g.remote".to_owned(),
        MockGroup {
            low: 1,
            high: 500,
            status: Some("y".to_owned()),
            description: None,
            articles: arts,
        },
    );
    let srv =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;

    // Initial sync with overview_depth = 50 -> fetches 451..=500 and
    // records ov_low = 451, ov_high = 500.
    let mut cfg = SyncConfig::new(srv.endpoint(), "remote");
    cfg.group = Some("g.remote".to_owned());
    cfg.overview_depth = 50;
    cfg.max_conns = 1;
    let rep1 = sync_nntp_overviews(&db, &cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(rep1.rows_downloaded, 50);
    assert!(rep1.invariants_ok);

    let gid = {
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let id = r
            .resolve_group("g.remote")
            .map_err(|e| e.to_string())?
            .ok_or("missing g.remote")?;
        let gs = r.group_sync_state(id).map_err(|e| e.to_string())?;
        assert_eq!(gs.ov_low, Some(451));
        assert_eq!(gs.ov_high, 500);
        id
    };

    // Append 5 new articles (501..=505) and re-sync: must fetch ONLY
    // the 5 new head rows, preserving ov_low = 451.
    srv.mutate(|s| {
        if let Some(g) = s.groups.get_mut("g.remote") {
            for n in 501..=505u32 {
                g.articles.insert(n, sample_article(n, n));
            }
            g.high = 505;
        }
    });
    let rep2 = sync_nntp_overviews(&db, &cfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(rep2.rows_downloaded, 5);
    {
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let gs =
            r.group_sync_state(gid).map_err(|e| e.to_string())?;
        assert_eq!(gs.ov_low, Some(451));
        assert_eq!(gs.ov_high, 505);
    }

    // Backfill 25 downward from ov_low (451) -> pulls 426..=450.
    let bf = BackfillConfig {
        endpoint: srv.endpoint(),
        server_name: "remote".to_owned(),
        group: "g.remote".to_owned(),
        count: 25,
        refetch_forgotten: false,
        over_batch_size: 100,
        max_in_flight: 4,
        connect: None,
        auth: None,
        pool: None,
    };
    let bf_rep = backfill_nntp_group(&db, &bf)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(bf_rep.rows_fetched, 25);
    assert_eq!(bf_rep.new_ov_low, Some(426));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
