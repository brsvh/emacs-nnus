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

//! Dual-space `RoaringBitmap` types for group `mark`, `sync_range`,
//! and global `aid` state (`global_marks`).

use std::io::Cursor;

use roaring::RoaringBitmap;
use serde::{Deserialize, Serialize};

use crate::StoreError;

/// User-level group-local mark category stored in `mark(grp, kind)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i64)]
pub enum ArticleMark {
    /// Article has been read (`0`).
    Read = 0,
    /// Article is ticked/flagged (`1`).
    Ticked = 1,
    /// Article is dormant (`2`).
    Dormant = 2,
    /// Article is marked expirable (`3`).
    Expirable = 3,
    /// Article was killed (`4`).
    Killed = 4,
    /// User replied to article (`5`).
    Replied = 5,
    /// Article was previously seen in a group session (`6`).
    Seen = 6,
    /// Article was forwarded (`7`).
    Forwarded = 7,
    /// Article or part was saved to disk (`8`).
    Saved = 8,
    /// Article is marked for offline download (`9`).
    Downloadable = 9,
}

impl ArticleMark {
    /// All ten user article mark kinds.
    pub const ALL: [Self; 10] = [
        Self::Read,
        Self::Ticked,
        Self::Dormant,
        Self::Expirable,
        Self::Killed,
        Self::Replied,
        Self::Seen,
        Self::Forwarded,
        Self::Saved,
        Self::Downloadable,
    ];

    /// Convert SQLite integer code to [`ArticleMark`].
    #[must_use]
    pub const fn from_i64(val: i64) -> Option<Self> {
        match val {
            0 => Some(Self::Read),
            1 => Some(Self::Ticked),
            2 => Some(Self::Dormant),
            3 => Some(Self::Expirable),
            4 => Some(Self::Killed),
            5 => Some(Self::Replied),
            6 => Some(Self::Seen),
            7 => Some(Self::Forwarded),
            8 => Some(Self::Saved),
            9 => Some(Self::Downloadable),
            _ => None,
        }
    }
}

/// Internal protocol synchronization range stored in
/// `sync_range(grp, kind)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(i64)]
pub enum SyncRange {
    /// Overview header range already synchronized (`0`).
    OvSynced = 0,
    /// Article number fell below remote low watermark (`1`).
    ServerGone = 1,
}

impl SyncRange {
    /// All internal synchronization range kinds.
    pub const ALL: [Self; 2] = [Self::OvSynced, Self::ServerGone];

    /// Convert SQLite integer code to [`SyncRange`].
    #[must_use]
    pub const fn from_i64(val: i64) -> Option<Self> {
        match val {
            0 => Some(Self::OvSynced),
            1 => Some(Self::ServerGone),
            _ => None,
        }
    }
}

/// Global `aid`-space aggregated bitmap category (`global_marks`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum GlobalMarkKind {
    /// Every active-epoch group_article of `aid` is read (`0`).
    ReadAll = 0,
    /// At least one active-epoch group_article is ticked (`1`).
    TickedAny = 1,
    /// At least one active-epoch group_article is dormant (`2`).
    DormantAny = 2,
    /// `article.state == ArticleState::Persistent` (`3`).
    Persistent = 3,
}

impl GlobalMarkKind {
    /// All four global mark kinds in numeric order.
    pub const ALL: [Self; 4] = [
        Self::ReadAll,
        Self::TickedAny,
        Self::DormantAny,
        Self::Persistent,
    ];

    /// Return the SQLite integer key for `global_marks.kind`.
    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self as i64
    }

    /// Decode a SQLite integer key into [`GlobalMarkKind`].
    #[must_use]
    pub const fn from_i64(val: i64) -> Option<Self> {
        match val {
            0 => Some(Self::ReadAll),
            1 => Some(Self::TickedAny),
            2 => Some(Self::DormantAny),
            3 => Some(Self::Persistent),
            _ => None,
        }
    }
}

