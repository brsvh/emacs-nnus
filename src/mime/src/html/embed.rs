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

//! Structural HTML complexity analysis and CSP-hardened embedded
//! HTML sanitization.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

/// Maximum number of deduplicated remote image domains reported in
/// [`HtmlAnalysis::remote_domains`].
const MAX_REMOTE_DOMAINS: usize = 8;

/// Maximum label character length embedded inside an
/// `.nnus-img-placeholder` fallback box.
const MAX_PLACEHOLDER_LABEL_CHARS: usize = 48;

/// Strict CSP applied when remote images are blocked (default).
pub(crate) const EMBED_CSP_BLOCKED: &str = concat!(
    "default-src 'none'; ",
    "img-src 'self' data: file:; ",
    "style-src 'unsafe-inline'; ",
    "script-src 'none'; ",
    "form-action 'none'; ",
    "frame-src 'none'; ",
    "connect-src 'none';"
);

/// Strict CSP applied when the user explicitly allows remote images
/// for the current article (`W D W`).
pub(crate) const EMBED_CSP_ALLOW_REMOTE: &str = concat!(
    "default-src 'none'; ",
    "img-src 'self' data: file: https: http:; ",
    "style-src 'unsafe-inline'; ",
    "script-src 'none'; ",
    "form-action 'none'; ",
    "frame-src 'none'; ",
    "connect-src 'none';"
);

/// Structural layout and privacy metadata for a `text/html` part.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HtmlAnalysis {
    /// True when the HTML uses rich layout (multi-column tables,
    /// inline `cid:` images, figures/SVG, flex/grid styles, or
    /// multiple non-tracking images).
    pub rich: bool,
    /// True when a sibling `text/plain` branch exists inside an
    /// enclosing `multipart/alternative`.
    pub has_plain_alt: bool,
    /// Count of non-tracking remote `http(s)://` images.
    pub remote_images: u32,
    /// Count of detected tracking pixels (`<= 1px` or hidden).
    pub tracking_pixels: u32,
    /// Deduplicated remote image hostnames (capped at 8).
    pub remote_domains: Vec<String>,
    /// Count of inline `cid:` image resources.
    pub cid_images: u32,
}

/// Sanitized, CSP-hardened HTML document ready for embedded
/// rendering alongside its structural [`HtmlAnalysis`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedHtmlOutput {
    /// Complete UTF-8 HTML5 document with mandatory CSP `<meta>`.
    pub html: String,
    /// Structural complexity and privacy counts for the source HTML.
    pub analysis: HtmlAnalysis,
}

