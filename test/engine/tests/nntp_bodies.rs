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

//! Integration tests: batch `ARTICLE` body checkout, crosspost
//! deduplication, disconnect/resume zero-duplicate frames, `430`
//! 30-day `remote_absent` cooldown, `provisional_parent` referral
//! override, CLI commands, and opt-in `NNUS_LIVE_NNTP_ENDPOINT`
//! read-only benchmark.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use nnus_core::Aid;
use nnus_pack::{FsckOptions, PackReader, fsck_pack};
use nnus_store::{FetchSelector, StoreReader, StoreWriter};
use nnus_sync::{
    BodyFetchReport, FetchConfig, OverviewSyncReport,
    REMOTE_ABSENT_COOLDOWN_SECS, ReferArticleConfig,
    ReferArticleReport, ReferConfig, ReferDepth, ReferReport,
    ReferThreadConfig, ReferThreadReport, SyncConfig, SyncError,
};
use nnus_test_support::harness::{find_nnusctl, with_test_store};
use nnus_test_support::mock_nntp::{
    MockArticle, MockGroup, MockNntpServer, MockNntpState,
};
use nnus_thread::{
    THREAD_FLAG_PROVISIONAL_PARENT, logical_topology_tuples,
    verify_thread_invariants,
};
use sha2::{Digest, Sha256};

async fn sync_nntp_overviews(
    db: &Path,
    cfg: &SyncConfig,
) -> Result<OverviewSyncReport, SyncError> {
    with_test_store(db, |w, r| async move {
        nnus_sync::sync_nntp_overviews(&w, &r, cfg).await
    })
    .await
}

async fn fetch_nntp_bodies(
    db: &Path,
    cfg: &FetchConfig,
) -> Result<BodyFetchReport, SyncError> {
    with_test_store(db, |w, r| async move {
        nnus_sync::fetch_nntp_bodies(&w, &r, cfg).await
    })
    .await
}

async fn refer_ancestors(
    db: &Path,
    cfg: &ReferConfig,
) -> Result<ReferReport, SyncError> {
    with_test_store(db, |w, r| async move {
        nnus_sync::refer_ancestors(&w, &r, cfg).await
    })
    .await
}

async fn refer_thread(
    db: &Path,
    cfg: &ReferThreadConfig,
) -> Result<ReferThreadReport, SyncError> {
    with_test_store(db, |w, r| async move {
        nnus_sync::refer_thread(&w, &r, cfg).await
    })
    .await
}

async fn refer_article(
    db: &Path,
    cfg: &ReferArticleConfig,
) -> Result<ReferArticleReport, SyncError> {
    with_test_store(db, |w, r| async move {
        nnus_sync::refer_article(&w, &r, cfg).await
    })
    .await
}

fn temp_dir(label: &str) -> Result<PathBuf, String> {
    nnus_test_support::harness::temp_dir("nntp-body", label)
}

fn make_art(
    num: u32,
    mid: &str,
    refs: &str,
    subj: &str,
    sec: u32,
) -> MockArticle {
    MockArticle {
        num,
        subject: subj.to_owned(),
        from: "Alice <alice@mock.ex>".to_owned(),
        date: format!("Fri, 25 Dec 2026 12:00:{sec:02} +0000"),
        message_id: mid.to_owned(),
        references: refs.to_owned(),
        bytes: 512,
        lines: 10,
        xref: None,
    }
}

