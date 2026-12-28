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

//! RFC 3501 / RFC 9051 IMAP wire codecs, Modified UTF-7, S-expression
//! response tokenization, and structured response parsers.

pub(crate) mod base64;
pub(crate) mod parse;
pub(crate) mod sexp;
pub(crate) mod utf7;

pub use parse::parse_imap_internaldate;
pub use utf7::{decode_modified_utf7, encode_modified_utf7};
