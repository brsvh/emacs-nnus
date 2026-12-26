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
    let lines: Vec<&str> = text.split('\n').collect();
    let mut next_non_empty = vec![lines.len(); lines.len()];
    let mut next_idx = lines.len();
    for i in (0..lines.len()).rev() {
        next_non_empty[i] = next_idx;
        if !lines[i].is_empty() {
            next_idx = i;
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut pending_depth: Option<usize> = None;
    let mut pending = String::new();
    let mut first_line = true;
    let mut pgp_end: Option<&'static str> = None;
    let mut in_diff = false;

    fn push_verbatim(
        out: &mut String,
        first_line: &mut bool,
        line: &str,
    ) {
        if !*first_line {
            out.push('\n');
        }
        *first_line = false;
        out.push_str(line);
    }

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

    for (idx, &raw_line) in lines.iter().enumerate() {
        // Keep inline OpenPGP armor blocks verbatim so signature
        // whitespace and line breaks are never altered.
        if let Some(end_marker) = pgp_end {
            push_verbatim(&mut out, &mut first_line, raw_line);
            if raw_line.trim_end() == end_marker {
                pgp_end = None;
            }
            continue;
        }
        if let Some(end_marker) = pgp_armor_end(raw_line.trim_end()) {
            flush(
                &mut out,
                &mut pending_depth,
                &mut pending,
                &mut first_line,
            );
            in_diff = false;
            push_verbatim(&mut out, &mut first_line, raw_line);
            pgp_end = Some(end_marker);
            continue;
        }

        // Keep inline unified/git diff patches verbatim (no
        // space-unstuffing of context lines or soft-break joining).
        if in_diff {
            let is_sig = raw_line == "-- "
                || (raw_line == "--" && idx + 1 < lines.len());
            if !is_sig
                && is_diff_continuation(&lines, idx, &next_non_empty)
            {
                push_verbatim(&mut out, &mut first_line, raw_line);
                continue;
            }
            in_diff = false;
        }
        if is_diff_start(&lines, idx) {
            flush(
                &mut out,
                &mut pending_depth,
                &mut pending,
                &mut first_line,
            );
            push_verbatim(&mut out, &mut first_line, raw_line);
            in_diff = true;
            continue;
        }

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

fn pgp_armor_end(trimmed_end: &str) -> Option<&'static str> {
    match trimmed_end {
        "-----BEGIN PGP SIGNED MESSAGE-----" => {
            Some("-----END PGP SIGNATURE-----")
        }
        "-----BEGIN PGP MESSAGE-----" => {
            Some("-----END PGP MESSAGE-----")
        }
        _ => None,
    }
}

fn is_diff_start(lines: &[&str], idx: usize) -> bool {
    let line = lines[idx];
    if line.starts_with("diff --git ") {
        return true;
    }
    if line.starts_with("--- ")
        && idx + 1 < lines.len()
        && lines[idx + 1].starts_with("+++ ")
    {
        return true;
    }
    line.starts_with("@@ -") && line.contains(" @@")
}

fn is_diff_continuation(
    lines: &[&str],
    idx: usize,
    next_non_empty: &[usize],
) -> bool {
    let line = lines[idx];
    if line.is_empty() {
        // Stay in diff across a blank line only if the next
        // non-empty line is unmistakably another diff header or
        // hunk line (not space-stuffed flowed prose).
        let next_idx = next_non_empty[idx];
        if next_idx >= lines.len() {
            return false;
        }
        let next = lines[next_idx];
        if next == "-- "
            || (next == "--" && next_idx + 1 < lines.len())
            || pgp_armor_end(next.trim_end()).is_some()
        {
            return false;
        }
        return is_diff_start(lines, next_idx)
            || next.starts_with("index ")
            || next.starts_with("diff ")
            || next.starts_with("new file ")
            || next.starts_with("deleted file ")
            || next.starts_with("old mode ")
            || next.starts_with("new mode ")
            || next.starts_with("similarity ")
            || next.starts_with("rename ")
            || next.starts_with("Binary files ");
    }
    line.starts_with(' ')
        || line.starts_with('+')
        || line.starts_with('-')
        || line.starts_with('@')
        || line.starts_with('\\')
        || line.starts_with("diff ")
        || line.starts_with("index ")
        || line.starts_with("new file ")
        || line.starts_with("deleted file ")
        || line.starts_with("old mode ")
        || line.starts_with("new mode ")
        || line.starts_with("similarity ")
        || line.starts_with("rename ")
        || line.starts_with("Binary files ")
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

    #[test]
    fn preserves_inline_patch_and_inline_pgp_verbatim() {
        let src = concat!(
            "Intro flowed \n",
            "line.\n",
            "diff --git a/foo.c b/foo.c\n",
            "--- a/foo.c\n",
            "+++ b/foo.c\n",
            "@@ -1,2 +1,2 @@\n",
            " context trailing \n",
            "-old line \n",
            "+new line \n",
            "\n",
            "-----BEGIN PGP SIGNED MESSAGE-----\n",
            "Hash: SHA256\n",
            "\n",
            " signed line with trailing space \n",
            "next line\n",
            "-----BEGIN PGP SIGNATURE-----\n",
            "iQIzBAEBCAAd\n",
            "-----END PGP SIGNATURE-----\n"
        );
        let out = unflow_rfc3676(src, true);
        assert!(out.starts_with("Intro flowedline.\n"));
        assert!(out.contains(
            " context trailing \n-old line \n+new line \n"
        ));
        assert!(out.contains(
            " signed line with trailing space \nnext line\n"
        ));

        // Space-stuffed prose after a blank line following a diff
        // must still be unflowed normally.
        let diff_then_prose = concat!(
            "diff --git a/x.c b/x.c\n",
            "--- a/x.c\n",
            "+++ b/x.c\n",
            "@@ -1 +1 @@\n",
            "-a\n",
            "+b\n",
            "\n",
            " From space-stuffed \n",
            "continuation.\n"
        );
        let out2 = unflow_rfc3676(diff_then_prose, false);
        assert!(
            out2.ends_with("\nFrom space-stuffed continuation.\n"),
            "post-diff space-stuffed prose was not unflowed: {out2:?}"
        );

        // Linear-time guard: 50,000 blank lines inside a diff must
        // finish in milliseconds (no quadratic scan).
        let mut many_blanks = String::from("diff --git a/x b/x\n");
        many_blanks.push_str(&"\n".repeat(50_000));
        many_blanks.push_str("diff --git a/y b/y\n");
        let out3 = unflow_rfc3676(&many_blanks, false);
        assert!(out3.ends_with("diff --git a/y b/y\n"));
    }
}
