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

use super::*;
use crate::IndexError;

#[test]
fn parse_prefixes_aliases_phrases_and_negation()
-> Result<(), IndexError> {
    let parsed = parse_search_query(concat!(
        "from:alice@gnu.org s:\"garbage collection\" ",
        "-is:read has:patch date:2026-01..2026-06 ",
        "ident:json_parse_buffer"
    ))?;
    assert!(parsed.needs_body);
    assert_eq!(parsed.branches.len(), 1);
    assert_eq!(parsed.branches[0].len(), 6);
    Ok(())
}

#[test]
fn parse_or_branches_and_gnus_aliases() -> Result<(), IndexError> {
    let parsed = parse_search_query(concat!(
        "author:bob mark:unread OR ",
        "recipient:carol since:2026-01-01"
    ))?;
    assert_eq!(parsed.branches.len(), 2);
    assert_eq!(parsed.branches[0].len(), 2);
    assert_eq!(parsed.branches[1].len(), 2);
    Ok(())
}

#[test]
fn rejects_invalid_classifiers_and_unterminated_quotes() {
    assert!(parse_search_query("has:bogus").is_err());
    assert!(parse_search_query("is:nonsense").is_err());
    assert!(parse_search_query("\"unterminated").is_err());
    assert!(parse_search_query("date:..").is_err());
}
