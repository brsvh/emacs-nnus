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

//! Declarative article washing transforms applied during MIME decode.
//!
//! All transformations operate in memory without mutating raw `.nnpk`
//! bytes, and preserve inline OpenPGP armor blocks and unified diffs
//! during prose-level washes unless explicitly requested.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::charset::{decode_rfc2047_header, decode_text_bytes};
use crate::parts::{DecodedPart, PartKind, PartPayload};

/// Date header display transformation mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DateFormatMode {
    /// Default RFC 3339 header value from MIME parsing.
    #[default]
    Default,
    /// Original raw `Date:` header string verbatim.
    Original,
    /// Universal Time (`Mon, 01 Dec 2025 10:00:00 UT`).
    Ut,
    /// Local timezone (`Mon, 01 Dec 2025 18:00:00 +0800`).
    Local,
    /// Basic ISO-8601 (`20251201T180000+0800`).
    Iso8601,
    /// Readable English (`the 1st of December 2025 at 18:00`).
    English,
    /// Relative elapsed time (`3 days, 2 hours ago`).
    Lapsed,
}

/// Header folding display mode.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HeaderFoldMode {
    /// Default header formatting.
    #[default]
    Default,
    /// Fold long headers across continuation lines.
    Fold,
    /// Unfold multi-line headers into single logical lines.
    Unfold,
    /// Fold `Newsgroups` and `Followup-To` headers across commas.
    FoldNewsgroups,
}

/// Citation folding/hiding policy override.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum QuoteHideMode {
    /// Default `quote_fold` (`>= 4` lines) behavior.
    #[default]
    Default,
    /// Collapse all cited blocks regardless of line count.
    All,
    /// Collapse cited blocks preceded by an attribution line.
    Maybe,
    /// Collapse cited blocks only in non-root followups.
    Followups,
    /// Expand all cited blocks regardless of `quote_fold`.
    Show,
}

/// Declarative decoding and washing switches for
/// [`crate::decode_article`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "declarative washing switches map to independent options"
)]
pub struct WashOptions {
    /// Emit `text/html` parts as raw HTML source instead of text.
    pub html_source: bool,
    /// Expand all children of `multipart/alternative`.
    pub view_all_parts: bool,
    /// Decode RFC 2047 encoded words in headers and body.
    pub decode_mime_words: bool,
    /// Header folding transformation.
    pub header_fold: HeaderFoldMode,
    /// Collapse excessive whitespace inside headers.
    pub remove_header_whitespace: bool,
    /// Date header formatting mode.
    pub date_mode: DateFormatMode,
    /// Client local UTC offset in seconds for local date formats.
    pub tz_offset_secs: i32,
    /// Optional reference Unix epoch for `DateFormatMode::Lapsed`.
    pub now_epoch: Option<i64>,
    /// Strip carriage-return (`\r`) characters.
    pub strip_cr: bool,
    /// Strip trailing spaces/tabs on each body line.
    pub strip_trailing_space: bool,
    /// Strip leading spaces/tabs on each body line.
    pub strip_leading_space: bool,
    /// Strip all blank lines.
    pub strip_all_blank_lines: bool,
    /// Strip leading, trailing, and multiple blank lines.
    pub strip_blank_lines: bool,
    /// Collapse consecutive blank lines to a single blank line.
    pub strip_multiple_blank_lines: bool,
    /// Strip leading blank lines (`W E l`).
    pub strip_leading_blank_lines: bool,
    /// Strip trailing blank lines (`W E t`).
    pub strip_trailing_blank_lines: bool,
    /// Citation folding override (`W W c`/`W W C`/`W W C-c`).
    pub hide_citation: QuoteHideMode,
    /// Whether the article is a followup (`depth > 0` or has Refs).
    pub is_followup: bool,
    /// Hide signature parts (`W W s`).
    pub hide_signature: bool,
    /// Hide inline PEM / OpenPGP armor blocks (`W W P`).
    pub hide_pem: bool,
    /// Strip mailing-list footer banners (`W W B`).
    pub strip_banner: bool,
    /// Strip mailing-list `[tag]` identifiers from Subject (`W W l`).
    pub hide_list_identifiers: bool,
    /// Strip embedded RFC 5322 header blocks in body (`W a`).
    pub strip_headers_in_body: bool,
    /// Remove form-feed (`^L`) page breaks (`W l`).
    pub stop_page_breaking: bool,
    /// Caesar cipher rotation shift (`W r` / `C-c C-r`).
    pub caesar_shift: Option<u8>,
    /// Decode Morse code sequences in body (`W m`).
    pub decode_morse: bool,
    /// Decode raw Quoted-Printable `=XX` sequences in body (`W q`).
    pub decode_qp: bool,
    /// Decode raw Base64 blocks in body (`W 6`).
    pub decode_base64: bool,
    /// Decode HZ-GB-2312 `~{...~}` runs (`W Z`).
    pub decode_hz: bool,
    /// Decode IDNA `xn--` Punycode labels (`W i`).
    pub decode_idna: bool,
    /// Translate smartquotes and Windows-1252 punctuation (`W d`).
    pub smartquotes: bool,
    /// Transliterate Unicode punctuation/letters to ASCII (`W U`).
    pub non_ascii: bool,
    /// Strip ANSI CSI/OSC escape sequences (`W A`).
    pub treat_ansi: bool,
    /// Resolve backspace overstrike sequences (`W o`).
    pub treat_overstrike: bool,
    /// Capitalize first word of each sentence (`W C`).
    pub capitalize_sentences: bool,
    /// Upgrade emoji-capable symbols to emoji presentation (`W D e`).
    pub emojize: bool,
    /// Unwrap hard-wrapped Outlook citation lines (`W Y u`).
    pub outlook_unwrap: bool,
    /// Repair broken Outlook attribution headers (`W Y a`).
    pub outlook_attribution: bool,
    /// Rearrange Outlook top-posted citations (`W Y c`).
    pub outlook_citation: bool,
    /// Reflow cited and prose paragraphs to `fill_column` (`W w`).
    pub fill_cited: bool,
    /// Wrap only lines exceeding `fill_column` (`W Q`).
    pub fill_long_lines: bool,
    /// Target column width for filling (default `72`).
    pub fill_column: u16,
    /// Omit image parts (`W D D`).
    pub remove_images: bool,
    /// Synthesize missing `multipart/mixed` from body boundary.
    pub repair_multipart: bool,
}

impl Default for WashOptions {
    fn default() -> Self {
        Self {
            html_source: false,
            view_all_parts: false,
            decode_mime_words: true,
            header_fold: HeaderFoldMode::Default,
            remove_header_whitespace: false,
            date_mode: DateFormatMode::Default,
            tz_offset_secs: 0,
            now_epoch: None,
            strip_cr: false,
            strip_trailing_space: false,
            strip_leading_space: false,
            strip_all_blank_lines: false,
            strip_blank_lines: false,
            strip_multiple_blank_lines: false,
            strip_leading_blank_lines: false,
            strip_trailing_blank_lines: false,
            hide_citation: QuoteHideMode::Default,
            is_followup: false,
            hide_signature: false,
            hide_pem: false,
            strip_banner: false,
            hide_list_identifiers: false,
            strip_headers_in_body: false,
            stop_page_breaking: false,
            caesar_shift: None,
            decode_morse: false,
            decode_qp: false,
            decode_base64: false,
            decode_hz: false,
            decode_idna: false,
            smartquotes: false,
            non_ascii: false,
            treat_ansi: false,
            treat_overstrike: false,
            capitalize_sentences: false,
            emojize: false,
            outlook_unwrap: false,
            outlook_attribution: false,
            outlook_citation: false,
            fill_cited: false,
            fill_long_lines: false,
            fill_column: 72,
            remove_images: false,
            repair_multipart: false,
        }
    }
}

