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

//! Strongly typed domain identifiers and `.nnpk` location codecs.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::CoreError;

/// Global article identifier (`message.aid`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
)]
#[serde(transparent)]
pub struct Aid(i64);

impl Aid {
    /// Construct an [`Aid`] from a raw signed 64-bit integer.
    #[must_use]
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    /// Return the raw signed 64-bit integer value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl fmt::Display for Aid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Account identifier (`account.id`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
)]
#[serde(transparent)]
pub struct AccountId(i64);

impl AccountId {
    /// Construct an [`AccountId`] from a raw signed 64-bit integer.
    #[must_use]
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    /// Return the raw signed 64-bit integer value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Folder identifier (`folder.id`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
)]
#[serde(transparent)]
pub struct FolderId(i64);

impl FolderId {
    /// Construct a [`FolderId`] from a raw signed 64-bit integer.
    #[must_use]
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    /// Return the raw signed 64-bit integer value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl fmt::Display for FolderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Folder numbering generation (`folder.epoch` / IMAP `UIDVALIDITY`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
)]
#[serde(transparent)]
pub struct Epoch(i64);

impl Epoch {
    /// Construct an [`Epoch`] from a raw signed 64-bit integer.
    #[must_use]
    pub const fn new(raw: i64) -> Self {
        Self(raw)
    }

    /// Return the raw signed 64-bit integer value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

impl fmt::Display for Epoch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Positive `.nnpk` packfile identifier (`1 ..= 2^31 - 1`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
)]
#[serde(transparent)]
pub struct PackId(u32);

impl<'de> Deserialize<'de> for PackId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = u32::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

impl PackId {
    /// Largest valid pack identifier so `pack_id << 32` stays
    /// positive in SQLite signed 64-bit integers.
    pub const MAX: u32 = i32::MAX as u32;

    /// Construct a validated [`PackId`].
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidPackId`] if `raw == 0` or
    /// `raw > PackId::MAX`.
    pub const fn new(raw: u32) -> Result<Self, CoreError> {
        if raw == 0 || raw > Self::MAX {
            return Err(CoreError::InvalidPackId(raw));
        }
        Ok(Self(raw))
    }

    /// Return the underlying unsigned 32-bit identifier.
    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for PackId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Packed 64-bit `.nnpk` record pointer (`pack_id << 32 | off >> 3`).
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
)]
#[serde(transparent)]
pub struct PackLoc(i64);

impl<'de> Deserialize<'de> for PackLoc {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = i64::deserialize(deserializer)?;
        Self::from_raw(raw).map_err(serde::de::Error::custom)
    }
}

impl PackLoc {
    /// Required byte alignment of every `.nnpk` record offset.
    pub const ALIGNMENT: u64 = 8;

    /// Maximum addressable 8-byte-aligned byte offset (`32 GiB - 8`).
    pub const MAX_OFFSET: u64 = (u32::MAX as u64) << 3;

    /// Encode a [`PackId`] and an 8-byte-aligned byte `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidPackOffset`] if `offset` is not
    /// 8-byte aligned or exceeds [`Self::MAX_OFFSET`].
    pub const fn new(
        pack_id: PackId,
        offset: u64,
    ) -> Result<Self, CoreError> {
        if !offset.is_multiple_of(Self::ALIGNMENT)
            || offset > Self::MAX_OFFSET
        {
            return Err(CoreError::InvalidPackOffset(offset));
        }
        let shifted = offset >> 3;
        let raw = ((pack_id.get() as i64) << 32) | (shifted as i64);
        Ok(Self(raw))
    }

    /// Decode a raw SQLite signed 64-bit `message.loc` value.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::InvalidPackLoc`] if `raw <= 0` or the
    /// upper 32 bits do not form a valid [`PackId`].
    pub const fn from_raw(raw: i64) -> Result<Self, CoreError> {
        if raw <= 0 {
            return Err(CoreError::InvalidPackLoc(raw));
        }
        let upper = (raw >> 32) as u32;
        if upper == 0 || upper > PackId::MAX {
            return Err(CoreError::InvalidPackLoc(raw));
        }
        Ok(Self(raw))
    }

    /// Return the raw SQLite signed 64-bit value.
    #[must_use]
    pub const fn as_raw(self) -> i64 {
        self.0
    }

    /// Extract the [`PackId`] stored in the upper bits.
    #[must_use]
    pub const fn pack_id(self) -> PackId {
        PackId((self.0 >> 32) as u32)
    }

    /// Extract the 8-byte-aligned byte offset stored in the low bits.
    #[must_use]
    pub const fn offset(self) -> u64 {
        ((self.0 as u64) & (u32::MAX as u64)) << 3
    }
}

impl fmt::Display for PackLoc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.pack_id(), self.offset())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pack_id_rejects_zero_and_overflow() {
        assert_eq!(PackId::new(0), Err(CoreError::InvalidPackId(0)));
        assert_eq!(
            PackId::new(PackId::MAX + 1),
            Err(CoreError::InvalidPackId(PackId::MAX + 1))
        );
        assert!(PackId::new(1).is_ok());
        assert!(PackId::new(PackId::MAX).is_ok());
    }

    #[test]
    fn pack_loc_roundtrips_aligned_offsets() -> Result<(), CoreError>
    {
        let id = PackId::new(42)?;
        let loc = PackLoc::new(id, 64 * 1024)?;
        assert_eq!(loc.pack_id(), id);
        assert_eq!(loc.offset(), 64 * 1024);
        assert_eq!(PackLoc::from_raw(loc.as_raw())?, loc);
        assert!(PackLoc::new(id, 3).is_err());
        assert!(PackLoc::new(id, PackLoc::MAX_OFFSET + 8).is_err());
        assert!(PackLoc::from_raw(0).is_err());
        assert!(PackLoc::from_raw(-1).is_err());
        Ok(())
    }

    #[test]
    fn serde_deserialize_enforces_pack_id_and_loc_invariants()
    -> Result<(), CoreError> {
        use serde::de::IntoDeserializer;
        use serde::de::value::{
            Error as DeError, I64Deserializer, U32Deserializer,
        };

        let de_u32 = |v: u32| -> Result<PackId, DeError> {
            let d: U32Deserializer<DeError> = v.into_deserializer();
            PackId::deserialize(d)
        };
        assert!(de_u32(0).is_err());
        assert!(de_u32(PackId::MAX + 1).is_err());
        assert_eq!(de_u32(7).ok(), Some(PackId::new(7)?));

        let de_i64 = |v: i64| -> Result<PackLoc, DeError> {
            let d: I64Deserializer<DeError> = v.into_deserializer();
            PackLoc::deserialize(d)
        };
        assert!(de_i64(-1).is_err());
        assert!(de_i64(0).is_err());
        assert!(de_i64(42).is_err());
        let valid = PackLoc::new(PackId::new(3)?, 64)?;
        assert_eq!(de_i64(valid.as_raw()).ok(), Some(valid));
        Ok(())
    }
}