/// User-level mark mutation operation for `nnusctl mark`.
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkOp {
    /// Set `Read` bit.
    Read,
    /// Clear `Read` bit.
    Unread,
    /// Set `Ticked` bit.
    Tick,
    /// Clear `Ticked` bit.
    Untick,
    /// Set `Dormant` bit.
    Dormant,
    /// Clear `Dormant` bit.
    Undormant,
    /// Set `Expirable` bit.
    Expirable,
    /// Clear `Expirable` bit.
    Unexpirable,
    /// Set `Killed` bit.
    Kill,
    /// Clear `Killed` bit.
    Unkill,
    /// Set `Replied` bit.
    Replied,
    /// Clear `Replied` bit.
    Unreplied,
    /// Set `Seen` bit.
    Seen,
    /// Clear `Seen` bit.
    Unseen,
    /// Set `Forwarded` bit.
    Forwarded,
    /// Clear `Forwarded` bit.
    Unforwarded,
    /// Set `Saved` bit.
    Saved,
    /// Clear `Saved` bit.
    Unsaved,
    /// Set `Downloadable` bit.
    Downloadable,
    /// Clear `Downloadable` bit.
    Undownloadable,
}

impl MarkOp {
    /// Return `(ArticleMark, set_bit)` pair for this operation.
    #[must_use]
    pub const fn target(self) -> (ArticleMark, bool) {
        match self {
            Self::Read => (ArticleMark::Read, true),
            Self::Unread => (ArticleMark::Read, false),
            Self::Tick => (ArticleMark::Ticked, true),
            Self::Untick => (ArticleMark::Ticked, false),
            Self::Dormant => (ArticleMark::Dormant, true),
            Self::Undormant => (ArticleMark::Dormant, false),
            Self::Expirable => (ArticleMark::Expirable, true),
            Self::Unexpirable => (ArticleMark::Expirable, false),
            Self::Kill => (ArticleMark::Killed, true),
            Self::Unkill => (ArticleMark::Killed, false),
            Self::Replied => (ArticleMark::Replied, true),
            Self::Unreplied => (ArticleMark::Replied, false),
            Self::Seen => (ArticleMark::Seen, true),
            Self::Unseen => (ArticleMark::Seen, false),
            Self::Forwarded => (ArticleMark::Forwarded, true),
            Self::Unforwarded => (ArticleMark::Forwarded, false),
            Self::Saved => (ArticleMark::Saved, true),
            Self::Unsaved => (ArticleMark::Saved, false),
            Self::Downloadable => (ArticleMark::Downloadable, true),
            Self::Undownloadable => {
                (ArticleMark::Downloadable, false)
            }
        }
    }

    /// Parse a CLI operation string.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "read" => Some(Self::Read),
            "unread" => Some(Self::Unread),
            "tick" => Some(Self::Tick),
            "untick" => Some(Self::Untick),
            "dormant" => Some(Self::Dormant),
            "undormant" => Some(Self::Undormant),
            "expirable" => Some(Self::Expirable),
            "unexpirable" => Some(Self::Unexpirable),
            "kill" => Some(Self::Kill),
            "unkill" => Some(Self::Unkill),
            "replied" => Some(Self::Replied),
            "unreplied" => Some(Self::Unreplied),
            "seen" => Some(Self::Seen),
            "unseen" => Some(Self::Unseen),
            "forwarded" => Some(Self::Forwarded),
            "unforwarded" => Some(Self::Unforwarded),
            "saved" => Some(Self::Saved),
            "unsaved" => Some(Self::Unsaved),
            "downloadable" => Some(Self::Downloadable),
            "undownloadable" => Some(Self::Undownloadable),
            _ => None,
        }
    }
}