/// Analyze `html` in a single pass to detect layout complexity,
/// non-tracking remote image hosts, and tracking pixels.
#[must_use]
pub fn analyze_html_part(
    html: &str,
    has_plain_alt: bool,
    cid_count: u32,
) -> HtmlAnalysis {
    let mut remote_images = 0u32;
    let mut tracking_pixels = 0u32;
    let mut content_images = 0u32;
    let mut inline_cid_refs = 0u32;
    let mut remote_domains: Vec<String> = Vec::new();
    let mut seen_domains: HashSet<String> = HashSet::new();

    let mut in_table = false;
    let mut row_cells = 0u32;
    let mut total_cells = 0u32;
    let mut rich_signal = false;

    for tag in iter_html_tags(html) {
        if tag.is_close {
            if tag.name.eq_ignore_ascii_case("table") {
                in_table = false;
            } else if tag.name.eq_ignore_ascii_case("tr") {
                row_cells = 0;
            }
            continue;
        }
        let lower = tag.name.to_ascii_lowercase();
        match lower.as_str() {
            "table" => {
                in_table = true;
                row_cells = 0;
            }
            "tr" if in_table => {
                row_cells = 0;
            }
            "td" | "th" if in_table => {
                row_cells = row_cells.saturating_add(1);
                total_cells = total_cells.saturating_add(1);
                if row_cells >= 2 || total_cells >= 4 {
                    rich_signal = true;
                }
            }
            "svg" | "figure" | "picture" => {
                rich_signal = true;
            }
            "img" => {
                let attrs = parse_tag_attrs(tag.attrs_raw);
                let src = attr_get(&attrs, "src")
                    .map(str::trim)
                    .unwrap_or("");
                if is_tracking_pixel(&attrs) {
                    tracking_pixels =
                        tracking_pixels.saturating_add(1);
                } else if is_remote_img_url(src) {
                    remote_images = remote_images.saturating_add(1);
                    content_images = content_images.saturating_add(1);
                    if remote_domains.len() < MAX_REMOTE_DOMAINS
                        && let Some(host) = extract_url_host(src)
                        && seen_domains.insert(host.clone())
                    {
                        remote_domains.push(host);
                    }
                } else if starts_with_ascii_ci(src, "cid:") {
                    inline_cid_refs =
                        inline_cid_refs.saturating_add(1);
                    content_images = content_images.saturating_add(1);
                } else if is_safe_local_or_data_img_src(src) {
                    content_images = content_images.saturating_add(1);
                }
            }
            _ => {}
        }

        if !rich_signal && tag.attrs_raw.contains("style") {
            let attrs = parse_tag_attrs(tag.attrs_raw);
            if let Some(style) = attr_get(&attrs, "style")
                && has_rich_css_layout(style)
            {
                rich_signal = true;
            }
        }
    }

    let cid_images = if cid_count > 0 {
        cid_count
    } else {
        inline_cid_refs
    };
    let rich = rich_signal || cid_images > 0 || content_images >= 2;

    HtmlAnalysis {
        rich,
        has_plain_alt,
        remote_images,
        tracking_pixels,
        remote_domains,
        cid_images,
    }
}

/// Sanitize untrusted `html` for embedded WebKit or `shr` rendering.
///
/// Strips scripts, iframes, forms, event handlers, embedded styles,
/// dangerous URI schemes, and tracking pixels (`1x1`, `0x0`, or
/// hidden).  When `allow_remote_images` is `false`, non-tracking
/// remote `<img>` elements are replaced with safe
/// `.nnus-img-placeholder` boxes.  The output is wrapped in a UTF-8
/// HTML5 document carrying a strict Content-Security-Policy `<meta>`.
#[must_use]
pub fn sanitize_html_embed(
    html: &str,
    allow_remote_images: bool,
) -> EmbedHtmlOutput {
    let analysis = analyze_html_part(html, false, 0);
    let preprocessed =
        preprocess_embed_images(html, allow_remote_images);
    let cleaned =
        run_embed_ammonia(&preprocessed, allow_remote_images);
    let csp = if allow_remote_images {
        EMBED_CSP_ALLOW_REMOTE
    } else {
        EMBED_CSP_BLOCKED
    };
    let doc = wrap_embed_document(&cleaned, csp);
    EmbedHtmlOutput {
        html: doc,
        analysis,
    }
}

/// Encode raw bytes as standard RFC 4648 Base64 without line breaks.
pub(crate) fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8] = concat!(
        "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "abcdefghijklmnopqrstuvwxyz",
        "0123456789+/"
    )
    .as_bytes();
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[((triple >> 18) & 0x3F) as usize]));
        out.push(char::from(TABLE[((triple >> 12) & 0x3F) as usize]));
        if chunk.len() > 1 {
            out.push(char::from(
                TABLE[((triple >> 6) & 0x3F) as usize],
            ));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[(triple & 0x3F) as usize]));
        } else {
            out.push('=');
        }
    }
    out
}

