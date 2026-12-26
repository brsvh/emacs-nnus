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

//! Integration and 100x `SIGKILL` crash-injection tests for
//! `nnus-store`, `nnusctl db`, and `nnusctl mark`.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

use nnus_core::Epoch;
use nnus_store::{
    GlobalMarkKind, MarkOp, StoreReader, StoreWriter,
    parse_overview_tsv_line,
};
use rusqlite::Connection;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn workspace_root() -> PathBuf {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest_dir)
}

fn find_nnusctl() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("NNUSCTL_BIN") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    let root = workspace_root();
    for profile in ["debug", "release"] {
        let p = root.join("target").join(profile).join("nnusctl");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn temp_dir(label: &str) -> Result<PathBuf, String> {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = env::temp_dir().join(format!(
        "nnus-store-{label}-{}-{n}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

#[test]
fn epoch_coexistence_query_plan_and_mid_hash_collision()
-> Result<(), String> {
    let dir = temp_dir("epoch-collision")?;
    let db = dir.join("meta.sqlite");

    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = writer
        .ensure_server("imap", "work", "{}")
        .map_err(|e| e.to_string())?;
    let group = writer
        .ensure_group(acct, "INBOX", 1)
        .map_err(|e| e.to_string())?;

    // Synthetic 64-bit mid_h collision: same hash, distinct mid.
    let shared_hash = 0x1234_5678_9abc_def0_u64 as i64;
    let aid1 = writer
        .insert_message_with_hash(
            shared_hash,
            "alpha@example.org",
            Some("First"),
            Some("Alice"),
            Some(1_700_000_001),
            1,
        )
        .map_err(|e| e.to_string())?;
    let aid2 = writer
        .insert_message_with_hash(
            shared_hash,
            "beta@example.org",
            Some("Second"),
            Some("Bob"),
            Some(1_700_000_002),
            1,
        )
        .map_err(|e| e.to_string())?;
    assert_ne!(aid1, aid2);

    // Repeating same (mid_h, mid) must deduplicate to existing aid.
    let aid1_again = writer
        .insert_message_with_hash(
            shared_hash,
            "alpha@example.org",
            Some("Dup"),
            Some("Alice"),
            Some(1_700_000_001),
            1,
        )
        .map_err(|e| e.to_string())?;
    assert_eq!(aid1_again, aid1);

    // Old epoch=100 and new epoch=200 both starting at num=1 coexist.
    let ep100 = Epoch::new(100);
    let ep200 = Epoch::new(200);
    writer
        .rotate_group_epoch(group, ep100)
        .map_err(|e| e.to_string())?;
    writer
        .add_group_article(group, ep100, 1, aid1, 0)
        .map_err(|e| e.to_string())?;
    writer
        .add_group_article_keyword(
            acct,
            group,
            ep100,
            1,
            "$Important",
        )
        .map_err(|e| e.to_string())?;

    writer
        .rotate_group_epoch(group, ep200)
        .map_err(|e| e.to_string())?;
    writer
        .add_group_article(group, ep200, 1, aid2, 0)
        .map_err(|e| e.to_string())?;
    writer
        .add_group_article_keyword(
            acct,
            group,
            ep200,
            1,
            "$Important",
        )
        .map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let m1 = reader
        .lookup_by_hash_and_mid(shared_hash, "alpha@example.org")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing alpha".to_owned())?;
    let m2 = reader
        .lookup_by_hash_and_mid(shared_hash, "beta@example.org")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing beta".to_owned())?;
    assert_eq!(m1.aid, aid1.get());
    assert_eq!(m2.aid, aid2.get());

    // EXPLAIN QUERY PLAN must hit primary key prefixes.
    let plan_mem = reader
        .explain_query_plan(concat!(
            "SELECT artnum, aid FROM group_article ",
            "WHERE grp = 1 AND epoch = 200 AND artnum > 0"
        ))
        .map_err(|e| e.to_string())?;
    assert!(
        plan_mem.iter().any(|l| l.contains("PRIMARY KEY")),
        "unexpected group_article plan: {plan_mem:?}"
    );
    let plan_kw = reader
        .explain_query_plan(concat!(
            "SELECT kw FROM group_article_kw ",
            "WHERE grp = 1 AND epoch = 200 AND artnum = 1"
        ))
        .map_err(|e| e.to_string())?;
    assert!(
        plan_kw.iter().any(|l| l.contains("PRIMARY KEY")),
        "unexpected group_article_kw plan: {plan_kw:?}"
    );

    let rep = reader.verify().map_err(|e| e.to_string())?;
    assert!(rep.ok, "verify failed: {:?}", rep.errors);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn global_marks_four_write_paths_and_snapshot_rebuild()
-> Result<(), String> {
    let dir = temp_dir("global-marks")?;
    let db = dir.join("meta.sqlite");

    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = writer
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let fa = writer
        .ensure_group(acct, "gmane.a", 0)
        .map_err(|e| e.to_string())?;
    let fb = writer
        .ensure_group(acct, "gmane.b", 0)
        .map_err(|e| e.to_string())?;

    let row = parse_overview_tsv_line(concat!(
        "gmane.a\t10\tSubject A\tAlice\t",
        "Wed, 6 Feb 2002 15:08:25 -0800\t<cross@example.org>\t\t",
        "512\t12\tXref: local gmane.a:10"
    ))
    .ok_or_else(|| "failed parsing overview line".to_owned())?;
    writer
        .import_overviews(acct, vec![row])
        .map_err(|e| e.to_string())?;

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let aid_i64 = reader
        .lookup_by_mid("<cross@example.org>")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing imported aid".to_owned())?
        .aid;
    let aid = nnus_core::Aid::new(aid_i64);
    let aid_u32 =
        u32::try_from(aid_i64).map_err(|e| e.to_string())?;

    // Path 1: marks(group, kind) updates -> read_all & ticked_any.
    writer
        .apply_marks(fa, vec![10], MarkOp::Read)
        .map_err(|e| e.to_string())?;
    writer
        .apply_marks(fa, vec![10], MarkOp::Tick)
        .map_err(|e| e.to_string())?;
    let gm1 = writer.global_marks().map_err(|e| e.to_string())?;
    assert!(gm1.bitmap(GlobalMarkKind::ReadAll).contains(aid_u32));
    assert!(gm1.bitmap(GlobalMarkKind::TickedAny).contains(aid_u32));

    // Path 2: adding unread group_article in fb clears read_all.
    writer
        .add_group_article(fb, Epoch::new(0), 20, aid, 0)
        .map_err(|e| e.to_string())?;
    let gm2 = writer.global_marks().map_err(|e| e.to_string())?;
    assert!(!gm2.bitmap(GlobalMarkKind::ReadAll).contains(aid_u32));

    // Path 3a: deleting unique unread copy in fb restores read_all.
    writer
        .delete_group_articles(fb, Epoch::new(0), vec![20])
        .map_err(|e| e.to_string())?;
    let gm3a = writer.global_marks().map_err(|e| e.to_string())?;
    assert!(gm3a.bitmap(GlobalMarkKind::ReadAll).contains(aid_u32));

    // Path 4: pin / unpin toggles global_marks[Persistent].
    writer
        .set_persistent(vec![aid], true)
        .map_err(|e| e.to_string())?;
    let gm4a = writer.global_marks().map_err(|e| e.to_string())?;
    assert!(
        gm4a.bitmap(GlobalMarkKind::Persistent).contains(aid_u32)
    );

    // Path 3b: deleting final active copy clears read/tick/dormant
    // while keeping persistent until unpersisted.
    writer
        .delete_group_articles(fa, Epoch::new(0), vec![10])
        .map_err(|e| e.to_string())?;
    let gm3b = writer.global_marks().map_err(|e| e.to_string())?;
    assert!(!gm3b.bitmap(GlobalMarkKind::ReadAll).contains(aid_u32));
    assert!(
        !gm3b.bitmap(GlobalMarkKind::TickedAny).contains(aid_u32)
    );
    assert!(
        gm3b.bitmap(GlobalMarkKind::Persistent).contains(aid_u32)
    );

    writer
        .set_persistent(vec![aid], false)
        .map_err(|e| e.to_string())?;
    let gm4b = writer.global_marks().map_err(|e| e.to_string())?;
    assert!(
        !gm4b.bitmap(GlobalMarkKind::Persistent).contains(aid_u32)
    );

    // Re-add an active group_article, mark read+dormant, snapshot.
    writer
        .add_group_article(fa, Epoch::new(0), 11, aid, 0)
        .map_err(|e| e.to_string())?;
    writer
        .apply_marks(fa, vec![11], MarkOp::Read)
        .map_err(|e| e.to_string())?;
    writer
        .apply_marks(fa, vec![11], MarkOp::Dormant)
        .map_err(|e| e.to_string())?;
    writer
        .set_persistent(vec![aid], true)
        .map_err(|e| e.to_string())?;
    let before = writer.global_marks().map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    // Delete global_marks snapshot so recovery rebuilds bit-exact.
    {
        let conn =
            Connection::open(&db).map_err(|e| e.to_string())?;
        conn.execute("DELETE FROM global_marks", [])
            .map_err(|e| e.to_string())?;
    }
    let reopened =
        StoreWriter::open(&db).map_err(|e| e.to_string())?;
    assert!(reopened.recovery_report().rebuilt_global_marks);
    let after = reopened.global_marks().map_err(|e| e.to_string())?;
    for kind in GlobalMarkKind::ALL {
        assert_eq!(before.bitmap(kind), after.bitmap(kind));
    }
    reopened.shutdown().map_err(|e| e.to_string())?;

    let rep = reader.verify().map_err(|e| e.to_string())?;
    assert!(rep.ok, "verify failed: {:?}", rep.errors);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn cli_import_mark_stats_verify_and_100x_sigkill_recovery()
-> Result<(), String> {
    let Some(nnusctl) = find_nnusctl() else {
        return Ok(());
    };

    let dir = temp_dir("cli-crash")?;
    let db = dir.join("meta.sqlite");
    let tsv = dir.join("overview.tsv");

    // Generate 1,500 overview rows across 3 groups with cross-posts.
    let mut tsv_buf = String::new();
    for i in 1..=1500u32 {
        let group = match i % 3 {
            0 => "gmane.a",
            1 => "gmane.b",
            _ => "gmane.c",
        };
        let mid_num = if i % 25 == 0 { i - 1 } else { i };
        tsv_buf.push_str(&format!(
            concat!(
                "{group}\t{i}\tSubject {i}\tAuthor {i}\t",
                "Fri, 25 Dec 2026 12:00:00 +0000\t",
                "<m3-{mid_num}@example.org>\t\t1024\t20\t",
                "Xref: local {group}:{i}\n"
            ),
            group = group,
            i = i,
            mid_num = mid_num
        ));
    }
    fs::write(&tsv, &tsv_buf).map_err(|e| e.to_string())?;

    // 1. CLI import-tsv
    let imp = Command::new(&nnusctl)
        .args(["db", "import-tsv"])
        .arg(&tsv)
        .args(["--server", "local-nntp", "--batch", "500", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        imp.status.success(),
        "import-tsv failed: {}",
        String::from_utf8_lossy(&imp.stderr)
    );
    let imp_val: serde_json::Value =
        serde_json::from_slice(&imp.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(imp_val["rows"], 1500);

    // 2. CLI mark + db stats + db verify
    let mk = Command::new(&nnusctl)
        .args([
            "mark", "--group", "1", "--nums", "1-300", "--op",
            "read", "--db",
        ])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        mk.status.success(),
        "mark failed: {}",
        String::from_utf8_lossy(&mk.stderr)
    );

    let stats = Command::new(&nnusctl)
        .args(["db", "stats", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(stats.status.success());
    let stats_val: serde_json::Value =
        serde_json::from_slice(&stats.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(stats_val["group_articles"], 1500);

    let verify = Command::new(&nnusctl)
        .args(["db", "verify", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(verify.status.success());
    let ver_val: serde_json::Value =
        serde_json::from_slice(&verify.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(ver_val["ok"], true);
    assert_eq!(
        ver_val["strict_tables"],
        nnus_store::EXPECTED_TABLES.len()
    );
    assert_eq!(ver_val["global_marks_exact"], true);

    // 3. 100x SIGKILL crash injection across store write paths.
    let small_tsv = dir.join("chunk.tsv");
    let mut chunk_buf = String::new();
    for i in 1501..=1650u32 {
        chunk_buf.push_str(&format!(
            concat!(
                "gmane.a\t{i}\tCrash {i}\tUser\t",
                "Fri, 25 Dec 2026 12:01:00 +0000\t",
                "<crash-{i}@example.org>\t\t512\t10\t",
                "Xref: local gmane.a:{i}\n"
            ),
            i = i
        ));
    }
    fs::write(&small_tsv, &chunk_buf).map_err(|e| e.to_string())?;

    for round in 0..100u32 {
        let mut child = if round % 2 == 0 {
            Command::new(&nnusctl)
                .args(["db", "import-tsv"])
                .arg(&small_tsv)
                .args([
                    "--server",
                    "local-nntp",
                    "--batch",
                    "15",
                    "--db",
                ])
                .arg(&db)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| e.to_string())?
        } else {
            let op = if (round / 2) % 2 == 0 {
                "read"
            } else {
                "unread"
            };
            Command::new(&nnusctl)
                .args([
                    "mark", "--group", "1", "--nums", "1-500",
                    "--op", op, "--db",
                ])
                .arg(&db)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| e.to_string())?
        };

        let delay_us = (u64::from(round % 13) + 1) * 800;
        thread::sleep(Duration::from_micros(delay_us));
        let _ = child.kill();
        let _ = child.wait();
    }

    // Reopen StoreWriter to run startup crash recovery, then verify.
    let recovered =
        StoreWriter::open(&db).map_err(|e| e.to_string())?;
    recovered.shutdown().map_err(|e| e.to_string())?;

    let final_verify = Command::new(&nnusctl)
        .args(["db", "verify", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        final_verify.status.success(),
        "post-crash verify failed: {}",
        String::from_utf8_lossy(&final_verify.stdout)
    );
    let fv: serde_json::Value =
        serde_json::from_slice(&final_verify.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(fv["ok"], true);
    assert_eq!(fv["global_marks_exact"], true);
    assert_eq!(fv["unread_mismatches"], 0);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn cli_extended_marks_preserve_global_marks_and_verify()
-> Result<(), String> {
    let dir = temp_dir("ext-marks-cli")?;
    let db = dir.join("meta.sqlite");
    let tsv = dir.join("ov.tsv");
    let Some(nnusctl) = find_nnusctl() else {
        return Ok(());
    };

    let line = concat!(
        "gmane.ext\t1\tHello\tAlice\t",
        "Fri, 25 Dec 2026 12:00:00 +0000\t",
        "<ext-cli-1@example.org>\t\t512\t10\t",
        "Xref: local gmane.ext:1\n"
    );
    fs::write(&tsv, line).map_err(|e| e.to_string())?;

    let imp = Command::new(&nnusctl)
        .args(["db", "import-tsv"])
        .arg(&tsv)
        .args(["--server", "local-nntp", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(imp.status.success());

    let stats_before = Command::new(&nnusctl)
        .args(["db", "stats", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(stats_before.status.success());
    let sb: serde_json::Value =
        serde_json::from_slice(&stats_before.stdout)
            .map_err(|e| e.to_string())?;

    for op in [
        "seen",
        "unseen",
        "forwarded",
        "unforwarded",
        "saved",
        "unsaved",
        "downloadable",
        "undownloadable",
        "seen",
    ] {
        let out = Command::new(&nnusctl)
            .args([
                "mark", "--group", "1", "--nums", "1", "--op", op,
                "--db",
            ])
            .arg(&db)
            .arg("--json")
            .output()
            .map_err(|e| e.to_string())?;
        assert!(
            out.status.success(),
            "mark --op {op} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let stats_after = Command::new(&nnusctl)
        .args(["db", "stats", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(stats_after.status.success());
    let sa: serde_json::Value =
        serde_json::from_slice(&stats_after.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(sa["global_marks"], sb["global_marks"]);

    let ver = Command::new(&nnusctl)
        .args(["db", "verify", "--db"])
        .arg(&db)
        .arg("--json")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(ver.status.success());
    let vj: serde_json::Value = serde_json::from_slice(&ver.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(vj["ok"], true);
    assert_eq!(vj["all_strict"], true);
    assert_eq!(vj["strict_tables"], 23);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
