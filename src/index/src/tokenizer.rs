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

//! Custom Tantivy tokenizers (`nnus_text`, `nnus_addr`,
//! `nnus_ident`), code-identifier extraction, and unquoted body text
//! extraction.

use std::collections::HashSet;

use nnus_mime::{DecodeOptions, HeaderDisplayMode, decode_article};
use tantivy::Index;
use tantivy::tokenizer::{
    LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer,
    Token, TokenStream, Tokenizer, WhitespaceTokenizer,
};

/// Registered tokenizer name for subject and body text.
pub(crate) const TOKENIZER_TEXT: &str = "nnus_text";
/// Registered tokenizer name for `From`/`To`/`Cc` address headers.
pub(crate) const TOKENIZER_ADDR: &str = "nnus_addr";
/// Registered tokenizer name for extracted source-code identifiers.
pub(crate) const TOKENIZER_IDENT: &str = "nnus_ident";

const MAX_TEXT_TOKEN_BYTES: usize = 40;
const MAX_IDENT_TOKEN_BYTES: usize = 64;
const MAX_IDENTS_PER_ARTICLE: usize = 512;
const MAX_BODY_INDEX_BYTES: usize = 32 * 1024;

fn is_hex_or_long_numeric_noise(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.len() >= 8 && bytes.iter().all(u8::is_ascii_digit) {
        return true;
    }
    if bytes.len() >= 12
        && bytes.iter().all(u8::is_ascii_hexdigit)
        && bytes.iter().any(u8::is_ascii_digit)
    {
        return true;
    }
    false
}

/// Hybrid script-aware tokenizer:
/// - CJK (Han, Hiragana, Katakana, Hangul) runs emit overlapping
///   adjacent bigrams (or a single character for length-1 runs) with
///   consecutive positions for phrase search.
/// - Non-CJK alphanumeric runs are split on non-alphanumeric
///   boundaries, lowercased, and filtered to at most 40 bytes.
/// - No stemming is applied so technical terms stay exact.
#[derive(Debug, Clone, Default)]
pub struct NnusTextTokenizer;

/// Token stream yielded by [`NnusTextTokenizer`].
#[derive(Debug)]
pub struct NnusTextTokenStream {
    tokens: Vec<Token>,
    cursor: usize,
    started: bool,
}

impl TokenStream for NnusTextTokenStream {
    fn advance(&mut self) -> bool {
        if !self.started {
            self.started = true;
            return !self.tokens.is_empty();
        }
        if self.cursor + 1 < self.tokens.len() {
            self.cursor += 1;
            true
        } else {
            false
        }
    }

    fn token(&self) -> &Token {
        static EMPTY: Token = Token {
            offset_from: 0,
            offset_to: 0,
            position: 0,
            text: String::new(),
            position_length: 1,
        };
        self.tokens.get(self.cursor).unwrap_or(&EMPTY)
    }

    fn token_mut(&mut self) -> &mut Token {
        if self.tokens.is_empty() {
            self.tokens.push(Token::default());
            self.cursor = 0;
        }
        let idx = self.cursor.min(self.tokens.len() - 1);
        &mut self.tokens[idx]
    }
}

impl Tokenizer for NnusTextTokenizer {
    type TokenStream<'a> = NnusTextTokenStream;

    fn token_stream<'a>(
        &'a mut self,
        text: &'a str,
    ) -> Self::TokenStream<'a> {
        NnusTextTokenStream {
            tokens: tokenize_text_runs(text),
            cursor: 0,
            started: false,
        }
    }
}

/// Register `nnus_text`, `nnus_addr`, and `nnus_ident` on `index`.
pub(crate) fn register_tokenizers(index: &Index) {
    index.tokenizers().register(
        TOKENIZER_TEXT,
        TextAnalyzer::from(NnusTextTokenizer),
    );
    index.tokenizers().register(
        TOKENIZER_ADDR,
        TextAnalyzer::builder(SimpleTokenizer::default())
            .filter(RemoveLongFilter::limit(MAX_IDENT_TOKEN_BYTES))
            .filter(LowerCaser)
            .build(),
    );
    index.tokenizers().register(
        TOKENIZER_IDENT,
        TextAnalyzer::builder(WhitespaceTokenizer::default())
            .filter(RemoveLongFilter::limit(MAX_IDENT_TOKEN_BYTES))
            .filter(LowerCaser)
            .build(),
    );
}

/// Tokenize `text` using the exact `nnus_text` rules and return the
/// emitted lowercase token strings (used by query builders as well).
#[must_use]
pub(crate) fn analyze_text_terms(text: &str) -> Vec<String> {
    tokenize_text_runs(text)
        .into_iter()
        .map(|t| t.text)
        .collect()
}

