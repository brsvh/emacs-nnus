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

//! Compact read-only [`HeaderSlab`] arena holding decoded author,
//! subject, line/byte counts, and sparse extra JSON headers for fast
//! in-memory limit and sort operations.

use std::collections::{HashMap, HashSet};

use nnus_store::StoreReader;

use crate::ThreadError;

/// Compact read-only arena of decoded `author`, `subject`, `lines`,
/// `bytes`, and sparse `extra` header JSON keyed by `aid` for fast
/// in-memory limit, sort, and process-mark operations on large
/// groups.
#[derive(Debug, Default, Clone)]
pub struct HeaderSlab {
    aids: Vec<u32>,
    slots_by_aid: Vec<(u32, u32)>,
    author_bytes: Vec<u8>,
    author_offs: Vec<u32>,
    subject_bytes: Vec<u8>,
    subject_offs: Vec<u32>,
    lines: Vec<u32>,
    bytes: Vec<u32>,
    extra_json: HashMap<u32, String>,
}

impl HeaderSlab {
    /// Create an empty [`HeaderSlab`].
    #[must_use]
    pub fn new() -> Self {
        Self {
            aids: Vec::new(),
            slots_by_aid: Vec::new(),
            author_bytes: Vec::new(),
            author_offs: vec![0],
            subject_bytes: Vec::new(),
            subject_offs: vec![0],
            lines: Vec::new(),
            bytes: Vec::new(),
            extra_json: HashMap::new(),
        }
    }

    /// Number of indexed articles in this slab.
    #[must_use]
    pub fn len(&self) -> usize {
        self.aids.len()
    }