#[tokio::test]
async fn refer_430_cooldown_and_provisional_parent_override()
-> Result<(), String> {
    let dir = temp_dir("refer")?;
    let db = dir.join("meta.sqlite");
    let cache_dir = dir.join("cache");

    // 1. Setup group containing:
    //    - W (refs=[<P@ex>, <Z@ex>]) -> Z is Sparse with provisional
    //      parent P (truncated chain omitting X -> Y).
    //    - M (refs=[<GONE@ex>]) -> GONE returns 430.
    //    Put real RFC 5322 articles for Z ([X, Y]), Y ([X]), and X
    //    (root) in server's by_mid map!
    let mut st = MockNntpState::default();
    let mut arts = BTreeMap::new();
    arts.insert(
        1,
        make_art(1, "<W@ex>", "<P@ex> <Z@ex>", "Re: W", 40),
    );
    arts.insert(
        2,
        make_art(2, "<M@ex>", "<GONE@ex>", "Re: Missing", 50),
    );
    st.groups.insert(
        "g.refer".to_owned(),
        MockGroup {
            low: 1,
            high: 2,
            status: None,
            description: None,
            articles: arts,
        },
    );

    let raw_x = concat!(
        "From: Root <x@ex>\r\n",
        "Subject: Root X\r\n",
        "Date: Fri, 25 Dec 2026 12:00:10 +0000\r\n",
        "Message-ID: <X@ex>\r\n",
        "\r\n",
        "Hello from root X.\r\n"
    )
    .as_bytes()
    .to_vec();
    let raw_y = concat!(
        "From: Mid <y@ex>\r\n",
        "Subject: Re: Root X\r\n",
        "Date: Fri, 25 Dec 2026 12:00:20 +0000\r\n",
        "Message-ID: <Y@ex>\r\n",
        "References: <X@ex>\r\n",
        "\r\n",
        "Reply Y.\r\n"
    )
    .as_bytes()
    .to_vec();
    let raw_z = concat!(
        "From: Parent <z@ex>\r\n",
        "Subject: Re: Root X\r\n",
        "Date: Fri, 25 Dec 2026 12:00:30 +0000\r\n",
        "Message-ID: <Z@ex>\r\n",
        "References: <X@ex> <Y@ex>\r\n",
        "\r\n",
        "Reply Z.\r\n"
    )
    .as_bytes()
    .to_vec();
    st.by_mid.insert("<X@ex>".to_owned(), raw_x.clone());
    st.by_mid.insert("<Y@ex>".to_owned(), raw_y);
    st.by_mid.insert("<Z@ex>".to_owned(), raw_z.clone());

    let srv =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;

    let mut scfg = SyncConfig::new(srv.endpoint(), "mock");
    scfg.group = Some("g.refer".to_owned());
    sync_nntp_overviews(&db, &scfg)
        .await
        .map_err(|e| e.to_string())?;

    let (w_aid, m_aid) = {
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let w = r
            .lookup_by_mid("<W@ex>")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing W".to_owned())?
            .aid;
        let m = r
            .lookup_by_mid("<M@ex>")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing M".to_owned())?
            .aid;
        (Aid::new(w), Aid::new(m))
    };

    // Part A: Refer W recursively -> refers Z, Y, X; overrides Z's
    // provisional parent P to Y; updates W's root from P to X!
    let h_w = refer_ancestors(
        &db,
        &ReferConfig {
            endpoint: srv.endpoint(),
            aid: w_aid,
            depth: ReferDepth::Root,
            cache_dir: cache_dir.clone(),
            dict_path: None,
            now_secs: Some(1_766_700_000),
            connect: None,
            auth: None,
            pool: None,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(h_w.referred, 3);
    assert_eq!(h_w.provisional_overrides, 1);
    assert!(h_w.invariants_ok);

    {
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let inv = verify_thread_invariants(&r)
            .map_err(|e| e.to_string())?;
        assert!(inv.ok, "invariants failed: {inv:?}");

        let tuples =
            logical_topology_tuples(&r).map_err(|e| e.to_string())?;
        let by_mid: HashMap<_, _> =
            tuples.iter().map(|t| (t.mid.as_str(), t)).collect();
        assert_eq!(
            by_mid["Z@ex"].parent_mid.as_deref(),
            Some("Y@ex")
        );
        assert_eq!(
            by_mid["Z@ex"].thread_flags
                & THREAD_FLAG_PROVISIONAL_PARENT,
            0
        );
        assert_eq!(by_mid["W@ex"].root_mid, "X@ex");

        // Verify referred Z raw bytes round-trip from .nnpk.
        let z_aid = r
            .lookup_by_mid("<Z@ex>")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing Z".to_owned())?
            .aid;
        let (state, loc_opt) = r
            .message_body_loc(Aid::new(z_aid))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing Z loc".to_owned())?;
        assert_eq!(state, 2);
        let loc =
            loc_opt.ok_or_else(|| "Z loc was None".to_owned())?;
        let pack_file = cache_dir
            .join("g1")
            .join(format!("pk-{:06}.nnpk", loc.pack_id().get()));
        let reader = PackReader::open(&pack_file, None)
            .map_err(|e| e.to_string())?;
        let rec = reader
            .read_at(loc.offset(), None)
            .map_err(|e| e.to_string())?;
        assert_eq!(rec.raw, raw_z);
    }

    // Part B: Refer M -> GONE returns 430 -> remote_absent set.
    let base_now = 1_766_700_000i64;
    let h_m1 = refer_ancestors(
        &db,
        &ReferConfig {
            endpoint: srv.endpoint(),
            aid: m_aid,
            depth: ReferDepth::Root,
            cache_dir: cache_dir.clone(),
            dict_path: None,
            now_secs: Some(base_now),
            connect: None,
            auth: None,
            pool: None,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(h_m1.marked_absent, 1);

    // Repeat refer within 30d cooldown -> ZERO network ARTICLE cmds!
    srv.clear_commands();
    let h_m2 = refer_ancestors(
        &db,
        &ReferConfig {
            endpoint: srv.endpoint(),
            aid: m_aid,
            depth: ReferDepth::Root,
            cache_dir: cache_dir.clone(),
            dict_path: None,
            now_secs: Some(base_now + 10 * 86_400),
            connect: None,
            auth: None,
            pool: None,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(h_m2.skipped_cooldown, 1);
    assert_eq!(h_m2.rounds, 0);
    assert!(
        srv.commands().is_empty(),
        "must not hit network during 30d cooldown: {:?}",
        srv.commands()
    );

    // After 30-day cooldown expires -> retries ARTICLE <GONE@ex>.
    let h_m3 = refer_ancestors(
        &db,
        &ReferConfig {
            endpoint: srv.endpoint(),
            aid: m_aid,
            depth: ReferDepth::Root,
            cache_dir,
            dict_path: None,
            now_secs: Some(
                base_now + REMOTE_ABSENT_COOLDOWN_SECS + 1,
            ),
            connect: None,
            auth: None,
            pool: None,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(h_m3.marked_absent, 1);
    assert!(
        srv.commands()
            .iter()
            .any(|c| c.starts_with("ARTICLE <GONE@ex>")),
        "expected retry after 30d cooldown"
    );

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn crosspost_dedup_disconnect_resume_and_cli()
-> Result<(), String> {
    let dir = temp_dir("fetch-resume")?;
    let db = dir.join("meta.sqlite");
    let cache_dir = dir.join("cache");

    // g.one has 20 articles (1..=20); g.two crossposts 1..=10.
    let mut st = MockNntpState::default();
    let mut g1 = BTreeMap::new();
    let mut g2 = BTreeMap::new();
    let mut expected_sha = HashMap::new();

    for i in 1..=20u32 {
        let mid = format!("<cp-{i}@mock.ex>");
        let art = make_art(i, &mid, "", &format!("Post {i}"), i % 60);
        let raw = format!(
            concat!(
                "From: Alice <alice@mock.ex>\r\n",
                "Subject: Post {i}\r\n",
                "Date: Fri, 25 Dec 2026 12:00:{sec:02} +0000\r\n",
                "Message-ID: {mid}\r\n\r\n",
                "Payload line for article {i}.\r\n",
                ".leading-dot-preserved-{i}\r\n"
            ),
            i = i,
            sec = i % 60,
            mid = mid
        )
        .into_bytes();
        expected_sha
            .insert(mid.clone(), Sha256::digest(&raw).to_vec());
        st.by_mid.insert(mid, raw);
        g1.insert(i, art.clone());
        if i <= 10 {
            g2.insert(i, art);
        }
    }
    st.groups.insert(
        "g.one".to_owned(),
        MockGroup {
            low: 1,
            high: 20,
            status: None,
            description: None,
            articles: g1,
        },
    );
    st.groups.insert(
        "g.two".to_owned(),
        MockGroup {
            low: 1,
            high: 10,
            status: None,
            description: None,
            articles: g2,
        },
    );
    // Drop connection after 7 ARTICLEs to force mid-fetch EOF.
    st.disconnect_after_articles = Some(7);

    let srv =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;

    // Sync overviews for both groups first.
    {
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let s = w
            .ensure_server("nntp", "mock", "{}")
            .map_err(|e| e.to_string())?;
        w.ensure_group(s, "g.one", 0).map_err(|e| e.to_string())?;
        w.ensure_group(s, "g.two", 0).map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
    }
    let scfg = SyncConfig::new(srv.endpoint(), "mock");
    sync_nntp_overviews(&db, &scfg)
        .await
        .map_err(|e| e.to_string())?;

    // First fetch on g.one (batch=5, 1 conn) commits batch 1 (5
    // articles), then disconnects mid batch 2.
    let fcfg1 = FetchConfig {
        endpoint: srv.endpoint(),
        group: "g.one".to_owned(),
        selector: FetchSelector::All,
        cache_dir: cache_dir.clone(),
        dict_path: None,
        max_conns: 1,
        batch_size: 5,
        connect: None,
        auth: None,
        pool: None,
    };
    let first_res = fetch_nntp_bodies(&db, &fcfg1).await;
    assert!(first_res.is_err(), "expected mid-stream disconnect");

    // Reconnect (clear disconnect fault) and resume g.one.
    srv.mutate(|s| {
        s.disconnect_after_articles = None;
    });
    let resume_rep = fetch_nntp_bodies(&db, &fcfg1)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(resume_rep.planned, 15);
    assert_eq!(resume_rep.fetched, 15);

    // Fetching g.two (10 crossposts already stored via g.one) must
    // schedule 0 articles -> zero duplicate downloads or frames!
    let fcfg2 = FetchConfig {
        group: "g.two".to_owned(),
        ..fcfg1
    };
    let cp_rep = fetch_nntp_bodies(&db, &fcfg2)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(cp_rep.planned, 0);
    assert_eq!(cp_rep.fetched, 0);

    // Verify total frames across all .nnpk files == 20 (zero dups)
    // and SHA-256 byte-exact fidelity including dot-unstuffing!
    let mut total_frames = 0u64;
    let g1_dir = cache_dir.join("g1");
    for entry in fs::read_dir(&g1_dir).map_err(|e| e.to_string())? {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().and_then(|s| s.to_str()) == Some("nnpk") {
            let frep = fsck_pack(
                &path,
                None,
                FsckOptions { repair_open: false },
            )
            .map_err(|e| e.to_string())?;
            assert!(frep.ok, "pack fsck failed: {frep:?}");
            total_frames += frep.valid_records;
        }
    }
    assert_eq!(total_frames, 20, "duplicate .nnpk frames written");

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    for (mid, want_sha) in &expected_sha {
        let info = reader
            .lookup_by_mid(mid)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("missing {mid}"))?;
        let (state, loc_opt) = reader
            .message_body_loc(Aid::new(info.aid))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing body loc".to_owned())?;
        assert_eq!(state, 2);
        let loc = loc_opt.ok_or_else(|| "loc None".to_owned())?;
        let pack_file = g1_dir
            .join(format!("pk-{:06}.nnpk", loc.pack_id().get()));
        let pr = PackReader::open(&pack_file, None)
            .map_err(|e| e.to_string())?;
        let rec = pr
            .read_at(loc.offset(), None)
            .map_err(|e| e.to_string())?;
        assert_eq!(
            Sha256::digest(&rec.raw).as_slice(),
            want_sha.as_slice()
        );
    }

    // Exercise nnusctl bench nntp --suite bodies and --suite refer.
    if let Some(nnusctl) = find_nnusctl() {
        let ep = srv.endpoint();
        let out_b = tokio::task::spawn_blocking({
            let ctl = nnusctl.clone();
            let e = ep.clone();
            move || {
                Command::new(&ctl)
                    .args([
                        "bench",
                        "nntp",
                        &e,
                        "--read-only",
                        "--suite",
                        "bodies",
                        "--group",
                        "g.one",
                        "--limit",
                        "10",
                        "--json",
                    ])
                    .output()
            }
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        assert!(
            out_b.status.success(),
            "bench bodies failed: {}",
            String::from_utf8_lossy(&out_b.stderr)
        );
        let vb: serde_json::Value =
            serde_json::from_slice(&out_b.stdout)
                .map_err(|e| e.to_string())?;
        assert_eq!(vb["articles"], 10);
        assert_eq!(vb["strictly_readonly"], true);

        let out_h = tokio::task::spawn_blocking(move || {
            Command::new(&nnusctl)
                .args([
                    "bench",
                    "nntp",
                    &ep,
                    "--read-only",
                    "--suite",
                    "refer",
                    "--group",
                    "g.one",
                    "--limit",
                    "10",
                    "--json",
                ])
                .output()
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        assert!(
            out_h.status.success(),
            "bench refer failed: {}",
            String::from_utf8_lossy(&out_h.stderr)
        );
        let vh: serde_json::Value =
            serde_json::from_slice(&out_h.stdout)
                .map_err(|e| e.to_string())?;
        assert_eq!(vh["found"], 10);
        assert_eq!(vh["strictly_readonly"], true);

        // Verify `nnusctl fetch` with default XDG paths writes
        // `pk-XXXXXX.nnpk` under `$XDG_CACHE_HOME/nnus/cache/g1/`
        // where `nnusctl pack fsck` and `nnusctl pack cat` find it
        // automatically without explicit `--dir`.
        let xdg_work = temp_dir("xdg-interop")?;
        let xdg_data = xdg_work.join("data");
        let xdg_cache = xdg_work.join("cache");
        let xdg_state = xdg_work.join("state");
        let xdg_cfg = xdg_work.join("config");
        let xdg_db = xdg_data.join("nnus").join("meta.sqlite");
        let ep2 = srv.endpoint();
        let ctl_path = find_nnusctl()
            .ok_or_else(|| "missing nnusctl".to_owned())?;
        let sync_xdg = tokio::task::spawn_blocking({
            let ctl = ctl_path.clone();
            let e = ep2.clone();
            let xd = xdg_data.clone();
            let xc = xdg_cache.clone();
            let xs = xdg_state.clone();
            let xg = xdg_cfg.clone();
            move || {
                Command::new(&ctl)
                    .env("XDG_DATA_HOME", &xd)
                    .env("XDG_CACHE_HOME", &xc)
                    .env("XDG_STATE_HOME", &xs)
                    .env("XDG_CONFIG_HOME", &xg)
                    .args([
                        "sync",
                        "--overview",
                        "--endpoint",
                        &e,
                        "--group",
                        "g.two",
                    ])
                    .output()
            }
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        assert!(
            sync_xdg.status.success(),
            "xdg sync failed: {}",
            String::from_utf8_lossy(&sync_xdg.stderr)
        );
        let fetch_xdg = tokio::task::spawn_blocking({
            let ctl = ctl_path.clone();
            let e = ep2.clone();
            let xd = xdg_data.clone();
            let xc = xdg_cache.clone();
            let xs = xdg_state.clone();
            let xg = xdg_cfg.clone();
            move || {
                Command::new(&ctl)
                    .env("XDG_DATA_HOME", &xd)
                    .env("XDG_CACHE_HOME", &xc)
                    .env("XDG_STATE_HOME", &xs)
                    .env("XDG_CONFIG_HOME", &xg)
                    .args([
                        "fetch",
                        "--group",
                        "g.two",
                        "--recent",
                        "2",
                        "--endpoint",
                        &e,
                    ])
                    .output()
            }
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        assert!(
            fetch_xdg.status.success(),
            "xdg fetch failed: {}",
            String::from_utf8_lossy(&fetch_xdg.stderr)
        );
        let fsck_xdg = tokio::task::spawn_blocking({
            let ctl = ctl_path.clone();
            let xd = xdg_data.clone();
            let xc = xdg_cache.clone();
            let xs = xdg_state.clone();
            let xg = xdg_cfg.clone();
            move || {
                Command::new(&ctl)
                    .env("XDG_DATA_HOME", &xd)
                    .env("XDG_CACHE_HOME", &xc)
                    .env("XDG_STATE_HOME", &xs)
                    .env("XDG_CONFIG_HOME", &xg)
                    .args(["pack", "fsck", "--json"])
                    .output()
            }
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        assert!(
            fsck_xdg.status.success(),
            "xdg pack fsck failed: {}",
            String::from_utf8_lossy(&fsck_xdg.stderr)
        );
        let fjson: serde_json::Value =
            serde_json::from_slice(&fsck_xdg.stdout)
                .map_err(|e| e.to_string())?;
        assert_eq!(fjson["ok"], true);
        assert_eq!(fjson["checked"], 1);
        assert_eq!(fjson["files"][0]["valid_records"], 2);

        let xr =
            StoreReader::open(&xdg_db).map_err(|e| e.to_string())?;
        let xinfo = xr
            .lookup_by_mid("<cp-10@mock.ex>")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing cp-10 in xdg db".to_owned())?;
        let (_, xloc_opt) = xr
            .message_body_loc(Aid::new(xinfo.aid))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing xloc".to_owned())?;
        let xloc = xloc_opt.ok_or_else(|| "xloc None".to_owned())?;
        let cat_xdg = tokio::task::spawn_blocking(move || {
            Command::new(&ctl_path)
                .env("XDG_DATA_HOME", &xdg_data)
                .env("XDG_CACHE_HOME", &xdg_cache)
                .env("XDG_STATE_HOME", &xdg_state)
                .env("XDG_CONFIG_HOME", &xdg_cfg)
                .args(["pack", "cat", &xloc.as_raw().to_string()])
                .output()
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        assert!(
            cat_xdg.status.success(),
            "xdg pack cat failed: {}",
            String::from_utf8_lossy(&cat_xdg.stderr)
        );
        assert_eq!(
            Sha256::digest(&cat_xdg.stdout).as_slice(),
            expected_sha["<cp-10@mock.ex>"].as_slice()
        );
        let _ = fs::remove_dir_all(&xdg_work);
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn consumer_missing_dict_error_is_not_masked_by_channel_close()
-> Result<(), String> {
    let dir = temp_dir("missing-dict")?;
    let db = dir.join("meta.sqlite");
    let cache_dir = dir.join("cache");
    let missing_dict = dir.join("does-not-exist.zdict");

    let mut st = MockNntpState::default();
    let mut g1 = BTreeMap::new();
    for i in 1..=4u32 {
        let mid = format!("<md-{i}@mock.ex>");
        g1.insert(i, make_art(i, &mid, "", &format!("Post {i}"), i));
        st.by_mid.insert(
            mid.clone(),
            format!(
                concat!(
                    "From: A <a@mock.ex>\r\n",
                    "Message-ID: {mid}\r\n\r\nHi\r\n"
                ),
                mid = mid
            )
            .into_bytes(),
        );
    }
    st.groups.insert(
        "g.md".to_owned(),
        MockGroup {
            low: 1,
            high: 4,
            status: None,
            description: None,
            articles: g1,
        },
    );
    let srv =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;

    let mut scfg = SyncConfig::new(srv.endpoint(), "mock");
    scfg.group = Some("g.md".to_owned());
    sync_nntp_overviews(&db, &scfg)
        .await
        .map_err(|e| e.to_string())?;

    let fcfg = FetchConfig {
        endpoint: srv.endpoint(),
        group: "g.md".to_owned(),
        selector: FetchSelector::All,
        cache_dir: cache_dir.clone(),
        dict_path: Some(missing_dict.clone()),
        max_conns: 2,
        batch_size: 2,
        connect: None,
        auth: None,
        pool: None,
    };
    let err = fetch_nntp_bodies(&db, &fcfg)
        .await
        .err()
        .ok_or_else(|| "expected error on missing dict".to_owned())?;
    assert!(
        matches!(err, nnus_sync::SyncError::Io(_)),
        "expected Io error from missing dict, got {err:?}"
    );

    if let Some(ctl) = find_nnusctl() {
        let ep = srv.endpoint();
        let md = missing_dict.clone();
        let out = tokio::task::spawn_blocking(move || {
            Command::new(ctl)
                .args([
                    "bench",
                    "nntp",
                    &ep,
                    "--read-only",
                    "--suite",
                    "bodies",
                    "--group",
                    "g.md",
                    "--limit",
                    "4",
                    "--conns",
                    "2",
                    "--dict",
                ])
                .arg(&md)
                .output()
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        assert!(
            !out.status.success(),
            "expected bench failure on missing dict"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("bench nntp:"),
            "unexpected stderr: {stderr}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

/// Live read-only bodies & refer benchmark against an opt-in
/// read-only NNTP endpoint configured via `NNUS_LIVE_NNTP_ENDPOINT`.
#[tokio::test]
#[ignore = "requires NNUS_LIVE_NNTP_ENDPOINT read-only archive"]
async fn live_readonly_bodies_and_refer_bench() -> Result<(), String>
{
    let endpoint =
        std::env::var("NNUS_LIVE_NNTP_ENDPOINT").map_err(|_| {
            "set NNUS_LIVE_NNTP_ENDPOINT to a read-only NNTP server"
                .to_owned()
        })?;
    let group = std::env::var("NNUS_LIVE_NNTP_GROUP")
        .unwrap_or_else(|_| "gmane.emacs.devel".to_owned());
    let ctl = find_nnusctl()
        .ok_or_else(|| "missing built nnusctl binary".to_owned())?;
    let h_out = Command::new(&ctl)
        .args([
            "bench",
            "nntp",
            &endpoint,
            "--read-only",
            "--suite",
            "refer",
            "--group",
            &group,
            "--limit",
            "200",
            "--json",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        h_out.status.success(),
        "refer bench failed: {}",
        String::from_utf8_lossy(&h_out.stderr)
    );
    let hrep: serde_json::Value =
        serde_json::from_slice(&h_out.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(hrep["strictly_readonly"].as_bool(), Some(true));
    assert!(hrep["found"].as_u64().unwrap_or(0) > 0);
    let p50 = hrep["p50_ms"].as_f64().unwrap_or(f64::INFINITY);
    assert!(p50 <= 1.0, "refer P50 {p50:.3}ms > 1.0ms");

    let b_out = Command::new(&ctl)
        .args([
            "bench",
            "nntp",
            &endpoint,
            "--read-only",
            "--suite",
            "bodies",
            "--conns",
            "4",
            "--json",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        b_out.status.success(),
        "bodies bench failed: {}",
        String::from_utf8_lossy(&b_out.stderr)
    );
    let brep: serde_json::Value =
        serde_json::from_slice(&b_out.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(brep["strictly_readonly"].as_bool(), Some(true));
    assert!(brep["articles"].as_u64().unwrap_or(0) > 0);
    let rate = brep["articles_per_sec"].as_f64().unwrap_or(0.0);
    assert!(rate >= 5_000.0, "bodies rate {rate:.1}/s < 5000/s");
    Ok(())
}

#[tokio::test]
async fn refer_thread_and_article_handle_truncated_refs_and_430()
-> Result<(), String> {
    use nnus_sync::DEFAULT_REFER_THREAD_LIMIT;

    let dir = temp_dir("refer-thread-mid")?;
    let db = dir.join("meta.sqlite");
    let cache = dir.join("cache");

    // Truncated References chain: X (430 absent) <- A <- B <- C,
    // where C is synced in g.one with only B in References; A & B
    // live on the NNTP server; D is a cross-group reply to B in
    // g.two.
    let mut g1 = BTreeMap::new();
    g1.insert(
        10,
        MockArticle {
            num: 10,
            subject: "Re: Deep thread".to_owned(),
            from: "C <c@ex>".to_owned(),
            date: "Fri, 26 Dec 2026 03:00:00 +0000".to_owned(),
            message_id: "<rt-c@ex>".to_owned(),
            references: "<rt-b@ex>".to_owned(),
            bytes: 120,
            lines: 3,
            xref: None,
        },
    );
    let mut g2 = BTreeMap::new();
    g2.insert(
        20,
        MockArticle {
            num: 20,
            subject: "Re: Deep thread".to_owned(),
            from: "D <d@ex>".to_owned(),
            date: "Fri, 26 Dec 2026 04:00:00 +0000".to_owned(),
            message_id: "<rt-d@ex>".to_owned(),
            references: "<rt-b@ex>".to_owned(),
            bytes: 120,
            lines: 3,
            xref: None,
        },
    );

    let mut st = MockNntpState::default();
    st.groups.insert(
        "g.one".to_owned(),
        MockGroup {
            low: 10,
            high: 10,
            status: None,
            description: None,
            articles: g1,
        },
    );
    st.groups.insert(
        "g.two".to_owned(),
        MockGroup {
            low: 20,
            high: 20,
            status: None,
            description: None,
            articles: g2,
        },
    );
    st.by_mid.insert(
        "<rt-b@ex>".to_owned(),
        concat!(
            "From: B <b@ex>\r\n",
            "Subject: Re: Deep thread\r\n",
            "Date: Fri, 26 Dec 2026 02:00:00 +0000\r\n",
            "Message-ID: <rt-b@ex>\r\n",
            "References: <rt-a@ex>\r\n",
            "\r\n",
            "Body B\r\n"
        )
        .as_bytes()
        .to_vec(),
    );
    st.by_mid.insert(
        "<rt-a@ex>".to_owned(),
        concat!(
            "From: A <a@ex>\r\n",
            "Subject: Deep thread\r\n",
            "Date: Fri, 26 Dec 2026 01:00:00 +0000\r\n",
            "Message-ID: <rt-a@ex>\r\n",
            "References: <rt-missing@ex>\r\n",
            "\r\n",
            "Body A\r\n"
        )
        .as_bytes()
        .to_vec(),
    );
    st.by_mid.insert(
        "<standalone@ex>".to_owned(),
        concat!(
            "From: S <s@ex>\r\n",
            "Subject: Standalone\r\n",
            "Date: Fri, 26 Dec 2026 05:00:00 +0000\r\n",
            "Message-ID: <standalone@ex>\r\n",
            "\r\n",
            "Standalone body\r\n"
        )
        .as_bytes()
        .to_vec(),
    );

    let srv =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;
    {
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let s = w
            .ensure_server("nntp", "mock", "{}")
            .map_err(|e| e.to_string())?;
        w.ensure_group(s, "g.one", 0).map_err(|e| e.to_string())?;
        w.ensure_group(s, "g.two", 0).map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
    }
    let mut scfg = SyncConfig::new(srv.endpoint(), "mock");
    scfg.max_conns = 1;
    sync_nntp_overviews(&db, &scfg)
        .await
        .map_err(|e| e.to_string())?;

    let aid_c: Aid = {
        let r = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let id: i64 = r
            .with_conn(|c| {
                Ok(c.query_row(
                    "SELECT id FROM article WHERE mid = 'rt-c@ex'",
                    [],
                    |row| row.get(0),
                )?)
            })
            .map_err(|e| e.to_string())?;
        Aid::new(id)
    };

    let tcfg = ReferThreadConfig {
        endpoint: srv.endpoint(),
        aid: aid_c,
        group: Some("g.one".to_owned()),
        limit: DEFAULT_REFER_THREAD_LIMIT,
        cache_dir: cache.clone(),
        dict_path: None,
        now_secs: Some(1_766_700_000),
        connect: None,
        auth: None,
        pool: None,
    };
    let trep =
        refer_thread(&db, &tcfg).await.map_err(|e| e.to_string())?;
    assert!(trep.invariants_ok);
    assert!(trep.audit.is_strictly_readonly());
    // Referred B and A; marked rt-missing@ex as 430 remote_absent.
    assert_eq!(trep.referred, 2);
    assert_eq!(trep.marked_absent, 1);
    // Thread spans X + A + B + C + D = 5 articles across both groups.
    assert_eq!(trep.thread_articles, 5);
    assert_eq!(trep.group_articles, 1);
    assert!(!trep.truncated);

    // refer_article (`M-^`) fetches <standalone@ex> on first call,
    // hits local cache on second call with 0 network traffic, and
    // marks <no-such-430@ex> remote_absent.
    let mcfg = ReferArticleConfig {
        endpoint: srv.endpoint(),
        mid: "<standalone@ex>".to_owned(),
        cache_dir: cache.clone(),
        dict_path: None,
        now_secs: Some(1_766_700_000),
        connect: None,
        auth: None,
        pool: None,
    };
    let r1 =
        refer_article(&db, &mcfg).await.map_err(|e| e.to_string())?;
    assert!(r1.found && r1.fetched && !r1.already_local);
    assert!(r1.invariants_ok && r1.audit.is_strictly_readonly());

    let r2 =
        refer_article(&db, &mcfg).await.map_err(|e| e.to_string())?;
    assert!(r2.found && r2.already_local && !r2.fetched);
    assert!(r2.audit.counts.is_empty());

    let mcfg430 = ReferArticleConfig {
        endpoint: srv.endpoint(),
        mid: "<no-such-430@ex>".to_owned(),
        cache_dir: cache,
        dict_path: None,
        now_secs: Some(1_766_700_000),
        connect: None,
        auth: None,
        pool: None,
    };
    let r430 = refer_article(&db, &mcfg430)
        .await
        .map_err(|e| e.to_string())?;
    assert!(!r430.found && r430.remote_absent && !r430.fetched);
    assert!(r430.invariants_ok && r430.audit.is_strictly_readonly());

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn multi_server_same_group_name_fetches_from_matching_server()
-> Result<(), String> {
    let dir = temp_dir("multi-srv")?;
    let db = dir.join("meta.sqlite");
    let cache = dir.join("cache");

    let mut st = MockNntpState::default();
    let mut arts = BTreeMap::new();
    for i in 1..=3u32 {
        let mid = format!("<ms-{i}@srv-b.ex>");
        arts.insert(
            i,
            make_art(i, &mid, "", &format!("Multi {i}"), i),
        );
        st.by_mid.insert(
            mid.clone(),
            format!(
                concat!(
                    "From: Bob <bob@srv-b.ex>\r\n",
                    "Subject: Multi {i}\r\n",
                    "Date: Sat, 26 Dec 2026 12:00:0{i} +0000\r\n",
                    "Message-ID: {mid}\r\n\r\n",
                    "Body {i} on server B.\r\n"
                ),
                i = i,
                mid = mid,
            )
            .into_bytes(),
        );
    }
    st.groups.insert(
        "comp.lang.c".to_owned(),
        MockGroup {
            low: 1,
            high: 3,
            status: Some("y".to_owned()),
            description: None,
            articles: arts,
        },
    );

    let srv_b =
        MockNntpServer::start(st).await.map_err(|e| e.to_string())?;

    // Insert `srv-a` first so `srv-a`'s `comp.lang.c` has a lower
    // `group_info.id` than `srv-b`'s `comp.lang.c` (and 0 rows).
    {
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sa = w
            .ensure_server("nntp", "srv-a", "{}")
            .map_err(|e| e.to_string())?;
        w.ensure_group(sa, "comp.lang.c", 0)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;
    }

    let resolved =
        nnus_sync::ResolvedNntpServer::from_plain_endpoint(
            "srv-b",
            &srv_b.endpoint(),
        )
        .map_err(|e| e.to_string())?;
    let mut scfg = SyncConfig::from_resolved(&resolved, None);
    scfg.group = Some("comp.lang.c".to_owned());
    let srep = sync_nntp_overviews(&db, &scfg)
        .await
        .map_err(|e| e.to_string())?;
    assert!(srep.invariants_ok);
    assert_eq!(srep.rows_downloaded, 3);

    let fcfg = FetchConfig {
        endpoint: resolved.endpoint(),
        group: "comp.lang.c".to_owned(),
        selector: FetchSelector::Recent(5),
        cache_dir: cache,
        dict_path: None,
        max_conns: 1,
        batch_size: 5,
        connect: Some(resolved.connect),
        auth: None,
        pool: None,
    };
    let frep = fetch_nntp_bodies(&db, &fcfg)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(frep.planned, 3);
    assert_eq!(frep.fetched, 3);
    assert!(frep.audit.is_strictly_readonly());

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
