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

//! Programmable local TLS / `STARTTLS` / `AUTHINFO` / RFC 8054
//! `COMPRESS DEFLATE` mock NNTP server for offline integration tests.

use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use flate2::{
    Compress, Compression, Decompress, FlushCompress, FlushDecompress,
};
use rustls::ServerConfig as RustlsServerConfig;
use rustls::crypto::{CryptoProvider, ring};
use rustls::version::{TLS12, TLS13};
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

/// TLS listener behavior of [`MockTlsNntpServer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockTlsMode {
    /// Immediate TLS handshake upon TCP accept.
    Implicit,
    /// Plain TCP accept, upgrading when client sends `STARTTLS`.
    Starttls,
    /// Plain TCP only (no TLS).
    Plain,
}

/// Programmable state for [`MockTlsNntpServer`].
#[derive(Debug, Clone)]
pub struct MockTlsState {
    /// Listener encryption mode.
    pub tls_mode: MockTlsMode,
    /// Force TLS 1.2 only (mimicking legacy TLS 1.2 servers).
    pub tls12_only: bool,
    /// Advertise `STARTTLS` in pre-TLS `CAPABILITIES`.
    pub advertise_starttls: bool,
    /// Append injected plaintext bytes immediately after `382`.
    pub inject_after_382: bool,
    /// Advertise and honor RFC 8054 `COMPRESS DEFLATE`.
    pub advertise_compress: bool,
    /// Optional expected `(username, password)` pair.
    pub expected_auth: Option<(String, String)>,
    /// Return `480` on `LIST` commands before authentication.
    pub require_auth: bool,
    /// Return only 1 local group before auth, 3 groups after auth.
    pub hide_groups_until_auth: bool,
    /// Close the first client connection after handling `N` `GROUP`
    /// or `LIST` commands (to test idle drop + transparent retry).
    pub drop_first_conn_after_ops: Option<usize>,
    /// Total accepted TCP connections.
    pub total_connections: usize,
    /// Currently active client connections.
    pub active_connections: usize,
    /// Peak concurrent client connections observed.
    pub peak_connections: usize,
    /// Recorded normalized command lines (passwords stripped).
    pub received_commands: Vec<String>,
}

impl Default for MockTlsState {
    fn default() -> Self {
        Self {
            tls_mode: MockTlsMode::Implicit,
            tls12_only: false,
            advertise_starttls: true,
            inject_after_382: false,
            advertise_compress: true,
            expected_auth: None,
            require_auth: false,
            hide_groups_until_auth: false,
            drop_first_conn_after_ops: None,
            total_connections: 0,
            active_connections: 0,
            peak_connections: 0,
            received_commands: Vec::new(),
        }
    }
}

/// Running local TLS-capable mock NNTP server handle.
#[derive(Debug)]
pub struct MockTlsNntpServer {
    addr: SocketAddr,
    cert_der: CertificateDer<'static>,
    state: Arc<Mutex<MockTlsState>>,
    stop_tx: Option<oneshot::Sender<()>>,
}

