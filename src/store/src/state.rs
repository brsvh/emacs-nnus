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

//! Named article residency states (`article.state`), extended flag
//! bitmasks (`article.xflags`), group kinds (`group_info.kind`),
//! draft flags (`draft.flags`), pack lifecycle states, group levels,
//! and INN `active_status` posting policy helpers.

use serde::{Deserialize, Serialize};

/// Cross-group read-mark propagation rule for a server backend.
///
/// NNTP servers share articles across crossposted newsgroups via
/// `Xref`, so marking an article read/unread propagates across
/// sibling groups on the same server.  IMAP, Feed, and local servers
/// keep read marks strictly group-local.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MarksPropagation {
    /// Propagate read/unread transitions to sibling groups sharing an
    /// `aid` on the same server.
    CrosspostByMid,
    /// Keep read/unread marks strictly scoped to the target group.
    GroupLocal,
}

impl MarksPropagation {
    /// Resolve the propagation policy for a `server.kind` string.
    #[must_use]
    pub fn for_server_kind(kind: &str) -> Self {
        if kind.eq_ignore_ascii_case("nntp") {
            Self::CrosspostByMid
        } else {
            Self::GroupLocal
        }
    }

    /// Return `true` when read/unread marks propagate across sibling
    /// groups on the same server.
    #[must_use]
    pub const fn propagates_read_across_groups(self) -> bool {
        matches!(self, Self::CrosspostByMid)
    }
}

/// Category of a group stored in `group_info.kind`.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[repr(i64)]
pub enum GroupKind {
    /// NNTP newsgroup (`0`).
    Newsgroup = 0,
    /// IMAP mailbox (`1`).
    Mailbox = 1,
    /// RSS / Atom / JSON Feed (`2`).
    Feed = 2,
    /// Saved or virtual search group (`3`).
    Search = 3,
    /// Outgoing send queue (`4`).
    Queue = 4,
    /// Compose drafts group (`5`).
    Drafts = 5,
    /// Local `Gcc` sent-article archive group (`6`).
    Archive = 6,
}

impl GroupKind {
    /// Return the integer representation stored in SQLite.
    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self as i64
    }

    /// Decode an integer stored in `group_info.kind`.
    #[must_use]
    pub const fn from_i64(raw: i64) -> Option<Self> {
        match raw {
            0 => Some(Self::Newsgroup),
            1 => Some(Self::Mailbox),
            2 => Some(Self::Feed),
            3 => Some(Self::Search),
            4 => Some(Self::Queue),
            5 => Some(Self::Drafts),
            6 => Some(Self::Archive),
            _ => None,
        }
    }
}

/// `draft.flags` bit 0: draft is marked unsendable (skipped by
/// batch queue sending).
pub const DRAFT_FLAG_UNSENDABLE: i64 = 1 << 0;

/// Storage residency state of a row in `article` (`article.state`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord,
)]
#[repr(i64)]
pub enum ArticleState {
    /// Sparse placeholder created from `References` (`0`).
    Sparse = 0,
    /// Overview / header metadata present without local body (`1`).
    Overview = 1,
    /// Body stored in disposable `Pool::Cache` (`2`).
    Fetched = 2,
    /// Body stored in permanent `Pool::Persistent` (`3`).
    Persistent = 3,
}

impl ArticleState {
    /// Return the integer representation stored in SQLite.
    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self as i64
    }

    /// Decode an integer stored in `article.state`.
    #[must_use]
    pub const fn from_i64(raw: i64) -> Option<Self> {
        match raw {
            0 => Some(Self::Sparse),
            1 => Some(Self::Overview),
            2 => Some(Self::Fetched),
            3 => Some(Self::Persistent),
            _ => None,
        }
    }
}

/// `article.xflags` bit 0: server returned NNTP `430` (absent).
pub const XFLAG_REMOTE_ABSENT: i64 = 1 << 0;

/// `article.xflags` bit 1: article fell below `active_low`.
pub const XFLAG_SERVER_GONE: i64 = 1 << 1;

/// `article.xflags` bit 2: header metadata expired/forgotten.
pub const XFLAG_FORGOTTEN: i64 = 1 << 2;

/// `article.xflags` bit 3: article has `article_rev` revisions.
pub const XFLAG_HAS_REVISIONS: i64 = 1 << 3;

/// `pack.state` open/appendable packfile (`0`).
pub const PACK_STATE_OPEN: i64 = 0;

/// `pack.state` sealed read-only packfile (`1`).
pub const PACK_STATE_SEALED: i64 = 1;

/// `pack.state` packfile undergoing compaction (`2`).
pub const PACK_STATE_COMPACTING: i64 = 2;

/// `pack.state` dead/unreferenced packfile (`3`).
pub const PACK_STATE_DEAD: i64 = 3;

/// `server.state` code: server healthy / available (`0`).
pub const SERVER_STATE_OK: i64 = 0;

/// `server.state` code: server requires authentication (`1`).
pub const SERVER_STATE_AUTH_NEEDED: i64 = 1;

/// `server.state` code: server denied or disabled (`2`).
pub const SERVER_STATE_DISABLED: i64 = 2;

/// `server.state` code: last server operation failed (`3`).
pub const SERVER_STATE_ERROR: i64 = 3;

/// `server.state` code: server explicitly set offline (`4`).
pub const SERVER_STATE_OFFLINE: i64 = 4;

