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

//! Logical IMAP line framing representation and S-expression
//! tokenizer handling atoms, quoted strings, bracketed section names,
//! `NIL`, nested lists, and octet-counted literals.

/// One segment of a single logical IMAP response line.
///
/// An IMAP response carrying `{N}\r\n<N bytes>...` is framed by the
/// wire reader into alternating [`LineSeg::Text`] and
/// [`LineSeg::Literal`] segments before tokenization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LineSeg {
    /// Non-literal line text (without trailing CRLF).
    Text(Vec<u8>),
    /// Exact octet-counted `{N}` literal payload.
    Literal(Vec<u8>),
}

/// A complete logical IMAP response (text segments interleaved with
/// exact binary literals).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RawImapLine {
    pub(crate) segments: Vec<LineSeg>,
}

impl RawImapLine {
    /// Create a text-only logical line (primarily for unit tests).
    #[cfg(test)]
    pub(crate) fn from_text(s: &str) -> Self {
        Self {
            segments: vec![LineSeg::Text(s.as_bytes().to_vec())],
        }
    }

    /// Flatten all text segments into a lossy UTF-8 string (for
    /// diagnostics and status-line text).
    #[must_use]
    pub(crate) fn lossy_text(&self) -> String {
        let mut out = String::new();
        for seg in &self.segments {
            if let LineSeg::Text(b) = seg {
                out.push_str(&String::from_utf8_lossy(b));
            }
        }
        out
    }
}

/// Parsed IMAP S-expression token/value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ImapValue {
    /// Unquoted atom (including bracketed section descriptors such as
    /// `BODY[HEADER.FIELDS (REFERENCES)]` or `BODY[]`).
    Atom(String),
    /// Double-quoted string with `\"` and `\\` unescaped.
    Quoted(String),
    /// Octet-counted `{N}` literal bytes.
    Literal(Vec<u8>),
    /// Unquoted `NIL`.
    Nil,
    /// Parenthesized list `(...)`.
    List(Vec<ImapValue>),
}

impl ImapValue {
    /// Extract a UTF-8 string view for `Atom`, `Quoted`, or
    /// `Literal` (`None` for `Nil` or `List`).
    #[must_use]
    pub(crate) fn as_lossy_string(&self) -> Option<String> {
        match self {
            Self::Atom(s) | Self::Quoted(s) => Some(s.clone()),
            Self::Literal(b) => {
                Some(String::from_utf8_lossy(b).into_owned())
            }
            Self::Nil | Self::List(_) => None,
        }
    }

    /// Extract raw bytes for `Literal`, `Quoted`, or `Atom`.
    #[must_use]
    pub(crate) fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Literal(b) => Some(b.as_slice()),
            Self::Atom(s) | Self::Quoted(s) => Some(s.as_bytes()),
            Self::Nil | Self::List(_) => None,
        }
    }

    /// Parse an unsigned 32-bit integer atom.
    #[must_use]
    pub(crate) fn as_u32(&self) -> Option<u32> {
        match self {
            Self::Atom(s) => s.parse::<u32>().ok(),
            _ => None,
        }
    }

    /// Parse an unsigned 64-bit integer atom.
    #[must_use]
    pub(crate) fn as_u64(&self) -> Option<u64> {
        match self {
            Self::Atom(s) => s.parse::<u64>().ok(),
            _ => None,
        }
    }

    /// Borrow child values when `self` is a `List`.
    #[must_use]
    pub(crate) fn as_list(&self) -> Option<&[ImapValue]> {
        match self {
            Self::List(items) => Some(items.as_slice()),
            _ => None,
        }
    }

    /// Compare an atom case-insensitively against `expected`.
    #[must_use]
    pub(crate) fn is_atom_ci(&self, expected: &str) -> bool {
        matches!(
            self,
            Self::Atom(s) if s.eq_ignore_ascii_case(expected)
        )
    }
}

