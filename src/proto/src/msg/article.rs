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

//! Article retrieval, washing, MIME part operations, and referral
//! payloads.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::common::{default_true, is_false};
use super::view::TargetsWire;

/// Wire header visibility mode for `article.get`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ArticleHeadersWire {
    /// Core display headers (matching classic newsreader defaults).
    #[default]
    Standard,
    /// All RFC 5322 headers in message order.
    All,
    /// Suppress all headers (`W W h`).
    None,
}

/// Wire date formatting mode for article `wash.date`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WashDateModeWire {
    /// Default normalized header date.
    #[default]
    Default,
    /// Original raw `Date:` header string (`W T o`).
    Orig,
    /// Universal Time format (`W T u` / `W T z`).
    Ut,
    /// Local timezone RFC 2822 format (`W T l`).
    Local,
    /// Compact ISO-8601 format (`W T i`).
    Iso,
    /// English readable format (`W T p`).
    English,
    /// Relative elapsed time (`W T e`).
    Lapsed,
}

/// Wire header folding mode for article `wash.header_fold`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WashHeaderFoldWire {
    /// Default header formatting.
    #[default]
    Default,
    /// Fold long headers across continuation lines (`W G f`).
    Fold,
    /// Unfold multi-line headers into single logical lines (`W G u`).
    Unfold,
    /// Fold `Newsgroups` and `Followup-To` headers (`W G n`).
    FoldNewsgroups,
}

/// Wire citation hiding mode for article `wash.hide_citation`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WashQuoteHideWire {
    /// Default `quote_fold` threshold behavior (`>= 4` lines).
    #[default]
    Default,
    /// Collapse all cited passages (`W W c`).
    All,
    /// Collapse cited passages preceded by an attribution line.
    Maybe,
    /// Collapse cited passages in non-root followups.
    Followups,
    /// Force all cited passages expanded.
    Show,
}

