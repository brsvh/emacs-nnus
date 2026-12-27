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

//! Fast in-memory Summary snapshot sorting (`C-c C-s *`) supporting
//! both threaded recursive sibling ordering and flat ordering.

use std::cmp::Ordering;
use std::collections::HashMap;

use nnus_core::Aid;
use nnus_store::StoreReader;
use serde_json::Value;

use crate::snapshot::{
    SNAP_TREE_BIT_HAS_CHILDREN, SNAP_TREE_BIT_LAST_CHILD,
};
use crate::{
    HeaderSlab, SnapshotEntry, SortOrder, TFLAG_TREE_COLLAPSED,
    TFLAG_TREE_HAS_CHILDREN, TFLAG_TREE_LAST_CHILD, ThreadError,
    ThreadSnapshot, ViewMode, primary_mark_char,
};

/// Sort criterion for [`ThreadSnapshot::resort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SortKey {
    /// Group article number ascending (`C-c C-s C-n`).
    Number,
    /// Thread highest article number descending in threaded mode,
    /// ascending in flat mode (`C-c C-s RET C-n`).
    MostRecentNumber,
    /// Article Date ascending (`C-c C-s C-d`).
    Date,
    /// Thread latest Date descending in threaded mode, ascending in
    /// flat mode (`C-c C-s RET C-d`).
    MostRecentDate,
    /// Extracted author name/address alphabetically (`C-c C-s C-a`).
    Author,
    /// Recipient (`To` in `article.extra`) alphabetically, missing
    /// sorted last (`C-c C-s C-t`).
    Recipient,
    /// Simplified subject (`Re:` stripped) alphabetically
    /// (`C-c C-s C-s`).
    Subject,
    /// Article line count ascending (`C-c C-s C-l`).
    Lines,
    /// Article byte length ascending (`C-c C-s C-c`).
    Chars,
    /// Sorted comma-separated newsgroups alphabetically
    /// (`C-c C-s C-u`).
    Newsgroups,
    /// Named extra header in `article.extra` alphabetically, missing
    /// sorted last (`C-c C-s C-x`).
    Extra(String),
    /// Primary Gnus mark character ASCII order (`C-c C-s RET RET`).
    Marks,
    /// Pseudorandom shuffle (`C-c C-s C-r`).
    Random,
    /// Restore default snapshot sort (`C-c C-s C-o`).
    Original(SortOrder),
}

/// Complete specification passed to [`ThreadSnapshot::resort`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortSpec {
    /// Criterion to sort by.
    pub key: SortKey,
    /// Reverse direction when `true` (`C-u` prefix).
    pub reverse: bool,
    /// Compare text keys case-insensitively when `true`.
    pub case_fold: bool,
    /// Deterministic shuffle seed used by [`SortKey::Random`].
    pub seed: u64,
}

/// Result returned by [`ThreadSnapshot::resort`].
#[derive(Debug)]
pub struct ResortOutcome {
    /// Newly ordered uncollapsed snapshot.
    pub snapshot: ThreadSnapshot,
    /// Count of rows lacking `article.extra` data for `Recipient`
    /// or `Extra` sorts.
    pub unknown: usize,
}

/// Extract the display name (or email address when no display name
/// is present) from an RFC 5322 `From`/`To` header value, matching
/// Gnus `gnus-extract-address-components` sort key extraction.
#[must_use]
pub fn extract_author_sort_key(raw: &str) -> &str {
    let s = raw.trim();
    if s.is_empty() {
        return "";
    }
    // Form: `Display Name <user@host>` or `"Name" <user@host>`
    if let Some(lt) = s.find('<') {
        let before = s[..lt].trim();
        let unquoted = strip_matching_quotes(before).trim();
        if !unquoted.is_empty() {
            return unquoted;
        }
        if let Some(gt) = s[lt + 1..].find('>') {
            let addr = s[lt + 1..lt + 1 + gt].trim();
            if !addr.is_empty() {
                return addr;
            }
        }
    }
    // Form: `user@host (Display Name)`
    if let Some(lp) = s.find('(')
        && let Some(rp) = s.rfind(')')
        && rp > lp + 1
    {
        let comment = s[lp + 1..rp].trim();
        if !comment.is_empty() {
            return comment;
        }
    }
    strip_matching_quotes(s).trim()
}