fn preprocess_embed_images(
    html: &str,
    allow_remote_images: bool,
) -> String {
    let mut out = String::with_capacity(html.len());
    let mut cursor = 0usize;

    for tag in iter_html_tags(html) {
        if tag.is_close || !tag.name.eq_ignore_ascii_case("img") {
            continue;
        }
        if let Some(before) = html.get(cursor..tag.start) {
            out.push_str(before);
        }
        cursor = tag.end;

        let attrs = parse_tag_attrs(tag.attrs_raw);
        if is_tracking_pixel(&attrs) {
            continue;
        }
        let src =
            attr_get(&attrs, "src").map(str::trim).unwrap_or("");
        if is_remote_img_url(src) {
            if allow_remote_images {
                let norm = normalize_remote_url(src);
                emit_sanitized_img(&mut out, &norm, &attrs);
            } else {
                let label = placeholder_label(&attrs, src);
                out.push_str("<div class=\"nnus-img-placeholder\">");
                out.push_str("[Blocked image: ");
                out.push_str(&escape_html(&label));
                out.push_str("]</div>");
            }
        } else if is_safe_local_or_data_img_src(src) {
            emit_sanitized_img(&mut out, src, &attrs);
        } else if starts_with_ascii_ci(src, "cid:") {
            let label = attr_get(&attrs, "alt")
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("inline image");
            let clipped =
                truncate_chars(label, MAX_PLACEHOLDER_LABEL_CHARS);
            out.push_str("<div class=\"nnus-img-placeholder\">");
            out.push_str("[Inline image unavailable: ");
            out.push_str(&escape_html(&clipped));
            out.push_str("]</div>");
        }
    }

    if let Some(tail) = html.get(cursor..) {
        out.push_str(tail);
    }
    out
}

fn emit_sanitized_img(
    out: &mut String,
    src: &str,
    attrs: &[(String, String)],
) {
    out.push_str("<img src=\"");
    out.push_str(&escape_html(src));
    out.push('"');
    for key in ["alt", "title", "width", "height"] {
        if let Some(val) = attr_get(attrs, key) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.push(' ');
                out.push_str(key);
                out.push_str("=\"");
                out.push_str(&escape_html(trimmed));
                out.push('"');
            }
        }
    }
    out.push('>');
}

fn run_embed_ammonia(
    html: &str,
    allow_remote_images: bool,
) -> String {
    let tags: HashSet<&str> = [
        "h1",
        "h2",
        "h3",
        "h4",
        "h5",
        "h6",
        "p",
        "div",
        "span",
        "section",
        "article",
        "header",
        "footer",
        "nav",
        "aside",
        "figure",
        "figcaption",
        "blockquote",
        "pre",
        "code",
        "ul",
        "ol",
        "li",
        "dl",
        "dt",
        "dd",
        "table",
        "thead",
        "tbody",
        "tfoot",
        "tr",
        "th",
        "td",
        "caption",
        "colgroup",
        "col",
        "a",
        "b",
        "strong",
        "i",
        "em",
        "u",
        "s",
        "del",
        "ins",
        "sub",
        "sup",
        "small",
        "mark",
        "abbr",
        "br",
        "hr",
        "img",
    ]
    .into_iter()
    .collect();

    let clean_content: HashSet<&str> = [
        "script", "style", "iframe", "object", "embed", "form",
        "noscript", "noframes", "noembed", "svg", "math", "template",
        "title", "xmp", "textarea", "select", "button", "option",
    ]
    .into_iter()
    .collect();

    let mut tag_attrs: HashMap<&str, HashSet<&str>> = HashMap::new();
    tag_attrs.insert("a", ["href", "title"].into_iter().collect());
    tag_attrs.insert(
        "img",
        ["src", "alt", "title", "width", "height"]
            .into_iter()
            .collect(),
    );
    tag_attrs.insert("div", ["class"].into_iter().collect());
    let cell_attrs: HashSet<&str> =
        ["colspan", "rowspan", "align", "valign"]
            .into_iter()
            .collect();
    tag_attrs.insert("td", cell_attrs.clone());
    tag_attrs.insert("th", cell_attrs);
    tag_attrs.insert("col", ["span"].into_iter().collect());
    tag_attrs.insert("colgroup", ["span"].into_iter().collect());
    tag_attrs.insert("abbr", ["title"].into_iter().collect());
    tag_attrs.insert("ol", ["start"].into_iter().collect());

    let schemes: HashSet<&str> =
        ["http", "https", "mailto", "news", "nntp", "data"]
            .into_iter()
            .collect();

    let mut builder = ammonia::Builder::empty();
    builder
        .tags(tags)
        .clean_content_tags(clean_content)
        .tag_attributes(tag_attrs)
        .url_schemes(schemes)
        .url_relative(ammonia::UrlRelative::PassThrough)
        .link_rel(Some("noopener noreferrer"))
        .attribute_filter(move |element, attr, value| {
            filter_embed_attribute(
                element,
                attr,
                value,
                allow_remote_images,
            )
        });
    builder.clean(html).to_string()
}

