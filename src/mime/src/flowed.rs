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

//! RFC 3676 `format=flowed` paragraph reconstruction.

/// Reconstruct RFC 3676 `format=flowed` text into one line per
/// paragraph while preserving quote depth and `-- ` signature lines.
///
/// Expects LF-normalized input.  When `delsp` is `true`
/// (`DelSp=yes`), the single trailing soft-break space is removed
/// before concatenating the next flowed line.
#[must_use]
pub fn unflow_rfc3676(text: &str, delsp: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_depth: Option<usize> = None;
    let mut pending = String::new();
    let mut first_line = true;

    fn flush(
        out: &mut String,
        pending_depth: &mut Option<usize>,
        pending: &mut String,
        first_line: &mut bool,
    ) {
        if let Some(depth) = pending_depth.take() {
            if !*first_line {
                out.push('\n');
            }
            *first_line = false;
            for _ in 0..depth {
                out.push('>');
            }
            if depth > 0 && !pending.is_empty() {
                out.push(' ');
            }
            out.push_str(pending);
            pending.clear();
        }
    }

    for raw_line in text.split('\n') {
        let depth =
            raw_line.bytes().take_while(|&b| b == b'>').count();
        let after_quotes = &raw_line[depth..];

        // RFC 3676 §4.4: space-unstuffing strips at most one
        // leading space after the quote prefix.
        let unstuffed =
            after_quotes.strip_prefix(' ').unwrap_or(after_quotes);

        // RFC 3676 §4.3: `-- ` is always a fixed signature
        // separator, never flowed.
        let is_sig_sep = unstuffed == "-- ";
        let is_flowed = !is_sig_sep && unstuffed.ends_with(' ');

        let piece = if is_flowed && delsp {
            &unstuffed[..unstuffed.len() - 1]
        } else {
            unstuffed
        };

        if let Some(cur_depth) = pending_depth {
            if cur_depth == depth && !is_sig_sep {
                pending.push_str(piece);
                if !is_flowed {
                    flush(
                        &mut out,
                        &mut pending_depth,
                        &mut pending,
                        &mut first_line,
                    );
                }
                continue;
            }
            // Quote depth changed or signature separator arrived:
            // flush the previous flowed paragraph first.
            flush(
                &mut out,
                &mut pending_depth,
                &mut pending,
                &mut first_line,
            );
        }

        if is_flowed {
            pending_depth = Some(depth);
            pending.push_str(piece);
        } else {
            if !first_line {
                out.push('\n');
            }
            first_line = false;
            for _ in 0..depth {
                out.push('>');
            }
            if depth > 0 && !piece.is_empty() {
                out.push(' ');
            }
            out.push_str(piece);
        }
    }

    flush(
        &mut out,
        &mut pending_depth,
        &mut pending,
        &mut first_line,
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unflows_paragraphs_space_unstuffs_and_preserves_sig() {
        let src = concat!(
            "Hello ",
            "world \n",
            " from flowed.\n",
            "> First quoted \n",
            ">  stuffed line.\n",
            ">> Deep \n",
            ">> quote.\n",
            "-- \n",
            "Alice"
        );
        let out = unflow_rfc3676(src, false);
        assert_eq!(
            out,
            concat!(
                "Hello world from flowed.\n",
                "> First quoted  stuffed line.\n",
                ">> Deep quote.\n",
                "-- \n",
                "Alice"
            )
        );
    }

    #[test]
    fn respects_delsp_yes_for_cjk_or_urls() {
        let src = "你好 \n世界\n";
        assert_eq!(unflow_rfc3676(src, true), "你好世界\n");
        assert_eq!(unflow_rfc3676(src, false), "你好 世界\n");
    }
}
