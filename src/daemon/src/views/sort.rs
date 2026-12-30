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

//! `view.sort` RPC handler and sort-key formatting.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use nnus_proto::{
    RawFrame, RpcErrorCode, ViewSortByWire, ViewSortParams,
    ViewSortResult,
};
use nnus_thread::{SortKey, SortSpec};

use super::{lock_entry, visible_from_uncollapsed};
use crate::errors::{error_frame, map_store_err, response_frame};
use crate::state::DaemonState;

static RANDOM_SORT_SEQ: AtomicU64 = AtomicU64::new(1);

fn fresh_random_seed() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let seq = RANDOM_SORT_SEQ.fetch_add(1, Ordering::Relaxed);
    nanos ^ seq.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

fn format_sort_label(
    by: ViewSortByWire,
    reverse: bool,
    header: Option<&str>,
) -> String {
    if by == ViewSortByWire::Original {
        return String::new();
    }
    let rev = if reverse { " rev" } else { "" };
    match by {
        ViewSortByWire::Number => format!("number{rev}"),
        ViewSortByWire::MostRecentNumber => {
            format!("recent-num{rev}")
        }
        ViewSortByWire::Date => format!("date{rev}"),
        ViewSortByWire::MostRecentDate => format!("recent-date{rev}"),
        ViewSortByWire::Author => format!("author{rev}"),
        ViewSortByWire::Recipient => format!("recipient{rev}"),
        ViewSortByWire::Subject => format!("subject{rev}"),
        ViewSortByWire::Lines => format!("lines{rev}"),
        ViewSortByWire::Chars => format!("chars{rev}"),
        ViewSortByWire::Newsgroups => format!("newsgroups{rev}"),
        ViewSortByWire::Extra => {
            format!("extra:{}{rev}", header.unwrap_or(""))
        }
        ViewSortByWire::Marks => format!("marks{rev}"),
        ViewSortByWire::Random => format!("random{rev}"),
        ViewSortByWire::Original | ViewSortByWire::Score => {
            String::new()
        }
    }
}

/// Handle `view.sort` (`C-c C-s *` in-memory Summary sorting).
pub(crate) async fn handle_view_sort(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ViewSortParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.sort params: {err}"),
                );
            }
        };

    if params.by == ViewSortByWire::Score {
        return error_frame(
            Some(id),
            RpcErrorCode::Unsupported,
            "Sorting by score is not yet implemented".to_owned(),
        );
    }

    let extra_header = params
        .header
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if params.by == ViewSortByWire::Extra && extra_header.is_none() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "extra header name is required for view.sort by extra"
                .to_owned(),
        );
    }

    let Some(entry_arc) = state.views.get_owned(params.view, session)
    else {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} is closed or invalid", params.view),
        );
    };

    let (
        gid,
        mode,
        default_sort,
        uncollapsed,
        collapsed,
        slab_opt,
        cached_cp,
        next_ver,
    ) = {
        let g = lock_entry(&entry_arc);
        if g.ring.current_arc().is_none() {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        }
        (
            g.group_id,
            g.mode,
            g.default_sort,
            Arc::clone(&g.uncollapsed_snap),
            g.collapsed_aids.clone(),
            g.header_slab.clone(),
            g.crossposts.clone(),
            g.ring.current_version().saturating_add(1),
        )
    };

    let effective_reverse = if params.by == ViewSortByWire::Original {
        false
    } else {
        params.reverse
    };
    let sort_key = match params.by {
        ViewSortByWire::Number => SortKey::Number,
        ViewSortByWire::MostRecentNumber => SortKey::MostRecentNumber,
        ViewSortByWire::Date => SortKey::Date,
        ViewSortByWire::MostRecentDate => SortKey::MostRecentDate,
        ViewSortByWire::Author => SortKey::Author,
        ViewSortByWire::Recipient => SortKey::Recipient,
        ViewSortByWire::Subject => SortKey::Subject,
        ViewSortByWire::Lines => SortKey::Lines,
        ViewSortByWire::Chars => SortKey::Chars,
        ViewSortByWire::Newsgroups => SortKey::Newsgroups,
        ViewSortByWire::Extra => {
            SortKey::Extra(extra_header.clone().unwrap_or_default())
        }
        ViewSortByWire::Marks => SortKey::Marks,
        ViewSortByWire::Random => SortKey::Random,
        ViewSortByWire::Original | ViewSortByWire::Score => {
            SortKey::Original(default_sort)
        }
    };
    let spec = SortSpec {
        key: sort_key,
        reverse: effective_reverse,
        case_fold: params.case_fold,
        seed: params.seed.unwrap_or_else(fresh_random_seed),
    };
    let need_cp = params.by == ViewSortByWire::Newsgroups
        || (params.by == ViewSortByWire::Extra
            && extra_header.as_deref().is_some_and(|h| {
                h.eq_ignore_ascii_case("newsgroups")
            }));

    let store = state.store.clone();
    let spec_bg = spec.clone();

    let sorted = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            let cp_arc = if need_cp {
                match cached_cp {
                    Some(c) => Some(c),
                    None => {
                        let loaded = reader
                            .group_crosspost_names(
                                gid,
                                uncollapsed.epoch,
                            )
                            .map_err(map_store_err)?;
                        Some(Arc::new(loaded))
                    }
                }
            } else {
                cached_cp
            };
            let outcome = uncollapsed
                .resort(
                    next_ver,
                    &spec_bg,
                    slab_opt.as_deref(),
                    reader,
                    cp_arc.as_deref(),
                )
                .map_err(|e| {
                    (RpcErrorCode::StoreError, e.to_string())
                })?;
            let new_un = Arc::new(outcome.snapshot);
            let visible = visible_from_uncollapsed(
                &new_un, next_ver, mode, &collapsed,
            );
            Ok((new_un, visible, cp_arc, outcome.unknown))
        })
    })
    .await;

    let (new_un, visible, cp_arc, unknown) = match sorted {
        Ok(Ok(q)) => q,
        Ok(Err((code, msg))) => {
            return error_frame(Some(id), code, msg);
        }
        Err(err) => {
            return error_frame(
                Some(id),
                RpcErrorCode::InternalError,
                format!("view.sort task failed: {err}"),
            );
        }
    };

    let label = format_sort_label(
        params.by,
        effective_reverse,
        extra_header.as_deref(),
    );
    let res = {
        let mut g = lock_entry(&entry_arc);
        let ver = g.ring.current_version().saturating_add(1);
        g.sort_gen = g.sort_gen.saturating_add(1);
        if params.by == ViewSortByWire::Original {
            g.active_sort = None;
        } else {
            g.active_sort = Some(spec);
        }
        if g.limit_stack.is_empty() {
            g.base_snap = Arc::clone(&new_un);
            g.base_sort_gen = g.sort_gen;
        }
        g.uncollapsed_snap = Arc::clone(&new_un);
        if cp_arc.is_some() {
            g.crossposts = cp_arc;
        }
        let total = visible.len();
        let unread = visible.unread_count();
        let unseen = visible.unseen_count();
        g.ring.push_with_uncollapsed(ver, visible, new_un);
        ViewSortResult {
            snap: ver,
            total,
            unread,
            unseen,
            by: params.by,
            reverse: effective_reverse,
            label,
            unknown,
        }
    };
    response_frame(id, &res, Vec::new())
}
