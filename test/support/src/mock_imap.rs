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

//! Deterministic offline Mock IMAP4rev1 server for testing all three
//! incremental sync paths (`QRESYNC`, `CONDSTORE`, `FullScan`),
//! `UIDVALIDITY` reset, Gmail `X-GM-EXT-1`, RFC 2177 `IDLE`,
//! `STARTTLS`/implicit TLS, RFC 4978 `COMPRESS=DEFLATE`, auth retry,
//! and strict read-only verb compliance.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use flate2::{
    Compress, Compression, Decompress, FlushCompress, FlushDecompress,
};
use rustls::ServerConfig as RustlsServerConfig;
use rustls::crypto::{CryptoProvider, ring};
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

/// Single synthetic message stored inside a [`MockImapServer`]
/// mailbox.
#[derive(Debug, Clone)]
pub struct MockImapMessage {
    /// Mailbox-scoped IMAP UID.
    pub uid: u32,
    /// RFC 2822 `Date` string.
    pub date: String,
    /// RFC 3501 `INTERNALDATE` string.
    pub internaldate: String,
    /// Subject header value.
    pub subject: String,
    /// Display name for `From`.
    pub from_name: String,
    /// Local part for `From`.
    pub from_mailbox: String,
    /// Host part for `From`.
    pub from_host: String,
    /// `To` mailbox list as `(name, mailbox, host)`.
    pub to: Vec<(String, String, String)>,
    /// `Cc` mailbox list as `(name, mailbox, host)`.
    pub cc: Vec<(String, String, String)>,
    /// Raw `Message-ID` (e.g. `"<m1@example.org>"`).
    pub message_id: String,
    /// Optional `In-Reply-To`.
    pub in_reply_to: Option<String>,
    /// Optional `References` header value.
    pub references: Option<String>,
    /// Raw RFC 5322 message body bytes.
    pub raw_body: Vec<u8>,
    /// Standard flags and custom keywords (e.g. `\\Seen`, `$Work`).
    pub flags: Vec<String>,
    /// Message `MODSEQ` value.
    pub modseq: u64,
    /// Optional Gmail 64-bit message ID (`X-GM-MSGID`).
    pub gm_msgid: Option<u64>,
    /// Optional Gmail labels (`X-GM-LABELS`).
    pub gm_labels: Vec<String>,
}

impl MockImapMessage {
    /// Construct a standard RFC 5322 synthetic IMAP test message
    /// from Alice to Bob with the given `uid`, `mid`, `subject`,
    /// `body`, and initial `flags`.
    #[must_use]
    pub fn simple(
        uid: u32,
        mid: &str,
        subject: &str,
        body: &str,
        flags: &[&str],
    ) -> Self {
        let raw = format!(
            concat!(
                "From: Alice <alice@example.org>\r\n",
                "To: Bob <bob@example.org>\r\n",
                "Date: Mon, 01 Jan 2026 12:00:00 +0000\r\n",
                "Subject: {subject}\r\n",
                "Message-ID: {mid}\r\n",
                "\r\n",
                "{body}\r\n"
            ),
            subject = subject,
            mid = mid,
            body = body,
        );
        Self {
            uid,
            date: "Mon, 01 Jan 2026 12:00:00 +0000".to_owned(),
            internaldate: "01-Jan-2026 12:00:00 +0000".to_owned(),
            subject: subject.to_owned(),
            from_name: "Alice".to_owned(),
            from_mailbox: "alice".to_owned(),
            from_host: "example.org".to_owned(),
            to: vec![(
                "Bob".to_owned(),
                "bob".to_owned(),
                "example.org".to_owned(),
            )],
            cc: Vec::new(),
            message_id: mid.to_owned(),
            in_reply_to: None,
            references: None,
            raw_body: raw.into_bytes(),
            flags: flags.iter().map(|&f| f.to_owned()).collect(),
            modseq: 1,
            gm_msgid: None,
            gm_labels: Vec::new(),
        }
    }
}

/// Configuration knobs for spawning a [`MockImapServer`].
#[derive(Debug, Clone)]
pub struct MockImapConfig {
    /// Advertise RFC 7162 `CONDSTORE`.
    pub condstore: bool,
    /// Advertise RFC 7162 `QRESYNC` (implies `CONDSTORE` + `ENABLE`).
    pub qresync: bool,
    /// Advertise RFC 2177 `IDLE`.
    pub idle: bool,
    /// Advertise RFC 4978 `COMPRESS=DEFLATE`.
    pub compress_deflate: bool,
    /// Advertise `STARTTLS` and accept TLS upgrades.
    pub starttls: bool,
    /// Wrap every incoming TCP connection in implicit TLS.
    pub implicit_tls: bool,
    /// Advertise RFC 5819 `LIST-STATUS`.
    pub list_status: bool,
    /// Advertise Gmail `X-GM-EXT-1`.
    pub gmail_ext: bool,
    /// Advertise RFC 6851 `MOVE` extension.
    pub move_ext: bool,
    /// Advertise RFC 7888 `LITERAL+` extension.
    pub literal_plus: bool,
    /// Require `AUTHENTICATE PLAIN` or `LOGIN` with `(user, pass)`.
    pub require_auth: Option<(String, String)>,
    /// Reject the very first valid auth attempt (tests credential
    /// cache invalidation + 1-shot retry).
    pub fail_first_auth: bool,
}

impl Default for MockImapConfig {
    fn default() -> Self {
        Self {
            condstore: true,
            qresync: true,
            idle: true,
            compress_deflate: true,
            starttls: false,
            implicit_tls: false,
            list_status: true,
            gmail_ext: false,
            move_ext: true,
            literal_plus: true,
            require_auth: None,
            fail_first_auth: false,
        }
    }
}

#[derive(Debug, Clone)]
struct MailboxState {
    delimiter: String,
    noselect: bool,
    special_use: Option<String>,
    uidvalidity: u32,
    highest_modseq: u64,
    next_uid: u32,
    messages: BTreeMap<u32, MockImapMessage>,
    /// `(expunged_uid, modseq_at_expunge)` for `QRESYNC VANISHED`.
    vanished_log: Vec<(u32, u64)>,
}

impl MailboxState {
    fn new(uidvalidity: u32) -> Self {
        Self {
            delimiter: "/".to_owned(),
            noselect: false,
            special_use: None,
            uidvalidity,
            highest_modseq: 1,
            next_uid: 1,
            messages: BTreeMap::new(),
            vanished_log: Vec::new(),
        }
    }
}

#[derive(Debug)]
struct InnerState {
    cfg: MockImapConfig,
    mailboxes: HashMap<String, MailboxState>,
    recorded_verbs: Vec<String>,
    auth_attempts: usize,
}

/// Live in-process Mock IMAP4rev1 server handle.
#[derive(Debug)]
pub struct MockImapServer {
    addr: SocketAddr,
    state: Arc<Mutex<InnerState>>,
    idle_tx: broadcast::Sender<(String, String)>,
    ca_cert: Option<CertificateDer<'static>>,
    handle: JoinHandle<()>,
}

impl MockImapServer {
    /// Spawn a mock IMAP server on `127.0.0.1:0` with `cfg`.
    ///
    /// # Errors
    ///
    /// Returns [`io::Error`] on TCP bind or self-signed TLS
    /// certificate generation failure.
    pub async fn spawn(
        cfg: MockImapConfig,
    ) -> Result<Self, io::Error> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;

