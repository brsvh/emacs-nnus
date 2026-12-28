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

//! High-level parsers converting tokenized IMAP responses into typed
//! domain structures.

use super::sexp::{ImapValue, RawImapLine, parse_sexp_tokens};
use super::utf7::decode_modified_utf7;
use crate::types::{
    IdleOutcome, ImapAddress, ImapCapabilities, ImapEnvelope,
    ImapFlagUpdate, ImapFlags, MailboxEntry, MailboxStatus,
    SelectedMailbox, parse_uid_set,
};

/// Parsed tagged status reply (`A0001 OK/NO/BAD [CODE ...] text`).
#[derive(Debug, Clone)]
pub(crate) struct TaggedReply {
    pub(crate) status: String,
    pub(crate) code: Option<String>,
    pub(crate) text: String,
}

/// Parsed fields of a single untagged `* <seq> FETCH (...)` line.
#[derive(Debug, Clone, Default)]
pub(crate) struct ParsedFetch {
    pub(crate) uid: Option<u32>,
    pub(crate) flags: Option<ImapFlags>,
    pub(crate) size: Option<u64>,
    pub(crate) internaldate: Option<i64>,
    pub(crate) modseq: Option<u64>,
    pub(crate) envelope: Option<ImapEnvelope>,
    pub(crate) references: Option<String>,
    pub(crate) body: Option<Vec<u8>>,
    pub(crate) gm_msgid: Option<u64>,
    pub(crate) gm_labels: Option<Vec<String>>,
}

/// Extract an optional bracketed response code `[...]` and remaining
/// text from the tail of an `OK`/`NO`/`BAD`/`PREAUTH`/`BYE` line.
pub(crate) fn split_response_code(
    rest: &str,
) -> (Option<String>, String) {
    let trimmed = rest.trim_start();
    if let Some(after_open) = trimmed.strip_prefix('[')
        && let Some(close) = after_open.find(']')
    {
        let code = after_open[..close].trim().to_owned();
        let text = after_open[close + 1..].trim().to_owned();
        return (Some(code), text);
    }
    (None, trimmed.to_owned())
}

/// Check if `line` is a tagged reply matching `expected_tag`.
pub(crate) fn parse_tagged_reply(
    line: &RawImapLine,
    expected_tag: &str,
) -> Option<TaggedReply> {
    let text = line.lossy_text();
    let mut parts = text.splitn(3, ' ');
    let tag = parts.next()?;
    if tag != expected_tag {
        return None;
    }
    let status = parts.next()?.to_ascii_uppercase();
    let rest = parts.next().unwrap_or("");
    let (code, msg) = split_response_code(rest);
    Some(TaggedReply {
        status,
        code,
        text: msg,
    })
}

/// Parse capability tokens (from `* CAPABILITY ...` or
/// `[CAPABILITY ...]`) into `caps`.
pub(crate) fn parse_capabilities_str(
    raw: &str,
    caps: &mut ImapCapabilities,
) {
    for tok in raw.split_ascii_whitespace() {
        let up = tok.to_ascii_uppercase();
        if up == "CAPABILITY" {
            continue;
        }
        match up.as_str() {
            "IMAP4REV1" => caps.imap4rev1 = true,
            "IMAP4REV2" => caps.imap4rev2 = true,
            "STARTTLS" => caps.starttls = true,
            "LOGINDISABLED" => caps.logindisabled = true,
            "AUTH=PLAIN" => caps.auth_plain = true,
            "AUTH=XOAUTH2" => caps.auth_xoauth2 = true,
            "SASL-IR" => caps.sasl_ir = true,
            "CONDSTORE" => caps.condstore = true,
            "QRESYNC" => {
                caps.qresync = true;
                caps.condstore = true;
            }
            "ENABLE" => caps.enable = true,
            "IDLE" => caps.idle = true,
            "COMPRESS=DEFLATE" => caps.compress_deflate = true,
            "UIDPLUS" => caps.uidplus = true,
            "MOVE" => caps.move_ext = true,
            "LITERAL+" => caps.literal_plus = true,
            "LITERAL-" => caps.literal_minus = true,
            "LIST-STATUS" => caps.list_status = true,
            "SPECIAL-USE" => caps.special_use = true,
            "NAMESPACE" => caps.namespace = true,
            "UTF8=ACCEPT" => caps.utf8_accept = true,
            "X-GM-EXT-1" => caps.gmail_ext = true,
            _ => {}
        }
        if !caps.raw.iter().any(|existing| existing == &up) {
            caps.raw.push(up);
        }
    }
}