fn filter_embed_attribute<'a>(
    element: &str,
    attr: &str,
    value: &'a str,
    allow_remote_images: bool,
) -> Option<Cow<'a, str>> {
    match (element, attr) {
        ("a", "href") => {
            let trimmed = value.trim();
            let ok = trimmed.starts_with('#')
                || starts_with_ascii_ci(trimmed, "http://")
                || starts_with_ascii_ci(trimmed, "https://")
                || starts_with_ascii_ci(trimmed, "mailto:")
                || starts_with_ascii_ci(trimmed, "news:")
                || starts_with_ascii_ci(trimmed, "nntp:");
            if ok {
                Some(Cow::Borrowed(trimmed))
            } else {
                None
            }
        }
        ("img", "src") => {
            let trimmed = value.trim();
            if is_safe_local_or_data_img_src(trimmed)
                || (allow_remote_images && is_http_or_https(trimmed))
            {
                Some(Cow::Borrowed(trimmed))
            } else {
                None
            }
        }
        ("div", "class") => {
            if value == "nnus-img-placeholder" {
                Some(Cow::Borrowed(value))
            } else {
                None
            }
        }
        _ => Some(Cow::Borrowed(value)),
    }
}

fn wrap_embed_document(body: &str, csp: &str) -> String {
    format!(
        concat!(
            "<!DOCTYPE html><html><head>",
            "<meta charset=\"utf-8\">",
            "<meta http-equiv=\"Content-Security-Policy\" ",
            "content=\"{csp}\">",
            "<style id=\"nnus-base\">",
            "html,body{{margin:0;padding:8px 12px;",
            "overflow-x:hidden;word-wrap:break-word;",
            "font-family:system-ui,-apple-system,sans-serif;",
            "line-height:1.5;}}",
            "img{{max-width:100%;height:auto;}}",
            "table{{max-width:100%;border-collapse:collapse;}}",
            "td,th{{padding:4px 8px;vertical-align:top;}}",
            "pre,code{{overflow-x:auto;font-family:monospace;}}",
            ".nnus-img-placeholder{{display:inline-block;",
            "padding:2px 8px;margin:2px 0;",
            "border:1px dashed currentColor;opacity:0.75;",
            "font-size:0.9em;border-radius:3px;}}",
            "</style>",
            "</head><body>\n{body}\n</body></html>\n"
        ),
        csp = csp,
        body = body,
    )
}

struct HtmlTagSpan<'a> {
    start: usize,
    end: usize,
    is_close: bool,
    name: &'a str,
    attrs_raw: &'a str,
}

