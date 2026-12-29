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

//! IMAP connection handshake: TCP/TLS, fail-closed `STARTTLS`,
//! `AUTHENTICATE PLAIN`/`LOGIN` with 1-shot credential invalidation,
//! post-auth RFC 4978 `COMPRESS=DEFLATE`, and `ENABLE`.

use std::marker::PhantomData;
use std::sync::Arc;

use nnus_core::{
    AuthError, AuthMode, CompressMode, CredentialSource, Credentials,
    TlsMode,
};
use tokio::net::TcpStream;
use tracing::{debug, warn};
use zeroize::Zeroizing;

use super::stream::{BaseStream, DeflateCodec};
use super::{ImapConn, READ_CHUNK_BYTES};
use crate::codec::base64::encode_std_zeroizing;
use crate::codec::parse::{
    maybe_extract_capabilities, parse_tagged_reply,
};
use crate::codec::utf7::format_quoted_arg;
use crate::tls::{build_tls_connector, server_name_for_host};
use crate::{
    ImapCapabilities, ImapConnectConfig, ImapError, Mode, ReadOnly,
    ReadWrite, VerbAudit,
};

impl ImapConn<ReadOnly> {
    /// Open and negotiate a strictly read-only IMAP connection
    /// according to `cfg` and optional pluggable `auth` provider.
    ///
    /// Handshake sequence:
    /// 1. TCP connect (plus immediate TLS for [`TlsMode::Implicit`]);
    /// 2. Greeting (`* OK` or `* PREAUTH`) + `CAPABILITY`;
    /// 3. Optional fail-closed `STARTTLS` + anti-injection trailing
    ///    byte check + post-TLS `CAPABILITY`;
    /// 4. Optional `AUTHENTICATE PLAIN` / `LOGIN` (TLS-gated unless
    ///    `allow_insecure_auth`, 1-shot cache invalidation on `NO`) +
    ///    post-auth `CAPABILITY`;
    /// 5. Optional post-auth RFC 4978 `COMPRESS DEFLATE`;
    /// 6. Optional `ENABLE QRESYNC` / `ENABLE CONDSTORE`.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future aborts the handshake and
    /// immediately closes the in-progress TCP/TLS socket.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on connect, TLS, authentication,
    /// compression, timeout, or protocol failure.
    pub async fn connect_readonly_configured(
        cfg: ImapConnectConfig,
        auth: Option<Arc<dyn CredentialSource>>,
    ) -> Result<Self, ImapError> {
        Self::connect_mode_configured(cfg, auth).await
    }
}

impl ImapConn<ReadWrite> {
    /// Open and negotiate a writable IMAP connection supporting
    /// `SELECT`, `UID STORE`, `UID COPY`, `UID MOVE`, `EXPUNGE`,
    /// `APPEND`, `CREATE`, `RENAME`, and `DELETE`.
    ///
    /// Uses the same TLS, fail-closed `STARTTLS`, credential,
    /// `COMPRESS=DEFLATE`, and `ENABLE QRESYNC`/`CONDSTORE`
    /// negotiation sequence as
    /// [`ImapConn::connect_readonly_configured`].
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future aborts the handshake and
    /// immediately closes the in-progress TCP/TLS socket.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on connect, TLS, authentication,
    /// compression, timeout, or protocol failure.
    pub async fn connect_readwrite_configured(
        cfg: ImapConnectConfig,
        auth: Option<Arc<dyn CredentialSource>>,
    ) -> Result<Self, ImapError> {
        Self::connect_mode_configured(cfg, auth).await
    }
}

