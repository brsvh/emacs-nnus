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

//! In-process programmable mock NNTP server for offline fault
//! injection (missing `Xref:full`, `500` on `OVER`, 30% holes,
//! out-of-order responses, rising `active_low`, and numbering reset).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use tokio::io::{
    AsyncBufReadExt, AsyncWriteExt, BufReader, BufWriter,
};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

/// Single synthetic article hosted by [`MockNntpServer`].
#[derive(Debug, Clone)]
pub struct MockArticle {
    /// Article number inside its group.
    pub num: u32,
    /// `Subject` header.
    pub subject: String,
    /// `From` header.
    pub from: String,
    /// `Date` header (RFC 2822).
    pub date: String,
    /// `Message-ID` header (with angle brackets).
    pub message_id: String,
    /// `References` header.
    pub references: String,
    /// Byte size hint.
    pub bytes: i64,
    /// Line count hint.
    pub lines: i64,
    /// Optional `Xref` value (without `Xref: ` prefix).
    pub xref: Option<String>,
}

/// Group state inside [`MockNntpState`].
#[derive(Debug, Clone, Default)]
pub struct MockGroup {
    /// Low watermark reported by `GROUP` / `LIST ACTIVE`.
    pub low: u32,
    /// High watermark reported by `GROUP` / `LIST ACTIVE`.
    pub high: u32,
    /// Optional INN `LIST ACTIVE` 4th-column posting status flag
    /// (defaults to `"y"` when `None`).
    pub status: Option<String>,
    /// Optional `LIST NEWSGROUPS` short description.
    pub description: Option<String>,
    /// Stored articles keyed by article number (missing = holes).
    pub articles: BTreeMap<u32, MockArticle>,
}

/// Mutable server behavior and recorded client command log.
#[derive(Debug, Clone)]
pub struct MockNntpState {
    /// Advertised `LIST OVERVIEW.FMT` lines.
    pub overview_fmt: Vec<String>,
    /// Advertise `OVER` in `CAPABILITIES`.
    pub advertise_over: bool,
    /// Return `500 Command not supported` for `OVER`.
    pub reject_over_500: bool,
    /// When `Some(group)`, return `400 Temporary failure` on `OVER`
    /// while that group is selected (mid-sync partial failure test).
    pub fail_over_group: Option<String>,
    /// Emit `OVER` / `HDR` rows in reverse (out-of-order) order.
    pub out_of_order: bool,
    /// Hosted newsgroups keyed by group name.
    pub groups: BTreeMap<String, MockGroup>,
    /// Optional raw RFC 5322 articles keyed by `<Message-ID>` (for
    /// `ARTICLE <mid>` referral or explicit raw body payloads).
    pub by_mid: BTreeMap<String, Vec<u8>>,
    /// When `Some(n)`, drop the TCP connection after serving `n`
    /// `ARTICLE` responses (simulating mid-fetch disconnect).
    pub disconnect_after_articles: Option<usize>,
    /// Optional artificial latency (milliseconds) injected before
    /// each `ARTICLE` response for concurrency and non-blocking
    /// tests.
    pub article_delay_ms: u64,
    /// Running count of `ARTICLE` commands served.
    pub articles_served: usize,
    /// Exact commands received from all clients.
    pub received_commands: Vec<String>,
}

impl Default for MockNntpState {
    fn default() -> Self {
        Self {
            overview_fmt: vec![
                "Subject:".to_owned(),
                "From:".to_owned(),
                "Date:".to_owned(),
                "Message-ID:".to_owned(),
                "References:".to_owned(),
                "Bytes:".to_owned(),
                "Lines:".to_owned(),
                "Xref:full".to_owned(),
            ],
            advertise_over: true,
            reject_over_500: false,
            fail_over_group: None,
            out_of_order: false,
            groups: BTreeMap::new(),
            by_mid: BTreeMap::new(),
            disconnect_after_articles: None,
            article_delay_ms: 0,
            articles_served: 0,
            received_commands: Vec::new(),
        }
    }
}

/// Running local TCP mock NNTP server handle.
#[derive(Debug)]
pub struct MockNntpServer {
    addr: SocketAddr,
    state: Arc<Mutex<MockNntpState>>,
    stop_tx: Option<oneshot::Sender<()>>,
}