/// Parse an untagged `* CAPABILITY ...` or response code
/// `[CAPABILITY ...]` into `caps`.
pub(crate) fn maybe_extract_capabilities(
    line: &RawImapLine,
    caps: &mut ImapCapabilities,
) -> bool {
    let text = line.lossy_text();
    let trimmed = text.trim();
    if let Some(rest) = strip_prefix_ci(trimmed, "* CAPABILITY ") {
        *caps = ImapCapabilities::default();
        parse_capabilities_str(rest, caps);
        return true;
    }
    if let Some(idx) = trimmed.find("[CAPABILITY ")
        && let Some(end_rel) = trimmed[idx + 1..].find(']')
    {
        let inner = &trimmed[idx + 1..idx + 1 + end_rel];
        *caps = ImapCapabilities::default();
        parse_capabilities_str(inner, caps);
        return true;
    }
    false
}

/// Parse an untagged `* LIST (attrs) delim name` line.
pub(crate) fn parse_list_line(
    line: &RawImapLine,
    utf8_enabled: bool,
) -> Option<MailboxEntry> {
    let toks = parse_sexp_tokens(line);
    if toks.len() < 5
        || !toks[0].is_atom_ci("*")
        || !toks[1].is_atom_ci("LIST")
    {
        return None;
    }
    let attrs = toks[2].as_list()?;
    let mut noselect = false;
    let mut special_use = None;
    for a in attrs {
        let Some(name) = a.as_lossy_string() else {
            continue;
        };
        if name.eq_ignore_ascii_case("\\Noselect")
            || name.eq_ignore_ascii_case("\\NonExistent")
        {
            noselect = true;
        } else if is_special_use_attr(&name) {
            special_use = Some(name);
        }
    }
    let delimiter = toks[3].as_lossy_string();
    let raw_name = toks[4].as_lossy_string()?;
    let name = if utf8_enabled {
        raw_name
    } else {
        decode_modified_utf7(&raw_name)
    };
    Some(MailboxEntry {
        name,
        delimiter,
        noselect,
        special_use,
        status: None,
    })
}

fn is_special_use_attr(attr: &str) -> bool {
    [
        "\\All",
        "\\Archive",
        "\\Drafts",
        "\\Flagged",
        "\\Important",
        "\\Junk",
        "\\Sent",
        "\\Trash",
    ]
    .iter()
    .any(|s| attr.eq_ignore_ascii_case(s))
}

/// Parse an untagged `* STATUS <mailbox> (KEY VAL ...)` line.
pub(crate) fn parse_status_line(
    line: &RawImapLine,
    utf8_enabled: bool,
) -> Option<(String, MailboxStatus)> {
    let toks = parse_sexp_tokens(line);
    if toks.len() < 4
        || !toks[0].is_atom_ci("*")
        || !toks[1].is_atom_ci("STATUS")
    {
        return None;
    }
    let raw_name = toks[2].as_lossy_string()?;
    let name = if utf8_enabled {
        raw_name
    } else {
        decode_modified_utf7(&raw_name)
    };
    let pairs = toks[3].as_list()?;
    let mut st = MailboxStatus::default();
    let mut i = 0usize;
    while i + 1 < pairs.len() {
        if let ImapValue::Atom(key) = &pairs[i] {
            if key.eq_ignore_ascii_case("MESSAGES") {
                st.messages = pairs[i + 1].as_u32();
            } else if key.eq_ignore_ascii_case("UNSEEN") {
                st.unseen = pairs[i + 1].as_u32();
            } else if key.eq_ignore_ascii_case("UIDNEXT") {
                st.uidnext = pairs[i + 1].as_u32();
            } else if key.eq_ignore_ascii_case("UIDVALIDITY") {
                st.uidvalidity = pairs[i + 1].as_u32();
            } else if key.eq_ignore_ascii_case("HIGHESTMODSEQ") {
                st.highest_modseq = pairs[i + 1].as_u64();
            }
        }
        i += 2;
    }
    Some((name, st))
}

