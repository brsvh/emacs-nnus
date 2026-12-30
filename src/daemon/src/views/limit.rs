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

//! `view.limit.push` and `view.limit.pop` RPC handlers.
//!
//! Maintains each Summary view's reversible limit stack
//! (`LimitFrame`s) without mutating underlying SQLite state:
//!
//! - Pushing a filter narrows the visible `HeaderSlab` snapshot and
//!   re-evaluates thread visibility while preserving active sort
//!   order and folded subthreads.
//! - Popping restores the previous `LimitFrame` in O(1) time.
//! - Body/header full-text limits (`/ b`, `/ h`) delegate to the
//!   local Tantivy index on `spawn_blocking` and report unindexed
//!   body counts transparently without triggering remote fetches.

use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{SystemTime, UNIX_EPOCH};

use nnus_core::GroupId;
use nnus_proto::{
    RawFrame, RpcErrorCode, TargetsWire, ViewLimitOpWire,
    ViewLimitPopParams, ViewLimitPushParams, ViewLimitResult,
};
use nnus_thread::{
    HeaderLimitField, HeaderSlab, MFLAG_DORMANT, MFLAG_REPLIED,
    MFLAG_UNSEEN, ProcessMarkState, SortKey, SortSpec, ThreadError,
    ThreadSnapshot, eval_age_limit, eval_display_predicate,
    eval_exclude_childless_dormant, eval_header_regex_limit,
    eval_include_dormant, eval_include_thread, eval_marks_limit,
    eval_singletons_limit, eval_unread_limit,
};
use serde_json::json;

use super::limit_insert::{
    handle_limit_index_search, handle_limit_insert_new,
    handle_limit_insert_old, handle_limit_persistent,
};
use super::{
    CrosspostCache, LimitFrame, ViewEntry, lock_entry,
    resolve_wire_targets, visible_from_uncollapsed,
};
use crate::errors::{
    error_frame, error_frame_with_data, map_store_err, response_frame,
};
use crate::state::{DaemonState, StoreHandles};

/// Format a concise human-readable badge label (e.g. `!/s patch`)
/// describing a pushed limit operation for the Summary header line.
pub(super) fn format_limit_label(
    params: &ViewLimitPushParams,
) -> String {
    let neg = if params.exclude { "!" } else { "" };
    match params.op {
        ViewLimitOpWire::Subject => {
            format!(
                "{neg}/s {}",
                params.pattern.as_deref().unwrap_or("")
            )
        }
        ViewLimitOpWire::Author => {
            format!(
                "{neg}/a {}",
                params.pattern.as_deref().unwrap_or("")
            )
        }
        ViewLimitOpWire::Address => {
            format!(
                "{neg}/A {}",
                params.pattern.as_deref().unwrap_or("")
            )
        }
        ViewLimitOpWire::Recipient => {
            format!(
                "{neg}/R {}",
                params.pattern.as_deref().unwrap_or("")
            )
        }
        ViewLimitOpWire::Extra => format!(
            "{neg}/x {}:{}",
            params.header.as_deref().unwrap_or(""),
            params.pattern.as_deref().unwrap_or("")
        ),
        ViewLimitOpWire::Unread => {
            if params.strict {
                "strict /u".to_owned()
            } else {
                "/u".to_owned()
            }
        }
        ViewLimitOpWire::Marks => {
            format!(
                "{neg}/m {}",
                params.marks.as_deref().unwrap_or("")
            )
        }
        ViewLimitOpWire::Age => {
            let d = params.days.unwrap_or(1);
            if params.younger {
                format!("/t <{d}d")
            } else {
                format!("/t >={d}d")
            }
        }
        ViewLimitOpWire::Articles => "/n".to_owned(),
        ViewLimitOpWire::Unseen => "/.".to_owned(),
        ViewLimitOpWire::Replied => format!("{neg}/r"),
        ViewLimitOpWire::Singletons => format!("{neg}/S"),
        ViewLimitOpWire::ExcludeDormant => "/d".to_owned(),
        ViewLimitOpWire::IncludeDormant => "/D".to_owned(),
        ViewLimitOpWire::ExcludeChildlessDormant => "/c".to_owned(),
        ViewLimitOpWire::IncludeThread => {
            if params.thread_only {
                "!/T".to_owned()
            } else {
                "/T".to_owned()
            }
        }
        ViewLimitOpWire::DisplayPredicate => "/p".to_owned(),
        ViewLimitOpWire::InsertOld => "/o".to_owned(),
        ViewLimitOpWire::InsertNew => "/N".to_owned(),
        ViewLimitOpWire::Persistent => "/*".to_owned(),
        ViewLimitOpWire::IncludePersistent => "Yc".to_owned(),
        ViewLimitOpWire::Body => {
            format!(
                "{neg}/b {}",
                params.pattern.as_deref().unwrap_or("")
            )
        }
        ViewLimitOpWire::Headers => {
            format!(
                "{neg}/h {}",
                params.pattern.as_deref().unwrap_or("")
            )
        }
    }
}

