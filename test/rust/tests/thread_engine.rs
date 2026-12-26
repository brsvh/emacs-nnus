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

//! Integration tests for incremental JWZ stitching,
//! `provisional_parent` authoritative override, 20-shuffle
//! deterministic `--rethread`, bounded 30-day subject fallback,
//! versioned DFS snapshots (`anchor_fallback`), and `nnusctl thread`
//! / `nnusctl fsck --rethread` CLI subcommands.

use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use nnus_core::Aid;
use nnus_store::{
    OverviewRow, StoreReader, StoreWriter, parse_overview_tsv_line,
};
use nnus_thread::{
    SortOrder, THREAD_FLAG_CYCLE_BROKEN,
    THREAD_FLAG_PROVISIONAL_PARENT, THREAD_FLAG_REFS_MALFORMED,
    THREAD_FLAG_SUBJECT_FALLBACK, ThreadError, ThreadSnapshot,
    ViewMode, ViewSnapRing, WindowAnchorPos,
    import_and_stitch_overviews, logical_topology_tuples, rethread,
    verify_thread_invariants,
};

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
        "nnus-thread-{label}-{}-{n}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    Ok(dir)
}

fn make_row(
    group: &str,
    num: u32,
    subject: &str,
    date_rfc: &str,
    mid: &str,
    refs: &str,
) -> Result<OverviewRow, String> {
    let line = format!(
        concat!(
            "{group}\t{num}\t{subject}\tAlice <a@ex.org>\t",
            "{date_rfc}\t{mid}\t{refs}\t512\t10\t",
            "Xref: local {group}:{num}"
        ),
        group = group,
        num = num,
        subject = subject,
        date_rfc = date_rfc,
        mid = mid,
        refs = refs,
    );
    parse_overview_tsv_line(&line)
        .ok_or_else(|| format!("failed to parse line: {line}"))
}

