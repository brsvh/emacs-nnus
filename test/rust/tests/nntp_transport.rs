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
use nnus_testkit::mock_tls_nntp::{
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
        pool.with_retry(async |c| c.list_active().await).await?;
    assert_eq!(first.len(), 3);
    assert_eq!(pool.idle_count(), 1);
    assert_eq!(srv.snapshot().total_connections, 1);

    let second =
        pool.with_retry(async |c| c.list_active().await).await?;
    assert_eq!(second.len(), 3);
    assert_eq!(srv.snapshot().total_connections, 2);

    // Third op cleanly reuses healthy conn #2 (no extra connect).
    let third =
        pool.with_retry(async |c| c.list_active().await).await?;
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
