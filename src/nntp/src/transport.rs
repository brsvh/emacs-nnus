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

//! Async linear-time pipelined NNTP transport (`NntpConn<M>`) with
//! Linux `TCP_QUICKACK`, `LIST OVERVIEW.FMT` preflight, pipelined
//! `OVER` / `HDR` fallback, and read-only verb auditing (§4.2).

use std::collections::BTreeMap;
use std::marker::PhantomData;

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::overview::{OverviewFmt, RawOverview, parse_over_line};
use crate::platform::enable_quickack;
use crate::{Mode, NntpError, ReadOnly, validate_readonly_command};

/// Default maximum in-flight pipelined commands (§4.2 step 5).
pub const MAX_IN_FLIGHT_DEFAULT: usize = 64;

const READ_CHUNK_BYTES: usize = 256 * 1024;
const COMPACT_THRESHOLD_BYTES: usize = 16 * 1024 * 1024;

/// Per-session verb audit counters proving read-only compliance.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct VerbAudit {
    /// Count of each normalized command verb transmitted.
    pub counts: BTreeMap<String, u64>,
}

impl VerbAudit {
    /// Record one transmitted NNTP command line.
    pub fn record(&mut self, cmd: &str) {
        let mut parts = cmd.split_ascii_whitespace();
        let Some(v) = parts.next() else {
            return;
        };
        let key = match v.to_ascii_uppercase().as_str() {
            "MODE" => {
                let sub = parts
                    .next()
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_default();
                format!("MODE {sub}")
            }
            "LIST" => {
                let sub = parts
                    .next()
                    .map(str::to_ascii_uppercase)
                    .unwrap_or_default();
                if sub.is_empty() {
                    "LIST".to_owned()
                } else {
                    format!("LIST {sub}")
                }
            }
            other => other.to_owned(),
        };
        *self.counts.entry(key).or_insert(0) += 1;
    }

    /// Merge another audit summary into `self`.
    pub fn merge(&mut self, other: &Self) {
        for (k, &v) in &other.counts {
            *self.counts.entry(k.clone()).or_insert(0) += v;
        }
    }

    /// True if no write/transfer verb was ever recorded.
    #[must_use]
    pub fn is_strictly_readonly(&self) -> bool {
        !self.counts.keys().any(|k| {
            matches!(
                k.as_str(),
                "POST"
                    | "IHAVE"
                    | "TAKETHIS"
                    | "CHECK"
                    | "XBATCH"
                    | "MODE STREAM"
            )
        })
    }
}

/// Parsed server `CAPABILITIES` snapshot (cached in `account.caps`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct Capabilities {
    /// Server `IMPLEMENTATION` string if advertised.
    pub implementation: Option<String>,
    /// True if server advertises `OVER` (assumed on legacy servers).
    pub has_over: bool,
    /// True if server advertises `HDR`.
    pub has_hdr: bool,
    /// True if server advertises `READER`.
    pub has_reader: bool,
    /// True if `LIST` includes `OVERVIEW.FMT`.
    pub has_list_overview_fmt: bool,
    /// Raw capability lines returned by `CAPABILITIES`.
    pub raw: Vec<String>,
    /// Parsed `LIST OVERVIEW.FMT` column mapping.
    pub overview_fmt: OverviewFmt,
}

/// Result of `GROUP <name>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupInfo {
    /// Newsgroup name.
    pub name: String,
    /// Estimated article count.
    pub count: u64,
    /// Lowest valid article number on server.
    pub low: u64,
    /// Highest valid article number on server.
    pub high: u64,
}

/// Single newsgroup entry returned by `LIST ACTIVE`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveGroup {
    /// Newsgroup name.
    pub name: String,
    /// Server high watermark.
    pub high: u64,
    /// Server low watermark.
    pub low: u64,
    /// Posting status flag (`y`, `n`, `m`, ...).
    pub status: String,
}

/// Output of one pipelined overview fetch call.
#[derive(Debug, Clone, Default)]
pub struct OverBatchOutput {
    /// Decoded overview rows received across all requested ranges.
    pub rows: Vec<RawOverview>,
    /// Raw payload bytes read from the wire for this batch.
    pub wire_bytes: u64,
    /// True if `HDR` fallback was used instead of `OVER`.
    pub used_hdr_fallback: bool,
}

