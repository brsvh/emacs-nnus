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

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

use super::*;

async fn handshake_ok(
    sock: &mut tokio::net::TcpStream,
) -> Result<(), std::io::Error> {
    sock.write_all(b"200 mock ready\r\n").await?;
    let mut reader = BufReader::new(sock);
    let mut line = String::new();
    for _ in 0..3 {
        line.clear();
        let _ = reader.read_line(&mut line).await?;
        let up = line.trim().to_ascii_uppercase();
        if up == "MODE READER" {
            reader.get_mut().write_all(b"200 reader ok\r\n").await?;
        } else if up == "CAPABILITIES" {
            reader
                .get_mut()
                .write_all(
                    concat!(
                        "101 caps\r\nVERSION 2\r\n",
                        "OVER\r\nHDR\r\n.\r\n"
                    )
                    .as_bytes(),
                )
                .await?;
        } else if up == "LIST OVERVIEW.FMT" {
            reader
                .get_mut()
                .write_all(b"215 fmt\r\nSubject:\r\n.\r\n")
                .await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn stalled_server_times_out_and_poisons_conn()
-> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let addr = listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .to_string();

    let srv = tokio::spawn(async move {
        let Ok((_sock, _)) = listener.accept().await else {
            return;
        };
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let err = NntpConn::connect_readonly_with_timeout(
        addr,
        Duration::from_millis(80),
    )
    .await;
    assert!(matches!(err, Err(NntpError::Timeout)));
    srv.abort();
    Ok(())
}

#[tokio::test]
async fn oversized_status_line_rejected_without_oom()
-> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let addr = listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .to_string();

    let srv = tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        let mut junk = vec![b'A'; MAX_STATUS_LINE_BYTES + 256];
        junk.extend_from_slice(b"\r\n");
        let _ = sock.write_all(&junk).await;
    });

    let err = NntpConn::connect_readonly_with_timeout(
        addr,
        Duration::from_secs(2),
    )
    .await;
    assert!(matches!(
        err,
        Err(NntpError::ResponseTooLarge {
            limit: MAX_STATUS_LINE_BYTES
        })
    ));
    let _ = srv.await;
    Ok(())
}

#[tokio::test]
async fn pipeline_430_and_unexpected_error_poisons_stream()
-> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let addr = listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .to_string();

    let srv = tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        if handshake_ok(&mut sock).await.is_err() {
            return;
        }
        let mut reader = BufReader::new(&mut sock);
        let mut line = String::new();
        // 1. HDR returns 430 -> accepted as empty.
        line.clear();
        let _ = reader.read_line(&mut line).await;
        let _ = reader
            .get_mut()
            .write_all(b"430 no such article\r\n")
            .await;
        // 2. Two pipelined ARTICLE <mid>: first 420, second 220.
        line.clear();
        let _ = reader.read_line(&mut line).await;
        line.clear();
        let _ = reader.read_line(&mut line).await;
        let _ = reader
            .get_mut()
            .write_all(
                concat!(
                    "420 no current article\r\n",
                    "220 0 <ok@ex>\r\nFrom: a@b\r\n\r\n",
                    "hi\r\n.\r\n"
                )
                .as_bytes(),
            )
            .await;
        // 3. Two pipelined ARTICLE <mid>: first 503 error ->
        //    poisons connection before reading second reply.
        line.clear();
        let _ = reader.read_line(&mut line).await;
        line.clear();
        let _ = reader.read_line(&mut line).await;
        let _ = reader
            .get_mut()
            .write_all(b"503 server fault\r\n430 leftover\r\n")
            .await;
    });

    let mut conn = NntpConn::connect_readonly_with_timeout(
        addr,
        Duration::from_secs(2),
    )
    .await
    .map_err(|e| e.to_string())?;

    // Whitespace injection in group/field must fail locally.
    assert!(matches!(
        conn.select_group("comp.lang POST").await,
        Err(NntpError::MalformedCommand)
    ));
    assert!(matches!(
        conn.hdr_field_pipelined("Subject POST", &[(1, 1)], 1).await,
        Err(NntpError::MalformedCommand)
    ));

    let (hdrs, _) = conn
        .hdr_field_pipelined("Message-ID", &[(1, 5)], 4)
        .await
        .map_err(|e| e.to_string())?;
    assert!(hdrs.is_empty());

    let arts = conn
        .article_by_mid_pipelined(
            &["<miss@ex>".to_owned(), "<ok@ex>".to_owned()],
            4,
        )
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(arts.len(), 2);
    assert!(matches!(
        arts[0].1,
        ArticleResult::NotFound { code: 420, .. }
    ));
    assert!(matches!(arts[1].1, ArticleResult::Found { .. }));

    let fail = conn
        .article_by_mid_pipelined(
            &["<bad1@ex>".to_owned(), "<bad2@ex>".to_owned()],
            4,
        )
        .await;
    assert!(matches!(
        fail,
        Err(NntpError::Protocol { code: 503, .. })
    ));
    assert!(conn.is_poisoned());

    let reuse = conn.select_group("comp.lang.rust").await;
    assert!(matches!(reuse, Err(NntpError::ConnectionPoisoned)));
    let _ = conn.quit().await;
    let _ = srv.await;
    Ok(())
}