/// Minimum valid Gnus-aligned group subscription level (`1`).
pub const LEVEL_MIN: i64 = 1;

/// Default level for explicitly subscribed groups (`3`).
pub const LEVEL_DEFAULT_SUBSCRIBED: i64 = 3;

/// Highest subscribed group level (`5`; levels `1..=5` subscribed).
pub const LEVEL_SUBSCRIBED_MAX: i64 = 5;

/// Default level for unsubscribed groups (`6`; `6..=7` unsubscribed).
pub const LEVEL_DEFAULT_UNSUBSCRIBED: i64 = 6;

/// Highest unsubscribed group level (`7`).
pub const LEVEL_UNSUBSCRIBED_MAX: i64 = 7;

/// Zombie group level (`8`; newly discovered remote groups).
pub const LEVEL_ZOMBIE: i64 = 8;

/// Killed group level (`9`).
pub const LEVEL_KILLED: i64 = 9;

/// Return whether `level` represents a subscribed group (`1..=5`).
#[must_use]
pub const fn is_group_subscribed(level: i64) -> bool {
    level >= LEVEL_MIN && level <= LEVEL_SUBSCRIBED_MAX
}

/// Validate that `level` is within the Gnus range `1..=9`.
///
/// # Errors
///
/// Returns [`crate::StoreError::InvalidInput`] if outside `1..=9`.
pub fn validate_group_level(
    level: i64,
) -> Result<i64, crate::StoreError> {
    if (LEVEL_MIN..=LEVEL_KILLED).contains(&level) {
        Ok(level)
    } else {
        Err(crate::StoreError::InvalidInput(format!(
            "group level {level} outside valid range 1..=9"
        )))
    }
}

/// Posting permission derived from INN `LIST ACTIVE` status flag
/// (`y`, `m`, `n`, `x`, `j`, or `=target.group`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "policy", content = "target", rename_all = "lowercase")]
pub enum PostingPolicy {
    /// Open posting allowed (`y`).
    Allowed,
    /// Moderated newsgroup (`m`; submission goes to moderator).
    Moderated,
    /// Direct posting prohibited (`n`, `x`, or `j`).
    Prohibited,
    /// Group is an alias to another newsgroup (`=target.group`).
    Alias(String),
    /// Unknown or non-NNTP group without active status metadata.
    Unknown,
}

impl PostingPolicy {
    /// Return whether a client may compose/submit a post directly
    /// (open `y` or moderated `m`).
    #[must_use]
    pub const fn can_post(&self) -> bool {
        matches!(self, Self::Allowed | Self::Moderated)
    }
}

/// Supported sorting keys for flat-mode group ordering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GroupSortKey {
    /// Sort alphabetically by full group name (case-insensitive).
    Alphabet,
    /// Sort alphabetically by unprefixed real group name.
    RealName,
    /// Sort by unread article count (descending by default).
    Unread,
    /// Sort by subscription level (ascending).
    Level,
    /// Sort alphabetically by owning server/backend name.
    Method,
    /// Sort by rank (level ascending, then name ascending).
    Rank,
}

/// Interpret an INN `LIST ACTIVE` 4th-column `active_status` string.
#[must_use]
pub fn posting_allowed(active_status: Option<&str>) -> PostingPolicy {
    match active_status.map(str::trim) {
        Some("y") => PostingPolicy::Allowed,
        Some("m") => PostingPolicy::Moderated,
        Some("n" | "x" | "j") => PostingPolicy::Prohibited,
        Some(raw) => {
            if let Some(target) = raw.strip_prefix('=')
                && !target.is_empty()
            {
                PostingPolicy::Alias(target.to_owned())
            } else {
                PostingPolicy::Unknown
            }
        }
        None => PostingPolicy::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posting_allowed_covers_all_six_inn_active_status_flags() {
        assert_eq!(
            posting_allowed(Some("y")),
            PostingPolicy::Allowed
        );
        assert!(posting_allowed(Some("y")).can_post());

        assert_eq!(
            posting_allowed(Some("m")),
            PostingPolicy::Moderated
        );
        assert!(posting_allowed(Some("m")).can_post());

        for flag in ["n", "x", "j"] {
            let p = posting_allowed(Some(flag));
            assert_eq!(p, PostingPolicy::Prohibited, "flag={flag}");
            assert!(!p.can_post(), "flag={flag}");
        }

        let alias = posting_allowed(Some("=comp.lang.rust"));
        assert_eq!(
            alias,
            PostingPolicy::Alias("comp.lang.rust".to_owned())
        );
        assert!(!alias.can_post());

        assert_eq!(
            posting_allowed(Some("=")),
            PostingPolicy::Unknown
        );
        assert_eq!(posting_allowed(None), PostingPolicy::Unknown);
        assert_eq!(
            posting_allowed(Some("z")),
            PostingPolicy::Unknown
        );
    }

    #[test]
    fn group_kind_roundtrips_all_seven_variants() {
        for raw in 0..=6 {
            let kind = GroupKind::from_i64(raw);
            assert!(kind.is_some());
            assert_eq!(kind.map(GroupKind::as_i64), Some(raw));
        }
        assert_eq!(GroupKind::from_i64(-1), None);
        assert_eq!(GroupKind::from_i64(7), None);
        assert_eq!(DRAFT_FLAG_UNSENDABLE, 1);
    }
}
