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

//! Offline integration tests for TLS, `STARTTLS`, `AUTHINFO`,
//! RFC 8054 `COMPRESS DEFLATE`, and `ServerPool` reconnect behavior.

use std::error::Error;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use nnus_core::{
    AuthError, AuthFuture, AuthMode, CompressMode, CredentialSource,
    Credentials, SecretString, TlsMode,
};
use nnus_nntp::{
    ArticleResult, NntpConn, NntpConnectConfig, NntpError, ServerPool,
};
use nnus_test_support::mock_tls_nntp::{
    MockTlsMode, MockTlsNntpServer, MockTlsState,
};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

#[derive(Debug)]
struct ScriptedAuth {
    sequence: Vec<(String, String)>,
    index: AtomicU64,
    invalidations: AtomicU64,
}

impl ScriptedAuth {
    fn new(sequence: Vec<(&str, &str)>) -> Self {
        Self {
            sequence: sequence
                .into_iter()
                .map(|(u, p)| (u.to_owned(), p.to_owned()))
                .collect(),
            index: AtomicU64::new(0),
            invalidations: AtomicU64::new(0),
        }
    }

    fn calls(&self) -> u64 {
        self.index.load(Ordering::SeqCst)
    }

    fn invalidation_count(&self) -> u64 {
        self.invalidations.load(Ordering::SeqCst)
    }
}

impl CredentialSource for ScriptedAuth {
    fn resolve<'a>(
        &'a self,
        _server: &'a str,
    ) -> AuthFuture<'a, Result<Credentials, AuthError>> {
        let idx = self.index.fetch_add(1, Ordering::SeqCst);
        let pos = (idx as usize).min(self.sequence.len() - 1);
        let (u, p) = self.sequence[pos].clone();
        Box::pin(async move {
            Ok(Credentials::new(u, SecretString::new(p), idx + 1))
        })
    }

    fn invalidate<'a>(
        &'a self,
        _server: &'a str,
        _failed_generation: u64,
    ) -> AuthFuture<'a, ()> {
        self.invalidations.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

fn cfg_for(
    srv: &MockTlsNntpServer,
    tls: TlsMode,
    compress: CompressMode,
    auth_mode: Option<AuthMode>,
) -> NntpConnectConfig {
    NntpConnectConfig {
        server_name: "mock".to_owned(),
        host: "127.0.0.1".to_owned(),
        port: srv.port(),
        tls,
        compress,
        allow_insecure_auth: false,
        auth_mode,
        io_timeout: Duration::from_secs(5),
        custom_roots: Some(vec![srv.cert_der()]),
    }
}

#[tokio::test]
async fn implicit_tls12_proactive_auth_and_deflate_pipeline()
-> TestResult {
    let srv = MockTlsNntpServer::start(MockTlsState {
        tls_mode: MockTlsMode::Implicit,
        tls12_only: true,
        advertise_compress: true,
        expected_auth: Some(("alice".to_owned(), "good".to_owned())),
        require_auth: true,
        hide_groups_until_auth: true,
        ..MockTlsState::default()
    })
    .await?;

    let auth: Arc<dyn CredentialSource> =
        Arc::new(ScriptedAuth::new(vec![("alice", "good")]));
    let mut conn = NntpConn::connect_readonly_configured(
        cfg_for(
            &srv,
            TlsMode::Implicit,
            CompressMode::Auto,
            Some(AuthMode::Proactive),
        ),
        Some(auth),
    )
    .await?;

    assert!(conn.is_tls());
    assert_eq!(
        conn.capabilities().tls_version.as_deref(),
        Some("TLSv1.2")
    );
    assert!(conn.is_compressed());
    assert!(conn.capabilities().authenticated);

    let active = conn.list_active().await?;
    assert_eq!(active.len(), 3);
    let grp = conn.select_group("comp.lang.rust").await?;
    assert_eq!(grp.high, 2);
    let over = conn.fetch_overviews(&[(1, 2)], 4).await?;
    assert_eq!(over.rows.len(), 2);
    assert_eq!(over.rows[0].subject, "Hello TLS");

    let art = conn.article_by_mid("<m1@ex>").await?;
    assert!(matches!(art, ArticleResult::Found { .. }));

    let audit = conn.quit().await?;
    assert!(audit.is_strictly_readonly());
    assert_eq!(audit.counts.get("AUTHINFO USER"), Some(&1));
    assert_eq!(audit.counts.get("AUTHINFO PASS"), Some(&1));
    assert_eq!(audit.counts.get("COMPRESS DEFLATE"), Some(&1));
    let audit_json = serde_json::to_string(&audit)?;
    assert!(!audit_json.contains("alice"));
    assert!(!audit_json.contains("good"));

    // Verify AUTHINFO ran before COMPRESS DEFLATE and OVERVIEW.FMT.
    let cmds = srv.snapshot().received_commands;
    let pass_idx = cmds
        .iter()
        .position(|c| c == "AUTHINFO PASS")
        .ok_or("missing AUTHINFO PASS")?;
    let comp_idx = cmds
        .iter()
        .position(|c| c == "COMPRESS DEFLATE")
        .ok_or("missing COMPRESS DEFLATE")?;
    let fmt_idx = cmds
        .iter()
        .position(|c| c == "LIST OVERVIEW.FMT")
        .ok_or("missing LIST OVERVIEW.FMT")?;
    assert!(pass_idx < comp_idx);
    assert!(comp_idx < fmt_idx);
    Ok(())
}