/// High-level Summary mark mutation applied atomically across one or
/// more [`ArticleMark`] bitmaps.
///
/// Primary marks follow Gnus mutual-exclusivity rules:
/// - Unread family (`Unread`/`Clear`, `Tick`, `Dormant`) clears
///   `ArticleMark::Read`.
/// - Read family (`Read`, `Expirable`, `Killed`) sets
///   `ArticleMark::Read`.
/// - Secondary marks (`Replied`, `Forwarded`, `Saved`, `Seen`,
///   `Downloadable`) toggle only their own bit without altering
///   primary read/ticked/dormant state.
///
/// Compile-time exhaustive mapping to [`ArticleMark`] makes it
/// impossible for `marks.apply` to mutate [`SyncRange`].
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum MarkAction {
    /// Mark read (`d`/`D`): set `Read`, clear `Ticked`/`Dormant`/
    /// `Expirable`/`Killed`.
    Read,
    /// Clear primary marks (`M-u`/`M-U`): clear `Read`/`Ticked`/
    /// `Dormant`/`Expirable`/`Killed`.
    Unread,
    /// Alias of [`Self::Unread`] (`clear`).
    Clear,
    /// Mark ticked (`!`/`u`/`U`): set `Ticked`, clear `Read`/
    /// `Dormant`/`Expirable`/`Killed`.
    Tick,
    /// Clear `Ticked` bit only.
    Untick,
    /// Mark dormant (`?`): set `Dormant`, clear `Read`/`Ticked`/
    /// `Expirable`/`Killed`.
    Dormant,
    /// Clear `Dormant` bit only.
    Undormant,
    /// Mark expirable (`E`): set `Expirable` and `Read`, clear
    /// `Ticked`/`Dormant`/`Killed`.
    Expirable,
    /// Clear `Expirable` bit only.
    Unexpirable,
    /// Mark killed (`K`): set `Killed` and `Read`, clear
    /// `Ticked`/`Dormant`/`Expirable`.
    Killed,
    /// Clear `Killed` bit only.
    Unkilled,
    /// Set `Replied` secondary bit.
    Replied,
    /// Clear `Replied` secondary bit.
    Unreplied,
    /// Set `Forwarded` secondary bit.
    Forwarded,
    /// Clear `Forwarded` secondary bit.
    Unforwarded,
    /// Set `Saved` secondary bit.
    Saved,
    /// Clear `Saved` secondary bit.
    Unsaved,
    /// Set `Seen` secondary bit.
    Seen,
    /// Clear `Seen` secondary bit.
    Unseen,
    /// Set `Downloadable` secondary bit.
    Downloadable,
    /// Clear `Downloadable` secondary bit.
    Undownloadable,
}

impl MarkAction {
    /// Return `(set_marks, clear_marks)` slices of [`ArticleMark`]
    /// mutated atomically by this action.
    #[must_use]
    pub const fn transitions(
        self,
    ) -> (&'static [ArticleMark], &'static [ArticleMark]) {
        match self {
            Self::Read => (
                &[ArticleMark::Read],
                &[
                    ArticleMark::Ticked,
                    ArticleMark::Dormant,
                    ArticleMark::Expirable,
                    ArticleMark::Killed,
                ],
            ),
            Self::Unread | Self::Clear => (
                &[],
                &[
                    ArticleMark::Read,
                    ArticleMark::Ticked,
                    ArticleMark::Dormant,
                    ArticleMark::Expirable,
                    ArticleMark::Killed,
                ],
            ),
            Self::Tick => (
                &[ArticleMark::Ticked],
                &[
                    ArticleMark::Read,
                    ArticleMark::Dormant,
                    ArticleMark::Expirable,
                    ArticleMark::Killed,
                ],
            ),
            Self::Untick => (&[], &[ArticleMark::Ticked]),
            Self::Dormant => (
                &[ArticleMark::Dormant],
                &[
                    ArticleMark::Read,
                    ArticleMark::Ticked,
                    ArticleMark::Expirable,
                    ArticleMark::Killed,
                ],
            ),
            Self::Undormant => (&[], &[ArticleMark::Dormant]),
            Self::Expirable => (
                &[ArticleMark::Expirable, ArticleMark::Read],
                &[
                    ArticleMark::Ticked,
                    ArticleMark::Dormant,
                    ArticleMark::Killed,
                ],
            ),
            Self::Unexpirable => (&[], &[ArticleMark::Expirable]),
            Self::Killed => (
                &[ArticleMark::Killed, ArticleMark::Read],
                &[
                    ArticleMark::Ticked,
                    ArticleMark::Dormant,
                    ArticleMark::Expirable,
                ],
            ),
            Self::Unkilled => (&[], &[ArticleMark::Killed]),
            Self::Replied => (&[ArticleMark::Replied], &[]),
            Self::Unreplied => (&[], &[ArticleMark::Replied]),
            Self::Forwarded => (&[ArticleMark::Forwarded], &[]),
            Self::Unforwarded => (&[], &[ArticleMark::Forwarded]),
            Self::Saved => (&[ArticleMark::Saved], &[]),
            Self::Unsaved => (&[], &[ArticleMark::Saved]),
            Self::Seen => (&[ArticleMark::Seen], &[]),
            Self::Unseen => (&[], &[ArticleMark::Seen]),
            Self::Downloadable => (&[ArticleMark::Downloadable], &[]),
            Self::Undownloadable => {
                (&[], &[ArticleMark::Downloadable])
            }
        }
    }

