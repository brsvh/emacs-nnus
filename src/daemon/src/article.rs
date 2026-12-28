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

//! Article retrieval, MIME decoding, washing, and part delivery RPC
//! handlers for `nnusd`.

mod fetch;
mod get;
mod part;
mod raw;
mod transfer;

pub(crate) use fetch::load_cached_raw_bytes;
pub(crate) use get::handle_article_get;
pub(crate) use part::handle_article_part;
pub(crate) use raw::handle_article_raw;
pub(crate) use transfer::{
    handle_article_copy, handle_article_delete, handle_article_move,
};