impl<M: Mode> ImapConn<M> {
    async fn connect_mode_configured(
        cfg: ImapConnectConfig,
        auth: Option<Arc<dyn CredentialSource>>,
    ) -> Result<Self, ImapError> {
        let endpoint = cfg.endpoint();
        let tcp = tokio::time::timeout(
            cfg.io_timeout,
            TcpStream::connect(&endpoint),
        )
        .await
        .map_err(|_| ImapError::Timeout)??;
        let _ = tcp.set_nodelay(true);

        let stream = match cfg.tls {
            TlsMode::Implicit => {
                let connector =
                    build_tls_connector(cfg.custom_roots.as_deref())?;
                let server_name = server_name_for_host(&cfg.host)?;
                let tls = tokio::time::timeout(
                    cfg.io_timeout,
                    connector.connect(server_name, tcp),
                )
                .await
                .map_err(|_| ImapError::Timeout)?
                .map_err(|e| ImapError::Tls(e.to_string()))?;
                BaseStream::Tls(Box::new(tls))
            }
            TlsMode::Starttls | TlsMode::None => {
                BaseStream::Plain(tcp)
            }
            _ => {
                return Err(ImapError::Tls(
                    "unsupported TLS mode".to_owned(),
                ));
            }
        };

        let mut conn = Self {
            stream,
            deflate: None,
            buf: Vec::with_capacity(64 * 1024),
            pos: 0,
            read_scratch: vec![0u8; READ_CHUNK_BYTES],
            tag_seq: 0,
            io_timeout: cfg.io_timeout,
            endpoint,
            caps: ImapCapabilities::default(),
            utf8_enabled: false,
            authenticated: false,
            audit: VerbAudit::default(),
            poisoned: false,
            in_flight: false,
            _mode: PhantomData,
        };

        // 1. Read server greeting (`* OK` or `* PREAUTH`).
        let greeting = conn.read_response_line().await?;
        let gtext = greeting.lossy_text();
        let gtrim = gtext.trim();
        let preauth = gtrim
            .get(..10)
            .is_some_and(|p| p.eq_ignore_ascii_case("* PREAUTH "));
        let ok_greet = gtrim
            .get(..5)
            .is_some_and(|p| p.eq_ignore_ascii_case("* OK "));
        if !preauth && !ok_greet {
            conn.poisoned = true;
            return Err(ImapError::Protocol {
                status: "GREETING".to_owned(),
                text: gtrim.to_owned(),
            });
        }
        if preauth {
            conn.authenticated = true;
        }
        let had_caps =
            maybe_extract_capabilities(&greeting, &mut conn.caps);
        if !had_caps {
            conn.refresh_capabilities().await?;
        }

        // 2. Mandatory fail-closed STARTTLS when configured.
        if cfg.tls == TlsMode::Starttls {
            conn.negotiate_starttls(&cfg).await?;
        }

        // 3. Authenticate if not already PREAUTH and credentials are
        //    configured (proactive or on-demand fallback).
        if !conn.authenticated
            && let Some(src) = auth
            && matches!(
                cfg.auth_mode,
                AuthMode::Proactive | AuthMode::OnDemand
            )
        {
            conn.authenticate_with_retry(&cfg, &src).await?;
        }

        // 4. Negotiate RFC 4978 COMPRESS=DEFLATE strictly after
        //    authentication to avoid CRIME/BREACH leaks.
        conn.negotiate_compression(cfg.compress).await?;

        // 5. Enable RFC 7162 QRESYNC / CONDSTORE when advertised.
        if conn.authenticated && conn.caps.enable {
            if conn.caps.qresync {
                if let Err(err) =
                    conn.enable_extensions(&["QRESYNC"]).await
                {
                    debug!(
                        endpoint = %conn.endpoint,
                        error = %err,
                        "ENABLE QRESYNC declined; continuing"
                    );
                }
            } else if conn.caps.condstore
                && let Err(err) =
                    conn.enable_extensions(&["CONDSTORE"]).await
            {
                debug!(
                    endpoint = %conn.endpoint,
                    error = %err,
                    "ENABLE CONDSTORE declined; continuing"
                );
            }
        }

        Ok(conn)
    }