impl WashOptions {
    /// Return `true` when no non-default washing switches are active.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        !self.html_source
            && !self.view_all_parts
            && self.decode_mime_words
            && matches!(self.header_fold, HeaderFoldMode::Default)
            && !self.remove_header_whitespace
            && matches!(self.date_mode, DateFormatMode::Default)
            && !self.has_body_wash()
            && matches!(self.hide_citation, QuoteHideMode::Default)
            && !self.hide_signature
            && !self.hide_list_identifiers
            && !self.remove_images
            && !self.repair_multipart
    }

    /// Return `true` when any text-level body wash switch is active.
    #[must_use]
    pub const fn has_body_wash(&self) -> bool {
        self.strip_cr
            || self.strip_trailing_space
            || self.strip_leading_space
            || self.strip_all_blank_lines
            || self.strip_blank_lines
            || self.strip_multiple_blank_lines
            || self.strip_leading_blank_lines
            || self.strip_trailing_blank_lines
            || self.hide_pem
            || self.strip_banner
            || self.strip_headers_in_body
            || self.stop_page_breaking
            || self.caesar_shift.is_some()
            || self.decode_morse
            || self.decode_qp
            || self.decode_base64
            || self.decode_hz
            || self.decode_idna
            || self.smartquotes
            || self.non_ascii
            || self.treat_ansi
            || self.treat_overstrike
            || self.capitalize_sentences
            || self.emojize
            || self.outlook_unwrap
            || self.outlook_attribution
            || self.outlook_citation
            || self.fill_cited
            || self.fill_long_lines
    }

    /// Return `true` when any header-level wash switch is active.
    #[must_use]
    pub const fn has_header_wash(&self) -> bool {
        !self.decode_mime_words
            || !matches!(self.header_fold, HeaderFoldMode::Default)
            || self.remove_header_whitespace
            || !matches!(self.date_mode, DateFormatMode::Default)
            || self.hide_list_identifiers
            || self.decode_idna
    }
}

/// Apply header-level washing transforms in place.
pub(crate) fn wash_headers(
    headers: &mut [(String, String)],
    raw_headers: &[(String, String)],
    date_epoch: Option<i64>,
    opts: &WashOptions,
) {
    if !opts.has_header_wash() {
        return;
    }

    for (name, val) in headers.iter_mut() {
        if !opts.decode_mime_words
            && let Some((_, raw_val)) = raw_headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(name))
        {
            *val = raw_val.clone();
        }

        if name.eq_ignore_ascii_case("Date")
            && !matches!(opts.date_mode, DateFormatMode::Default)
        {
            match opts.date_mode {
                DateFormatMode::Default => {}
                DateFormatMode::Original => {
                    if let Some((_, raw_val)) = raw_headers
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("Date"))
                    {
                        *val = raw_val.trim().to_owned();
                    }
                }
                mode => {
                    if let Some(ep) = date_epoch {
                        *val = format_date_epoch(
                            ep,
                            mode,
                            opts.tz_offset_secs,
                            opts.now_epoch,
                        );
                    }
                }
            }
        }

        if opts.hide_list_identifiers
            && name.eq_ignore_ascii_case("Subject")
        {
            *val = strip_list_identifiers(val);
        }

        if opts.decode_idna {
            *val = decode_idna_in_text(val);
        }

        if opts.remove_header_whitespace {
            *val = collapse_header_whitespace(val);
        }

        match opts.header_fold {
            HeaderFoldMode::Default => {}
            HeaderFoldMode::Unfold => {
                *val = unfold_header_value(val);
            }
            HeaderFoldMode::Fold => {
                *val = fold_header_value(name, val, 72);
            }
            HeaderFoldMode::FoldNewsgroups => {
                if name.eq_ignore_ascii_case("Newsgroups")
                    || name.eq_ignore_ascii_case("Followup-To")
                {
                    *val = fold_comma_header(val);
                }
            }
        }
    }
}

/// Apply text-level body washing transforms while protecting inline
/// OpenPGP armor blocks and unified diffs during prose-level washes.
#[must_use]
pub(crate) fn wash_body_text(
    input: String,
    charset_override: Option<&str>,
    opts: &WashOptions,
) -> String {
    if !opts.has_body_wash() {
        return input;
    }

    let mut text = input;

    // 1. Explicit decoding / cipher transforms operate on full body.
    //    Decode Base64 before Quoted-Printable so `==\n` padding is
    //    never consumed as a QP soft line break.
    if opts.decode_base64 {
        text = decode_base64_blocks(&text, charset_override);
    }
    if opts.decode_qp {
        text = decode_quoted_printable_body(&text, charset_override);
    }
    if opts.decode_hz {
        text = decode_hz_gb2312(&text);
    }
    if let Some(shift) = opts.caesar_shift {
        text = caesar_rotate(&text, shift);
    }
    if opts.decode_morse {
        text = decode_morse_body(&text);
    }
    if opts.decode_idna {
        text = decode_idna_in_text(&text);
    }
    if opts.decode_mime_words && text.contains("=?") {
        // Only decode MIME words in body if another decode pass
        // exposed them or caller explicitly requested wash.
        text = decode_rfc2047_header(text);
    }

    // 2. Structural cleanup transforms.
    if opts.strip_cr {
        text = text.replace('\r', "");
    }
    if opts.treat_ansi {
        text = strip_ansi_sequences(&text);
    }
    if opts.treat_overstrike {
        text = strip_overstrike(&text);
    }
    if opts.stop_page_breaking {
        text = text.replace('\x0c', "");
    }
    if opts.strip_headers_in_body {
        text = strip_headers_in_body(&text);
    }
    if opts.hide_pem {
        text = hide_pem_blocks(&text);
    }
    if opts.strip_banner {
        text = strip_mailing_list_banner(&text);
    }
    if opts.outlook_unwrap {
        text = outlook_unwrap_citations(&text);
    }
    if opts.outlook_attribution {
        text = outlook_repair_attribution(&text);
    }
    if opts.outlook_citation {
        text = outlook_rearrange_citation(&text);
    }

    // 3. Prose-level transforms preserve inline PGP & unified diffs.
    let needs_prose = opts.smartquotes
        || opts.non_ascii
        || opts.emojize
        || opts.capitalize_sentences
        || opts.strip_leading_space
        || opts.strip_trailing_space
        || opts.strip_all_blank_lines
        || opts.strip_blank_lines
        || opts.strip_multiple_blank_lines
        || opts.strip_leading_blank_lines
        || opts.strip_trailing_blank_lines
        || opts.fill_cited
        || opts.fill_long_lines;

    if needs_prose {
        text = apply_prose_preserving_protected(&text, opts);
    }

    text
}