/// Apply an untagged response emitted during `EXAMINE` into `sel`.
pub(crate) fn apply_examine_untagged(
    line: &RawImapLine,
    sel: &mut SelectedMailbox,
) {
    let text = line.lossy_text();
    let trimmed = text.trim();
    if let Some(rest) = strip_prefix_ci(trimmed, "* OK ") {
        let (code_opt, _) = split_response_code(rest);
        if let Some(code) = code_opt {
            apply_examine_code(&code, sel);
        }
        return;
    }
    if let Some(rest) =
        strip_prefix_ci(trimmed, "* VANISHED (EARLIER) ")
    {
        let mut uids = parse_uid_set(rest);
        sel.vanished.append(&mut uids);
        return;
    }
    if let Some(rest) = strip_prefix_ci(trimmed, "* VANISHED ") {
        let mut uids = parse_uid_set(rest);
        sel.vanished.append(&mut uids);
        return;
    }
    let toks = parse_sexp_tokens(line);
    if toks.len() >= 3 && toks[0].is_atom_ci("*") {
        if let Some(n) = toks[1].as_u32()
            && toks[2].is_atom_ci("EXISTS")
        {
            sel.exists = n;
            return;
        }
        if toks[2].is_atom_ci("FETCH")
            && let Some(pf) = parse_fetch_line(line)
            && let Some(uid) = pf.uid
            && let Some(flags) = pf.flags
        {
            sel.initial_flag_updates.push(ImapFlagUpdate {
                uid,
                flags,
                modseq: pf.modseq,
                gm_labels: pf.gm_labels,
            });
        }
    }
}

/// Apply response code from `EXAMINE`'s tagged `OK [READ-ONLY]`.
pub(crate) fn apply_examine_code(
    code: &str,
    sel: &mut SelectedMailbox,
) {
    let mut parts = code.split_ascii_whitespace();
    let Some(head) = parts.next() else {
        return;
    };
    let head_up = head.to_ascii_uppercase();
    match head_up.as_str() {
        "UIDVALIDITY" => {
            if let Some(v) = parts.next().and_then(|s| s.parse().ok())
            {
                sel.uidvalidity = v;
            }
        }
        "UIDNEXT" => {
            if let Some(v) = parts.next().and_then(|s| s.parse().ok())
            {
                sel.uidnext = v;
            }
        }
        "HIGHESTMODSEQ" => {
            if let Some(v) = parts.next().and_then(|s| s.parse().ok())
            {
                sel.highest_modseq = Some(v);
            }
        }
        "NOMODSEQ" => {
            sel.nomodseq = true;
            sel.highest_modseq = None;
        }
        "READ-ONLY" => sel.read_only = true,
        _ => {}
    }
}

