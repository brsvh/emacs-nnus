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

//! Core domain types, errors, and pure XDG path resolution (L0).

pub mod error;
pub mod ids;
pub mod xdg;

pub use error::CoreError;
pub use ids::{AccountId, Aid, Epoch, FolderId, PackId, PackLoc};
pub use xdg::{RuntimePaths, XdgPaths};

/// Package name.
pub const PACKAGE_NAME: &str = "nnus";

/// Package version.
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Soft byte threshold above which payloads use `stage/` when
/// available.
pub const STAGE_BYPASS_THRESHOLD: usize = 32 * 1024;

/// Hard wire limit for IPC JSON headers (4 MiB).
pub const WIRE_MAX_JSON_BYTES: usize = 4 * 1024 * 1024;

/// Hard wire limit for IPC binary payloads (64 MiB).
pub const WIRE_MAX_BLOB_BYTES: usize = 64 * 1024 * 1024;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_metadata_is_non_empty() {
        assert_eq!(PACKAGE_NAME, "nnus");
        assert!(!PACKAGE_VERSION.is_empty());
    }
}