impl MockTlsNntpServer {
    /// Generate a self-signed certificate for `127.0.0.1` /
    /// `localhost` and start serving `initial`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] if certificate generation, TLS setup, or
    /// TCP binding fails.
    pub async fn start(initial: MockTlsState) -> io::Result<Self> {
        let cert_key = rcgen::generate_simple_self_signed(vec![
            "localhost".to_owned(),
            "127.0.0.1".to_owned(),
        ])
        .map_err(|err| io::Error::other(err.to_string()))?;
        let cert_der = cert_key.cert.der().clone();
        let key_der = PrivateKeyDer::try_from(
            cert_key.key_pair.serialize_der(),
        )
        .map_err(|err| io::Error::other(err.to_string()))?;

        let versions: Vec<&'static rustls::SupportedProtocolVersion> =
            if initial.tls12_only {
                vec![&TLS12]
            } else {
                vec![&TLS13, &TLS12]
            };
        #[expect(
            deprecated,
            reason = "ring avoids cmake/aws-lc-sys in Nix sandboxes"
        )]
        let provider: Arc<CryptoProvider> =
            Arc::new(ring::default_provider());
        let tls_cfg =
            RustlsServerConfig::builder_with_provider(provider)
                .with_protocol_versions(&versions)
                .map_err(|err| io::Error::other(err.to_string()))?
                .with_no_client_auth()
                .with_single_cert(vec![cert_der.clone()], key_der)
                .map_err(|err| io::Error::other(err.to_string()))?;
        let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(Mutex::new(initial));
        let (stop_tx, mut stop_rx) = oneshot::channel();
        let st_clone = Arc::clone(&state);

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    res = listener.accept() => {
                        let Ok((stream, _)) = res else {
                            break;
                        };
                        let st = Arc::clone(&st_clone);
                        let acc = acceptor.clone();
                        tokio::spawn(async move {
                            let _ =
                                handle_client(stream, acc, st).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            cert_der,
            state,
            stop_tx: Some(stop_tx),
        })
    }

    /// Return bound TCP port.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.addr.port()
    }

    /// Return `127.0.0.1:<port>` address string.
    #[must_use]
    pub fn endpoint(&self) -> String {
        self.addr.to_string()
    }

    /// Return the server's self-signed DER certificate for client
    /// root trust injection.
    #[must_use]
    pub fn cert_der(&self) -> CertificateDer<'static> {
        self.cert_der.clone()
    }

    /// Snapshot current mock state.
    #[must_use]
    pub fn snapshot(&self) -> MockTlsState {
        self.state.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

impl Drop for MockTlsNntpServer {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

enum ServerStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
    Empty,
}

impl ServerStream {
    async fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(dst).await,
            Self::Tls(s) => s.read(dst).await,
            Self::Empty => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "empty stream",
            )),
        }
    }

    async fn write_all(&mut self, src: &[u8]) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.write_all(src).await,
            Self::Tls(s) => {
                s.write_all(src).await?;
                s.flush().await
            }
            Self::Empty => Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "empty stream",
            )),
        }
    }
}

struct ServerCodec {
    stream: ServerStream,
    buf: Vec<u8>,
    pos: usize,
    comp: Option<Compress>,
    decomp: Option<Decompress>,
    raw_in: Vec<u8>,
    raw_pos: usize,
}

impl ServerCodec {
    fn new(stream: ServerStream) -> Self {
        Self {
            stream,
            buf: Vec::with_capacity(8192),
            pos: 0,
            comp: None,
            decomp: None,
            raw_in: Vec::new(),
            raw_pos: 0,
        }
    }

    fn enable_deflate(&mut self) {
        let leftover = self.buf[self.pos..].to_vec();
        self.buf.clear();
        self.pos = 0;
        self.raw_in = leftover;
        self.raw_pos = 0;
        self.comp =
            Some(Compress::new(Compression::default(), false));
        self.decomp = Some(Decompress::new(false));
    }

    async fn write_reply(&mut self, plain: &[u8]) -> io::Result<()> {
        if let Some(comp) = self.comp.as_mut() {
            let mut out = Vec::with_capacity(plain.len() + 16);
            let mut tmp = [0u8; 4096];
            let mut in_pos = 0usize;
            loop {
                let bi = comp.total_in();
                let bo = comp.total_out();
                comp.compress(
                    &plain[in_pos..],
                    &mut tmp,
                    FlushCompress::Sync,
                )
                .map_err(|e| io::Error::other(e.to_string()))?;
                in_pos += (comp.total_in() - bi) as usize;
                let prod = (comp.total_out() - bo) as usize;
                out.extend_from_slice(&tmp[..prod]);
                if in_pos >= plain.len() && prod < tmp.len() {
                    break;
                }
            }
            self.stream.write_all(&out).await
        } else {
            self.stream.write_all(plain).await
        }
    }