/// Parse an untagged `* <seq> FETCH (...)` response.
pub(crate) fn parse_fetch_line(
    line: &RawImapLine,
) -> Option<ParsedFetch> {
    let toks = parse_sexp_tokens(line);
    if toks.len() < 4
        || !toks[0].is_atom_ci("*")
        || !toks[2].is_atom_ci("FETCH")
    {
        return None;
    }
    let _seq = toks[1].as_u32()?;
    let items = toks[3].as_list()?;
    let mut out = ParsedFetch::default();

    let mut i = 0usize;
    while i + 1 < items.len() {
        let key = match &items[i] {
            ImapValue::Atom(s) => s.as_str(),
            _ => {
                i += 1;
                continue;
            }
        };
        let val = &items[i + 1];
        if key.eq_ignore_ascii_case("UID") {
            out.uid = val.as_u32();
        } else if key.eq_ignore_ascii_case("RFC822.SIZE") {
            out.size = val.as_u64();
        } else if key.eq_ignore_ascii_case("INTERNALDATE") {
            out.internaldate = val
                .as_lossy_string()
                .and_then(|s| parse_imap_internaldate(&s));
        } else if key.eq_ignore_ascii_case("FLAGS") {
            if let Some(list) = val.as_list() {
                let raw_strs: Vec<String> = list
                    .iter()
                    .filter_map(ImapValue::as_lossy_string)
                    .collect();
                out.flags = Some(ImapFlags::from_tokens(
                    raw_strs.iter().map(String::as_str),
                ));
            }
        } else if key.eq_ignore_ascii_case("MODSEQ") {
            out.modseq = val
                .as_list()
                .and_then(|l| l.first())
                .and_then(ImapValue::as_u64)
                .or_else(|| val.as_u64());
        } else if key.eq_ignore_ascii_case("ENVELOPE") {
            if let Some(env_list) = val.as_list() {
                out.envelope = parse_envelope(env_list);
            }
        } else if key.eq_ignore_ascii_case("X-GM-MSGID") {
            out.gm_msgid = val.as_u64();
        } else if key.eq_ignore_ascii_case("X-GM-LABELS") {
            if let Some(list) = val.as_list() {
                let labels: Vec<String> = list
                    .iter()
                    .filter_map(ImapValue::as_lossy_string)
                    .map(|s| decode_modified_utf7(&s))
                    .collect();
                out.gm_labels = Some(labels);
            }
        } else if is_body_full_key(key) {
            if let Some(b) = val.as_bytes() {
                out.body = Some(b.to_vec());
            }
        } else if is_body_references_key(key)
            && let Some(raw_hdr) = val.as_lossy_string()
        {
            out.references = extract_references_header(&raw_hdr);
        }
        i += 2;
    }
    Some(out)
}

fn is_body_full_key(key: &str) -> bool {
    key.eq_ignore_ascii_case("BODY[]")
        || key.eq_ignore_ascii_case("RFC822")
        || key.to_ascii_uppercase().starts_with("BODY[]<")
}

fn is_body_references_key(key: &str) -> bool {
    let up = key.to_ascii_uppercase();
    up.starts_with("BODY[HEADER.FIELDS") && up.contains("REFERENCES")
}