impl MockNntpServer {
    /// Bind an ephemeral localhost port and start serving `initial`.
    ///
    /// # Errors
    ///
    /// Returns [`std::io::Error`] if TCP binding fails.
    pub async fn start(
        initial: MockNntpState,
    ) -> std::io::Result<Self> {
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
                        tokio::spawn(async move {
                            let _ = handle_client(stream, st).await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            addr,
            state,
            stop_tx: Some(stop_tx),
        })
    }

    /// Return `host:port` endpoint string.
    #[must_use]
    pub fn endpoint(&self) -> String {
        self.addr.to_string()
    }

    /// Mutate live server state (e.g. simulate rising `active_low` or
    /// numbering reset between two sync runs).
    pub fn mutate<F>(&self, f: F)
    where
        F: FnOnce(&mut MockNntpState),
    {
        if let Ok(mut guard) = self.state.lock() {
            f(&mut guard);
        }
    }

    /// Return a copy of all commands received so far.
    #[must_use]
    pub fn commands(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|g| g.received_commands.clone())
            .unwrap_or_default()
    }

    /// Clear recorded commands.
    pub fn clear_commands(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.received_commands.clear();
        }
    }
}

impl Drop for MockNntpServer {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn handle_client(
    stream: TcpStream,
    state: Arc<Mutex<MockNntpState>>,
) -> std::io::Result<()> {
    let _ = stream.set_nodelay(true);
    let (rd, wr) = stream.into_split();
    let mut reader = BufReader::new(rd);
    let mut writer = BufWriter::new(wr);

    writer
        .write_all(b"200 mock-nntp ready (transit mode)\r\n")
        .await?;
    writer.flush().await?;

    let mut current_group: Option<String> = None;
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        let cmd = line.trim_end_matches(['\r', '\n']).to_owned();
        if cmd.is_empty() {
            continue;
        }

        let snapshot = {
            let Ok(mut guard) = state.lock() else {
                break;
            };
            guard.received_commands.push(cmd.clone());
            guard.clone()
        };

        let mut parts = cmd.split_ascii_whitespace();
        let verb = parts
            .next()
            .map(str::to_ascii_uppercase)
            .unwrap_or_default();

        match verb.as_str() {
            "MODE" => {
                writer
                    .write_all(b"200 mock-nntp NNRP ready\r\n")
                    .await?;
            }
            "CAPABILITIES" => {
                writer.write_all(b"101 Capability list:\r\n").await?;
                writer.write_all(b"VERSION 2\r\n").await?;
                writer
                    .write_all(b"IMPLEMENTATION mock-nntp\r\n")
                    .await?;
                writer.write_all(b"READER\r\n").await?;
                writer.write_all(b"HDR\r\n").await?;
                if snapshot.advertise_over {
                    writer.write_all(b"OVER\r\n").await?;
                }
                writer
                    .write_all(
                        b"LIST ACTIVE NEWSGROUPS OVERVIEW.FMT\r\n",
                    )
                    .await?;
                writer.write_all(b".\r\n").await?;
            }
            "LIST" => {
                let sub = parts
                    .next()
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_default();
                if sub == "OVERVIEW.FMT" {
                    writer
                        .write_all(b"215 Order of fields:\r\n")
                        .await?;
                    for f in &snapshot.overview_fmt {
                        writer.write_all(f.as_bytes()).await?;
                        writer.write_all(b"\r\n").await?;
                    }
                    writer.write_all(b".\r\n").await?;
                } else if sub == "NEWSGROUPS" {
                    let wildmat = parts.next();
                    writer
                        .write_all(
                            b"215 Newsgroup descriptions follow:\r\n",
                        )
                        .await?;
                    for (name, grp) in &snapshot.groups {
                        let Some(ref desc) = grp.description else {
                            continue;
                        };
                        if let Some(pat) = wildmat
                            && pat != "*"
                            && name != pat
                        {
                            continue;
                        }
                        let row = format!("{name}\t{desc}\r\n");
                        writer.write_all(row.as_bytes()).await?;
                    }
                    writer.write_all(b".\r\n").await?;
                } else {
                    let wildmat = if sub == "ACTIVE" {
                        parts.next()
                    } else {
                        None
                    };
                    writer
                        .write_all(b"215 Newsgroups follow:\r\n")
                        .await?;
                    for (name, grp) in &snapshot.groups {
                        if let Some(pat) = wildmat
                            && pat != "*"
                            && name != pat
                        {
                            continue;
                        }
                        let st = grp.status.as_deref().unwrap_or("y");
                        let row = format!(
                            "{name} {} {} {st}\r\n",
                            grp.high, grp.low
                        );
                        writer.write_all(row.as_bytes()).await?;
                    }
                    writer.write_all(b".\r\n").await?;
                }
            }
            "GROUP" => {
                let gname = parts.next().unwrap_or("");
                if let Some(grp) = snapshot.groups.get(gname) {
                    current_group = Some(gname.to_owned());
                    let resp = format!(
                        "211 {} {} {} {gname}\r\n",
                        grp.articles.len(),
                        grp.low,
                        grp.high
                    );
                    writer.write_all(resp.as_bytes()).await?;
                } else {
                    writer
                        .write_all(b"411 No such newsgroup\r\n")
                        .await?;
                }
            }
            "OVER" | "XOVER" => {
                if snapshot.reject_over_500 {
                    writer
                        .write_all(b"500 OVER not supported\r\n")
                        .await?;
                } else if current_group.is_some()
                    && current_group == snapshot.fail_over_group
                {
                    writer
                        .write_all(b"400 Temporary failure\r\n")
                        .await?;
                } else if let Some(ref gname) = current_group
                    && let Some(grp) = snapshot.groups.get(gname)
                {
                    let (lo, hi) =
                        parse_range(parts.next(), grp.low, grp.high);
                    let mut rows: Vec<&MockArticle> = grp
                        .articles
                        .range(lo..=hi)
                        .map(|(_, a)| a)
                        .collect();
                    if rows.is_empty() {
                        writer
                            .write_all(
                                b"423 No articles in range\r\n",
                            )
                            .await?;
                    } else {
                        if snapshot.out_of_order {
                            rows.reverse();
                        }
                        writer
                            .write_all(
                                b"224 Overview info follows\r\n",
                            )
                            .await?;
                        for art in rows {
                            let line = format_over_row(
                                art,
                                &snapshot.overview_fmt,
                            );
                            if line.starts_with('.') {
                                writer.write_all(b".").await?;
                            }
                            writer.write_all(line.as_bytes()).await?;
                            writer.write_all(b"\r\n").await?;
                        }
                        writer.write_all(b".\r\n").await?;
                    }
                } else {
                    writer
                        .write_all(b"412 No newsgroup selected\r\n")
                        .await?;
                }
            }
            "HDR" | "XHDR" => {
                let field = parts.next().unwrap_or("");
                if let Some(ref gname) = current_group
                    && let Some(grp) = snapshot.groups.get(gname)
                {
                    let (lo, hi) =
                        parse_range(parts.next(), grp.low, grp.high);
                    let mut rows: Vec<&MockArticle> = grp
                        .articles
                        .range(lo..=hi)
                        .map(|(_, a)| a)
                        .collect();
                    if rows.is_empty() {
                        writer
                            .write_all(
                                b"423 No articles in range\r\n",
                            )
                            .await?;
                    } else {
                        if snapshot.out_of_order {
                            rows.reverse();
                        }
                        writer
                            .write_all(b"225 Headers follow\r\n")
                            .await?;
                        for art in rows {
                            let val = article_hdr_field(art, field);
                            let out =
                                format!("{} {val}\r\n", art.num);
                            writer.write_all(out.as_bytes()).await?;
                        }
                        writer.write_all(b".\r\n").await?;
                    }
                } else {
                    writer
                        .write_all(b"412 No newsgroup selected\r\n")
                        .await?;
                }
            }
            "ARTICLE" => {
                let drop_now = {
                    let Ok(mut guard) = state.lock() else {
                        break;
                    };
                    if let Some(limit) =
                        guard.disconnect_after_articles
                        && guard.articles_served >= limit
                    {
                        true
                    } else {
                        guard.articles_served += 1;
                        false
                    }
                };
                if drop_now {
                    break;
                }
                if snapshot.article_delay_ms > 0 {
                    tokio::time::sleep(
                        std::time::Duration::from_millis(
                            snapshot.article_delay_ms,
                        ),
                    )
                    .await;
                }
                let arg = parts.next().unwrap_or("");
                if arg.starts_with('<') {
                    let raw_opt = find_article_by_mid(&snapshot, arg);
                    if let Some(raw) = raw_opt {
                        let status =
                            format!("220 0 {arg} article\r\n");
                        writer.write_all(status.as_bytes()).await?;
                        write_stuffed_body(&mut writer, &raw).await?;
                        writer.write_all(b".\r\n").await?;
                    } else {
                        writer
                            .write_all(b"430 No such article\r\n")
                            .await?;
                    }
                } else if let Ok(num) = arg.parse::<u32>() {
                    if let Some(ref gname) = current_group
                        && let Some(grp) = snapshot.groups.get(gname)
                    {
                        if let Some(art) = grp.articles.get(&num) {
                            let raw = snapshot
                                .by_mid
                                .get(&art.message_id)
                                .cloned()
                                .unwrap_or_else(|| {
                                    synthesize_rfc5322(art)
                                });
                            let status = format!(
                                "220 {num} {} article\r\n",
                                art.message_id
                            );
                            writer
                                .write_all(status.as_bytes())
                                .await?;
                            write_stuffed_body(&mut writer, &raw)
                                .await?;
                            writer.write_all(b".\r\n").await?;
                        } else {
                            writer
                                .write_all(
                                    b"423 No such article number\r\n",
                                )
                                .await?;
                        }
                    } else {
                        writer
                            .write_all(
                                b"412 No newsgroup selected\r\n",
                            )
                            .await?;
                    }
                } else {
                    writer
                        .write_all(b"430 No such article\r\n")
                        .await?;
                }
            }
            "HEAD" | "BODY" => {
                let is_head = verb == "HEAD";
                let arg = parts.next().unwrap_or("");
                let resolved = if arg.starts_with('<') {
                    find_article_by_mid(&snapshot, arg)
                        .map(|raw| (0u32, arg.to_owned(), raw))
                } else if let Ok(num) = arg.parse::<u32>() {
                    current_group
                        .as_ref()
                        .and_then(|g| snapshot.groups.get(g))
                        .and_then(|grp| grp.articles.get(&num))
                        .map(|art| {
                            let raw = snapshot
                                .by_mid
                                .get(&art.message_id)
                                .cloned()
                                .unwrap_or_else(|| {
                                    synthesize_rfc5322(art)
                                });
                            (num, art.message_id.clone(), raw)
                        })
                } else {
                    None
                };
                if let Some((num, mid, raw)) = resolved {
                    let (hdr, body) = split_head_body(&raw);
                    if is_head {
                        let st = format!("221 {num} {mid} head\r\n");
                        writer.write_all(st.as_bytes()).await?;
                        write_stuffed_body(&mut writer, hdr).await?;
                    } else {
                        let st = format!("222 {num} {mid} body\r\n");
                        writer.write_all(st.as_bytes()).await?;
                        write_stuffed_body(&mut writer, body).await?;
                    }
                    writer.write_all(b".\r\n").await?;
                } else if arg.starts_with('<') {
                    writer
                        .write_all(b"430 No such article\r\n")
                        .await?;
                } else if current_group.is_none() {
                    writer
                        .write_all(b"412 No newsgroup selected\r\n")
                        .await?;
                } else {
                    writer
                        .write_all(b"423 No such article number\r\n")
                        .await?;
                }
            }
            "POST" | "IHAVE" | "TAKETHIS" | "CHECK" | "XBATCH" => {
                writer
                    .write_all(b"440 Posting not permitted\r\n")
                    .await?;
            }
            "QUIT" => {
                writer.write_all(b"205 Bye\r\n").await?;
                writer.flush().await?;
                break;
            }
            _ => {
                writer.write_all(b"500 Unknown command\r\n").await?;
            }
        }
        writer.flush().await?;
    }
    Ok(())
}