#[tokio::test]
async fn starttls_upgrade_and_fail_closed_and_injection_guard()
-> TestResult {
    // 1. Happy STARTTLS upgrade + compression.
    let srv = MockTlsNntpServer::start(MockTlsState {
        tls_mode: MockTlsMode::Starttls,
        advertise_starttls: true,
        advertise_compress: true,
        ..MockTlsState::default()
    })
    .await?;
    let mut conn = NntpConn::connect_readonly_configured(
        cfg_for(&srv, TlsMode::Starttls, CompressMode::On, None),
        None,
    )
    .await?;
    assert!(conn.is_tls());
    assert!(conn.is_compressed());
    let active = conn.list_active().await?;
    assert_eq!(active.len(), 3);
    let _ = conn.quit().await?;

    // 2. Fail-closed when STARTTLS is not advertised.
    let no_tls = MockTlsNntpServer::start(MockTlsState {
        tls_mode: MockTlsMode::Starttls,
        advertise_starttls: false,
        ..MockTlsState::default()
    })
    .await?;
    let err = NntpConn::connect_readonly_configured(
        cfg_for(&no_tls, TlsMode::Starttls, CompressMode::Off, None),
        None,
    )
    .await;
    assert!(matches!(err, Err(NntpError::Tls(_))));

    // 3. Reject plaintext bytes injected after 382 STARTTLS response.
    let inj = MockTlsNntpServer::start(MockTlsState {
        tls_mode: MockTlsMode::Starttls,
        advertise_starttls: true,
        inject_after_382: true,
        ..MockTlsState::default()
    })
    .await?;
    let inj_err = NntpConn::connect_readonly_configured(
        cfg_for(&inj, TlsMode::Starttls, CompressMode::Off, None),
        None,
    )
    .await;
    assert!(matches!(inj_err, Err(NntpError::Tls(_))));
    Ok(())
}

