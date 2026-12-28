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

//! Cancel-safe IMAP wire framing, octet-counted `{N}` literal
//! assembly, and read-only verb whitelist enforcement.

use std::time::Duration;

use zeroize::Zeroize;

use super::{
    COMPACT_THRESHOLD_BYTES, ImapConn, MAX_LINE_BYTES,
    MAX_SEGMENTS_PER_LINE, READ_CHUNK_BYTES,
};
use crate::codec::sexp::{LineSeg, RawImapLine};
use crate::{
    ImapError, MAX_LITERAL_BYTES, Mode, READONLY_ALLOWED_VERBS,
};

impl<M: Mode> ImapConn<M> {
    pub(super) fn compact_if_needed(&mut self) {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= COMPACT_THRESHOLD_BYTES {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    /// Enforce read-only verb whitelisting and record the audited
    /// verb (without arguments or credentials).
    pub(super) fn audit_and_check_verb(
        &mut self,
        verb: &str,
        args_for_peek_check: Option<&str>,
    ) -> Result<(), ImapError> {
        let up = verb.to_ascii_uppercase();
        if M::is_readonly() {
            if !READONLY_ALLOWED_VERBS.contains(&up.as_str()) {
                return Err(ImapError::ForbiddenVerb { verb: up });
            }
            if up == "UID FETCH"
                && let Some(args) = args_for_peek_check
            {
                let args_up = args.to_ascii_uppercase();
                // Reject non-peeking BODY[...] or RFC822 body fetch
                // which would implicitly set \Seen on the server.
                if contains_non_peeking_body(&args_up) {
                    return Err(ImapError::ForbiddenVerb {
                        verb: "UID FETCH BODY (non-PEEK)".to_owned(),
                    });
                }
            }
        }
        self.audit.record(&up);
        Ok(())
    }

    pub(super) async fn read_more_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<usize, ImapError> {
        if self.deflate.is_some() {
            return self.read_more_deflate(timeout).await;
        }
        let read_res = tokio::time::timeout(
            timeout,
            self.stream.read(&mut self.read_scratch),
        )
        .await;
        let n = match read_res {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => {
                self.poisoned = true;
                return Err(ImapError::Io(e));
            }
            Err(_) => {
                self.poisoned = true;
                return Err(ImapError::Timeout);
            }
        };
        if n == 0 {
            self.poisoned = true;
            return Err(ImapError::UnexpectedEof);
        }
        self.buf.extend_from_slice(&self.read_scratch[..n]);
        Ok(n)
    }

    async fn read_more_deflate(
        &mut self,
        timeout: Duration,
    ) -> Result<usize, ImapError> {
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

            let Some(codec) = self.deflate.as_mut() else {
                return Err(ImapError::ConnectionPoisoned);
            };
            let read_res = tokio::time::timeout(
                timeout,
                self.stream.read(&mut codec.read_scratch),
            )
            .await;
            let n = match read_res {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    self.poisoned = true;
                    return Err(ImapError::Io(e));
                }
                Err(_) => {
                    self.poisoned = true;
                    return Err(ImapError::Timeout);
                }
            };
            if n == 0 {
                self.poisoned = true;
                return Err(ImapError::UnexpectedEof);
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
    ) -> Result<(), ImapError> {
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
                Err(ImapError::Io(e))
            }
            Err(_) => {
                self.poisoned = true;
                Err(ImapError::Timeout)
            }
        }
    }

    /// Read one complete logical IMAP response line, transparently
    /// consuming any interleaved `{N}\r\n<N bytes>` literals.
    pub(super) async fn read_response_line(
        &mut self,
    ) -> Result<RawImapLine, ImapError> {
        self.read_response_line_with_timeout(self.io_timeout).await
    }

    pub(super) async fn read_response_line_with_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<RawImapLine, ImapError> {
        let mut segments = Vec::new();
        let mut total_bytes = 0usize;

        loop {
            let line = self.read_crlf_chunk(timeout).await?;
            if let Some((prefix_len, lit_len)) =
                trailing_literal_len(&line)
            {
                if lit_len > MAX_LITERAL_BYTES {
                    self.poisoned = true;
                    return Err(ImapError::ResponseTooLarge {
                        limit: MAX_LITERAL_BYTES,
                    });
                }
                total_bytes = total_bytes
                    .saturating_add(prefix_len)
                    .saturating_add(lit_len);
                if total_bytes > MAX_LITERAL_BYTES + MAX_LINE_BYTES
                    || segments.len() + 2 > MAX_SEGMENTS_PER_LINE
                {
                    self.poisoned = true;
                    return Err(ImapError::ResponseTooLarge {
                        limit: MAX_LITERAL_BYTES,
                    });
                }
                if prefix_len > 0 {
                    segments.push(LineSeg::Text(
                        line[..prefix_len].to_vec(),
                    ));
                }
                let lit =
                    self.read_exact_bytes(lit_len, timeout).await?;
                segments.push(LineSeg::Literal(lit));
                continue;
            }
            if !line.is_empty() || segments.is_empty() {
                segments.push(LineSeg::Text(line));
            }
            self.compact_if_needed();
            return Ok(RawImapLine { segments });
        }
    }