    async fn read_line(&mut self) -> io::Result<Option<String>> {
        loop {
            if let Some(rel) = self.buf[self.pos..]
                .windows(2)
                .position(|w| w == b"\r\n")
            {
                let end = self.pos + rel;
                let line =
                    String::from_utf8_lossy(&self.buf[self.pos..end])
                        .into_owned();
                self.pos = end + 2;
                if self.pos == self.buf.len() {
                    self.buf.clear();
                    self.pos = 0;
                }
                return Ok(Some(line));
            }
            if self.decomp.is_some() {
                if !self.inflate_more().await? {
                    return Ok(None);
                }
            } else {
                let mut tmp = [0u8; 4096];
                let n = self.stream.read(&mut tmp).await?;
                if n == 0 {
                    return Ok(None);
                }
                self.buf.extend_from_slice(&tmp[..n]);
            }
        }
    }

    async fn inflate_more(&mut self) -> io::Result<bool> {
        loop {
            if let Some(decomp) = self.decomp.as_mut()
                && self.raw_pos < self.raw_in.len()
            {
                let mut tmp = [0u8; 4096];
                let bi = decomp.total_in();
                let bo = decomp.total_out();
                decomp
                    .decompress(
                        &self.raw_in[self.raw_pos..],
                        &mut tmp,
                        FlushDecompress::Sync,
                    )
                    .map_err(|e| io::Error::other(e.to_string()))?;
                self.raw_pos += (decomp.total_in() - bi) as usize;
                let prod = (decomp.total_out() - bo) as usize;
                if self.raw_pos == self.raw_in.len() {
                    self.raw_in.clear();
                    self.raw_pos = 0;
                }
                if prod > 0 {
                    self.buf.extend_from_slice(&tmp[..prod]);
                    return Ok(true);
                }
            }
            let mut raw = [0u8; 4096];
            let n = self.stream.read(&mut raw).await?;
            if n == 0 {
                return Ok(false);
            }
            self.raw_in.extend_from_slice(&raw[..n]);
        }
    }
}

struct ActiveConnGuard {
    state: Arc<Mutex<MockTlsState>>,
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.state.lock() {
            g.active_connections =
                g.active_connections.saturating_sub(1);
        }
    }
}