fn parse_range(
    spec: Option<&str>,
    default_lo: u32,
    default_hi: u32,
) -> (u32, u32) {
    let Some(s) = spec else {
        return (default_lo, default_hi);
    };
    if let Some((a, b)) = s.split_once('-') {
        let lo = a.parse::<u32>().unwrap_or(default_lo);
        let hi = if b.is_empty() {
            default_hi
        } else {
            b.parse::<u32>().unwrap_or(default_hi)
        };
        (lo, hi)
    } else {
        let n = s.parse::<u32>().unwrap_or(default_lo);
        (n, n)
    }
}

fn format_over_row(art: &MockArticle, fmt: &[String]) -> String {
    let mut cols = Vec::with_capacity(fmt.len() + 1);
    cols.push(art.num.to_string());
    for spec in fmt {
        let low = spec.to_ascii_lowercase();
        let val = if low.starts_with("subject") {
            art.subject.clone()
        } else if low.starts_with("from") {
            art.from.clone()
        } else if low.starts_with("date") {
            art.date.clone()
        } else if low.starts_with("message-id") {
            art.message_id.clone()
        } else if low.starts_with("references") {
            art.references.clone()
        } else if low.starts_with("bytes")
            || low.starts_with(":bytes")
        {
            art.bytes.to_string()
        } else if low.starts_with("lines")
            || low.starts_with(":lines")
        {
            art.lines.to_string()
        } else if low.starts_with("xref") {
            match &art.xref {
                Some(x) if low.contains("full") => {
                    format!("Xref: {x}")
                }
                Some(x) => x.clone(),
                None => String::new(),
            }
        } else {
            String::new()
        };
        cols.push(val);
    }
    cols.join("\t")
}