fn utc_midnight_cutoff(days: i64) -> i64 {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    let today_midnight = now - now.rem_euclid(86_400);
    today_midnight
        .saturating_sub(days.saturating_sub(1).saturating_mul(86_400))
}

/// Build a `ViewLimitResult` payload for a no-op limit operation
/// without advancing the snapshot version.
pub(super) fn unchanged_limit_result(
    snap: &ThreadSnapshot,
    snap_ver: u64,
    depth: usize,
    label: String,
    process_count: u64,
) -> ViewLimitResult {
    ViewLimitResult {
        snap: snap_ver,
        total: snap.len(),
        unread: snap.unread_count(),
        unseen: snap.unseen_count(),
        removed: 0,
        depth,
        label,
        unknown: 0,
        process_count,
        prompt_needed: false,
        available: 0,
        changed: false,
        job: None,
        partial: false,
        unindexed: 0,
    }
}

struct LimitEvalInput {
    op: ViewLimitOpWire,
    gid: GroupId,
    next_ver: u64,
    cur_snap: Arc<ThreadSnapshot>,
    base_snap: Arc<ThreadSnapshot>,
    slab_opt: Option<Arc<HeaderSlab>>,
    proc_clone: ProcessMarkState,
    pattern: String,
    header_name: String,
    marks_str: String,
    exclude: bool,
    case_fold: bool,
    strict: bool,
    younger: bool,
    cutoff: i64,
    targets: TargetsWire,
    thread_only: bool,
    pred_override: Option<serde_json::Value>,
    store: StoreHandles,
}

enum LimitEvalResult {
    Push {
        next: ThreadSnapshot,
        unknown: usize,
        consume_process: bool,
    },
    NoChange,
    Err {
        code: RpcErrorCode,
        msg: String,
        data: Option<serde_json::Value>,
    },
}

