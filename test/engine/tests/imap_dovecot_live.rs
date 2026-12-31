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

//! Opt-in live integration and 100k-message initial-sync benchmark
//! tests against a real rootless Dovecot 2.4+ IMAP server (`cargo
//! test -- --ignored`).
//!
//! Run inside `nix shell nixpkgs#dovecot` or with `NNUS_DOVECOT_IMAP`
//! pointing at `libexec/dovecot/imap`.

use std::fs;
use std::io::Write as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use nnus_core::{
    Aid, AuthMode, CompressMode, GroupId, NnusConfig, TlsMode,
};
use nnus_imap::{
    ExamineOptions, IdleOutcome, ImapConn, ImapConnectConfig,
};
use nnus_store::{
    ArticleMark, GroupKind, LEVEL_DEFAULT_SUBSCRIBED, MarkAction,
    MarkOp, StoreError, StoreReader, StoreReaderPool, StoreWriter,
};
use nnus_sync::{
    ImapBodyFetchRequest, ImapSyncPath, NntpRuntime,
    ResolvedImapServer, TransferContext, create_writable_group,
    delete_writable_group, drain_pending_oplog, execute_article_move,
    expunge_writable_group, fetch_imap_bodies, rename_writable_group,
    resolve_imap_server, sync_imap_active_list, sync_imap_mailbox,
};
use nnus_test_support::harness::secure_temp_dir;
use tokio::net::TcpListener;
use tokio::process::Command as TokioCommand;
use tokio::sync::watch;
use tokio::task::JoinHandle;

fn uid_to_aid(
    r: &StoreReader,
    gid: GroupId,
    uid: u32,
) -> Result<Option<Aid>, StoreError> {
    let rows = r.summary_window(gid, 0, 1_000)?;
    Ok(rows
        .into_iter()
        .find(|row| row.artnum == i64::from(uid))
        .map(|row| Aid::new(row.aid)))
}

fn locate_dovecot_imap() -> Result<PathBuf, String> {
    if let Ok(explicit) = std::env::var("NNUS_DOVECOT_IMAP") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let doveadm = dir.join("doveadm");
            if doveadm.is_file()
                && let Some(prefix) = dir.parent()
            {
                let cand = prefix.join("libexec/dovecot/imap");
                if cand.is_file() {
                    return Ok(cand);
                }
            }
        }
    }
    Err(concat!(
        "dovecot imap binary not found; set NNUS_DOVECOT_IMAP ",
        "or run inside `nix shell nixpkgs#dovecot`"
    )
    .to_owned())
}

struct RootlessDovecotBridge {
    addr: SocketAddr,
    mail_dir: PathBuf,
    handle: JoinHandle<()>,
}

