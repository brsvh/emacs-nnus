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

//! Domain data structures for IMAP capabilities, flags, mailboxes,
//! envelopes, header summaries, and UID sets.

use serde::{Deserialize, Serialize};

/// IMAP `\Seen` flag bit (`group_article.sflags` bit 0).
pub const IMAP_FLAG_SEEN: i64 = 1 << 0;

/// IMAP `\Answered` flag bit (`group_article.sflags` bit 1).
pub const IMAP_FLAG_ANSWERED: i64 = 1 << 1;

/// IMAP `\Flagged` flag bit (`group_article.sflags` bit 2).
pub const IMAP_FLAG_FLAGGED: i64 = 1 << 2;

/// IMAP `\Deleted` flag bit (`group_article.sflags` bit 3).
pub const IMAP_FLAG_DELETED: i64 = 1 << 3;

/// IMAP `\Draft` flag bit (`group_article.sflags` bit 4).
pub const IMAP_FLAG_DRAFT: i64 = 1 << 4;

/// Parsed IMAP server capabilities advertised via `CAPABILITY` or
/// response codes.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ImapCapabilities {
    /// Server supports `IMAP4rev1`.
    pub imap4rev1: bool,
    /// Server supports `IMAP4rev2` (RFC 9051).
    pub imap4rev2: bool,
    /// Server supports RFC 3501 `STARTTLS`.
    pub starttls: bool,
    /// Server forbids plaintext `LOGIN` (`LOGINDISABLED`).
    pub logindisabled: bool,
    /// Server advertises `AUTH=PLAIN`.
    pub auth_plain: bool,
    /// Server advertises `AUTH=XOAUTH2`.
    pub auth_xoauth2: bool,
    /// Server supports `SASL-IR` initial response (RFC 4959).
    pub sasl_ir: bool,
    /// Server supports `CONDSTORE` (RFC 7162).
    pub condstore: bool,
    /// Server supports `QRESYNC` (RFC 7162).
    pub qresync: bool,
    /// Server supports `ENABLE` (RFC 5161).
    pub enable: bool,
    /// Server supports `IDLE` (RFC 2177).
    pub idle: bool,
    /// Server supports `COMPRESS=DEFLATE` (RFC 4978).
    pub compress_deflate: bool,
    /// Server supports `UIDPLUS` (RFC 4315).
    pub uidplus: bool,
    /// Server supports `MOVE` (RFC 6851).
    pub move_ext: bool,
    /// Server supports `LITERAL+` (RFC 7888).
    pub literal_plus: bool,
    /// Server supports `LITERAL-` (RFC 7888).
    pub literal_minus: bool,
    /// Server supports `LIST-STATUS` (RFC 5819).
    pub list_status: bool,
    /// Server supports `SPECIAL-USE` (RFC 6154).
    pub special_use: bool,
    /// Server supports `NAMESPACE` (RFC 2342).
    pub namespace: bool,
    /// Server supports `UTF8=ACCEPT` (RFC 6855).
    pub utf8_accept: bool,
    /// Server supports Gmail `X-GM-EXT-1` (`X-GM-MSGID`,
    /// `X-GM-LABELS`).
    pub gmail_ext: bool,
    /// Raw capability tokens reported by the server.
    pub raw: Vec<String>,
}

/// Parsed IMAP standard flag bitmask plus custom keyword names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImapFlags {
    /// Standard system flag bitmask (`IMAP_FLAG_*`).
    pub bits: i64,
    /// Custom non-system IMAP keywords (excluding `\Recent` and
    /// standard `\Seen`/`\Answered`/`\Flagged`/`\Deleted`/`\Draft`).
    pub keywords: Vec<String>,
}

impl ImapFlags {
    /// Parse a list of raw IMAP flag tokens into [`Self`].
    #[must_use]
    pub fn from_tokens<'a>(
        tokens: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let mut bits = 0i64;
        let mut keywords = Vec::new();
        for tok in tokens {
            let trimmed = tok.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed.eq_ignore_ascii_case("\\Seen") {
                bits |= IMAP_FLAG_SEEN;
            } else if trimmed.eq_ignore_ascii_case("\\Answered") {
                bits |= IMAP_FLAG_ANSWERED;
            } else if trimmed.eq_ignore_ascii_case("\\Flagged") {
                bits |= IMAP_FLAG_FLAGGED;
            } else if trimmed.eq_ignore_ascii_case("\\Deleted") {
                bits |= IMAP_FLAG_DELETED;
            } else if trimmed.eq_ignore_ascii_case("\\Draft") {
                bits |= IMAP_FLAG_DRAFT;
            } else if trimmed.eq_ignore_ascii_case("\\Recent") {
                // Transient session-only flag; never persisted.
            } else if !trimmed.starts_with('\\')
                && !keywords.iter().any(|k| k == trimmed)
            {
                keywords.push(trimmed.to_owned());
            }
        }
        Self { bits, keywords }
    }
}