    async fn negotiate_starttls(
        &mut self,
        cfg: &ImapConnectConfig,
    ) -> Result<(), ImapError> {
        if !self.caps.starttls {
            self.poisoned = true;
            return Err(ImapError::Tls(
                "server did not advertise STARTTLS".to_owned(),
            ));
        }
        self.audit_and_check_verb("STARTTLS", None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(format!("{tag} STARTTLS\r\n").as_bytes())
            .await?;
        loop {
            let line = self.read_response_line().await?;
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status != "OK" {
                    self.poisoned = true;
                    return Err(ImapError::Tls(format!(
                        "STARTTLS rejected: {}",
                        reply.text
                    )));
                }
                break;
            }
        }

        // Anti-STARTTLS plaintext injection guard: reject any
        // buffered plaintext bytes arriving before the TLS handshake.
        if self.pos < self.buf.len() {
            self.poisoned = true;
            return Err(ImapError::Tls(
                "unexpected plaintext bytes buffered after STARTTLS"
                    .to_owned(),
            ));
        }

        let prev = std::mem::replace(
            &mut self.stream,
            BaseStream::Upgrading,
        );
        let tcp = match prev {
            BaseStream::Plain(tcp) => tcp,
            _ => {
                self.poisoned = true;
                return Err(ImapError::Tls(
                    "STARTTLS requires plain TCP stream".to_owned(),
                ));
            }
        };
        let connector =
            build_tls_connector(cfg.custom_roots.as_deref())?;
        let server_name = server_name_for_host(&cfg.host)?;
        let tls = tokio::time::timeout(
            self.io_timeout,
            connector.connect(server_name, tcp),
        )
        .await
        .map_err(|_| {
            self.poisoned = true;
            ImapError::Timeout
        })?
        .map_err(|e| {
            self.poisoned = true;
            ImapError::Tls(e.to_string())
        })?;
        self.stream = BaseStream::Tls(Box::new(tls));

        // RFC 3501 §6.2.1: discard pre-TLS capabilities and re-query.
        self.caps = ImapCapabilities::default();
        self.refresh_capabilities().await?;
        Ok(())
    }

    async fn authenticate_with_retry(
        &mut self,
        cfg: &ImapConnectConfig,
        src: &Arc<dyn CredentialSource>,
    ) -> Result<(), ImapError> {
        if !self.stream.is_tls() && !cfg.allow_insecure_auth {
            self.poisoned = true;
            return Err(ImapError::Auth(AuthError::InsecureSource(
                "refusing IMAP authentication without TLS".to_owned(),
            )));
        }

        for attempt in 0..2 {
            let creds = src.resolve(&cfg.server_name).await?;
            let generation = creds.generation();
            match self.try_authenticate(&creds).await {
                Ok(updated_caps) => {
                    self.authenticated = true;
                    if !updated_caps {
                        self.refresh_capabilities().await?;
                    }
                    return Ok(());
                }
                Err(ImapError::Auth(_)) if attempt == 0 => {
                    warn!(
                        server = %cfg.server_name,
                        concat!(
                            "IMAP authentication rejected; ",
                            "invalidating cached credentials ",
                            "and retrying once"
                        )
                    );
                    src.invalidate(&cfg.server_name, generation)
                        .await;
                }
                Err(err) => {
                    self.poisoned = true;
                    return Err(err);
                }
            }
        }
        Err(ImapError::Auth(AuthError::AuthenticationFailed(
            cfg.server_name.clone(),
        )))
    }

    async fn try_authenticate(
        &mut self,
        creds: &Credentials,
    ) -> Result<bool, ImapError> {
        if self.caps.auth_plain {
            return self.authenticate_plain(creds).await;
        }
        if self.caps.logindisabled {
            return Err(ImapError::Auth(AuthError::ProviderFailed(
                "server advertises LOGINDISABLED without AUTH=PLAIN"
                    .to_owned(),
            )));
        }
        self.authenticate_login(creds).await
    }