#[tokio::test]
async fn auth_481_invalidates_once_and_stops_on_second_failure()
-> TestResult {
    let srv = MockTlsNntpServer::start(MockTlsState {
        tls_mode: MockTlsMode::Implicit,
        expected_auth: Some(("alice".to_owned(), "fresh".to_owned())),
        require_auth: true,
        ..MockTlsState::default()
    })
    .await?;

    // Attempt 1 fails with stale password -> invalidates -> attempt 2
    // succeeds with fresh password.
    let scripted = Arc::new(ScriptedAuth::new(vec![
        ("alice", "stale"),
        ("alice", "fresh"),
    ]));
    let auth: Arc<dyn CredentialSource> = scripted.clone();
    let conn = NntpConn::connect_readonly_configured(
        cfg_for(
            &srv,
            TlsMode::Implicit,
            CompressMode::Auto,
            Some(AuthMode::Proactive),
        ),
        Some(auth),
    )
    .await?;
    assert!(conn.capabilities().authenticated);
    assert_eq!(scripted.calls(), 2);
    assert_eq!(scripted.invalidation_count(), 1);
    let _ = conn.quit().await?;

    // Persistent wrong password stops after 1 retry (2 calls).
    let bad = Arc::new(ScriptedAuth::new(vec![
        ("alice", "wrong1"),
        ("alice", "wrong2"),
    ]));
    let bad_auth: Arc<dyn CredentialSource> = bad.clone();
    let err = NntpConn::connect_readonly_configured(
        cfg_for(
            &srv,
            TlsMode::Implicit,
            CompressMode::Off,
            Some(AuthMode::Proactive),
        ),
        Some(bad_auth),
    )
    .await;
    assert!(matches!(
        err,
        Err(NntpError::Auth(AuthError::AuthenticationFailed(_)))
    ));
    assert_eq!(bad.calls(), 2);
    assert_eq!(bad.invalidation_count(), 1);
    Ok(())
}

#[tokio::test]
async fn on_demand_auth_and_plaintext_auth_guard() -> TestResult {
    // 1. OnDemand auth triggers on 480 for LIST OVERVIEW.FMT.
    let srv = MockTlsNntpServer::start(MockTlsState {
        tls_mode: MockTlsMode::Implicit,
        expected_auth: Some(("alice".to_owned(), "pw".to_owned())),
        require_auth: true,
        advertise_compress: true,
        ..MockTlsState::default()
    })
    .await?;
    let auth: Arc<dyn CredentialSource> =
        Arc::new(ScriptedAuth::new(vec![("alice", "pw")]));
    let mut conn = NntpConn::connect_readonly_configured(
        cfg_for(
            &srv,
            TlsMode::Implicit,
            CompressMode::Auto,
            Some(AuthMode::OnDemand),
        ),
        Some(auth),
    )
    .await?;
    assert!(conn.capabilities().authenticated);
    assert!(conn.is_compressed());
    assert_eq!(conn.list_active().await?.len(), 3);
    let _ = conn.quit().await?;

    // 2. Plaintext AUTHINFO is rejected without allow_insecure_auth.
    let plain = MockTlsNntpServer::start(MockTlsState {
        tls_mode: MockTlsMode::Plain,
        expected_auth: Some(("alice".to_owned(), "pw".to_owned())),
        ..MockTlsState::default()
    })
    .await?;
    let auth2: Arc<dyn CredentialSource> =
        Arc::new(ScriptedAuth::new(vec![("alice", "pw")]));
    let err = NntpConn::connect_readonly_configured(
        cfg_for(
            &plain,
            TlsMode::None,
            CompressMode::Off,
            Some(AuthMode::Proactive),
        ),
        Some(auth2),
    )
    .await;
    assert!(matches!(err, Err(NntpError::InsecureAuthDisallowed)));
    Ok(())
}

#[tokio::test]
async fn server_pool_limits_concurrency_reuses_and_reconnects_idle()
-> TestResult {
    let srv = MockTlsNntpServer::start(MockTlsState {
        tls_mode: MockTlsMode::Implicit,
        advertise_compress: true,
        drop_first_conn_after_ops: Some(1),
        ..MockTlsState::default()
    })
    .await?;

    let pool = ServerPool::new(
        cfg_for(&srv, TlsMode::Implicit, CompressMode::Auto, None),
        None,
        2,
        Duration::from_secs(60),
    );

    // First op opens conn #1; second op reuses conn #1, hits server
    // idle drop, and transparently reconnects as conn #2.
    let first =
        pool.with_retry(|c| Box::pin(c.list_active())).await?;
    assert_eq!(first.len(), 3);
    assert_eq!(pool.idle_count(), 1);
    assert_eq!(srv.snapshot().total_connections, 1);

    let second =
        pool.with_retry(|c| Box::pin(c.list_active())).await?;
    assert_eq!(second.len(), 3);
    assert_eq!(srv.snapshot().total_connections, 2);

    // Third op cleanly reuses healthy conn #2 (no extra connect).
    let third =
        pool.with_retry(|c| Box::pin(c.list_active())).await?;
    assert_eq!(third.len(), 3);
    assert_eq!(srv.snapshot().total_connections, 2);

    // Concurrency semaphore caps peak connections at max_conns = 2.
    let mut handles = Vec::new();
    for _ in 0..4 {
        let p = pool.clone();
        handles.push(tokio::spawn(async move {
            let mut guard = p.acquire().await?;
            tokio::time::sleep(Duration::from_millis(40)).await;
            if let Some(c) = guard.conn_mut() {
                let _ = c.select_group("comp.lang.rust").await?;
            }
            Ok::<(), NntpError>(())
        }));
    }
    for h in handles {
        h.await??;
    }
    assert!(srv.snapshot().peak_connections <= 2);
    Ok(())
}