        let (tls_acceptor, ca_cert) =
            if cfg.starttls || cfg.implicit_tls {
                let (acc, cert) = build_mock_tls_acceptor()?;
                (Some(acc), Some(cert))
            } else {
                (None, None)
            };

        let mut mailboxes = HashMap::new();
        mailboxes.insert("INBOX".to_owned(), MailboxState::new(100));
        let state = Arc::new(Mutex::new(InnerState {
            cfg,
            mailboxes,
            recorded_verbs: Vec::new(),
            auth_attempts: 0,
        }));
        let (idle_tx, _) = broadcast::channel(64);

        let st_accept = Arc::clone(&state);
        let idle_accept = idle_tx.clone();
        let handle = tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let st = Arc::clone(&st_accept);
                let tx = idle_accept.clone();
                let acc = tls_acceptor.clone();
                tokio::spawn(async move {
                    let _ = handle_client(tcp, st, tx, acc).await;
                });
            }
        });

        Ok(Self {
            addr,
            state,
            idle_tx,
            ca_cert,
            handle,
        })
    }

    /// Return the bound loopback socket address.
    #[must_use]
    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Return the self-signed TLS certificate when TLS/`STARTTLS` is
    /// enabled.
    #[must_use]
    pub fn ca_cert(&self) -> Option<CertificateDer<'static>> {
        self.ca_cert.clone()
    }

    /// Add or replace a mailbox with optional `SPECIAL-USE` and
    /// `\Noselect` flags.
    pub fn add_mailbox(
        &self,
        name: &str,
        uidvalidity: u32,
        special_use: Option<&str>,
        noselect: bool,
    ) {
        let mut st = self.lock_state();
        let mut mb = MailboxState::new(uidvalidity);
        mb.special_use = special_use.map(str::to_owned);
        mb.noselect = noselect;
        st.mailboxes.insert(name.to_owned(), mb);
    }

    /// Append a synthetic message into `mailbox`, assigning `uid`
    /// (or next sequential UID when `msg.uid == 0`), bumping
    /// `HIGHESTMODSEQ`, and notifying any `IDLE` listeners.
    pub fn push_message(
        &self,
        mailbox: &str,
        mut msg: MockImapMessage,
    ) -> u32 {
        let (uid, exists) = {
            let mut st = self.lock_state();
            let mb = st
                .mailboxes
                .entry(mailbox.to_owned())
                .or_insert_with(|| MailboxState::new(100));
            let uid = if msg.uid > 0 { msg.uid } else { mb.next_uid };
            msg.uid = uid;
            mb.next_uid = mb.next_uid.max(uid + 1);
            mb.highest_modseq += 1;
            msg.modseq = mb.highest_modseq;
            mb.messages.insert(uid, msg);
            (uid, mb.messages.len())
        };
        let _ = self.idle_tx.send((
            mailbox.to_owned(),
            format!("* {exists} EXISTS\r\n"),
        ));
        uid
    }

    /// Mutate flags (and optional Gmail labels) on an existing UID,
    /// bumping `HIGHESTMODSEQ` and notifying `IDLE` listeners.
    pub fn set_flags(
        &self,
        mailbox: &str,
        uid: u32,
        flags: Vec<String>,
        gm_labels: Option<Vec<String>>,
    ) {
        let notify = {
            let mut st = self.lock_state();
            let Some(mb) = st.mailboxes.get_mut(mailbox) else {
                return;
            };
            let next_ms = mb.highest_modseq + 1;
            let Some(msg) = mb.messages.get_mut(&uid) else {
                return;
            };
            msg.flags = flags;
            if let Some(lbls) = gm_labels {
                msg.gm_labels = lbls;
            }
            msg.modseq = next_ms;
            mb.highest_modseq = next_ms;
            format!("* 1 FETCH (UID {uid} FLAGS ())\r\n")
        };
        let _ = self.idle_tx.send((mailbox.to_owned(), notify));
    }

    /// Expunge `uid` from `mailbox`, recording it in `vanished_log`
    /// for `QRESYNC` and notifying `IDLE` listeners.
    pub fn expunge_uid(&self, mailbox: &str, uid: u32) {
        let existed = {
            let mut st = self.lock_state();
            let Some(mb) = st.mailboxes.get_mut(mailbox) else {
                return;
            };
            let removed = mb.messages.remove(&uid).is_some();
            if removed {
                mb.highest_modseq += 1;
                let ms = mb.highest_modseq;
                mb.vanished_log.push((uid, ms));
            }
            removed
        };
        if existed {
            let _ = self.idle_tx.send((
                mailbox.to_owned(),
                "* 1 EXPUNGE\r\n".to_owned(),
            ));
        }
    }

    /// Simulate an IMAP `UIDVALIDITY` reset on `mailbox`: assign
    /// `new_uidvalidity`, clear `vanished_log`, and renumber all
    /// messages starting at `uid_offset + 1`.
    pub fn reset_uidvalidity(
        &self,
        mailbox: &str,
        new_uidvalidity: u32,
        uid_offset: u32,
    ) {
        let mut st = self.lock_state();
        let Some(mb) = st.mailboxes.get_mut(mailbox) else {
            return;
        };
        mb.uidvalidity = new_uidvalidity;
        mb.highest_modseq = 1;
        mb.vanished_log.clear();
        let old_msgs: Vec<MockImapMessage> =
            mb.messages.values().cloned().collect();
        mb.messages.clear();
        let mut next = uid_offset + 1;
        for mut m in old_msgs {
            m.uid = next;
            mb.highest_modseq += 1;
            m.modseq = mb.highest_modseq;
            mb.messages.insert(next, m);
            next += 1;
        }
        mb.next_uid = next;
    }

    /// Return all command verbs received by the mock server.
    #[must_use]
    pub fn recorded_verbs(&self) -> Vec<String> {
        self.lock_state().recorded_verbs.clone()
    }

    /// Return total authentication attempts received.
    #[must_use]
    pub fn auth_attempts(&self) -> usize {
        self.lock_state().auth_attempts
    }

    /// Return sorted list of mailbox names currently on the server.
    #[must_use]
    pub fn mailbox_names(&self) -> Vec<String> {
        let mut names: Vec<String> =
            self.lock_state().mailboxes.keys().cloned().collect();
        names.sort();
        names
    }

    /// Return all UIDs currently present in `mailbox`.
    #[must_use]
    pub fn mailbox_uids(&self, mailbox: &str) -> Vec<u32> {
        self.lock_state()
            .mailboxes
            .get(mailbox)
            .map(|mb| mb.messages.keys().copied().collect())
            .unwrap_or_default()
    }

    /// Return current IMAP flags for `(mailbox, uid)`, if present.
    #[must_use]
    pub fn message_flags(
        &self,
        mailbox: &str,
        uid: u32,
    ) -> Option<Vec<String>> {
        self.lock_state()
            .mailboxes
            .get(mailbox)
            .and_then(|mb| mb.messages.get(&uid))
            .map(|m| m.flags.clone())
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, InnerState> {
        match self.state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        }
    }
}

impl Drop for MockImapServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

enum MockStream {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
    Upgrading,
}

impl MockStream {
    async fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(dst).await,
            Self::Tls(s) => s.read(dst).await,
            Self::Upgrading => {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
        }
    }

    async fn write_all(&mut self, src: &[u8]) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.write_all(src).await,
            Self::Tls(s) => {
                s.write_all(src).await?;
                s.flush().await
            }
            Self::Upgrading => {
                Err(io::Error::from(io::ErrorKind::BrokenPipe))
            }
        }
    }
}