#[tokio::test]
async fn list_newsgroups_parses_descriptions_and_rejects_bad_arg()
-> Result<(), String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let addr = listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .to_string();

    let srv = tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        if handshake_ok(&mut sock).await.is_err() {
            return;
        }
        let mut reader = BufReader::new(&mut sock);
        let mut line = String::new();
        // 1. LIST NEWSGROUPS
        line.clear();
        let _ = reader.read_line(&mut line).await;
        assert_eq!(line.trim(), "LIST NEWSGROUPS");
        let _ = reader
            .get_mut()
            .write_all(
                concat!(
                    "215 Descriptions follow\r\n",
                    "comp.lang.rust\tRust language\r\n",
                    "gnu.emacs.help   GNU Emacs help  \r\n",
                    "empty.desc\r\n",
                    ".\r\n"
                )
                .as_bytes(),
            )
            .await;
        // 2. LIST NEWSGROUPS comp.*
        line.clear();
        let _ = reader.read_line(&mut line).await;
        assert_eq!(line.trim(), "LIST NEWSGROUPS comp.*");
        let _ = reader
            .get_mut()
            .write_all(
                concat!(
                    "215 Descriptions follow\r\n",
                    "comp.lang.rust Rust language discussion\r\n",
                    ".\r\n"
                )
                .as_bytes(),
            )
            .await;
        // 3. QUIT
        line.clear();
        let _ = reader.read_line(&mut line).await;
        let _ = reader.get_mut().write_all(b"205 bye\r\n").await;
    });

    let mut conn = NntpConn::connect_readonly_with_timeout(
        addr,
        Duration::from_secs(2),
    )
    .await
    .map_err(|e| e.to_string())?;

    // Whitespace in wildmat must be rejected locally.
    assert!(matches!(
        conn.list_newsgroups(Some("comp.* POST")).await,
        Err(NntpError::MalformedCommand)
    ));

    let all = conn
        .list_newsgroups(None)
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].name, "comp.lang.rust");
    assert_eq!(all[0].description, "Rust language");
    assert_eq!(all[1].name, "gnu.emacs.help");
    assert_eq!(all[1].description, "GNU Emacs help");
    assert_eq!(all[2].name, "empty.desc");
    assert_eq!(all[2].description, "");

    let filtered = conn
        .list_newsgroups(Some("comp.*"))
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].name, "comp.lang.rust");

    let audit = conn.quit().await.map_err(|e| e.to_string())?;
    assert!(audit.is_strictly_readonly());
    assert_eq!(audit.counts.get("LIST NEWSGROUPS"), Some(&2));
    let _ = srv.await;
    Ok(())
}