/// Handle `view.limit.push` (all Summary `/` narrowing and widening
/// operations).
pub(crate) async fn handle_view_limit_push(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ViewLimitPushParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.limit.push params: {err}"),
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

    match params.op {
        ViewLimitOpWire::InsertOld => {
            return handle_limit_insert_old(
                id, &params, &entry_arc, state,
            )
            .await;
        }
        ViewLimitOpWire::InsertNew => {
            return handle_limit_insert_new(
                id, &params, &entry_arc, state,
            )
            .await;
        }
        ViewLimitOpWire::Persistent => {
            return handle_limit_persistent(
                id, &params, &entry_arc, state, false,
            )
            .await;
        }
        ViewLimitOpWire::IncludePersistent => {
            return handle_limit_persistent(
                id, &params, &entry_arc, state, true,
            )
            .await;
        }
        ViewLimitOpWire::Body | ViewLimitOpWire::Headers => {
            return handle_limit_index_search(
                id, &params, &entry_arc, state,
            )
            .await;
        }
        _ => {}
    }

    let (
        gid,
        cur_snap,
        cur_ver,
        base_snap,
        prev_total,
        slab_opt,
        proc_clone,
        depth,
        top_label,
    ) = {
        let g = lock_entry(&entry_arc);
        let Some(vis) = g.ring.current_snapshot() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        (
            g.group_id,
            Arc::clone(&g.uncollapsed_snap),
            g.ring.current_version(),
            Arc::clone(&g.base_snap),
            vis.len(),
            g.header_slab.clone(),
            g.process.clone(),
            g.limit_stack.len(),
            g.limit_stack
                .last()
                .map(|f| f.label.clone())
                .unwrap_or_default(),
        )
    };

    if is_empty_regex_limit(&params) {
        let res = unchanged_limit_result(
            &cur_snap,
            cur_ver,
            depth,
            top_label,
            proc_clone.len(),
        );
        return response_frame(id, &res, Vec::new());
    }

    let label = format_limit_label(&params);
    let days = params.days.unwrap_or(1);
    let inp = LimitEvalInput {
        op: params.op,
        gid,
        next_ver: cur_ver.saturating_add(1),
        cur_snap,
        base_snap,
        slab_opt,
        proc_clone,
        pattern: params.pattern.unwrap_or_default(),
        header_name: params.header.unwrap_or_default(),
        marks_str: params.marks.unwrap_or_default(),
        exclude: params.exclude,
        case_fold: params.case_fold,
        strict: params.strict,
        younger: params.younger,
        cutoff: params
            .cutoff
            .unwrap_or_else(|| utc_midnight_cutoff(days)),
        targets: params.targets,
        thread_only: params.thread_only,
        pred_override: params.predicate,
        store: state.store.clone(),
    };

    match tokio::task::spawn_blocking(move || eval_limit_op(inp))
        .await
    {
        Ok(res) => commit_limit_push(
            id,
            &entry_arc,
            params.view,
            prev_total,
            label,
            res,
        ),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("view.limit.push task failed: {err}"),
        ),
    }
}

fn is_empty_regex_limit(params: &ViewLimitPushParams) -> bool {
    matches!(
        params.op,
        ViewLimitOpWire::Subject
            | ViewLimitOpWire::Author
            | ViewLimitOpWire::Address
            | ViewLimitOpWire::Recipient
            | ViewLimitOpWire::Extra
    ) && params.pattern.as_deref().unwrap_or("").is_empty()
}