struct MockConn {
    stream: MockStream,
    deflate: Option<(Compress, Decompress, Vec<u8>)>,
    buf: Vec<u8>,
}

impl MockConn {
    fn new(stream: MockStream) -> Self {
        Self {
            stream,
            deflate: None,
            buf: Vec::new(),
        }
    }

    async fn send(&mut self, data: &[u8]) -> io::Result<()> {
        if let Some((comp, _, _)) = self.deflate.as_mut() {
            let mut out = Vec::with_capacity(data.len() + 16);
            let mut scratch = [0u8; 8192];
            let mut in_pos = 0usize;
            loop {
                let bi = comp.total_in();
                let bo = comp.total_out();
                comp.compress(
                    &data[in_pos..],
                    &mut scratch,
                    FlushCompress::Sync,
                )
                .map_err(io::Error::other)?;
                in_pos += (comp.total_in() - bi) as usize;
                let produced = (comp.total_out() - bo) as usize;
                out.extend_from_slice(&scratch[..produced]);
                if in_pos >= data.len() && produced < scratch.len() {
                    break;
                }
            }
            self.stream.write_all(&out).await
        } else {
            self.stream.write_all(data).await
        }
    }

    async fn read_line(&mut self) -> io::Result<Option<String>> {
        loop {
            if let Some(pos) =
                self.buf.windows(2).position(|w| w == b"\r\n")
            {
                let line = String::from_utf8_lossy(&self.buf[..pos])
                    .into_owned();
                self.buf.drain(..pos + 2);
                return Ok(Some(line));
            }
            let mut chunk = [0u8; 8192];
            let n = self.stream.read(&mut chunk).await?;
            if n == 0 {
                return Ok(None);
            }
            if let Some((_, decomp, raw_in)) = self.deflate.as_mut() {
                raw_in.extend_from_slice(&chunk[..n]);
                let mut scratch = [0u8; 16_384];
                loop {
                    if raw_in.is_empty() {
                        break;
                    }
                    let bi = decomp.total_in();
                    let bo = decomp.total_out();
                    decomp
                        .decompress(
                            raw_in,
                            &mut scratch,
                            FlushDecompress::Sync,
                        )
                        .map_err(io::Error::other)?;
                    let consumed = (decomp.total_in() - bi) as usize;
                    let produced = (decomp.total_out() - bo) as usize;
                    raw_in.drain(..consumed);
                    self.buf.extend_from_slice(&scratch[..produced]);
                    if produced == 0 {
                        break;
                    }
                }
            } else {
                self.buf.extend_from_slice(&chunk[..n]);
            }
        }
    }

    async fn read_exact_bytes(
        &mut self,
        len: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        while self.buf.len() < len {
            let mut chunk = [0u8; 8192];
            let n = self.stream.read(&mut chunk).await?;
            if n == 0 {
                return Ok(None);
            }
            if let Some((_, decomp, raw_in)) = self.deflate.as_mut() {
                raw_in.extend_from_slice(&chunk[..n]);
                let mut scratch = [0u8; 16_384];
                loop {
                    if raw_in.is_empty() {
                        break;
                    }
                    let bi = decomp.total_in();
                    let bo = decomp.total_out();
                    decomp
                        .decompress(
                            raw_in,
                            &mut scratch,
                            FlushDecompress::Sync,
                        )
                        .map_err(io::Error::other)?;
                    let consumed = (decomp.total_in() - bi) as usize;
                    let produced = (decomp.total_out() - bo) as usize;
                    raw_in.drain(..consumed);
                    self.buf.extend_from_slice(&scratch[..produced]);
                    if produced == 0 {
                        break;
                    }
                }
            } else {
                self.buf.extend_from_slice(&chunk[..n]);
            }
        }
        let out: Vec<u8> = self.buf.drain(..len).collect();
        Ok(Some(out))
    }

    fn enable_deflate(&mut self) {
        let leftover = std::mem::take(&mut self.buf);
        self.deflate = Some((
            Compress::new(Compression::default(), false),
            Decompress::new(false),
            leftover,
        ));
    }
}