/// Tokenize a [`RawImapLine`] into top-level [`ImapValue`] items.
#[must_use]
pub(crate) fn parse_sexp_tokens(
    line: &RawImapLine,
) -> Vec<ImapValue> {
    let mut stack: Vec<Vec<ImapValue>> = vec![Vec::new()];

    for seg in &line.segments {
        match seg {
            LineSeg::Literal(bytes) => {
                if let Some(top) = stack.last_mut() {
                    top.push(ImapValue::Literal(bytes.clone()));
                }
            }
            LineSeg::Text(bytes) => {
                tokenize_text_segment(bytes, &mut stack);
            }
        }
    }

    while stack.len() > 1 {
        if let Some(items) = stack.pop()
            && let Some(parent) = stack.last_mut()
        {
            parent.push(ImapValue::List(items));
        }
    }
    stack.pop().unwrap_or_default()
}

fn tokenize_text_segment(
    bytes: &[u8],
    stack: &mut Vec<Vec<ImapValue>>,
) {
    let mut i = 0usize;
    let len = bytes.len();
    while i < len {
        let b = bytes[i];
        if b == b' ' || b == b'\t' {
            i += 1;
            continue;
        }
        if b == b'(' {
            // Limit nesting depth against pathological input.
            if stack.len() < 32 {
                stack.push(Vec::new());
            }
            i += 1;
            continue;
        }
        if b == b')' {
            if stack.len() > 1
                && let Some(items) = stack.pop()
                && let Some(parent) = stack.last_mut()
            {
                parent.push(ImapValue::List(items));
            }
            i += 1;
            continue;
        }
        if b == b'"' {
            i += 1;
            let mut buf = Vec::new();
            while i < len {
                let ch = bytes[i];
                if ch == b'\\' && i + 1 < len {
                    buf.push(bytes[i + 1]);
                    i += 2;
                    continue;
                }
                if ch == b'"' {
                    i += 1;
                    break;
                }
                buf.push(ch);
                i += 1;
            }
            if let Some(top) = stack.last_mut() {
                top.push(ImapValue::Quoted(
                    String::from_utf8_lossy(&buf).into_owned(),
                ));
            }
            continue;
        }

        // Unquoted atom (keeping balanced `[...]` section specs such
        // as `BODY[HEADER.FIELDS (REFERENCES)]` intact).
        let start = i;
        let mut bracket_depth = 0u32;
        while i < len {
            let ch = bytes[i];
            if ch == b'[' {
                bracket_depth += 1;
                i += 1;
                continue;
            }
            if ch == b']' && bracket_depth > 0 {
                bracket_depth -= 1;
                i += 1;
                continue;
            }
            if bracket_depth == 0
                && matches!(ch, b' ' | b'\t' | b'(' | b')' | b'"')
            {
                break;
            }
            i += 1;
        }
        let atom =
            String::from_utf8_lossy(&bytes[start..i]).into_owned();
        if let Some(top) = stack.last_mut() {
            if atom.eq_ignore_ascii_case("NIL") {
                top.push(ImapValue::Nil);
            } else {
                top.push(ImapValue::Atom(atom));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizer_keeps_body_section_and_literals_intact() {
        let line = RawImapLine {
            segments: vec![
                LineSeg::Text(
                    concat!(
                        "* 1 FETCH (UID 42 FLAGS (\\Seen) ",
                        "BODY[HEADER.FIELDS (REFERENCES)] "
                    )
                    .as_bytes()
                    .to_vec(),
                ),
                LineSeg::Literal(
                    b"References: <a@b>\r\n\r\n".to_vec(),
                ),
                LineSeg::Text(b" ENVELOPE (NIL \"NIL\"))".to_vec()),
            ],
        };
        let toks = parse_sexp_tokens(&line);
        assert_eq!(toks.len(), 4);
        let list = toks[3].as_list().unwrap_or(&[]);
        assert_eq!(
            list[4],
            ImapValue::Atom(
                "BODY[HEADER.FIELDS (REFERENCES)]".to_owned()
            )
        );
        assert_eq!(
            list[5],
            ImapValue::Literal(b"References: <a@b>\r\n\r\n".to_vec())
        );
        let env = list[7].as_list().unwrap_or(&[]);
        assert_eq!(env[0], ImapValue::Nil);
        assert_eq!(env[1], ImapValue::Quoted("NIL".to_owned()));
    }
}
