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

//! Read-only NNTP connect, TLS/`STARTTLS` upgrade, `AUTHINFO`,
//! `COMPRESS DEFLATE`, and verb-whitelist enforcement.

use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use nnus_core::{
    AuthError, AuthMode, CompressMode, CredentialSource, TlsMode,
};
use tokio::net::TcpStream;
use tracing::{debug, warn};
use zeroize::Zeroize;

use super::stream::{BaseStream, DeflateCodec};
use super::wire::parse_capabilities;
use super::{
    Capabilities, DEFAULT_IO_TIMEOUT, NntpConn, NntpConnectConfig,
    READ_CHUNK_BYTES, VerbAudit,
};
use crate::overview::OverviewFmt;
use crate::platform::enable_quickack;
use crate::tls::{build_tls_connector, server_name_for_host};
use crate::{NntpError, ReadOnly, validate_readonly_command};

impl NntpConn<ReadOnly> {
    /// Connect to `endpoint` in strict read-only mode, negotiate
    /// `MODE READER`, `CAPABILITIES`, and `LIST OVERVIEW.FMT`.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future mid-handshake closes the
    /// socket without mutating external state.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if TCP connect, handshake, or protocol
    /// validation fails.
    pub async fn connect_readonly(
        endpoint: impl Into<String>,
    ) -> Result<Self, NntpError> {
        Self::connect_readonly_with_timeout(
            endpoint,
            DEFAULT_IO_TIMEOUT,
        )
        .await
    }

    /// Connect to `endpoint` in strict read-only mode with an
    /// explicit per-operation I/O timeout.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future mid-handshake closes the
    /// socket without mutating external state.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if TCP connect, timeout, handshake, or
    /// protocol validation fails.
    pub async fn connect_readonly_with_timeout(
        endpoint: impl Into<String>,
        io_timeout: Duration,
    ) -> Result<Self, NntpError> {
        let ep = endpoint.into();
        let cfg = NntpConnectConfig::plain_endpoint(&ep, io_timeout)?;
        Self::connect_readonly_configured(cfg, None).await
    }

    /// Connect in strict read-only mode using full TLS, `STARTTLS`,
    /// `AUTHINFO`, and RFC 8054 `COMPRESS DEFLATE` negotiation.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping during TCP, `STARTTLS`, `AUTHINFO`, or
    /// `COMPRESS` closes the socket; credentials remain zeroized on
    /// drop and never persist to disk.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if TCP/TLS connect, `STARTTLS` upgrade,
    /// authentication, compression, or handshake fails.
    pub async fn connect_readonly_configured(
        config: NntpConnectConfig,
        auth: Option<Arc<dyn CredentialSource>>,
    ) -> Result<Self, NntpError> {
        let endpoint = config.endpoint();
        let io_timeout = config.io_timeout;
        let tcp = tokio::time::timeout(
            io_timeout,
            TcpStream::connect(&endpoint),
        )
        .await
        .map_err(|_| NntpError::Timeout)??;
        tcp.set_nodelay(true)?;
        enable_quickack(&tcp);

        let stream = match config.tls {
            TlsMode::Implicit => {
                let connector = build_tls_connector(
                    config.custom_roots.as_deref(),
                )?;
                let server_name = server_name_for_host(&config.host)?;
                let tls_stream = tokio::time::timeout(
                    io_timeout,
                    connector.connect(server_name, tcp),
                )
                .await
                .map_err(|_| NntpError::Timeout)?
                .map_err(|err| NntpError::Tls(err.to_string()))?;
                BaseStream::Tls(Box::new(tls_stream))
            }
            TlsMode::Starttls | TlsMode::None | _ => {
                BaseStream::Plain(tcp)
            }
        };

        let mut caps = Capabilities {
            tls_version: stream.tls_version(),
            ..Capabilities::default()
        };
        let mut conn = Self {
            config,
            endpoint,
            stream,
            deflate: None,
            auth,
            buf: Vec::with_capacity(READ_CHUNK_BYTES),
            read_scratch: vec![0u8; READ_CHUNK_BYTES],
            pos: 0,
            caps: Capabilities::default(),
            audit: VerbAudit::default(),
            io_timeout,
            poisoned: false,
            in_flight: false,
            _mode: PhantomData,
        };
        conn.caps.tls_version = caps.tls_version.take();

        // 1. Read server greeting banner (200 or 201).
        let (code, line, _) = conn.read_status_line().await?;
        if code != 200 && code != 201 {
            return Err(NntpError::Protocol { code, line });
        }

        // 2. When STARTTLS is requested, check CAPABILITIES and
        //    upgrade before sending MODE READER or credentials.
        if conn.config.tls == TlsMode::Starttls {
            let saw_caps = conn.query_capabilities().await?;
            if saw_caps && !conn.caps.has_starttls {
                conn.poisoned = true;
                return Err(NntpError::Tls(
                    "server does not advertise STARTTLS".to_owned(),
                ));
            }
            conn.upgrade_starttls().await?;
            let _ = conn.query_capabilities().await?;
            conn.negotiate_mode_reader().await?;
        } else {
            // Plain or implicit TLS: MODE READER then CAPABILITIES
            // (preserving exact wire order for local archives/mocks).
            conn.negotiate_mode_reader().await?;
            let _ = conn.query_capabilities().await?;
        }

        // 3. Proactive AUTHINFO (strictly before COMPRESS DEFLATE).
        if conn.config.auth_mode == Some(AuthMode::Proactive)
            && conn.auth.is_some()
        {
            conn.authenticate_with_retry().await?;
            let _ = conn.query_capabilities().await?;
        }

        // 4. Post-auth (or anonymous) RFC 8054 COMPRESS DEFLATE.
        //    Never compress before OnDemand AUTHINFO completes.
        if conn.can_enable_compression_now() {
            conn.maybe_enable_compression().await?;
        }

        // 5. Preflight LIST OVERVIEW.FMT (with OnDemand 480 retry).
        conn.preflight_overview_fmt().await?;

        Ok(conn)
    }

