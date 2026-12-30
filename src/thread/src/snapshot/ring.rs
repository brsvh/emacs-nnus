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

//! Two-version snapshot ring ([`ViewSnapRing`]) serving active
//! Summary views with lock-free live `mflags` overlays.

use std::sync::Arc;

use nnus_store::MarkAction;

use super::ThreadSnapshot;
use crate::ThreadError;

/// Two-version snapshot ring per open Summary view.
#[derive(Debug, Default)]
pub struct ViewSnapRing {
    current: Option<RingSlot>,
    previous: Option<RingSlot>,
}

/// Paired `(visible, uncollapsed)` thread snapshots retained for one
/// version in [`ViewSnapRing`].
pub type SnapshotPair = (Arc<ThreadSnapshot>, Arc<ThreadSnapshot>);

#[derive(Debug)]
struct RingSlot {
    snap: u64,
    snapshot: Arc<ThreadSnapshot>,
    uncollapsed: Arc<ThreadSnapshot>,
}

impl ViewSnapRing {
    /// Create an empty snapshot ring.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            current: None,
            previous: None,
        }
    }

    /// Push a newly built snapshot, evicting any version older than
    /// the previous snapshot.
    pub fn push(&mut self, snap: ThreadSnapshot) {
        let ver = snap.snap;
        self.push_with_version(ver, Arc::new(snap));
    }

    /// Push a shared snapshot using its internal version number,
    /// evicting any version older than the previous snapshot.
    pub fn push_arc(&mut self, snap: Arc<ThreadSnapshot>) {
        let ver = snap.snap;
        self.push_with_version(ver, snap);
    }

    /// Push a shared snapshot under an explicit monotonic `snap_ver`
    /// without cloning the underlying entry array (O(1) limit pop).
    pub fn push_with_version(
        &mut self,
        snap_ver: u64,
        snapshot: Arc<ThreadSnapshot>,
    ) {
        let uncollapsed = Arc::clone(&snapshot);
        self.push_with_uncollapsed(snap_ver, snapshot, uncollapsed);
    }

    /// Push a visible `snapshot` paired with its matching
    /// `uncollapsed` snapshot under `snap_ver` so `thread_meta`
    /// queries remain consistent for both current and previous ring
    /// slots.
    pub fn push_with_uncollapsed(
        &mut self,
        snap_ver: u64,
        snapshot: Arc<ThreadSnapshot>,
        uncollapsed: Arc<ThreadSnapshot>,
    ) {
        self.previous = self.current.take();
        self.current = Some(RingSlot {
            snap: snap_ver,
            snapshot,
            uncollapsed,
        });
    }

    /// Return the latest snapshot version, or `0` if empty.
    #[must_use]
    pub fn current_version(&self) -> u64 {
        self.current.as_ref().map_or(0, |s| s.snap)
    }

    /// Borrow the latest retained snapshot, if any.
    #[must_use]
    pub fn current_snapshot(&self) -> Option<&ThreadSnapshot> {
        self.current.as_ref().map(|s| s.snapshot.as_ref())
    }

    /// Clone a shared reference to the latest retained snapshot.
    #[must_use]
    pub fn current_arc(&self) -> Option<Arc<ThreadSnapshot>> {
        self.current.as_ref().map(|s| Arc::clone(&s.snapshot))
    }

    fn unique_arcs(&self) -> Vec<&Arc<ThreadSnapshot>> {
        fn push_unique<'a>(
            out: &mut Vec<&'a Arc<ThreadSnapshot>>,
            arc: &'a Arc<ThreadSnapshot>,
        ) {
            if !out.iter().any(|p| Arc::ptr_eq(p, arc)) {
                out.push(arc);
            }
        }
        let mut out: Vec<&Arc<ThreadSnapshot>> =
            Vec::with_capacity(4);
        if let Some(ref cur) = self.current {
            push_unique(&mut out, &cur.snapshot);
            push_unique(&mut out, &cur.uncollapsed);
        }
        if let Some(ref prev) = self.previous {
            push_unique(&mut out, &prev.snapshot);
            push_unique(&mut out, &prev.uncollapsed);
        }
        out
    }

    /// Update live `mflags` across every unique retained snapshot
    /// (both visible and paired uncollapsed) in the ring for
    /// `action`.
    pub fn apply_mflags_action(
        &self,
        aids: &[u32],
        action: MarkAction,
    ) {
        for snap in self.unique_arcs() {
            snap.apply_mflags_action(aids, action);
        }
    }

    /// Update live `mflags` across every unique retained snapshot
    /// (both visible and paired uncollapsed) in the ring using raw
    /// bit masks.
    pub fn apply_mflags_bits(
        &self,
        aids: &[u32],
        set_bits: u16,
        clear_bits: u16,
    ) {
        for snap in self.unique_arcs() {
            snap.apply_mflags_bits(aids, set_bits, clear_bits);
        }
    }

    /// Apply ephemeral article selection marks across every unique
    /// retained snapshot in the ring, returning the current
    /// snapshot's new `mflags` if `aid` is present.
    pub fn apply_selected_ephemeral(&self, aid: u32) -> Option<u16> {
        let cur_ptr = self.current.as_ref().map(|c| &c.snapshot);
        for snap in self.unique_arcs() {
            if cur_ptr.is_some_and(|c| Arc::ptr_eq(c, snap)) {
                continue;
            }
            let _ = snap.apply_selected_ephemeral(aid);
        }
        self.current.as_ref().and_then(|cur| {
            cur.snapshot.apply_selected_ephemeral(aid)
        })
    }

    /// Fetch snapshot version `snap`, returning
    /// [`ThreadError::SnapExpired`] if evicted.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError::SnapExpired`] when `snap` is neither
    /// the current nor previous retained version.
    pub fn get(
        &self,
        snap: u64,
    ) -> Result<&ThreadSnapshot, ThreadError> {
        if let Some(ref cur) = self.current
            && cur.snap == snap
        {
            return Ok(cur.snapshot.as_ref());
        }
        if let Some(ref prev) = self.previous
            && prev.snap == snap
        {
            return Ok(prev.snapshot.as_ref());
        }
        Err(ThreadError::SnapExpired {
            requested: snap,
            current: self.current_version(),
        })
    }

    /// Clone a shared reference to snapshot version `snap`, returning
    /// [`ThreadError::SnapExpired`] if evicted.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError::SnapExpired`] when `snap` is neither
    /// the current nor previous retained version.
    pub fn get_arc(
        &self,
        snap: u64,
    ) -> Result<Arc<ThreadSnapshot>, ThreadError> {
        self.get_pair(snap).map(|(vis, _)| vis)
    }

    /// Clone `(visible, uncollapsed)` shared snapshots for `snap`,
    /// returning [`ThreadError::SnapExpired`] if evicted.
    ///
    /// # Errors
    ///
    /// Returns [`ThreadError::SnapExpired`] when `snap` is neither
    /// the current nor previous retained version.
    pub fn get_pair(
        &self,
        snap: u64,
    ) -> Result<SnapshotPair, ThreadError> {
        if let Some(ref cur) = self.current
            && cur.snap == snap
        {
            return Ok((
                Arc::clone(&cur.snapshot),
                Arc::clone(&cur.uncollapsed),
            ));
        }
        if let Some(ref prev) = self.previous
            && prev.snap == snap
        {
            return Ok((
                Arc::clone(&prev.snapshot),
                Arc::clone(&prev.uncollapsed),
            ));
        }
        Err(ThreadError::SnapExpired {
            requested: snap,
            current: self.current_version(),
        })
    }
}
