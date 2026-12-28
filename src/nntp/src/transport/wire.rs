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

//! Low-level NNTP wire framing, `TCP_QUICKACK`, dot-unstuffing, and
//! response parsing helpers.

use zeroize::Zeroize;

use super::{
    COMPACT_THRESHOLD_BYTES, Capabilities, MAX_MULTILINE_BYTES,
    MAX_STATUS_LINE_BYTES, NntpConn, READ_CHUNK_BYTES,
};
use crate::platform::enable_quickack;
use crate::{Mode, NntpError};

impl<M: Mode> NntpConn<M> {
    pub(super) fn arm_quickack(&self) {
        if let Some(tcp) = self.stream.tcp_ref() {
            enable_quickack(tcp);
        }
    }

    pub(super) fn compact_if_needed(&mut self) {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= COMPACT_THRESHOLD_BYTES {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    pub(super) async fn read_more(
        &mut self,
    ) -> Result<usize, NntpError> {
        if self.deflate.is_some() {
            return self.read_more_deflate().await;
        }
        self.arm_quickack();
        let read_res = tokio::time::timeout(
            self.io_timeout,
            self.stream.read(&mut self.read_scratch),
        )
        .await;
        let n = match read_res {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                self.poisoned = true;
                return Err(NntpError::Io(e));
            }
            Err(_) => {
                self.poisoned = true;
                return Err(NntpError::Timeout);
            }
        };
        self.arm_quickack();
        if n == 0 {
            self.poisoned = true;
            return Err(NntpError::UnexpectedEof);
        }
        self.buf.extend_from_slice(&self.read_scratch[..n]);
        Ok(n)
    }

    pub(super) async fn read_more_deflate(
        &mut self,
    ) -> Result<usize, NntpError> {
        loop {
            if let Some(codec) = self.deflate.as_mut() {
                match codec
                    .inflate_step(&mut self.buf, READ_CHUNK_BYTES)
                {
                    Ok(n) if n > 0 => return Ok(n),
                    Ok(_) => {}
                    Err(err) => {
                        self.poisoned = true;
                        return Err(err);
                    }
                }
            }

            self.arm_quickack();
            let Some(codec) = self.deflate.as_mut() else {
                return Err(NntpError::ConnectionPoisoned);
            };
            let read_res = tokio::time::timeout(
                self.io_timeout,
                self.stream.read(&mut codec.read_scratch),
            )
            .await;
            let n = match read_res {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    self.poisoned = true;
                    return Err(NntpError::Io(e));
                }
                Err(_) => {
                    self.poisoned = true;
                    return Err(NntpError::Timeout);
                }
            };
            self.arm_quickack();
            if n == 0 {
                self.poisoned = true;
                return Err(NntpError::UnexpectedEof);
            }
            if let Some(codec) = self.deflate.as_mut() {
                codec
                    .raw_in
                    .extend_from_slice(&codec.read_scratch[..n]);
            }
        }
    }

    pub(super) async fn write_wire(
        &mut self,
        plain: &[u8],
    ) -> Result<(), NntpError> {
        let mut compressed_opt =
            if let Some(codec) = self.deflate.as_mut() {
                match codec.compress_sync(plain) {
                    Ok(buf) => Some(buf),
                    Err(err) => {
                        self.poisoned = true;
                        return Err(err);
                    }
                }
            } else {
                None
            };
        let payload = compressed_opt.as_deref().unwrap_or(plain);
        let res = tokio::time::timeout(
            self.io_timeout,
            self.stream.write_all_and_flush(payload),
        )
        .await;
        if let Some(mut c) = compressed_opt.take() {
            c.zeroize();
        }
        match res {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => {
                self.poisoned = true;
                Err(NntpError::Io(e))
            }
            Err(_) => {
                self.poisoned = true;
                Err(NntpError::Timeout)
            }
        }
    }

    /// Read one CRLF-terminated status line in linear time.
    pub(super) async fn read_status_line(
        &mut self,
    ) -> Result<(u16, String, u64), NntpError> {
        self.compact_if_needed();
        let mut scan = self.pos;
        loop {
            if let Some(rel) = find_crlf(&self.buf[scan..]) {
                let end = scan + rel;
                let line_bytes = end + 2 - self.pos;
                if line_bytes > MAX_STATUS_LINE_BYTES {
                    self.poisoned = true;
                    return Err(NntpError::ResponseTooLarge {
                        limit: MAX_STATUS_LINE_BYTES,
                    });
                }
                let bytes_len = line_bytes as u64;
                let line =
                    String::from_utf8_lossy(&self.buf[self.pos..end])
                        .into_owned();
                self.pos = end + 2;
                let code =
                    parse_status_code(&line).inspect_err(|_| {
                        self.poisoned = true;
                    })?;
                return Ok((code, line, bytes_len));
            }
            if self.buf.len() - self.pos > MAX_STATUS_LINE_BYTES {
                self.poisoned = true;
                return Err(NntpError::ResponseTooLarge {
                    limit: MAX_STATUS_LINE_BYTES,
                });
            }
            scan = self.buf.len().saturating_sub(1);
            self.read_more().await?;
        }
    }

