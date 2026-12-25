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

//! Error types for `nnus-mime`.

use thiserror::Error;

/// Errors returned by MIME decoding or sanitization helpers.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum MimeError {
    /// Failed to convert sanitized HTML into plain text.
    #[error("html rendering failed: {0}")]
    HtmlRender(String),
}