/// Apply part-level hiding/folding washes (`W W s`, `W W c/C/C-c`,
/// `W D D`).
pub(crate) fn apply_part_wash(
    parts: &mut Vec<DecodedPart>,
    opts: &WashOptions,
) {
    if opts.hide_signature {
        parts.retain(|p| p.kind != PartKind::Signature);
    }
    if opts.remove_images {
        parts.retain(|p| p.kind != PartKind::Image);
    }

    match opts.hide_citation {
        QuoteHideMode::Default => {}
        QuoteHideMode::All => {
            for p in parts.iter_mut() {
                if p.kind == PartKind::Quote {
                    p.fold = true;
                }
            }
        }
        QuoteHideMode::Show => {
            for p in parts.iter_mut() {
                if p.kind == PartKind::Quote {
                    p.fold = false;
                }
            }
        }
        QuoteHideMode::Followups => {
            if opts.is_followup {
                for p in parts.iter_mut() {
                    if p.kind == PartKind::Quote {
                        p.fold = true;
                    }
                }
            }
        }
        QuoteHideMode::Maybe => {
            let mut prev_has_attr = false;
            for p in parts.iter_mut() {
                if p.kind == PartKind::Quote {
                    if prev_has_attr {
                        p.fold = true;
                    }
                    prev_has_attr = false;
                } else if p.kind == PartKind::Text {
                    prev_has_attr = match &p.payload {
                        PartPayload::Text(s) => {
                            ends_with_attribution(s)
                        }
                        PartPayload::Binary(_) => false,
                    };
                } else {
                    prev_has_attr = false;
                }
            }
        }
    }
}

fn ends_with_attribution(text: &str) -> bool {
    let Some(last) =
        text.lines().rev().find(|l| !l.trim().is_empty())
    else {
        return false;
    };
    let lower = last.trim().to_ascii_lowercase();
    (lower.ends_with(':') || lower.ends_with("wrote:"))
        && (lower.contains("wrote")
            || lower.contains("writes")
            || lower.contains("said")
            || lower.starts_with("on ")
            || lower.starts_with("in article ")
            || lower.starts_with("in message "))
}

// -------------------------------------------------------------------
// Date formatting (aligned with Gnus `article-make-date-line`)
// -------------------------------------------------------------------

const WEEKDAYS: [&str; 7] =
    ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
const MONTHS_SHORT: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep",
    "Oct", "Nov", "Dec",
];
const MONTHS_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

#[derive(Debug, Clone, Copy)]
struct CivilDateTime {
    year: i64,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    weekday: usize,
}

fn epoch_to_civil(epoch: i64, offset_secs: i32) -> CivilDateTime {
    let shifted = epoch.saturating_add(i64::from(offset_secs));
    let days = shifted.div_euclid(86_400);
    let secs_of_day = shifted.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    // 1970-01-01 was Thursday (index 4).
    let weekday = (days + 4).rem_euclid(7) as usize;
    let (year, month, day) = civil_from_days(days);
    CivilDateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        weekday,
    }
}

/// Civil-from-days conversion (days since 1970-01-01).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe =
        (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

fn format_tz_offset(offset_secs: i32) -> String {
    let sign = if offset_secs < 0 { '-' } else { '+' };
    let abs = i64::from(offset_secs).abs();
    let hours = abs / 3_600;
    let mins = (abs % 3_600) / 60;
    format!("{sign}{hours:02}{mins:02}")
}

fn ordinal_day(day: u32) -> String {
    let suffix = match day % 100 {
        11..=13 => "th",
        _ => match day % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        },
    };
    format!("{day}{suffix}")
}

/// Format a Unix epoch timestamp according to Gnus `W T *` formats.
#[must_use]
pub fn format_date_epoch(
    epoch: i64,
    mode: DateFormatMode,
    tz_offset_secs: i32,
    now_epoch: Option<i64>,
) -> String {
    match mode {
        DateFormatMode::Default | DateFormatMode::Original => {
            let dt = epoch_to_civil(epoch, 0);
            format!(
                "{}, {:02} {} {:04} {:02}:{:02}:{:02} +0000",
                WEEKDAYS[dt.weekday],
                dt.day,
                MONTHS_SHORT[(dt.month as usize).saturating_sub(1)],
                dt.year,
                dt.hour,
                dt.minute,
                dt.second
            )
        }
        DateFormatMode::Ut => {
            let dt = epoch_to_civil(epoch, 0);
            format!(
                "{}, {:02} {} {:04} {:02}:{:02}:{:02} UT",
                WEEKDAYS[dt.weekday],
                dt.day,
                MONTHS_SHORT[(dt.month as usize).saturating_sub(1)],
                dt.year,
                dt.hour,
                dt.minute,
                dt.second
            )
        }
        DateFormatMode::Local => {
            let dt = epoch_to_civil(epoch, tz_offset_secs);
            let tz = format_tz_offset(tz_offset_secs);
            format!(
                "{}, {:02} {} {:04} {:02}:{:02}:{:02} {tz}",
                WEEKDAYS[dt.weekday],
                dt.day,
                MONTHS_SHORT[(dt.month as usize).saturating_sub(1)],
                dt.year,
                dt.hour,
                dt.minute,
                dt.second
            )
        }
        DateFormatMode::Iso8601 => {
            let dt = epoch_to_civil(epoch, tz_offset_secs);
            let tz = format_tz_offset(tz_offset_secs);
            format!(
                "{:04}{:02}{:02}T{:02}{:02}{:02}{tz}",
                dt.year,
                dt.month,
                dt.day,
                dt.hour,
                dt.minute,
                dt.second
            )
        }
        DateFormatMode::English => {
            let dt = epoch_to_civil(epoch, tz_offset_secs);
            format!(
                "the {} of {} {:04} at {:02}:{:02}",
                ordinal_day(dt.day),
                MONTHS_FULL[(dt.month as usize).saturating_sub(1)],
                dt.year,
                dt.hour,
                dt.minute
            )
        }
        DateFormatMode::Lapsed => {
            let now = now_epoch.unwrap_or_else(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs() as i64)
            });
            format_lapsed(now.saturating_sub(epoch))
        }
    }
}

fn format_lapsed(delta_secs: i64) -> String {
    let future = delta_secs < 0;
    let mut rem = delta_secs.unsigned_abs();
    let units: [(&str, &str, u64); 6] = [
        ("year", "years", 31_557_600),
        ("week", "weeks", 604_800),
        ("day", "days", 86_400),
        ("hour", "hours", 3_600),
        ("minute", "minutes", 60),
        ("second", "seconds", 1),
    ];
    let mut parts = Vec::new();
    for (sg, pl, secs) in units {
        let n = rem / secs;
        if n > 0 {
            rem %= secs;
            parts.push(format!(
                "{n} {}",
                if n == 1 { sg } else { pl }
            ));
        }
    }
    if parts.is_empty() {
        parts.push("0 seconds".to_owned());
    }
    let joined = parts.join(", ");
    if future {
        format!("in {joined}")
    } else {
        format!("{joined} ago")
    }
}

// -------------------------------------------------------------------
// Header washing helpers
// -------------------------------------------------------------------

