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

//! Live snapshot refresh and `view.grew` event broadcasting.

use std::collections::HashSet;
use std::sync::Arc;

use nnus_core::{Aid, GroupId};
use nnus_proto::{RpcErrorCode, ViewGrewEvent};
use nnus_thread::{SnapshotSpec, ThreadSnapshot};

use crate::state::DaemonState;

/// Query updated unread/ticked counts for `gid` on `spawn_blocking`
/// and broadcast `group.counts` plus `view.grew` notifications.
pub(crate) async fn notify_group_updated(
    state: &Arc<DaemonState>,
    gid: GroupId,
) {
    let specs = state.views.specs_for_group(gid);
    if specs.is_empty() {
        return;
    }

    for spec in specs {
        let store = state.store.clone();
        let prev_ver = spec.prev_ver;
        let next_ver = prev_ver.saturating_add(1);
        let prev_snap = Arc::clone(&spec.prev_snap);
        let active_sort = spec.active_sort.clone();
        let extras = spec.referred_aids.clone();
        let rebuilt = tokio::task::spawn_blocking(move || {
            store
                .with_reader(|reader| {
                    let empty_c = HashSet::new();
                    let (mut next, slab) =
                        ThreadSnapshot::build_with_headers(
                            reader,
                            &SnapshotSpec {
                                group_id: spec.group_id,
                                snap: next_ver,
                                mode: spec.mode,
                                sort: spec.sort,
                                collapsed_roots: &empty_c,
                                filter: spec.filter,
                                extra_aids: &extras,
                            },
                        )
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })?;
                    if let Some(ref sspec) = active_sort {
                        let res = next
                            .resort(
                                next_ver,
                                sspec,
                                Some(&slab),
                                reader,
                                None,
                            )
                            .map_err(|e| {
                                (
                                    RpcErrorCode::StoreError,
                                    e.to_string(),
                                )
                            })?;
                        next = res.snapshot;
                    }
                    let pending = next
                        .entries()
                        .iter()
                        .filter(|e| {
                            prev_snap
                                .index_of(Aid::new(i64::from(e.aid)))
                                .is_none()
                        })
                        .count();
                    Ok((next, slab, pending))
                })
                .ok()
        })
        .await;

        if let Ok(Some((next, slab, pending))) = rebuilt
            && (pending > 0 || next.len() != spec.prev_snap.len())
            && let Some(pushed_ver) = state.views.push_next_snapshot(
                spec.view_id,
                prev_ver,
                next,
                Some(Arc::new(slab)),
            )
        {
            state.events.emit_view_grew(ViewGrewEvent {
                view: spec.view_id,
                snap_next: pushed_ver,
                pending,
            });
        }
    }
}