    async fn read_crlf_chunk(
        &mut self,
        timeout: Duration,
    ) -> Result<Vec<u8>, ImapError> {
        self.compact_if_needed();
        let mut scan = self.pos;
        loop {
            if let Some(rel) = find_crlf(&self.buf[scan..]) {
                let end = scan + rel;
                let line_len = end - self.pos;
                if line_len > MAX_LINE_BYTES {
                    self.poisoned = true;
                    return Err(ImapError::ResponseTooLarge {
                        limit: MAX_LINE_BYTES,
                    });
                }
                let out = self.buf[self.pos..end].to_vec();
                self.pos = end + 2;
                return Ok(out);
            }
            if self.buf.len() - self.pos > MAX_LINE_BYTES {
                self.poisoned = true;
                return Err(ImapError::ResponseTooLarge {
                    limit: MAX_LINE_BYTES,
                });
            }
            scan = self.buf.len().saturating_sub(1);
            self.read_more_with_timeout(timeout).await?;
        }
    }

    async fn read_exact_bytes(
        &mut self,
        len: usize,
        timeout: Duration,
    ) -> Result<Vec<u8>, ImapError> {
        while self.buf.len() - self.pos < len {
            self.read_more_with_timeout(timeout).await?;
        }
        let end = self.pos + len;
        let out = self.buf[self.pos..end].to_vec();
        self.pos = end;
        self.compact_if_needed();
        Ok(out)
    }

    /// Return `true` when buffered unread bytes already contain at
    /// least one complete CRLF line (used by `IDLE`).
    pub(super) fn has_buffered_line(&self) -> bool {
        find_crlf(&self.buf[self.pos..]).is_some()
    }
}

fn find_crlf(hay: &[u8]) -> Option<usize> {
    let end = hay.len().saturating_sub(1);
    let mut i = 0usize;
    while i < end {
        if hay[i] == b'\r' && hay[i + 1] == b'\n' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Detect an RFC 3501 `{N}` literal length marker at the end of
/// `line` (strictly outside double-quoted strings).
pub(super) fn trailing_literal_len(
    line: &[u8],
) -> Option<(usize, usize)> {
    if !line.ends_with(b"}") {
        return None;
    }
    let open = line.iter().rposition(|&b| b == b'{')?;
    // Ensure `{` is not inside a double-quoted string.
    let mut in_quotes = false;
    let mut escaped = false;
    for &b in &line[..open] {
        if escaped {
            escaped = false;
            continue;
        }
        if b == b'\\' && in_quotes {
            escaped = true;
        } else if b == b'"' {
            in_quotes = !in_quotes;
        }
    }
    if in_quotes {
        return None;
    }
    let digits = &line[open + 1..line.len() - 1];
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let lit_len = std::str::from_utf8(digits).ok()?.parse().ok()?;
    Some((open, lit_len))
}

/// Return `true` when an uppercase `UID FETCH` item specification
/// requests a non-peeking body fetch (`BODY[...]` without `.PEEK`,
/// or `RFC822` / `RFC822.TEXT` without `.SIZE` / `.HEADER`).
fn contains_non_peeking_body(args_up: &str) -> bool {
    if args_up.contains("BODY[") {
        return true;
    }
    for tok in args_up.split(|c: char| {
        c.is_ascii_whitespace() || c == '(' || c == ')'
    }) {
        if tok == "RFC822" || tok == "RFC822.TEXT" {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_literal_len_ignores_quoted_braces() {
        assert_eq!(
            trailing_literal_len(b"* 1 FETCH (BODY[] {123}"),
            Some((18, 123))
        );
        assert_eq!(
            trailing_literal_len(
                b"* 1 FETCH (SUBJECT \"hello {123}\""
            ),
            None
        );
        assert_eq!(trailing_literal_len(b"* OK [READ-ONLY]"), None);
    }

    #[test]
    fn non_peeking_body_check_allows_peek_and_size() {
        assert!(!contains_non_peeking_body(concat!(
            "1:10 (UID FLAGS RFC822.SIZE ENVELOPE ",
            "BODY.PEEK[HEADER.FIELDS (REFERENCES)])"
        )));
        assert!(!contains_non_peeking_body("1:5 (UID BODY.PEEK[])"));
        assert!(contains_non_peeking_body("1:5 (UID BODY[])"));
        assert!(contains_non_peeking_body("1:5 (UID RFC822)"));
    }
}