fn collapse_header_whitespace(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    let mut prev_ws = true;
    for ch in val.chars() {
        if ch == ' ' || ch == '\t' || ch == '\r' || ch == '\n' {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn unfold_header_value(val: &str) -> String {
    let mut out = String::with_capacity(val.len());
    let mut lines = val.lines();
    if let Some(first) = lines.next() {
        out.push_str(first.trim_end());
    }
    for line in lines {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(trimmed);
        }
    }
    out
}

fn fold_header_value(name: &str, val: &str, width: usize) -> String {
    let unfolded = unfold_header_value(val);
    let prefix_len = name.len() + 2;
    if prefix_len + unfolded.len() <= width {
        return unfolded;
    }
    let mut out = String::with_capacity(unfolded.len() + 16);
    let mut col = prefix_len;
    for word in unfolded.split_whitespace() {
        if col > prefix_len && col + 1 + word.len() > width {
            out.push_str("\n  ");
            col = 2;
        } else if !out.is_empty() {
            out.push(' ');
            col += 1;
        }
        out.push_str(word);
        col += word.len();
    }
    out
}

fn fold_comma_header(val: &str) -> String {
    let items: Vec<&str> = val
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if items.len() <= 1 {
        return val.trim().to_owned();
    }
    items.join(",\n  ")
}

fn strip_list_identifiers(subject: &str) -> String {
    let mut rest = subject.trim();
    let mut prefix = String::new();
    while rest.len() >= 3
        && (rest[..3].eq_ignore_ascii_case("re:")
            || (rest.len() >= 4
                && rest[..4].eq_ignore_ascii_case("fwd:")))
    {
        if rest[..3].eq_ignore_ascii_case("re:") {
            prefix.push_str(&rest[..3]);
            prefix.push(' ');
            rest = rest[3..].trim_start();
        } else {
            prefix.push_str(&rest[..4]);
            prefix.push(' ');
            rest = rest[4..].trim_start();
        }
    }
    while let Some(after_open) = rest.strip_prefix('[') {
        let Some(close) = after_open.find(']') else {
            break;
        };
        let tag = &after_open[..close];
        if tag.is_empty()
            || tag.len() > 40
            || tag.contains('\n')
            || tag.contains('[')
        {
            break;
        }
        rest = after_open[close + 1..].trim_start();
    }
    let mut out = prefix;
    out.push_str(rest);
    out.trim().to_owned()
}

// -------------------------------------------------------------------
// Encoding & cipher washes (QP, Base64, HZ, Caesar, Morse, IDNA)
// -------------------------------------------------------------------

/// Caesar-rotate ASCII letters by `shift` (`13` = ROT13).
#[must_use]
pub fn caesar_rotate(text: &str, shift: u8) -> String {
    let s = shift % 26;
    if s == 0 {
        return text.to_owned();
    }
    text.chars()
        .map(|c| match c {
            'a'..='z' => {
                let b = (c as u8 - b'a' + s) % 26 + b'a';
                b as char
            }
            'A'..='Z' => {
                let b = (c as u8 - b'A' + s) % 26 + b'A';
                b as char
            }
            other => other,
        })
        .collect()
}

fn decode_quoted_printable_body(
    text: &str,
    charset_override: Option<&str>,
) -> String {
    let bytes = text.as_bytes();
    let mut raw = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'=' {
            if i + 2 < bytes.len()
                && bytes[i + 1] == b'\r'
                && bytes[i + 2] == b'\n'
            {
                i += 3;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < bytes.len()
                && let (Some(hi), Some(lo)) =
                    (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
            {
                raw.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        raw.push(bytes[i]);
        i += 1;
    }
    decode_text_bytes(&raw, charset_override).text
}

const fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn is_base64_line(line: &str) -> bool {
    let t = line.trim();
    if t.len() < 16 || !t.len().is_multiple_of(4) {
        return false;
    }
    let bytes = t.as_bytes();
    let mut saw_eq = false;
    let mut eq_count = 0usize;
    for &b in bytes {
        if b == b'=' {
            saw_eq = true;
            eq_count += 1;
            if eq_count > 2 {
                return false;
            }
        } else if saw_eq
            || !(b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
        {
            return false;
        }
    }
    true
}

fn decode_base64_bytes(input: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => 64,
            _ => return None,
        };
        vals.push(v);
    }
    if vals.is_empty() || !vals.len().is_multiple_of(4) {
        return None;
    }
    let mut out = Vec::with_capacity((vals.len() / 4) * 3);
    let (chunks, _) = vals.as_chunks::<4>();
    for &[a, b, c, d] in chunks {
        if a == 64 || b == 64 {
            return None;
        }
        out.push((a << 2) | (b >> 4));
        if c != 64 {
            out.push((b << 4) | (c >> 2));
            if d != 64 {
                out.push((c << 6) | d);
            }
        } else if d != 64 {
            return None;
        }
    }
    Some(out)
}

fn decode_base64_blocks(
    text: &str,
    charset_override: Option<&str>,
) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        if is_base64_line(lines[i]) {
            let start = i;
            let mut joined = String::new();
            while i < lines.len() && is_base64_line(lines[i]) {
                joined.push_str(lines[i].trim());
                i += 1;
            }
            if let Some(decoded) = decode_base64_bytes(&joined) {
                let dt =
                    decode_text_bytes(&decoded, charset_override);
                out.push(dt.text);
            } else {
                for &line in &lines[start..i] {
                    out.push(line.to_owned());
                }
            }
        } else {
            out.push(lines[i].to_owned());
            i += 1;
        }
    }
    out.join("\n")
}

/// Decode HZ-GB-2312 (`~{...~}`) runs into UTF-8 using GB18030.
#[must_use]
pub fn decode_hz_gb2312(text: &str) -> String {
    if !text.contains("~{") && !text.contains("~~") {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut gb_buf: Vec<u8> = Vec::new();
    let mut in_gb = false;
    let mut i = 0usize;

    let flush_gb = |buf: &mut Vec<u8>, dst: &mut String| {
        if !buf.is_empty() {
            let (cow, _, _) = encoding_rs::GB18030.decode(buf);
            dst.push_str(&cow);
            buf.clear();
        }
    };

    while i < bytes.len() {
        if !in_gb {
            if bytes[i] == b'~' && i + 1 < bytes.len() {
                match bytes[i + 1] {
                    b'{' => {
                        in_gb = true;
                        i += 2;
                        continue;
                    }
                    b'~' => {
                        out.push('~');
                        i += 2;
                        continue;
                    }
                    b'\n' => {
                        i += 2;
                        continue;
                    }
                    _ => {}
                }
            }
            if let Some(ch) = text[i..].chars().next() {
                out.push(ch);
                i += ch.len_utf8();
            } else {
                i += 1;
            }
        } else if bytes[i] == b'~'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'}'
        {
            flush_gb(&mut gb_buf, &mut out);
            in_gb = false;
            i += 2;
        } else if bytes[i] == b'\n' || bytes[i] == b'\r' {
            flush_gb(&mut gb_buf, &mut out);
            out.push(bytes[i] as char);
            i += 1;
        } else if i + 1 < bytes.len()
            && (0x21..=0x7e).contains(&bytes[i])
            && (0x21..=0x7e).contains(&bytes[i + 1])
        {
            gb_buf.push(bytes[i] | 0x80);
            gb_buf.push(bytes[i + 1] | 0x80);
            i += 2;
        } else {
            flush_gb(&mut gb_buf, &mut out);
            out.push(bytes[i] as char);
            i += 1;
        }
    }
    flush_gb(&mut gb_buf, &mut out);
    out
}

fn morse_char(code: &str) -> Option<char> {
    Some(match code {
        ".-" => 'a',
        "-..." => 'b',
        "-.-." => 'c',
        "-.." => 'd',
        "." => 'e',
        "..-." => 'f',
        "--." => 'g',
        "...." => 'h',
        ".." => 'i',
        ".---" => 'j',
        "-.-" => 'k',
        ".-.." => 'l',
        "--" => 'm',
        "-." => 'n',
        "---" => 'o',
        ".--." => 'p',
        "--.-" => 'q',
        ".-." => 'r',
        "..." => 's',
        "-" => 't',
        "..-" => 'u',
        "...-" => 'v',
        ".--" => 'w',
        "-..-" => 'x',
        "-.--" => 'y',
        "--.." => 'z',
        "-----" => '0',
        ".----" => '1',
        "..---" => '2',
        "...--" => '3',
        "....-" => '4',
        "....." => '5',
        "-...." => '6',
        "--..." => '7',
        "---.." => '8',
        "----." => '9',
        ".-.-.-" => '.',
        "--..--" => ',',
        "..--.." => '?',
        "-.-.--" => '!',
        "-..-." => '/',
        "-....-" => '-',
        _ => return None,
    })
}

fn decode_morse_body(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let tokens: Vec<&str> = line.split_whitespace().collect();
        let morse_tokens = tokens
            .iter()
            .filter(|t| **t == "/" || morse_char(t).is_some())
            .count();
        if tokens.len() >= 2 && morse_tokens == tokens.len() {
            let mut decoded = String::new();
            for tok in tokens {
                if tok == "/" {
                    decoded.push(' ');
                } else if let Some(ch) = morse_char(tok) {
                    decoded.push(ch);
                }
            }
            out.push_str(&decoded);
        } else {
            // Support slash-delimited Morse letters inside words.
            let mut cur = String::new();
            let mut replaced = false;
            for word in line.split(' ') {
                if !cur.is_empty() {
                    cur.push(' ');
                }
                let parts: Vec<&str> = word.split('/').collect();
                if parts.len() >= 2
                    && parts.iter().all(|p| {
                        p.is_empty() || morse_char(p).is_some()
                    })
                {
                    replaced = true;
                    for p in parts {
                        if let Some(ch) = morse_char(p) {
                            cur.push(ch);
                        }
                    }
                } else {
                    cur.push_str(word);
                }
            }
            if replaced {
                out.push_str(&cur);
            } else {
                out.push_str(line);
            }
        }
    }
    out
}

/// Decode RFC 3492 Punycode label (`xn--...`) into Unicode.
fn decode_punycode_label(label: &str) -> Option<String> {
    let encoded = label
        .strip_prefix("xn--")
        .or_else(|| label.strip_prefix("XN--"))?;
    if encoded.is_empty() || !encoded.is_ascii() {
        return None;
    }

    let mut output: Vec<u32> = Vec::new();
    let idx = if let Some(delim) = encoded.rfind('-') {
        for b in encoded[..delim].bytes() {
            output.push(u32::from(b));
        }
        delim + 1
    } else {
        0
    };

    let bytes = encoded.as_bytes();
    let mut n: u32 = 128;
    let mut i: u32 = 0;
    let mut bias: u32 = 72;
    let mut pos = idx;

    while pos < bytes.len() {
        let oldi = i;
        let mut w: u32 = 1;
        let mut k: u32 = 36;
        loop {
            if pos >= bytes.len() {
                return None;
            }
            let digit = match bytes[pos] {
                b'a'..=b'z' => u32::from(bytes[pos] - b'a'),
                b'A'..=b'Z' => u32::from(bytes[pos] - b'A'),
                b'0'..=b'9' => u32::from(bytes[pos] - b'0') + 26,
                _ => return None,
            };
            pos += 1;
            i = i.checked_add(digit.checked_mul(w)?)?;
            let t = if k <= bias {
                1
            } else if k >= bias + 26 {
                26
            } else {
                k - bias
            };
            if digit < t {
                break;
            }
            w = w.checked_mul(36 - t)?;
            k = k.checked_add(36)?;
        }
        let out_len = u32::try_from(output.len()).ok()? + 1;
        bias = adapt_punycode_bias(i - oldi, out_len, oldi == 0);
        n = n.checked_add(i / out_len)?;
        i %= out_len;
        char::from_u32(n)?;
        output.insert(i as usize, n);
        i += 1;
    }

    output.into_iter().map(char::from_u32).collect()
}

const fn adapt_punycode_bias(
    mut delta: u32,
    numpoints: u32,
    first_time: bool,
) -> u32 {
    delta = if first_time { delta / 700 } else { delta / 2 };
    delta += delta / numpoints;
    let mut k = 0;
    while delta > 455 {
        delta /= 35;
        k += 36;
    }
    k + (36 * delta) / (delta + 38)
}

/// Decode all `xn--...` IDNA Punycode domain labels in `text`.
#[must_use]
pub fn decode_idna_in_text(text: &str) -> String {
    if !text.contains("xn--") && !text.contains("XN--") {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let is_prefix = i + 4 <= bytes.len()
            && bytes[i..i + 4].eq_ignore_ascii_case(b"xn--")
            && (i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'-'));
        if is_prefix {
            let mut end = i + 4;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric()
                    || bytes[end] == b'-')
            {
                end += 1;
            }
            if let Some(decoded) =
                decode_punycode_label(&text[i..end])
            {
                out.push_str(&decoded);
                i = end;
                continue;
            }
        }
        if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            i += 1;
        }
    }
    out
}