/// Outcome of a single `ARTICLE <num>` or `ARTICLE <Message-ID>`
/// command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArticleResult {
    /// Server returned `220` with dot-unstuffed raw RFC 5322 bytes.
    Found {
        /// Exact unmodified RFC 5322 bytes (CRLF preserved).
        raw: Vec<u8>,
        /// Raw wire bytes consumed for status + payload.
        wire_bytes: u64,
    },
    /// Server returned `423` (no such article number) or `430` (no
    /// such article by Message-ID).
    NotFound {
        /// Three-digit NNTP response code (`423` or `430`).
        code: u16,
        /// Raw wire bytes consumed for the status line.
        wire_bytes: u64,
    },
}

/// Active async NNTP TCP connection with typestate mode guard `M`.
#[derive(Debug)]
pub struct NntpConn<M: Mode = ReadOnly> {
    endpoint: String,
    stream: TcpStream,
    buf: Vec<u8>,
    pos: usize,
    caps: Capabilities,
    audit: VerbAudit,
    _mode: PhantomData<M>,
}

impl<M: Mode> NntpConn<M> {
    /// Connected remote endpoint string.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Negotiated capabilities and `OVERVIEW.FMT` layout.
    #[must_use]
    pub const fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    /// Current transmitted command verb audit counters.
    #[must_use]
    pub const fn audit(&self) -> &VerbAudit {
        &self.audit
    }