/// Tokenize an address string using `nnus_addr` rules.
#[must_use]
pub(crate) fn analyze_addr_terms(text: &str) -> Vec<String> {
    let mut analyzer =
        TextAnalyzer::builder(SimpleTokenizer::default())
            .filter(RemoveLongFilter::limit(MAX_IDENT_TOKEN_BYTES))
            .filter(LowerCaser)
            .build();
    let mut stream = analyzer.token_stream(text);
    let mut out = Vec::new();
    while stream.advance() {
        out.push(stream.token().text.clone());
    }
    out
}

/// Tokenize an identifier query string using `nnus_ident` rules.
#[must_use]
pub(crate) fn analyze_ident_terms(text: &str) -> Vec<String> {
    let mut analyzer =
        TextAnalyzer::builder(WhitespaceTokenizer::default())
            .filter(RemoveLongFilter::limit(MAX_IDENT_TOKEN_BYTES))
            .filter(LowerCaser)
            .build();
    let mut stream = analyzer.token_stream(text);
    let mut out = Vec::new();
    while stream.advance() {
        out.push(stream.token().text.clone());
    }
    out
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x1100..=0x11FF
            | 0x3040..=0x30FF
            | 0x3130..=0x318F
            | 0x31F0..=0x31FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0x20000..=0x323AF
    )
}

fn tokenize_text_runs(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut position = 0usize;
    let mut cjk_run: Vec<(usize, usize, char)> = Vec::new();
    let mut word_start: Option<usize> = None;
    let mut word_buf = String::new();

    fn flush_word(
        word_start: &mut Option<usize>,
        word_buf: &mut String,
        end_off: usize,
        pos: &mut usize,
        out: &mut Vec<Token>,
    ) {
        if let Some(start) = word_start.take() {
            if !word_buf.is_empty()
                && word_buf.len() <= MAX_TEXT_TOKEN_BYTES
                && !is_hex_or_long_numeric_noise(word_buf)
            {
                out.push(Token {
                    offset_from: start,
                    offset_to: end_off,
                    position: *pos,
                    text: std::mem::take(word_buf),
                    position_length: 1,
                });
                *pos += 1;
            } else {
                word_buf.clear();
            }
        }
    }

    fn flush_cjk(
        run: &mut Vec<(usize, usize, char)>,
        pos: &mut usize,
        out: &mut Vec<Token>,
    ) {
        if run.is_empty() {
            return;
        }
        if run.len() == 1 {
            let (s, e, ch) = run[0];
            let mut sbuf = String::with_capacity(ch.len_utf8());
            sbuf.push(ch);
            out.push(Token {
                offset_from: s,
                offset_to: e,
                position: *pos,
                text: sbuf,
                position_length: 1,
            });
            *pos += 1;
        } else {
            for pair in run.windows(2) {
                let (s, _, c1) = pair[0];
                let (_, e, c2) = pair[1];
                let mut bg = String::with_capacity(
                    c1.len_utf8() + c2.len_utf8(),
                );
                bg.push(c1);
                bg.push(c2);
                out.push(Token {
                    offset_from: s,
                    offset_to: e,
                    position: *pos,
                    text: bg,
                    position_length: 1,
                });
                *pos += 1;
            }
        }
        run.clear();
    }

    for (idx, ch) in text.char_indices() {
        let next = idx + ch.len_utf8();
        if is_cjk_char(ch) {
            flush_word(
                &mut word_start,
                &mut word_buf,
                idx,
                &mut position,
                &mut tokens,
            );
            cjk_run.push((idx, next, ch));
        } else if ch.is_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut position, &mut tokens);
            if word_start.is_none() {
                word_start = Some(idx);
            }
            for lc in ch.to_lowercase() {
                word_buf.push(lc);
            }
        } else {
            flush_word(
                &mut word_start,
                &mut word_buf,
                idx,
                &mut position,
                &mut tokens,
            );
            flush_cjk(&mut cjk_run, &mut position, &mut tokens);
        }
    }
    flush_word(
        &mut word_start,
        &mut word_buf,
        text.len(),
        &mut position,
        &mut tokens,
    );
    flush_cjk(&mut cjk_run, &mut position, &mut tokens);
    tokens
}