    pub(super) fn can_enable_compression_now(&self) -> bool {
        if self.deflate.is_some() {
            return false;
        }
        self.auth.is_none() || self.caps.authenticated
    }

    pub(super) async fn query_capabilities(
        &mut self,
    ) -> Result<bool, NntpError> {
        self.send_readonly_one("CAPABILITIES").await?;
        let (ccode, _cline, _) = self.read_status_line().await?;
        let tls_version = self.stream.tls_version();
        let compression_active = self.deflate.is_some();
        let authenticated = self.caps.authenticated;
        let overview_fmt = self.caps.overview_fmt.clone();

        if ccode == 101 {
            let mut cap_lines = Vec::new();
            self.read_multiline_lines(|l| {
                cap_lines
                    .push(String::from_utf8_lossy(l).into_owned());
            })
            .await?;
            let mut fresh = Capabilities {
                tls_version,
                compression_active,
                authenticated,
                overview_fmt,
                ..Capabilities::default()
            };
            parse_capabilities(&cap_lines, &mut fresh);
            self.caps = fresh;
            Ok(true)
        } else {
            self.caps.has_over = true;
            self.caps.has_hdr = true;
            self.caps.has_reader = true;
            self.caps.tls_version = tls_version;
            self.caps.compression_active = compression_active;
            self.caps.authenticated = authenticated;
            Ok(false)
        }
    }

    pub(super) async fn negotiate_mode_reader(
        &mut self,
    ) -> Result<(), NntpError> {
        self.send_readonly_one("MODE READER").await?;
        let (mcode, mline, _) = self.read_status_line().await?;
        if mcode == 480
            && self.auth.is_some()
            && !self.caps.authenticated
        {
            self.authenticate_with_retry().await?;
            self.send_readonly_one("MODE READER").await?;
            let (rcode, rline, _) = self.read_status_line().await?;
            if rcode != 200 && rcode != 201 && rcode != 500 {
                return Err(NntpError::Protocol {
                    code: rcode,
                    line: rline,
                });
            }
            return Ok(());
        }
        if mcode != 200 && mcode != 201 && mcode != 500 {
            return Err(NntpError::Protocol {
                code: mcode,
                line: mline,
            });
        }
        Ok(())
    }