    /// Read one dot-terminated multiline block in linear time without
    /// copying the payload, invoking `visit` on each dot-unstuffed
    /// line and returning total wire bytes consumed.
    pub(super) async fn read_multiline_lines<F>(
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
                let consumed_len = term_at + 5 - start;
                if consumed_len > MAX_MULTILINE_BYTES {
                    self.poisoned = true;
                    return Err(NntpError::ResponseTooLarge {
                        limit: MAX_MULTILINE_BYTES,
                    });
                }
                let consumed = consumed_len as u64;
                visit_unstuffed_lines(
                    &self.buf[start..content_end],
                    &mut visit,
                );
                self.pos = term_at + 5;
                self.compact_if_needed();
                return Ok(consumed);
            }
            if self.buf.len() - start > MAX_MULTILINE_BYTES {
                self.poisoned = true;
                return Err(NntpError::ResponseTooLarge {
                    limit: MAX_MULTILINE_BYTES,
                });
            }
            scan = self.buf.len();
            self.read_more().await?;
        }
    }

    /// Read one dot-terminated multiline block in linear time and
    /// return exact dot-unstuffed raw RFC 5322 bytes (CRLF intact)
    /// plus total wire bytes consumed.
    pub(super) async fn read_multiline_unstuffed(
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
                let consumed_len = term_at + 5 - start;
                if consumed_len > MAX_MULTILINE_BYTES {
                    self.poisoned = true;
                    return Err(NntpError::ResponseTooLarge {
                        limit: MAX_MULTILINE_BYTES,
                    });
                }
                let consumed = consumed_len as u64;
                let raw =
                    unstuff_raw_block(&self.buf[start..content_end]);
                self.pos = term_at + 5;
                self.compact_if_needed();
                return Ok((raw, consumed));
            }
            if self.buf.len() - start > MAX_MULTILINE_BYTES {
                self.poisoned = true;
                return Err(NntpError::ResponseTooLarge {
                    limit: MAX_MULTILINE_BYTES,
                });
            }
            scan = self.buf.len();
            self.read_more().await?;
        }
    }
}

pub(super) fn validate_token_arg(arg: &str) -> Result<(), NntpError> {
    if arg.is_empty() || arg.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err(NntpError::MalformedCommand);
    }
    Ok(())
}

pub(super) fn format_bracketed_mid(
    raw: &str,
) -> Result<String, NntpError> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .unwrap_or(trimmed)
        .trim();
    if inner.is_empty()
        || inner
            .bytes()
            .any(|b| b == b'<' || b == b'>' || b <= 0x20 || b == 0x7f)
    {
        return Err(NntpError::MalformedCommand);
    }
    Ok(format!("<{inner}>"))
}

pub(super) fn unstuff_raw_block(raw: &[u8]) -> Vec<u8> {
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

pub(super) fn find_crlf(hay: &[u8]) -> Option<usize> {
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

pub(super) fn find_dot_term(hay: &[u8]) -> Option<usize> {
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

pub(super) fn parse_status_code(
    line: &str,
) -> Result<u16, NntpError> {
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

pub(super) fn visit_unstuffed_lines<F: FnMut(&[u8])>(
    raw: &[u8],
    visit: &mut F,
) {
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

pub(super) fn parse_hdr_line(line: &[u8]) -> Option<(u32, String)> {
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

pub(super) fn split_host_port(
    endpoint: &str,
) -> Result<(String, u16), NntpError> {
    let trimmed = endpoint.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((host, port_part)) = rest.split_once("]:") else {
            return Err(NntpError::MalformedCommand);
        };
        let port = port_part
            .parse::<u16>()
            .map_err(|_| NntpError::MalformedCommand)?;
        if host.is_empty() || port == 0 {
            return Err(NntpError::MalformedCommand);
        }
        return Ok((host.to_owned(), port));
    }
    let Some((host, port_part)) = trimmed.rsplit_once(':') else {
        return Err(NntpError::MalformedCommand);
    };
    let port = port_part
        .parse::<u16>()
        .map_err(|_| NntpError::MalformedCommand)?;
    if host.is_empty() || port == 0 {
        return Err(NntpError::MalformedCommand);
    }
    Ok((host.to_owned(), port))
}

pub(super) fn parse_capabilities(
    lines: &[String],
    caps: &mut Capabilities,
) {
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
            "STARTTLS" => caps.has_starttls = true,
            "COMPRESS" => {
                for tok in parts {
                    if tok.eq_ignore_ascii_case("DEFLATE") {
                        caps.has_compress_deflate = true;
                    }
                }
            }
            "AUTHINFO" => {
                for tok in parts {
                    if tok.eq_ignore_ascii_case("USER") {
                        caps.has_authinfo_user = true;
                    }
                }
            }
            "SASL" => {
                for tok in parts {
                    caps.sasl_mechanisms
                        .push(tok.to_ascii_uppercase());
                }
            }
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
