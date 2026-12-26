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
//! bitmasks (`article.xflags`), and pack lifecycle state constants.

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