    pub(super) async fn upgrade_starttls(
        &mut self,
    ) -> Result<(), NntpError> {
        self.send_readonly_one("STARTTLS").await?;
        let (code, line, _) = self.read_status_line().await?;
        if code != 382 {
            self.poisoned = true;
            return Err(NntpError::Tls(format!(
                "STARTTLS rejected with status {code}: {line}"
            )));
        }
        // Anti-injection check (RFC 4642): no plaintext bytes may be
        // queued after the 382 response prior to TLS negotiation.
        if self.pos != self.buf.len() {
            self.poisoned = true;
            return Err(NntpError::Tls(
                "unexpected plaintext bytes after STARTTLS 382"
                    .to_owned(),
            ));
        }
        self.buf.clear();
        self.pos = 0;

        let connector =
            build_tls_connector(self.config.custom_roots.as_deref())?;
        let server_name = server_name_for_host(&self.config.host)?;
        let prev = std::mem::replace(
            &mut self.stream,
            BaseStream::Upgrading,
        );
        let BaseStream::Plain(tcp) = prev else {
            self.poisoned = true;
            return Err(NntpError::Tls(
                "STARTTLS attempted on non-plain stream".to_owned(),
            ));
        };
        let tls_res = tokio::time::timeout(
            self.io_timeout,
            connector.connect(server_name, tcp),
        )
        .await;
        let tls_stream = match tls_res {
            Ok(Ok(s)) => s,
            Ok(Err(err)) => {
                self.poisoned = true;
                return Err(NntpError::Tls(err.to_string()));
            }
            Err(_) => {
                self.poisoned = true;
                return Err(NntpError::Timeout);
            }
        };
        self.stream = BaseStream::Tls(Box::new(tls_stream));
        self.caps.tls_version = self.stream.tls_version();
        debug!(
            server = %self.config.server_name,
            tls = ?self.caps.tls_version,
            "STARTTLS upgrade complete"
        );
        Ok(())
    }

    pub(super) async fn authenticate_with_retry(
        &mut self,
    ) -> Result<(), NntpError> {
        if !self.is_tls() && !self.config.allow_insecure_auth {
            self.poisoned = true;
            return Err(NntpError::InsecureAuthDisallowed);
        }
        let Some(source) = self.auth.clone() else {
            return Err(NntpError::Auth(AuthError::NotConfigured(
                self.config.server_name.clone(),
            )));
        };

        for attempt in 0..2u8 {
            let creds =
                source.resolve(&self.config.server_name).await?;
            let cred_gen = creds.generation();
            match self
                .try_authinfo_user_pass(
                    creds.username(),
                    creds.password().expose(),
                )
                .await
            {
                Ok(()) => {
                    self.caps.authenticated = true;
                    return Ok(());
                }
                Err(AuthAttemptError::Rejected) if attempt == 0 => {
                    source
                        .invalidate(
                            &self.config.server_name,
                            cred_gen,
                        )
                        .await;
                    debug!(
                        server = %self.config.server_name,
                        "AUTHINFO rejected; refreshing once"
                    );
                }
                Err(AuthAttemptError::Rejected) => {
                    self.poisoned = true;
                    return Err(NntpError::Auth(
                        AuthError::AuthenticationFailed(
                            self.config.server_name.clone(),
                        ),
                    ));
                }
                Err(AuthAttemptError::Transport(err)) => {
                    return Err(err);
                }
            }
        }
        self.poisoned = true;
        Err(NntpError::Auth(AuthError::AuthenticationFailed(
            self.config.server_name.clone(),
        )))
    }

    async fn try_authinfo_user_pass(
        &mut self,
        username: &str,
        password: &str,
    ) -> Result<(), AuthAttemptError> {
        let mut user_cmd = format!("AUTHINFO USER {username}");
        let res =
            self.send_readonly_one_sensitive(&mut user_cmd).await;
        if let Err(err) = res {
            return Err(AuthAttemptError::Transport(err));
        }
        let (ucode, uline, _) = self
            .read_status_line()
            .await
            .map_err(AuthAttemptError::Transport)?;
        match ucode {
            281 => return Ok(()),
            381 => {}
            481 | 482 | 502 => {
                return Err(AuthAttemptError::Rejected);
            }
            _ => {
                self.poisoned = true;
                return Err(AuthAttemptError::Transport(
                    NntpError::Protocol {
                        code: ucode,
                        line: uline,
                    },
                ));
            }
        }

        let mut pass_cmd = format!("AUTHINFO PASS {password}");
        let pres =
            self.send_readonly_one_sensitive(&mut pass_cmd).await;
        if let Err(err) = pres {
            return Err(AuthAttemptError::Transport(err));
        }
        let (pcode, pline, _) = self
            .read_status_line()
            .await
            .map_err(AuthAttemptError::Transport)?;
        match pcode {
            281 => Ok(()),
            481 | 482 | 502 => Err(AuthAttemptError::Rejected),
            _ => {
                self.poisoned = true;
                Err(AuthAttemptError::Transport(
                    NntpError::Protocol {
                        code: pcode,
                        line: pline,
                    },
                ))
            }
        }
    }

