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

//! Lossless Maildir filename and `:2,<flags>` token codec.

use serde::{Deserialize, Serialize};

use crate::MaildirError;

/// Active Maildir message subdirectory (`cur` or `new`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum MaildirSubdir {
    /// Messages in `cur/` (standard location once flagged/seen).
    Cur,
    /// Unseen newly delivered messages in `new/`.
    New,
}

impl MaildirSubdir {
    /// Return the directory name (`"cur"` or `"new"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cur => "cur",
            Self::New => "new",
        }
    }

    /// Parse `"cur"` or `"new"` into a [`MaildirSubdir`].
    #[must_use]
    pub fn from_str_subdir(raw: &str) -> Option<Self> {
        match raw {
            "cur" => Some(Self::Cur),
            "new" => Some(Self::New),
            _ => None,
        }
    }
}

/// Standard Maildir `:2,<flags>` flags plus preserved unknown custom
/// flags (e.g. Dovecot/Mutt/Notmuch lowercase keywords).
#[derive(
    Debug,
    Clone,
    Default,
    PartialEq,
    Eq,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
pub struct MaildirFlags {
    /// `D`: draft message.
    pub draft: bool,
    /// `F`: flagged / ticked message.
    pub flagged: bool,
    /// `P`: passed / forwarded message.
    pub passed: bool,
    /// `R`: replied message.
    pub replied: bool,
    /// `S`: seen / read message.
    pub seen: bool,
    /// `T`: trashed message.
    pub trashed: bool,
    /// Deduplicated ASCII-sorted custom flags outside `DFPRST`
    /// (commonly lowercase `a-z`).
    pub extra_flags: String,
}

impl MaildirFlags {
    /// Parse a canonical or unsorted flag string (portion after
    /// `:2,`).
    #[must_use]
    pub fn parse_str(raw: &str) -> Self {
        let mut flags = Self::default();
        let mut extras: Vec<char> = Vec::new();
        for ch in raw.chars() {
            match ch {
                'D' => flags.draft = true,
                'F' => flags.flagged = true,
                'P' => flags.passed = true,
                'R' => flags.replied = true,
                'S' => flags.seen = true,
                'T' => flags.trashed = true,
                other if other.is_ascii_alphanumeric() => {
                    extras.push(other);
                }
                _ => {}
            }
        }
        extras.sort_unstable();
        extras.dedup();
        flags.extra_flags = extras.into_iter().collect();
        flags
    }

    /// Render the Maildir spec ASCII-sorted canonical flags string
    /// (e.g., `"FRS"` or `"DFPRSTa"`).
    #[must_use]
    pub fn canonical_string(&self) -> String {
        let mut chars: Vec<char> =
            Vec::with_capacity(6 + self.extra_flags.len());
        if self.draft {
            chars.push('D');
        }
        if self.flagged {
            chars.push('F');
        }
        if self.passed {
            chars.push('P');
        }
        if self.replied {
            chars.push('R');
        }
        if self.seen {
            chars.push('S');
        }
        if self.trashed {
            chars.push('T');
        }
        for ch in self.extra_flags.chars() {
            if ch.is_ascii_alphanumeric() {
                chars.push(ch);
            }
        }
        chars.sort_unstable();
        chars.dedup();
        chars.into_iter().collect()
    }

    /// Build a same-folder filename preserving `base_prefix` (with
    /// all third-party `,U=`/`,FMD5=` tokens) and unknown custom
    /// flags.
    #[must_use]
    pub fn format_same_folder(&self, base_prefix: &str) -> String {
        format!("{base_prefix}:2,{}", self.canonical_string())
    }
}

/// Decomposed Maildir filename components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedFilename {
    /// Complete prefix preceding `:2,` (or full filename if no `:2,`
    /// info suffix is present), preserving `,U=`/`,FMD5=`/`,S=`.
    pub base_prefix: String,
    /// Numeric IMAP UID parsed from `,U=<digits>` when present.
    pub uid: Option<u64>,
    /// Parsed standard and custom flags from `:2,<flags>`.
    pub flags: MaildirFlags,
}