/// Declarative decoding and washing toggles for `article.get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "declarative wire flags map to independent wash toggles"
)]
pub struct ArticleWashWire {
    /// Render `text/html` as raw HTML source (`W h`).
    #[serde(default)]
    pub html_source: bool,
    /// Render all branches of `multipart/alternative` (`W M v`).
    #[serde(default)]
    pub view_all_parts: bool,
    /// Decode RFC 2047 encoded words (`W M w`, default `true`).
    #[serde(default = "default_true")]
    pub decode_mime_words: bool,
    /// Header folding transformation (`W G f/u/n`).
    #[serde(default)]
    pub header_fold: WashHeaderFoldWire,
    /// Collapse excessive whitespace inside headers (`W E w`).
    #[serde(default)]
    pub remove_header_whitespace: bool,
    /// Date header display format (`W T *`).
    #[serde(default)]
    pub date: WashDateModeWire,
    /// Client local UTC offset in seconds for local date formats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz_offset_secs: Option<i32>,
    /// Strip CR (`\r`) characters (`W c`).
    #[serde(default)]
    pub cr: bool,
    /// Strip trailing spaces on each line (`W E e`).
    #[serde(default)]
    pub trailing_space: bool,
    /// Strip leading spaces on each line (`W E s`).
    #[serde(default)]
    pub leading_space: bool,
    /// Strip all blank lines (`W E A`).
    #[serde(default)]
    pub all_blank_lines: bool,
    /// Strip leading, trailing, and multiple blank lines (`W E a`).
    #[serde(default)]
    pub blank_lines: bool,
    /// Collapse multiple consecutive blank lines (`W E m`).
    #[serde(default)]
    pub multiple_blank_lines: bool,
    /// Strip leading blank lines (`W E l`).
    #[serde(default)]
    pub leading_blank: bool,
    /// Strip trailing blank lines (`W E t`).
    #[serde(default)]
    pub trailing_blank: bool,
    /// Citation folding/hiding override (`W W c/C/C-c`).
    #[serde(default)]
    pub hide_citation: WashQuoteHideWire,
    /// Hide signature parts (`W W s`).
    #[serde(default)]
    pub signature_hide: bool,
    /// Hide inline PEM / OpenPGP armor blocks (`W W P`).
    #[serde(default)]
    pub hide_pem: bool,
    /// Strip mailing-list footer banners (`W W B`).
    #[serde(default)]
    pub strip_banner: bool,
    /// Strip mailing-list `[tag]` identifiers from Subject (`W W l`).
    #[serde(default)]
    pub hide_list_identifiers: bool,
    /// Strip offensive or forwarded header blocks in body (`W a`).
    #[serde(default)]
    pub strip_headers_in_body: bool,
    /// Remove form-feed (`^L`) page breaks (`W l`).
    #[serde(default)]
    pub stop_page_break: bool,
    /// Caesar cipher rotation shift (`W r` / `C-c C-r`, e.g. 13).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caesar: Option<u8>,
    /// Decode Morse code runs (`W m`).
    #[serde(default)]
    pub morse: bool,
    /// Decode raw Quoted-Printable sequences in body (`W q`).
    #[serde(default)]
    pub qp: bool,
    /// Decode raw Base64 blocks in body (`W 6`).
    #[serde(default)]
    pub base64: bool,
    /// Decode HZ-GB-2312 `~{...~}` runs (`W Z`).
    #[serde(default)]
    pub hz: bool,
    /// Decode IDNA `xn--` Punycode domains (`W i`).
    #[serde(default)]
    pub idna: bool,
    /// Translate smartquotes and Windows-1252 punctuation (`W d`).
    #[serde(default)]
    pub smartquotes: bool,
    /// Transliterate non-ASCII Unicode punctuation/letters (`W U`).
    #[serde(default)]
    pub non_ascii: bool,
    /// Strip ANSI CSI/OSC terminal escape sequences (`W A`).
    #[serde(default)]
    pub ansi: bool,
    /// Resolve backspace overstrike sequences (`W o`).
    #[serde(default)]
    pub overstrike: bool,
    /// Capitalize first word of sentences (`W C`).
    #[serde(default)]
    pub capitalize: bool,
    /// Convert emoji-capable symbols to emoji presentation (`W D e`).
    #[serde(default)]
    pub emojize: bool,
    /// Unwrap hard-wrapped Outlook citation lines (`W Y u`).
    #[serde(default)]
    pub outlook_unwrap: bool,
    /// Repair broken Outlook attribution headers (`W Y a`).
    #[serde(default)]
    pub outlook_attribution: bool,
    /// Rearrange Outlook top-posted citations (`W Y c`).
    #[serde(default)]
    pub outlook_citation: bool,
    /// Fill/reflow cited and prose paragraphs (`W w`).
    #[serde(default)]
    pub fill_cited: bool,
    /// Fill only long lines exceeding `fill_column` (`W Q`).
    #[serde(default)]
    pub fill_long_lines: bool,
    /// Target column width for `fill_cited` / `fill_long_lines`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill_column: Option<u16>,
    /// Omit image parts (`W D D`).
    #[serde(default)]
    pub remove_images: bool,
    /// Synthesize missing `multipart/mixed` from body boundary.
    #[serde(default)]
    pub repair_multipart: bool,
}

impl Default for ArticleWashWire {
    fn default() -> Self {
        Self {
            html_source: false,
            view_all_parts: false,
            decode_mime_words: true,
            header_fold: WashHeaderFoldWire::Default,
            remove_header_whitespace: false,
            date: WashDateModeWire::Default,
            tz_offset_secs: None,
            cr: false,
            trailing_space: false,
            leading_space: false,
            all_blank_lines: false,
            blank_lines: false,
            multiple_blank_lines: false,
            leading_blank: false,
            trailing_blank: false,
            hide_citation: WashQuoteHideWire::Default,
            signature_hide: false,
            hide_pem: false,
            strip_banner: false,
            hide_list_identifiers: false,
            strip_headers_in_body: false,
            stop_page_break: false,
            caesar: None,
            morse: false,
            qp: false,
            base64: false,
            hz: false,
            idna: false,
            smartquotes: false,
            non_ascii: false,
            ansi: false,
            overstrike: false,
            capitalize: false,
            emojize: false,
            outlook_unwrap: false,
            outlook_attribution: false,
            outlook_citation: false,
            fill_cited: false,
            fill_long_lines: false,
            fill_column: None,
            remove_images: false,
            repair_multipart: false,
        }
    }
}

