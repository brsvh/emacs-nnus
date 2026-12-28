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

//! Declarative article washing pipeline (`W *`, `C-c C-r`).

mod dates;
mod decode;
mod headers;
mod outlook;
mod text;

#[cfg(test)]
mod tests;

use crate::charset::decode_rfc2047_header;
use crate::parts::{DecodedPart, PartKind, PartPayload};

pub use dates::format_date_epoch;
pub use decode::{
    caesar_rotate, decode_hz_gb2312, decode_idna_in_text,
};

use decode::{
    decode_base64_blocks, decode_morse_body,
    decode_quoted_printable_body,
};
use headers::{
    collapse_header_whitespace, fold_comma_header, fold_header_value,
    strip_list_identifiers, unfold_header_value,
};
use outlook::{
    hide_pem_blocks, outlook_rearrange_citation,
    outlook_repair_attribution, outlook_unwrap_citations,
    strip_ansi_sequences, strip_headers_in_body,
    strip_mailing_list_banner, strip_overstrike,
};
use text::apply_prose_preserving_protected;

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