fn extract_references_header(raw: &str) -> Option<String> {
    let mut collecting = false;
    let mut acc = String::new();
    for line in raw.split('\n') {
        let l = line.trim_end_matches('\r');
        if l.is_empty() {
            break;
        }
        if l.starts_with(' ') || l.starts_with('\t') {
            if collecting {
                acc.push(' ');
                acc.push_str(l.trim());
            }
            continue;
        }
        if let Some((name, val)) = l.split_once(':') {
            if name.trim().eq_ignore_ascii_case("References") {
                collecting = true;
                if !acc.is_empty() {
                    acc.push(' ');
                }
                acc.push_str(val.trim());
            } else {
                collecting = false;
            }
        }
    }
    let trimmed = acc.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn parse_envelope(list: &[ImapValue]) -> Option<ImapEnvelope> {
    if list.len() < 10 {
        return None;
    }
    Some(ImapEnvelope {
        date: list[0].as_lossy_string(),
        subject: list[1].as_lossy_string(),
        from: parse_address_list(&list[2]),
        sender: parse_address_list(&list[3]),
        reply_to: parse_address_list(&list[4]),
        to: parse_address_list(&list[5]),
        cc: parse_address_list(&list[6]),
        bcc: parse_address_list(&list[7]),
        in_reply_to: list[8].as_lossy_string(),
        message_id: list[9].as_lossy_string(),
    })
}

fn parse_address_list(val: &ImapValue) -> Vec<ImapAddress> {
    let Some(list) = val.as_list() else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(list.len());
    for entry in list {
        let Some(tuple) = entry.as_list() else {
            continue;
        };
        if tuple.len() < 4 {
            continue;
        }
        out.push(ImapAddress {
            name: tuple[0].as_lossy_string(),
            mailbox: tuple[2].as_lossy_string(),
            host: tuple[3].as_lossy_string(),
        });
    }
    out
}

/// Parse an untagged `* SEARCH <uid> ...` response line.
pub(crate) fn parse_search_line(
    line: &RawImapLine,
) -> Option<Vec<u32>> {
    let toks = parse_sexp_tokens(line);
    if toks.len() < 2
        || !toks[0].is_atom_ci("*")
        || !toks[1].is_atom_ci("SEARCH")
    {
        return None;
    }
    let mut out = Vec::with_capacity(toks.len().saturating_sub(2));
    for tok in &toks[2..] {
        if let Some(u) = tok.as_u32()
            && u > 0
        {
            out.push(u);
        }
    }
    Some(out)
}

/// Interpret an untagged line received while in RFC 2177 `IDLE`.
pub(crate) fn parse_idle_untagged(
    line: &RawImapLine,
) -> Option<IdleOutcome> {
    let text = line.lossy_text();
    let trimmed = text.trim();
    if let Some(rest) = strip_prefix_ci(trimmed, "* BYE ") {
        return Some(IdleOutcome::ServerBye(rest.trim().to_owned()));
    }
    let toks = parse_sexp_tokens(line);
    if toks.len() < 3 || !toks[0].is_atom_ci("*") {
        return None;
    }
    let num = toks[1].as_u32()?;
    if toks[2].is_atom_ci("EXISTS") {
        Some(IdleOutcome::Exists(num))
    } else if toks[2].is_atom_ci("EXPUNGE") {
        Some(IdleOutcome::Expunge(num))
    } else if toks[2].is_atom_ci("FETCH") {
        Some(IdleOutcome::FetchChanged)
    } else {
        None
    }
}

/// Parse an RFC 3501 `INTERNALDATE` string (e.g.
/// `"29-Dec-2026 03:00:00 +0800"`) into Unix epoch seconds.
#[must_use]
pub fn parse_imap_internaldate(raw: &str) -> Option<i64> {
    let mut parts = raw.trim().split_ascii_whitespace();
    let date_part = parts.next()?;
    let time_part = parts.next()?;
    let tz_part = parts.next()?;

    let mut d = date_part.split('-');
    let day: i64 = d.next()?.parse().ok()?;
    let mon = parse_month_abbr(d.next()?)?;
    let year: i64 = d.next()?.parse().ok()?;
    if !(1..=31).contains(&day) || !(1970..=9999).contains(&year) {
        return None;
    }

    let mut t = time_part.split(':');
    let hour: i64 = t.next()?.parse().ok()?;
    let min: i64 = t.next()?.parse().ok()?;
    let sec: i64 = t.next()?.parse().ok()?;
    if !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }

    let tz_offset = parse_tz_offset(tz_part)?;
    let days = days_from_civil(year, mon, day);
    let secs = days * 86_400 + hour * 3_600 + min * 60 + sec;
    Some(secs - tz_offset)
}

fn parse_month_abbr(m: &str) -> Option<i64> {
    match m.to_ascii_lowercase().as_str() {
        "jan" => Some(1),
        "feb" => Some(2),
        "mar" => Some(3),
        "apr" => Some(4),
        "may" => Some(5),
        "jun" => Some(6),
        "jul" => Some(7),
        "aug" => Some(8),
        "sep" => Some(9),
        "oct" => Some(10),
        "nov" => Some(11),
        "dec" => Some(12),
        _ => None,
    }
}

fn parse_tz_offset(raw: &str) -> Option<i64> {
    let b = raw.as_bytes();
    if b.len() != 5 {
        return None;
    }
    let sign = match b[0] {
        b'+' => 1i64,
        b'-' => -1i64,
        _ => return None,
    };
    let hh: i64 = raw.get(1..3)?.parse().ok()?;
    let mm: i64 = raw.get(3..5)?.parse().ok()?;
    if hh > 23 || mm > 59 {
        return None;
    }
    Some(sign * (hh * 3_600 + mm * 60))
}