// -------------------------------------------------------------------
// Structural cleanup & Outlook deuglify
// -------------------------------------------------------------------

fn strip_ansi_sequences(text: &str) -> String {
    if !text.contains('\x1b') {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'[' => {
                    i += 2;
                    while i < bytes.len()
                        && !(0x40..=0x7e).contains(&bytes[i])
                    {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                    continue;
                }
                b']' => {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b
                            && i + 1 < bytes.len()
                            && bytes[i + 1] == b'\\'
                        {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                _ => {
                    i += 2;
                    continue;
                }
            }
        }
        if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            i += 1;
        }
    }
    out
}

fn strip_overstrike(text: &str) -> String {
    if !text.contains('\x08') {
        return text.to_owned();
    }
    let mut stack: Vec<char> = Vec::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\x08' {
            if let Some(&next_ch) = chars.peek() {
                if let Some(prev) = stack.pop() {
                    chars.next();
                    // Prefer non-underscore char in `_\bc` / `c\b_`.
                    if prev == '_' && next_ch != '_' {
                        stack.push(next_ch);
                    } else if next_ch == '_' && prev != '_' {
                        stack.push(prev);
                    } else {
                        stack.push(next_ch);
                    }
                }
            } else {
                stack.pop();
            }
        } else {
            stack.push(ch);
        }
    }
    stack.into_iter().collect()
}

fn is_body_header_line(line: &str) -> bool {
    let Some((key, _)) = line.split_once(':') else {
        return false;
    };
    let k = key.trim();
    if k.is_empty() || k.contains(' ') || k.len() > 32 {
        return false;
    }
    matches!(
        k.to_ascii_lowercase().as_str(),
        "from"
            | "to"
            | "cc"
            | "bcc"
            | "subject"
            | "date"
            | "newsgroups"
            | "message-id"
            | "references"
            | "path"
            | "xref"
            | "reply-to"
            | "organization"
            | "user-agent"
            | "sent"
    ) || k.to_ascii_lowercase().starts_with("x-")
}

fn strip_headers_in_body(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        if is_body_header_line(lines[i]) {
            let start = i;
            let mut hdr_count = 0usize;
            while i < lines.len() {
                if is_body_header_line(lines[i]) {
                    hdr_count += 1;
                    i += 1;
                } else if (lines[i].starts_with(' ')
                    || lines[i].starts_with('\t'))
                    && hdr_count > 0
                {
                    i += 1;
                } else {
                    break;
                }
            }
            if hdr_count >= 2 {
                if i < lines.len() && lines[i].trim().is_empty() {
                    i += 1;
                }
                continue;
            }
            for &l in &lines[start..i] {
                out.push(l);
            }
        } else {
            out.push(lines[i]);
            i += 1;
        }
    }
    out.join("\n")
}

