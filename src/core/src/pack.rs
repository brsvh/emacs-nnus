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

//! Layer-0 packfile startup-repair contract (zero I/O).
//!
//! Defining [`PackRepairer`] in `nnus-core` lets `nnus-store` run
//! open-pack crash recovery without depending on `nnus-pack`, while
//! `nnus-pack` supplies the concrete `.nnpk` repair implementation.

use std::fmt;
use std::path::Path;

/// Input metadata describing one `state = open` packfile to inspect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenPackRepairRequest<'a> {
    /// On-disk path of the open `.nnpk` packfile.
    pub path: &'a Path,
    /// Registered `zdict.id` (`0` when no dictionary is used).
    pub dict_id: u32,
    /// Registered `zdict.scope` label.
    pub dict_scope: &'a str,
    /// Registered `zdict.path` on disk.
    pub dict_path: &'a Path,
}

/// Outcome returned by [`PackRepairer::repair_open_pack`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OpenPackRepairOutcome {
    /// Whether the packfile is valid after optional truncation.
    pub ok: bool,
    /// Count of valid records verified in the packfile.
    pub valid_records: u64,
    /// Whether the packfile header has the sealed flag set.
    pub sealed: bool,
    /// Whether trailing torn bytes were truncated in place.
    pub repaired: bool,
    /// Byte offset of the first corrupt record when `ok == false`.
    pub first_corrupt_offset: Option<u64>,
}

/// Abstract open-pack crash recovery hook injected into `nnus-store`.
pub trait PackRepairer: fmt::Debug + Send + Sync {
    /// Inspect and optionally repair trailing torn bytes on an open
    /// packfile described by `req`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable diagnostic string when loading the
    /// dictionary or verifying the packfile header fails.
    fn repair_open_pack(
        &self,
        req: &OpenPackRepairRequest<'_>,
    ) -> Result<OpenPackRepairOutcome, String>;
}