    fn compact_if_needed(&mut self) {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= COMPACT_THRESHOLD_BYTES {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    async fn read_more(&mut self) -> Result<usize, NntpError> {
        enable_quickack(&self.stream);
        let old_len = self.buf.len();
        self.buf.resize(old_len + READ_CHUNK_BYTES, 0);
        let n = self.stream.read(&mut self.buf[old_len..]).await?;
        self.buf.truncate(old_len + n);
        enable_quickack(&self.stream);
        if n == 0 {
            return Err(NntpError::UnexpectedEof);
        }
        Ok(n)
    }

    /// Read one CRLF-terminated status line in linear time.
    async fn read_status_line(
        &mut self,
    ) -> Result<(u16, String, u64), NntpError> {
        self.compact_if_needed();
        let mut scan = self.pos;
        loop {
            if let Some(rel) = find_crlf(&self.buf[scan..]) {
                let end = scan + rel;
                let bytes_len = (end + 2 - self.pos) as u64;
                let line =
                    String::from_utf8_lossy(&self.buf[self.pos..end])
                        .into_owned();
                self.pos = end + 2;
                let code = parse_status_code(&line)?;
                return Ok((code, line, bytes_len));
            }
            scan = self.buf.len().saturating_sub(1);
            self.read_more().await?;
        }
    }

    /// Read one dot-terminated multiline block in linear time without
    /// copying the payload, invoking `visit` on each dot-unstuffed
    /// line and returning total wire bytes consumed.
    async fn read_multiline_lines<F>(
        &mut self,
        mut visit: F,
    ) -> Result<u64, NntpError>
    where
        F: FnMut(&[u8]),
    {
        let mut scan = self.pos;
        loop {
            let start = self.pos;
            if self.buf.len() >= start + 3
                && &self.buf[start..start + 3] == b".\r\n"
            {
                self.pos = start + 3;
                return Ok(3);
            }
            let search_from = scan.saturating_sub(4).max(start);
            if let Some(rel) = find_dot_term(&self.buf[search_from..])
            {
                let term_at = search_from + rel;
                let content_end = term_at + 2;
                let consumed = (term_at + 5 - start) as u64;
                visit_unstuffed_lines(
                    &self.buf[start..content_end],
                    &mut visit,
                );
                self.pos = term_at + 5;
                self.compact_if_needed();
                return Ok(consumed);
            }
            scan = self.buf.len();
            self.read_more().await?;
        }
    }

    /// Read one dot-terminated multiline block in linear time and
    /// return exact dot-unstuffed raw RFC 5322 bytes (CRLF intact)
    /// plus total wire bytes consumed.
    async fn read_multiline_unstuffed(
        &mut self,
    ) -> Result<(Vec<u8>, u64), NntpError> {
        let mut scan = self.pos;
        loop {
            let start = self.pos;
            if self.buf.len() >= start + 3
                && &self.buf[start..start + 3] == b".\r\n"
            {
                self.pos = start + 3;
                return Ok((Vec::new(), 3));
            }
            let search_from = scan.saturating_sub(4).max(start);
            if let Some(rel) = find_dot_term(&self.buf[search_from..])
            {
                let term_at = search_from + rel;
                let content_end = term_at + 2;
                let consumed = (term_at + 5 - start) as u64;
                let raw =
                    unstuff_raw_block(&self.buf[start..content_end]);
                self.pos = term_at + 5;
                self.compact_if_needed();
                return Ok((raw, consumed));
            }
            scan = self.buf.len();
            self.read_more().await?;
        }
    }
}

impl NntpConn<ReadOnly> {
    /// Connect to `endpoint` in strict read-only mode, negotiate
    /// `MODE READER`, `CAPABILITIES`, and `LIST OVERVIEW.FMT`.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if TCP connect, handshake, or protocol
    /// validation fails.
    pub async fn connect_readonly(
        endpoint: impl Into<String>,
    ) -> Result<Self, NntpError> {
        let ep = endpoint.into();
        let stream = TcpStream::connect(&ep).await?;
        stream.set_nodelay(true)?;
        enable_quickack(&stream);

        let mut conn = Self {
            endpoint: ep,
            stream,
            buf: Vec::with_capacity(READ_CHUNK_BYTES),
            pos: 0,
            caps: Capabilities::default(),
            audit: VerbAudit::default(),
            _mode: PhantomData,
        };

        // 1. Read server greeting banner (200 or 201).
        let (code, line, _) = conn.read_status_line().await?;
        if code != 200 && code != 201 {
            return Err(NntpError::Protocol { code, line });
        }

        // 2. Switch from transit mode to NNRP reader mode.
        conn.send_readonly_one("MODE READER").await?;
        let (mcode, mline, _) = conn.read_status_line().await?;
        if mcode != 200 && mcode != 201 && mcode != 500 {
            return Err(NntpError::Protocol {
                code: mcode,
                line: mline,
            });
        }

        // 3. Query CAPABILITIES.
        conn.send_readonly_one("CAPABILITIES").await?;
        let (ccode, _cline, _) = conn.read_status_line().await?;
        if ccode == 101 {
            let mut cap_lines = Vec::new();
            conn.read_multiline_lines(|l| {
                cap_lines
                    .push(String::from_utf8_lossy(l).into_owned());
            })
            .await?;
            parse_capabilities(&cap_lines, &mut conn.caps);
        } else {
            // Legacy server without CAPABILITIES: assume OVER/HDR.
            conn.caps.has_over = true;
            conn.caps.has_hdr = true;
            conn.caps.has_reader = true;
        }

        // 4. Preflight LIST OVERVIEW.FMT (§4.2 step 0).
        conn.send_readonly_one("LIST OVERVIEW.FMT").await?;
        let (fcode, _fline, _) = conn.read_status_line().await?;
        if fcode == 215 {
            let mut strs = Vec::new();
            conn.read_multiline_lines(|l| {
                strs.push(String::from_utf8_lossy(l).into_owned());
            })
            .await?;
            conn.caps.overview_fmt = OverviewFmt::parse(&strs);
        } else {
            conn.caps.overview_fmt = OverviewFmt::default();
        }

        Ok(conn)
    }

    async fn send_readonly_one(
        &mut self,
        cmd: &str,
    ) -> Result<(), NntpError> {
        validate_readonly_command(cmd)?;
        self.audit.record(cmd);
        let mut wire = Vec::with_capacity(cmd.len() + 2);
        wire.extend_from_slice(cmd.as_bytes());
        wire.extend_from_slice(b"\r\n");
        self.stream.write_all(&wire).await?;
        Ok(())
    }

    async fn send_readonly_batch(
        &mut self,
        cmds: &[String],
    ) -> Result<(), NntpError> {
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
        self.stream.write_all(&wire).await?;
        Ok(())
    }

    /// List active newsgroups via `LIST ACTIVE`.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O or protocol failure.
    pub async fn list_active(
        &mut self,
    ) -> Result<Vec<ActiveGroup>, NntpError> {
        self.send_readonly_one("LIST ACTIVE").await?;
        let (code, line, _) = self.read_status_line().await?;
        if code != 215 {
            return Err(NntpError::Protocol { code, line });
        }
        let mut groups = Vec::new();
        self.read_multiline_lines(|l| {
            let text = String::from_utf8_lossy(l);
            let mut parts = text.split_ascii_whitespace();
            let Some(name) = parts.next() else {
                return;
            };
            let Some(high) =
                parts.next().and_then(|s| s.parse::<u64>().ok())
            else {
                return;
            };
            let Some(low) =
                parts.next().and_then(|s| s.parse::<u64>().ok())
            else {
                return;
            };
            let status = parts.next().unwrap_or("y").to_owned();
            groups.push(ActiveGroup {
                name: name.to_owned(),
                high,
                low,
                status,
            });
        })
        .await?;
        Ok(groups)
    }

    /// Select a newsgroup via `GROUP <group>`.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if the group does not exist (`411`) or
    /// I/O fails.
    pub async fn select_group(
        &mut self,
        group: &str,
    ) -> Result<GroupInfo, NntpError> {
        let cmd = format!("GROUP {group}");
        self.send_readonly_one(&cmd).await?;
        let (code, line, _) = self.read_status_line().await?;
        if code != 211 {
            return Err(NntpError::Protocol { code, line });
        }
        let mut parts = line.split_ascii_whitespace();
        let _code = parts.next();
        let count = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let low = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        let high = parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        Ok(GroupInfo {
            name: group.to_owned(),
            count,
            low,
            high,
        })
    }

    /// Fetch overview records for `ranges` using pipelined `OVER`
    /// (up to `max_in_flight` commands in flight, capped at 64),
    /// automatically falling back to pipelined `HDR` over declared
    /// `OVERVIEW.FMT` fields if `OVER` is unsupported (`500`).
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O or unrecoverable protocol error.
    pub async fn fetch_overviews(
        &mut self,
        ranges: &[(u32, u32)],
        max_in_flight: usize,
    ) -> Result<OverBatchOutput, NntpError> {
        if ranges.is_empty() {
            return Ok(OverBatchOutput::default());
        }
        if !self.caps.has_over {
            return self
                .hdr_overviews_pipelined(ranges, max_in_flight)
                .await;
        }
        match self.over_pipelined(ranges, max_in_flight).await {
            Ok(out) => Ok(out),
            Err(NntpError::OverUnsupported) => {
                self.caps.has_over = false;
                self.hdr_overviews_pipelined(ranges, max_in_flight)
                    .await
            }
            Err(err) => Err(err),
        }
    }

    /// Execute pipelined `OVER a-b` commands for `ranges`.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError::OverUnsupported`] if the server replies
    /// `500` or `501`, or [`NntpError`] on I/O or protocol failure.
    pub async fn over_pipelined(
        &mut self,
        ranges: &[(u32, u32)],
        max_in_flight: usize,
    ) -> Result<OverBatchOutput, NntpError> {
        let window = max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);
        let mut out = OverBatchOutput::default();
        let fmt = self.caps.overview_fmt.clone();

        for chunk in ranges.chunks(window) {
            let cmds: Vec<String> = chunk
                .iter()
                .map(|&(lo, hi)| format!("OVER {lo}-{hi}"))
                .collect();
            self.send_readonly_batch(&cmds).await?;

            let mut over_unsupported = false;
            for _ in chunk {
                let (code, line, slen) =
                    self.read_status_line().await?;
                out.wire_bytes += slen;
                match code {
                    224 => {
                        let mlen = self
                            .read_multiline_lines(|l| {
                                if let Some(ov) =
                                    parse_over_line(l, &fmt)
                                {
                                    out.rows.push(ov);
                                }
                            })
                            .await?;
                        out.wire_bytes += mlen;
                    }
                    420 | 423 => {
                        // Empty range or no articles in range.
                    }
                    500 | 501 => {
                        over_unsupported = true;
                    }
                    _ => {
                        return Err(NntpError::Protocol {
                            code,
                            line,
                        });
                    }
                }
            }
            if over_unsupported {
                return Err(NntpError::OverUnsupported);
            }
        }

        Ok(out)
    }

    /// Fetch a single overview/header field across `ranges` via
    /// pipelined `HDR <field> a-b` (used for §4.4 numbering-reset
    /// `HDR Message-ID` remapping and `500` `OVER` fallback).
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O or protocol error.
    pub async fn hdr_field_pipelined(
        &mut self,
        field: &str,
        ranges: &[(u32, u32)],
        max_in_flight: usize,
    ) -> Result<(Vec<(u32, String)>, u64), NntpError> {
        let window = max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);
        let mut pairs = Vec::new();
        let mut wire_bytes = 0u64;

        for chunk in ranges.chunks(window) {
            let cmds: Vec<String> = chunk
                .iter()
                .map(|&(lo, hi)| format!("HDR {field} {lo}-{hi}"))
                .collect();
            self.send_readonly_batch(&cmds).await?;

            for _ in chunk {
                let (code, line, slen) =
                    self.read_status_line().await?;
                wire_bytes += slen;
                match code {
                    225 => {
                        let mlen = self
                            .read_multiline_lines(|l| {
                                if let Some((num, val)) =
                                    parse_hdr_line(l)
                                {
                                    pairs.push((num, val));
                                }
                            })
                            .await?;
                        wire_bytes += mlen;
                    }
                    420 | 423 => {}
                    _ => {
                        return Err(NntpError::Protocol {
                            code,
                            line,
                        });
                    }
                }
            }
        }

        Ok((pairs, wire_bytes))
    }