/// Parameters for the `article.get` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArticleGetParams {
    /// Target article identifier.
    pub article_id: i64,
    /// Preferred MIME types for `multipart/alternative` selection.
    #[serde(default = "default_article_prefer")]
    pub prefer: Vec<String>,
    /// When `true`, return raw article bytes via `article.raw`
    /// semantics instead of decoded parts.
    #[serde(default)]
    pub raw: bool,
    /// Mark contiguous `>= 4`-line quotes as `fold: true`.
    #[serde(default = "default_true")]
    pub quote_fold: bool,
    /// Header display filter (`"standard"`, `"all"`, or `"none"`).
    #[serde(default)]
    pub headers: ArticleHeadersWire,
    /// Optional explicit charset overriding MIME-declared charsets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charset: Option<String>,
    /// Optional declarative washing toggles applied during decode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wash: Option<ArticleWashWire>,
    /// When `true`, mark the article selected/read (`Read` + `Seen`
    /// while preserving ticked/dormant/expirable marks) in the
    /// active `view` or `group`.
    #[serde(default)]
    pub select: bool,
    /// Optional active Summary view handle for `select: true` and
    /// live snapshot `mflags` synchronization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Optional explicit group ID when `select: true` is used
    /// without a view handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<i64>,
    /// When `true` (default), fetch uncached remote NNTP bodies on
    /// demand; when `false`, read local cache only.
    #[serde(default = "default_true")]
    pub fetch: bool,
}

/// Privacy and layout metadata extracted from a `text/html` part.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ArticleHtmlMetaWire {
    /// True when the HTML uses rich layout (multi-column tables,
    /// inline `cid:` images, figures/SVG, or multiple content
    /// images) that benefits from WebKit rendering.
    #[serde(default)]
    pub rich: bool,
    /// True when a sibling `text/plain` branch exists inside an
    /// enclosing `multipart/alternative`.
    #[serde(default)]
    pub has_plain_alt: bool,
    /// Count of non-tracking remote `http(s)://` image references.
    #[serde(default)]
    pub remote_images: u32,
    /// Count of detected tracking pixels (`1x1`, `0x0`, or hidden).
    #[serde(default)]
    pub tracking_pixels: u32,
    /// Deduplicated remote image hostnames (capped at 8).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub remote_domains: Vec<String>,
    /// Count of inline `cid:` image resources referenced by HTML.
    #[serde(default)]
    pub cid_images: u32,
}

/// Wire descriptor for one decoded article part.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticlePartWire {
    /// 1-indexed part identifier within the article.
    pub id: u32,
    /// Semantic kind (`text`, `quote`, `diff`, `code`, `html-text`,
    /// `signature`, `image`, `attachment`, `notice`).
    pub kind: String,
    /// MIME type string (e.g. `"text/plain"` or `"text/x-diff"`).
    pub mime: String,
    /// Original declared charset label when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charset_orig: Option<String>,
    /// Optional filename for images and attachments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Maximum quote nesting depth for `quote` parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<u16>,
    /// Whether the frontend should initially fold this part.
    #[serde(default)]
    pub fold: bool,
    /// Decoded payload byte length.
    pub bytes: usize,
    /// Line count for text-like parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<u32>,
    /// Image pixel width when probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w: Option<u32>,
    /// Image pixel height when probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h: Option<u32>,
    /// Byte slice `[offset, len]` into the response frame's `blob`
    /// when delivered in-band.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<[usize; 2]>,
    /// Absolute path under `$XDG_RUNTIME_DIR/nnus/stage/<session>/`
    /// when staged via `tmpfs` bypass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Optional HTML complexity and remote-image metadata for
    /// `html-text` parts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub html_meta: Option<ArticleHtmlMetaWire>,
    /// True when the attachment payload has not been downloaded yet
    /// (for example on lazy IMAP fetches).
    #[serde(default, skip_serializing_if = "is_false")]
    pub undownloaded: bool,
}

/// Thread placement metadata returned by `article.get`.
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ArticleThreadWire {
    /// Parent article ID, if any.
    pub parent: Option<i64>,
    /// Thread root article ID, if known.
    pub root: Option<i64>,
    /// Ancestor depth from root (`0` for roots).
    pub depth: u32,
}