fn hide_pem_blocks(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed == "-----BEGIN PGP SIGNED MESSAGE-----" {
            // Skip armor header lines (e.g. `Hash:`) and blank line.
            i += 1;
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            if i < lines.len() && lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        }
        if trimmed.starts_with("-----BEGIN ")
            && trimmed.ends_with("-----")
        {
            let kind = &trimmed[11..trimmed.len() - 5];
            let end_marker = format!("-----END {kind}-----");
            i += 1;
            while i < lines.len() && lines[i].trim() != end_marker {
                i += 1;
            }
            if i < lines.len() {
                i += 1;
            }
            continue;
        }
        out.push(lines[i]);
        i += 1;
    }
    out.join("\n")
}

fn strip_mailing_list_banner(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut cut: Option<usize> = None;
    for (idx, &line) in lines.iter().enumerate() {
        let t = line.trim();
        let is_rule = t.len() >= 10
            && (t.bytes().all(|b| b == b'_')
                || t.bytes().all(|b| b == b'-')
                || t.bytes().all(|b| b == b'='));
        if is_rule && idx + 1 < lines.len() {
            let tail =
                lines[idx + 1..].join("\n").to_ascii_lowercase();
            if tail.contains("mailing list")
                || tail.contains("unsubscribe")
                || tail.contains("listinfo")
                || tail.contains("mailman")
            {
                cut = Some(idx);
                break;
            }
        }
    }
    if let Some(c) = cut {
        lines[..c].join("\n").trim_end().to_owned()
    } else {
        text.to_owned()
    }
}

fn outlook_unwrap_citations(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let line = lines[i];
        if line.starts_with('>')
            && i + 1 < lines.len()
            && !lines[i + 1].is_empty()
            && !lines[i + 1].starts_with('>')
            && lines[i + 1].len() < 40
            && !lines[i + 1].starts_with("--")
            && (i + 2 >= lines.len()
                || lines[i + 2].starts_with('>')
                || lines[i + 2].is_empty())
        {
            out.push(format!(
                "{} {}",
                line.trim_end(),
                lines[i + 1].trim()
            ));
            i += 2;
        } else {
            out.push(line.to_owned());
            i += 1;
        }
    }
    out.join("\n")
}

fn outlook_repair_attribution(text: &str) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut i = 0usize;
    while i < lines.len() {
        let t = lines[i].trim();
        if t.eq_ignore_ascii_case("-----Original Message-----") {
            let mut from_val: Option<String> = None;
            let mut sent_val: Option<String> = None;
            let mut j = i + 1;
            while j < lines.len() {
                let lt = lines[j].trim();
                if lt.is_empty() {
                    j += 1;
                    break;
                }
                if let Some((k, v)) = lt.split_once(':') {
                    match k.trim().to_ascii_lowercase().as_str() {
                        "from" => {
                            from_val = Some(v.trim().to_owned())
                        }
                        "sent" | "date" => {
                            sent_val = Some(v.trim().to_owned());
                        }
                        "to" | "cc" | "subject" => {}
                        _ => break,
                    }
                    j += 1;
                } else {
                    break;
                }
            }
            if let Some(author) = from_val {
                if let Some(date) = sent_val {
                    out.push(format!("On {date}, {author} wrote:"));
                } else {
                    out.push(format!("{author} wrote:"));
                }
                i = j;
                continue;
            }
        }
        // Repair 2-line "On ..., <author>\nwrote:" attribution.
        if (t.starts_with("On ") || t.starts_with("In article "))
            && !t.ends_with(':')
            && i + 1 < lines.len()
            && lines[i + 1].trim().ends_with("wrote:")
        {
            out.push(format!("{} {}", t, lines[i + 1].trim()));
            i += 2;
            continue;
        }
        out.push(lines[i].to_owned());
        i += 1;
    }
    out.join("\n")
}