async fn handle_client(
    tcp: TcpStream,
    state: Arc<Mutex<InnerState>>,
    idle_tx: broadcast::Sender<(String, String)>,
    tls_acceptor: Option<TlsAcceptor>,
) -> io::Result<()> {
    let cfg = {
        let g = match state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        g.cfg.clone()
    };
    let mut is_tls = false;
    let stream = if cfg.implicit_tls {
        let Some(acc) = tls_acceptor.as_ref() else {
            return Ok(());
        };
        let tls = acc.accept(tcp).await?;
        is_tls = true;
        MockStream::Tls(Box::new(tls))
    } else {
        MockStream::Plain(tcp)
    };

    let mut conn = MockConn::new(stream);
    let mut authenticated = cfg.require_auth.is_none();
    let mut selected: Option<String> = None;

    let caps_str = build_caps(&cfg, is_tls, authenticated);
    if authenticated {
        conn.send(
            format!("* PREAUTH [CAPABILITY {caps_str}] Ready\r\n")
                .as_bytes(),
        )
        .await?;
    } else {
        conn.send(
            format!("* OK [CAPABILITY {caps_str}] Ready\r\n")
                .as_bytes(),
        )
        .await?;
    }

    while let Some(line) = conn.read_line().await? {
        let mut parts = line.splitn(3, ' ');
        let Some(tag) = parts.next() else {
            continue;
        };
        let Some(verb_raw) = parts.next() else {
            continue;
        };
        let rest = parts.next().unwrap_or("");
        let verb = verb_raw.to_ascii_uppercase();

        {
            let mut st = match state.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            if verb == "UID" {
                let sub = rest
                    .split_ascii_whitespace()
                    .next()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                st.recorded_verbs.push(format!("UID {sub}"));
            } else {
                st.recorded_verbs.push(verb.clone());
            }
        }

        match verb.as_str() {
            "CAPABILITY" => {
                let caps = build_caps(&cfg, is_tls, authenticated);
                let reply = format!(
                    "* CAPABILITY {caps}\r\n{tag} OK CAPABILITY\r\n"
                );
                conn.send(reply.as_bytes()).await?;
            }
            "STARTTLS" => {
                if !cfg.starttls || is_tls {
                    conn.send(
                        format!("{tag} BAD no STARTTLS\r\n")
                            .as_bytes(),
                    )
                    .await?;
                    continue;
                }
                conn.send(
                    format!("{tag} OK Begin TLS\r\n").as_bytes(),
                )
                .await?;
                let prev = std::mem::replace(
                    &mut conn.stream,
                    MockStream::Upgrading,
                );
                if let (MockStream::Plain(tcp), Some(acc)) =
                    (prev, tls_acceptor.as_ref())
                {
                    let tls = acc.accept(tcp).await?;
                    conn.stream = MockStream::Tls(Box::new(tls));
                    is_tls = true;
                } else {
                    return Ok(());
                }
            }
            "AUTHENTICATE" => {
                let mut sasl_parts = rest.split_ascii_whitespace();
                let _mech = sasl_parts.next();
                let b64 = match sasl_parts.next() {
                    Some(ir) => ir.to_owned(),
                    None => {
                        conn.send(b"+ \r\n").await?;
                        match conn.read_line().await? {
                            Some(l) => l,
                            None => return Ok(()),
                        }
                    }
                };
                let ok = verify_auth(&state, &cfg, Some(&b64), None);
                if ok {
                    authenticated = true;
                    let caps = build_caps(&cfg, is_tls, true);
                    let reply = format!(
                        "{tag} OK [CAPABILITY {caps}] Logged in\r\n"
                    );
                    conn.send(reply.as_bytes()).await?;
                } else {
                    conn.send(
                        format!(
                            "{tag} NO [AUTHENTICATIONFAILED] bad\r\n"
                        )
                        .as_bytes(),
                    )
                    .await?;
                }
            }
            "LOGIN" => {
                let ok = verify_auth(&state, &cfg, None, Some(rest));
                if ok {
                    authenticated = true;
                    let caps = build_caps(&cfg, is_tls, true);
                    let reply = format!(
                        "{tag} OK [CAPABILITY {caps}] Logged in\r\n"
                    );
                    conn.send(reply.as_bytes()).await?;
                } else {
                    conn.send(
                        format!(
                            "{tag} NO [AUTHENTICATIONFAILED] bad\r\n"
                        )
                        .as_bytes(),
                    )
                    .await?;
                }
            }
            "COMPRESS" => {
                if cfg.compress_deflate {
                    conn.send(
                        format!(
                            "{tag} OK [COMPRESSIONACTIVE] DEFLATE\r\n"
                        )
                        .as_bytes(),
                    )
                    .await?;
                    conn.enable_deflate();
                } else {
                    conn.send(
                        format!("{tag} NO compress unsupported\r\n")
                            .as_bytes(),
                    )
                    .await?;
                }
            }
            "ENABLE" => {
                conn.send(
                    format!(
                        "* ENABLED {rest}\r\n{tag} OK Enabled\r\n"
                    )
                    .as_bytes(),
                )
                .await?;
            }
            "LIST" => {
                let want_status = rest
                    .to_ascii_uppercase()
                    .contains("RETURN (STATUS");
                let resp = build_list_response(&state, want_status);
                conn.send(
                    format!("{resp}{tag} OK LIST completed\r\n")
                        .as_bytes(),
                )
                .await?;
            }
            "STATUS" => {
                let mb_name = parse_first_quoted_or_atom(rest);
                let resp = build_status_response(&state, &mb_name);
                conn.send(
                    format!("{resp}{tag} OK STATUS completed\r\n")
                        .as_bytes(),
                )
                .await?;
            }
            "EXAMINE" => {
                let (mb_name, qresync) = parse_examine_args(rest);
                selected = Some(mb_name.clone());
                let resp =
                    build_examine_response(&state, &mb_name, qresync);
                conn.send(
                    format!(
                        "{resp}{tag} OK [READ-ONLY] EXAMINE done\r\n"
                    )
                    .as_bytes(),
                )
                .await?;
            }
            "SELECT" => {
                let (mb_name, qresync) = parse_examine_args(rest);
                let exists = {
                    let st = match state.lock() {
                        Ok(g) => g,
                        Err(p) => p.into_inner(),
                    };
                    st.mailboxes.contains_key(&mb_name)
                };
                if !exists {
                    conn.send(
                        format!(
                            "{tag} NO [TRYCREATE] no mailbox\r\n"
                        )
                        .as_bytes(),
                    )
                    .await?;
                    continue;
                }
                selected = Some(mb_name.clone());
                let resp =
                    build_examine_response(&state, &mb_name, qresync);
                conn.send(
                    format!(
                        "{resp}{tag} OK [READ-WRITE] SELECT done\r\n"
                    )
                    .as_bytes(),
                )
                .await?;
            }
            "CREATE" => {
                let mb_name = parse_first_quoted_or_atom(rest);
                let reply = handle_create(&state, &mb_name, tag);
                conn.send(reply.as_bytes()).await?;
            }
            "RENAME" => {
                let (old_mb, new_mb) = parse_two_quoted_or_atom(rest);
                let reply =
                    handle_rename(&state, &old_mb, &new_mb, tag);
                conn.send(reply.as_bytes()).await?;
            }
            "DELETE" => {
                let mb_name = parse_first_quoted_or_atom(rest);
                let reply = handle_delete(&state, &mb_name, tag);
                conn.send(reply.as_bytes()).await?;
            }
            "EXPUNGE" => {
                let Some(ref mb) = selected else {
                    conn.send(
                        format!("{tag} BAD no mailbox selected\r\n")
                            .as_bytes(),
                    )
                    .await?;
                    continue;
                };
                let reply = handle_expunge(&state, mb, None, tag);
                conn.send(reply.as_bytes()).await?;
            }
            "APPEND" => {
                let Some((mb_name, flags, lit_len, non_sync)) =
                    parse_append_header(rest)
                else {
                    conn.send(
                        format!("{tag} BAD invalid APPEND\r\n")
                            .as_bytes(),
                    )
                    .await?;
                    continue;
                };
                if !non_sync {
                    conn.send(b"+ Ready for literal\r\n").await?;
                }
                let Some(body) =
                    conn.read_exact_bytes(lit_len).await?
                else {
                    return Ok(());
                };
                let _ = conn.read_line().await?;
                let reply =
                    handle_append(&state, &mb_name, flags, body, tag);
                conn.send(reply.as_bytes()).await?;
            }
            "UID" => {
                let Some(ref mb) = selected else {
                    conn.send(
                        format!("{tag} BAD no mailbox examined\r\n")
                            .as_bytes(),
                    )
                    .await?;
                    continue;
                };
                let (resp, tagged_status) =
                    handle_uid_cmd(&state, mb, rest, tag);
                if !resp.is_empty() {
                    conn.send(&resp).await?;
                }
                conn.send(tagged_status.as_bytes()).await?;
            }
            "IDLE" => {
                let Some(ref mb) = selected else {
                    conn.send(
                        format!("{tag} BAD no mailbox\r\n")
                            .as_bytes(),
                    )
                    .await?;
                    continue;
                };
                conn.send(b"+ idling\r\n").await?;
                let mut rx = idle_tx.subscribe();
                loop {
                    tokio::select! {
                        ev = rx.recv() => {
                            if let Ok((target, line)) = ev
                                && target == *mb
                            {
                                conn.send(line.as_bytes()).await?;
                            }
                        }
                        done = conn.read_line() => {
                            if done?.is_none() {
                                return Ok(());
                            }
                            break;
                        }
                    }
                }
                conn.send(
                    format!("{tag} OK IDLE terminated\r\n")
                        .as_bytes(),
                )
                .await?;
            }
            "NOOP" => {
                conn.send(format!("{tag} OK NOOP\r\n").as_bytes())
                    .await?;
            }
            "LOGOUT" => {
                conn.send(
                    format!(
                        "* BYE logging out\r\n{tag} OK LOGOUT\r\n"
                    )
                    .as_bytes(),
                )
                .await?;
                return Ok(());
            }
            _ => {
                conn.send(
                    format!("{tag} BAD unsupported verb {verb}\r\n")
                        .as_bytes(),
                )
                .await?;
            }
        }
    }
    Ok(())
}