/// Mailbox metadata returned by `LIST` (and optional `LIST-STATUS`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailboxEntry {
    /// Decoded UTF-8 mailbox name (e.g. `"INBOX"`,
    /// `"[Gmail]/All Mail"`).
    pub name: String,
    /// Hierarchy delimiter (e.g. `Some("/")` or `Some(".")`).
    pub delimiter: Option<String>,
    /// Mailbox is a non-selectable hierarchy container (`\Noselect`
    /// or `\NonExistent`).
    pub noselect: bool,
    /// Optional RFC 6154 `SPECIAL-USE` role (`\All`, `\Sent`,
    /// `\Trash`, `\Drafts`, `\Junk`, `\Archive`, `\Flagged`).
    pub special_use: Option<String>,
    /// Optional status snapshot populated via `LIST-STATUS`.
    pub status: Option<MailboxStatus>,
}

/// Summary counters returned by `STATUS` or `LIST-STATUS`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MailboxStatus {
    /// Total message count (`MESSAGES`).
    pub messages: Option<u32>,
    /// Unseen message count (`UNSEEN`).
    pub unseen: Option<u32>,
    /// Next predicted UID (`UIDNEXT`).
    pub uidnext: Option<u32>,
    /// Current `UIDVALIDITY` epoch (`UIDVALIDITY`).
    pub uidvalidity: Option<u32>,
    /// Current `HIGHESTMODSEQ` when `CONDSTORE` is active.
    pub highest_modseq: Option<u64>,
}

/// Metadata returned by `EXAMINE` (including optional `QRESYNC`
/// initial vanished UIDs and flag deltas).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectedMailbox {
    /// Decoded UTF-8 mailbox name.
    pub name: String,
    /// Mailbox `UIDVALIDITY` epoch.
    pub uidvalidity: u32,
    /// Predicted next UID (`0` if omitted by server).
    pub uidnext: u32,
    /// Total message count (`* N EXISTS`).
    pub exists: u32,
    /// Current `HIGHESTMODSEQ` (`None` when `NOMODSEQ` or absent).
    pub highest_modseq: Option<u64>,
    /// Server explicitly advertised `[NOMODSEQ]`.
    pub nomodseq: bool,
    /// Server confirmed `[READ-ONLY]`.
    pub read_only: bool,
    /// UIDs reported in `* VANISHED (EARLIER) <set>` during
    /// `EXAMINE ... (QRESYNC ...)`.
    pub vanished: Vec<u32>,
    /// Flag updates emitted via untagged `* N FETCH (...)` during
    /// `EXAMINE ... (QRESYNC ...)`.
    pub initial_flag_updates: Vec<ImapFlagUpdate>,
}

/// Single address tuple from an IMAP `ENVELOPE` address list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImapAddress {
    /// Display name (raw, may contain RFC 2047 encoded words).
    pub name: Option<String>,
    /// Mailbox local-part.
    pub mailbox: Option<String>,
    /// Domain host-part.
    pub host: Option<String>,
}

impl ImapAddress {
    /// Format the address as `"Name <mailbox@host>"` or
    /// `"mailbox@host"`.
    #[must_use]
    pub fn format_display(&self) -> Option<String> {
        let addr = match (&self.mailbox, &self.host) {
            (Some(m), Some(h)) if !m.is_empty() && !h.is_empty() => {
                Some(format!("{m}@{h}"))
            }
            (Some(m), _) if !m.is_empty() => Some(m.clone()),
            _ => None,
        };
        match (&self.name, addr) {
            (Some(n), Some(a)) if !n.trim().is_empty() => {
                Some(format!("{} <{a}>", n.trim()))
            }
            (_, Some(a)) => Some(a),
            (Some(n), None) if !n.trim().is_empty() => {
                Some(n.trim().to_owned())
            }
            _ => None,
        }
    }
}

/// Parsed 10-field RFC 3501 `ENVELOPE` structure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImapEnvelope {
    /// RFC 2822 `Date` header string.
    pub date: Option<String>,
    /// Raw `Subject` header string.
    pub subject: Option<String>,
    /// `From` address list.
    pub from: Vec<ImapAddress>,
    /// `Sender` address list.
    pub sender: Vec<ImapAddress>,
    /// `Reply-To` address list.
    pub reply_to: Vec<ImapAddress>,
    /// `To` address list.
    pub to: Vec<ImapAddress>,
    /// `Cc` address list.
    pub cc: Vec<ImapAddress>,
    /// `Bcc` address list.
    pub bcc: Vec<ImapAddress>,
    /// `In-Reply-To` header value.
    pub in_reply_to: Option<String>,
    /// `Message-ID` header value.
    pub message_id: Option<String>,
}

/// Complete header metadata fetched for one UID during IMAP sync.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImapHeaderSummary {
    /// Mailbox-scoped IMAP UID.
    pub uid: u32,
    /// Standard flags and custom IMAP keywords.
    pub flags: ImapFlags,
    /// Message byte size (`RFC822.SIZE`).
    pub size: u64,
    /// Server arrival timestamp (`INTERNALDATE`, Unix seconds).
    pub internaldate: Option<i64>,
    /// Optional `MODSEQ` value (RFC 7162).
    pub modseq: Option<u64>,
    /// Parsed `ENVELOPE` structure.
    pub envelope: Option<ImapEnvelope>,
    /// Raw `References` header value extracted from
    /// `BODY.PEEK[HEADER.FIELDS (REFERENCES)]`.
    pub references: Option<String>,
    /// Optional Gmail 64-bit unique message ID (`X-GM-MSGID`).
    pub gm_msgid: Option<u64>,
    /// Optional Gmail label names (`X-GM-LABELS`).
    pub gm_labels: Vec<String>,
}