impl RootlessDovecotBridge {
    async fn start(root: &Path) -> Result<Self, String> {
        let imap_bin = locate_dovecot_imap()?;
        let mail_dir = root.join("mail");
        for sub in ["cur", "new", "tmp"] {
            fs::create_dir_all(mail_dir.join(sub))
                .map_err(|e| e.to_string())?;
        }
        let conf_path = root.join("dovecot.conf");
        let conf = format!(
            concat!(
                "dovecot_config_version = 2.4.0\n",
                "dovecot_storage_version = 2.4.0\n",
                "mail_driver = maildir\n",
                "mail_path = {}\n"
            ),
            mail_dir.display()
        );
        fs::write(&conf_path, conf).map_err(|e| e.to_string())?;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr =
            listener.local_addr().map_err(|e| e.to_string())?;

        let handle = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let bin = imap_bin.clone();
                let cfg = conf_path.clone();
                tokio::spawn(async move {
                    let Ok(mut child) = TokioCommand::new(&bin)
                        .arg("-c")
                        .arg(&cfg)
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .kill_on_drop(true)
                        .spawn()
                    else {
                        return;
                    };
                    let (mut tcp_r, mut tcp_w) = tcp.into_split();
                    let (Some(mut c_in), Some(mut c_out)) =
                        (child.stdin.take(), child.stdout.take())
                    else {
                        return;
                    };
                    let up = tokio::io::copy(&mut tcp_r, &mut c_in);
                    let dn = tokio::io::copy(&mut c_out, &mut tcp_w);
                    let _ = tokio::select! {
                        r = up => r,
                        r = dn => r,
                    };
                    let _ = child.kill().await;
                });
            }
        });

        Ok(Self {
            addr,
            mail_dir,
            handle,
        })
    }

    fn resolved(&self, name: &str) -> ResolvedImapServer {
        ResolvedImapServer {
            server_name: name.to_owned(),
            connect: ImapConnectConfig {
                server_name: name.to_owned(),
                host: "127.0.0.1".to_owned(),
                port: self.addr.port(),
                tls: TlsMode::None,
                compress: CompressMode::Auto,
                allow_insecure_auth: false,
                auth_mode: AuthMode::Proactive,
                io_timeout: Duration::from_secs(60),
                custom_roots: None,
            },
            auth: None,
            redacted_config_json: format!(
                concat!(
                    "{{\"kind\":\"imap\",\"host\":\"127.0.0.1\",",
                    "\"port\":{},\"tls\":\"none\"}}"
                ),
                self.addr.port()
            ),
            max_conns: 2,
            idle_timeout: Duration::from_secs(60),
            overview_depth: 0,
            idle: true,
            idle_mailboxes: vec!["INBOX".to_owned()],
            idle_renew_secs: 600,
            read_only: false,
        }
    }
}