fn outlook_rearrange_citation(text: &str) -> String {
    // Move top-posted reply below Outlook original-message block.
    let marker = "-----Original Message-----";
    let Some(pos) = text.find(marker) else {
        return text.to_owned();
    };
    let top = text[..pos].trim();
    let bottom = text[pos + marker.len()..].trim();
    if top.is_empty() || bottom.is_empty() {
        return text.to_owned();
    }
    let quoted: String = bottom
        .lines()
        .map(|l| {
            if l.starts_with('>') {
                l.to_owned()
            } else if l.is_empty() {
                ">".to_owned()
            } else {
                format!("> {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("{quoted}\n\n{top}")
}

// -------------------------------------------------------------------
// Prose washes preserving inline PGP blocks and unified diffs
// -------------------------------------------------------------------

fn pgp_armor_end(line: &str) -> Option<&'static str> {
    match line {
        "-----BEGIN PGP SIGNED MESSAGE-----" => {
            Some("-----END PGP SIGNATURE-----")
        }
        "-----BEGIN PGP MESSAGE-----" => {
            Some("-----END PGP MESSAGE-----")
        }
        "-----BEGIN PGP PUBLIC KEY BLOCK-----" => {
            Some("-----END PGP PUBLIC KEY BLOCK-----")
        }
        _ => None,
    }
}

fn is_diff_start(lines: &[&str], idx: usize) -> bool {
    let line = lines[idx];
    if line.starts_with("diff --git ") || line.starts_with("Index: ")
    {
        return true;
    }
    if line.starts_with("--- ")
        && idx + 1 < lines.len()
        && lines[idx + 1].starts_with("+++ ")
    {
        return true;
    }
    false
}

fn apply_prose_preserving_protected(
    text: &str,
    opts: &WashOptions,
) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    let mut segments: Vec<(bool, String)> = Vec::new();
    let mut cur = String::new();
    let mut protected = false;
    let mut pgp_end: Option<&'static str> = None;
    let mut in_diff = false;

    for (idx, &line) in lines.iter().enumerate() {
        let mut line_prot = false;
        if let Some(end_m) = pgp_end {
            line_prot = true;
            if line.trim_end() == end_m {
                pgp_end = None;
            }
        } else if let Some(end_m) = pgp_armor_end(line.trim_end()) {
            line_prot = true;
            pgp_end = Some(end_m);
            in_diff = false;
        } else if in_diff {
            let is_sig = line == "-- "
                || (line == "--" && idx + 1 < lines.len());
            if !is_sig
                && (line.starts_with('+')
                    || line.starts_with('-')
                    || line.starts_with(' ')
                    || line.starts_with("@@ ")
                    || line.starts_with("diff --git ")
                    || line.starts_with("index ")
                    || line.starts_with("--- ")
                    || line.starts_with("+++ ")
                    || line.starts_with('\\'))
            {
                line_prot = true;
            } else {
                in_diff = false;
            }
        } else if is_diff_start(&lines, idx) {
            line_prot = true;
            in_diff = true;
        }

        if idx > 0 && line_prot != protected {
            segments.push((protected, std::mem::take(&mut cur)));
            protected = line_prot;
        } else if idx == 0 {
            protected = line_prot;
        }
        if !cur.is_empty() {
            cur.push('\n');
        }
        cur.push_str(line);
    }
    segments.push((protected, cur));

    let mut out = String::with_capacity(text.len());
    for (idx, (is_prot, seg)) in segments.into_iter().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if is_prot {
            out.push_str(&seg);
        } else {
            out.push_str(&wash_prose_segment(&seg, opts));
        }
    }
    out
}

fn wash_prose_segment(seg: &str, opts: &WashOptions) -> String {
    let mut s = seg.to_owned();
    if opts.smartquotes {
        s = translate_smartquotes(&s);
    }
    if opts.non_ascii {
        s = transliterate_non_ascii(&s);
    }
    if opts.emojize {
        s = emojize_symbols(&s);
    }
    if opts.capitalize_sentences {
        s = capitalize_sentences(&s);
    }
    if opts.strip_leading_space || opts.strip_trailing_space {
        s = s
            .split('\n')
            .map(|l| {
                let mut cur = l;
                if opts.strip_leading_space {
                    cur = cur.trim_start_matches([' ', '\t']);
                }
                if opts.strip_trailing_space {
                    cur = cur.trim_end_matches([' ', '\t']);
                }
                cur
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if opts.strip_all_blank_lines {
        s = s
            .split('\n')
            .filter(|l| !l.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n");
    } else {
        let do_lead =
            opts.strip_blank_lines || opts.strip_leading_blank_lines;
        let do_trail =
            opts.strip_blank_lines || opts.strip_trailing_blank_lines;
        let do_multi =
            opts.strip_blank_lines || opts.strip_multiple_blank_lines;
        if do_lead || do_trail || do_multi {
            let mut lines: Vec<&str> = s.split('\n').collect();
            if do_lead {
                while lines
                    .first()
                    .is_some_and(|l| l.trim().is_empty())
                {
                    lines.remove(0);
                }
            }
            if do_trail {
                while lines
                    .last()
                    .is_some_and(|l| l.trim().is_empty())
                {
                    lines.pop();
                }
            }
            if do_multi {
                let mut collapsed = Vec::with_capacity(lines.len());
                let mut prev_blank = false;
                for l in lines {
                    let blank = l.trim().is_empty();
                    if blank && prev_blank {
                        continue;
                    }
                    collapsed.push(l);
                    prev_blank = blank;
                }
                lines = collapsed;
            }
            s = lines.join("\n");
        }
    }
    let width = usize::from(opts.fill_column.max(24));
    if opts.fill_cited {
        s = fill_cited_prose(&s, width);
    } else if opts.fill_long_lines {
        s = fill_long_lines_only(&s, width);
    }
    s
}

fn translate_smartquotes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{0085}' | '\u{2026}' => out.push_str("..."),
            '\u{0091}' | '\u{0092}' | '\u{00b4}' | '\u{2018}'
            | '\u{2019}' => out.push('\''),
            '\u{0093}' | '\u{0094}' | '\u{201c}' | '\u{201d}' => {
                out.push('"');
            }
            '\u{0096}' | '\u{2013}' => out.push('-'),
            '\u{0097}' | '\u{2014}' => out.push_str("--"),
            '\u{0095}' | '\u{2022}' => out.push('*'),
            '\u{00a0}' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn transliterate_non_ascii(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch);
            continue;
        }
        match ch {
            '\u{00a0}' | '\u{2002}'..='\u{200b}' => out.push(' '),
            '\u{2018}' | '\u{2019}' | '\u{00b4}' => out.push('\''),
            '\u{201c}' | '\u{201d}' | '\u{00ab}' | '\u{00bb}' => {
                out.push('"');
            }
            '\u{2013}' | '\u{2010}' | '\u{2011}' => out.push('-'),
            '\u{2014}' => out.push_str("--"),
            '\u{2026}' => out.push_str("..."),
            '\u{2022}' => out.push('*'),
            '\u{00a9}' => out.push_str("(c)"),
            '\u{00ae}' => out.push_str("(R)"),
            '\u{2122}' => out.push_str("(TM)"),
            '\u{2192}' => out.push_str("->"),
            '\u{2190}' => out.push_str("<-"),
            '\u{00c0}'..='\u{00c5}' => out.push('A'),
            '\u{00c6}' => out.push_str("AE"),
            '\u{00c7}' => out.push('C'),
            '\u{00c8}'..='\u{00cb}' => out.push('E'),
            '\u{00cc}'..='\u{00cf}' => out.push('I'),
            '\u{00d1}' => out.push('N'),
            '\u{00d2}'..='\u{00d6}' | '\u{00d8}' => out.push('O'),
            '\u{00d9}'..='\u{00dc}' => out.push('U'),
            '\u{00df}' => out.push_str("ss"),
            '\u{00e0}'..='\u{00e5}' => out.push('a'),
            '\u{00e6}' => out.push_str("ae"),
            '\u{00e7}' => out.push('c'),
            '\u{00e8}'..='\u{00eb}' => out.push('e'),
            '\u{00ec}'..='\u{00ef}' => out.push('i'),
            '\u{00f1}' => out.push('n'),
            '\u{00f2}'..='\u{00f6}' | '\u{00f8}' => out.push('o'),
            '\u{00f9}'..='\u{00fc}' => out.push('u'),
            '\u{00fd}' | '\u{00ff}' => out.push('y'),
            other => out.push(other),
        }
    }
    out
}

fn emojize_symbols(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 16);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        out.push(ch);
        let is_emoji_sym = matches!(
            ch,
            '\u{2600}'
                | '\u{2601}'
                | '\u{2602}'
                | '\u{2603}'
                | '\u{260e}'
                | '\u{2611}'
                | '\u{2614}'
                | '\u{2615}'
                | '\u{2618}'
                | '\u{261d}'
                | '\u{2620}'
                | '\u{2622}'
                | '\u{2623}'
                | '\u{262e}'
                | '\u{262f}'
                | '\u{2639}'
                | '\u{263a}'
                | '\u{2660}'
                | '\u{2663}'
                | '\u{2665}'
                | '\u{2666}'
                | '\u{2668}'
                | '\u{267b}'
                | '\u{26a0}'
                | '\u{26a1}'
                | '\u{2708}'
                | '\u{2709}'
                | '\u{270c}'
                | '\u{270d}'
                | '\u{270f}'
                | '\u{2714}'
                | '\u{2716}'
                | '\u{2744}'
                | '\u{2764}'
        );
        if is_emoji_sym && chars.peek() != Some(&'\u{fe0f}') {
            out.push('\u{fe0f}');
        }
    }
    out
}

fn capitalize_sentences(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cap_next = true;
    let mut seen_punct = false;
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        if line.trim_start().starts_with('>') || line == "-- " {
            out.push_str(line);
            continue;
        }
        if line.trim().is_empty() {
            cap_next = true;
            seen_punct = false;
            out.push_str(line);
            continue;
        }
        for ch in line.chars() {
            if cap_next && ch.is_alphabetic() {
                for up in ch.to_uppercase() {
                    out.push(up);
                }
                cap_next = false;
                seen_punct = false;
            } else {
                out.push(ch);
                if matches!(ch, '.' | '!' | '?') {
                    seen_punct = true;
                } else if seen_punct && ch.is_whitespace() {
                    cap_next = true;
                    seen_punct = false;
                } else if !ch.is_whitespace()
                    && !matches!(ch, '"' | '\'' | ')' | ']')
                {
                    seen_punct = false;
                }
            }
        }
    }
    out
}

fn quote_prefix_split(line: &str) -> (&str, &str) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut saw_gt = false;
    while i < bytes.len() {
        if bytes[i] == b'>' {
            saw_gt = true;
            i += 1;
        } else if bytes[i] == b' ' || bytes[i] == b'\t' {
            i += 1;
        } else {
            break;
        }
    }
    if saw_gt {
        (&line[..i], &line[i..])
    } else {
        ("", line)
    }
}

