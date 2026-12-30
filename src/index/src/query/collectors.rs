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

//! Custom Tantivy fast-field collectors for bounded newest-N and
//! RoaringBitmap article-ID collection.

use std::sync::Arc;

use roaring::RoaringBitmap;
use tantivy::collector::{Collector, SegmentCollector};
use tantivy::columnar::Column;
use tantivy::{DocId, SegmentOrdinal, SegmentReader};

/// Fast-field collector gathering `(aid, date, score)` tuples with
/// optional inline bitmap filter and bounded top-K newest-first heap.
pub(super) struct BoundedAidCollector {
    pub(super) limit: usize,
    pub(super) include_filter: Option<Arc<RoaringBitmap>>,
    pub(super) exclude_filter: Option<Arc<RoaringBitmap>>,
    pub(super) with_scores: bool,
}

pub(super) struct BoundedAidSegmentCollector {
    aid_col: Column<u64>,
    date_col: Column<i64>,
    pub(super) limit: usize,
    pub(super) include_filter: Option<Arc<RoaringBitmap>>,
    pub(super) exclude_filter: Option<Arc<RoaringBitmap>>,
    with_scores: bool,
    items: Vec<(i64, u32, f32)>,
    total: usize,
}

impl Collector for BoundedAidCollector {
    type Fruit = (Vec<(u32, i64, f32)>, usize);
    type Child = BoundedAidSegmentCollector;

    fn for_segment(
        &self,
        _segment_local_id: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let aid_col = reader.fast_fields().u64("aid")?;
        let date_col = reader.fast_fields().i64("date")?;
        Ok(BoundedAidSegmentCollector {
            aid_col,
            date_col,
            limit: self.limit,
            include_filter: self.include_filter.clone(),
            exclude_filter: self.exclude_filter.clone(),
            with_scores: self.with_scores,
            items: Vec::with_capacity(self.limit.min(8_192)),
            total: 0,
        })
    }

    fn requires_scoring(&self) -> bool {
        self.with_scores
    }

    fn merge_fruits(
        &self,
        segment_fruits: Vec<Self::Fruit>,
    ) -> tantivy::Result<Self::Fruit> {
        let mut total = 0usize;
        let mut combined: Vec<(i64, u32, f32)> = Vec::new();
        for (items, seg_total) in segment_fruits {
            total = total.saturating_add(seg_total);
            combined.reserve(items.len());
            for (aid, date, score) in items {
                combined.push((date, aid, score));
            }
        }
        top_k_newest(&mut combined, self.limit);
        let out: Vec<(u32, i64, f32)> =
            combined.into_iter().map(|(d, a, s)| (a, d, s)).collect();
        Ok((out, total))
    }
}

impl SegmentCollector for BoundedAidSegmentCollector {
    type Fruit = (Vec<(u32, i64, f32)>, usize);

    fn collect(&mut self, doc: DocId, score: tantivy::Score) {
        let Some(aid_u64) = self.aid_col.first(doc) else {
            return;
        };
        let Ok(aid) = u32::try_from(aid_u64) else {
            return;
        };
        if let Some(ref inc) = self.include_filter
            && !inc.contains(aid)
        {
            return;
        }
        if let Some(ref exc) = self.exclude_filter
            && exc.contains(aid)
        {
            return;
        }
        let date = self.date_col.first(doc).unwrap_or(0);
        let sc = if self.with_scores { score } else { 0.0 };
        self.total += 1;
        if self.limit > 0 {
            self.items.push((date, aid, sc));
            // Periodically trim very large segments to bound peak RAM
            // while avoiding O(N log K) per-doc heap sift-downs.
            if self.items.len()
                >= self.limit.saturating_mul(8).max(65_536)
            {
                trim_to_top_k(&mut self.items, self.limit);
            }
        }
    }

    fn harvest(mut self) -> Self::Fruit {
        trim_to_top_k(&mut self.items, self.limit);
        let out: Vec<(u32, i64, f32)> = self
            .items
            .into_iter()
            .map(|(d, a, s)| (a, d, s))
            .collect();
        (out, self.total)
    }
}

fn trim_to_top_k(items: &mut Vec<(i64, u32, f32)>, limit: usize) {
    if limit == 0 {
        items.clear();
        return;
    }
    if items.len() > limit {
        items.select_nth_unstable_by(limit, |a, b| {
            b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1))
        });
        items.truncate(limit);
    }
}

fn top_k_newest(items: &mut Vec<(i64, u32, f32)>, limit: usize) {
    trim_to_top_k(items, limit);
    items.sort_unstable_by(|a, b| {
        b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1))
    });
}

/// Fast-field collector gathering all matching `aid`s into a
/// [`RoaringBitmap`] together with `(aid, date, score)` tuples.
pub(super) struct BitmapAidCollector {
    pub(super) within: Option<Arc<RoaringBitmap>>,
    pub(super) with_scores: bool,
}

pub(super) struct BitmapAidSegmentCollector {
    aid_col: Column<u64>,
    date_col: Column<i64>,
    within: Option<Arc<RoaringBitmap>>,
    with_scores: bool,
    bitmap: RoaringBitmap,
    dates: Vec<(u32, i64, f32)>,
}

impl Collector for BitmapAidCollector {
    type Fruit = (RoaringBitmap, Vec<(u32, i64, f32)>);
    type Child = BitmapAidSegmentCollector;

    fn for_segment(
        &self,
        _segment_local_id: SegmentOrdinal,
        reader: &SegmentReader,
    ) -> tantivy::Result<Self::Child> {
        let aid_col = reader.fast_fields().u64("aid")?;
        let date_col = reader.fast_fields().i64("date")?;
        Ok(BitmapAidSegmentCollector {
            aid_col,
            date_col,
            within: self.within.clone(),
            with_scores: self.with_scores,
            bitmap: RoaringBitmap::new(),
            dates: Vec::new(),
        })
    }

    fn requires_scoring(&self) -> bool {
        self.with_scores
    }

    fn merge_fruits(
        &self,
        segment_fruits: Vec<Self::Fruit>,
    ) -> tantivy::Result<Self::Fruit> {
        let mut bitmap = RoaringBitmap::new();
        let mut dates = Vec::new();
        for (bm, mut ds) in segment_fruits {
            bitmap |= bm;
            dates.append(&mut ds);
        }
        Ok((bitmap, dates))
    }
}

impl SegmentCollector for BitmapAidSegmentCollector {
    type Fruit = (RoaringBitmap, Vec<(u32, i64, f32)>);

    fn collect(&mut self, doc: DocId, score: tantivy::Score) {
        let Some(aid_u64) = self.aid_col.first(doc) else {
            return;
        };
        let Ok(aid) = u32::try_from(aid_u64) else {
            return;
        };
        if let Some(ref w) = self.within
            && !w.contains(aid)
        {
            return;
        }
        let sc = if self.with_scores { score } else { 0.0 };
        if self.bitmap.insert(aid) {
            let date = self.date_col.first(doc).unwrap_or(0);
            self.dates.push((aid, date, sc));
        }
    }

    fn harvest(self) -> Self::Fruit {
        (self.bitmap, self.dates)
    }
}