    /// Fallback overview fetch using pipelined `HDR` exclusively for
    /// fields declared in `LIST OVERVIEW.FMT` (never requests missing
    /// fields such as undeclared `Xref`).
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O or protocol error.
    pub async fn hdr_overviews_pipelined(
        &mut self,
        ranges: &[(u32, u32)],
        max_in_flight: usize,
    ) -> Result<OverBatchOutput, NntpError> {
        let fields: Vec<String> = self
            .caps
            .overview_fmt
            .fallback_hdr_fields()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut by_num: BTreeMap<u32, RawOverview> = BTreeMap::new();
        let mut wire_bytes = 0u64;

        for field in &fields {
            let (pairs, nb) = self
                .hdr_field_pipelined(field, ranges, max_in_flight)
                .await?;
            wire_bytes += nb;
            let key = field.to_ascii_lowercase();
            for (num, val) in pairs {
                let entry = by_num.entry(num).or_insert_with(|| {
                    RawOverview {
                        num,
                        subject: String::new(),
                        from: String::new(),
                        date: String::new(),
                        message_id: String::new(),
                        references: String::new(),
                        bytes: None,
                        lines: None,
                        xref: None,
                    }
                });
                match key.as_str() {
                    "subject" => entry.subject = val,
                    "from" => entry.from = val,
                    "date" => entry.date = val,
                    "message-id" => entry.message_id = val,
                    "references" => entry.references = val,
                    ":bytes" | "bytes" => {
                        entry.bytes = val.trim().parse::<i64>().ok();
                    }
                    ":lines" | "lines" => {
                        entry.lines = val.trim().parse::<i64>().ok();
                    }
                    "xref" if !val.is_empty() => {
                        entry.xref = Some(val);
                    }
                    _ => {}
                }
            }
        }

        Ok(OverBatchOutput {
            rows: by_num.into_values().collect(),
            wire_bytes,
            used_hdr_fallback: true,
        })
    }

