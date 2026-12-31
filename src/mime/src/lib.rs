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

//! Tolerant RFC 5322 / MIME decoder, sanitizer, and washer (L1).
//!
//! `nnus-mime` transforms raw RFC 5322 bytes into structured,
//! guaranteed UTF-8 + LF display blocks ([`DecodedArticle`],
//! [`DecodedPart`]) without mutating on-disk packfiles.  Core
//! stages include:
//!
//! - tolerant charset decoding and RFC 2047 header decoding
//!   ([`charset`]);
//! - RFC 3676 `format=flowed` unwrapping ([`flowed`]);
//! - `ammonia`-backed HTML sanitization and Markdown/text rendering
//!   ([`html`]);
//! - 8-bit [`MimeClass`] classification and inline patch/PGP
//!   detection ([`classify`]);
//! - declarative article washing transforms ([`wash`], preserving
//!   inline OpenPGP armor and unified diffs);
//! - structured part splitting and attachment extraction ([`parts`],
//!   [`decode`]).
//!
//! # Examples
//!
//! ```
//! use nnus_mime::{caesar_rotate, decode_rfc2047_header};
//!
//! assert_eq!(caesar_rotate("uryyb", 13), "hello");
//! assert_eq!(
//!     decode_rfc2047_header("=?UTF-8?B?aGVsbG8=?=".to_owned()),
//!     "hello"
//! );
//! ```

pub mod charset;
pub mod classify;
pub mod decode;
pub mod error;
pub mod flowed;
pub mod html;
pub mod parts;
pub mod wash;

pub use charset::{
    DecodedText, decode_rfc2047_header, decode_text_bytes,
    normalize_charset_label, normalize_lf,
};
pub use classify::{
    MimeClass, has_binary_encoding, has_inline_pgp_encrypted,
    has_inline_pgp_signed, has_patch_lines,
};
pub use decode::{
    BrowseHtmlBundle, DecodeOptions, DecodedArticle, EmbedCidMode,
    EmbedHtmlBundle, ExtraHeaders, ExtractedPart, HeaderDisplayMode,
    classify_and_extract_extra, classify_raw, decode_article,
    extract_article_part, extract_browse_html_bundle,
    extract_embed_html_bundle, extract_extra_headers,
    extract_raw_body_bytes, format_mbox_article,
    repair_broken_multipart,
};
pub use error::MimeError;
pub use flowed::unflow_rfc3676;
pub use html::{
    EmbedHtmlOutput, HtmlAnalysis, analyze_html_part,
    sanitize_and_render_html, sanitize_html, sanitize_html_embed,
};
pub use parts::{
    DecodedPart, PartKind, PartPayload, probe_image_dimensions,
    split_text_into_parts,
};
pub use wash::{
    DateFormatMode, HeaderFoldMode, QuoteHideMode, WashOptions,
    caesar_rotate, decode_hz_gb2312, decode_idna_in_text,
    format_date_epoch,
};
