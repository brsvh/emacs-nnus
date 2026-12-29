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

//! Writable IMAP4rev1/IMAP4rev2 commands (`SELECT`, `UID STORE`,
//! `UID COPY`, `UID MOVE`, `EXPUNGE`, `APPEND`, `CREATE`, `RENAME`,
//! `DELETE`) available exclusively on [`ImapConn<ReadWrite>`].

use super::{ExamineOptions, ImapConn};
use crate::codec::parse::{
    apply_examine_code, apply_examine_untagged, parse_fetch_line,
    parse_tagged_reply,
};
use crate::codec::utf7::encode_mailbox_arg;
use crate::types::{SelectedMailbox, format_uid_set, parse_uid_set};
use crate::{ImapError, ReadWrite};

/// Flag mutation operator for RFC 3501 `UID STORE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreFlagAction {
    /// Add flags (`+FLAGS.SILENT`).
    Add,
    /// Remove flags (`-FLAGS.SILENT`).
    Remove,
    /// Replace full flag list (`FLAGS.SILENT`).
    Replace,
}

impl StoreFlagAction {
    const fn wire_item(self) -> &'static str {
        match self {
            Self::Add => "+FLAGS.SILENT",
            Self::Remove => "-FLAGS.SILENT",
            Self::Replace => "FLAGS.SILENT",
        }
    }
}

/// Outcome of an RFC 3501 / RFC 7162 `UID STORE` flag mutation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreResult {
    /// UIDs rejected by RFC 7162 `UNCHANGEDSINCE` (`[MODIFIED ...]`).
    pub modified_uids: Vec<u32>,
    /// Highest `MODSEQ` observed in any untagged `FETCH` updates.
    pub highest_modseq: Option<u64>,
}

/// Outcome of an RFC 3501 `UID COPY` or RFC 6851 `UID MOVE`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyMoveResult {
    /// Destination mailbox `UIDVALIDITY` from `[COPYUID ...]`, if
    /// advertised by `UIDPLUS`.
    pub uidvalidity: Option<u32>,
    /// Assigned destination UIDs from `[COPYUID ...]`, if available.
    pub dest_uids: Vec<u32>,
}

/// Outcome of an RFC 3501 / RFC 4315 `APPEND` message delivery.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppendResult {
    /// Destination mailbox `UIDVALIDITY` from `[APPENDUID ...]`.
    pub uidvalidity: Option<u32>,
    /// Assigned destination UID from `[APPENDUID ...]`.
    pub uid: Option<u32>,
}

impl ImapConn<ReadWrite> {
    /// Select `mailbox` read-write via `SELECT`, optionally passing
    /// `CONDSTORE` or `QRESYNC` parameters.
    ///
    /// # Cancellation
    ///
    /// Dropping the future mid-response leaves [`Self::is_poisoned`]
    /// set so pooled callers close and discard the socket.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on malformed name, I/O, or rejection.
    pub async fn select(
        &mut self,
        mailbox: &str,
        opts: &ExamineOptions,
    ) -> Result<SelectedMailbox, ImapError> {
        self.audit_and_check_verb("SELECT", None)?;
        let mb = encode_mailbox_arg(mailbox, self.utf8_enabled)?;
        let tag = self.next_tag();
        let cmd = if let Some((uidv, modseq)) = opts.qresync
            && self.caps.qresync
        {
            format!(
                "{tag} SELECT {mb} (QRESYNC ({uidv} {modseq}))\r\n"
            )
        } else if opts.condstore && self.caps.condstore {
            format!("{tag} SELECT {mb} (CONDSTORE)\r\n")
        } else {
            format!("{tag} SELECT {mb}\r\n")
        };

        self.in_flight = true;
        self.write_wire(cmd.as_bytes()).await?;
        let mut selected = SelectedMailbox::default();
        loop {
            let line = self.read_response_line().await?;
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if let Some(ref code) = reply.code {
                    apply_examine_code(code, &mut selected);
                }
                if reply.status != "OK" {
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                return Ok(selected);
            }
            apply_examine_untagged(&line, &mut selected);
        }
    }