fn eval_limit_op(inp: LimitEvalInput) -> LimitEvalResult {
    let empty: HashSet<u32> = HashSet::new();
    let push_cur = |mask: &[bool], consume_process: bool| {
        LimitEvalResult::Push {
            next: inp.cur_snap.derive_subset(
                inp.next_ver,
                mask,
                &empty,
            ),
            unknown: 0,
            consume_process,
        }
    };
    match inp.op {
        ViewLimitOpWire::Subject
        | ViewLimitOpWire::Author
        | ViewLimitOpWire::Address
        | ViewLimitOpWire::Recipient
        | ViewLimitOpWire::Extra => eval_header_limit(&inp, &empty),
        ViewLimitOpWire::Unread => {
            let mask = eval_unread_limit(&inp.cur_snap, inp.strict);
            push_cur(&mask, false)
        }
        ViewLimitOpWire::Marks => {
            let mask = eval_marks_limit(
                &inp.cur_snap,
                &inp.proc_clone,
                &inp.marks_str,
                inp.exclude,
            );
            push_cur(&mask, false)
        }
        ViewLimitOpWire::Age => {
            let mask = eval_age_limit(
                &inp.cur_snap,
                inp.cutoff,
                inp.younger,
            );
            push_cur(&mask, false)
        }
        ViewLimitOpWire::Articles => {
            let (aids, _) = resolve_wire_targets(
                &inp.cur_snap,
                &inp.targets,
                &inp.proc_clone,
                false,
            );
            let keep: HashSet<u32> = aids.into_iter().collect();
            let mask: Vec<bool> = inp
                .cur_snap
                .entries()
                .iter()
                .map(|e| keep.contains(&e.aid))
                .collect();
            push_cur(&mask, true)
        }
        ViewLimitOpWire::Unseen => {
            let mask: Vec<bool> = (0..inp.cur_snap.len())
                .map(|i| {
                    (inp.cur_snap.mflags_at(i) & MFLAG_UNSEEN) != 0
                })
                .collect();
            push_cur(&mask, false)
        }
        ViewLimitOpWire::Replied => {
            let mask: Vec<bool> = (0..inp.cur_snap.len())
                .map(|i| {
                    let hit = (inp.cur_snap.mflags_at(i)
                        & MFLAG_REPLIED)
                        != 0;
                    if inp.exclude { !hit } else { hit }
                })
                .collect();
            push_cur(&mask, false)
        }
        ViewLimitOpWire::Singletons => {
            let mask =
                eval_singletons_limit(&inp.cur_snap, inp.exclude);
            if !mask.iter().any(|&b| b) {
                LimitEvalResult::NoChange
            } else {
                push_cur(&mask, false)
            }
        }
        ViewLimitOpWire::ExcludeDormant => {
            let mask: Vec<bool> = (0..inp.cur_snap.len())
                .map(|i| {
                    (inp.cur_snap.mflags_at(i) & MFLAG_DORMANT) == 0
                })
                .collect();
            push_cur(&mask, false)
        }
        ViewLimitOpWire::IncludeDormant => {
            let Some(mask) =
                eval_include_dormant(&inp.base_snap, &inp.cur_snap)
            else {
                return LimitEvalResult::Err {
                    code: RpcErrorCode::NotFound,
                    msg:
                        "There are no dormant articles in this group"
                            .to_owned(),
                    data: None,
                };
            };
            LimitEvalResult::Push {
                next: inp.base_snap.derive_subset(
                    inp.next_ver,
                    &mask,
                    &empty,
                ),
                unknown: 0,
                consume_process: false,
            }
        }
        ViewLimitOpWire::ExcludeChildlessDormant => {
            let mask = eval_exclude_childless_dormant(&inp.cur_snap);
            push_cur(&mask, false)
        }
        ViewLimitOpWire::IncludeThread => {
            eval_include_thread_limit(&inp, &empty)
        }
        ViewLimitOpWire::DisplayPredicate => {
            eval_display_predicate_limit(&inp, &empty)
        }
        ViewLimitOpWire::InsertOld
        | ViewLimitOpWire::InsertNew
        | ViewLimitOpWire::Persistent
        | ViewLimitOpWire::IncludePersistent
        | ViewLimitOpWire::Body
        | ViewLimitOpWire::Headers => LimitEvalResult::NoChange,
    }
}

fn eval_header_limit(
    inp: &LimitEvalInput,
    empty: &HashSet<u32>,
) -> LimitEvalResult {
    let field = match inp.op {
        ViewLimitOpWire::Subject => HeaderLimitField::Subject,
        ViewLimitOpWire::Author => HeaderLimitField::Author,
        ViewLimitOpWire::Address => HeaderLimitField::Address,
        ViewLimitOpWire::Recipient => HeaderLimitField::Recipient,
        ViewLimitOpWire::Extra => {
            if inp.header_name.trim().is_empty() {
                return LimitEvalResult::Err {
                    code: RpcErrorCode::InvalidParams,
                    msg: "extra header name is required".to_owned(),
                    data: None,
                };
            }
            HeaderLimitField::Extra(inp.header_name.trim().to_owned())
        }
        _ => HeaderLimitField::Subject,
    };
    let outcome = inp.store.with_reader(|r| {
        eval_header_regex_limit(
            &inp.cur_snap,
            r,
            inp.slab_opt.as_deref(),
            &field,
            &inp.pattern,
            inp.exclude,
            inp.case_fold,
        )
        .map_err(|e| match e {
            ThreadError::InvalidArg(m) => {
                (RpcErrorCode::InvalidParams, m)
            }
            other => (RpcErrorCode::StoreError, other.to_string()),
        })
    });
    let out = match outcome {
        Ok(v) => v,
        Err((code, msg)) => {
            return LimitEvalResult::Err {
                code,
                msg,
                data: None,
            };
        }
    };
    if !inp.exclude && out.matched == 0 {
        return LimitEvalResult::Err {
            code: RpcErrorCode::NotFound,
            msg: format!("Found no matches for \"{}\"", inp.pattern),
            data: Some(json!({ "unknown": out.unknown })),
        };
    }
    let next = inp.cur_snap.derive_subset(
        inp.next_ver,
        &out.keep_mask,
        empty,
    );
    LimitEvalResult::Push {
        next,
        unknown: out.unknown,
        consume_process: false,
    }
}