fn build_caps(
    cfg: &MockImapConfig,
    is_tls: bool,
    authenticated: bool,
) -> String {
    let mut caps = vec!["IMAP4rev1", "UIDPLUS", "SPECIAL-USE"];
    if cfg.starttls && !is_tls {
        caps.push("STARTTLS");
    }
    if !authenticated {
        caps.push("AUTH=PLAIN");
        caps.push("SASL-IR");
    }
    if cfg.condstore || cfg.qresync {
        caps.push("CONDSTORE");
        caps.push("ENABLE");
    }
    if cfg.qresync {
        caps.push("QRESYNC");
    }
    if cfg.idle {
        caps.push("IDLE");
    }
    if cfg.compress_deflate {
        caps.push("COMPRESS=DEFLATE");
    }
    if cfg.list_status {
        caps.push("LIST-STATUS");
    }
    if cfg.gmail_ext {
        caps.push("X-GM-EXT-1");
    }
    if cfg.move_ext {
        caps.push("MOVE");
    }
    if cfg.literal_plus {
        caps.push("LITERAL+");
    }
    caps.join(" ")
}

fn verify_auth(
    state: &Arc<Mutex<InnerState>>,
    cfg: &MockImapConfig,
    sasl_b64: Option<&str>,
    login_args: Option<&str>,
) -> bool {
    let attempt = {
        let mut st = match state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        st.auth_attempts += 1;
        st.auth_attempts
    };
    if cfg.fail_first_auth && attempt == 1 {
        return false;
    }
    let Some((ref want_u, ref want_p)) = cfg.require_auth else {
        return true;
    };
    if let Some(b64) = sasl_b64 {
        let mut raw = Vec::new();
        raw.push(0);
        raw.extend_from_slice(want_u.as_bytes());
        raw.push(0);
        raw.extend_from_slice(want_p.as_bytes());
        return b64 == encode_std_b64(&raw);
    }
    if let Some(args) = login_args {
        let expected = format!("\"{want_u}\" \"{want_p}\"");
        return args.trim() == expected;
    }
    false
}

