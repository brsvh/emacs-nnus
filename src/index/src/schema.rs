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

//! Tantivy document schema definition for `nnus-index`.

use tantivy::schema::{
    FAST, Field, IndexRecordOption, NumericOptions, Schema,
    TextFieldIndexing, TextOptions,
};

use crate::tokenizer::{
    TOKENIZER_ADDR, TOKENIZER_IDENT, TOKENIZER_TEXT,
};

/// Header-only document tier (`subject`, `from`, `to`, metadata).
pub const TIER_HEADER: u64 = 0;
/// Full document tier including unquoted `body` and `ident`.
pub const TIER_BODY: u64 = 1;
/// Sentinel `mclass` value written when `article.mime_class IS NULL`.
pub const MCLASS_UNKNOWN: u64 = 255;

/// Field handles for the `nnus-index` Tantivy schema.
///
/// All fields are non-stored (`stored = false`) because SQLite and
/// `.nnpk` remain the authoritative metadata and body stores.
/// `date` and `tier` use fast-field columnar storage without an
/// inverted index so range queries and tier checks remain fast while
/// keeping header-tier index size minimal.
#[derive(Debug, Clone)]
pub struct IndexSchema {
    /// Complete Tantivy schema definition.
    pub schema: Schema,
    /// Global article ID (`u64`, `INDEXED | FAST`).
    pub aid: Field,
    /// Active group IDs (`u64` multi-value, `INDEXED`).
    pub group: Field,
    /// Owning server IDs (`u64` multi-value, `INDEXED`).
    pub server: Field,
    /// Article UTC timestamp (`i64`, `FAST`).
    pub date: Field,
    /// Document tier (`u64`, `FAST`: `0` header, `1` body).
    pub tier: Field,
    /// Decoded subject (`nnus_text`, `WithFreqsAndPositions`).
    pub subject: Field,
    /// Decoded author (`nnus_addr`, `Basic`).
    pub from: Field,
    /// Extra `To`/`Cc` recipients (`nnus_addr`, `Basic`).
    pub to: Field,
    /// Unquoted body text (`nnus_text`, `WithFreqsAndPositions`).
    pub body: Field,
    /// Extracted code identifiers (`nnus_ident`, `Basic`).
    pub ident: Field,
    /// Set MIME class bit positions (`u64` multi-value, `INDEXED`),
    /// or [`MCLASS_UNKNOWN`] when unclassified.
    pub mclass: Field,
}

impl IndexSchema {
    /// Construct the canonical `nnus-index` schema.
    #[must_use]
    pub fn build() -> Self {
        let mut sb = Schema::builder();
        let aid_opts =
            NumericOptions::default().set_indexed().set_fast();
        let idx_only = NumericOptions::default().set_indexed();
        let aid = sb.add_u64_field("aid", aid_opts);
        let group = sb.add_u64_field("group", idx_only.clone());
        let server = sb.add_u64_field("server", idx_only.clone());
        let date = sb.add_i64_field("date", FAST);
        let tier = sb.add_u64_field("tier", FAST);

        let text_opts = TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(TOKENIZER_TEXT)
                .set_fieldnorms(false)
                .set_index_option(
                    IndexRecordOption::WithFreqsAndPositions,
                ),
        );
        let addr_opts = TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(TOKENIZER_ADDR)
                .set_fieldnorms(false)
                .set_index_option(IndexRecordOption::Basic),
        );
        let ident_opts = TextOptions::default().set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(TOKENIZER_IDENT)
                .set_fieldnorms(false)
                .set_index_option(IndexRecordOption::Basic),
        );

        let subject = sb.add_text_field("subject", text_opts.clone());
        let from = sb.add_text_field("from", addr_opts.clone());
        let to = sb.add_text_field("to", addr_opts);
        let body = sb.add_text_field("body", text_opts);
        let ident = sb.add_text_field("ident", ident_opts);
        let mclass = sb.add_u64_field("mclass", idx_only);

        let schema = sb.build();
        Self {
            schema,
            aid,
            group,
            server,
            date,
            tier,
            subject,
            from,
            to,
            body,
            ident,
            mclass,
        }
    }

    /// Extract canonical field handles from an already-opened
    /// [`Schema`], returning `None` if any expected field is absent.
    #[must_use]
    pub fn from_existing(schema: Schema) -> Option<Self> {
        let aid = schema.get_field("aid").ok()?;
        let group = schema.get_field("group").ok()?;
        let server = schema.get_field("server").ok()?;
        let date = schema.get_field("date").ok()?;
        let tier = schema.get_field("tier").ok()?;
        let subject = schema.get_field("subject").ok()?;
        let from = schema.get_field("from").ok()?;
        let to = schema.get_field("to").ok()?;
        let body = schema.get_field("body").ok()?;
        let ident = schema.get_field("ident").ok()?;
        let mclass = schema.get_field("mclass").ok()?;
        if schema.fields().count() != 11 {
            return None;
        }
        Some(Self {
            schema,
            aid,
            group,
            server,
            date,
            tier,
            subject,
            from,
            to,
            body,
            ident,
            mclass,
        })
    }
}