    /// Return `Some(true)` if `ArticleMark::Read` is set,
    /// `Some(false)` if cleared, or `None` if `Read` is untouched.
    #[must_use]
    pub const fn read_effect(self) -> Option<bool> {
        match self {
            Self::Read | Self::Expirable | Self::Killed => Some(true),
            Self::Unread
            | Self::Clear
            | Self::Tick
            | Self::Dormant => Some(false),
            _ => None,
        }
    }

    /// Return whether this action can change `global_marks`
    /// (`ReadAll`, `TickedAny`, or `DormantAny`).
    #[must_use]
    pub(crate) const fn affects_global_marks(self) -> bool {
        matches!(
            self,
            Self::Read
                | Self::Unread
                | Self::Clear
                | Self::Tick
                | Self::Untick
                | Self::Dormant
                | Self::Undormant
                | Self::Expirable
                | Self::Killed
        )
    }
}

/// Incremental operation recorded in `global_marks_journal.op`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(i64)]
pub enum JournalOp {
    /// Insert `aid` bits (`1`).
    Set = 1,
    /// Remove `aid` bits (`2`).
    Clear = 2,
}

impl JournalOp {
    /// Decode a SQLite integer code into [`JournalOp`].
    #[must_use]
    pub const fn from_i64(val: i64) -> Option<Self> {
        match val {
            1 => Some(Self::Set),
            2 => Some(Self::Clear),
            _ => None,
        }
    }
}

/// In-memory resident `aid`-space bitmaps mirroring `global_marks`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GlobalMarks {
    bitmaps: [RoaringBitmap; 4],
    seq: i64,
}

impl GlobalMarks {
    /// Construct empty bitmaps at sequence `seq`.
    #[must_use]
    pub fn with_seq(seq: i64) -> Self {
        Self {
            bitmaps: std::array::from_fn(|_| RoaringBitmap::new()),
            seq,
        }
    }

    /// Return the current applied `meta.marks_seq` watermark.
    #[must_use]
    pub const fn seq(&self) -> i64 {
        self.seq
    }

    /// Set the applied `marks_seq` watermark.
    pub fn set_seq(&mut self, seq: i64) {
        self.seq = seq;
    }

    /// Borrow the bitmap for `kind`.
    #[must_use]
    pub fn bitmap(&self, kind: GlobalMarkKind) -> &RoaringBitmap {
        &self.bitmaps[kind as usize]
    }

    /// Mutably borrow the bitmap for `kind`.
    pub(crate) fn bitmap_mut(
        &mut self,
        kind: GlobalMarkKind,
    ) -> &mut RoaringBitmap {
        &mut self.bitmaps[kind as usize]
    }