fn article_hdr_field(art: &MockArticle, field: &str) -> String {
    match field.to_ascii_lowercase().as_str() {
        "subject" => art.subject.clone(),
        "from" => art.from.clone(),
        "date" => art.date.clone(),
        "message-id" => art.message_id.clone(),
        "references" => art.references.clone(),
        ":bytes" | "bytes" => art.bytes.to_string(),
        ":lines" | "lines" => art.lines.to_string(),
        "xref" => art.xref.clone().unwrap_or_default(),
        _ => String::new(),
    }
}

fn find_article_by_mid(
    snapshot: &MockNntpState,
    mid: &str,
) -> Option<Vec<u8>> {
    if let Some(raw) = snapshot.by_mid.get(mid) {
        return Some(raw.clone());
    }
    for grp in snapshot.groups.values() {
        for art in grp.articles.values() {
            if art.message_id == mid {
                return Some(synthesize_rfc5322(art));
            }
        }
    }
    None
}

fn synthesize_rfc5322(art: &MockArticle) -> Vec<u8> {
    let mut s = format!(
        concat!(
            "From: {}\r\n",
            "Subject: {}\r\n",
            "Date: {}\r\n",
            "Message-ID: {}\r\n"
        ),
        art.from, art.subject, art.date, art.message_id
    );
    if !art.references.is_empty() {
        s.push_str(&format!("References: {}\r\n", art.references));
    }
    s.push_str("\r\n");
    s.push_str(&format!(
        "Body for {} (num={}).\r\n..dot-stuffed-line-check\r\n",
        art.message_id, art.num
    ));
    s.into_bytes()
}

fn split_head_body(raw: &[u8]) -> (&[u8], &[u8]) {
    if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
        (&raw[..pos + 2], &raw[pos + 4..])
    } else if let Some(pos) =
        raw.windows(2).position(|w| w == b"\n\n")
    {
        (&raw[..pos + 1], &raw[pos + 2..])
    } else {
        (raw, b"")
    }
}

async fn write_stuffed_body<W: AsyncWriteExt + Unpin>(
    writer: &mut W,
    raw: &[u8],
) -> std::io::Result<()> {
    let mut start = 0usize;
    while start < raw.len() {
        let mut end = raw.len();
        let mut i = start;
        while i + 1 < raw.len() {
            if raw[i] == b'\r' && raw[i + 1] == b'\n' {
                end = i + 2;
                break;
            }
            i += 1;
        }
        let slice = &raw[start..end];
        if slice.starts_with(b".") {
            writer.write_all(b".").await?;
        }
        writer.write_all(slice).await?;
        if end == raw.len() && !slice.ends_with(b"\r\n") {
            writer.write_all(b"\r\n").await?;
        }
        start = end;
    }
    Ok(())
}