#[tokio::test]
async fn article_by_mid_retries_once_after_on_demand_480()
-> Result<(), String> {
    use nnus_core::{AuthFuture, AuthMode, CredentialSource};
    use nnus_core::{Credentials, SecretString};

    #[derive(Debug)]
    struct StaticCreds;
    impl CredentialSource for StaticCreds {
        fn resolve<'a>(
            &'a self,
            _server: &'a str,
        ) -> AuthFuture<'a, Result<Credentials, nnus_core::AuthError>>
        {
            Box::pin(async {
                Ok(Credentials::new(
                    "reader".to_owned(),
                    SecretString::new("s3cr3t".to_owned()),
                    1,
                ))
            })
        }

        fn invalidate<'a>(
            &'a self,
            _server: &'a str,
            _failed_generation: u64,
        ) -> AuthFuture<'a, ()> {
            Box::pin(async {})
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .map_err(|e| e.to_string())?;
    let local_addr =
        listener.local_addr().map_err(|e| e.to_string())?;

    let srv = tokio::spawn(async move {
        let Ok((mut sock, _)) = listener.accept().await else {
            return;
        };
        if handshake_ok(&mut sock).await.is_err() {
            return;
        }
        let mut reader = BufReader::new(&mut sock);
        let mut line = String::new();
        // 1. First ARTICLE triggers 480 auth required.
        line.clear();
        let _ = reader.read_line(&mut line).await;
        assert_eq!(line.trim(), "ARTICLE <need-auth@ex>");
        let _ = reader
            .get_mut()
            .write_all(b"480 Authentication required\r\n")
            .await;
        // 2. AUTHINFO USER / PASS.
        line.clear();
        let _ = reader.read_line(&mut line).await;
        assert_eq!(line.trim(), "AUTHINFO USER reader");
        let _ = reader
            .get_mut()
            .write_all(b"381 Password required\r\n")
            .await;
        line.clear();
        let _ = reader.read_line(&mut line).await;
        assert_eq!(line.trim(), "AUTHINFO PASS s3cr3t");
        let _ = reader
            .get_mut()
            .write_all(b"281 Authentication accepted\r\n")
            .await;
        // 3. Post-auth CAPABILITIES refresh.
        line.clear();
        let _ = reader.read_line(&mut line).await;
        assert_eq!(line.trim(), "CAPABILITIES");
        let _ = reader
            .get_mut()
            .write_all(
                concat!(
                    "101 caps\r\nVERSION 2\r\n",
                    "OVER\r\nHDR\r\n.\r\n"
                )
                .as_bytes(),
            )
            .await;
        // 4. Retried ARTICLE succeeds with 220.
        line.clear();
        let _ = reader.read_line(&mut line).await;
        assert_eq!(line.trim(), "ARTICLE <need-auth@ex>");
        let _ = reader
            .get_mut()
            .write_all(
                concat!(
                    "220 0 <need-auth@ex>\r\n",
                    "From: a@b\r\nSubject: ok\r\n\r\n",
                    "authed body\r\n.\r\n"
                )
                .as_bytes(),
            )
            .await;
        // 5. QUIT.
        line.clear();
        let _ = reader.read_line(&mut line).await;
        let _ = reader.get_mut().write_all(b"205 bye\r\n").await;
    });

    let cfg = NntpConnectConfig {
        server_name: "auth480".to_owned(),
        host: "127.0.0.1".to_owned(),
        port: local_addr.port(),
        tls: nnus_core::TlsMode::None,
        compress: nnus_core::CompressMode::Off,
        allow_insecure_auth: true,
        auth_mode: Some(AuthMode::OnDemand),
        io_timeout: Duration::from_secs(2),
        custom_roots: None,
    };
    let auth: Arc<dyn CredentialSource> = Arc::new(StaticCreds);
    let mut conn =
        NntpConn::connect_readonly_configured(cfg, Some(auth))
            .await
            .map_err(|e| e.to_string())?;
    let res = conn
        .article_by_mid("<need-auth@ex>")
        .await
        .map_err(|e| e.to_string())?;
    match res {
        ArticleResult::Found { raw, .. } => {
            assert!(
                String::from_utf8_lossy(&raw).contains("authed body")
            );
        }
        ArticleResult::NotFound { .. } => {
            return Err("expected Found after 480 retry".to_owned());
        }
    }
    let audit = conn.quit().await.map_err(|e| e.to_string())?;
    assert!(audit.is_strictly_readonly());
    assert_eq!(audit.counts.get("ARTICLE"), Some(&2));
    assert_eq!(audit.counts.get("AUTHINFO USER"), Some(&1));
    assert_eq!(audit.counts.get("AUTHINFO PASS"), Some(&1));
    let _ = srv.await;
    Ok(())
}