    /// Mutate flags or custom keywords on `uids` in the currently
    /// selected mailbox via `UID STORE`, optionally guarded by RFC
    /// 7162 `(UNCHANGEDSINCE base_modseq)`.
    ///
    /// Returns any UIDs reported in `[MODIFIED <uidset>]` so the
    /// caller can perform conflict resolution without failing the
    /// whole batch.
    ///
    /// # Cancellation
    ///
    /// Dropping mid-response leaves [`Self::is_poisoned`] set so the
    /// socket is discarded rather than reused; any `UID STORE`
    /// already transmitted may still take effect on the server.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on invalid flag token, I/O, or server
    /// rejection.
    pub async fn uid_store_flags(
        &mut self,
        uids: &[u32],
        action: StoreFlagAction,
        flags: &[&str],
        unchangedsince: Option<u64>,
    ) -> Result<StoreResult, ImapError> {
        if uids.is_empty() || flags.is_empty() {
            return Ok(StoreResult::default());
        }
        let uid_set = format_uid_set(uids);
        if uid_set.is_empty() {
            return Ok(StoreResult::default());
        }
        for fl in flags {
            validate_flag_token(fl)?;
        }
        let flag_list = flags.join(" ");
        let modifier = match unchangedsince {
            Some(ms) if ms > 0 && self.caps.condstore => {
                format!(" (UNCHANGEDSINCE {ms})")
            }
            _ => String::new(),
        };

        self.audit_and_check_verb("UID STORE", None)?;
        let tag = self.next_tag();
        let wire = action.wire_item();
        let cmd = format!(
            "{} UID STORE {}{} {} ({})\r\n",
            tag, uid_set, modifier, wire, flag_list
        );
        self.in_flight = true;
        self.write_wire(cmd.as_bytes()).await?;

        let mut res = StoreResult::default();
        loop {
            let line = self.read_response_line().await?;
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if let Some(ref code) = reply.code
                    && let Some(mods) = parse_modified_code(code)
                {
                    res.modified_uids = mods;
                }
                if reply.status != "OK" {
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                return Ok(res);
            }
            if let Some(parsed) = parse_fetch_line(&line)
                && let Some(ms) = parsed.modseq
            {
                res.highest_modseq = Some(
                    res.highest_modseq.map_or(ms, |cur| cur.max(ms)),
                );
            }
        }
    }