/// Howard Hinnant's proleptic Gregorian `days_from_civil` algorithm
/// returning days since `1970-01-01`.
const fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::sexp::LineSeg;
    use crate::types::{IMAP_FLAG_FLAGGED, IMAP_FLAG_SEEN};

    #[test]
    fn parses_internaldate_with_timezone() {
        assert_eq!(
            parse_imap_internaldate("01-Jan-1970 00:00:00 +0000"),
            Some(0)
        );
        assert_eq!(
            parse_imap_internaldate("29-Dec-2026 08:00:00 +0800"),
            parse_imap_internaldate("29-Dec-2026 00:00:00 +0000")
        );
    }

    #[test]
    fn parses_gmail_fetch_envelope_and_references() {
        let line = RawImapLine {
            segments: vec![
                LineSeg::Text(
                    concat!(
                        "* 1 FETCH (UID 101 ",
                        "FLAGS (\\Seen \\Flagged $Work) ",
                        "RFC822.SIZE 4096 ",
                        "INTERNALDATE \"29-Dec-2026 ",
                        "03:00:00 +0000\" ",
                        "MODSEQ (77) X-GM-MSGID 1800123456789 ",
                        "X-GM-LABELS (\"\\\\Inbox\" ",
                        "\"&ZeVnLIqe-\") ",
                        "ENVELOPE (\"Tue, 29 Dec 2026 ",
                        "03:00:00 +0000\" ",
                        "\"Re: Patch\" ",
                        "((\"Alice\" NIL \"alice\" ",
                        "\"example.org\")) ",
                        "NIL NIL ",
                        "((\"List\" NIL \"dev\" ",
                        "\"example.org\")) ",
                        "NIL NIL \"<root@example.org>\" ",
                        "\"<child@example.org>\") ",
                        "BODY[HEADER.FIELDS (REFERENCES)] "
                    )
                    .as_bytes()
                    .to_vec(),
                ),
                LineSeg::Literal(
                    concat!(
                        "References: <root@example.org>\r\n",
                        "\t<mid@example.org>\r\n\r\n"
                    )
                    .as_bytes()
                    .to_vec(),
                ),
                LineSeg::Text(b")".to_vec()),
            ],
        };
        let pf = parse_fetch_line(&line);
        assert!(pf.is_some());
        if let Some(pf) = pf {
            assert_eq!(pf.uid, Some(101));
            assert_eq!(pf.size, Some(4096));
            assert_eq!(pf.modseq, Some(77));
            assert_eq!(pf.gm_msgid, Some(1_800_123_456_789));
            assert_eq!(
                pf.gm_labels,
                Some(vec!["\\Inbox".to_owned(), "日本語".to_owned()])
            );
            let fl = pf.flags.unwrap_or_default();
            assert_eq!(fl.bits, IMAP_FLAG_SEEN | IMAP_FLAG_FLAGGED);
            assert_eq!(fl.keywords, vec!["$Work"]);
            assert_eq!(
                pf.references.as_deref(),
                Some("<root@example.org> <mid@example.org>")
            );
            let env = pf.envelope.unwrap_or_default();
            assert_eq!(env.subject.as_deref(), Some("Re: Patch"));
            assert_eq!(
                env.message_id.as_deref(),
                Some("<child@example.org>")
            );
            assert_eq!(
                env.from[0].format_display().as_deref(),
                Some("Alice <alice@example.org>")
            );
        }
    }

    #[test]
    fn parses_list_and_examine_qresync_responses() {
        let list = RawImapLine::from_text(concat!(
            "* LIST (\\HasNoChildren \\All) ",
            "\"/\" \"[Gmail]/All Mail\""
        ));
        let entry = parse_list_line(&list, false);
        assert!(entry.is_some());
        if let Some(e) = entry {
            assert_eq!(e.name, "[Gmail]/All Mail");
            assert_eq!(e.special_use.as_deref(), Some("\\All"));
            assert!(!e.noselect);
        }

        let mut sel = SelectedMailbox::default();
        apply_examine_untagged(
            &RawImapLine::from_text("* 15 EXISTS"),
            &mut sel,
        );
        apply_examine_untagged(
            &RawImapLine::from_text(
                "* OK [UIDVALIDITY 98765] UIDs valid",
            ),
            &mut sel,
        );
        apply_examine_untagged(
            &RawImapLine::from_text(
                "* OK [HIGHESTMODSEQ 42] Highest",
            ),
            &mut sel,
        );
        apply_examine_untagged(
            &RawImapLine::from_text("* VANISHED (EARLIER) 1:3,7"),
            &mut sel,
        );
        assert_eq!(sel.exists, 15);
        assert_eq!(sel.uidvalidity, 98765);
        assert_eq!(sel.highest_modseq, Some(42));
        assert_eq!(sel.vanished, vec![1, 2, 3, 7]);
    }
}
