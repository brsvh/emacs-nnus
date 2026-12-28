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

//! Read-only NNTP protocol commands (`LIST`, `GROUP`, `OVER`, `HDR`,
//! `ARTICLE`, and `QUIT`).

use std::collections::BTreeMap;

use super::wire::{
    format_bracketed_mid, parse_hdr_line, validate_token_arg,
};
use super::{
    ActiveGroup, ArticleResult, Capabilities, GroupInfo,
    MAX_IN_FLIGHT_DEFAULT, NewsgroupDescription, NntpConn,
    OverBatchOutput, VerbAudit,
};
use crate::overview::{RawOverview, parse_over_line};
use crate::{NntpError, ReadOnly};

impl NntpConn<ReadOnly> {
    /// Re-query `CAPABILITIES` on an open connection to verify wire
    /// liveness and refresh advertised server extensions.
    ///
    /// # Cancellation
    ///
    /// Not reuse-safe if cancelled mid-command: sets the connection's
    /// in-flight dirty flag so [`crate::PooledConn`] discards the
    /// socket on drop instead of returning it to the idle pool.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O, timeout, or protocol failure.
    pub async fn refresh_capabilities(
        &mut self,
    ) -> Result<Capabilities, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        self.in_flight = true;
        let res = self.query_capabilities().await;
        self.in_flight = false;
        let _ = res?;
        Ok(self.caps.clone())
    }

    /// List active newsgroups via `LIST ACTIVE`.
    ///
    /// # Cancellation
    ///
    /// Not reuse-safe if cancelled mid-transfer: leaves the in-flight
    /// dirty flag set so pooled connections are destroyed on drop.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O or protocol failure.
    pub async fn list_active(
        &mut self,
    ) -> Result<Vec<ActiveGroup>, NntpError> {
        self.list_active_wildmat(None).await
    }

    /// List active newsgroups via RFC 3977 `LIST ACTIVE [wildmat]`.
    ///
    /// # Cancellation
    ///
    /// Not reuse-safe if cancelled mid-transfer: leaves the in-flight
    /// dirty flag set so pooled connections are destroyed on drop.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on invalid wildmat argument, I/O error,
    /// or non-`215` status response.
    pub async fn list_active_wildmat(
        &mut self,
        wildmat: Option<&str>,
    ) -> Result<Vec<ActiveGroup>, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        let cmd = match wildmat.map(str::trim) {
            Some(pat) if !pat.is_empty() => {
                if pat.bytes().any(|b| b <= 0x20 || b == 0x7f) {
                    return Err(NntpError::MalformedCommand);
                }
                format!("LIST ACTIVE {pat}")
            }
            _ => "LIST ACTIVE".to_owned(),
        };
        self.in_flight = true;
        self.send_readonly_one(&cmd).await?;
        let (mut code, mut line, _) = self.read_status_line().await?;
        if code == 480 && self.handle_on_demand_480().await? {
            self.send_readonly_one(&cmd).await?;
            let (rc, rl, _) = self.read_status_line().await?;
            code = rc;
            line = rl;
        }
        if code != 215 {
            self.in_flight = false;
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
        self.in_flight = false;
        Ok(groups)
    }

    /// Fetch newsgroup descriptions via RFC 3977 §7.6.6
    /// `LIST NEWSGROUPS [wildmat]`.
    ///
    /// Never issues non-whitelisted legacy `XGTITLE` on a
    /// [`ReadOnly`] connection.
    ///
    /// # Cancellation
    ///
    /// Not reuse-safe if cancelled mid-transfer: leaves the in-flight
    /// dirty flag set so pooled connections are destroyed on drop.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on invalid wildmat argument, I/O error,
    /// or non-`215` status response.
    pub async fn list_newsgroups(
        &mut self,
        wildmat: Option<&str>,
    ) -> Result<Vec<NewsgroupDescription>, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        let cmd = match wildmat {
            Some(pat) => {
                validate_token_arg(pat)?;
                format!("LIST NEWSGROUPS {pat}")
            }
            None => "LIST NEWSGROUPS".to_owned(),
        };
        self.in_flight = true;
        self.send_readonly_one(&cmd).await?;
        let (mut code, mut line, _) = self.read_status_line().await?;
        if code == 480 && self.handle_on_demand_480().await? {
            self.send_readonly_one(&cmd).await?;
            let (rc, rl, _) = self.read_status_line().await?;
            code = rc;
            line = rl;
        }
        if code != 215 {
            self.in_flight = false;
            return Err(NntpError::Protocol { code, line });
        }
        let mut out = Vec::new();
        self.read_multiline_lines(|raw| {
            let text = String::from_utf8_lossy(raw);
            let trimmed = text.trim_start_matches([' ', '\t']);
            if trimmed.is_empty() {
                return;
            }
            let (name, desc) = match trimmed.find([' ', '\t']) {
                Some(idx) => (&trimmed[..idx], trimmed[idx..].trim()),
                None => (trimmed, ""),
            };
            if !name.is_empty() {
                out.push(NewsgroupDescription {
                    name: name.to_owned(),
                    description: desc.to_owned(),
                });
            }
        })
        .await?;
        self.in_flight = false;
        Ok(out)
    }

    /// Select a newsgroup via `GROUP <group>`.
    ///
    /// # Cancellation
    ///
    /// Not reuse-safe if cancelled mid-command: leaves the in-flight
    /// dirty flag set so pooled connections are destroyed on drop.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if the group does not exist (`411`) or
    /// I/O fails.
    pub async fn select_group(
        &mut self,
        group: &str,
    ) -> Result<GroupInfo, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        validate_token_arg(group)?;
        let cmd = format!("GROUP {group}");
        self.in_flight = true;
        self.send_readonly_one(&cmd).await?;
        let (mut code, mut line, _) = self.read_status_line().await?;
        if code == 480 && self.handle_on_demand_480().await? {
            self.send_readonly_one(&cmd).await?;
            let (rc, rl, _) = self.read_status_line().await?;
            code = rc;
            line = rl;
        }
        if code != 211 {
            self.in_flight = false;
            return Err(NntpError::Protocol { code, line });
        }
        self.in_flight = false;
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
    /// # Cancellation
    ///
    /// Not reuse-safe if cancelled mid-pipeline: leaves the in-flight
    /// dirty flag set so pooled connections are destroyed on drop.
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
    /// # Cancellation
    ///
    /// Not reuse-safe if cancelled mid-pipeline: leaves the in-flight
    /// dirty flag set so pooled connections are destroyed on drop.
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
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        let window = max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);
        let mut out = OverBatchOutput::default();
        let fmt = self.caps.overview_fmt.clone();

        for chunk in ranges.chunks(window) {
            let cmds: Vec<String> = chunk
                .iter()
                .map(|&(lo, hi)| format!("OVER {lo}-{hi}"))
                .collect();
            self.in_flight = true;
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
                        self.poisoned = true;
                        return Err(NntpError::Protocol {
                            code,
                            line,
                        });
                    }
                }
            }
            self.in_flight = false;
            if over_unsupported {
                return Err(NntpError::OverUnsupported);
            }
        }

        Ok(out)
    }

    /// Fetch a single overview/header field across `ranges` via
    /// pipelined `HDR <field> a-b` (used for numbering-reset
    /// `HDR Message-ID` remapping and `500` `OVER` fallback).
    ///
    /// # Cancellation
    ///
    /// Not reuse-safe if cancelled mid-pipeline: leaves the in-flight
    /// dirty flag set so pooled connections are destroyed on drop.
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
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        validate_token_arg(field)?;
        let window = max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);
        let mut pairs = Vec::new();
        let mut wire_bytes = 0u64;

        for chunk in ranges.chunks(window) {
            let cmds: Vec<String> = chunk
                .iter()
                .map(|&(lo, hi)| format!("HDR {field} {lo}-{hi}"))
                .collect();
            self.in_flight = true;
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
                    420 | 423 | 430 => {}
                    _ => {
                        self.poisoned = true;
                        return Err(NntpError::Protocol {
                            code,
                            line,
                        });
                    }
                }
            }
            self.in_flight = false;
        }

        Ok((pairs, wire_bytes))
    }

    /// Fallback overview fetch using pipelined `HDR` exclusively for
    /// fields declared in `LIST OVERVIEW.FMT` (never requests missing
    /// fields such as undeclared `Xref`).
    ///
    /// # Cancellation
    ///
    /// Not reuse-safe if cancelled mid-pipeline: leaves the in-flight
    /// dirty flag set so pooled connections are destroyed on drop.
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
    /// # Cancellation
    ///
    /// Not reuse-safe if cancelled mid-wave: leaves the in-flight
    /// dirty flag set so pooled connections are destroyed on drop.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on I/O or unexpected protocol status.
    pub async fn article_by_num_pipelined(
        &mut self,
        nums: &[u32],
        batch_size: usize,
    ) -> Result<Vec<(u32, ArticleResult)>, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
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
            self.in_flight = true;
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
                        self.poisoned = true;
                        return Err(NntpError::Protocol {
                            code,
                            line,
                        });
                    }
                }
            }
            self.in_flight = false;
        }
        Ok(out)
    }

    /// Fetch one raw RFC 5322 article by `Message-ID`
    /// (`ARTICLE <mid>`).
    ///
    /// # Cancellation
    ///
    /// Not reuse-safe if cancelled mid-transfer: leaves the in-flight
    /// dirty flag set so pooled connections are destroyed on drop.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on malformed ID, I/O, or protocol error.
    pub async fn article_by_mid(
        &mut self,
        mid: &str,
    ) -> Result<ArticleResult, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
        let bracketed = format_bracketed_mid(mid)?;
        let cmd = format!("ARTICLE {bracketed}");
        self.in_flight = true;
        self.send_readonly_one(&cmd).await?;
        let (mut code, mut line, mut slen) =
            self.read_status_line().await?;
        if code == 480 && self.handle_on_demand_480().await? {
            self.send_readonly_one(&cmd).await?;
            let (rc, rl, rs) = self.read_status_line().await?;
            code = rc;
            line = rl;
            slen = rs;
        }
        match code {
            220 => {
                let (raw, mlen) =
                    self.read_multiline_unstuffed().await?;
                self.in_flight = false;
                Ok(ArticleResult::Found {
                    raw,
                    wire_bytes: slen + mlen,
                })
            }
            420 | 423 | 430 => {
                self.in_flight = false;
                Ok(ArticleResult::NotFound {
                    code,
                    wire_bytes: slen,
                })
            }
            _ => {
                self.poisoned = true;
                Err(NntpError::Protocol { code, line })
            }
        }
    }

    /// Fetch multiple raw RFC 5322 articles by `Message-ID` in
    /// pipelined waves (e.g. one RTT per depth level during `refer`).
    ///
    /// # Cancellation
    ///
    /// Not reuse-safe if cancelled mid-wave: leaves the in-flight
    /// dirty flag set so pooled connections are destroyed on drop.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] on malformed ID, I/O, or protocol error.
    pub async fn article_by_mid_pipelined(
        &mut self,
        mids: &[String],
        max_in_flight: usize,
    ) -> Result<Vec<(String, ArticleResult)>, NntpError> {
        if self.is_poisoned() {
            return Err(NntpError::ConnectionPoisoned);
        }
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
            self.in_flight = true;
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
                    420 | 423 | 430 => {
                        out.push((
                            mid.clone(),
                            ArticleResult::NotFound {
                                code,
                                wire_bytes: slen,
                            },
                        ));
                    }
                    _ => {
                        self.poisoned = true;
                        return Err(NntpError::Protocol {
                            code,
                            line,
                        });
                    }
                }
            }
            self.in_flight = false;
        }
        Ok(out)
    }

    /// Gracefully send `QUIT` and return the session verb audit.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: consumes `self`, so dropping mid-`QUIT` simply
    /// closes the underlying socket.
    ///
    /// # Errors
    ///
    /// Returns [`NntpError`] if writing `QUIT` fails.
    pub async fn quit(mut self) -> Result<VerbAudit, NntpError> {
        if !self.is_poisoned() {
            let _ = self.send_readonly_one("QUIT").await;
            let _ = self.read_status_line().await;
        }
        Ok(self.audit)
    }
}
