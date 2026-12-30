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

//! Structured search query types, AST, and submodule facade.

mod collectors;
mod eval;
mod parser;

#[cfg(test)]
mod tests;

use std::collections::HashMap;

use nnus_core::{GroupId, ServerId};
use roaring::RoaringBitmap;

pub(crate) use eval::execute_search;
pub use parser::parse_search_query;

/// Search scope restricting matching articles.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SearchScope {
    /// Global search across all indexed articles.
    #[default]
    All,
    /// Search restricted to explicit active groups.
    Groups(Vec<GroupId>),
    /// Search restricted to all groups owned by one server.
    Server(ServerId),
}

/// Evaluation field mode for unprefixed terms.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SearchMode {
    /// Unprefixed terms match subject, from, to, body, or ident.
    #[default]
    General,
    /// Unprefixed terms match body or ident only (`/ b`).
    BodyOnly,
    /// Unprefixed terms match subject, from, or to only (`/ h`).
    HeadersOnly,
}

/// Opaque candidate `aid` filter set used to restrict search
/// evaluation to an open view without exposing bitmap crate types to
/// higher-layer callers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AidFilter(RoaringBitmap);

impl AidFilter {
    /// Construct an empty candidate filter.
    #[must_use]
    pub fn new() -> Self {
        Self(RoaringBitmap::new())
    }

    /// Insert one article ID into the candidate set.
    pub fn insert(&mut self, aid: u32) -> bool {
        self.0.insert(aid)
    }

    /// Return `true` when `aid` is in the candidate set.
    #[must_use]
    pub fn contains(&self, aid: u32) -> bool {
        self.0.contains(aid)
    }

    /// Return the number of candidate article IDs in the set.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.0.len()
    }

    /// Return `true` when the candidate set contains no article IDs.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub(crate) const fn as_bitmap(&self) -> &RoaringBitmap {
        &self.0
    }
}

impl FromIterator<u32> for AidFilter {
    fn from_iter<T: IntoIterator<Item = u32>>(iter: T) -> Self {
        Self(RoaringBitmap::from_iter(iter))
    }
}

/// Request passed to [`crate::SearchIndex::search`].
#[derive(Debug, Clone)]
pub struct SearchRequest {
    /// Raw user search query string.
    pub query: String,
    /// Target search scope.
    pub scope: SearchScope,
    /// Field evaluation mode (`General`, `BodyOnly`, `HeadersOnly`).
    pub mode: SearchMode,
    /// Maximum returned article IDs (sorted newest-first).
    pub limit: usize,
    /// Optional explicit set of candidate `aid`s (for `within_view`
    /// limit evaluation).
    pub within_aids: Option<AidFilter>,
    /// When `true` and the query includes at least one positive text
    /// clause, compute normalized `1..=100` BM25 scores per match.
    pub compute_scores: bool,
}

impl SearchRequest {
    /// Create a general global search request with default cap
    /// (`10_000`).
    #[must_use]
    pub fn global(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            scope: SearchScope::All,
            mode: SearchMode::General,
            limit: 10_000,
            within_aids: None,
            compute_scores: false,
        }
    }
}

/// Result returned by [`crate::SearchIndex::search`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchOutcome {
    /// Matched `aid`s ordered by `(date DESC, aid DESC)` up to
    /// `limit`.
    pub aids: Vec<u32>,
    /// Total matched articles before `limit` truncation.
    pub total_matches: usize,
    /// True when results were capped by `limit`.
    pub truncated: bool,
    /// True when some candidate articles lacked indexed content
    /// (body-tier missing or index rebuilding).
    pub partial: bool,
    /// Number of candidate articles lacking the required index tier.
    pub unindexed: usize,
    /// Normalized `1..=100` BM25 relevance scores per matched `aid`
    /// (empty when `compute_scores` is false or query has no
    /// positive text clause).
    pub scores: HashMap<u32, u8>,
    /// True when execution fell back to SQLite `LIKE` header search
    /// while a full Tantivy rebuild was pending or running.
    pub used_like_fallback: bool,
}

/// One parsed user mark filter (`is:*` / `mark:*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MarkFilterKind {
    /// Unread articles (`is:unread`).
    Unread,
    /// Read articles (`is:read`).
    Read,
    /// Ticked/starred articles (`is:ticked`).
    Ticked,
    /// Dormant articles (`is:dormant`).
    Dormant,
    /// Persistent articles (`is:persistent`).
    Persistent,
    /// Expirable articles (`is:expirable`).
    Expirable,
    /// Replied articles (`is:replied`).
    Replied,
    /// Forwarded articles (`is:forwarded`).
    Forwarded,
    /// Saved articles (`is:saved`).
    Saved,
    /// Unseen articles (`is:unseen`).
    Unseen,
    /// Seen articles (`is:seen`).
    Seen,
    /// Downloadable articles (`is:downloadable`).
    Downloadable,
    /// Killed articles (`is:killed`).
    Killed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TextFieldTarget {
    Any,
    Subject,
    From,
    To,
    Body,
    Ident,
    Headers,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Atom {
    Text {
        target: TextFieldTarget,
        value: String,
        phrase: bool,
    },
    Group(String),
    Mid(String),
    DateRange {
        lo: Option<i64>,
        hi: Option<i64>,
    },
    HasClass(u64),
    Mark(MarkFilterKind),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Clause {
    pub(super) negated: bool,
    pub(super) atom: Atom,
}

/// Parsed search query representation (disjunction of conjunctions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedQuery {
    branches: Vec<Vec<Clause>>,
    /// True when any clause explicitly searches `body:` or `ident:`.
    pub needs_body: bool,
    /// Plain text terms usable for SQLite `LIKE` fallback.
    pub fallback_terms: Vec<String>,
}

impl ParsedQuery {
    /// Return whether the query contained zero active clauses.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.branches.iter().all(Vec::is_empty)
    }
}
