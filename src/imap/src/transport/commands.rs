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

//! Read-only IMAP4rev1/IMAP4rev2 commands (`CAPABILITY`, `LIST`,
//! `STATUS`, `EXAMINE`, `UID FETCH`, `UID SEARCH`, `NOOP`, `LOGOUT`).

use std::collections::HashMap;

use super::{ExamineOptions, FetchHeaderOptions, ImapConn};
use crate::codec::parse::{
    apply_examine_code, apply_examine_untagged,
    maybe_extract_capabilities, parse_fetch_line, parse_list_line,
    parse_search_line, parse_status_line, parse_tagged_reply,
};
use crate::codec::utf7::{encode_mailbox_arg, format_quoted_arg};
use crate::types::{
    ImapBodyFetch, ImapFlagUpdate, ImapHeaderSummary, MailboxEntry,
    MailboxStatus, SelectedMailbox, format_uid_set,
};
use crate::{ImapError, Mode};

impl<M: Mode> ImapConn<M> {
    /// Query `CAPABILITY` and refresh [`Self::capabilities`].
    ///
    /// # Cancellation
    ///
    /// Dropping the future before the tagged reply arrives leaves
    /// [`Self::is_poisoned`] set so pooled callers discard the socket
    /// instead of reusing a desynchronized stream.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on I/O, timeout, or protocol failure.
    pub async fn refresh_capabilities(
        &mut self,
    ) -> Result<(), ImapError> {
        self.audit_and_check_verb("CAPABILITY", None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(format!("{tag} CAPABILITY\r\n").as_bytes())
            .await?;
        loop {
            let line = self.read_response_line().await?;
            maybe_extract_capabilities(&line, &mut self.caps);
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

    /// Enumerate selectable and container mailboxes via `LIST "" "*"`
    /// (with RFC 5819 `RETURN (STATUS ...)` when advertised).
    ///
    /// # Cancellation
    ///
    /// Dropping the future mid-response leaves [`Self::is_poisoned`]
    /// set so pooled callers close and replace the socket.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on I/O, timeout, or protocol failure.
    pub async fn list_mailboxes(
        &mut self,
    ) -> Result<Vec<MailboxEntry>, ImapError> {
        self.audit_and_check_verb("LIST", None)?;
        let tag = self.next_tag();
        let cmd = if self.caps.list_status {
            if self.caps.condstore {
                format!(
                    concat!(
                        "{tag} LIST \"\" \"*\" RETURN ",
                        "(STATUS (MESSAGES UNSEEN UIDNEXT ",
                        "UIDVALIDITY HIGHESTMODSEQ))\r\n"
                    ),
                    tag = tag
                )
            } else {
                format!(
                    concat!(
                        "{tag} LIST \"\" \"*\" RETURN ",
                        "(STATUS (MESSAGES UNSEEN UIDNEXT ",
                        "UIDVALIDITY))\r\n"
                    ),
                    tag = tag
                )
            }
        } else {
            format!("{tag} LIST \"\" \"*\"\r\n")
        };

        self.in_flight = true;
        self.write_wire(cmd.as_bytes()).await?;
        let mut entries: Vec<MailboxEntry> = Vec::new();
        let mut statuses: HashMap<String, MailboxStatus> =
            HashMap::new();
        loop {
            let line = self.read_response_line().await?;
            if let Some(entry) =
                parse_list_line(&line, self.utf8_enabled)
            {
                entries.push(entry);
                continue;
            }
            if let Some((name, st)) =
                parse_status_line(&line, self.utf8_enabled)
            {
                statuses.insert(name, st);
                continue;
            }
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status != "OK" {
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                break;
            }
        }

        for entry in &mut entries {
            if let Some(st) = statuses.remove(&entry.name) {
                entry.status = Some(st);
            }
        }
        Ok(entries)
    }

    /// Fetch `STATUS` counters for a single mailbox without
    /// selecting it.
    ///
    /// # Cancellation
    ///
    /// Dropping the future mid-response leaves [`Self::is_poisoned`]
    /// set so pooled callers close and replace the socket.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on malformed name, I/O, or protocol
    /// error.
    pub async fn status(
        &mut self,
        mailbox: &str,
    ) -> Result<MailboxStatus, ImapError> {
        self.audit_and_check_verb("STATUS", None)?;
        let mb = encode_mailbox_arg(mailbox, self.utf8_enabled)?;
        let tag = self.next_tag();
        let items = if self.caps.condstore {
            "MESSAGES UNSEEN UIDNEXT UIDVALIDITY HIGHESTMODSEQ"
        } else {
            "MESSAGES UNSEEN UIDNEXT UIDVALIDITY"
        };
        self.in_flight = true;
        self.write_wire(
            format!("{tag} STATUS {mb} ({items})\r\n").as_bytes(),
        )
        .await?;
        let mut status = MailboxStatus::default();
        loop {
            let line = self.read_response_line().await?;
            if let Some((_name, st)) =
                parse_status_line(&line, self.utf8_enabled)
            {
                status = st;
                continue;
            }
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status != "OK" {
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                return Ok(status);
            }
        }
    }

    /// Open `mailbox` strictly read-only via `EXAMINE` (never
    /// `SELECT`), optionally supplying `CONDSTORE` or `QRESYNC`
    /// parameters.
    ///
    /// # Cancellation
    ///
    /// Dropping the future mid-response leaves [`Self::is_poisoned`]
    /// set so pooled callers close and replace the socket.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on malformed mailbox name, I/O, or
    /// server rejection.
    pub async fn examine(
        &mut self,
        mailbox: &str,
        opts: &ExamineOptions,
    ) -> Result<SelectedMailbox, ImapError> {
        self.audit_and_check_verb("EXAMINE", None)?;
        let mb = encode_mailbox_arg(mailbox, self.utf8_enabled)?;
        let tag = self.next_tag();
        let cmd = if let Some((uidv, modseq)) = opts.qresync
            && self.caps.qresync
            && uidv > 0
            && modseq > 0
        {
            format!(
                "{tag} EXAMINE {mb} (QRESYNC ({uidv} {modseq}))\r\n"
            )
        } else if opts.condstore && self.caps.condstore {
            format!("{tag} EXAMINE {mb} (CONDSTORE)\r\n")
        } else {
            format!("{tag} EXAMINE {mb}\r\n")
        };

        self.in_flight = true;
        self.write_wire(cmd.as_bytes()).await?;
        let mut sel = SelectedMailbox {
            name: mailbox.to_owned(),
            ..SelectedMailbox::default()
        };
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
                if let Some(code) = reply.code.as_deref() {
                    apply_examine_code(code, &mut sel);
                }
                sel.vanished.sort_unstable();
                sel.vanished.dedup();
                return Ok(sel);
            }
            apply_examine_untagged(&line, &mut sel);
        }
    }

    /// Fetch header summaries (`UID`, `FLAGS`, `RFC822.SIZE`,
    /// `INTERNALDATE`, `ENVELOPE`, `BODY.PEEK[HEADER.FIELDS
    /// (REFERENCES)]`, plus optional `MODSEQ` / Gmail extensions) for
    /// `uid_range_spec` (e.g. `"1:1000"` or `"101:*"`).
    ///
    /// Strictly uses `BODY.PEEK[...]` so `\Seen` is never modified.
    ///
    /// # Cancellation
    ///
    /// Dropping the future mid-response or mid-literal leaves
    /// [`Self::is_poisoned`] set so pooled callers discard the socket
    /// cleanly without leaking partial literals.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on invalid range, I/O, or protocol
    /// error.
    pub async fn uid_fetch_headers(
        &mut self,
        uid_range_spec: &str,
        opts: &FetchHeaderOptions,
    ) -> Result<Vec<ImapHeaderSummary>, ImapError> {
        validate_uid_spec(uid_range_spec)?;
        let mut items = String::from(concat!(
            "UID FLAGS RFC822.SIZE INTERNALDATE ENVELOPE ",
            "BODY.PEEK[HEADER.FIELDS (REFERENCES)]"
        ));
        if opts.include_modseq && self.caps.condstore {
            items.push_str(" MODSEQ");
        }
        if opts.include_gmail && self.caps.gmail_ext {
            items.push_str(" X-GM-MSGID X-GM-LABELS");
        }
        let args = format!("{uid_range_spec} ({items})");
        self.audit_and_check_verb("UID FETCH", Some(&args))?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(
            format!("{tag} UID FETCH {args}\r\n").as_bytes(),
        )
        .await?;

        let mut out = Vec::new();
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
                return Ok(out);
            }
            if let Some(pf) = parse_fetch_line(&line)
                && let Some(uid) = pf.uid
            {
                out.push(ImapHeaderSummary {
                    uid,
                    flags: pf.flags.unwrap_or_default(),
                    size: pf.size.unwrap_or(0),
                    internaldate: pf.internaldate,
                    modseq: pf.modseq,
                    envelope: pf.envelope,
                    references: pf.references,
                    gm_msgid: pf.gm_msgid,
                    gm_labels: pf.gm_labels.unwrap_or_default(),
                });
            }
        }
    }

    /// Fetch flag and optional `MODSEQ` / `X-GM-LABELS` updates for
    /// `uid_range_spec`, optionally filtered by RFC 7162
    /// `(CHANGEDSINCE <modseq>)`.
    ///
    /// # Cancellation
    ///
    /// Dropping the future mid-response leaves [`Self::is_poisoned`]
    /// set so pooled callers discard the socket cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on invalid range, I/O, or protocol
    /// error.
    pub async fn uid_fetch_flags(
        &mut self,
        uid_range_spec: &str,
        changed_since: Option<u64>,
        include_gmail: bool,
    ) -> Result<Vec<ImapFlagUpdate>, ImapError> {
        validate_uid_spec(uid_range_spec)?;
        let mut items = String::from("UID FLAGS");
        if self.caps.condstore {
            items.push_str(" MODSEQ");
        }
        if include_gmail && self.caps.gmail_ext {
            items.push_str(" X-GM-LABELS");
        }
        let args = if let Some(ms) = changed_since
            && self.caps.condstore
            && ms > 0
        {
            format!("{uid_range_spec} ({items}) (CHANGEDSINCE {ms})")
        } else {
            format!("{uid_range_spec} ({items})")
        };

        self.audit_and_check_verb("UID FETCH", Some(&args))?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(
            format!("{tag} UID FETCH {args}\r\n").as_bytes(),
        )
        .await?;

        let mut out = Vec::new();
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
                return Ok(out);
            }
            if let Some(pf) = parse_fetch_line(&line)
                && let Some(uid) = pf.uid
                && let Some(flags) = pf.flags
            {
                out.push(ImapFlagUpdate {
                    uid,
                    flags,
                    modseq: pf.modseq,
                    gm_labels: pf.gm_labels,
                });
            }
        }
    }

    /// Fetch raw RFC 5322 message bodies for `uids` strictly via
    /// `UID FETCH <set> (UID BODY.PEEK[])` so `\Seen` is never
    /// altered.
    ///
    /// # Cancellation
    ///
    /// Dropping the future mid-literal leaves [`Self::is_poisoned`]
    /// set so pooled callers close the socket rather than reusing a
    /// partially consumed stream.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on I/O, timeout, or protocol error.
    pub async fn uid_fetch_bodies(
        &mut self,
        uids: &[u32],
    ) -> Result<Vec<ImapBodyFetch>, ImapError> {
        let uid_set = format_uid_set(uids);
        if uid_set.is_empty() {
            return Ok(Vec::new());
        }
        let args = format!("{uid_set} (UID BODY.PEEK[])");
        self.audit_and_check_verb("UID FETCH", Some(&args))?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(
            format!("{tag} UID FETCH {args}\r\n").as_bytes(),
        )
        .await?;

        let mut out = Vec::with_capacity(uids.len());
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
                return Ok(out);
            }
            if let Some(pf) = parse_fetch_line(&line)
                && let Some(uid) = pf.uid
                && let Some(raw) = pf.body
            {
                out.push(ImapBodyFetch { uid, raw });
            }
        }
    }

    /// Return all live UIDs in the currently examined mailbox via
    /// `UID SEARCH ALL`.
    ///
    /// # Cancellation
    ///
    /// Dropping the future mid-response leaves [`Self::is_poisoned`]
    /// set so pooled callers discard the socket cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on I/O, timeout, or protocol error.
    pub async fn uid_search_all(
        &mut self,
    ) -> Result<Vec<u32>, ImapError> {
        self.audit_and_check_verb("UID SEARCH", None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(
            format!("{tag} UID SEARCH ALL\r\n").as_bytes(),
        )
        .await?;
        let mut uids = Vec::new();
        loop {
            let line = self.read_response_line().await?;
            if let Some(mut chunk) = parse_search_line(&line) {
                uids.append(&mut chunk);
                continue;
            }
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status != "OK" {
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                uids.sort_unstable();
                uids.dedup();
                return Ok(uids);
            }
        }
    }

    /// Search the currently examined mailbox for a specific
    /// `Message-ID` header value via `UID SEARCH HEADER MESSAGE-ID`.
    ///
    /// # Cancellation
    ///
    /// Dropping the future mid-response leaves [`Self::is_poisoned`]
    /// set so pooled callers discard the socket cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on malformed ID, I/O, or protocol error.
    pub async fn uid_search_message_id(
        &mut self,
        mid: &str,
    ) -> Result<Vec<u32>, ImapError> {
        self.audit_and_check_verb("UID SEARCH", None)?;
        let q = format_quoted_arg(mid)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(
            format!("{tag} UID SEARCH HEADER MESSAGE-ID {q}\r\n")
                .as_bytes(),
        )
        .await?;
        let mut uids = Vec::new();
        loop {
            let line = self.read_response_line().await?;
            if let Some(mut chunk) = parse_search_line(&line) {
                uids.append(&mut chunk);
                continue;
            }
            if let Some(reply) = parse_tagged_reply(&line, &tag) {
                self.in_flight = false;
                if reply.status != "OK" {
                    return Err(ImapError::Protocol {
                        status: reply.status,
                        text: reply.text,
                    });
                }
                uids.sort_unstable();
                uids.dedup();
                return Ok(uids);
            }
        }
    }

    /// Send a lightweight `NOOP` heartbeat.
    ///
    /// # Cancellation
    ///
    /// Dropping the future mid-response leaves [`Self::is_poisoned`]
    /// set so pooled callers discard the socket cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] on I/O, timeout, or protocol error.
    pub async fn noop(&mut self) -> Result<(), ImapError> {
        self.audit_and_check_verb("NOOP", None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(format!("{tag} NOOP\r\n").as_bytes())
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

    /// Send `LOGOUT` and mark the connection closed.
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: `self` is consumed by value, so dropping the
    /// future closes the underlying socket immediately.
    ///
    /// # Errors
    ///
    /// Returns [`ImapError`] if writing `LOGOUT` fails.
    pub async fn logout(mut self) -> Result<(), ImapError> {
        self.audit_and_check_verb("LOGOUT", None)?;
        let tag = self.next_tag();
        self.in_flight = true;
        self.write_wire(format!("{tag} LOGOUT\r\n").as_bytes())
            .await?;
        loop {
            match self.read_response_line().await {
                Ok(line) => {
                    if parse_tagged_reply(&line, &tag).is_some() {
                        self.in_flight = false;
                        self.poisoned = true;
                        return Ok(());
                    }
                }
                Err(ImapError::UnexpectedEof) => {
                    self.in_flight = false;
                    self.poisoned = true;
                    return Ok(());
                }
                Err(err) => {
                    self.poisoned = true;
                    return Err(err);
                }
            }
        }
    }
}

fn validate_uid_spec(spec: &str) -> Result<(), ImapError> {
    if spec.is_empty()
        || !spec.bytes().all(|b| {
            b.is_ascii_digit() || matches!(b, b':' | b',' | b'*')
        })
    {
        return Err(ImapError::MalformedCommand(format!(
            "invalid UID sequence set '{spec}'"
        )));
    }
    Ok(())
}
