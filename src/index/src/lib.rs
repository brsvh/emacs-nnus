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

//! Tantivy two-tier full-text search index and structured query
//! engine (L2).
//!
//! `nnus-index` maintains a local Tantivy index under
//! `$XDG_CACHE_HOME/nnus/index/` partitioned into two tiers:
//! [`TIER_HEADER`] (all overview-synced articles) and [`TIER_BODY`]
//! (fetched articles with quote/signature stripping via
//! [`extract_searchable_body`]).  Text fields use the custom
//! [`NnusTextTokenizer`] (Unicode word + CJK bigram tokenization)
//! paired with [`extract_identifiers`] for code symbols.
//!
//! # Crash Safety and Mark Intersection
//!
//! - [`SearchIndex`] consumes `index_queue` monotonically and stores
//!   the high-water sequence number inside Tantivy's
//!   `PreparedCommit::set_payload` so crash recovery replays pending
//!   entries idempotently without losing or duplicating documents.
//! - Read/ticked/dormant/persistent `is:` predicates intersect
//!   against fast-field `aid` bitmaps via [`AidFilter`] without
//!   storing mutable mark state inside Tantivy segments.
//!
//! # Examples
//!
//! ```
//! use nnus_index::parse_search_query;
//!
//! let q = parse_search_query("from:alice is:unread rust")?;
//! assert!(!q.is_empty());
//! assert!(!q.needs_body);
//! # Ok::<(), nnus_index::IndexError>(())
//! ```

mod error;
mod query;
mod schema;
mod tokenizer;
mod worker;

pub use error::IndexError;
pub use query::{
    AidFilter, ParsedQuery, SearchMode, SearchOutcome, SearchRequest,
    SearchScope, parse_search_query,
};
pub use schema::{
    IndexSchema, MCLASS_UNKNOWN, TIER_BODY, TIER_HEADER,
};
pub use tokenizer::{
    NnusTextTokenizer, extract_identifiers, extract_searchable_body,
};
pub use worker::{
    IndexStatus, PackBodyReader, RawBodyReader, RebuildIndexReport,
    SearchIndex, SyncIndexReport,
};