#[tokio::test]
async fn cli_config_auth_and_server_subcommands_redact_and_browse()
-> TestResult {
    use std::collections::BTreeMap;
    use std::env;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use nnus_test_support::mock_nntp::{
        MockArticle, MockGroup, MockNntpServer, MockNntpState,
    };

    let nnusctl = if let Ok(p) = env::var("NNUSCTL_BIN") {
        PathBuf::from(p)
    } else {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .map(Path::to_path_buf)
            .ok_or("missing workspace root")?;
        root.join("target/debug/nnusctl")
    };
    if !nnusctl.is_file() {
        return Ok(());
    }

    let mut st = MockNntpState::default();
    for (idx, name) in [
        "comp.emacs.devel",
        "comp.lang.rust",
        "comp.lang.c",
        "rec.arts.sf",
    ]
    .iter()
    .enumerate()
    {
        let mut arts = BTreeMap::new();
        arts.insert(
            1,
            MockArticle {
                num: 1,
                subject: format!("Post in {name}"),
                from: "A <a@ex>".to_owned(),
                date: "Fri, 26 Dec 2026 01:00:00 +0000".to_owned(),
                message_id: format!("<cli-{idx}@ex>"),
                references: String::new(),
                bytes: 90,
                lines: 2,
                xref: None,
            },
        );
        st.groups.insert(
            (*name).to_owned(),
            MockGroup {
                low: 1,
                high: 1,
                status: Some("y".to_owned()),
                description: Some(format!("Desc for {name}")),
                articles: arts,
            },
        );
    }
    let srv = MockNntpServer::start(st).await?;
    let (host, port_s) = srv
        .endpoint()
        .rsplit_once(':')
        .map(|(h, p)| (h.to_owned(), p.to_owned()))
        .ok_or("invalid mock endpoint")?;

    let dir = env::temp_dir()
        .join(format!("nnus-cli-srv-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    let db = dir.join("meta.sqlite");
    let cfg_path = dir.join("config.toml");

    let cfg_text = format!(
        concat!(
            "[servers.mock-plain]\n",
            "kind = \"nntp\"\n",
            "host = \"{host}\"\n",
            "port = {port}\n",
            "tls = \"none\"\n",
            "compress = \"off\"\n",
            "read_only = true\n",
            "max_conns = 2\n",
            "overview_depth = 50\n\n",
            "[servers.secret-check]\n",
            "kind = \"nntp\"\n",
            "host = \"news.example.invalid\"\n",
            "port = 563\n",
            "tls = \"implicit\"\n",
            "read_only = true\n",
            "[servers.secret-check.auth]\n",
            "provider = \"command\"\n",
            "argv = [\"printf\", ",
            "'SUPER-SECRET-PASS\\nuser: personal-acct-42\\n']\n",
            "format = \"pass-kv\"\n"
        ),
        host = host,
        port = port_s
    );
    fs::write(&cfg_path, cfg_text)?;

    // 1. config check: valid, zero password or username leakage.
    let cfg_out = tokio::task::spawn_blocking({
        let bin = nnusctl.clone();
        let cfg_p = cfg_path.clone();
        move || {
            Command::new(&bin)
                .args(["config", "check", "--config"])
                .arg(&cfg_p)
                .arg("--json")
                .output()
        }
    })
    .await??;
    assert!(
        cfg_out.status.success(),
        "config check stderr: {}",
        String::from_utf8_lossy(&cfg_out.stderr)
    );
    let cfg_stdout = String::from_utf8(cfg_out.stdout)?;
    assert!(!cfg_stdout.contains("SUPER-SECRET-PASS"));
    assert!(!cfg_stdout.contains("personal-acct-42"));
    let cfg_val: serde_json::Value =
        serde_json::from_str(&cfg_stdout)?;
    assert_eq!(cfg_val["ok"], true);
    assert_eq!(cfg_val["servers"].as_array().map(Vec::len), Some(2));

    // 2. auth check: resolves command provider, masks username,
    //    never prints secret or personal account name.
    let auth_out = tokio::task::spawn_blocking({
        let bin = nnusctl.clone();
        let cfg_p = cfg_path.clone();
        move || {
            Command::new(&bin)
                .args(["auth", "check", "--config"])
                .arg(&cfg_p)
                .arg("--json")
                .output()
        }
    })
    .await??;
    assert!(
        auth_out.status.success(),
        "auth check stderr: {}",
        String::from_utf8_lossy(&auth_out.stderr)
    );
    let auth_stdout = String::from_utf8(auth_out.stdout)?;
    let auth_stderr = String::from_utf8(auth_out.stderr)?;
    assert!(!auth_stdout.contains("SUPER-SECRET-PASS"));
    assert!(!auth_stdout.contains("personal-acct-42"));
    assert!(!auth_stderr.contains("SUPER-SECRET-PASS"));
    assert!(!auth_stderr.contains("personal-acct-42"));
    let auth_val: serde_json::Value =
        serde_json::from_str(&auth_stdout)?;
    assert_eq!(auth_val["ok"], true);
    assert_eq!(auth_val["checks"][0]["username_resolved"], true);
    assert_eq!(auth_val["checks"][0]["username_mask"], "<redacted>");

    // 3. server test via --server mock-plain.
    let test_out = tokio::task::spawn_blocking({
        let bin = nnusctl.clone();
        let cfg_p = cfg_path.clone();
        let db_p = db.clone();
        move || {
            Command::new(&bin)
                .args(["server", "test", "--server", "mock-plain"])
                .args(["--config"])
                .arg(&cfg_p)
                .args(["--db"])
                .arg(&db_p)
                .arg("--json")
                .output()
        }
    })
    .await??;
    assert!(test_out.status.success());
    let test_val: serde_json::Value =
        serde_json::from_slice(&test_out.stdout)?;
    assert_eq!(test_val["server"], "mock-plain");
    assert_eq!(test_val["strictly_readonly"], true);

    // 4. server browse --refresh discovers all 4 groups at level 8
    //    and paginates pattern matches cleanly.
    let browse_out = tokio::task::spawn_blocking({
        let bin = nnusctl.clone();
        let cfg_p = cfg_path.clone();
        let db_p = db.clone();
        move || {
            Command::new(&bin)
                .args([
                    "server",
                    "browse",
                    "--server",
                    "mock-plain",
                    "--refresh",
                    "--pattern",
                    "comp.*",
                    "--offset",
                    "1",
                    "--limit",
                    "2",
                    "--config",
                ])
                .arg(&cfg_p)
                .args(["--db"])
                .arg(&db_p)
                .arg("--json")
                .output()
        }
    })
    .await??;
    assert!(browse_out.status.success());
    let browse_val: serde_json::Value =
        serde_json::from_slice(&browse_out.stdout)?;
    assert_eq!(browse_val["refreshed"], true);
    assert_eq!(browse_val["discover"]["groups_discovered"], 4);
    assert_eq!(browse_val["page"]["total"], 3);
    assert_eq!(
        browse_val["page"]["rows"].as_array().map(Vec::len),
        Some(2)
    );
    assert_eq!(browse_val["page"]["rows"][0]["level"], 8);

    // 5. server list merges config + DB group counts.
    let list_out = tokio::task::spawn_blocking({
        let bin = nnusctl.clone();
        let cfg_p = cfg_path.clone();
        let db_p = db.clone();
        move || {
            Command::new(&bin)
                .args(["server", "list", "--config"])
                .arg(&cfg_p)
                .args(["--db"])
                .arg(&db_p)
                .arg("--json")
                .output()
        }
    })
    .await??;
    assert!(list_out.status.success());
    let list_val: serde_json::Value =
        serde_json::from_slice(&list_out.stdout)?;
    let servers = list_val["servers"]
        .as_array()
        .ok_or("missing servers array")?;
    let plain_srv = servers
        .iter()
        .find(|s| s["name"] == "mock-plain")
        .ok_or("missing mock-plain")?;
    assert_eq!(plain_srv["group_count"], 4);
    assert_eq!(plain_srv["subscribed_count"], 0);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pool_cancellation_discards_dirty_socket_without_desync()
-> Result<(), Box<dyn std::error::Error>> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let conn_seq = Arc::new(AtomicUsize::new(0));
    let conn_seq_srv = Arc::clone(&conn_seq);

    let srv_handle = tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let seq = conn_seq_srv.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let (rd, mut wr) = socket.into_split();
                let mut reader = BufReader::new(rd);
                let _ =
                    wr.write_all(b"200 cancel-mock ready\r\n").await;
                let mut line = String::new();
                loop {
                    line.clear();
                    let Ok(n) = reader.read_line(&mut line).await
                    else {
                        break;
                    };
                    if n == 0 {
                        break;
                    }
                    let cmd = line.trim().to_ascii_uppercase();
                    if cmd.starts_with("MODE READER") {
                        let _ = wr.write_all(b"200 ok\r\n").await;
                    } else if cmd.starts_with("CAPABILITIES") {
                        let _ = wr
                            .write_all(
                                concat!(
                                    "101 caps\r\nVERSION 2\r\n",
                                    "READER\r\nOVER\r\n",
                                    "LIST ACTIVE OVERVIEW.FMT\r\n",
                                    ".\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if cmd.starts_with("LIST OVERVIEW.FMT") {
                        let _ = wr
                            .write_all(
                                concat!(
                                    "215 fmt\r\nSubject:\r\n",
                                    "From:\r\nDate:\r\n",
                                    "Message-ID:\r\nReferences:\r\n",
                                    ":bytes\r\n:lines\r\n.\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if cmd.starts_with("LIST ACTIVE") {
                        if seq == 0 {
                            // Send partial multiline then stall so
                            // caller cancels mid-response.
                            let _ = wr
                                .write_all(
                                    concat!(
                                        "215 active\r\n",
                                        "comp.stale.one 10 1 y\r\n"
                                    )
                                    .as_bytes(),
                                )
                                .await;
                            tokio::time::sleep(Duration::from_secs(
                                5,
                            ))
                            .await;
                            break;
                        }
                        let _ = wr
                            .write_all(
                                concat!(
                                    "215 active\r\n",
                                    "comp.fresh.ok 20 1 y\r\n",
                                    ".\r\n"
                                )
                                .as_bytes(),
                            )
                            .await;
                    } else if cmd.starts_with("QUIT") {
                        let _ = wr.write_all(b"205 bye\r\n").await;
                        break;
                    }
                }
            });
        }
    });

    let cfg = NntpConnectConfig::plain_endpoint(
        &addr.to_string(),
        Duration::from_secs(5),
    )?;
    let pool = ServerPool::new(cfg, None, 1, Duration::from_secs(60));

    // 1. Cancel mid-LIST ACTIVE after partial response bytes arrive.
    let timed_out = tokio::time::timeout(
        Duration::from_millis(120),
        pool.with_retry(|c| {
            Box::pin(async move { c.list_active().await })
        }),
    )
    .await;
    assert!(timed_out.is_err(), "expected mid-response cancellation");

    // 2. Cancelled socket is dropped, never returned to idle.
    assert_eq!(pool.idle_count(), 0);
    assert_eq!(pool.in_use_count(), 0);

    // 3. Subsequent request opens a fresh socket with zero desync.
    let groups = pool
        .with_retry(|c| {
            Box::pin(async move { c.list_active().await })
        })
        .await?;
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "comp.fresh.ok");
    assert_eq!(conn_seq.load(Ordering::SeqCst), 2);
    assert_eq!(pool.idle_count(), 1);

    srv_handle.abort();
    Ok(())
}