/// Result returned by the `article.get` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleGetResult {
    /// Article identifier.
    pub article_id: i64,
    /// Storage residency state (`2` fetched, `3` persistent).
    pub state: i64,
    /// 8-bit `article.mime_class` bitmask.
    pub mime_class: u32,
    /// Ordered UTF-8 decoded display headers `[name, value]`.
    pub headers: Vec<[String; 2]>,
    /// Structured decoded parts.
    pub parts: Vec<ArticlePartWire>,
    /// Cryptographic verification/decryption metadata (populated in
    /// signature verification).
    #[serde(default)]
    pub crypto: Vec<Value>,
    /// Thread ancestry metadata.
    pub thread: ArticleThreadWire,
    /// Updated group unread count when `select: true` mutated marks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread: Option<i64>,
    /// Updated Summary row `mflags` when a live `view` was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mflags: Option<u16>,
    /// Cross-posted sibling `[gid, unread]` pairs updated via Xref.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub xref: Vec<[i64; 2]>,
    /// True when this call fetched the body on demand from NNTP.
    #[serde(default)]
    pub fetched_remote: bool,
    /// Parsed article `Date:` Unix timestamp in seconds, if valid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date_epoch: Option<i64>,
    /// Stored article revision count when greater than `1` (e.g.
    /// updated feed entries in `article_rev`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revisions: Option<u32>,
}

/// Parameters for the `article.raw` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArticleRawParams {
    /// Target article identifier.
    pub article_id: i64,
}

/// Result returned by the `article.raw` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleRawResult {
    /// Article identifier.
    pub article_id: i64,
    /// Raw RFC 5322 byte length.
    pub bytes: usize,
    /// Effective transport mode (`"stage"` or `"inband"`).
    pub mode: String,
    /// Path to staged raw file when `mode == "stage"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
}

/// Operation selector for the `article.part` RPC.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArticlePartOpWire {
    /// Save a MIME part or whole article directly to `dest`.
    Save,
    /// Materialize a MIME part for viewing (internal or external).
    View,
    /// Materialize a MIME part for inlining into `*nnus-article*`.
    Inline,
    /// Re-interpret a MIME part using explicit `mime` media type.
    AsType,
    /// Re-decode a MIME part using explicit `charset`.
    Charset,
    /// Materialize a MIME part or article for piping to a command.
    Pipe,
    /// Stage HTML parts and `cid:` images for external WWW browsing.
    BrowseHtml,
    /// Return sanitized, CSP-hardened HTML (in-memory blob or
    /// tmpfs-staged `cid:` bundle) for embedded article rendering.
    EmbedHtml,
}

/// Output format for `article.part` save or pipe operations.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ArticleSaveFormatWire {
    /// Decoded bytes of the targeted MIME part.
    #[default]
    Part,
    /// Complete raw RFC 5322 article (headers + body).
    Raw,
    /// Article body bytes only (after the header separator).
    Body,
    /// Unix mbox entry (`From <addr> <asctime>` + `>From ` escaping).
    Mbox,
}

/// Parameters for the `article.part` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArticlePartParams {
    /// Target article identifier.
    pub article_id: i64,
    /// 1-indexed MIME part identifier (`None` for whole-article ops).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<u32>,
    /// Requested operation (`save`, `view`, `inline`, `as-type`,
    /// `charset`, `pipe`, `browse-html`, or `embed-html`).
    pub op: ArticlePartOpWire,
    /// Destination file path when `op == "save"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dest: Option<String>,
    /// Append to `dest` instead of atomically overwriting it.
    #[serde(default)]
    pub append: bool,
    /// Serialization format (`part`, `raw`, `body`, or `mbox`).
    #[serde(default)]
    pub format: ArticleSaveFormatWire,
    /// Explicit MIME media type override for `as-type`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    /// Explicit charset override for `charset` (or text rendering).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charset: Option<String>,
    /// Preferred MIME types matching the active `article.get` view.
    #[serde(default = "default_article_prefer")]
    pub prefer: Vec<String>,
    /// Expand all branches of `multipart/alternative` to match view.
    #[serde(default)]
    pub view_all_parts: bool,
    /// Repair missing `Content-Type` header on boundary-delimited
    /// multipart articles before resolving parts.
    #[serde(default)]
    pub repair_multipart: bool,
    /// Include RFC 5322 headers in staged HTML (`browse-html`).
    #[serde(default = "default_true")]
    pub include_headers: bool,
    /// Permit non-tracking remote `http(s)://` images in
    /// `embed-html` output (default `false`).
    #[serde(default)]
    pub allow_remote_images: bool,
    /// Optional active Summary view handle for `mark[saved]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Optional explicit group ID for `mark[saved]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<i64>,
    /// Record `ArticleMark::Saved` when `op == "save"` succeeds.
    #[serde(default = "default_true")]
    pub mark_saved: bool,
    /// Fetch uncached remote NNTP bodies on demand when `true`.
    #[serde(default = "default_true")]
    pub fetch: bool,
}