fn wrap_one_paragraph(
    prefix: &str,
    body: &str,
    width: usize,
) -> String {
    let eff = width.saturating_sub(prefix.len()).max(16);
    let mut out =
        String::with_capacity(body.len() + prefix.len() + 8);
    let mut col = 0usize;
    for word in body.split_whitespace() {
        let wlen = word.chars().count();
        if col == 0 {
            out.push_str(prefix);
            out.push_str(word);
            col = wlen;
        } else if col + 1 + wlen > eff {
            out.push('\n');
            out.push_str(prefix);
            out.push_str(word);
            col = wlen;
        } else {
            out.push(' ');
            out.push_str(word);
            col += 1 + wlen;
        }
    }
    if out.is_empty() && !prefix.is_empty() {
        out.push_str(prefix.trim_end());
    }
    out
}

fn fill_cited_prose(text: &str, width: usize) -> String {
    fn flush_cited(
        pref: &mut Option<String>,
        body: &mut String,
        dst: &mut Vec<String>,
        width: usize,
    ) {
        if let Some(p) = pref.take() {
            dst.push(wrap_one_paragraph(&p, body, width));
            body.clear();
        }
    }

    let mut out: Vec<String> = Vec::new();
    let mut cur_prefix: Option<String> = None;
    let mut cur_body = String::new();

    for line in text.split('\n') {
        if line == "-- " || line.trim().is_empty() {
            flush_cited(
                &mut cur_prefix,
                &mut cur_body,
                &mut out,
                width,
            );
            out.push(line.to_owned());
            continue;
        }
        let (pref, rest) = quote_prefix_split(line);
        if rest.trim().is_empty() {
            flush_cited(
                &mut cur_prefix,
                &mut cur_body,
                &mut out,
                width,
            );
            out.push(line.to_owned());
            continue;
        }
        let norm_pref = if pref.is_empty() {
            String::new()
        } else {
            let depth = pref.bytes().filter(|&b| b == b'>').count();
            format!("{} ", ">".repeat(depth))
        };
        if cur_prefix.as_deref() == Some(norm_pref.as_str()) {
            cur_body.push(' ');
            cur_body.push_str(rest.trim());
        } else {
            flush_cited(
                &mut cur_prefix,
                &mut cur_body,
                &mut out,
                width,
            );
            cur_prefix = Some(norm_pref);
            cur_body.push_str(rest.trim());
        }
    }
    flush_cited(&mut cur_prefix, &mut cur_body, &mut out, width);
    out.join("\n")
}

fn fill_long_lines_only(text: &str, width: usize) -> String {
    text.split('\n')
        .map(|line| {
            if line.chars().count() <= width || line == "-- " {
                line.to_owned()
            } else {
                let (pref, rest) = quote_prefix_split(line);
                wrap_one_paragraph(pref, rest, width)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn date_formats_match_gnus_reference() {
        // Mon, 01 Dec 2025 10:00:00 +0000 => 1764583200
        let ep = 1_764_583_200i64;
        assert_eq!(
            format_date_epoch(ep, DateFormatMode::Ut, 0, None),
            "Mon, 01 Dec 2025 10:00:00 UT"
        );
        assert_eq!(
            format_date_epoch(
                ep,
                DateFormatMode::Local,
                8 * 3600,
                None
            ),
            "Mon, 01 Dec 2025 18:00:00 +0800"
        );
        assert_eq!(
            format_date_epoch(
                ep,
                DateFormatMode::Iso8601,
                8 * 3600,
                None
            ),
            "20251201T180000+0800"
        );
        assert_eq!(
            format_date_epoch(
                ep,
                DateFormatMode::English,
                8 * 3600,
                None
            ),
            "the 1st of December 2025 at 18:00"
        );
        assert_eq!(
            format_date_epoch(
                ep,
                DateFormatMode::Lapsed,
                0,
                Some(ep + 90_061)
            ),
            "1 day, 1 hour, 1 minute, 1 second ago"
        );
    }

    #[test]
    fn caesar_morse_qp_base64_hz_and_idna_decode() {
        assert_eq!(caesar_rotate("Uryyb Jbeyq!", 13), "Hello World!");
        assert_eq!(caesar_rotate("Abc", 1), "Bcd");
        assert_eq!(
            decode_morse_body(
                ".... . .-.. .-.. --- / .-- --- .-. .-.. -.."
            ),
            "hello world"
        );
        assert_eq!(
            decode_quoted_printable_body("caf=C3=A9=\n world", None),
            "café world"
        );
        assert_eq!(
            decode_base64_blocks("SGVsbG8sIHdvcmxkIQ==", None),
            "Hello, world!"
        );
        assert_eq!(decode_hz_gb2312("Hi ~{Dc:C~}!"), "Hi 你好!");
        assert_eq!(
            decode_idna_in_text("Visit https://xn--mnchen-3ya.de/"),
            "Visit https://münchen.de/"
        );
        // Combined QP + Base64 wash must not eat Base64 `==\n`
        // padding as a QP soft line break.
        let combo_opts = WashOptions {
            decode_qp: true,
            decode_base64: true,
            decode_hz: true,
            ..WashOptions::default()
        };
        let combo = wash_body_text(
            "caf=C3=A9\nSGVsbG8gQmFzZTY0IQ==\n~{Dc:C~}".to_owned(),
            None,
            &combo_opts,
        );
        assert_eq!(combo, "café\nHello Base64!\n你好");
    }

    #[test]
    fn whitespace_pem_banner_list_id_and_outlook_deuglify() {
        assert_eq!(
            strip_list_identifiers("Re: [emacs-devel] Fix bug"),
            "Re: Fix bug"
        );
        assert_eq!(
            collapse_header_whitespace("  Alice   \t <a@ex>  "),
            "Alice <a@ex>"
        );
        let pgp = concat!(
            "-----BEGIN PGP SIGNED MESSAGE-----\n",
            "Hash: SHA256\n\n",
            "Signed prose\n",
            "-----BEGIN PGP SIGNATURE-----\n",
            "iQIzBAEBCAAdFiEE\n",
            "-----END PGP SIGNATURE-----"
        );
        let opts_flow = WashOptions {
            strip_trailing_space: true,
            smartquotes: true,
            ..WashOptions::default()
        };
        // Inline PGP stays untouched under ordinary prose washes.
        let kept = wash_body_text(pgp.to_owned(), None, &opts_flow);
        assert_eq!(kept, pgp);

        // Explicit `hide_pem` strips armor headers and signature.
        let opts_pem = WashOptions {
            hide_pem: true,
            ..WashOptions::default()
        };
        assert_eq!(
            wash_body_text(pgp.to_owned(), None, &opts_pem).trim(),
            "Signed prose"
        );

        let outlook = concat!(
            "Top reply.\n\n",
            "-----Original Message-----\n",
            "From: Alice <a@ex>\n",
            "Sent: Mon, 01 Dec 2025\n\n",
            "Original body."
        );
        let opts_out = WashOptions {
            outlook_citation: true,
            ..WashOptions::default()
        };
        let rearr =
            wash_body_text(outlook.to_owned(), None, &opts_out);
        assert!(rearr.starts_with('>'));
        assert!(rearr.ends_with("Top reply."));

        let ansi_over = "\x1b[31mRed\x1b[0m a\x08ab\x08_";
        let opts_clean = WashOptions {
            treat_ansi: true,
            treat_overstrike: true,
            ..WashOptions::default()
        };
        assert_eq!(
            wash_body_text(ansi_over.to_owned(), None, &opts_clean),
            "Red ab"
        );
    }
}
