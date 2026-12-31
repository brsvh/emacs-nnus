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

//! HTML sanitization (`ammonia`), complexity analysis, and
//! plain-text or embedded rendering.

mod embed;

use std::collections::HashSet;

pub(crate) use embed::encode_base64;
pub use embed::{
    EmbedHtmlOutput, HtmlAnalysis, analyze_html_part,
    sanitize_html_embed,
};

use crate::charset::normalize_lf;
use crate::error::MimeError;

/// Maximum virtual column width passed to `html2text` so paragraphs
/// stay single-line ("one paragraph per line") for frontend wrapping.
const HTML_RENDER_WIDTH: usize = 10_000;

/// Sanitize untrusted HTML with `ammonia`, stripping scripts,
/// frames, dangerous URI schemes (`javascript:`, `data:`), event
/// handlers, and remote `<img>` tracking pixels.
#[must_use]
pub fn sanitize_html(html: &str) -> String {
    let mut schemes: HashSet<&str> = HashSet::new();
    schemes.insert("http");
    schemes.insert("https");
    schemes.insert("mailto");
    schemes.insert("news");
    schemes.insert("nntp");

    let mut builder = ammonia::Builder::default();
    builder
        .rm_tags(["img", "picture", "source", "iframe", "script"])
        .add_clean_content_tags([
            "iframe", "noscript", "noframes", "noembed", "object",
            "embed", "svg", "math", "template", "title", "xmp",
            "textarea",
        ])
        .url_schemes(schemes)
        .link_rel(None);
    builder.clean(html).to_string()
}

/// Sanitize untrusted HTML and render it into clean UTF-8 + LF plain
/// text with one paragraph per line.
///
/// # Errors
///
/// Returns [`MimeError::HtmlRender`] if `html2text` fails.
pub fn sanitize_and_render_html(
    html: &str,
) -> Result<String, MimeError> {
    let clean = sanitize_html(html);
    let rendered = html2text::config::plain_no_decorate()
        .no_table_borders()
        .string_from_read(clean.as_bytes(), HTML_RENDER_WIDTH)
        .map_err(|e| MimeError::HtmlRender(e.to_string()))?;
    Ok(collapse_excess_blank_lines(&normalize_lf(&rendered)))
}

fn collapse_excess_blank_lines(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0usize;
    for (idx, line) in text.split('\n').enumerate() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            blank_run += 1;
            if blank_run > 2 {
                continue;
            }
        } else {
            blank_run = 0;
        }
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(trimmed);
    }
    out.trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_script_iframe_javascript_and_tracking_pixels() {
        let evil = concat!(
            "<html><body>",
            "<script>alert('xss')</script>",
            "<iframe src=\"https://evil.example/x\"></iframe>",
            "<img src=\"https://track.example/pixel.gif\" ",
            "width=\"1\" height=\"1\">",
            "<p>Hello <a href=\"javascript:evil()\">click</a> ",
            "and <a href=\"https://gnu.org\">GNU</a>.</p>",
            "</body></html>"
        );
        let clean = sanitize_html(evil);
        assert!(!clean.contains("script"));
        assert!(!clean.contains("alert"));
        assert!(!clean.contains("iframe"));
        assert!(!clean.contains("javascript:"));
        assert!(!clean.contains("track.example"));
        assert!(!clean.contains("<img"));

        let text = sanitize_and_render_html(evil)
            .unwrap_or_else(|_| String::new());
        assert!(
            text.contains("Hello click and") && text.contains("GNU"),
            "unexpected rendered text: {text:?} (clean={clean:?})"
        );
        assert!(!text.contains("alert"));
        assert!(!text.contains("track.example"));
    }

    #[test]
    fn strips_rawtext_and_subtree_content_tags() {
        let evil = concat!(
            "<html><head><title>LEAK_TITLE</title></head><body>",
            "<iframe><script>LEAK_IFRAME</script></iframe>",
            "<noscript><img src=\"https://track.invalid/x\">",
            "LEAK_NS</noscript>",
            "<svg><desc>LEAK_SVG</desc></svg>",
            "<math><mtext>LEAK_MATH</mtext></math>",
            "<textarea>LEAK_TA</textarea>",
            "<template>LEAK_TPL</template>",
            "<p>Visible body</p>",
            "</body></html>"
        );
        let clean = sanitize_html(evil);
        for leak in [
            "LEAK_TITLE",
            "LEAK_IFRAME",
            "LEAK_NS",
            "LEAK_SVG",
            "LEAK_MATH",
            "LEAK_TA",
            "LEAK_TPL",
            "track.invalid",
        ] {
            assert!(
                !clean.contains(leak),
                "clean HTML leaked {leak}: {clean:?}"
            );
        }
        assert!(clean.contains("Visible body"));
    }

    #[test]
    fn wide_table_does_not_amplify_border_memory() {
        let mut html = String::from("<table><tr>");
        for _ in 0..5_001 {
            html.push_str("<td>a</td>");
        }
        html.push_str("</tr></table>");
        let rendered = sanitize_and_render_html(&html)
            .unwrap_or_else(|_| String::new());
        assert!(
            rendered.len() < 100_000,
            "wide table amplified to {} bytes",
            rendered.len()
        );
    }
}