fn iter_html_tags(html: &str) -> Vec<HtmlTagSpan<'_>> {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < len {
        let Some(rel) = bytes[i..].iter().position(|&b| b == b'<')
        else {
            break;
        };
        let start = i + rel;
        if bytes.get(start..start + 4) == Some(b"<!--") {
            if let Some(end_rel) =
                find_bytes(&bytes[start + 4..], b"-->")
            {
                i = start + 4 + end_rel + 3;
                continue;
            }
            break;
        }
        let mut p = start + 1;
        if p >= len {
            break;
        }
        let is_close = bytes[p] == b'/';
        if is_close {
            p += 1;
        }
        let name_start = p;
        while p < len
            && (bytes[p].is_ascii_alphanumeric()
                || bytes[p] == b'-'
                || bytes[p] == b':')
        {
            p += 1;
        }
        if p == name_start {
            i = start + 1;
            continue;
        }
        let name = html.get(name_start..p).unwrap_or("");
        let attrs_start = p;
        let mut quote: Option<u8> = None;
        while p < len {
            let b = bytes[p];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                break;
            }
            p += 1;
        }
        if p >= len {
            break;
        }
        let attrs_end = if p > attrs_start && bytes[p - 1] == b'/' {
            p - 1
        } else {
            p
        };
        let attrs_raw =
            html.get(attrs_start..attrs_end).unwrap_or("");
        let end = p + 1;
        out.push(HtmlTagSpan {
            start,
            end,
            is_close,
            name,
            attrs_raw,
        });
        i = end;

        // Skip rawtext content inside `<script>` / `<style>` so fake
        // tags in strings do not affect structural analysis.
        if !is_close
            && (name.eq_ignore_ascii_case("script")
                || name.eq_ignore_ascii_case("style"))
        {
            let needle = if name.eq_ignore_ascii_case("script") {
                b"</script" as &[u8]
            } else {
                b"</style" as &[u8]
            };
            if let Some(close_rel) =
                find_bytes_ascii_ci(&bytes[i..], needle)
            {
                let after = i + close_rel + needle.len();
                if let Some(gt) =
                    bytes[after..].iter().position(|&b| b == b'>')
                {
                    i = after + gt + 1;
                }
            }
        }
    }
    out
}

fn parse_tag_attrs(raw: &str) -> Vec<(String, String)> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < len {
        while i < len
            && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/')
        {
            i += 1;
        }
        if i >= len {
            break;
        }
        let k0 = i;
        while i < len
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let key = raw.get(k0..i).unwrap_or("").to_ascii_lowercase();
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut val = String::new();
        if i < len && bytes[i] == b'=' {
            i += 1;
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let v0 = i;
                while i < len && bytes[i] != q {
                    i += 1;
                }
                val = decode_basic_entities(
                    raw.get(v0..i).unwrap_or(""),
                );
                if i < len {
                    i += 1;
                }
            } else {
                let v0 = i;
                while i < len && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                val = decode_basic_entities(
                    raw.get(v0..i).unwrap_or(""),
                );
            }
        }
        if !key.is_empty() {
            out.push((key, val));
        }
    }
    out
}

fn attr_get<'a>(
    attrs: &'a [(String, String)],
    key: &str,
) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

fn is_tracking_pixel(attrs: &[(String, String)]) -> bool {
    if let Some(w) = attr_get(attrs, "width")
        && parse_px_dimension(w).is_some_and(|n| n <= 1)
    {
        return true;
    }
    if let Some(h) = attr_get(attrs, "height")
        && parse_px_dimension(h).is_some_and(|n| n <= 1)
    {
        return true;
    }
    if let Some(style) = attr_get(attrs, "style") {
        for decl in style.split(';') {
            let Some((prop, val)) = decl.split_once(':') else {
                continue;
            };
            let p = prop.trim().to_ascii_lowercase();
            let v = val
                .trim()
                .trim_end_matches("!important")
                .trim()
                .to_ascii_lowercase();
            if (p == "display" && v == "none")
                || (p == "visibility" && v == "hidden")
                || (p == "opacity" && (v == "0" || v == "0.0"))
                || ((p == "width" || p == "height")
                    && parse_px_dimension(&v).is_some_and(|n| n <= 1))
            {
                return true;
            }
        }
    }
    false
}

fn parse_px_dimension(raw: &str) -> Option<u32> {
    let s = raw.trim().to_ascii_lowercase();
    if s.ends_with('%') {
        return None;
    }
    let num = s.strip_suffix("px").unwrap_or(&s).trim();
    if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    num.parse::<u32>().ok()
}

fn has_rich_css_layout(style: &str) -> bool {
    let compact: String = style
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    compact.contains("display:flex")
        || compact.contains("display:grid")
        || compact.contains("grid-template")
        || compact.contains("column-count")
}

fn is_http_or_https(url: &str) -> bool {
    starts_with_ascii_ci(url, "http://")
        || starts_with_ascii_ci(url, "https://")
}