fn eval_include_thread_limit(
    inp: &LimitEvalInput,
    empty: &HashSet<u32>,
) -> LimitEvalResult {
    let Some(cur_aid) =
        inp.targets.current.and_then(|a| u32::try_from(a).ok())
    else {
        return LimitEvalResult::Err {
            code: RpcErrorCode::InvalidParams,
            msg: "include-thread requires targets.current".to_owned(),
            data: None,
        };
    };
    let res = inp.store.with_reader(|r| {
        eval_include_thread(
            &inp.base_snap,
            &inp.cur_snap,
            inp.slab_opt.as_deref(),
            r,
            cur_aid,
            inp.thread_only,
        )
        .map_err(|e| match e {
            ThreadError::InvalidArg(m) => (RpcErrorCode::NotFound, m),
            other => (RpcErrorCode::StoreError, other.to_string()),
        })
    });
    match res {
        Ok(mask) => LimitEvalResult::Push {
            next: inp.base_snap.derive_subset(
                inp.next_ver,
                &mask,
                empty,
            ),
            unknown: 0,
            consume_process: false,
        },
        Err((code, msg)) => LimitEvalResult::Err {
            code,
            msg,
            data: None,
        },
    }
}

fn eval_display_predicate_limit(
    inp: &LimitEvalInput,
    empty: &HashSet<u32>,
) -> LimitEvalResult {
    let pred_val = if let Some(ref p) = inp.pred_override {
        p.clone()
    } else {
        let raw_opt = match inp.store.with_reader(|r| {
            r.group_params(inp.gid).map_err(map_store_err)
        }) {
            Ok(v) => v,
            Err((code, msg)) => {
                return LimitEvalResult::Err {
                    code,
                    msg,
                    data: None,
                };
            }
        };
        let parsed = raw_opt
            .as_deref()
            .and_then(|s| {
                serde_json::from_str::<serde_json::Value>(s).ok()
            })
            .and_then(|v| v.get("display").cloned());
        let Some(p) = parsed else {
            return LimitEvalResult::Err {
                code: RpcErrorCode::NotFound,
                msg: "There is no 'display' group parameter"
                    .to_owned(),
                data: None,
            };
        };
        p
    };
    match eval_display_predicate(&inp.base_snap, &pred_val) {
        Ok(mask) => LimitEvalResult::Push {
            next: inp.base_snap.derive_subset(
                inp.next_ver,
                &mask,
                empty,
            ),
            unknown: 0,
            consume_process: false,
        },
        Err(e) => LimitEvalResult::Err {
            code: RpcErrorCode::InvalidParams,
            msg: e.to_string(),
            data: None,
        },
    }
}