    pub(super) async fn maybe_enable_compression(
        &mut self,
    ) -> Result<(), NntpError> {
        if self.deflate.is_some() {
            return Ok(());
        }
        match self.config.compress {
            CompressMode::Off => return Ok(()),
            CompressMode::Auto if !self.caps.has_compress_deflate => {
                return Ok(());
            }
            CompressMode::On if !self.caps.has_compress_deflate => {
                self.poisoned = true;
                return Err(NntpError::Compression(
                    "server does not advertise COMPRESS DEFLATE"
                        .to_owned(),
                ));
            }
            CompressMode::Auto | CompressMode::On | _ => {}
        }

        self.send_readonly_one("COMPRESS DEFLATE").await?;
        let (code, line, _) = self.read_status_line().await?;
        if code == 206 {
            let leftover = self.buf[self.pos..].to_vec();
            self.buf.clear();
            self.pos = 0;
            self.deflate = Some(DeflateCodec::new(leftover));
            self.caps.compression_active = true;
            debug!(
                server = %self.config.server_name,
                "RFC 8054 COMPRESS DEFLATE activated"
            );
            return Ok(());
        }
        if self.config.compress == CompressMode::On {
            self.poisoned = true;
            return Err(NntpError::Compression(format!(
                "COMPRESS DEFLATE rejected with {code}: {line}"
            )));
        }
        warn!(
            server = %self.config.server_name,
            code,
            "COMPRESS DEFLATE declined in auto mode; staying plain"
        );
        Ok(())
    }

    pub(super) async fn handle_on_demand_480(
        &mut self,
    ) -> Result<bool, NntpError> {
        if self.caps.authenticated || self.auth.is_none() {
            return Ok(false);
        }
        self.authenticate_with_retry().await?;
        let _ = self.query_capabilities().await?;
        if self.can_enable_compression_now() {
            self.maybe_enable_compression().await?;
        }
        Ok(true)
    }

    pub(super) async fn preflight_overview_fmt(
        &mut self,
    ) -> Result<(), NntpError> {
        self.send_readonly_one("LIST OVERVIEW.FMT").await?;
        let (mut fcode, _fline, _) = self.read_status_line().await?;
        if fcode == 480 && self.handle_on_demand_480().await? {
            self.send_readonly_one("LIST OVERVIEW.FMT").await?;
            let (rc, _rl, _) = self.read_status_line().await?;
            fcode = rc;
        }
        if fcode == 215 {
            let mut strs = Vec::new();
            self.read_multiline_lines(|l| {
                strs.push(String::from_utf8_lossy(l).into_owned());
            })
            .await?;
            self.caps.overview_fmt = OverviewFmt::parse(&strs);
        } else {
            self.caps.overview_fmt = OverviewFmt::default();
        }
        Ok(())
    }

    pub(super) async fn send_readonly_one(
        &mut self,
        cmd: &str,
    ) -> Result<(), NntpError> {
        if self.poisoned {
            return Err(NntpError::ConnectionPoisoned);
        }
        validate_readonly_command(cmd)?;
        self.audit.record(cmd);
        let mut wire = Vec::with_capacity(cmd.len() + 2);
        wire.extend_from_slice(cmd.as_bytes());
        wire.extend_from_slice(b"\r\n");
        self.write_wire(&wire).await
    }

    pub(super) async fn send_readonly_one_sensitive(
        &mut self,
        cmd: &mut String,
    ) -> Result<(), NntpError> {
        if self.poisoned {
            cmd.zeroize();
            return Err(NntpError::ConnectionPoisoned);
        }
        let valid = validate_readonly_command(cmd);
        if let Err(err) = valid {
            cmd.zeroize();
            return Err(err);
        }
        self.audit.record(cmd);
        let mut wire = Vec::with_capacity(cmd.len() + 2);
        wire.extend_from_slice(cmd.as_bytes());
        wire.extend_from_slice(b"\r\n");
        cmd.zeroize();
        let res = self.write_wire(&wire).await;
        wire.zeroize();
        res
    }

    pub(super) async fn send_readonly_batch(
        &mut self,
        cmds: &[String],
    ) -> Result<(), NntpError> {
        if self.poisoned {
            return Err(NntpError::ConnectionPoisoned);
        }
        let mut total_len = 0usize;
        for cmd in cmds {
            validate_readonly_command(cmd)?;
            total_len += cmd.len() + 2;
        }
        let mut wire = Vec::with_capacity(total_len);
        for cmd in cmds {
            self.audit.record(cmd);
            wire.extend_from_slice(cmd.as_bytes());
            wire.extend_from_slice(b"\r\n");
        }
        self.write_wire(&wire).await
    }
}

enum AuthAttemptError {
    Rejected,
    Transport(NntpError),
}