fn is_remote_img_url(url: &str) -> bool {
    let u = url.trim();
    is_http_or_https(u) || u.starts_with("//")
}

fn normalize_remote_url(url: &str) -> String {
    let u = url.trim();
    if u.starts_with("//") {
        format!("https:{u}")
    } else {
        u.to_owned()
    }
}

fn is_safe_local_or_data_img_src(src: &str) -> bool {
    let s = src.trim();
    if let Some(rest) = s.strip_prefix("cid-")
        && !rest.is_empty()
        && !rest.contains('/')
        && !rest.contains('\\')
        && !rest.contains("..")
        && let Some((digits, ext)) = rest.split_once('.')
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && matches!(ext, "png" | "jpg" | "gif" | "webp")
    {
        return true;
    }
    for prefix in [
        "data:image/png;base64,",
        "data:image/jpeg;base64,",
        "data:image/jpg;base64,",
        "data:image/gif;base64,",
        "data:image/webp;base64,",
    ] {
        if let Some(b64) = strip_prefix_ascii_ci(s, prefix)
            && !b64.is_empty()
            && b64.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b'+' | b'/' | b'=' | b'\n' | b'\r')
            })
        {
            return true;
        }
    }
    false
}

fn extract_url_host(url: &str) -> Option<String> {
    let rest = strip_prefix_ascii_ci(url.trim(), "https://")
        .or_else(|| strip_prefix_ascii_ci(url.trim(), "http://"))
        .or_else(|| url.trim().strip_prefix("//"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port =
        authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if host_port.starts_with('[') {
        host_port.split_once(']').map(|(h, _)| format!("{h}]"))?
    } else {
        host_port
            .split_once(':')
            .map_or(host_port, |(h, _)| h)
            .to_owned()
    };
    let lower = host.trim().to_ascii_lowercase();
    if lower.is_empty() { None } else { Some(lower) }
}

fn placeholder_label(
    attrs: &[(String, String)],
    src: &str,
) -> String {
    if let Some(alt) = attr_get(attrs, "alt")
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return truncate_chars(alt, MAX_PLACEHOLDER_LABEL_CHARS);
    }
    extract_url_host(src)
        .map(|h| truncate_chars(&h, MAX_PLACEHOLDER_LABEL_CHARS))
        .unwrap_or_else(|| "remote image".to_owned())
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn decode_basic_entities(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            other => out.push(other),
        }
    }
    out
}

fn starts_with_ascii_ci(haystack: &str, prefix: &str) -> bool {
    haystack
        .get(..prefix.len())
        .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
}