impl Drop for RootlessDovecotBridge {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn write_maildir_msg(
    dir: &Path,
    subdir: &str,
    fname: &str,
    idx: usize,
    refs: Option<&str>,
) -> Result<(), String> {
    let mut f = fs::File::create(dir.join(subdir).join(fname))
        .map_err(|e| e.to_string())?;
    let refs_line = refs
        .map(|r| format!("References: {r}\r\n"))
        .unwrap_or_default();
    write!(
        f,
        concat!(
            "From: Bench User <user{i}@dovecot.test>\r\n",
            "To: Inbox Reader <reader@dovecot.test>\r\n",
            "Date: Mon, 01 Jan 2026 12:00:00 +0000\r\n",
            "Subject: Dovecot live message #{i}\r\n",
            "Message-ID: <dov-live-{i}@dovecot.test>\r\n",
            "{refs}",
            "\r\n",
            "Live Dovecot payload body {i}.\r\n"
        ),
        i = idx,
        refs = refs_line
    )
    .map_err(|e| e.to_string())
}

#[tokio::test]
#[ignore = "requires local Dovecot 2.4+ (`NNUS_DOVECOT_IMAP`)"]
async fn dovecot_live_qresync_idle_compress_peek_and_uidvalidity()
-> Result<(), String> {
    let dir = secure_temp_dir("dovecot-live", "qresync")?;
    let bridge = RootlessDovecotBridge::start(&dir).await?;
    for sub in ["cur", "new", "tmp"] {
        fs::create_dir_all(bridge.mail_dir.join(".Work").join(sub))
            .map_err(|e| e.to_string())?;
    }

    write_maildir_msg(
        &bridge.mail_dir,
        "new",
        "1700000001.M1P1.dov",
        1,
        None,
    )?;
    write_maildir_msg(
        &bridge.mail_dir,
        "new",
        "1700000002.M2P1.dov",
        2,
        Some("<dov-live-1@dovecot.test>"),
    )?;
    write_maildir_msg(
        &bridge.mail_dir,
        "cur",
        "1700000003.M3P1.dov:2,F",
        3,
        None,
    )?;

    let db = dir.join("meta.sqlite");
    let cache_dir = dir.join("cache");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let readers = StoreReaderPool::new(&db, 4);
    let resolved = bridge.resolved("dovecot-live");

    let sid = writer
        .upsert_server_config(
            "imap",
            "dovecot-live",
            &resolved.redacted_config_json,
        )
        .map_err(|e| e.to_string())?;
    let discovered =
        sync_imap_active_list(&writer, sid, &resolved, None)
            .await
            .map_err(|e| e.to_string())?;
    assert!(
        discovered >= 2,
        "expected INBOX + Work, got {discovered}"
    );

    let gid = readers
        .with_reader(|r| r.resolve_group("INBOX"))
        .map_err(|e| e.to_string())?
        .ok_or("INBOX missing")?;
    writer
        .set_group_level(gid, LEVEL_DEFAULT_SUBSCRIBED)
        .map_err(|e| e.to_string())?;

    // 1. Initial sync against real Dovecot 2.4.5 with COMPRESS.
    let rep1 = sync_imap_mailbox(
        &writer, &readers, &resolved, None, gid, "INBOX", None,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(rep1.added, 3);
    assert!(rep1.strictly_readonly);
    let old_uidv = rep1.uidvalidity;

    // 2. Fetch all 3 bodies via BODY.PEEK[] and verify Maildir file
    //    in `new/` stayed unread (zero \Seen mutation!).
    let aids = readers
        .with_reader(|r| {
            let mut v = Vec::new();
            for u in 1..=3u32 {
                if let Some(a) = uid_to_aid(r, gid, u)? {
                    v.push(a);
                }
            }
            Ok(v)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(aids.len(), 3);
    let ft = fetch_imap_bodies(
        &writer,
        &readers,
        &resolved,
        None,
        &ImapBodyFetchRequest {
            group_id: gid,
            mailbox: "INBOX",
            aids: &aids,
            cache_dir: &cache_dir,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(ft.fetched, 3);
    assert!(
        bridge.mail_dir.join("new/1700000001.M1P1.dov").is_file(),
        "BODY.PEEK[] must NOT move unread message out of new/"
    );

    // Mark UID 1 Read locally in SQLite.
    writer
        .apply_marks(gid, vec![1], MarkOp::Read)
        .map_err(|e| e.to_string())?;

    // 3. FastSkip when unchanged.
    let skip = sync_imap_mailbox(
        &writer, &readers, &resolved, None, gid, "INBOX", None,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(skip.path, ImapSyncPath::FastSkip);

    // 4. Real Dovecot RFC 2177 IDLE wakeup on delivering message 4
    //    into mail/new/.
    let mut iconn = ImapConn::connect_readonly_configured(
        resolved.connect.clone(),
        None,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert!(
        iconn.is_compressed(),
        "expected Dovecot 2.4 COMPRESS=DEFLATE active"
    );
    let _ = iconn
        .examine("INBOX", &ExamineOptions::default())
        .await
        .map_err(|e| e.to_string())?;
    let (_tx, mut rx) = watch::channel(false);
    let mdir = bridge.mail_dir.clone();
    let deliver = async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = write_maildir_msg(
            &mdir,
            "new",
            "1700000004.M4P1.dov",
            4,
            None,
        );
    };
    let (idle_res, _) = tokio::join!(
        iconn.idle(Duration::from_secs(5), &mut rx),
        deliver
    );
    let outcome = idle_res.map_err(|e| e.to_string())?;
    match outcome {
        IdleOutcome::Exists(n) => {
            assert!(n >= 4, "Dovecot IDLE exists={n}");
        }
        other => {
            return Err(format!(
                "expected Dovecot IDLE Exists, got {other:?}"
            ));
        }
    }
    let _ = iconn.logout().await;

    // 5. Incremental QRESYNC picks up message 4 and keeps UID 1 Read.
    let rep2 = sync_imap_mailbox(
        &writer, &readers, &resolved, None, gid, "INBOX", None,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(rep2.path, ImapSyncPath::Qresync);
    assert_eq!(rep2.added, 1);

    // 6. Real Dovecot UIDVALIDITY reset: rewrite dovecot-uidlist
    //    with new UIDVALIDITY and remove index files, then resync.
    let uidlist_path = bridge.mail_dir.join("dovecot-uidlist");
    let raw_ul = fs::read_to_string(&uidlist_path)
        .map_err(|e| e.to_string())?;
    let new_uidv = old_uidv.wrapping_add(777);
    let mut lines = raw_ul.lines();
    let first = lines.next().ok_or("empty dovecot-uidlist")?;
    let mut rebuilt = String::new();
    let mut header_tokens: Vec<String> =
        first.split_whitespace().map(str::to_owned).collect();
    for tok in &mut header_tokens {
        if tok.starts_with('V') {
            *tok = format!("V{new_uidv}");
        } else if tok.starts_with('N') {
            *tok = "N105".to_owned();
        }
    }
    rebuilt.push_str(&header_tokens.join(" "));
    rebuilt.push('\n');
    for (i, line) in lines.enumerate() {
        if let Some((_, rest)) = line.split_once(' ') {
            rebuilt.push_str(&format!("{} {}\n", 101 + i, rest));
        }
    }
    fs::write(&uidlist_path, rebuilt).map_err(|e| e.to_string())?;
    for entry in
        fs::read_dir(&bridge.mail_dir).map_err(|e| e.to_string())?
    {
        let p = entry.map_err(|e| e.to_string())?.path();
        if p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("dovecot.index"))
        {
            let _ = fs::remove_file(p);
        }
    }

    let rep3 = sync_imap_mailbox(
        &writer, &readers, &resolved, None, gid, "INBOX", None,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(rep3.path, ImapSyncPath::UidvalidityReset);
    assert_eq!(rep3.uidvalidity, new_uidv);
    assert_eq!(
        rep3.bodies_reused, 3,
        "all 3 cached bodies must be reused across Dovecot reset"
    );
    let (_, read_after) = readers
        .with_reader(|r| r.group_mark_bitmap(gid, ArticleMark::Read))
        .map_err(|e| e.to_string())?;
    assert!(
        read_after.contains(101),
        "local Read mark must migrate 1 -> 101 across Dovecot reset"
    );

    writer.shutdown().map_err(|e| e.to_string())?;
    drop(bridge);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
#[ignore = "100k Dovecot sync benchmark (`NNUS_DOVECOT_IMAP`)"]
async fn dovecot_live_100k_mailbox_initial_sync_bench()
-> Result<(), String> {
    const TOTAL: usize = 100_000;
    let dir = secure_temp_dir("dovecot-100k", "bench")?;
    let bridge = RootlessDovecotBridge::start(&dir).await?;

    // Populate 100,000 real Maildir messages in parallel threads so
    // fixture generation completes rapidly on btrfs NVMe.
    let gen_t0 = Instant::now();
    let workers = 8usize;
    let per_worker = TOTAL / workers;
    let mut handles = Vec::with_capacity(workers);
    for w in 0..workers {
        let mdir = bridge.mail_dir.clone();
        handles.push(std::thread::spawn(
            move || -> Result<(), String> {
                let start = w * per_worker + 1;
                let end = if w + 1 == workers {
                    TOTAL
                } else {
                    (w + 1) * per_worker
                };
                for i in start..=end {
                    let fname = format!("1700{i:06}.M{i}P1.bench:2,");
                    write_maildir_msg(&mdir, "cur", &fname, i, None)?;
                }
                Ok(())
            },
        ));
    }
    for h in handles {
        h.join()
            .map_err(|_| "fixture worker panicked".to_owned())??;
    }
    let gen_secs = gen_t0.elapsed().as_secs_f64();

    // Pre-warm Dovecot's own Maildir uidlist/index via a single
    // EXAMINE so we measure nnus IMAP sync throughput cleanly
    // (and separately report warm vs cold total).
    let warm_t0 = Instant::now();
    let resolved = bridge.resolved("dovecot-100k");
    {
        let mut c = ImapConn::connect_readonly_configured(
            resolved.connect.clone(),
            None,
        )
        .await
        .map_err(|e| e.to_string())?;
        let ex = c
            .examine("INBOX", &ExamineOptions::default())
            .await
            .map_err(|e| e.to_string())?;
        assert_eq!(ex.exists, TOTAL as u32);
        let _ = c.logout().await;
    }
    let dovecot_index_secs = warm_t0.elapsed().as_secs_f64();

    let db = dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let readers = StoreReaderPool::new(&db, 4);
    let sid = writer
        .upsert_server_config(
            "imap",
            "dovecot-100k",
            &resolved.redacted_config_json,
        )
        .map_err(|e| e.to_string())?;
    let gid = writer
        .ensure_group(sid, "INBOX", GroupKind::Mailbox as i64)
        .map_err(|e| e.to_string())?;

    let rep = sync_imap_mailbox(
        &writer,
        &readers,
        &resolved,
        None,
        gid,
        "INBOX",
        Some(0),
    )
    .await
    .map_err(|e| e.to_string())?;

    let msgs_per_sec =
        (rep.added as f64) / rep.elapsed_secs.max(1e-6);
    eprintln!(
        concat!(
            "DOVECOT_100K_BENCH_JSON: ",
            "{{\"messages\":{},\"sync_secs\":{:.3},",
            "\"msgs_per_sec\":{:.1},\"dovecot_index_secs\":{:.3},",
            "\"fixture_gen_secs\":{:.3},\"strictly_readonly\":{}}}"
        ),
        rep.added,
        rep.elapsed_secs,
        msgs_per_sec,
        dovecot_index_secs,
        gen_secs,
        rep.strictly_readonly
    );

    assert_eq!(rep.added, TOTAL);
    assert!(rep.strictly_readonly);
    assert!(
        rep.elapsed_secs <= 60.0,
        "100k IMAP initial sync exceeded 60s gate: {:.3}s",
        rep.elapsed_secs
    );

    // Second sync immediately FastSkips in milliseconds!
    let skip_t0 = Instant::now();
    let skip = sync_imap_mailbox(
        &writer,
        &readers,
        &resolved,
        None,
        gid,
        "INBOX",
        Some(0),
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(skip.path, ImapSyncPath::FastSkip);
    assert_eq!(skip.added, 0);
    eprintln!(
        "DOVECOT_100K_FASTSKIP_MS: {:.2}",
        skip_t0.elapsed().as_secs_f64() * 1000.0
    );

    writer.shutdown().map_err(|e| e.to_string())?;
    drop(bridge);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
#[ignore = "requires local Dovecot 2.4+ (`NNUS_DOVECOT_IMAP`)"]
async fn dovecot_live_writable_ops_and_1000_oplog_replay_bench()
-> Result<(), String> {
    const COUNT: usize = 1_000;
    let dir = secure_temp_dir("dovecot-wb", "oplog1k")?;
    let bridge = RootlessDovecotBridge::start(&dir).await?;
    for sub in ["cur", "new", "tmp"] {
        fs::create_dir_all(
            bridge.mail_dir.join(".Archive").join(sub),
        )
        .map_err(|e| e.to_string())?;
    }
    for i in 1..=COUNT {
        let fname = format!("1700{i:06}.M{i}P1.dovwb:2,");
        write_maildir_msg(&bridge.mail_dir, "cur", &fname, i, None)?;
    }

    let db = dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let readers = StoreReaderPool::new(&db, 4);
    let toml = format!(
        concat!(
            "[servers.dov-wb]\n",
            "kind = \"imap\"\n",
            "host = \"127.0.0.1\"\n",
            "port = {}\n",
            "tls = \"none\"\n",
            "read_only = false\n"
        ),
        bridge.addr.port()
    );
    let cfg =
        NnusConfig::parse_toml(&toml).map_err(|e| e.to_string())?;
    let runtime = std::sync::Arc::new(NntpRuntime::new(cfg));
    let resolved = resolve_imap_server(&runtime, "dov-wb", None)
        .map_err(|e| e.to_string())?;
    let sid = writer
        .upsert_server_config(
            "imap",
            "dov-wb",
            &resolved.redacted_config_json,
        )
        .map_err(|e| e.to_string())?;
    sync_imap_active_list(&writer, sid, &resolved, None)
        .await
        .map_err(|e| e.to_string())?;

    let inbox_gid = readers
        .with_reader(|r| {
            r.resolve_group_on_server("INBOX", Some("dov-wb"))
        })
        .map_err(|e| e.to_string())?
        .ok_or("INBOX missing")?;
    let rep = sync_imap_mailbox(
        &writer, &readers, &resolved, None, inbox_gid, "INBOX", None,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(rep.added, COUNT);

    // Enqueue 1,000 `sync_oplog` mark entries (500 read + 500
    // ticked) via single-writer catch-up + tick batch!
    let all_rows = readers
        .with_reader(|r| {
            r.summary_window(inbox_gid, 0, (COUNT + 10) as i64)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(all_rows.len(), COUNT);
    let first_500: Vec<u32> =
        all_rows[..500].iter().map(|r| r.aid as u32).collect();
    let second_500: Vec<u32> =
        all_rows[500..].iter().map(|r| r.aid as u32).collect();
    writer
        .apply_mark_batch(
            inbox_gid,
            first_500.clone(),
            MarkAction::Read,
        )
        .map_err(|e| e.to_string())?;
    writer
        .apply_mark_batch(inbox_gid, second_500, MarkAction::Tick)
        .map_err(|e| e.to_string())?;
    let stats_before = readers
        .with_reader(|r| r.oplog_stats())
        .map_err(|e| e.to_string())?;
    assert_eq!(stats_before.pending, COUNT);

    // Hard gate: replay 1,000 IMAP `sync_oplog` entries against real
    // rootless Dovecot 2.4.5 in `<= 5.0 s`!
    let t0 = Instant::now();
    let drain = drain_pending_oplog(
        &runtime,
        &writer,
        &readers,
        Some(inbox_gid),
    )
    .await
    .map_err(|e| e.to_string())?;
    let replay_secs = t0.elapsed().as_secs_f64();
    assert_eq!(drain.rows_completed, COUNT);
    assert_eq!(drain.rows_failed, 0);
    eprintln!(
        concat!(
            "DOVECOT_1K_OPLOG_BENCH_JSON: ",
            "{{\"entries\":{},\"replay_secs\":{:.4},",
            "\"entries_per_sec\":{:.1}}}"
        ),
        drain.rows_completed,
        replay_secs,
        (drain.rows_completed as f64) / replay_secs.max(1e-6)
    );
    assert!(
        replay_secs <= 5.0,
        "1,000 IMAP oplog replay exceeded 5s gate: {replay_secs:.4}s"
    );

    // Verify real Dovecot writable MOVE, CREATE, RENAME, DELETE,
    // EXPUNGE work cleanly end-to-end.
    let ctx = TransferContext {
        runtime: std::sync::Arc::clone(&runtime),
        writer: writer.clone(),
        reader_pool: readers.clone(),
        data_dir: dir.join("data"),
        persistent_dir: dir.join("data/persistent"),
        cache_dir: dir.join("cache"),
    };
    let mv = execute_article_move(
        &ctx,
        inbox_gid,
        &[Aid::new(i64::from(first_500[0]))],
        "dov-wb:Archive",
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(mv.count, 1);
    let drain_mv = drain_pending_oplog(
        &runtime,
        &writer,
        &readers,
        Some(inbox_gid),
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(drain_mv.rows_completed, 1);

    let cr = create_writable_group(&ctx, "dov-wb", "LabBox", None)
        .await
        .map_err(|e| e.to_string())?;
    let rn = rename_writable_group(&ctx, cr.group_id, "LabBox2")
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(rn.name, "LabBox2");
    let _ = expunge_writable_group(&ctx, inbox_gid)
        .await
        .map_err(|e| e.to_string())?;
    let _ = delete_writable_group(&ctx, cr.group_id, false)
        .await
        .map_err(|e| e.to_string())?;

    writer.shutdown().map_err(|e| e.to_string())?;
    drop(bridge);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
