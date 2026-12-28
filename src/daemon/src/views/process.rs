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

//! `view.process` RPC handler for session-scoped process marks.

use std::sync::Arc;

use nnus_proto::{
    RawFrame, RpcErrorCode, ViewProcessOpWire, ViewProcessParams,
    ViewProcessResult,
};
use nnus_thread::ThreadError;

use super::{
    lock_entry, map_match_field, resolve_wire_targets, to_i64_vec,
};
use crate::errors::{error_frame, response_frame};
use crate::state::DaemonState;

/// Handle `view.process`: mutate session-local `#` process marks and
/// their undo stack (single, range, subthread, regexp, series) in
/// view memory without writing SQLite.
pub(crate) async fn handle_view_process(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ViewProcessParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.process params: {err}"),
                );
            }
        };

    let Some(entry_arc) = state.views.get_owned(params.view, session)
    else {
        return error_frame(
            Some(id),
            RpcErrorCode::StaleView,
            format!("view {} is closed or invalid", params.view),
        );
    };

    let (snap, slab_opt) = {
        let g = lock_entry(&entry_arc);
        let Some(s) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (s, g.header_slab.clone())
    };

    // Header-scanning operations run on `spawn_blocking`.
    match params.op {
        ViewProcessOpWire::Regexp | ViewProcessOpWire::Match => {
            let Some(pattern) = params.pattern.clone() else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "pattern is required for regexp/match".to_owned(),
                );
            };
            let field = map_match_field(params.field);
            let store = state.store.clone();
            let snap_q = Arc::clone(&snap);
            let slab_q = slab_opt.clone();
            let res = tokio::task::spawn_blocking(move || {
                store.with_reader(|reader| {
                    snap_q
                        .match_field_regex_with_slab(
                            reader,
                            slab_q.as_deref(),
                            field,
                            &pattern,
                            true,
                        )
                        .map_err(|e| match e {
                            ThreadError::InvalidArg(m) => {
                                (RpcErrorCode::InvalidParams, m)
                            }
                            other => (
                                RpcErrorCode::StoreError,
                                other.to_string(),
                            ),
                        })
                })
            })
            .await;

            let mut hits = match res {
                Ok(Ok(v)) => v,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("view.process task failed: {err}"),
                    );
                }
            };

            let mut g = lock_entry(&entry_arc);
            if params.op == ViewProcessOpWire::Match {
                if params.backward {
                    hits.reverse();
                }
                let out = ViewProcessResult {
                    count: g.process.len(),
                    resolved: to_i64_vec(&hits),
                    stack_depth: g.process.stack_depth(),
                };
                return response_frame(id, &out, Vec::new());
            }
            if params.unmark {
                g.process.clear_many(&hits);
            } else {
                g.process.set_many(&hits);
            }
            let out = ViewProcessResult {
                count: g.process.len(),
                resolved: to_i64_vec(&hits),
                stack_depth: g.process.stack_depth(),
            };
            return response_frame(id, &out, Vec::new());
        }
        ViewProcessOpWire::Series
        | ViewProcessOpWire::Sparse
        | ViewProcessOpWire::SeriesAll => {
            let seeds: Vec<u32> = {
                let g = lock_entry(&entry_arc);
                match params.op {
                    ViewProcessOpWire::Series => params
                        .targets
                        .current
                        .and_then(|a| u32::try_from(a).ok())
                        .into_iter()
                        .collect(),
                    ViewProcessOpWire::Sparse => {
                        g.process.ordered_in_entries(snap.entries())
                    }
                    ViewProcessOpWire::SeriesAll => Vec::new(),
                    _ => Vec::new(),
                }
            };
            if params.op == ViewProcessOpWire::Sparse
                && seeds.is_empty()
            {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    "no articles marked with the process mark"
                        .to_owned(),
                );
            }
            let op = params.op;
            let store = state.store.clone();
            let snap_q = Arc::clone(&snap);
            let res = tokio::task::spawn_blocking(move || {
                store.with_reader(|reader| {
                    let hits = if op == ViewProcessOpWire::SeriesAll {
                        snap_q.all_series_ordered_aids(reader)
                    } else {
                        snap_q.series_aids(reader, &seeds)
                    };
                    hits.map_err(|e| {
                        (RpcErrorCode::StoreError, e.to_string())
                    })
                })
            })
            .await;

            let hits = match res {
                Ok(Ok(v)) => v,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("view.process series failed: {err}"),
                    );
                }
            };

            let mut g = lock_entry(&entry_arc);
            if params.op == ViewProcessOpWire::SeriesAll {
                g.process.replace(&hits);
            } else {
                g.process.set_many(&hits);
            }
            let out = ViewProcessResult {
                count: g.process.len(),
                resolved: to_i64_vec(&hits),
                stack_depth: g.process.stack_depth(),
            };
            return response_frame(id, &out, Vec::new());
        }
        _ => {}
    }

    // Pure in-memory session operations (zero SQLite I/O).
    let mut g = lock_entry(&entry_arc);
    let resolved: Vec<u32> = match params.op {
        ViewProcessOpWire::Set => {
            let (aids, _) = resolve_wire_targets(
                &snap,
                &params.targets,
                &g.process,
                false,
            );
            g.process.set_many(&aids);
            aids
        }
        ViewProcessOpWire::Clear => {
            let (aids, _) = resolve_wire_targets(
                &snap,
                &params.targets,
                &g.process,
                false,
            );
            g.process.clear_many(&aids);
            aids
        }
        ViewProcessOpWire::Toggle => {
            let (aids, _) = resolve_wire_targets(
                &snap,
                &params.targets,
                &g.process,
                false,
            );
            g.process.toggle_many(&aids);
            aids
        }
        ViewProcessOpWire::Invert => {
            let all = snap.all_aids(false);
            g.process.invert(&all);
            g.process.ordered_in_entries(snap.entries())
        }
        ViewProcessOpWire::All => {
            let all = snap.all_aids(false);
            g.process.set_many(&all);
            all
        }
        ViewProcessOpWire::None => {
            let prev = g.process.ordered_in_entries(snap.entries());
            g.process.clear();
            prev
        }
        ViewProcessOpWire::Push => {
            g.process.push_stack();
            g.process.ordered_in_entries(snap.entries())
        }
        ViewProcessOpWire::Pop => {
            let _ = g.process.pop_stack();
            g.process.ordered_in_entries(snap.entries())
        }
        ViewProcessOpWire::Kill => {
            let prev = g.process.ordered_in_entries(snap.entries());
            g.process.kill_stack();
            prev
        }
        ViewProcessOpWire::ThreadSet => {
            let aids = params
                .targets
                .current
                .and_then(|a| u32::try_from(a).ok())
                .map_or_else(Vec::new, |a| {
                    g.uncollapsed_snap.subthread_aids(a)
                });
            g.process.set_many(&aids);
            aids
        }
        ViewProcessOpWire::ThreadClear => {
            let aids = params
                .targets
                .current
                .and_then(|a| u32::try_from(a).ok())
                .map_or_else(Vec::new, |a| {
                    g.uncollapsed_snap.subthread_aids(a)
                });
            g.process.clear_many(&aids);
            aids
        }
        ViewProcessOpWire::List => {
            let (aids, _) = resolve_wire_targets(
                &snap,
                &params.targets,
                &g.process,
                false,
            );
            aids
        }
        ViewProcessOpWire::Regexp
        | ViewProcessOpWire::Match
        | ViewProcessOpWire::Series
        | ViewProcessOpWire::Sparse
        | ViewProcessOpWire::SeriesAll => Vec::new(),
    };

    let out = ViewProcessResult {
        count: g.process.len(),
        resolved: to_i64_vec(&resolved),
        stack_depth: g.process.stack_depth(),
    };
    response_frame(id, &out, Vec::new())
}