fn strip_prefix_ascii_ci<'a>(
    haystack: &'a str,
    prefix: &str,
) -> Option<&'a str> {
    if starts_with_ascii_ci(haystack, prefix) {
        haystack.get(prefix.len()..)
    } else {
        None
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn find_bytes_ascii_ci(
    haystack: &[u8],
    needle: &[u8],
) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w.eq_ignore_ascii_case(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analyze_detects_rich_tables_domains_and_tracking_pixels() {
        let html = concat!(
            "<table><tr><td>Left</td><td>Right</td></tr></table>",
            "<img src=\"https://cdn.example.org/hero.png\" ",
            "alt=\"Hero\" width=\"600\">",
            "<img src=\"http://track.evil/px.gif\" ",
            "width=\"1\" height=\"1\">",
            "<img src=\"https://track2.evil/hide.png\" ",
            "style=\"display: none\">",
            "<img src=\"https://cdn.example.org/sub.png\">",
            "<img src=\"https://img.example.net/banner.webp\">",
        );
        let meta = analyze_html_part(html, true, 1);
        assert!(meta.rich);
        assert!(meta.has_plain_alt);
        assert_eq!(meta.remote_images, 3);
        assert_eq!(meta.tracking_pixels, 2);
        assert_eq!(
            meta.remote_domains,
            vec![
                "cdn.example.org".to_owned(),
                "img.example.net".to_owned(),
            ]
        );
        assert_eq!(meta.cid_images, 1);
    }

    #[test]
    fn analyze_marks_simple_html_non_rich() {
        let simple = concat!(
            "<p>Hello <a href=\"https://gnu.org\">GNU</a></p>",
            "<p>Plain paragraph only.</p>"
        );
        let meta = analyze_html_part(simple, true, 0);
        assert!(!meta.rich);
        assert_eq!(meta.remote_images, 0);
        assert_eq!(meta.tracking_pixels, 0);
        assert!(meta.remote_domains.is_empty());
    }

    #[test]
    fn sanitize_embed_strips_xss_forms_frames_and_blocks_remote_imgs()
    {
        let evil = concat!(
            "<script>alert('xss')</script>",
            "<style>body{background:",
            "url(https://leak.evil/b)}</style>",
            "<iframe src=\"https://evil.example/frame\"></iframe>",
            "<form action=\"https://phish.example\">",
            "<input type=\"password\"><button>Go</button></form>",
            "<a href=\"javascript:evil()\" onclick=\"boom()\">X</a>",
            "<a href=\"data:text/html,<script>1</script>\">D</a>",
            "<a href=\"https://gnu.org\">GNU</a>",
            "<img src=\"https://track.evil/1x1.gif\" ",
            "width=\"1\" height=\"1\">",
            "<img src=\"https://cdn.example.org/photo.jpg\" ",
            "alt=\"Release chart\" onerror=\"steal()\">",
            "<img src=\"data:image/svg+xml;base64,PHN2Zz4=\">",
        );
        let blocked = sanitize_html_embed(evil, false);
        assert!(blocked.html.contains(EMBED_CSP_BLOCKED));
        assert!(!blocked.html.contains("<script"));
        assert!(!blocked.html.contains("alert("));
        assert!(!blocked.html.contains("<iframe"));
        assert!(!blocked.html.contains("<form"));
        assert!(!blocked.html.contains("<input"));
        assert!(!blocked.html.contains("onclick"));
        assert!(!blocked.html.contains("onerror"));
        assert!(!blocked.html.contains("javascript:"));
        assert!(!blocked.html.contains("leak.evil"));
        assert!(!blocked.html.contains("track.evil"));
        assert!(!blocked.html.contains("data:text/html"));
        assert!(!blocked.html.contains("data:image/svg+xml"));
        assert!(!blocked.html.contains("cdn.example.org/photo.jpg"));
        assert!(
            blocked.html.contains("class=\"nnus-img-placeholder\"")
        );
        assert!(
            blocked.html.contains("[Blocked image: Release chart]")
        );
        assert!(blocked.html.contains("href=\"https://gnu.org\""));

        // Allowing remote images preserves photo.jpg and switches
        // CSP, while STILL stripping the 1x1 tracking pixel and XSS.
        let allowed = sanitize_html_embed(evil, true);
        assert!(allowed.html.contains(EMBED_CSP_ALLOW_REMOTE));
        assert!(
            allowed.html.contains(
                "src=\"https://cdn.example.org/photo.jpg\""
            )
        );
        assert!(!allowed.html.contains("track.evil"));
        assert!(!allowed.html.contains("onerror"));
        assert!(!allowed.html.contains("<script"));
    }

    #[test]
    fn sanitize_embed_keeps_safe_local_cid_and_raster_data_uris() {
        let html = concat!(
            "<p><img src=\"cid-1.png\" alt=\"Logo\"></p>",
            "<p><img src=\"data:image/png;base64,iVBORw==\"></p>",
            "<p><img src=\"../etc/passwd\"></p>",
            "<p><img src=\"file:///etc/hosts\"></p>",
        );
        let out = sanitize_html_embed(html, false);
        assert!(out.html.contains("src=\"cid-1.png\""));
        assert!(
            out.html
                .contains("src=\"data:image/png;base64,iVBORw==\"")
        );
        assert!(!out.html.contains("../etc/passwd"));
        assert!(!out.html.contains("file:///etc/hosts"));
    }

    #[test]
    fn encode_base64_matches_rfc4648_vectors() {
        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"foobar"), "Zm9vYmFy");
    }
}