/// Extract deduplicated source-code identifiers from `text` joined
/// by single spaces.
///
/// Matches `[A-Za-z_][A-Za-z0-9_]*` optionally joined by `::`, `->`,
/// or `.` with length `3..=64` containing at least one underscore,
/// digit, connector, or internal camelCase transition.
#[must_use]
pub fn extract_identifiers(text: &str) -> String {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = String::new();
    let mut i = 0usize;

    while i < len {
        if !is_ident_start(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < len && is_ident_cont(bytes[i]) {
            i += 1;
        }
        let mut end = i;

        loop {
            let conn_len = if i + 2 < len
                && ((bytes[i] == b':' && bytes[i + 1] == b':')
                    || (bytes[i] == b'-' && bytes[i + 1] == b'>'))
                && is_ident_start(bytes[i + 2])
            {
                2
            } else if i + 1 < len
                && bytes[i] == b'.'
                && is_ident_start(bytes[i + 1])
            {
                1
            } else {
                0
            };
            if conn_len == 0 {
                break;
            }
            i += conn_len + 1;
            while i < len && is_ident_cont(bytes[i]) {
                i += 1;
            }
            end = i;
        }

        let slice = &text[start..end];
        if qualify_identifier(slice) {
            let lower = slice.to_ascii_lowercase();
            if seen.insert(lower.clone()) {
                if !out.is_empty() {
                    out.push(' ');
                }
                out.push_str(&lower);
                if seen.len() >= MAX_IDENTS_PER_ARTICLE {
                    break;
                }
            }
        }
    }
    out
}

const fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

const fn is_ident_cont(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn qualify_identifier(s: &str) -> bool {
    if s.len() < 3 || s.len() > MAX_IDENT_TOKEN_BYTES {
        return false;
    }
    if is_hex_or_long_numeric_noise(s) {
        return false;
    }
    let bytes = s.as_bytes();
    let mut has_lower = false;
    for (idx, &b) in bytes.iter().enumerate() {
        if b == b'_'
            || b.is_ascii_digit()
            || b == b':'
            || b == b'>'
            || b == b'.'
        {
            return true;
        }
        if b.is_ascii_lowercase() {
            has_lower = true;
        } else if b.is_ascii_uppercase() && idx > 0 && has_lower {
            return true;
        }
    }
    false
}

/// Decode a raw RFC 5322 article via `nnus-mime` and return
/// `(unquoted_body_text, extracted_identifiers)` for body-tier
/// indexing.
#[must_use]
pub fn extract_searchable_body(raw: &[u8]) -> (String, String) {
    let opts = DecodeOptions {
        prefer: vec!["text/plain".to_owned(), "text/html".to_owned()],
        quote_fold: false,
        headers: HeaderDisplayMode::None,
        charset: None,
        wash: Default::default(),
    };
    let decoded = decode_article(raw, &opts);
    let mut body = decoded.plain_text_noquote;
    if body.len() > MAX_BODY_INDEX_BYTES {
        let mut cut = MAX_BODY_INDEX_BYTES;
        while cut > 0 && !body.is_char_boundary(cut) {
            cut -= 1;
        }
        body.truncate(cut);
    }
    let ident = extract_identifiers(&body);
    (body, ident)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_bigrams_and_latin_tokens_preserve_positions() {
        let mut tok = NnusTextTokenizer;
        let mut stream =
            tok.token_stream("Emacs 中文搜索 汉字 test_fn 独");
        let mut got = Vec::new();
        while stream.advance() {
            let t = stream.token();
            got.push((t.position, t.text.clone()));
        }
        assert_eq!(
            got,
            vec![
                (0, "emacs".to_owned()),
                (1, "中文".to_owned()),
                (2, "文搜".to_owned()),
                (3, "搜索".to_owned()),
                (4, "汉字".to_owned()),
                (5, "test".to_owned()),
                (6, "fn".to_owned()),
                (7, "独".to_owned()),
            ]
        );
    }

    #[test]
    fn identifier_extractor_keeps_code_tokens_and_deduplicates() {
        let text = concat!(
            "Call std::sync::Mutex and json_parse_buffer or ",
            "parseHeader plus ctx->next_node and plain words. ",
            "Repeat json_parse_buffer and foo.bar_baz!"
        );
        let idents = extract_identifiers(text);
        let parts: Vec<&str> = idents.split_whitespace().collect();
        assert!(parts.contains(&"std::sync::mutex"));
        assert!(parts.contains(&"json_parse_buffer"));
        assert!(parts.contains(&"parseheader"));
        assert!(parts.contains(&"ctx->next_node"));
        assert!(parts.contains(&"foo.bar_baz"));
        assert!(!parts.contains(&"call"));
        assert!(!parts.contains(&"plain"));
        assert_eq!(
            parts
                .iter()
                .filter(|&&s| s == "json_parse_buffer")
                .count(),
            1
        );
    }
}