#[test]
fn provisional_parent_override_updates_subtree_root()
-> Result<(), String> {
    let dir = temp_dir("provisional")?;
    let db = dir.join("meta.sqlite");

    // Provisional parent overridden when the true parent arrives.
    // A -> B (refs=[A]) -> C (refs=[A, B]) -> D (truncated [A, C]).
    // D arrives BEFORE C: creates phantoms A & C, sets C->A
    // provisional, D->C.  Then B arrives, then C arrives with
    // authoritative [A, B]: C unlinks A, clears bit 4, links to B.
    // Also test cross-root reparenting: X (root) -> Y -> Z, and W
    // arrives with truncated [P, Z], then Z arrives with [X, Y] so
    // W.root changes from P to X!
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = writer
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;

    let rows = vec![
        make_row(
            "g.test",
            1,
            "Re: D",
            "Thu, 01 Jan 2026 00:04:00 +0000",
            "<D@ex.org>",
            "<A@ex.org> <C@ex.org>",
        )?,
        make_row(
            "g.test",
            2,
            "Re: W",
            "Thu, 01 Jan 2026 00:05:00 +0000",
            "<W@ex.org>",
            "<P@ex.org> <Z@ex.org>",
        )?,
        make_row(
            "g.test",
            3,
            "B",
            "Thu, 01 Jan 2026 00:02:00 +0000",
            "<B@ex.org>",
            "<A@ex.org>",
        )?,
        make_row(
            "g.test",
            4,
            "A",
            "Thu, 01 Jan 2026 00:01:00 +0000",
            "<A@ex.org>",
            "",
        )?,
        make_row(
            "g.test",
            5,
            "X",
            "Thu, 01 Jan 2026 00:01:00 +0000",
            "<X@ex.org>",
            "",
        )?,
        make_row(
            "g.test",
            6,
            "Y",
            "Thu, 01 Jan 2026 00:02:00 +0000",
            "<Y@ex.org>",
            "<X@ex.org>",
        )?,
    ];
    let (_, st1) = import_and_stitch_overviews(&writer, acct, rows)
        .map_err(|e| e.to_string())?;
    assert!(st1.phantoms_created >= 3);

    // Before C and Z arrive, verify C and Z carry provisional_parent.
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let tuples_before = reader
        .with_conn(|c| {
            logical_topology_tuples(c).map_err(|e| {
                nnus_store::StoreError::InvalidInput(e.to_string())
            })
        })
        .map_err(|e| e.to_string())?;
    let by_mid_before: HashMap<_, _> =
        tuples_before.iter().map(|t| (t.mid.as_str(), t)).collect();
    assert_eq!(
        by_mid_before["C@ex.org"].parent_mid.as_deref(),
        Some("A@ex.org")
    );
    assert_ne!(
        by_mid_before["C@ex.org"].thread_flags
            & THREAD_FLAG_PROVISIONAL_PARENT,
        0
    );
    assert_eq!(by_mid_before["W@ex.org"].root_mid, "P@ex.org");

    // Now C and Z arrive with their authoritative References.
    let arrivals = vec![
        make_row(
            "g.test",
            7,
            "C",
            "Thu, 01 Jan 2026 00:03:00 +0000",
            "<C@ex.org>",
            "<A@ex.org> <B@ex.org>",
        )?,
        make_row(
            "g.test",
            8,
            "Z",
            "Thu, 01 Jan 2026 00:03:00 +0000",
            "<Z@ex.org>",
            "<X@ex.org> <Y@ex.org>",
        )?,
    ];
    let (_, st2) =
        import_and_stitch_overviews(&writer, acct, arrivals)
            .map_err(|e| e.to_string())?;
    assert_eq!(st2.provisional_overrides, 2);
    writer.shutdown().map_err(|e| e.to_string())?;

    let inv = reader
        .with_conn(|c| {
            verify_thread_invariants(c).map_err(|e| {
                nnus_store::StoreError::InvalidInput(e.to_string())
            })
        })
        .map_err(|e| e.to_string())?;
    assert!(inv.ok, "invariants broken: {inv:?}");

    let tuples = reader
        .with_conn(|c| {
            logical_topology_tuples(c).map_err(|e| {
                nnus_store::StoreError::InvalidInput(e.to_string())
            })
        })
        .map_err(|e| e.to_string())?;
    let by_mid: HashMap<_, _> =
        tuples.iter().map(|t| (t.mid.as_str(), t)).collect();
    assert_eq!(
        by_mid["C@ex.org"].parent_mid.as_deref(),
        Some("B@ex.org")
    );
    assert_eq!(
        by_mid["C@ex.org"].thread_flags
            & THREAD_FLAG_PROVISIONAL_PARENT,
        0
    );
    assert_eq!(
        by_mid["Z@ex.org"].parent_mid.as_deref(),
        Some("Y@ex.org")
    );
    assert_eq!(by_mid["Z@ex.org"].root_mid, "X@ex.org");
    // Descendant W must have followed Z from root P to root X!
    assert_eq!(
        by_mid["W@ex.org"].parent_mid.as_deref(),
        Some("Z@ex.org")
    );
    assert_eq!(by_mid["W@ex.org"].root_mid, "X@ex.org");

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn twenty_random_shuffles_produce_identical_rethread_topology()
-> Result<(), String> {
    let dir = temp_dir("shuffles")?;

    // Corpus with same-second ties, truncated chain, mutual cycle,
    // self-reference, phantom ancestor, and subject fallback.
    let base_specs = vec![
        ("Root A", "Thu, 01 Jan 2026 00:00:10 +0000", "<A@ex>", ""),
        (
            "Re: Root A",
            "Thu, 01 Jan 2026 00:00:20 +0000",
            "<B@ex>",
            "<A@ex>",
        ),
        (
            "Re: Root A",
            "Thu, 01 Jan 2026 00:00:30 +0000",
            "<C@ex>",
            "<A@ex> <B@ex>",
        ),
        (
            "Re: Root A",
            "Thu, 01 Jan 2026 00:00:40 +0000",
            "<D@ex>",
            "<A@ex> <C@ex>",
        ),
        // Same-second mutual cycle X <-> Y
        (
            "Cycle X",
            "Thu, 01 Jan 2026 00:00:50 +0000",
            "<X@ex>",
            "<Y@ex>",
        ),
        (
            "Cycle Y",
            "Thu, 01 Jan 2026 00:00:50 +0000",
            "<Y@ex>",
            "<X@ex>",
        ),
        // Phantom ancestor
        (
            "Ghost reply",
            "Thu, 01 Jan 2026 00:01:00 +0000",
            "<Z@ex>",
            "<GHOST@ex>",
        ),
        // Self-reference stripped + subject fallback
        (
            "Topic S",
            "Thu, 01 Jan 2026 01:00:00 +0000",
            "<S1@ex>",
            "<S1@ex>",
        ),
        (
            "Re: Topic S",
            "Thu, 01 Jan 2026 02:00:00 +0000",
            "<S2@ex>",
            "",
        ),
    ];

    let mut canonical = None;
    // Deterministic Fisher-Yates LCG across 20 distinct shuffles.
    let mut seed: u64 = 0x5eed_c0de_2026_0001;
    for round in 0..20usize {
        let mut order: Vec<usize> = (0..base_specs.len()).collect();
        for i in (1..order.len()).rev() {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let j = ((seed >> 33) as usize) % (i + 1);
            order.swap(i, j);
        }

        let db = dir.join(format!("shuffle_{round}.sqlite"));
        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let acct = writer
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;

        let mut rows = Vec::new();
        for (pos, &idx) in order.iter().enumerate() {
            let (subj, dt, mid, refs) = base_specs[idx];
            rows.push(make_row(
                "g.shuf",
                (pos + 1) as u32,
                subj,
                dt,
                mid,
                refs,
            )?);
        }
        import_and_stitch_overviews(&writer, acct, rows)
            .map_err(|e| e.to_string())?;

        // Record real aids before rethread to prove aid preservation.
        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let aids_before: HashMap<String, i64> = reader
            .with_conn(|c| {
                let mut st = c.prepare(
                    "SELECT mid, id FROM article WHERE state > 0",
                )?;
                let mut m = HashMap::new();
                for r in st.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                    ))
                })? {
                    let (k, v) = r?;
                    m.insert(k, v);
                }
                Ok(m)
            })
            .map_err(|e| e.to_string())?;

        let rep =
            rethread(&writer, None).map_err(|e| e.to_string())?;
        assert!(rep.invariants.ok);
        assert!(rep.invariants.cycles_broken >= 1);
        assert_eq!(rep.invariants.subject_fallbacks, 1);
        writer.shutdown().map_err(|e| e.to_string())?;

        let aids_after: HashMap<String, i64> = reader
            .with_conn(|c| {
                let mut st = c.prepare(
                    "SELECT mid, id FROM article WHERE state > 0",
                )?;
                let mut m = HashMap::new();
                for r in st.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                    ))
                })? {
                    let (k, v) = r?;
                    m.insert(k, v);
                }
                Ok(m)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(aids_before, aids_after, "rethread mutated aids");

        let tuples = reader
            .with_conn(|c| {
                logical_topology_tuples(c).map_err(|e| {
                    nnus_store::StoreError::InvalidInput(
                        e.to_string(),
                    )
                })
            })
            .map_err(|e| e.to_string())?;

        if let Some(ref expected) = canonical {
            assert_eq!(
                &tuples, expected,
                "shuffle {round} diverged after rethread"
            );
        } else {
            // Confirm cycle bit is set on Y (second in total order).
            let by_mid: HashMap<_, _> =
                tuples.iter().map(|t| (t.mid.as_str(), t)).collect();
            assert_ne!(
                by_mid["Y@ex"].thread_flags
                    & THREAD_FLAG_CYCLE_BROKEN,
                0
            );
            assert_ne!(
                by_mid["S2@ex"].thread_flags
                    & THREAD_FLAG_SUBJECT_FALLBACK,
                0
            );
            assert_eq!(
                by_mid["S2@ex"].parent_mid.as_deref(),
                Some("S1@ex")
            );
            canonical = Some(tuples);
        }
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn subject_fallback_respects_30d_window_and_folder_policy()
-> Result<(), String> {
    let dir = temp_dir("subj-fb")?;
    let db = dir.join("meta.sqlite");

    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = writer
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;
    let f_on = writer
        .ensure_group(acct, "net.unix-wizards", 0)
        .map_err(|e| e.to_string())?;
    let f_off = writer
        .ensure_group(acct, "net.no-fallback", 0)
        .map_err(|e| e.to_string())?;
    writer
        .set_group_params(
            f_off,
            Some(r#"{"subject_fallback":false}"#),
        )
        .map_err(|e| e.to_string())?;

    let rows = vec![
        // Folder with subject fallback enabled (default):
        make_row(
            "net.unix-wizards",
            1,
            "Kernel panic in tty",
            "Thu, 01 Jan 2026 00:00:00 +0000",
            "<u1@ex>",
            "",
        )?,
        // 10 days later with Re: -> MUST link
        make_row(
            "net.unix-wizards",
            2,
            "Re: Kernel panic in tty",
            "Sun, 11 Jan 2026 00:00:00 +0000",
            "<u2@ex>",
            "",
        )?,
        // 45 days after u2 (> 30d window) -> MUST NOT link
        make_row(
            "net.unix-wizards",
            3,
            "Re[2]: Kernel panic in tty",
            "Wed, 25 Feb 2026 00:00:00 +0000",
            "<u3@ex>",
            "",
        )?,
        // Within 30d but NO Re: prefix -> MUST NOT link
        make_row(
            "net.unix-wizards",
            4,
            "Kernel panic in tty",
            "Mon, 12 Jan 2026 00:00:00 +0000",
            "<u4@ex>",
            "",
        )?,
        // Folder with subject_fallback: false -> MUST NOT link
        make_row(
            "net.no-fallback",
            1,
            "Disabled topic",
            "Thu, 01 Jan 2026 00:00:00 +0000",
            "<d1@ex>",
            "",
        )?,
        make_row(
            "net.no-fallback",
            2,
            "Re: Disabled topic",
            "Fri, 02 Jan 2026 00:00:00 +0000",
            "<d2@ex>",
            "",
        )?,
    ];
    import_and_stitch_overviews(&writer, acct, rows)
        .map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    let _ = f_on;
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let tuples = reader
        .with_conn(|c| {
            logical_topology_tuples(c).map_err(|e| {
                nnus_store::StoreError::InvalidInput(e.to_string())
            })
        })
        .map_err(|e| e.to_string())?;
    let by_mid: HashMap<_, _> =
        tuples.iter().map(|t| (t.mid.as_str(), t)).collect();

    assert_eq!(by_mid["u2@ex"].parent_mid.as_deref(), Some("u1@ex"));
    assert_ne!(
        by_mid["u2@ex"].thread_flags & THREAD_FLAG_SUBJECT_FALLBACK,
        0
    );
    assert_eq!(by_mid["u3@ex"].parent_mid, None);
    assert_eq!(by_mid["u4@ex"].parent_mid, None);
    assert_eq!(by_mid["d2@ex"].parent_mid, None);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn snapshot_ring_anchor_fallback_and_cli_thread_dump_fsck()
-> Result<(), String> {
    let dir = temp_dir("snap-cli")?;
    let db = dir.join("meta.sqlite");
    let tsv = dir.join("ov.tsv");

    let tsv_data = concat!(
        "g.demo\t1\tRoot One\tAlice\t",
        "Thu, 01 Jan 2026 00:01:00 +0000\t<r1@ex>\t\t512\t10\t",
        "Xref: local g.demo:1\n",
        "g.demo\t2\tRe: Root One\tBob\t",
        "Thu, 01 Jan 2026 00:02:00 +0000\t<c1@ex>\t<r1@ex>\t",
        "512\t12\tXref: local g.demo:2\n",
        "g.demo\t3\tRe: Root One\tCarol\t",
        "Thu, 01 Jan 2026 00:03:00 +0000\t<c2@ex>\t<r1@ex> <c1@ex>\t",
        "512\t15\tXref: local g.demo:3\n",
        "g.demo\t4\tRoot Two\tDave\t",
        "Thu, 01 Jan 2026 00:04:00 +0000\t<r2@ex>\t\t512\t8\t",
        "Xref: local g.demo:4\n",
    );
    fs::write(&tsv, tsv_data).map_err(|e| e.to_string())?;

    if let Some(nnusctl) = find_nnusctl() {
        let imp = Command::new(&nnusctl)
            .args(["db", "import-tsv"])
            .arg(&tsv)
            .args(["--server", "local-nntp", "--db"])
            .arg(&db)
            .arg("--json")
            .output()
            .map_err(|e| e.to_string())?;
        assert!(
            imp.status.success(),
            "import-tsv failed: {}",
            String::from_utf8_lossy(&imp.stderr)
        );

        let reth = Command::new(&nnusctl)
            .args(["fsck", "--rethread", "--db"])
            .arg(&db)
            .arg("--json")
            .output()
            .map_err(|e| e.to_string())?;
        assert!(
            reth.status.success(),
            "fsck --rethread failed: {}",
            String::from_utf8_lossy(&reth.stderr)
        );
        let rv: serde_json::Value =
            serde_json::from_slice(&reth.stdout)
                .map_err(|e| e.to_string())?;
        assert_eq!(rv["invariants"]["ok"], true);
        assert_eq!(rv["invariants"]["i1_violations"], 0);
        assert_eq!(rv["invariants"]["i2_violations"], 0);
        assert_eq!(rv["invariants"]["i3_violations"], 0);

        let dump_ascii = Command::new(&nnusctl)
            .args(["thread", "dump", "g.demo", "--db"])
            .arg(&db)
            .output()
            .map_err(|e| e.to_string())?;
        assert!(dump_ascii.status.success());
        let txt = String::from_utf8_lossy(&dump_ascii.stdout);
        assert!(
            txt.contains("└─"),
            "expected tree connectors: {txt}"
        );

        let dump_json = Command::new(&nnusctl)
            .args([
                "thread", "dump", "g.demo", "--sort", "activity",
                "--db",
            ])
            .arg(&db)
            .arg("--json")
            .output()
            .map_err(|e| e.to_string())?;
        assert!(dump_json.status.success());
        let dv: serde_json::Value =
            serde_json::from_slice(&dump_json.stdout)
                .map_err(|e| e.to_string())?;
        assert_eq!(dv["total"], 4);
        assert_eq!(dv["cols"].as_array().map(Vec::len), Some(9));
        assert_eq!(dv["rows"].as_array().map(Vec::len), Some(4));
    } else {
        let writer =
            StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let acct = writer
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;
        let rows: Vec<OverviewRow> = tsv_data
            .lines()
            .filter_map(parse_overview_tsv_line)
            .collect();
        import_and_stitch_overviews(&writer, acct, rows)
            .map_err(|e| e.to_string())?;
        writer.shutdown().map_err(|e| e.to_string())?;
    }

    // Verify 2-version ViewSnapRing & anchor_fallback on collapse.
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let gid = reader
        .resolve_group("g.demo")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing g.demo".to_owned())?;
    let r1_aid = reader
        .lookup_by_mid("<r1@ex>")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing r1".to_owned())?
        .aid;
    let c2_aid = reader
        .lookup_by_mid("<c2@ex>")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing c2".to_owned())?
        .aid;

    let empty = HashSet::new();
    let s1 = ThreadSnapshot::build(
        &reader,
        gid,
        1,
        ViewMode::Threaded,
        SortOrder::Activity,
        &empty,
    )
    .map_err(|e| e.to_string())?;
    let mut collapsed = HashSet::new();
    collapsed.insert(r1_aid as u32);
    let s2 = ThreadSnapshot::build(
        &reader,
        gid,
        2,
        ViewMode::Threaded,
        SortOrder::Activity,
        &collapsed,
    )
    .map_err(|e| e.to_string())?;
    let s3 = ThreadSnapshot::build(
        &reader,
        gid,
        3,
        ViewMode::Flat,
        SortOrder::Artnum,
        &empty,
    )
    .map_err(|e| e.to_string())?;

    // Requesting collapsed descendant c2 must fall back to root r1.
    let fb_slice = s2
        .slice_window(
            &reader,
            Some(Aid::new(c2_aid)),
            WindowAnchorPos::First,
            Some(2),
            5,
            5,
        )
        .map_err(|e| e.to_string())?;
    assert!(fb_slice.fallback);
    assert_eq!(fb_slice.anchor, r1_aid as u32);

    let mut ring = ViewSnapRing::new();
    ring.push(s1);
    ring.push(s2);
    assert!(ring.get(1).is_ok());
    assert!(ring.get(2).is_ok());
    ring.push(s3);
    assert!(matches!(
        ring.get(1),
        Err(ThreadError::SnapExpired {
            requested: 1,
            current: 3
        })
    ));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn single_folder_rethread_preserves_cross_folder_and_flags()
-> Result<(), String> {
    let dir = temp_dir("rethread-scope")?;
    let db = dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = writer
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;

    let rows = vec![
        make_row(
            "g.a",
            1,
            "Cross folder root",
            "Mon, 01 Jan 2024 00:00:00 +0000",
            "<r1@cf>",
            "",
        )?,
        make_row(
            "g.b",
            1,
            "Re: Cross folder root",
            "Mon, 01 Jan 2024 00:01:00 +0000",
            "<c1@cf>",
            "<r1@cf>",
        )?,
        make_row(
            "g.a",
            2,
            "Re: Cross folder root",
            "Mon, 01 Jan 2024 00:02:00 +0000",
            "<m1@cf>",
            "malformed-token <r1@cf>",
        )?,
        make_row(
            "g.b",
            2,
            "Unrelated out-of-scope root",
            "Mon, 01 Jan 2024 00:03:00 +0000",
            "<u1@cf>",
            "bad-ref-token",
        )?,
    ];

    import_and_stitch_overviews(&writer, acct, rows)
        .map_err(|e| e.to_string())?;

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let fid_a = reader
        .resolve_group("g.a")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing g.a".to_owned())?;

    let rep =
        rethread(&writer, Some(fid_a)).map_err(|e| e.to_string())?;
    assert!(rep.invariants.ok);

    let fetch_topo = |mid: &str| -> Result<
        (i64, Option<i64>, Option<i64>, i64),
        String,
    > {
        reader
            .with_conn(|conn| {
                conn.query_row(
                    concat!(
                        "SELECT id, parent, root, thread_flags ",
                        "FROM article WHERE mid = ?1"
                    ),
                    [mid],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                        ))
                    },
                )
                .map_err(nnus_store::StoreError::from)
            })
            .map_err(|e| e.to_string())
    };

    let (r1_id, _, _, _) = fetch_topo("r1@cf")?;
    let (_, c1_par, c1_root, _) = fetch_topo("c1@cf")?;
    let (_, _, _, m1_tf) = fetch_topo("m1@cf")?;
    let (_, _, _, u1_tf) = fetch_topo("u1@cf")?;

    assert_eq!(
        c1_par,
        Some(r1_id),
        "cross-folder child must stay linked"
    );
    assert_eq!(c1_root, Some(r1_id));
    assert_ne!(
        m1_tf & THREAD_FLAG_REFS_MALFORMED,
        0,
        "in-scope replayed node must preserve refs_malformed"
    );
    assert_ne!(
        u1_tf & THREAD_FLAG_REFS_MALFORMED,
        0,
        "out-of-scope root must preserve old thread_flags"
    );

    let rep_all =
        rethread(&writer, None).map_err(|e| e.to_string())?;
    assert!(rep_all.invariants.ok);
    let (_, _, _, m1_after_tf) = fetch_topo("m1@cf")?;
    assert_ne!(
        m1_after_tf & THREAD_FLAG_REFS_MALFORMED,
        0,
        "full rethread must preserve refs_malformed"
    );

    writer.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn resolve_anchor_walks_chains_deeper_than_128() -> Result<(), String>
{
    let dir = temp_dir("deep-anchor")?;
    let db = dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = writer
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;

    let mut rows = Vec::with_capacity(255);
    for i in 0..250u32 {
        let refs = if i == 0 {
            String::new()
        } else {
            format!("<d{}@ex>", i - 1)
        };
        let min = i / 60;
        let sec = i % 60;
        let date =
            format!("Mon, 01 Jan 2024 00:{min:02}:{sec:02} +0000");
        rows.push(make_row(
            "g.deep",
            i + 1,
            &format!("Deep {i}"),
            &date,
            &format!("<d{i}@ex>"),
            &refs,
        )?);
    }
    rows.push(make_row(
        "g.deep",
        251,
        "Other root",
        "Tue, 02 Jan 2024 00:00:00 +0000",
        "<other-root@ex>",
        "",
    )?);
    rows.push(make_row(
        "g.other",
        1,
        "Deep external leaf",
        "Mon, 01 Jan 2024 01:00:00 +0000",
        "<d250-ext@ex>",
        "<d249@ex>",
    )?);

    import_and_stitch_overviews(&writer, acct, rows)
        .map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let gid = reader
        .resolve_group("g.deep")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing g.deep".to_owned())?;
    let d0_aid = reader
        .lookup_by_mid("<d0@ex>")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing d0".to_owned())?
        .aid;
    let d249_aid = reader
        .lookup_by_mid("<d249@ex>")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing d249".to_owned())?
        .aid;
    let d250_ext_aid = reader
        .lookup_by_mid("<d250-ext@ex>")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing d250-ext".to_owned())?
        .aid;

    let mut collapsed = HashSet::new();
    collapsed.insert(d0_aid as u32);
    let snap = ThreadSnapshot::build(
        &reader,
        gid,
        1,
        ViewMode::Threaded,
        SortOrder::Date,
        &collapsed,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(snap.len(), 2);

    let s1 = snap
        .slice_window(
            &reader,
            Some(Aid::new(d249_aid)),
            WindowAnchorPos::First,
            Some(1),
            5,
            5,
        )
        .map_err(|e| e.to_string())?;
    assert!(s1.fallback);
    assert_eq!(
        s1.anchor, d0_aid as u32,
        "hidden_parents walk must traverse > 128 hops"
    );

    let s2 = snap
        .slice_window(
            &reader,
            Some(Aid::new(d250_ext_aid)),
            WindowAnchorPos::First,
            Some(1),
            5,
            5,
        )
        .map_err(|e| e.to_string())?;
    assert!(s2.fallback);
    assert_eq!(
        s2.anchor, d0_aid as u32,
        "SQLite parent walk must traverse > 128 hops"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn batch_stitch_overrides_provisional_parent_for_later_batch_member()
-> Result<(), String> {
    let dir = temp_dir("batch-prov")?;
    let db = dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = writer
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;

    // Single batch [C, B, A] where C has truncated Refs "<A> <B>"
    // and B has authoritative Refs "<X>": B is already inserted as
    // state=1 before stitching runs, so C must mark B->A provisional
    // and B must override it to B->X.
    let rows = vec![
        make_row(
            "g.bp",
            3,
            "Re: msg C",
            "Mon, 01 Jan 2024 00:03:00 +0000",
            "<c@bp>",
            "<a@bp> <b@bp>",
        )?,
        make_row(
            "g.bp",
            2,
            "Re: msg B",
            "Mon, 01 Jan 2024 00:02:00 +0000",
            "<b@bp>",
            "<x@bp>",
        )?,
        make_row(
            "g.bp",
            1,
            "msg A",
            "Mon, 01 Jan 2024 00:01:00 +0000",
            "<a@bp>",
            "",
        )?,
    ];

    let (_, st) = import_and_stitch_overviews(&writer, acct, rows)
        .map_err(|e| e.to_string())?;
    assert_eq!(st.provisional_overrides, 1);

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let (b_par, b_root): (Option<i64>, Option<i64>) = reader
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT parent, root FROM article WHERE mid = 'b@bp'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .map_err(|e| e.to_string())?;
    let x_id: i64 = reader
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT id FROM article WHERE mid = 'x@bp'",
                [],
                |r| r.get(0),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(b_par, Some(x_id));
    assert_eq!(b_root, Some(x_id));

    writer.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn rethread_prunes_multi_hop_orphan_phantom_chain_in_single_pass()
-> Result<(), String> {
    let dir = temp_dir("orphan-chain")?;
    let db = dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct = writer
        .ensure_server("nntp", "local-nntp", "{}")
        .map_err(|e| e.to_string())?;

    // R (t=50), B (t=100, refs=[p1, p2, a]), A (t=200, refs=[r]).
    // During replay: B builds p1 <- p2 <- a <- b; then A overrides
    // its provisional parent p2 -> r, leaving dead chain p1 <- p2.
    let rows = vec![
        make_row(
            "g.oc",
            1,
            "Root R",
            "Mon, 01 Jan 2024 00:00:50 +0000",
            "<r@oc>",
            "",
        )?,
        make_row(
            "g.oc",
            2,
            "Re: B",
            "Mon, 01 Jan 2024 00:01:40 +0000",
            "<b@oc>",
            "<p1@oc> <p2@oc> <a@oc>",
        )?,
        make_row(
            "g.oc",
            3,
            "Re: A",
            "Mon, 01 Jan 2024 00:03:20 +0000",
            "<a@oc>",
            "<r@oc>",
        )?,
    ];
    let _ = writer
        .import_overviews(acct, rows)
        .map_err(|e| e.to_string())?;
    writer
        .ensure_sparse(vec!["p1@oc".to_owned(), "p2@oc".to_owned()])
        .map_err(|e| e.to_string())?;

    let rep1 = rethread(&writer, None).map_err(|e| e.to_string())?;
    assert!(rep1.invariants.ok);
    assert_eq!(rep1.orphans_deleted, 2);

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let left_phantoms: i64 = reader
        .with_conn(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM article WHERE state = 0",
                [],
                |r| r.get(0),
            )?)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(left_phantoms, 0, "multi-hop orphan phantoms left");

    // Second rethread must be a strict no-op.
    let rep2 = rethread(&writer, None).map_err(|e| e.to_string())?;
    assert!(rep2.invariants.ok);
    assert_eq!(rep2.orphans_deleted, 0);
    assert_eq!(rep2.rows_updated, 0);

    writer.shutdown().map_err(|e| e.to_string())?;
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