async fn handle_client(
    tcp: TcpStream,
    acceptor: TlsAcceptor,
    state: Arc<Mutex<MockTlsState>>,
) -> io::Result<()> {
    let _ = tcp.set_nodelay(true);
    let (conn_index, initial) = {
        let Ok(mut g) = state.lock() else {
            return Ok(());
        };
        g.total_connections += 1;
        g.active_connections += 1;
        if g.active_connections > g.peak_connections {
            g.peak_connections = g.active_connections;
        }
        (g.total_connections, g.clone())
    };
    let _guard = ActiveConnGuard {
        state: Arc::clone(&state),
    };

    let stream = match initial.tls_mode {
        MockTlsMode::Implicit => {
            let tls = acceptor.accept(tcp).await?;
            ServerStream::Tls(Box::new(tls))
        }
        MockTlsMode::Starttls | MockTlsMode::Plain => {
            ServerStream::Plain(tcp)
        }
    };
    let mut codec = ServerCodec::new(stream);
    let mut is_tls = initial.tls_mode == MockTlsMode::Implicit;
    let mut authed = false;
    let mut pending_user: Option<String> = None;
    let mut post_handshake_ops = 0usize;

    codec
        .write_reply(b"200 mock-tls-nntp ready (no posting)\r\n")
        .await?;

    while let Some(cmd) = codec.read_line().await? {
        if cmd.is_empty() {
            continue;
        }
        let redacted = redact_command(&cmd);
        if let Ok(mut g) = state.lock() {
            g.received_commands.push(redacted);
        }

        let mut parts = cmd.split_ascii_whitespace();
        let verb = parts
            .next()
            .map(str::to_ascii_uppercase)
            .unwrap_or_default();

        match verb.as_str() {
            "MODE" => {
                codec.write_reply(b"200 reader ready\r\n").await?;
            }
            "CAPABILITIES" => {
                let mut out = String::from(concat!(
                    "101 Capability list:\r\n",
                    "VERSION 2\r\n",
                    "IMPLEMENTATION mock-tls-nntp\r\n",
                    "READER\r\nOVER\r\nHDR\r\n",
                    "LIST ACTIVE NEWSGROUPS OVERVIEW.FMT\r\n",
                ));
                if !is_tls
                    && initial.tls_mode == MockTlsMode::Starttls
                    && initial.advertise_starttls
                {
                    out.push_str("STARTTLS\r\n");
                }
                if initial.expected_auth.is_some() && !authed {
                    out.push_str("AUTHINFO USER\r\n");
                }
                if initial.advertise_compress && codec.comp.is_none()
                {
                    out.push_str("COMPRESS DEFLATE\r\n");
                }
                out.push_str(".\r\n");
                codec.write_reply(out.as_bytes()).await?;
            }
            "STARTTLS" => {
                if is_tls
                    || initial.tls_mode != MockTlsMode::Starttls
                    || !initial.advertise_starttls
                {
                    codec
                        .write_reply(b"502 STARTTLS unavailable\r\n")
                        .await?;
                    continue;
                }
                if initial.inject_after_382 {
                    codec
                        .write_reply(
                            b"382 Begin TLS\r\n200 injected\r\n",
                        )
                        .await?;
                    return Ok(());
                }
                codec
                    .write_reply(b"382 Begin TLS negotiation now\r\n")
                    .await?;
                let prev = std::mem::replace(
                    &mut codec.stream,
                    ServerStream::Empty,
                );
                let ServerStream::Plain(plain_tcp) = prev else {
                    return Ok(());
                };
                let tls = acceptor.accept(plain_tcp).await?;
                codec.stream = ServerStream::Tls(Box::new(tls));
                is_tls = true;
            }
            "AUTHINFO" => {
                let sub = parts
                    .next()
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_default();
                let arg = cmd
                    .split_once(char::is_whitespace)
                    .and_then(|(_, r)| {
                        r.trim_start().split_once(char::is_whitespace)
                    })
                    .map(|(_, v)| v.trim_start())
                    .unwrap_or("");
                if sub == "USER" {
                    pending_user = Some(arg.to_owned());
                    codec
                        .write_reply(b"381 Password required\r\n")
                        .await?;
                } else if sub == "PASS" {
                    let ok =
                        match (&initial.expected_auth, &pending_user)
                        {
                            (Some((eu, ep)), Some(u)) => {
                                u == eu && arg == ep
                            }
                            _ => false,
                        };
                    if ok {
                        authed = true;
                        codec
                            .write_reply(
                                b"281 Authentication accepted\r\n",
                            )
                            .await?;
                    } else {
                        codec
                            .write_reply(
                                b"481 Authentication rejected\r\n",
                            )
                            .await?;
                    }
                } else {
                    codec
                        .write_reply(b"500 Unknown AUTHINFO\r\n")
                        .await?;
                }
            }
            "COMPRESS" => {
                let alg = parts
                    .next()
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_default();
                if alg == "DEFLATE"
                    && initial.advertise_compress
                    && codec.comp.is_none()
                {
                    codec
                        .write_reply(b"206 Compression active\r\n")
                        .await?;
                    codec.enable_deflate();
                } else {
                    codec
                        .write_reply(
                            b"503 Compression unavailable\r\n",
                        )
                        .await?;
                }
            }
            "LIST" => {
                let sub = parts
                    .next()
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_default();
                if initial.require_auth && !authed {
                    codec
                        .write_reply(
                            b"480 Authentication required\r\n",
                        )
                        .await?;
                    continue;
                }
                if sub == "OVERVIEW.FMT" {
                    codec
                        .write_reply(
                            concat!(
                                "215 Order of fields\r\n",
                                "Subject:\r\nFrom:\r\nDate:\r\n",
                                "Message-ID:\r\nReferences:\r\n",
                                ":bytes\r\n:lines\r\nXref:full\r\n",
                                ".\r\n"
                            )
                            .as_bytes(),
                        )
                        .await?;
                } else if sub == "ACTIVE" {
                    post_handshake_ops += 1;
                    if conn_index == 1
                        && initial
                            .drop_first_conn_after_ops
                            .is_some_and(|n| post_handshake_ops > n)
                    {
                        return Ok(());
                    }
                    let body = if initial.hide_groups_until_auth
                        && !authed
                    {
                        concat!(
                            "215 Active list\r\n",
                            "local.only 10 1 y\r\n.\r\n"
                        )
                    } else {
                        concat!(
                            "215 Active list\r\n",
                            "local.only 10 1 y\r\n",
                            "comp.lang.rust 2 1 y\r\n",
                            "gnu.emacs.devel 5 1 m\r\n",
                            ".\r\n"
                        )
                    };
                    codec.write_reply(body.as_bytes()).await?;
                } else if sub == "NEWSGROUPS" {
                    codec
                        .write_reply(
                            concat!(
                                "215 Descriptions\r\n",
                                "comp.lang.rust Rust discussion\r\n",
                                ".\r\n"
                            )
                            .as_bytes(),
                        )
                        .await?;
                } else {
                    codec.write_reply(b"501 Bad LIST\r\n").await?;
                }
            }
            "GROUP" => {
                if initial.require_auth && !authed {
                    codec
                        .write_reply(
                            b"480 Authentication required\r\n",
                        )
                        .await?;
                    continue;
                }
                post_handshake_ops += 1;
                if conn_index == 1
                    && initial
                        .drop_first_conn_after_ops
                        .is_some_and(|n| post_handshake_ops > n)
                {
                    return Ok(());
                }
                let g = parts.next().unwrap_or("comp.lang.rust");
                let reply = format!("211 2 1 2 {g}\r\n");
                codec.write_reply(reply.as_bytes()).await?;
            }
            "OVER" => {
                let reply = concat!(
                    "224 Overview follows\r\n",
                    "1\tHello TLS\tAlice <a@ex>\t",
                    "Sat, 26 Dec 2026 10:00:00 +0000\t",
                    "<m1@ex>\t\t120\t4\t",
                    "Xref: mock comp.lang.rust:1\r\n",
                    "2\tRe: Hello TLS\tBob <b@ex>\t",
                    "Sat, 26 Dec 2026 10:05:00 +0000\t",
                    "<m2@ex>\t<m1@ex>\t140\t5\t",
                    "Xref: mock comp.lang.rust:2\r\n",
                    ".\r\n"
                );
                codec.write_reply(reply.as_bytes()).await?;
            }
            "ARTICLE" => {
                let reply = concat!(
                    "220 1 <m1@ex>\r\n",
                    "From: Alice <a@ex>\r\n",
                    "Subject: Hello TLS\r\n",
                    "Message-ID: <m1@ex>\r\n",
                    "\r\n",
                    "Compressed TLS body line.\r\n",
                    ".\r\n"
                );
                codec.write_reply(reply.as_bytes()).await?;
            }
            "QUIT" => {
                codec.write_reply(b"205 Bye\r\n").await?;
                break;
            }
            _ => {
                codec.write_reply(b"500 Unknown\r\n").await?;
            }
        }
    }
    Ok(())
}

fn redact_command(cmd: &str) -> String {
    let mut parts = cmd.split_ascii_whitespace();
    let Some(verb) = parts.next() else {
        return String::new();
    };
    if verb.eq_ignore_ascii_case("AUTHINFO") {
        let sub = parts
            .next()
            .map(str::to_ascii_uppercase)
            .unwrap_or_default();
        return format!("AUTHINFO {sub}");
    }
    cmd.to_owned()
}