    /// Apply a single journal batch in memory after commit or replay.
    pub fn apply_journal(
        &mut self,
        seq: i64,
        kind: GlobalMarkKind,
        op: JournalOp,
        aids: &[u32],
    ) {
        let bm = &mut self.bitmaps[kind as usize];
        match op {
            JournalOp::Set => {
                for &aid in aids {
                    bm.insert(aid);
                }
            }
            JournalOp::Clear => {
                for &aid in aids {
                    bm.remove(aid);
                }
            }
        }
        self.seq = seq;
    }
}

/// Serialize a `RoaringBitmap` in standard portable format.
///
/// # Errors
///
/// Returns [`StoreError::Io`] on write failure.
pub fn serialize_bitmap(
    bm: &RoaringBitmap,
) -> Result<Vec<u8>, StoreError> {
    let mut out = Vec::with_capacity(bm.serialized_size());
    bm.serialize_into(&mut out)?;
    Ok(out)
}

/// Deserialize a `RoaringBitmap` from portable format bytes.
///
/// # Errors
///
/// Returns [`StoreError::CorruptBitmap`] if decoding fails.
pub fn deserialize_bitmap(
    bytes: &[u8],
) -> Result<RoaringBitmap, StoreError> {
    let mut cursor = Cursor::new(bytes);
    RoaringBitmap::deserialize_from(&mut cursor)
        .map_err(|e| StoreError::CorruptBitmap(e.to_string()))
}

/// Encode a slice of `u32` `aid`s as little-endian bytes for
/// `global_marks_journal.aids`.
#[must_use]
pub(crate) fn encode_aids_blob(aids: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(aids.len() * 4);
    for &aid in aids {
        out.extend_from_slice(&aid.to_le_bytes());
    }
    out
}

/// Decode little-endian `u32` `aid`s from journal `aids` BLOB.
pub(crate) fn decode_aids_blob(
    bytes: &[u8],
) -> Result<Vec<u32>, StoreError> {
    if !bytes.len().is_multiple_of(4) {
        return Err(StoreError::CorruptBitmap(
            "journal aids blob length is not a multiple of 4"
                .to_owned(),
        ));
    }
    let (chunks, _) = bytes.as_chunks::<4>();
    Ok(chunks.iter().map(|c| u32::from_le_bytes(*c)).collect())
}

/// Parse comma-separated numbers and inclusive ranges such as
/// `"1,5-8,42"` into sorted deduplicated `u32` article numbers.
///
/// # Errors
///
/// Returns [`StoreError::InvalidInput`] on empty or malformed specs.
pub fn parse_num_ranges(spec: &str) -> Result<Vec<u32>, StoreError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(StoreError::InvalidInput(
            "empty number range specification".to_owned(),
        ));
    }
    let mut bm = RoaringBitmap::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            return Err(StoreError::InvalidInput(format!(
                "empty element in range '{spec}'"
            )));
        }
        if let Some((start_s, end_s)) = token.split_once('-') {
            let start: u32 =
                start_s.trim().parse().map_err(|_| {
                    StoreError::InvalidInput(format!(
                        "invalid range start '{start_s}'"
                    ))
                })?;
            let end: u32 = end_s.trim().parse().map_err(|_| {
                StoreError::InvalidInput(format!(
                    "invalid range end '{end_s}'"
                ))
            })?;
            if start > end {
                return Err(StoreError::InvalidInput(format!(
                    "inverted range '{token}'"
                )));
            }
            bm.insert_range(start..=end);
        } else {
            let n: u32 = token.parse().map_err(|_| {
                StoreError::InvalidInput(format!(
                    "invalid article number '{token}'"
                ))
            })?;
            bm.insert(n);
        }
    }
    Ok(bm.iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ranges_and_round_trips_portable_bitmap()
    -> Result<(), StoreError> {
        let nums = parse_num_ranges("10, 1-3, 2, 100-101")?;
        assert_eq!(nums, vec![1, 2, 3, 10, 100, 101]);
        assert!(parse_num_ranges("9-3").is_err());

        let mut bm = RoaringBitmap::new();
        bm.insert_range(1..=1000);
        let raw = serialize_bitmap(&bm)?;
        assert_eq!(deserialize_bitmap(&raw)?, bm);
        Ok(())
    }
}