/// Result returned by the `article.part` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticlePartResult {
    /// Article identifier.
    pub article_id: i64,
    /// Resolved 1-indexed part ID, or `None` for whole-article ops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part: Option<u32>,
    /// Effective MIME type of the returned payload.
    pub mime: String,
    /// Suggested filename when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Byte length of the extracted or saved payload.
    pub bytes: usize,
    /// Delivery mode (`"saved"`, `"stage"`, `"inband"`, `"blob"`,
    /// `"notice"`).
    pub mode: String,
    /// Output or staged file path when `mode` is `"saved"` or
    /// `"stage"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// Binary slice `[offset, len]` into the response frame blob when
    /// `mode` is `"inband"` or `"notice"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob: Option<[usize; 2]>,
    /// Whether `ArticleMark::Saved` was persisted for this article.
    #[serde(default)]
    pub saved_marked: bool,
    /// Updated Summary row `mflags` when a live `view` was supplied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mflags: Option<u16>,
    /// True when payload exceeded staging quota or transfer limits
    /// and degraded deterministically to a notice block.
    #[serde(default)]
    pub degraded: bool,
}

/// Mode selector for the `article.refer` RPC.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArticleReferModeWire {
    /// Refer parent ancestor(s) (`^`, `A ^`, `A r`).
    Parent,
    /// Refer all articles in the `References` chain (`A R`).
    References,
    /// Refer all articles in the current thread (`A T`).
    Thread,
    /// Refer a single article by RFC 5322 `Message-ID` (`M-^`,
    /// `C-c ^`).
    Mid,
}

/// Parameters for the `article.refer` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArticleReferParams {
    /// Starting article ID (required for `parent`, `references`,
    /// and `thread`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub article_id: Option<i64>,
    /// Referral mode (`parent`, `references`, `thread`, or `mid`).
    pub mode: ArticleReferModeWire,
    /// Ancestor hop count for `parent` (default `1`; negative `-N`
    /// jumps directly to the `|N|`-th ancestor).
    #[serde(default = "default_refer_depth")]
    pub depth: i32,
    /// Maximum remote articles fetched in `thread` mode (default
    /// `500`).
    #[serde(default = "default_refer_limit")]
    pub limit: usize,
    /// Target RFC 5322 `Message-ID` for `mid` mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mid: Option<String>,
    /// Active Summary view handle to inject referred articles into.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Optional group ID when called without an active view handle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<i64>,
    /// When `true` in `thread` mode, include cross-group thread
    /// members across the server (`C-u A T`).
    #[serde(default)]
    pub server_wide: bool,
}

/// Result returned by the `article.refer` RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArticleReferResult {
    /// True when completed immediately from local storage or
    /// cooldown; false when a background NNTP job was dispatched.
    pub done: bool,
    /// Singleflight background job ID when `done == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// Active view handle updated by this referral, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Updated view snapshot version when `done == true` and a new
    /// snapshot was pushed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snap: Option<u64>,
    /// Resolved or newly referred article IDs.
    #[serde(default)]
    pub article_ids: Vec<i64>,
    /// Primary landing article ID (for `parent` and `mid` modes).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_article_id: Option<i64>,
    /// Resolved thread root `aid`, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<i64>,
    /// Count of sparse/forgotten articles upgraded from NNTP.
    #[serde(default)]
    pub referred: usize,
    /// Count of missing articles marked `remote_absent` (`430`).
    #[serde(default)]
    pub marked_absent: usize,
    /// Count of candidates skipped due to 30-day `430` cooldown.
    #[serde(default)]
    pub skipped_cooldown: usize,
    /// True when `thread` referral hit `limit`.
    #[serde(default)]
    pub truncated: bool,
    /// True when the requested target is unavailable on the server
    /// (`430` or active 30-day cooldown).
    #[serde(default)]
    pub remote_absent: bool,
}

/// Parameters for the `article.move` RPC (`B m`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct ArticleMoveParams {
    /// Active Summary view handle resolving `targets`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Explicit source group ID when called without `view`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<i64>,
    /// Process/Prefix target specification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<TargetsWire>,
    /// Explicit article IDs (CLI/direct calls).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub article_ids: Vec<i64>,
    /// Destination group numeric ID (takes precedence over
    /// `to_group`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_group_id: Option<i64>,
    /// Destination group name (optional `server:group` form or
    /// server-relative name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_group: Option<String>,
    /// Optional explicit destination server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_server: Option<String>,
    /// Auto-create destination group when absent (default `true`).
    #[serde(default = "default_true")]
    pub create_target: bool,
    /// Clear process marks on moved articles (default `true`).
    #[serde(default = "default_true")]
    pub clear_process: bool,
    /// Wait synchronously for oplog flush when `true` (CLI/tests).
    #[serde(default)]
    pub sync: bool,
}

