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

//! NNTP overview range gap arithmetic and raw row conversion.

use std::collections::VecDeque;
use std::sync::Mutex;

use nnus_nntp::RawOverview;
use nnus_store::{OverviewFields, OverviewRow};
use roaring::RoaringBitmap;

pub(in crate::nntp) fn pop_next_group<T>(
    queue: &Mutex<VecDeque<T>>,
) -> Option<T> {
    let mut guard = queue.lock().ok()?;
    guard.pop_front()
}

pub(in crate::nntp) fn convert_raw_overview(
    group: &str,
    raw: RawOverview,
) -> Option<OverviewRow> {
    let subject = nnus_mime::decode_rfc2047_header(raw.subject);
    let from = nnus_mime::decode_rfc2047_header(raw.from);
    OverviewRow::from_fields(OverviewFields {
        group_name: group,
        num: raw.num,
        subject,
        author: from,
        date_raw: &raw.date,
        mid_raw: &raw.message_id,
        refs_raw: &raw.references,
        bytes: raw.bytes,
        lines: raw.lines,
    })
}

pub(in crate::nntp) fn chunk_range(
    lo: u32,
    hi: u32,
    batch: u32,
) -> Vec<(u32, u32)> {
    if lo == 0 || lo > hi {
        return Vec::new();
    }
    let step = batch.max(1);
    let mut out = Vec::new();
    let mut cur = lo;
    while cur <= hi {
        let end = cur.saturating_add(step - 1).min(hi);
        out.push((cur, end));
        if end == u32::MAX {
            break;
        }
        cur = end + 1;
    }
    out
}

pub(super) fn compute_missing_chunks(
    active_low: u64,
    active_high: u64,
    ov_low: Option<i64>,
    ov_high: i64,
    ov_synced: &RoaringBitmap,
    server_gone: &RoaringBitmap,
    batch: u32,
) -> Vec<(u32, u32)> {
    if active_high == 0 || active_low > active_high {
        return Vec::new();
    }
    let lo_u32 = active_low.max(1) as u32;
    let hi_u32 = active_high as u32;

    let mut out = Vec::new();

    if let Some(ol) = ov_low
        && ov_high >= ol
        && ov_high > 0
    {
        let gap_lo = (ol.max(1) as u32).max(lo_u32);
        let gap_hi = (ov_high as u32).min(hi_u32);
        if gap_lo <= gap_hi {
            out.extend(missing_in_span(
                gap_lo,
                gap_hi,
                ov_synced,
                server_gone,
                batch,
            ));
        }
    }

    let head_lo = if ov_high > 0 {
        ((ov_high as u32).saturating_add(1)).max(lo_u32)
    } else {
        lo_u32
    };
    if head_lo <= hi_u32 {
        out.extend(chunk_range(head_lo, hi_u32, batch));
    }

    out
}

pub(in crate::nntp) fn missing_in_span(
    lo: u32,
    hi: u32,
    ov_synced: &RoaringBitmap,
    server_gone: &RoaringBitmap,
    batch: u32,
) -> Vec<(u32, u32)> {
    if lo > hi {
        return Vec::new();
    }
    if ov_synced.is_empty() && server_gone.is_empty() {
        return chunk_range(lo, hi, batch);
    }
    let mut covered = RoaringBitmap::new();
    covered.insert_range(lo..=hi);
    covered -= ov_synced;
    covered -= server_gone;
    if covered.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut iter = covered.iter();
    let Some(mut run_start) = iter.next() else {
        return out;
    };
    let mut run_end = run_start;
    for n in iter {
        if n == run_end + 1 && (n - run_start + 1) <= batch {
            run_end = n;
        } else {
            out.push((run_start, run_end));
            run_start = n;
            run_end = n;
        }
    }
    out.push((run_start, run_end));
    out
}

pub(in crate::nntp) fn compress_nums_to_ranges(
    nums: &[u32],
    batch: u32,
) -> Vec<(u32, u32)> {
    if nums.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut run_start = nums[0];
    let mut run_end = nums[0];
    for &n in &nums[1..] {
        if n == run_end + 1 && (n - run_start + 1) <= batch {
            run_end = n;
        } else {
            out.push((run_start, run_end));
            run_start = n;
            run_end = n;
        }
    }
    out.push((run_start, run_end));
    out
}