fn commit_limit_push(
    id: u64,
    entry_arc: &StdMutex<ViewEntry>,
    view_id: u64,
    prev_total: usize,
    label: String,
    computed: LimitEvalResult,
) -> RawFrame {
    match computed {
        LimitEvalResult::Push {
            mut next,
            unknown,
            consume_process,
        } => {
            let mut g = lock_entry(entry_arc);
            if g.ring.current_arc().is_none() {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StaleView,
                    format!("view {view_id} has no active snapshot"),
                );
            }
            if consume_process {
                g.process.consume();
            }
            let ver = g.ring.current_version().saturating_add(1);
            next.snap = ver;
            let prev_uncollapsed = Arc::clone(&g.uncollapsed_snap);
            let next_un = Arc::new(next);
            let visible = visible_from_uncollapsed(
                &next_un,
                ver,
                g.mode,
                &g.collapsed_aids,
            );
            let new_total = visible.len();
            let unread = visible.unread_count();
            let unseen = visible.unseen_count();
            let sgen = g.sort_gen;
            g.limit_stack.push(LimitFrame {
                prev_uncollapsed,
                sort_gen: sgen,
                label: label.clone(),
            });
            g.uncollapsed_snap = Arc::clone(&next_un);
            g.ring.push_with_uncollapsed(ver, visible, next_un);
            let res = ViewLimitResult {
                snap: ver,
                total: new_total,
                unread,
                unseen,
                removed: prev_total as i64 - new_total as i64,
                depth: g.limit_stack.len(),
                label,
                unknown,
                process_count: g.process.len(),
                prompt_needed: false,
                available: 0,
                changed: true,
                job: None,
                partial: false,
                unindexed: 0,
            };
            response_frame(id, &res, Vec::new())
        }
        LimitEvalResult::NoChange => {
            let g = lock_entry(entry_arc);
            let Some(cur) = g.ring.current_snapshot() else {
                return error_frame(
                    Some(id),
                    RpcErrorCode::StaleView,
                    format!("view {view_id} has no active snapshot"),
                );
            };
            let res = unchanged_limit_result(
                cur,
                g.ring.current_version(),
                g.limit_stack.len(),
                g.limit_stack
                    .last()
                    .map(|f| f.label.clone())
                    .unwrap_or_default(),
                g.process.len(),
            );
            response_frame(id, &res, Vec::new())
        }
        LimitEvalResult::Err { code, msg, data } => {
            error_frame_with_data(Some(id), code, msg, data)
        }
    }
}