/// Lightweight flag/modseq delta fetched for an existing UID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImapFlagUpdate {
    /// Mailbox-scoped IMAP UID.
    pub uid: u32,
    /// Updated standard flags and custom IMAP keywords.
    pub flags: ImapFlags,
    /// Optional updated `MODSEQ`.
    pub modseq: Option<u64>,
    /// Optional Gmail labels when requested (`Some` if server sent
    /// `X-GM-LABELS`).
    pub gm_labels: Option<Vec<String>>,
}

/// Raw RFC 5322 message body returned by `UID FETCH ... BODY.PEEK[]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImapBodyFetch {
    /// Mailbox-scoped IMAP UID.
    pub uid: u32,
    /// Exact raw RFC 5322 bytes.
    pub raw: Vec<u8>,
}

/// Result of one RFC 2177 `IDLE` wait cycle.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum IdleOutcome {
    /// Server signaled new or changed mailbox state (`EXISTS`).
    Exists(u32),
    /// Server signaled a message expunge (`EXPUNGE`).
    Expunge(u32),
    /// Server signaled a flag or modseq change (`FETCH`).
    FetchChanged,
    /// Renewal timer expired cleanly; caller should re-enter `IDLE`.
    TimedOut,
    /// Caller cancelled the `IDLE` wait cleanly.
    Cancelled,
    /// Server sent untagged `BYE`.
    ServerBye(String),
}

/// Compress a slice of IMAP UIDs into a canonical RFC 3501 sequence
/// set (e.g. `"1:3,7,10:11"`).
#[must_use]
pub fn format_uid_set(uids: &[u32]) -> String {
    if uids.is_empty() {
        return String::new();
    }
    let mut sorted: Vec<u32> =
        uids.iter().copied().filter(|&u| u > 0).collect();
    sorted.sort_unstable();
    sorted.dedup();
    if sorted.is_empty() {
        return String::new();
    }

    let mut out = String::new();
    let mut start = sorted[0];
    let mut prev = sorted[0];
    for &u in &sorted[1..] {
        if u == prev.saturating_add(1) {
            prev = u;
        } else {
            append_uid_range(&mut out, start, prev);
            start = u;
            prev = u;
        }
    }
    append_uid_range(&mut out, start, prev);
    out
}

fn append_uid_range(out: &mut String, start: u32, end: u32) {
    if !out.is_empty() {
        out.push(',');
    }
    if start == end {
        out.push_str(&start.to_string());
    } else {
        out.push_str(&format!("{start}:{end}"));
    }
}

/// Parse an RFC 3501 UID sequence set (e.g. `"1:3,7,10:11"`) into a
/// sorted, deduplicated vector of UIDs.
///
/// Ranges larger than `MAX_EXPAND_UID_RANGE` (`2_000_000`) are
/// skipped to defend against malformed server responses.
#[must_use]
pub fn parse_uid_set(raw: &str) -> Vec<u32> {
    const MAX_EXPAND_UID_RANGE: u32 = 2_000_000;
    let mut out = Vec::new();
    for part in raw.split(',') {
        let item = part.trim();
        if item.is_empty() {
            continue;
        }
        if let Some((a, b)) = item.split_once(':') {
            let (Ok(lo_raw), Ok(hi_raw)) =
                (a.trim().parse::<u32>(), b.trim().parse::<u32>())
            else {
                continue;
            };
            let lo = lo_raw.min(hi_raw);
            let hi = lo_raw.max(hi_raw);
            if lo == 0 || hi.saturating_sub(lo) > MAX_EXPAND_UID_RANGE
            {
                continue;
            }
            out.extend(lo..=hi);
        } else if let Ok(val) = item.parse::<u32>()
            && val > 0
        {
            out.push(val);
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uid_set_roundtrips_ranges_and_dedups() {
        let enc = format_uid_set(&[11, 2, 1, 3, 7, 10, 2, 0]);
        assert_eq!(enc, "1:3,7,10:11");
        assert_eq!(parse_uid_set(&enc), vec![1, 2, 3, 7, 10, 11]);
        assert_eq!(parse_uid_set("5:3,1"), vec![1, 3, 4, 5]);
    }

    #[test]
    fn flags_map_standard_bits_and_preserve_custom_keywords() {
        let f = ImapFlags::from_tokens([
            "\\Seen",
            "\\Flagged",
            "\\Recent",
            "$Important",
            "$Important",
            "NonJunk",
        ]);
        assert_eq!(f.bits, IMAP_FLAG_SEEN | IMAP_FLAG_FLAGGED);
        assert_eq!(f.keywords, vec!["$Important", "NonJunk"]);
    }
}