    /// Copy `uids` from the selected mailbox to `dest_mailbox` via
    /// `UID COPY`.
    ///
    /// # Cancellation
    ///
    /// Dropping mid-response leaves [`Self::is_poisoned`] set so the
    /// socket is discarded; an already-sent `UID COPY` may still
    /// complete on the server.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on malformed destination, I/O, or
    /// server rejection.
    pub async fn uid_copy(
        &mut self,
        uids: &[u32],
        dest_mailbox: &str,
    ) -> Result<CopyMoveResult, ImapError> {
        let uid_set = format_uid_set(uids);
        if uid_set.is_empty() {
            return Ok(CopyMoveResult::default());
        }
        let dest =
            encode_mailbox_arg(dest_mailbox, self.utf8_enabled)?;
        self.audit_and_check_verb("UID COPY", None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(
            format!("{tag} UID COPY {uid_set} {dest}\r\n").as_bytes(),
        )
        .await?;

        let mut out = CopyMoveResult::default();
        loop {
            let line = self.read_response_line().await?;
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if let Some(ref code) = reply.code
                    && let Some(parsed) = parse_copyuid_code(code)
                {
                    out = parsed;
                }
                if reply.status != "OK" {
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                return Ok(out);
            }
            if let Some(parsed) =
                parse_copyuid_in_line(&line.lossy_text())
            {
                out = parsed;
            }
        }
    }

    /// Move `uids` from the selected mailbox to `dest_mailbox`,
    /// using RFC 6851 `UID MOVE` when advertised or falling back to
    /// `UID COPY` + `UID STORE +FLAGS.SILENT (\Deleted)` + `UID
    /// EXPUNGE` (or `EXPUNGE`).
    ///
    /// # Cancellation
    ///
    /// Dropping mid-operation leaves [`Self::is_poisoned`] set so the
    /// socket is closed; in non-`MOVE` fallback mode, cancellation
    /// after `UID COPY` can leave a copy in `dest_mailbox` until the
    /// caller retries.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on malformed destination, I/O, or
    /// server rejection.
    pub async fn uid_move(
        &mut self,
        uids: &[u32],
        dest_mailbox: &str,
    ) -> Result<CopyMoveResult, ImapError> {
        let uid_set = format_uid_set(uids);
        if uid_set.is_empty() {
            return Ok(CopyMoveResult::default());
        }
        if !self.caps.move_ext {
            let copied = self.uid_copy(uids, dest_mailbox).await?;
            let _ = self
                .uid_store_flags(
                    uids,
                    StoreFlagAction::Add,
                    &["\\Deleted"],
                    None,
                )
                .await?;
            self.uid_expunge(uids).await?;
            return Ok(copied);
        }

        let dest =
            encode_mailbox_arg(dest_mailbox, self.utf8_enabled)?;
        self.audit_and_check_verb("UID MOVE", None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(
            format!("{tag} UID MOVE {uid_set} {dest}\r\n").as_bytes(),
        )
        .await?;

        let mut out = CopyMoveResult::default();
        loop {
            let line = self.read_response_line().await?;
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if let Some(ref code) = reply.code
                    && let Some(parsed) = parse_copyuid_code(code)
                {
                    out = parsed;
                }
                if reply.status != "OK" {
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                return Ok(out);
            }
            if let Some(parsed) =
                parse_copyuid_in_line(&line.lossy_text())
            {
                out = parsed;
            }
        }
    }

    /// Expunge specific `\Deleted` `uids` using RFC 4315 `UID
    /// EXPUNGE` when advertised, falling back to `EXPUNGE`.
    ///
    /// # Cancellation
    ///
    /// Dropping mid-response leaves [`Self::is_poisoned`] set so the
    /// socket is discarded; an already-transmitted expunge may still
    /// complete on the server.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on I/O or server rejection.
    pub async fn uid_expunge(
        &mut self,
        uids: &[u32],
    ) -> Result<usize, ImapError> {
        let uid_set = format_uid_set(uids);
        if uid_set.is_empty() {
            return Ok(0);
        }
        if !self.caps.uidplus {
            return self.expunge().await;
        }
        self.audit_and_check_verb("UID EXPUNGE", None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(
            format!("{tag} UID EXPUNGE {uid_set}\r\n").as_bytes(),
        )
        .await?;
        let mut count = 0usize;
        loop {
            let line = self.read_response_line().await?;
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status != "OK" {
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                return Ok(count);
            }
            let txt = line.lossy_text();
            if is_expunge_or_vanished(&txt) {
                count += 1;
            }
        }
    }

    /// Permanently remove all `\Deleted` messages from the selected
    /// mailbox via `EXPUNGE`.
    ///
    /// # Cancellation
    ///
    /// Dropping mid-response leaves [`Self::is_poisoned`] set so the
    /// socket is discarded; an already-transmitted `EXPUNGE` may
    /// still complete on the server.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on I/O or server rejection.
    pub async fn expunge(&mut self) -> Result<usize, ImapError> {
        self.audit_and_check_verb("EXPUNGE", None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(format!("{tag} EXPUNGE\r\n").as_bytes())
            .await?;
        let mut count = 0usize;
        loop {
            let line = self.read_response_line().await?;
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status != "OK" {
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                return Ok(count);
            }
            let txt = line.lossy_text();
            if is_expunge_or_vanished(&txt) {
                count += 1;
            }
        }
    }

    /// Append a raw RFC 5322 message into `mailbox` with optional
    /// initial `flags` via RFC 3501 `APPEND`.
    ///
    /// # Cancellation
    ///
    /// Dropping mid-upload or mid-reply leaves [`Self::is_poisoned`]
    /// set so the socket is closed rather than reused with a partial
    /// literal stream.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on invalid mailbox/flag, I/O, or
    /// server rejection.
    pub async fn append(
        &mut self,
        mailbox: &str,
        flags: &[&str],
        raw: &[u8],
    ) -> Result<AppendResult, ImapError> {
        let mb = encode_mailbox_arg(mailbox, self.utf8_enabled)?;
        for fl in flags {
            validate_flag_token(fl)?;
        }
        let flag_part = if flags.is_empty() {
            String::new()
        } else {
            format!(" ({})", flags.join(" "))
        };
        let use_non_sync = self.caps.literal_plus
            || (self.caps.literal_minus && raw.len() <= 4096);

        self.audit_and_check_verb("APPEND", None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        if use_non_sync {
            let hdr = format!(
                "{tag} APPEND {mb}{flag_part} {{{}+}}\r\n",
                raw.len()
            );
            let mut payload =
                Vec::with_capacity(hdr.len() + raw.len() + 2);
            payload.extend_from_slice(hdr.as_bytes());
            payload.extend_from_slice(raw);
            payload.extend_from_slice(b"\r\n");
            self.write_wire(&payload).await?;
        } else {
            let hdr = format!(
                "{tag} APPEND {mb}{flag_part} {{{}}}\r\n",
                raw.len()
            );
            self.write_wire(hdr.as_bytes()).await?;
            loop {
                let line = self.read_response_line().await?;
                let txt = line.lossy_text();
                if txt.starts_with('+') {
                    break;
                }
                if let Some(reply) = parse_tagged_reply(&line, &tag) {
                    self.in_flight = false;
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
            }
            let mut payload = Vec::with_capacity(raw.len() + 2);
            payload.extend_from_slice(raw);
            payload.extend_from_slice(b"\r\n");
            self.write_wire(&payload).await?;
        }

        loop {
            let line = self.read_response_line().await?;
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status != "OK" {
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                let out = reply
                    .code
                    .as_deref()
                    .and_then(parse_appenduid_code)
                    .unwrap_or_default();
                return Ok(out);
            }
        }
    }

    /// Create a new mailbox on the upstream server via `CREATE`.
    ///
    /// # Cancellation
    ///
    /// Dropping mid-response leaves [`Self::is_poisoned`] set so the
    /// socket is discarded cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on malformed name, I/O, or rejection.
    pub async fn create_mailbox(
        &mut self,
        mailbox: &str,
    ) -> Result<(), ImapError> {
        let mb = encode_mailbox_arg(mailbox, self.utf8_enabled)?;
        self.simple_tagged_cmd("CREATE", &format!("CREATE {mb}"))
            .await
    }

    /// Rename `old_name` to `new_name` on the upstream server via
    /// `RENAME`.
    ///
    /// # Cancellation
    ///
    /// Dropping mid-response leaves [`Self::is_poisoned`] set so the
    /// socket is discarded cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on malformed name, I/O, or rejection.
    pub async fn rename_mailbox(
        &mut self,
        old_name: &str,
        new_name: &str,
    ) -> Result<(), ImapError> {
        let old_mb = encode_mailbox_arg(old_name, self.utf8_enabled)?;
        let new_mb = encode_mailbox_arg(new_name, self.utf8_enabled)?;
        self.simple_tagged_cmd(
            "RENAME",
            &format!("RENAME {old_mb} {new_mb}"),
        )
        .await
    }

    /// Permanently delete `mailbox` on the upstream server via
    /// `DELETE`.
    ///
    /// # Cancellation
    ///
    /// Dropping mid-response leaves [`Self::is_poisoned`] set so the
    /// socket is discarded; an already-sent `DELETE` may still
    /// execute on the server.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on malformed name, I/O, or rejection.
    pub async fn delete_mailbox(
        &mut self,
        mailbox: &str,
    ) -> Result<(), ImapError> {
        let mb = encode_mailbox_arg(mailbox, self.utf8_enabled)?;
        self.simple_tagged_cmd("DELETE", &format!("DELETE {mb}"))
            .await
    }

    async fn simple_tagged_cmd(
        &mut self,
        verb: &str,
        body: &str,
    ) -> Result<(), ImapError> {
        self.audit_and_check_verb(verb, None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(format!("{tag} {body}\r\n").as_bytes())
            .await?;
        loop {
            let line = self.read_response_line().await?;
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

fn validate_flag_token(tok: &str) -> Result<(), ImapError> {
    if tok.is_empty()
        || tok.bytes().any(|b| {
            b <= 0x20 || b == 0x7f || matches!(b, b'(' | b')' | b'"')
        })
    {
        return Err(ImapError::MalformedCommand(format!(
            "invalid IMAP flag token '{tok}'"
        )));
    }
    Ok(())
}

fn parse_modified_code(code: &str) -> Option<Vec<u32>> {
    let trimmed = code.trim();
    let rest = trimmed
        .get(..9)
        .filter(|p| p.eq_ignore_ascii_case("MODIFIED "))
        .map(|_| trimmed[9..].trim())?;
    Some(parse_uid_set(rest))
}

fn parse_copyuid_code(code: &str) -> Option<CopyMoveResult> {
    let mut parts = code.split_ascii_whitespace();
    let tag = parts.next()?;
    if !tag.eq_ignore_ascii_case("COPYUID") {
        return None;
    }
    let uidvalidity = parts.next()?.parse::<u32>().ok()?;
    let _src = parts.next()?;
    let dst = parts.next()?;
    Some(CopyMoveResult {
        uidvalidity: Some(uidvalidity),
        dest_uids: parse_uid_set(dst),
    })
}

fn parse_copyuid_in_line(line: &str) -> Option<CopyMoveResult> {
    let open = line.find('[')?;
    let close = line[open + 1..].find(']')?;
    parse_copyuid_code(&line[open + 1..open + 1 + close])
}

fn parse_appenduid_code(code: &str) -> Option<AppendResult> {
    let mut parts = code.split_ascii_whitespace();
    let tag = parts.next()?;
    if !tag.eq_ignore_ascii_case("APPENDUID") {
        return None;
    }
    let uidvalidity = parts.next()?.parse::<u32>().ok()?;
    let uid = parts.next()?.parse::<u32>().ok()?;
    Some(AppendResult {
        uidvalidity: Some(uidvalidity),
        uid: Some(uid),
    })
}

fn is_expunge_or_vanished(line: &str) -> bool {
    let up = line.trim().to_ascii_uppercase();
    up.starts_with("* ")
        && (up.ends_with(" EXPUNGE") || up.starts_with("* VANISHED "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modified_copyuid_and_appenduid_codes() {
        assert_eq!(
            parse_modified_code("MODIFIED 2,5:7"),
            Some(vec![2, 5, 6, 7])
        );
        assert_eq!(
            parse_copyuid_code("COPYUID 101 1:2 10:11"),
            Some(CopyMoveResult {
                uidvalidity: Some(101),
                dest_uids: vec![10, 11],
            })
        );
        assert_eq!(
            parse_appenduid_code("APPENDUID 202 55"),
            Some(AppendResult {
                uidvalidity: Some(202),
                uid: Some(55),
            })
        );
    }
}