fn encode_std_b64(input: &[u8]) -> String {
    const TBL: &[u8] = concat!(
        "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "abcdefghijklmnopqrstuvwxyz0123456789+/"
    )
    .as_bytes();
    let mut out = String::new();
    let mut i = 0usize;
    while i < input.len() {
        let b0 = u32::from(input[i]);
        let b1 = if i + 1 < input.len() {
            u32::from(input[i + 1])
        } else {
            0
        };
        let b2 = if i + 2 < input.len() {
            u32::from(input[i + 2])
        } else {
            0
        };
        let t = (b0 << 16) | (b1 << 8) | b2;
        out.push(TBL[((t >> 18) & 0x3f) as usize] as char);
        out.push(TBL[((t >> 12) & 0x3f) as usize] as char);
        out.push(if i + 1 < input.len() {
            TBL[((t >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if i + 2 < input.len() {
            TBL[(t & 0x3f) as usize] as char
        } else {
            '='
        });
        i += 3;
    }
    out
}

fn build_list_response(
    state: &Arc<Mutex<InnerState>>,
    want_status: bool,
) -> String {
    let st = match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let mut names: Vec<&String> = st.mailboxes.keys().collect();
    names.sort();
    let mut out = String::new();
    for name in names {
        let Some(mb) = st.mailboxes.get(name) else {
            continue;
        };
        let mut attrs = Vec::new();
        if mb.noselect {
            attrs.push("\\Noselect".to_owned());
        } else {
            attrs.push("\\HasNoChildren".to_owned());
        }
        if let Some(ref su) = mb.special_use {
            attrs.push(su.clone());
        }
        let enc_name = nnus_imap::encode_modified_utf7(name);
        out.push_str(&format!(
            "* LIST ({}) \"{}\" \"{}\"\r\n",
            attrs.join(" "),
            mb.delimiter,
            enc_name
        ));
        if want_status && !mb.noselect {
            let unseen = mb
                .messages
                .values()
                .filter(|m| {
                    !m.flags
                        .iter()
                        .any(|f| f.eq_ignore_ascii_case("\\Seen"))
                })
                .count();
            out.push_str(&format!(
                concat!(
                    "* STATUS \"{}\" (MESSAGES {} UNSEEN {} ",
                    "UIDNEXT {} UIDVALIDITY {} HIGHESTMODSEQ {})\r\n"
                ),
                enc_name,
                mb.messages.len(),
                unseen,
                mb.next_uid,
                mb.uidvalidity,
                mb.highest_modseq
            ));
        }
    }
    out
}

fn build_status_response(
    state: &Arc<Mutex<InnerState>>,
    mb_name: &str,
) -> String {
    let st = match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let Some(mb) = st.mailboxes.get(mb_name) else {
        return String::new();
    };
    let unseen = mb
        .messages
        .values()
        .filter(|m| {
            !m.flags.iter().any(|f| f.eq_ignore_ascii_case("\\Seen"))
        })
        .count();
    let enc = nnus_imap::encode_modified_utf7(mb_name);
    format!(
        concat!(
            "* STATUS \"{}\" (MESSAGES {} UNSEEN {} ",
            "UIDNEXT {} UIDVALIDITY {} HIGHESTMODSEQ {})\r\n"
        ),
        enc,
        mb.messages.len(),
        unseen,
        mb.next_uid,
        mb.uidvalidity,
        mb.highest_modseq
    )
}

fn build_examine_response(
    state: &Arc<Mutex<InnerState>>,
    mb_name: &str,
    qresync: Option<(u32, u64)>,
) -> String {
    let st = match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let Some(mb) = st.mailboxes.get(mb_name) else {
        return "* 0 EXISTS\r\n".to_owned();
    };
    let mut out = String::new();
    out.push_str(&format!("* {} EXISTS\r\n", mb.messages.len()));
    out.push_str(&format!(
        "* OK [UIDVALIDITY {}] UIDs valid\r\n",
        mb.uidvalidity
    ));
    out.push_str(&format!(
        "* OK [UIDNEXT {}] Predicted next UID\r\n",
        mb.next_uid
    ));
    if st.cfg.condstore || st.cfg.qresync {
        out.push_str(&format!(
            "* OK [HIGHESTMODSEQ {}] Highest\r\n",
            mb.highest_modseq
        ));
    } else {
        out.push_str("* OK [NOMODSEQ] Sorry\r\n");
    }

    if let Some((req_uidv, since_ms)) = qresync
        && st.cfg.qresync
        && req_uidv == mb.uidvalidity
    {
        let vanished: Vec<u32> = mb
            .vanished_log
            .iter()
            .filter(|(_, ms)| *ms > since_ms)
            .map(|(u, _)| *u)
            .collect();
        if !vanished.is_empty() {
            let set = nnus_imap::format_uid_set(&vanished);
            out.push_str(&format!("* VANISHED (EARLIER) {set}\r\n"));
        }
        for (idx, msg) in mb.messages.values().enumerate() {
            if msg.modseq > since_ms {
                let flags_s = msg.flags.join(" ");
                let mut line = format!(
                    "* {} FETCH (UID {} FLAGS ({}) MODSEQ ({})",
                    idx + 1,
                    msg.uid,
                    flags_s,
                    msg.modseq
                );
                if st.cfg.gmail_ext {
                    line.push_str(&format_gm_labels(&msg.gm_labels));
                }
                line.push_str(")\r\n");
                out.push_str(&line);
            }
        }
    }
    out
}

fn handle_create(
    state: &Arc<Mutex<InnerState>>,
    mb_name: &str,
    tag: &str,
) -> String {
    let mut st = match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if st.mailboxes.contains_key(mb_name) {
        return format!("{tag} NO [ALREADYEXISTS] exists\r\n");
    }
    let uidv = (st.mailboxes.len() as u32 + 1) * 100;
    st.mailboxes
        .insert(mb_name.to_owned(), MailboxState::new(uidv));
    format!("{tag} OK CREATE completed\r\n")
}

fn handle_rename(
    state: &Arc<Mutex<InnerState>>,
    old_mb: &str,
    new_mb: &str,
    tag: &str,
) -> String {
    let mut st = match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let Some(mb) = st.mailboxes.remove(old_mb) else {
        return format!("{tag} NO [NONEXISTENT] missing\r\n");
    };
    st.mailboxes.insert(new_mb.to_owned(), mb);
    format!("{tag} OK RENAME completed\r\n")
}

fn handle_delete(
    state: &Arc<Mutex<InnerState>>,
    mb_name: &str,
    tag: &str,
) -> String {
    let mut st = match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if st.mailboxes.remove(mb_name).is_some() {
        format!("{tag} OK DELETE completed\r\n")
    } else {
        format!("{tag} NO [NONEXISTENT] missing\r\n")
    }
}

fn handle_expunge(
    state: &Arc<Mutex<InnerState>>,
    mb_name: &str,
    uid_filter: Option<&[u32]>,
    tag: &str,
) -> String {
    let mut st = match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let Some(mb) = st.mailboxes.get_mut(mb_name) else {
        return format!("{tag} NO mailbox missing\r\n");
    };
    let victims: Vec<u32> = mb
        .messages
        .iter()
        .filter(|(uid, m)| {
            let deleted = m
                .flags
                .iter()
                .any(|f| f.eq_ignore_ascii_case("\\Deleted"));
            let in_set =
                uid_filter.is_none_or(|set| set.contains(uid));
            deleted && in_set
        })
        .map(|(uid, _)| *uid)
        .collect();
    let mut out = String::new();
    for uid in victims {
        if mb.messages.remove(&uid).is_some() {
            mb.highest_modseq += 1;
            let ms = mb.highest_modseq;
            mb.vanished_log.push((uid, ms));
            out.push_str("* 1 EXPUNGE\r\n");
        }
    }
    out.push_str(&format!("{tag} OK EXPUNGE completed\r\n"));
    out
}

fn handle_append(
    state: &Arc<Mutex<InnerState>>,
    mb_name: &str,
    flags: Vec<String>,
    body: Vec<u8>,
    tag: &str,
) -> String {
    let mut st = match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let Some(mb) = st.mailboxes.get_mut(mb_name) else {
        return format!("{tag} NO [TRYCREATE] missing\r\n");
    };
    let uid = mb.next_uid;
    mb.next_uid += 1;
    mb.highest_modseq += 1;
    let ms = mb.highest_modseq;
    let text = String::from_utf8_lossy(&body);
    let subject = extract_hdr(&text, "Subject:")
        .unwrap_or_else(|| format!("Appended {uid}"));
    let mid = extract_hdr(&text, "Message-ID:")
        .unwrap_or_else(|| format!("<append-{uid}@mock.imap>"));
    let msg = MockImapMessage {
        uid,
        date: "Mon, 01 Jan 2026 00:00:00 +0000".to_owned(),
        internaldate: "01-Jan-2026 00:00:00 +0000".to_owned(),
        subject,
        from_name: "Appender".to_owned(),
        from_mailbox: "append".to_owned(),
        from_host: "mock.imap".to_owned(),
        to: Vec::new(),
        cc: Vec::new(),
        message_id: mid,
        in_reply_to: None,
        references: None,
        raw_body: body,
        flags,
        modseq: ms,
        gm_msgid: None,
        gm_labels: Vec::new(),
    };
    mb.messages.insert(uid, msg);
    format!(
        "{tag} OK [APPENDUID {} {}] APPEND completed\r\n",
        mb.uidvalidity, uid
    )
}

fn extract_hdr(raw: &str, prefix: &str) -> Option<String> {
    for line in raw.lines() {
        let t = line.trim_end_matches('\r');
        if t.is_empty() {
            break;
        }
        if t.len() > prefix.len()
            && t[..prefix.len()].eq_ignore_ascii_case(prefix)
        {
            return Some(t[prefix.len()..].trim().to_owned());
        }
    }
    None
}

fn handle_uid_store(
    state: &Arc<Mutex<InnerState>>,
    mb_name: &str,
    args: &str,
    tag: &str,
) -> (Vec<u8>, String) {
    let mut st = match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let Some(mb) = st.mailboxes.get_mut(mb_name) else {
        return (Vec::new(), format!("{tag} NO missing\r\n"));
    };
    let mut parts = args.splitn(2, ' ');
    let set_str = parts.next().unwrap_or("");
    let mut tail = parts.next().unwrap_or("").trim_start();
    let max_uid =
        mb.messages.keys().next_back().copied().unwrap_or(0);
    let uids = expand_uid_set_with_star(set_str, max_uid);

    let mut unchanged_since: Option<u64> = None;
    if tail.to_ascii_uppercase().starts_with("(UNCHANGEDSINCE ")
        && let Some(close) = tail.find(')')
    {
        let num = tail[16..close].trim();
        unchanged_since = num.parse().ok();
        tail = tail[close + 1..].trim_start();
    }

    let mut op_parts = tail.splitn(2, ' ');
    let op = op_parts.next().unwrap_or("").to_ascii_uppercase();
    let flag_part = op_parts.next().unwrap_or("").trim();
    let inner =
        flag_part.trim_start_matches('(').trim_end_matches(')');
    let req_flags: Vec<String> =
        inner.split_ascii_whitespace().map(str::to_owned).collect();
    let silent = op.ends_with(".SILENT");
    let is_add = op.starts_with("+FLAGS");
    let is_rem = op.starts_with("-FLAGS");

    let mut modified: Vec<u32> = Vec::new();
    let mut out = Vec::new();
    for uid in uids {
        let Some(msg) = mb.messages.get_mut(&uid) else {
            continue;
        };
        if let Some(limit) = unchanged_since
            && msg.modseq > limit
        {
            modified.push(uid);
            continue;
        }
        if is_add {
            for f in &req_flags {
                if !msg
                    .flags
                    .iter()
                    .any(|e| e.eq_ignore_ascii_case(f))
                {
                    msg.flags.push(f.clone());
                }
            }
        } else if is_rem {
            msg.flags.retain(|e| {
                !req_flags.iter().any(|f| f.eq_ignore_ascii_case(e))
            });
        } else {
            msg.flags.clone_from(&req_flags);
        }
        mb.highest_modseq += 1;
        msg.modseq = mb.highest_modseq;
        if !silent {
            out.extend_from_slice(
                format!(
                    "* 1 FETCH (UID {} FLAGS ({}) MODSEQ ({}))\r\n",
                    uid,
                    msg.flags.join(" "),
                    msg.modseq
                )
                .as_bytes(),
            );
        }
    }

    let status = if modified.is_empty() {
        format!("{tag} OK UID STORE completed\r\n")
    } else {
        let mset = nnus_imap::format_uid_set(&modified);
        format!("{tag} OK [MODIFIED {mset}] UID STORE partial\r\n")
    };
    (out, status)
}

fn handle_uid_transfer(
    state: &Arc<Mutex<InnerState>>,
    src_mb_name: &str,
    args: &str,
    is_move: bool,
    tag: &str,
) -> (Vec<u8>, String) {
    let mut st = match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if is_move && !st.cfg.move_ext {
        return (
            Vec::new(),
            format!("{tag} BAD MOVE not supported\r\n"),
        );
    }
    let mut parts = args.splitn(2, ' ');
    let set_str = parts.next().unwrap_or("");
    let dst_name =
        parse_first_quoted_or_atom(parts.next().unwrap_or(""));
    if !st.mailboxes.contains_key(&dst_name) {
        return (
            Vec::new(),
            format!("{tag} NO [TRYCREATE] dest missing\r\n"),
        );
    }
    let Some(src_mb) = st.mailboxes.get(src_mb_name) else {
        return (Vec::new(), format!("{tag} NO src missing\r\n"));
    };
    let max_uid =
        src_mb.messages.keys().next_back().copied().unwrap_or(0);
    let uids = expand_uid_set_with_star(set_str, max_uid);

    let mut cloned: Vec<(u32, MockImapMessage)> = Vec::new();
    for uid in uids {
        if let Some(m) = src_mb.messages.get(&uid) {
            cloned.push((uid, m.clone()));
        }
    }

    let mut src_done = Vec::new();
    let mut dst_done = Vec::new();
    let dst_uidv = {
        let Some(dst_mb) = st.mailboxes.get_mut(&dst_name) else {
            return (
                Vec::new(),
                format!("{tag} NO dest missing\r\n"),
            );
        };
        for (old_uid, mut m) in cloned {
            let new_uid = dst_mb.next_uid;
            dst_mb.next_uid += 1;
            dst_mb.highest_modseq += 1;
            m.uid = new_uid;
            m.modseq = dst_mb.highest_modseq;
            dst_mb.messages.insert(new_uid, m);
            src_done.push(old_uid);
            dst_done.push(new_uid);
        }
        dst_mb.uidvalidity
    };

    if is_move && let Some(src_mb) = st.mailboxes.get_mut(src_mb_name)
    {
        for &old_uid in &src_done {
            if src_mb.messages.remove(&old_uid).is_some() {
                src_mb.highest_modseq += 1;
                let ms = src_mb.highest_modseq;
                src_mb.vanished_log.push((old_uid, ms));
            }
        }
    }

    let sset = nnus_imap::format_uid_set(&src_done);
    let dset = nnus_imap::format_uid_set(&dst_done);
    if is_move {
        let untagged = if src_done.is_empty() {
            Vec::new()
        } else {
            format!(
                "* OK [COPYUID {dst_uidv} {sset} {dset}] Moved\r\n"
            )
            .into_bytes()
        };
        (untagged, format!("{tag} OK UID MOVE completed\r\n"))
    } else if src_done.is_empty() {
        (Vec::new(), format!("{tag} OK UID COPY completed\r\n"))
    } else {
        (
            Vec::new(),
            format!(
                concat!(
                    "{} OK [COPYUID {} {} {}] ",
                    "UID COPY completed\r\n"
                ),
                tag, dst_uidv, sset, dset
            ),
        )
    }
}

fn handle_uid_cmd(
    state: &Arc<Mutex<InnerState>>,
    mb_name: &str,
    rest: &str,
    tag: &str,
) -> (Vec<u8>, String) {
    let mut parts = rest.splitn(2, ' ');
    let sub = parts.next().unwrap_or("").to_ascii_uppercase();
    let args = parts.next().unwrap_or("");

    match sub.as_str() {
        "STORE" => {
            return handle_uid_store(state, mb_name, args, tag);
        }
        "COPY" => {
            return handle_uid_transfer(
                state, mb_name, args, false, tag,
            );
        }
        "MOVE" => {
            return handle_uid_transfer(
                state, mb_name, args, true, tag,
            );
        }
        "EXPUNGE" => {
            let max_uid = {
                let st = match state.lock() {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
                st.mailboxes
                    .get(mb_name)
                    .and_then(|mb| mb.messages.keys().next_back())
                    .copied()
                    .unwrap_or(0)
            };
            let set = expand_uid_set_with_star(args.trim(), max_uid);
            let reply =
                handle_expunge(state, mb_name, Some(&set), tag);
            return (Vec::new(), reply);
        }
        _ => {}
    }

    let st = match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    let Some(mb) = st.mailboxes.get(mb_name) else {
        return (Vec::new(), format!("{tag} OK UID completed\r\n"));
    };

    if sub == "SEARCH" {
        let up = args.to_ascii_uppercase();
        let uids: Vec<String> =
            if let Some(idx) = up.find("HEADER MESSAGE-ID ") {
                let needle =
                    parse_first_quoted_or_atom(&args[idx + 18..]);
                mb.messages
                    .values()
                    .filter(|m| {
                        m.message_id.eq_ignore_ascii_case(&needle)
                    })
                    .map(|m| m.uid.to_string())
                    .collect()
            } else {
                mb.messages.keys().map(u32::to_string).collect()
            };
        let line = if uids.is_empty() {
            "* SEARCH\r\n".to_owned()
        } else {
            format!("* SEARCH {}\r\n", uids.join(" "))
        };
        return (
            line.into_bytes(),
            format!("{tag} OK UID completed\r\n"),
        );
    }

    if sub != "FETCH" {
        return (
            Vec::new(),
            format!("{tag} BAD unsupported UID {sub}\r\n"),
        );
    }
    let mut fparts = args.splitn(2, ' ');
    let set_str = fparts.next().unwrap_or("");
    let items_str = fparts.next().unwrap_or("");
    let items_up = items_str.to_ascii_uppercase();

    let changed_since: Option<u64> =
        items_up.find("CHANGEDSINCE ").and_then(|idx| {
            let tail = &items_up[idx + 13..];
            let digits: String = tail
                .chars()
                .take_while(char::is_ascii_digit)
                .collect();
            digits.parse().ok()
        });
    let max_uid =
        mb.messages.keys().next_back().copied().unwrap_or(0);
    let wanted_uids = expand_uid_set_with_star(set_str, max_uid);

    let want_body = items_up.contains("BODY.PEEK[]");
    let want_env = items_up.contains("ENVELOPE");
    let want_refs = items_up.contains("REFERENCES");
    let want_modseq = items_up.contains("MODSEQ");
    let want_gm_id = items_up.contains("X-GM-MSGID");
    let want_gm_lbl = items_up.contains("X-GM-LABELS");

    let mut out = Vec::new();
    for (idx, (&uid, msg)) in mb.messages.iter().enumerate() {
        if !wanted_uids.contains(&uid) {
            continue;
        }
        if let Some(since) = changed_since
            && msg.modseq <= since
        {
            continue;
        }
        let seq = idx + 1;
        out.extend_from_slice(
            format!("* {seq} FETCH (UID {uid}").as_bytes(),
        );
        if items_up.contains("FLAGS") {
            out.extend_from_slice(
                format!(" FLAGS ({})", msg.flags.join(" "))
                    .as_bytes(),
            );
        }
        if items_up.contains("RFC822.SIZE") {
            out.extend_from_slice(
                format!(" RFC822.SIZE {}", msg.raw_body.len())
                    .as_bytes(),
            );
        }
        if items_up.contains("INTERNALDATE") {
            out.extend_from_slice(
                format!(" INTERNALDATE \"{}\"", msg.internaldate)
                    .as_bytes(),
            );
        }
        if want_modseq {
            out.extend_from_slice(
                format!(" MODSEQ ({})", msg.modseq).as_bytes(),
            );
        }
        if want_gm_id && let Some(gm) = msg.gm_msgid {
            out.extend_from_slice(
                format!(" X-GM-MSGID {gm}").as_bytes(),
            );
        }
        if want_gm_lbl {
            out.extend_from_slice(
                format_gm_labels(&msg.gm_labels).as_bytes(),
            );
        }
        if want_env {
            out.extend_from_slice(format_envelope(msg).as_bytes());
        }
        if want_refs {
            let hdr_bytes = match &msg.references {
                Some(r) => format!("References: {r}\r\n\r\n"),
                None => "\r\n".to_owned(),
            };
            out.extend_from_slice(
                format!(
                    " BODY[HEADER.FIELDS (REFERENCES)] {{{}}}\r\n",
                    hdr_bytes.len()
                )
                .as_bytes(),
            );
            out.extend_from_slice(hdr_bytes.as_bytes());
        }
        if want_body {
            out.extend_from_slice(
                format!(" BODY[] {{{}}}\r\n", msg.raw_body.len())
                    .as_bytes(),
            );
            out.extend_from_slice(&msg.raw_body);
        }
        out.extend_from_slice(b")\r\n");
    }
    (out, format!("{tag} OK UID completed\r\n"))
}

fn format_gm_labels(labels: &[String]) -> String {
    let quoted: Vec<String> = labels
        .iter()
        .map(|l| {
            let esc = nnus_imap::encode_modified_utf7(l)
                .replace('\\', "\\\\")
                .replace('"', "\\\"");
            format!("\"{esc}\"")
        })
        .collect();
    format!(" X-GM-LABELS ({})", quoted.join(" "))
}

fn format_addr_list(addrs: &[(String, String, String)]) -> String {
    if addrs.is_empty() {
        return "NIL".to_owned();
    }
    let items: Vec<String> = addrs
        .iter()
        .map(|(name, mb, host)| {
            let n = if name.is_empty() {
                "NIL".to_owned()
            } else {
                quote_imap(name)
            };
            format!(
                "({n} NIL {} {})",
                quote_imap(mb),
                quote_imap(host)
            )
        })
        .collect();
    format!("({})", items.join(" "))
}

fn format_envelope(m: &MockImapMessage) -> String {
    let from = format_addr_list(&[(
        m.from_name.clone(),
        m.from_mailbox.clone(),
        m.from_host.clone(),
    )]);
    let to = format_addr_list(&m.to);
    let cc = format_addr_list(&m.cc);
    let irt = m
        .in_reply_to
        .as_deref()
        .map_or_else(|| "NIL".to_owned(), quote_imap);
    let mid = if m.message_id.is_empty() {
        "NIL".to_owned()
    } else {
        quote_imap(&m.message_id)
    };
    format!(
        concat!(
            " ENVELOPE ({date} {subj} {from} {from} {from} ",
            "{to} {cc} NIL {irt} {mid})"
        ),
        date = quote_imap(&m.date),
        subj = quote_imap(&m.subject),
        from = from,
        to = to,
        cc = cc,
        irt = irt,
        mid = mid,
    )
}

fn quote_imap(s: &str) -> String {
    let esc = s.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{esc}\"")
}

fn parse_first_quoted_or_atom(s: &str) -> String {
    let trimmed = s.trim_start();
    if let Some(after) = trimmed.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = after.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            } else if c == '"' {
                break;
            } else {
                out.push(c);
            }
        }
        return nnus_imap::decode_modified_utf7(&out);
    }
    let tok = trimmed.split_ascii_whitespace().next().unwrap_or("");
    nnus_imap::decode_modified_utf7(tok)
}

fn parse_two_quoted_or_atom(s: &str) -> (String, String) {
    let trimmed = s.trim_start();
    if let Some(after) = trimmed.strip_prefix('"') {
        let mut first = String::new();
        let mut chars = after.char_indices();
        let mut rest_idx = after.len();
        while let Some((idx, c)) = chars.next() {
            if c == '\\' {
                if let Some((_, next)) = chars.next() {
                    first.push(next);
                }
            } else if c == '"' {
                rest_idx = idx + 1;
                break;
            } else {
                first.push(c);
            }
        }
        let second = parse_first_quoted_or_atom(&after[rest_idx..]);
        return (nnus_imap::decode_modified_utf7(&first), second);
    }
    let mut parts = trimmed.splitn(2, ' ');
    let first = parts.next().unwrap_or("");
    let second =
        parse_first_quoted_or_atom(parts.next().unwrap_or(""));
    (nnus_imap::decode_modified_utf7(first), second)
}

fn parse_append_header(
    s: &str,
) -> Option<(String, Vec<String>, usize, bool)> {
    let mb_name = parse_first_quoted_or_atom(s);
    let mut flags = Vec::new();
    if let Some(lp) = s.find('(')
        && let Some(rp) = s[lp + 1..].find(')')
    {
        for tok in s[lp + 1..lp + 1 + rp].split_ascii_whitespace() {
            flags.push(tok.to_owned());
        }
    }
    let lb = s.rfind('{')?;
    let rb = s[lb + 1..].find('}')?;
    let lit = &s[lb + 1..lb + 1 + rb];
    let (digits, non_sync) = match lit.strip_suffix('+') {
        Some(d) => (d, true),
        None => (lit, false),
    };
    let len = digits.parse::<usize>().ok()?;
    Some((mb_name, flags, len, non_sync))
}

fn parse_examine_args(s: &str) -> (String, Option<(u32, u64)>) {
    let mb = parse_first_quoted_or_atom(s);
    let up = s.to_ascii_uppercase();
    let qresync = up.find("QRESYNC (").and_then(|idx| {
        let tail = &up[idx + 9..];
        let end = tail.find(')')?;
        let mut nums = tail[..end].split_ascii_whitespace();
        let uidv = nums.next()?.parse::<u32>().ok()?;
        let ms = nums.next()?.parse::<u64>().ok()?;
        Some((uidv, ms))
    });
    (mb, qresync)
}

fn expand_uid_set_with_star(spec: &str, max_uid: u32) -> Vec<u32> {
    let replaced = spec.replace('*', &max_uid.max(1).to_string());
    nnus_imap::parse_uid_set(&replaced)
}

#[expect(
    deprecated,
    reason = "ring avoids cmake and aws-lc-sys in Nix sandboxes"
)]
fn build_mock_tls_acceptor()
-> Result<(TlsAcceptor, CertificateDer<'static>), io::Error> {
    let ck = rcgen::generate_simple_self_signed(vec![
        "localhost".to_owned(),
        "127.0.0.1".to_owned(),
    ])
    .map_err(io::Error::other)?;
    let cert_der: CertificateDer<'static> = ck.cert.der().clone();
    let key_der =
        PrivateKeyDer::try_from(ck.key_pair.serialize_der())
            .map_err(|e| io::Error::other(e.to_string()))?;
    let provider = Arc::new(ring::default_provider());
    let server_cfg = RustlsServerConfig::builder_with_provider(
        provider as Arc<CryptoProvider>,
    )
    .with_safe_default_protocol_versions()
    .map_err(io::Error::other)?
    .with_no_client_auth()
    .with_single_cert(vec![cert_der.clone()], key_der)
    .map_err(io::Error::other)?;
    Ok((TlsAcceptor::from(Arc::new(server_cfg)), cert_der))
}