fn strip_matching_quotes(s: &str) -> &str {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Strip leading `Re:` / `Re[N]:` reply prefixes for subject sorting
/// (matching Gnus `gnus-simplify-subject-re`).
#[must_use]
pub fn simplify_subject_re(subject: &str) -> &str {
    let mut s = subject.trim_start();
    loop {
        let b = s.as_bytes();
        if b.len() >= 3
            && (b[0] == b'r' || b[0] == b'R')
            && (b[1] == b'e' || b[1] == b'E')
        {
            if b[2] == b':' {
                s = s[3..].trim_start();
                continue;
            }
            if b[2] == b'['
                && let Some(close) =
                    b[3..].iter().position(|&c| c == b']')
                && close > 0
                && b[3..3 + close].iter().all(|c| c.is_ascii_digit())
                && b.get(3 + close + 1) == Some(&b':')
            {
                s = s[3 + close + 2..].trim_start();
                continue;
            }
        }
        break;
    }
    s
}

/// Flat contiguous byte arena holding pre-normalized sort keys with
/// zero per-row heap allocations.
struct KeyArena {
    bytes: Vec<u8>,
    spans: Vec<(u32, u32)>,
    present: Vec<bool>,
}

impl KeyArena {
    fn with_capacity(rows: usize, approx_bytes: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(approx_bytes),
            spans: Vec::with_capacity(rows),
            present: Vec::new(),
        }
    }

    fn push_str(&mut self, text: &str, case_fold: bool) {
        let start = self.bytes.len() as u32;
        if case_fold {
            if text.is_ascii() {
                self.bytes.extend(
                    text.bytes().map(|b| b.to_ascii_lowercase()),
                );
            } else {
                for ch in text.chars() {
                    if ch.is_ascii() {
                        self.bytes
                            .push((ch as u8).to_ascii_lowercase());
                    } else {
                        for lc in ch.to_lowercase() {
                            let mut buf = [0u8; 4];
                            self.bytes.extend_from_slice(
                                lc.encode_utf8(&mut buf).as_bytes(),
                            );
                        }
                    }
                }
            }
        } else {
            self.bytes.extend_from_slice(text.as_bytes());
        }
        let end = self.bytes.len() as u32;
        self.spans.push((start, end));
    }

    fn push_opt(&mut self, text: Option<&str>, case_fold: bool) {
        match text.filter(|s| !s.is_empty()) {
            Some(s) => {
                self.present.push(true);
                self.push_str(s, case_fold);
            }
            None => {
                self.present.push(false);
                let pos = self.bytes.len() as u32;
                self.spans.push((pos, pos));
            }
        }
    }

    fn slice(&self, idx: usize) -> &[u8] {
        let (lo, hi) = self.spans[idx];
        &self.bytes[lo as usize..hi as usize]
    }
}

enum PrecomputedKeys {
    I64 {
        vals: Vec<i64>,
        desc_default: bool,
    },
    U64 {
        vals: Vec<u64>,
        desc_default: bool,
    },
    Str {
        arena: KeyArena,
        missing_last: bool,
    },
    Original {
        order: SortOrder,
        max_date: Vec<i64>,
        max_num: Vec<u32>,
    },
}

impl PrecomputedKeys {
    fn cmp_nodes(
        &self,
        entries: &[SnapshotEntry],
        a: usize,
        b: usize,
        reverse: bool,
        is_root: bool,
        is_threaded: bool,
    ) -> Ordering {
        match self {
            Self::I64 { vals, desc_default } => {
                let ord = if *desc_default {
                    vals[b].cmp(&vals[a])
                } else {
                    vals[a].cmp(&vals[b])
                };
                let primary =
                    if reverse { ord.reverse() } else { ord };
                primary.then_with(|| {
                    (entries[a].artnum, entries[a].aid)
                        .cmp(&(entries[b].artnum, entries[b].aid))
                })
            }
            Self::U64 { vals, desc_default } => {
                let ord = if *desc_default {
                    vals[b].cmp(&vals[a])
                } else {
                    vals[a].cmp(&vals[b])
                };
                let primary =
                    if reverse { ord.reverse() } else { ord };
                primary.then_with(|| {
                    (entries[a].artnum, entries[a].aid)
                        .cmp(&(entries[b].artnum, entries[b].aid))
                })
            }
            Self::Str {
                arena,
                missing_last,
            } => {
                if *missing_last {
                    match (arena.present[a], arena.present[b]) {
                        (true, false) => return Ordering::Less,
                        (false, true) => return Ordering::Greater,
                        (false, false) => {
                            return (
                                entries[a].artnum,
                                entries[a].aid,
                            )
                                .cmp(&(
                                    entries[b].artnum,
                                    entries[b].aid,
                                ));
                        }
                        (true, true) => {}
                    }
                }
                let ord = arena.slice(a).cmp(arena.slice(b));
                let primary =
                    if reverse { ord.reverse() } else { ord };
                primary.then_with(|| {
                    (entries[a].artnum, entries[a].aid)
                        .cmp(&(entries[b].artnum, entries[b].aid))
                })
            }
            Self::Original {
                order,
                max_date,
                max_num,
            } => {
                let ea = entries[a];
                let eb = entries[b];
                let ord = if is_threaded {
                    if !is_root {
                        (ea.date, ea.artnum, ea.aid)
                            .cmp(&(eb.date, eb.artnum, eb.aid))
                    } else {
                        match order {
                            SortOrder::Activity => (
                                max_date[a],
                                ea.date,
                                ea.artnum,
                                ea.aid,
                            )
                                .cmp(&(
                                    max_date[b],
                                    eb.date,
                                    eb.artnum,
                                    eb.aid,
                                )),
                            SortOrder::Date => (
                                ea.date, ea.artnum, ea.aid,
                            )
                                .cmp(&(eb.date, eb.artnum, eb.aid)),
                            SortOrder::Artnum => (
                                max_num[a], ea.date, ea.aid,
                            )
                                .cmp(&(max_num[b], eb.date, eb.aid)),
                        }
                    }
                } else {
                    match order {
                        SortOrder::Activity | SortOrder::Date => {
                            (ea.date, ea.artnum, ea.aid)
                                .cmp(&(eb.date, eb.artnum, eb.aid))
                        }
                        SortOrder::Artnum => {
                            (ea.artnum, ea.date, ea.aid)
                                .cmp(&(eb.artnum, eb.date, eb.aid))
                        }
                    }
                };
                if reverse { ord.reverse() } else { ord }
            }
        }
    }
}

fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

fn extract_extra_value(
    raw_json: &str,
    header_name: &str,
) -> Option<String> {
    let Ok(Value::Object(map)) =
        serde_json::from_str::<Value>(raw_json)
    else {
        return None;
    };
    for (k, v) in &map {
        if k.eq_ignore_ascii_case(header_name)
            && let Some(s) = v.as_str()
        {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

impl ThreadSnapshot {
    /// Re-sort an uncollapsed [`ThreadSnapshot`] purely in RAM using
    /// `slab` (falling back to a single SQLite pass only if `slab`
    /// was evicted), returning the new uncollapsed snapshot.
    ///
    /// In threaded mode, recursively sorts both top-level threads
    /// and every subthread sibling list (matching Gnus
    /// `gnus-sort-threads-recursive`).  In flat mode, sorts the flat
    /// entry vector directly.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError`] on SQLite fallback failure.
    pub fn resort(
        &self,
        next_snap: u64,
        spec: &SortSpec,
        slab: Option<&HeaderSlab>,
        reader: &StoreReader,
        crossposts: Option<&(String, HashMap<u32, String>)>,
    ) -> Result<ResortOutcome, ThreadError> {
        let entries = self.entries();
        let n = entries.len();
        if n == 0 {
            return Ok(ResortOutcome {
                snapshot: Self::from_entries(
                    next_snap,
                    self.group_id,
                    self.epoch,
                    self.mode,
                    self.sort,
                    Vec::new(),
                    HashMap::new(),
                ),
                unknown: 0,
            });
        }

        let is_threaded = self.mode == ViewMode::Threaded;

        // Reconstruct CSR tree when threaded so bottom-up subtree
        // aggregates (most-recent-date / most-recent-number /
        // activity) run in a single O(N) reverse pass.
        let mut parent_idx: Vec<u32> = Vec::new();
        let mut roots: Vec<u32> = Vec::new();
        let mut offsets: Vec<u32> = Vec::new();
        let mut children: Vec<u32> = Vec::new();

        if is_threaded {
            parent_idx.resize(n, u32::MAX);
            let mut child_counts = vec![0u32; n];
            let mut stack: Vec<(u16, u32)> = Vec::with_capacity(64);
            for (i, e) in entries.iter().enumerate() {
                while stack.last().is_some_and(|&(d, _)| d >= e.depth)
                {
                    stack.pop();
                }
                if let Some(&(_, p)) = stack.last() {
                    parent_idx[i] = p;
                    child_counts[p as usize] += 1;
                } else {
                    roots.push(i as u32);
                }
                stack.push((e.depth, i as u32));
            }
            offsets.reserve(n + 1);
            let mut total_edges = 0u32;
            for &c in &child_counts {
                offsets.push(total_edges);
                total_edges += c;
            }
            offsets.push(total_edges);
            children.resize(total_edges as usize, 0);
            let mut write_pos = offsets[..n].to_vec();
            for (i, &p) in parent_idx.iter().enumerate() {
                if p != u32::MAX {
                    let slot = write_pos[p as usize] as usize;
                    children[slot] = i as u32;
                    write_pos[p as usize] += 1;
                }
            }
        }

        let (keys, unknown) = build_sort_keys(
            self,
            spec,
            slab,
            reader,
            crossposts,
            &parent_idx,
            is_threaded,
        )?;

        if !is_threaded {
            let mut order: Vec<usize> = (0..n).collect();
            order.sort_by(|&a, &b| {
                keys.cmp_nodes(
                    entries,
                    a,
                    b,
                    spec.reverse,
                    true,
                    false,
                )
            });
            let mut sorted_entries = Vec::with_capacity(n);
            for idx in order {
                let mut e = entries[idx];
                e.mflags = self.mflags_at(idx);
                e.depth = 0;
                e.tree_bits = SNAP_TREE_BIT_LAST_CHILD;
                e.tflags =
                    (e.tflags & 0x00ff) | TFLAG_TREE_LAST_CHILD;
                sorted_entries.push(e);
            }
            let out_sort = match spec.key {
                SortKey::Original(s) => s,
                _ => self.sort,
            };
            return Ok(ResortOutcome {
                snapshot: Self::from_entries(
                    next_snap,
                    self.group_id,
                    self.epoch,
                    self.mode,
                    out_sort,
                    sorted_entries,
                    HashMap::new(),
                ),
                unknown,
            });
        }

        // Threaded sort: sort top-level roots and every sibling list.
        roots.sort_by(|&a, &b| {
            keys.cmp_nodes(
                entries,
                a as usize,
                b as usize,
                spec.reverse,
                true,
                true,
            )
        });
        for i in 0..n {
            let start = offsets[i] as usize;
            let end = offsets[i + 1] as usize;
            if end - start > 1 {
                children[start..end].sort_by(|&a, &b| {
                    keys.cmp_nodes(
                        entries,
                        a as usize,
                        b as usize,
                        spec.reverse,
                        false,
                        true,
                    )
                });
            }
        }

        // Iterative DFS emitting the sorted uncollapsed snapshot.
        let mut sorted_entries = Vec::with_capacity(n);
        let mut dfs: Vec<(u32, u16, bool)> = Vec::with_capacity(128);
        for &root_i in &roots {
            dfs.push((root_i, 0, true));
            while let Some((u, depth, is_last)) = dfs.pop() {
                let c_start = offsets[u as usize] as usize;
                let c_end = offsets[u as usize + 1] as usize;
                let has_children = c_end > c_start;

                let mut e = entries[u as usize];
                e.mflags = self.mflags_at(u as usize);
                e.depth = depth;
                let mut tb = 0u16;
                let mut tf =
                    (e.tflags & 0x00ff) & !TFLAG_TREE_COLLAPSED;
                if is_last {
                    tb |= SNAP_TREE_BIT_LAST_CHILD;
                    tf |= TFLAG_TREE_LAST_CHILD;
                }
                if has_children {
                    tb |= SNAP_TREE_BIT_HAS_CHILDREN;
                    tf |= TFLAG_TREE_HAS_CHILDREN;
                }
                e.tree_bits = tb;
                e.tflags = tf;
                sorted_entries.push(e);

                let ch_depth = depth.saturating_add(1);
                for pos in (c_start..c_end).rev() {
                    let ch = children[pos];
                    let ch_last = pos + 1 == c_end;
                    dfs.push((ch, ch_depth, ch_last));
                }
            }
        }

        let out_sort = match spec.key {
            SortKey::Original(s) => s,
            _ => self.sort,
        };
        Ok(ResortOutcome {
            snapshot: Self::from_entries(
                next_snap,
                self.group_id,
                self.epoch,
                self.mode,
                out_sort,
                sorted_entries,
                HashMap::new(),
            ),
            unknown,
        })
    }
}

fn build_sort_keys(
    snap: &ThreadSnapshot,
    spec: &SortSpec,
    slab: Option<&HeaderSlab>,
    reader: &StoreReader,
    crossposts: Option<&(String, HashMap<u32, String>)>,
    parent_idx: &[u32],
    is_threaded: bool,
) -> Result<(PrecomputedKeys, usize), ThreadError> {
    let entries = snap.entries();
    let n = entries.len();

    match &spec.key {
        SortKey::Number => {
            let vals =
                entries.iter().map(|e| u64::from(e.artnum)).collect();
            Ok((
                PrecomputedKeys::U64 {
                    vals,
                    desc_default: false,
                },
                0,
            ))
        }
        SortKey::MostRecentNumber => {
            let mut vals: Vec<u64> =
                entries.iter().map(|e| u64::from(e.artnum)).collect();
            if is_threaded {
                for i in (0..n).rev() {
                    let p = parent_idx[i];
                    if p != u32::MAX && vals[i] > vals[p as usize] {
                        vals[p as usize] = vals[i];
                    }
                }
            }
            Ok((
                PrecomputedKeys::U64 {
                    vals,
                    desc_default: is_threaded,
                },
                0,
            ))
        }
        SortKey::Date => {
            let vals = entries.iter().map(|e| e.date).collect();
            Ok((
                PrecomputedKeys::I64 {
                    vals,
                    desc_default: false,
                },
                0,
            ))
        }
        SortKey::MostRecentDate => {
            let mut vals: Vec<i64> =
                entries.iter().map(|e| e.date).collect();
            if is_threaded {
                for i in (0..n).rev() {
                    let p = parent_idx[i];
                    if p != u32::MAX && vals[i] > vals[p as usize] {
                        vals[p as usize] = vals[i];
                    }
                }
            }
            Ok((
                PrecomputedKeys::I64 {
                    vals,
                    desc_default: is_threaded,
                },
                0,
            ))
        }
        SortKey::Marks => {
            let vals = entries
                .iter()
                .enumerate()
                .map(|(i, &e)| {
                    u64::from(primary_mark_char(e, snap.mflags_at(i))
                        as u32)
                })
                .collect();
            Ok((
                PrecomputedKeys::U64 {
                    vals,
                    desc_default: false,
                },
                0,
            ))
        }
        SortKey::Random => {
            let seed = spec.seed;
            let vals = entries
                .iter()
                .map(|e| {
                    splitmix64(
                        seed ^ u64::from(e.aid)
                            .wrapping_mul(0x9E37_79B9_7F4A_7C15),
                    )
                })
                .collect();
            Ok((
                PrecomputedKeys::U64 {
                    vals,
                    desc_default: false,
                },
                0,
            ))
        }
        SortKey::Original(order) => {
            let mut max_date = Vec::new();
            let mut max_num = Vec::new();
            if is_threaded && *order == SortOrder::Activity {
                max_date = entries.iter().map(|e| e.date).collect();
                for i in (0..n).rev() {
                    let p = parent_idx[i];
                    if p != u32::MAX
                        && max_date[i] > max_date[p as usize]
                    {
                        max_date[p as usize] = max_date[i];
                    }
                }
            } else if is_threaded && *order == SortOrder::Artnum {
                max_num = entries.iter().map(|e| e.artnum).collect();
                for i in (0..n).rev() {
                    let p = parent_idx[i];
                    if p != u32::MAX
                        && max_num[i] > max_num[p as usize]
                    {
                        max_num[p as usize] = max_num[i];
                    }
                }
            }
            Ok((
                PrecomputedKeys::Original {
                    order: *order,
                    max_date,
                    max_num,
                },
                0,
            ))
        }
        SortKey::Lines | SortKey::Chars => {
            let want_lines = matches!(spec.key, SortKey::Lines);
            let mut vals = vec![0u64; n];
            if let Some(sb) = slab {
                for (i, e) in entries.iter().enumerate() {
                    let v = if want_lines {
                        sb.lines(e.aid).unwrap_or(0)
                    } else {
                        sb.bytes(e.aid).unwrap_or(0)
                    };
                    vals[i] = u64::from(v);
                }
            } else {
                reader.with_conn(|conn| {
                    let mut stmt = conn.prepare_cached(concat!(
                        "SELECT mb.aid, COALESCE(m.lines, 0), ",
                        "COALESCE(m.bytes, 0) ",
                        "FROM group_article mb ",
                        "JOIN article m ON m.id = mb.aid ",
                        "WHERE mb.grp = ?1 AND mb.epoch = ?2"
                    ))?;
                    let mut rows = stmt
                        .query((snap.group_id.get(), snap.epoch))?;
                    while let Some(r) = rows.next()? {
                        let aid_i64: i64 = r.get(0)?;
                        let Ok(aid) = u32::try_from(aid_i64) else {
                            continue;
                        };
                        if let Some(idx) =
                            snap.index_of(Aid::new(i64::from(aid)))
                        {
                            let raw_v: i64 = if want_lines {
                                r.get(1)?
                            } else {
                                r.get(2)?
                            };
                            vals[idx] =
                                u64::try_from(raw_v).unwrap_or(0);
                        }
                    }
                    Ok(())
                })?;
            }
            Ok((
                PrecomputedKeys::U64 {
                    vals,
                    desc_default: false,
                },
                0,
            ))
        }
        SortKey::Author | SortKey::Subject => {
            let is_author = matches!(spec.key, SortKey::Author);
            let mut arena =
                KeyArena::with_capacity(n, n.saturating_mul(24));
            if let Some(sb) = slab {
                for e in entries {
                    let raw = if is_author {
                        sb.author(e.aid).unwrap_or("")
                    } else {
                        sb.subject(e.aid).unwrap_or("")
                    };
                    let norm = if is_author {
                        extract_author_sort_key(raw)
                    } else {
                        simplify_subject_re(raw)
                    };
                    arena.push_str(norm, spec.case_fold);
                }
            } else {
                let mut raw_vec = vec![String::new(); n];
                reader.with_conn(|conn| {
                    let mut stmt = conn.prepare_cached(concat!(
                        "SELECT mb.aid, COALESCE(m.author, ''), ",
                        "COALESCE(m.subject, '') ",
                        "FROM group_article mb ",
                        "JOIN article m ON m.id = mb.aid ",
                        "WHERE mb.grp = ?1 AND mb.epoch = ?2"
                    ))?;
                    let mut rows = stmt
                        .query((snap.group_id.get(), snap.epoch))?;
                    while let Some(r) = rows.next()? {
                        let aid_i64: i64 = r.get(0)?;
                        let Ok(aid) = u32::try_from(aid_i64) else {
                            continue;
                        };
                        if let Some(idx) =
                            snap.index_of(Aid::new(i64::from(aid)))
                        {
                            raw_vec[idx] = if is_author {
                                r.get(1)?
                            } else {
                                r.get(2)?
                            };
                        }
                    }
                    Ok(())
                })?;
                for raw in &raw_vec {
                    let norm = if is_author {
                        extract_author_sort_key(raw)
                    } else {
                        simplify_subject_re(raw)
                    };
                    arena.push_str(norm, spec.case_fold);
                }
            }
            Ok((
                PrecomputedKeys::Str {
                    arena,
                    missing_last: false,
                },
                0,
            ))
        }
        SortKey::Newsgroups => {
            let owned_cp;
            let (primary, map) = if let Some((p, m)) = crossposts {
                (p.as_str(), m)
            } else {
                owned_cp = reader
                    .group_crosspost_names(snap.group_id, snap.epoch)
                    .map_err(ThreadError::from)?;
                (owned_cp.0.as_str(), &owned_cp.1)
            };
            let mut arena = KeyArena::with_capacity(
                n,
                n.saturating_mul(primary.len().max(16)),
            );
            for e in entries {
                let ng =
                    map.get(&e.aid).map_or(primary, String::as_str);
                arena.push_str(ng, spec.case_fold);
            }
            Ok((
                PrecomputedKeys::Str {
                    arena,
                    missing_last: false,
                },
                0,
            ))
        }
        SortKey::Recipient | SortKey::Extra(_) => {
            let header_name = match &spec.key {
                SortKey::Recipient => "to",
                SortKey::Extra(h) => h.as_str(),
                _ => "to",
            };
            let extract_addr = header_name.eq_ignore_ascii_case("to")
                || header_name.eq_ignore_ascii_case("cc");
            let fallback_ng =
                header_name.eq_ignore_ascii_case("newsgroups");

            let mut arena = KeyArena::with_capacity(n, 0);
            arena.present.reserve(n);
            let mut unknown = 0usize;

            if let Some(sb) = slab {
                let has_extra = sb.extra_len() > 0;
                for e in entries {
                    let val = if has_extra {
                        sb.extra(e.aid).and_then(|raw| {
                            extract_extra_value(raw, header_name)
                        })
                    } else {
                        None
                    };
                    let val = val.or_else(|| {
                        if fallback_ng {
                            crossposts.map(|(p, m)| {
                                m.get(&e.aid)
                                    .cloned()
                                    .unwrap_or_else(|| p.clone())
                            })
                        } else {
                            None
                        }
                    });
                    match val {
                        Some(ref s) => {
                            let norm = if extract_addr {
                                extract_author_sort_key(s)
                            } else {
                                s.as_str()
                            };
                            arena
                                .push_opt(Some(norm), spec.case_fold);
                        }
                        None => {
                            unknown += 1;
                            arena.push_opt(None, spec.case_fold);
                        }
                    }
                }
            } else {
                let mut extras_by_idx: Vec<Option<String>> =
                    vec![None; n];
                reader.with_conn(|conn| {
                    let mut stmt = conn.prepare_cached(concat!(
                        "SELECT mb.aid, m.extra ",
                        "FROM group_article mb ",
                        "JOIN article m ON m.id = mb.aid ",
                        "WHERE mb.grp = ?1 AND mb.epoch = ?2 ",
                        "AND m.extra IS NOT NULL"
                    ))?;
                    let mut rows = stmt
                        .query((snap.group_id.get(), snap.epoch))?;
                    while let Some(r) = rows.next()? {
                        let aid_i64: i64 = r.get(0)?;
                        let Ok(aid) = u32::try_from(aid_i64) else {
                            continue;
                        };
                        if let Some(idx) =
                            snap.index_of(Aid::new(i64::from(aid)))
                        {
                            let raw: Option<String> = r.get(1)?;
                            extras_by_idx[idx] = raw.and_then(|j| {
                                extract_extra_value(&j, header_name)
                            });
                        }
                    }
                    Ok(())
                })?;
                for (i, e) in entries.iter().enumerate() {
                    let val = extras_by_idx[i].take().or_else(|| {
                        if fallback_ng {
                            crossposts.map(|(p, m)| {
                                m.get(&e.aid)
                                    .cloned()
                                    .unwrap_or_else(|| p.clone())
                            })
                        } else {
                            None
                        }
                    });
                    match val {
                        Some(ref s) => {
                            let norm = if extract_addr {
                                extract_author_sort_key(s)
                            } else {
                                s.as_str()
                            };
                            arena
                                .push_opt(Some(norm), spec.case_fold);
                        }
                        None => {
                            unknown += 1;
                            arena.push_opt(None, spec.case_fold);
                        }
                    }
                }
            }
            Ok((
                PrecomputedKeys::Str {
                    arena,
                    missing_last: true,
                },
                unknown,
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use nnus_core::{PackLoc, ServerId};
    use nnus_store::{
        FetchedBodyUpdate, MarkOp, PackMetaUpdate, StoreReader,
        StoreWriter, parse_overview_tsv_line,
    };

    use super::*;
    use crate::{SnapshotFilter, import_and_stitch_overviews};

    fn test_db_path(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nnus-sort-test-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        dir.join("meta.sqlite")
    }

    #[test]
    fn author_and_subject_key_helpers_match_gnus() {
        assert_eq!(
            extract_author_sort_key("Alice Smith <a@ex.org>"),
            "Alice Smith"
        );
        assert_eq!(
            extract_author_sort_key("\"Bob, Jr\" <b@ex.org>"),
            "Bob, Jr"
        );
        assert_eq!(
            extract_author_sort_key("carol@ex.org (Carol Lee)"),
            "Carol Lee"
        );
        assert_eq!(
            extract_author_sort_key("<dave@ex.org>"),
            "dave@ex.org"
        );
        assert_eq!(
            simplify_subject_re("Re: RE[2]:  Hello world"),
            "Hello world"
        );
        assert_eq!(
            simplify_subject_re("[dev] Re: Topic"),
            "[dev] Re: Topic"
        );
    }

    #[test]
    fn resort_threaded_flat_most_recent_and_null_last()
    -> Result<(), String> {
        let db = test_db_path("all-modes");
        let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
        let sid: ServerId = w
            .ensure_server("nntp", "local-nntp", "{}")
            .map_err(|e| e.to_string())?;

        // Thread 1 (artnums 1, 4): root Charlie (100 lines, 500 B,
        // t=100), reply Eve (t=400 -> most recent!).
        // Thread 2 (artnum 2): root Alice (30 lines, 900 B, t=200),
        // crossposted to comp.b.
        // Thread 3 (artnum 3): root Bob (80 lines, 200 B, t=300).
        let lines = [
            concat!(
                "comp.a\t1\tZebra topic\tCharlie <c@ex>\t",
                "Thu, 01 Jan 2026 00:01:00 +0000\t<m1@ex>\t\t",
                "500\t100\tXref: local comp.a:1"
            ),
            concat!(
                "comp.a\t2\tAlpha topic\tAlice <a@ex>\t",
                "Thu, 01 Jan 2026 00:02:00 +0000\t<m2@ex>\t\t",
                "900\t30\tXref: local comp.a:2 comp.b:1"
            ),
            concat!(
                "comp.b\t1\tAlpha topic\tAlice <a@ex>\t",
                "Thu, 01 Jan 2026 00:02:00 +0000\t<m2@ex>\t\t",
                "900\t30\tXref: local comp.a:2 comp.b:1"
            ),
            concat!(
                "comp.a\t3\tRe: Middle topic\tBob <b@ex>\t",
                "Thu, 01 Jan 2026 00:03:00 +0000\t<m3@ex>\t\t",
                "200\t80\tXref: local comp.a:3"
            ),
            concat!(
                "comp.a\t4\tRe: Zebra topic\tEve <e@ex>\t",
                "Thu, 01 Jan 2026 00:04:00 +0000\t<m4@ex>\t<m1@ex>\t",
                "100\t10\tXref: local comp.a:4"
            ),
        ];
        let parsed: Vec<_> = lines
            .iter()
            .map(|l| {
                parse_overview_tsv_line(l)
                    .ok_or_else(|| format!("bad tsv: {l}"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        import_and_stitch_overviews(&w, sid, parsed)
            .map_err(|e| e.to_string())?;
        let gid = w
            .ensure_group(sid, "comp.a", 0)
            .map_err(|e| e.to_string())?;

        // Attach extra JSON (`to`) on #2 (Zed) and #3 (Aaron);
        // leave #1 and #4 with extra = NULL.
        let r0 = StoreReader::open(&db).map_err(|e| e.to_string())?;
        let aid2 = r0
            .lookup_by_mid("<m2@ex>")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing m2".to_owned())?
            .aid;
        let aid3 = r0
            .lookup_by_mid("<m3@ex>")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "missing m3".to_owned())?
            .aid;
        drop(r0);

        w.ensure_zdict_row(0, "none", &[], "", 0)
            .map_err(|e| e.to_string())?;
        let pid =
            w.allocate_next_pack_id().map_err(|e| e.to_string())?;
        let pm = PackMetaUpdate {
            pack_id: pid,
            pool: 1,
            generation: 1,
            path: "/tmp/sort-extra.nnpk".to_owned(),
            dict_id: 0,
            level: 3,
            state: 0,
            frames: 2,
            bytes: 1100,
            live_frames: 2,
            live_bytes: 1100,
            sealed: None,
        };
        let loc1 = PackLoc::new(pid, 0).map_err(|e| e.to_string())?;
        let loc2 = PackLoc::new(pid, 8).map_err(|e| e.to_string())?;
        w.record_fetched_bodies(
            vec![
                FetchedBodyUpdate {
                    aid: Aid::new(aid2),
                    loc: loc1,
                    body_h: [1u8; 16],
                    bytes: 900,
                    mime_class: None,
                    extra: Some(r#"{"to":"Zed <z@ex>"}"#.to_owned()),
                },
                FetchedBodyUpdate {
                    aid: Aid::new(aid3),
                    loc: loc2,
                    body_h: [2u8; 16],
                    bytes: 200,
                    mime_class: None,
                    extra: Some(
                        r#"{"to":"Aaron <aa@ex>"}"#.to_owned(),
                    ),
                },
            ],
            Some(pm),
        )
        .map_err(|e| e.to_string())?;

        // Mark #2 ticked ('!'), #3 read ('R'); #1, #4 unread (' ').
        w.apply_marks(gid, vec![2], MarkOp::Tick)
            .map_err(|e| e.to_string())?;
        w.apply_marks(gid, vec![3], MarkOp::Read)
            .map_err(|e| e.to_string())?;
        w.shutdown().map_err(|e| e.to_string())?;

        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let (snap, slab) =
            ThreadSnapshot::build_filtered_with_headers(
                &reader,
                gid,
                1,
                ViewMode::Threaded,
                SortOrder::Date,
                &HashSet::new(),
                SnapshotFilter::all(),
                &HashSet::new(),
            )
            .map_err(|e| e.to_string())?;

        let artnums = |s: &ThreadSnapshot| -> Vec<u32> {
            s.entries().iter().map(|e| e.artnum).collect()
        };

        // 1. MostRecentDate descending in threaded mode:
        //    Thread 1 (max t=400) -> Thread 3 (300) -> Thread 2 (200)
        let mrd = snap
            .resort(
                2,
                &SortSpec {
                    key: SortKey::MostRecentDate,
                    reverse: false,
                    case_fold: true,
                    seed: 0,
                },
                Some(&slab),
                &reader,
                None,
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(artnums(&mrd.snapshot), vec![1, 4, 3, 2]);

        // 2. Author ascending: Alice (#2), Bob (#3), Charlie (#1->#4)
        let by_auth = snap
            .resort(
                3,
                &SortSpec {
                    key: SortKey::Author,
                    reverse: false,
                    case_fold: true,
                    seed: 0,
                },
                Some(&slab),
                &reader,
                None,
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(artnums(&by_auth.snapshot), vec![2, 3, 1, 4]);

        // 3. Lines ascending: 30 (#2), 80 (#3), 100 (#1->#4)
        let by_lines = snap
            .resort(
                4,
                &SortSpec {
                    key: SortKey::Lines,
                    reverse: false,
                    case_fold: true,
                    seed: 0,
                },
                Some(&slab),
                &reader,
                None,
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(artnums(&by_lines.snapshot), vec![2, 3, 1, 4]);

        // 4. Chars ascending: 200 (#3), 500 (#1->#4), 900 (#2)
        let by_chars = snap
            .resort(
                5,
                &SortSpec {
                    key: SortKey::Chars,
                    reverse: false,
                    case_fold: true,
                    seed: 0,
                },
                Some(&slab),
                &reader,
                None,
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(artnums(&by_chars.snapshot), vec![3, 1, 4, 2]);

        // 5. Recipient: Aaron (#3), Zed (#2), NULL (#1->#4) LAST!
        let by_rcpt = snap
            .resort(
                6,
                &SortSpec {
                    key: SortKey::Recipient,
                    reverse: false,
                    case_fold: true,
                    seed: 0,
                },
                Some(&slab),
                &reader,
                None,
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(artnums(&by_rcpt.snapshot), vec![3, 2, 1, 4]);
        assert_eq!(by_rcpt.unknown, 2);

        // 5b. Recipient reversed: Zed (#2), Aaron (#3), NULL last.
        let by_rcpt_rev = snap
            .resort(
                7,
                &SortSpec {
                    key: SortKey::Recipient,
                    reverse: true,
                    case_fold: true,
                    seed: 0,
                },
                Some(&slab),
                &reader,
                None,
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(artnums(&by_rcpt_rev.snapshot), vec![2, 3, 1, 4]);

        // 6. Newsgroups: "comp.a" (#1->#4, #3) < "comp.a,comp.b" (#2)
        let cp = reader
            .group_crosspost_names(gid, snap.epoch)
            .map_err(|e| e.to_string())?;
        let by_ng = snap
            .resort(
                8,
                &SortSpec {
                    key: SortKey::Newsgroups,
                    reverse: false,
                    case_fold: true,
                    seed: 0,
                },
                Some(&slab),
                &reader,
                Some(&cp),
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(artnums(&by_ng.snapshot), vec![1, 4, 3, 2]);

        // 7. Marks: ' ' (#1->#4) < '!' (#2) < 'R' (#3)
        let by_marks = snap
            .resort(
                9,
                &SortSpec {
                    key: SortKey::Marks,
                    reverse: false,
                    case_fold: true,
                    seed: 0,
                },
                Some(&slab),
                &reader,
                None,
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(artnums(&by_marks.snapshot), vec![1, 4, 2, 3]);

        // 8. Flat mode MostRecentNumber is ascending (1, 2, 3, 4).
        let (flat, flat_slab) =
            ThreadSnapshot::build_filtered_with_headers(
                &reader,
                gid,
                10,
                ViewMode::Flat,
                SortOrder::Date,
                &HashSet::new(),
                SnapshotFilter::all(),
                &HashSet::new(),
            )
            .map_err(|e| e.to_string())?;
        let flat_mrn = flat
            .resort(
                11,
                &SortSpec {
                    key: SortKey::MostRecentNumber,
                    reverse: false,
                    case_fold: true,
                    seed: 0,
                },
                Some(&flat_slab),
                &reader,
                None,
            )
            .map_err(|e| e.to_string())?;
        assert_eq!(artnums(&flat_mrn.snapshot), vec![1, 2, 3, 4]);

        // 9. Arbitrary-depth collapse + structural navigation.
        let mut collapsed = HashSet::new();
        collapsed.insert(snap.entries()[0].aid);
        let c_snap = snap.apply_collapse(12, &collapsed);
        assert_eq!(artnums(&c_snap), vec![1, 2, 3]);
        assert!(c_snap.entries()[0].is_collapsed());
        assert_ne!(
            c_snap.entries()[0].tflags & TFLAG_TREE_COLLAPSED,
            0
        );
        // Step sibling over collapsed root goes directly to #2.
        let step = crate::thread_step_sibling(&c_snap, 0, false, 1)
            .ok_or_else(|| "missing step".to_owned())?;
        assert_eq!(step.index, 1);
        assert_eq!(step.remaining, 0);
        // Expanded snapshot navigation: down -> up -> top.
        let down = crate::thread_step_down(&snap, 0, 1)
            .ok_or_else(|| "missing down".to_owned())?;
        assert_eq!(down.index, 1);
        assert_eq!(snap.entries()[down.index].artnum, 4);
        let up = crate::thread_step_up(&snap, 1, 1)
            .ok_or_else(|| "missing up".to_owned())?;
        assert_eq!(up.index, 0);
        let top = crate::thread_top_index(&snap, 1)
            .ok_or_else(|| "missing top".to_owned())?;
        assert_eq!(top.index, 0);

        if let Some(p) = db.parent() {
            let _ = std::fs::remove_dir_all(p);
        }
        Ok(())
    }
}