    /// Fetch full raw RFC 5322 articles by article number in the
    /// currently selected group using pipelined `ARTICLE <num>`
    /// waves (default 400 per wave, capped 1..=500).
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O or unexpected protocol status.
    pub async fn article_by_num_pipelined(
        &mut self,
        nums: &[u32],
        batch_size: usize,
    ) -> Result<Vec<(u32, ArticleResult)>, NntpError> {
        if nums.is_empty() {
            return Ok(Vec::new());
        }
        let window = batch_size.clamp(1, 500);
        let mut out = Vec::with_capacity(nums.len());

        for chunk in nums.chunks(window) {
            let cmds: Vec<String> = chunk
                .iter()
                .map(|&n| format!("ARTICLE {n}"))
                .collect();
            self.send_readonly_batch(&cmds).await?;

            for &num in chunk {
                let (code, line, slen) =
                    self.read_status_line().await?;
                match code {
                    220 => {
                        let (raw, mlen) =
                            self.read_multiline_unstuffed().await?;
                        out.push((
                            num,
                            ArticleResult::Found {
                                raw,
                                wire_bytes: slen + mlen,
                            },
                        ));
                    }
                    420 | 423 | 430 => {
                        out.push((
                            num,
                            ArticleResult::NotFound {
                                code,
                                wire_bytes: slen,
                            },
                        ));
                    }
                    _ => {
                        return Err(NntpError::Protocol {
                            code,
                            line,
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    /// Fetch one raw RFC 5322 article by `Message-ID`
    /// (`ARTICLE <mid>`).
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on malformed ID, I/O, or protocol error.
    pub async fn article_by_mid(
        &mut self,
        mid: &str,
    ) -> Result<ArticleResult, NntpError> {
        let bracketed = format_bracketed_mid(mid)?;
        let cmd = format!("ARTICLE {bracketed}");
        self.send_readonly_one(&cmd).await?;
        let (code, line, slen) = self.read_status_line().await?;
        match code {
            220 => {
                let (raw, mlen) =
                    self.read_multiline_unstuffed().await?;
                Ok(ArticleResult::Found {
                    raw,
                    wire_bytes: slen + mlen,
                })
            }
            423 | 430 => Ok(ArticleResult::NotFound {
                code,
                wire_bytes: slen,
            }),
            _ => Err(NntpError::Protocol { code, line }),
        }
    }

    /// Fetch multiple raw RFC 5322 articles by `Message-ID` in
    /// pipelined waves (e.g. one RTT per depth level during `heal`).
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on malformed ID, I/O, or protocol error.
    pub async fn article_by_mid_pipelined(
        &mut self,
        mids: &[String],
        max_in_flight: usize,
    ) -> Result<Vec<(String, ArticleResult)>, NntpError> {
        if mids.is_empty() {
            return Ok(Vec::new());
        }
        let window = max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);
        let mut out = Vec::with_capacity(mids.len());

        for chunk in mids.chunks(window) {
            let mut cmds = Vec::with_capacity(chunk.len());
            for mid in chunk {
                let b = format_bracketed_mid(mid)?;
                cmds.push(format!("ARTICLE {b}"));
            }
            self.send_readonly_batch(&cmds).await?;

            for mid in chunk {
                let (code, line, slen) =
                    self.read_status_line().await?;
                match code {
                    220 => {
                        let (raw, mlen) =
                            self.read_multiline_unstuffed().await?;
                        out.push((
                            mid.clone(),
                            ArticleResult::Found {
                                raw,
                                wire_bytes: slen + mlen,
                            },
                        ));
                    }
                    423 | 430 => {
                        out.push((
                            mid.clone(),
                            ArticleResult::NotFound {
                                code,
                                wire_bytes: slen,
                            },
                        ));
                    }
                    _ => {
                        return Err(NntpError::Protocol {
                            code,
                            line,
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    /// Gracefully send `QUIT` and return the session verb audit.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if writing `QUIT` fails.
    pub async fn quit(mut self) -> Result<VerbAudit, NntpError> {
        let _ = self.send_readonly_one("QUIT").await;
        let _ = self.read_status_line().await;
        Ok(self.audit)
    }
}

fn format_bracketed_mid(raw: &str) -> Result<String, NntpError> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(trimmed)
        .trim();
    if inner.is_empty()
        || inner.bytes().any(|b| {
            b == b'<' || b == b'>' || b.is_ascii_whitespace()
        })
    {
        return Err(NntpError::MalformedCommand);
    }
    Ok(format!("<{inner}>"))
}

fn unstuff_raw_block(raw: &[u8]) -> Vec<u8> {
    let has_stuffed = raw.starts_with(b"..")
        || raw.windows(4).any(|w| w == b"\r\n..");
    if !has_stuffed {
        return raw.to_vec();
    }
    let mut out = Vec::with_capacity(raw.len());
    let mut start = 0usize;
    while start < raw.len() {
        let end = find_crlf(&raw[start..])
            .map_or(raw.len(), |rel| start + rel);
        let mut line = &raw[start..end];
        if line.starts_with(b"..") {
            line = &line[1..];
        }
        out.extend_from_slice(line);
        if end + 2 <= raw.len() {
            out.extend_from_slice(b"\r\n");
            start = end + 2;
        } else {
            start = raw.len();
        }
    }
    out
}

fn find_crlf(hay: &[u8]) -> Option<usize> {
    let mut i = 0usize;
    let end = hay.len().saturating_sub(1);
    while i < end {
        if hay[i] == b'\r' && hay[i + 1] == b'\n' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_dot_term(hay: &[u8]) -> Option<usize> {
    if hay.len() < 5 {
        return None;
    }
    let mut i = 2usize;
    let limit = hay.len() - 2;
    while i < limit {
        if hay[i] == b'.'
            && hay[i - 2] == b'\r'
            && hay[i - 1] == b'\n'
            && hay[i + 1] == b'\r'
            && hay[i + 2] == b'\n'
        {
            return Some(i - 2);
        }
        i += 1;
    }
    None
}

fn parse_status_code(line: &str) -> Result<u16, NntpError> {
    let prefix =
        line.get(0..3).ok_or_else(|| NntpError::Protocol {
            code: 0,
            line: line.to_owned(),
        })?;
    prefix.parse::<u16>().map_err(|_| NntpError::Protocol {
        code: 0,
        line: line.to_owned(),
    })
}

fn visit_unstuffed_lines<F: FnMut(&[u8])>(raw: &[u8], visit: &mut F) {
    let mut start = 0usize;
    while start < raw.len() {
        let end = find_crlf(&raw[start..])
            .map_or(raw.len(), |rel| start + rel);
        let mut line = &raw[start..end];
        if line.starts_with(b"..") {
            line = &line[1..];
        }
        visit(line);
        start = if end + 2 <= raw.len() {
            end + 2
        } else {
            raw.len()
        };
    }
}

fn parse_hdr_line(line: &[u8]) -> Option<(u32, String)> {
    let split = line
        .iter()
        .position(|&b| b == b' ' || b == b'\t')
        .unwrap_or(line.len());
    let num = std::str::from_utf8(&line[..split])
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()?;
    let rest = if split < line.len() {
        &line[split + 1..]
    } else {
        b""
    };
    Some((num, String::from_utf8_lossy(rest).into_owned()))
}

fn parse_capabilities(lines: &[String], caps: &mut Capabilities) {
    for l in lines {
        let text = l.trim().to_owned();
        if text.is_empty() {
            continue;
        }
        let mut parts = text.split_ascii_whitespace();
        let Some(head) = parts.next() else {
            continue;
        };
        match head.to_ascii_uppercase().as_str() {
            "IMPLEMENTATION" => {
                let rest: Vec<&str> = parts.collect();
                if !rest.is_empty() {
                    caps.implementation = Some(rest.join(" "));
                }
            }
            "OVER" => caps.has_over = true,
            "HDR" => caps.has_hdr = true,
            "READER" => caps.has_reader = true,
            "LIST" => {
                for tok in parts {
                    if tok.eq_ignore_ascii_case("OVERVIEW.FMT") {
                        caps.has_list_overview_fmt = true;
                    }
                }
            }
            _ => {}
        }
        caps.raw.push(text);
    }
}