/// Result returned by `article.move` (`B m`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ArticleMoveResult {
    /// Resolved article IDs targeted by the move.
    pub resolved: Vec<i64>,
    /// Number of articles moved to the destination group.
    pub moved: usize,
    /// Destination group ID.
    pub target_group_id: i64,
    /// Destination group name.
    pub target_group: String,
    /// True when the destination group was auto-created.
    #[serde(default)]
    pub created_target: bool,
    /// Number of asynchronous `sync_oplog` operations enqueued.
    #[serde(default)]
    pub queued_oplog: usize,
    /// Optional background oplog drain job ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// Updated source group unread count, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread: Option<i64>,
}

/// Parameters for the `article.copy` RPC (`B c`, `B B`, `B i`,
/// `B I`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct ArticleCopyParams {
    /// Active Summary view handle resolving `targets`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Explicit source or import destination group ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<i64>,
    /// Process/Prefix target specification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<TargetsWire>,
    /// Explicit article IDs (CLI/direct calls).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub article_ids: Vec<i64>,
    /// Destination group numeric ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_group_id: Option<i64>,
    /// Destination group name (`server:group` or relative name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_group: Option<String>,
    /// Optional explicit destination server name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_server: Option<String>,
    /// True when invoked as `B B` (crosspost to destination mail
    /// group).
    #[serde(default)]
    pub crosspost: bool,
    /// Optional local file path containing a raw RFC 5322 message
    /// to import into the target group (`B i`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_file: Option<String>,
    /// Auto-create destination group when absent (default `true`).
    #[serde(default = "default_true")]
    pub create_target: bool,
    /// Clear process marks on copied articles (default `true`).
    #[serde(default = "default_true")]
    pub clear_process: bool,
    /// Wait synchronously for oplog flush when `true` (CLI/tests).
    #[serde(default)]
    pub sync: bool,
}

/// Result returned by `article.copy` (`B c`, `B B`, `B i`, `B I`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ArticleCopyResult {
    /// Resolved article IDs targeted by the copy or import.
    pub resolved: Vec<i64>,
    /// Number of articles copied or imported.
    pub copied: usize,
    /// Destination group ID.
    pub target_group_id: i64,
    /// Destination group name.
    pub target_group: String,
    /// True when the destination group was auto-created.
    #[serde(default)]
    pub created_target: bool,
    /// Number of asynchronous `sync_oplog` operations enqueued.
    #[serde(default)]
    pub queued_oplog: usize,
    /// Optional background oplog drain job ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// Newly imported/created article ID (`B i` / `B I`), if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub imported_article_id: Option<i64>,
}

/// Parameters for the `article.delete` RPC (`B DEL` / `B <delete>` /
/// `B <backspace>`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(deny_unknown_fields)]
pub struct ArticleDeleteParams {
    /// Active Summary view handle resolving `targets`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<u64>,
    /// Explicit source group ID when called without `view`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_id: Option<i64>,
    /// Process/Prefix target specification.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub targets: Option<TargetsWire>,
    /// Explicit article IDs (CLI/direct calls).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub article_ids: Vec<i64>,
    /// Clear process marks on deleted articles (default `true`).
    #[serde(default = "default_true")]
    pub clear_process: bool,
    /// Wait synchronously for oplog flush when `true` (CLI/tests).
    #[serde(default)]
    pub sync: bool,
}

/// Result returned by `article.delete` (`B DEL`).
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize,
)]
pub struct ArticleDeleteResult {
    /// Resolved article IDs targeted for deletion.
    pub resolved: Vec<i64>,
    /// Number of articles removed from the source group.
    pub deleted: usize,
    /// Number of asynchronous `sync_oplog` operations enqueued.
    #[serde(default)]
    pub queued_oplog: usize,
    /// Optional background oplog drain job ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<u64>,
    /// Updated source group unread count, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unread: Option<i64>,
}

fn default_article_prefer() -> Vec<String> {
    vec!["text/plain".to_owned(), "text/html".to_owned()]
}

const fn default_refer_depth() -> i32 {
    1
}

const fn default_refer_limit() -> usize {
    500
}