    async fn authenticate_plain(
        &mut self,
        creds: &Credentials,
    ) -> Result<bool, ImapError> {
        self.audit_and_check_verb("AUTHENTICATE", None)?;
        let mut raw_sasl = Zeroizing::new(Vec::with_capacity(
            creds.username().len()
                + creds.password().expose().len()
                + 2,
        ));
        raw_sasl.push(0);
        raw_sasl.extend_from_slice(creds.username().as_bytes());
        raw_sasl.push(0);
        raw_sasl
            .extend_from_slice(creds.password().expose().as_bytes());
        let b64 = encode_std_zeroizing(&raw_sasl);
        drop(raw_sasl);

        let tag = self.next_tag();
        self.in_flight = true;

        if self.caps.sasl_ir {
            let mut cmd = Zeroizing::new(Vec::with_capacity(
                tag.len() + b64.len() + 24,
            ));
            cmd.extend_from_slice(tag.as_bytes());
            cmd.extend_from_slice(b" AUTHENTICATE PLAIN ");
            cmd.extend_from_slice(b64.as_bytes());
            cmd.extend_from_slice(b"\r\n");
            self.write_wire(&cmd).await?;
        } else {
            self.write_wire(
                format!("{tag} AUTHENTICATE PLAIN\r\n").as_bytes(),
            )
            .await?;
            loop {
                let line = self.read_response_line().await?;
                let txt = line.lossy_text();
                if txt.starts_with('+') {
                    break;
                }
                if let Some(reply) = parse_tagged_reply(&line, &tag) {
                    self.in_flight = false;
                    return Err(ImapError::Auth(
                        AuthError::AuthenticationFailed(reply.text),
                    ));
                }
            }
            let mut resp =
                Zeroizing::new(Vec::with_capacity(b64.len() + 2));
            resp.extend_from_slice(b64.as_bytes());
            resp.extend_from_slice(b"\r\n");
            self.write_wire(&resp).await?;
        }

        let mut updated_caps = false;
        loop {
            let line = self.read_response_line().await?;
            if maybe_extract_capabilities(&line, &mut self.caps) {
                updated_caps = true;
            }
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status == "OK" {
                    return Ok(updated_caps);
                }
                return Err(ImapError::Auth(
                    AuthError::AuthenticationFailed(reply.text),
                ));
            }
        }
    }

    async fn authenticate_login(
        &mut self,
        creds: &Credentials,
    ) -> Result<bool, ImapError> {
        self.audit_and_check_verb("LOGIN", None)?;
        let user_q = format_quoted_arg(creds.username())?;
        let pass_q = Zeroizing::new(format_quoted_arg(
            creds.password().expose(),
        )?);
        let tag = self.next_tag();
        let mut cmd = Zeroizing::new(Vec::with_capacity(
            tag.len() + user_q.len() + pass_q.len() + 12,
        ));
        cmd.extend_from_slice(tag.as_bytes());
        cmd.extend_from_slice(b" LOGIN ");
        cmd.extend_from_slice(user_q.as_bytes());
        cmd.push(b' ');
        cmd.extend_from_slice(pass_q.as_bytes());
        cmd.extend_from_slice(b"\r\n");

        self.in_flight = true;
        self.write_wire(&cmd).await?;
        drop(cmd);

        let mut updated_caps = false;
        loop {
            let line = self.read_response_line().await?;
            if maybe_extract_capabilities(&line, &mut self.caps) {
                updated_caps = true;
            }
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status == "OK" {
                    return Ok(updated_caps);
                }
                return Err(ImapError::Auth(
                    AuthError::AuthenticationFailed(reply.text),
                ));
            }
        }
    }

    async fn negotiate_compression(
        &mut self,
        mode: CompressMode,
    ) -> Result<(), ImapError> {
        if mode == CompressMode::Off {
            return Ok(());
        }
        if !self.caps.compress_deflate {
            if mode == CompressMode::On {
                self.poisoned = true;
                return Err(ImapError::Compression(
                    "server does not advertise COMPRESS=DEFLATE"
                        .to_owned(),
                ));
            }
            return Ok(());
        }
        self.audit_and_check_verb("COMPRESS", None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(
            format!("{tag} COMPRESS DEFLATE\r\n").as_bytes(),
        )
        .await?;
        loop {
            let line = self.read_response_line().await?;
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status != "OK" {
                    if mode == CompressMode::On {
                        self.poisoned = true;
                        return Err(ImapError::Compression(
                            reply.text,
                        ));
                    }
                    return Ok(());
                }
                break;
            }
        }
        let leftover = self.buf[self.pos..].to_vec();
        self.buf.clear();
        self.pos = 0;
        self.deflate = Some(DeflateCodec::new(leftover));
        Ok(())
    }

    async fn enable_extensions(
        &mut self,
        exts: &[&str],
    ) -> Result<(), ImapError> {
        if exts.is_empty() {
            return Ok(());
        }
        self.audit_and_check_verb("ENABLE", None)?;
        let tag = self.next_tag();
        let joined = exts.join(" ");
        self.in_flight = true;
        self.write_wire(
            format!("{tag} ENABLE {joined}\r\n").as_bytes(),
        )
        .await?;
        loop {
            let line = self.read_response_line().await?;
            let txt = line.lossy_text();
            if txt
                .trim_start()
                .get(..10)
                .is_some_and(|p| p.eq_ignore_ascii_case("* ENABLED "))
                && txt.to_ascii_uppercase().contains("UTF8=ACCEPT")
            {
                self.utf8_enabled = true;
            }
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status != "OK" {
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                return Ok(());
            }
        }
    }
}