    /// Whether this slab is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.aids.is_empty()
    }

    /// Approximate heap bytes occupied by this slab.
    #[must_use]
    pub fn approx_bytes(&self) -> usize {
        let fixed = self.aids.capacity() * size_of::<u32>()
            + self.slots_by_aid.capacity() * size_of::<(u32, u32)>()
            + self.author_offs.capacity() * size_of::<u32>()
            + self.subject_offs.capacity() * size_of::<u32>()
            + self.lines.capacity() * size_of::<u32>()
            + self.bytes.capacity() * size_of::<u32>()
            + self.author_bytes.capacity()
            + self.subject_bytes.capacity();
        let extra: usize = self
            .extra_json
            .values()
            .map(|v| {
                size_of::<u32>() + size_of::<String>() + v.capacity()
            })
            .sum();
        fixed + extra
    }

    /// Borrow all `aid`s in linear slab slot order.
    #[must_use]
    pub fn aids(&self) -> &[u32] {
        &self.aids
    }

    /// Look up the linear slot index for `aid` in O(log N).
    #[must_use]
    pub fn slot_of(&self, aid: u32) -> Option<usize> {
        self.slots_by_aid
            .binary_search_by_key(&aid, |&(k, _)| k)
            .ok()
            .map(|pos| self.slots_by_aid[pos].1 as usize)
    }

    /// Return the author string at linear `slot`.
    #[must_use]
    pub fn author_at(&self, slot: usize) -> &str {
        let Some(&lo) = self.author_offs.get(slot) else {
            return "";
        };
        let Some(&hi) = self.author_offs.get(slot + 1) else {
            return "";
        };
        let slice = self
            .author_bytes
            .get(lo as usize..hi as usize)
            .unwrap_or(&[]);
        std::str::from_utf8(slice).unwrap_or("")
    }

    /// Return the subject string at linear `slot`.
    #[must_use]
    pub fn subject_at(&self, slot: usize) -> &str {
        let Some(&lo) = self.subject_offs.get(slot) else {
            return "";
        };
        let Some(&hi) = self.subject_offs.get(slot + 1) else {
            return "";
        };
        let slice = self
            .subject_bytes
            .get(lo as usize..hi as usize)
            .unwrap_or(&[]);
        std::str::from_utf8(slice).unwrap_or("")
    }

    /// Return the line count at linear `slot`.
    #[must_use]
    pub fn lines_at(&self, slot: usize) -> u32 {
        self.lines.get(slot).copied().unwrap_or(0)
    }

    /// Return the byte length at linear `slot`.
    #[must_use]
    pub fn bytes_at(&self, slot: usize) -> u32 {
        self.bytes.get(slot).copied().unwrap_or(0)
    }

    /// Look up the decoded `author` for `aid`.
    #[must_use]
    pub fn author(&self, aid: u32) -> Option<&str> {
        self.slot_of(aid).map(|s| self.author_at(s))
    }

    /// Look up the decoded `subject` for `aid`.
    #[must_use]
    pub fn subject(&self, aid: u32) -> Option<&str> {
        self.slot_of(aid).map(|s| self.subject_at(s))
    }

    /// Look up the article line count for `aid`.
    #[must_use]
    pub fn lines(&self, aid: u32) -> Option<u32> {
        self.slot_of(aid).map(|s| self.lines_at(s))
    }

    /// Look up the article byte length for `aid`.
    #[must_use]
    pub fn bytes(&self, aid: u32) -> Option<u32> {
        self.slot_of(aid).map(|s| self.bytes_at(s))
    }

    /// Look up the optional raw `article.extra` JSON for `aid`.
    #[must_use]
    pub fn extra(&self, aid: u32) -> Option<&str> {
        self.extra_json.get(&aid).map(String::as_str)
    }

    /// Number of indexed articles carrying non-empty `article.extra`.
    #[must_use]
    pub fn extra_len(&self) -> usize {
        self.extra_json.len()
    }

    pub(super) fn push_raw(
        &mut self,
        aid: u32,
        author: &str,
        subject: &str,
        lines: u32,
        bytes: u32,
        extra: Option<&str>,
    ) {
        let next_a =
            self.author_bytes.len().saturating_add(author.len());
        let next_s =
            self.subject_bytes.len().saturating_add(subject.len());
        let (Ok(end_a), Ok(end_s), Ok(slot)) = (
            u32::try_from(next_a),
            u32::try_from(next_s),
            u32::try_from(self.aids.len()),
        ) else {
            return;
        };
        self.aids.push(aid);
        self.slots_by_aid.push((aid, slot));
        self.author_bytes.extend_from_slice(author.as_bytes());
        self.author_offs.push(end_a);
        self.subject_bytes.extend_from_slice(subject.as_bytes());
        self.subject_offs.push(end_s);
        self.lines.push(lines);
        self.bytes.push(bytes);
        if let Some(ex) = extra
            && !ex.is_empty()
        {
            self.extra_json.insert(aid, ex.to_owned());
        }
    }

    pub(super) fn finalize_index(&mut self) {
        self.slots_by_aid.sort_unstable_by_key(|&(aid, _)| aid);
    }

    pub(super) fn compact_to(&self, keep: &HashSet<u32>) -> Self {
        let mut out = Self::new();
        out.aids.reserve(keep.len());
        out.slots_by_aid.reserve(keep.len());
        out.author_offs.reserve(keep.len());
        out.subject_offs.reserve(keep.len());
        out.lines.reserve(keep.len());
        out.bytes.reserve(keep.len());
        for (slot, &aid) in self.aids.iter().enumerate() {
            if keep.contains(&aid) {
                out.push_raw(
                    aid,
                    self.author_at(slot),
                    self.subject_at(slot),
                    self.lines_at(slot),
                    self.bytes_at(slot),
                    self.extra(aid),
                );
            }
        }
        out.finalize_index();
        out
    }

    /// Append header metadata for any `aid` in `aids` that is not yet
    /// present in this slab.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] on SQLite query failure.
    pub fn extend_from_db(
        &mut self,
        reader: &StoreReader,
        aids: &[u32],
    ) -> Result<(), ThreadError> {
        let missing: Vec<u32> = aids
            .iter()
            .copied()
            .filter(|&a| self.slot_of(a).is_none())
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        let mut added = false;
        for row in reader.load_article_snapshot_rows(&missing)? {
            self.push_raw(
                row.aid,
                &row.author,
                &row.subject,
                row.lines,
                row.bytes,
                row.extra.as_deref(),
            );
            added = true;
        }
        if added {
            self.finalize_index();
        }
        Ok(())
    }
}