/// Handle `view.limit.pop` (`/ w` and `C-u / w`) in O(1) time when
/// no intervening sort changed the sort generation.
pub(crate) async fn handle_view_limit_pop(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ViewLimitPopParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.limit.pop params: {err}"),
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

    enum PopPlan {
        Fast(ViewLimitResult),
        Err(RpcErrorCode, String),
        ResortNeeded {
            target_uncollapsed: Arc<ThreadSnapshot>,
            spec: SortSpec,
            slab: Option<Arc<HeaderSlab>>,
            crossposts: Option<CrosspostCache>,
            prev_total: usize,
            depth: usize,
            label: String,
            pop_all: bool,
        },
    }

    let plan = {
        let mut g = lock_entry(&entry_arc);
        let Some(cur) = g.ring.current_arc() else {
            return error_frame(
                Some(id),
                RpcErrorCode::StaleView,
                format!(
                    "view {} has no active snapshot",
                    params.view
                ),
            );
        };
        let prev_total = cur.len();

        let popped = if params.all {
            if g.limit_stack.is_empty() {
                let res = unchanged_limit_result(
                    &cur,
                    g.ring.current_version(),
                    0,
                    String::new(),
                    g.process.len(),
                );
                return response_frame(id, &res, Vec::new());
            }
            g.limit_stack.clear();
            Some((
                Arc::clone(&g.base_snap),
                g.base_sort_gen,
                String::new(),
            ))
        } else {
            g.limit_stack.pop().map(|frame| {
                let lbl = g
                    .limit_stack
                    .last()
                    .map(|f| f.label.clone())
                    .unwrap_or_default();
                (frame.prev_uncollapsed, frame.sort_gen, lbl)
            })
        };

        match popped {
            None => PopPlan::Err(
                RpcErrorCode::NotFound,
                "No limit to pop".to_owned(),
            ),
            Some((target_un, frame_sgen, label)) => {
                if frame_sgen != g.sort_gen {
                    let spec =
                        g.active_sort.clone().unwrap_or_else(|| {
                            SortSpec {
                                key: SortKey::Original(
                                    g.default_sort,
                                ),
                                reverse: false,
                                case_fold: true,
                                seed: 0,
                            }
                        });
                    PopPlan::ResortNeeded {
                        target_uncollapsed: target_un,
                        spec,
                        slab: g.header_slab.clone(),
                        crossposts: g.crossposts.clone(),
                        prev_total,
                        depth: g.limit_stack.len(),
                        label,
                        pop_all: params.all,
                    }
                } else {
                    let ver =
                        g.ring.current_version().saturating_add(1);
                    g.uncollapsed_snap = Arc::clone(&target_un);
                    let visible = visible_from_uncollapsed(
                        &target_un,
                        ver,
                        g.mode,
                        &g.collapsed_aids,
                    );
                    let new_total = visible.len();
                    let unread = visible.unread_count();
                    let unseen = visible.unseen_count();
                    let depth = g.limit_stack.len();
                    g.ring.push_with_uncollapsed(
                        ver,
                        visible,
                        Arc::clone(&target_un),
                    );
                    PopPlan::Fast(ViewLimitResult {
                        snap: ver,
                        total: new_total,
                        unread,
                        unseen,
                        removed: prev_total as i64 - new_total as i64,
                        depth,
                        label,
                        unknown: 0,
                        process_count: g.process.len(),
                        prompt_needed: false,
                        available: 0,
                        changed: true,
                        job: None,
                        partial: false,
                        unindexed: 0,
                    })
                }
            }
        }
    };

    match plan {
        PopPlan::Fast(res) => response_frame(id, &res, Vec::new()),
        PopPlan::Err(code, msg) => error_frame(Some(id), code, msg),
        PopPlan::ResortNeeded {
            target_uncollapsed,
            spec,
            slab,
            crossposts,
            prev_total,
            depth,
            label,
            pop_all,
        } => {
            let store = state.store.clone();
            let sorted = tokio::task::spawn_blocking(move || {
                store.with_reader(|reader| {
                    target_uncollapsed
                        .resort(
                            0,
                            &spec,
                            slab.as_deref(),
                            reader,
                            crossposts.as_deref(),
                        )
                        .map(|o| o.snapshot)
                        .map_err(|e| {
                            (RpcErrorCode::StoreError, e.to_string())
                        })
                })
            })
            .await;
            let mut next_un = match sorted {
                Ok(Ok(s)) => s,
                Ok(Err((code, msg))) => {
                    return error_frame(Some(id), code, msg);
                }
                Err(err) => {
                    return error_frame(
                        Some(id),
                        RpcErrorCode::InternalError,
                        format!("view.limit.pop sort failed: {err}"),
                    );
                }
            };
            let mut g = lock_entry(&entry_arc);
            let ver = g.ring.current_version().saturating_add(1);
            next_un.snap = ver;
            let un_arc = Arc::new(next_un);
            if pop_all {
                g.base_snap = Arc::clone(&un_arc);
                g.base_sort_gen = g.sort_gen;
            }
            g.uncollapsed_snap = Arc::clone(&un_arc);
            let visible = visible_from_uncollapsed(
                &un_arc,
                ver,
                g.mode,
                &g.collapsed_aids,
            );
            let new_total = visible.len();
            let unread = visible.unread_count();
            let unseen = visible.unseen_count();
            g.ring.push_with_uncollapsed(ver, visible, un_arc);
            let res = ViewLimitResult {
                snap: ver,
                total: new_total,
                unread,
                unseen,
                removed: prev_total as i64 - new_total as i64,
                depth,
                label,
                unknown: 0,
                process_count: g.process.len(),
                prompt_needed: false,
                available: 0,
                changed: true,
                job: None,
                partial: false,
                unindexed: 0,
            };
            response_frame(id, &res, Vec::new())
        }
    }
}