/// Parse a Maildir entry filename into `base_prefix`, optional
/// `,U=<uid>`, and canonical [`MaildirFlags`].
///
/// # Errors
///
/// Returns [`MaildirError::InvalidFilename`] if `filename` is empty,
/// starts with `.`, contains a path separator, or has control bytes.
pub fn parse_filename(
    filename: &str,
) -> Result<ParsedFilename, MaildirError> {
    if filename.is_empty()
        || filename.starts_with('.')
        || filename.contains('/')
        || filename.contains('\0')
        || filename.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(MaildirError::InvalidFilename(
            filename.to_owned(),
        ));
    }

    let (base, flags) = match filename.split_once(":2,") {
        Some((prefix, raw_flags)) => {
            if prefix.is_empty() {
                return Err(MaildirError::InvalidFilename(
                    filename.to_owned(),
                ));
            }
            (prefix, MaildirFlags::parse_str(raw_flags))
        }
        None => (filename, MaildirFlags::default()),
    };

    let uid = extract_uid_token(base);
    Ok(ParsedFilename {
        base_prefix: base.to_owned(),
        uid,
        flags,
    })
}

/// Strip `,U=<digits>` and `,FMD5=<hex>` synchronizer tokens from
/// `base_prefix` so cross-folder copies/moves never collide with
/// `offlineimap` or `mbsync` folder-scoped UID/FMD5 metadata.
#[must_use]
pub fn strip_sync_tokens(base_prefix: &str) -> String {
    let mut parts = base_prefix.split(',');
    let Some(head) = parts.next() else {
        return String::new();
    };
    let mut out = head.to_owned();
    for tok in parts {
        let is_uid = tok.strip_prefix("U=").is_some_and(|v| {
            !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit())
        });
        let is_fmd5 = tok.strip_prefix("FMD5=").is_some_and(|v| {
            !v.is_empty() && v.bytes().all(|b| b.is_ascii_hexdigit())
        });
        if !is_uid && !is_fmd5 {
            out.push(',');
            out.push_str(tok);
        }
    }
    out
}

fn extract_uid_token(base_prefix: &str) -> Option<u64> {
    for tok in base_prefix.split(',').skip(1) {
        if let Some(digits) = tok.strip_prefix("U=")
            && !digits.is_empty()
            && digits.bytes().all(|b| b.is_ascii_digit())
            && let Ok(val) = digits.parse::<u64>()
        {
            return Some(val);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_roundtrips_offlineimap_mbsync_tokens_and_flags()
    -> Result<(), MaildirError> {
        let name = concat!(
            "1700000123.M987P42Q1.host,",
            "U=1542,FMD5=7e33429f656f1e6e9d79d29c3f82c57e,",
            "S=4096:2,zSFaR"
        );
        let parsed = parse_filename(name)?;
        assert_eq!(parsed.uid, Some(1542));
        assert!(parsed.flags.seen);
        assert!(parsed.flags.flagged);
        assert!(parsed.flags.replied);
        assert!(!parsed.flags.passed);
        assert!(!parsed.flags.trashed);
        assert_eq!(parsed.flags.extra_flags, "az");
        assert_eq!(parsed.flags.canonical_string(), "FRSaz");
        assert_eq!(
            parsed.flags.format_same_folder(&parsed.base_prefix),
            concat!(
                "1700000123.M987P42Q1.host,",
                "U=1542,FMD5=7e33429f656f1e6e9d79d29c3f82c57e,",
                "S=4096:2,FRSaz"
            )
        );
        assert_eq!(
            strip_sync_tokens(&parsed.base_prefix),
            "1700000123.M987P42Q1.host,S=4096"
        );
        Ok(())
    }

    #[test]
    fn parses_unflagged_new_message_and_rejects_bad_names()
    -> Result<(), MaildirError> {
        let parsed = parse_filename("1700000001.M1P1.box")?;
        assert_eq!(parsed.base_prefix, "1700000001.M1P1.box");
        assert_eq!(parsed.uid, None);
        assert_eq!(parsed.flags.canonical_string(), "");

        assert!(parse_filename("").is_err());
        assert!(parse_filename(".hidden").is_err());
        assert!(parse_filename("a/b").is_err());
        assert!(parse_filename(":2,S").is_err());
        Ok(())
    }
}
