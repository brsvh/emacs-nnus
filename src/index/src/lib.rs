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

//! Full-text search index powered by Tantivy with CJK bigram and
//! code-identifier tokenization, crash-safe queue replay, and
//! global vs. group-scoped mark evaluation.

mod error;
mod query;
mod schema;
mod tokenizer;
mod worker;

pub use error::IndexError;
pub use query::{
    ParsedQuery, SearchMode, SearchOutcome, SearchRequest,
    SearchScope, parse_search_query,
};
pub use schema::{
    IndexSchema, MCLASS_UNKNOWN, TIER_BODY, TIER_HEADER,
};
pub use tokenizer::{
    NnusTextTokenizer, TOKENIZER_ADDR, TOKENIZER_IDENT,
    TOKENIZER_TEXT, extract_identifiers, extract_searchable_body,
    register_tokenizers,
};
pub use worker::{
    IndexStatus, RebuildIndexReport, SearchIndex, SyncIndexReport,
};
