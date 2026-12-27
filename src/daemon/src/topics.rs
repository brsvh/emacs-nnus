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

//! Topic tree management RPC handlers for `nnusd`.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use nnus_core::GroupId;
use nnus_proto::{
    RawFrame, RpcErrorCode, TOPIC_COLS, TopicCreateParams,
    TopicCreateResult, TopicDeleteParams, TopicHideMode,
    TopicHideParams, TopicHideResult, TopicIndentParams,
    TopicIndentResult, TopicListResult, TopicMoveParams,
    TopicMoveResult, TopicRenameParams, TopicRowWire,
};
use serde_json::json;

use crate::groups::{
    open_or_init_reader, pattern_matches, with_reader_sync,
    with_writer_sync,
};
use crate::server::{ServerState, error_frame, response_frame};

pub(crate) async fn handle_topic_list(
    id: u64,
    _params_val: serde_json::Value,
    state: &ServerState,
) -> RawFrame {
    let db = state.meta_db_file.clone();
    let readers = Arc::clone(&state.readers);
    let show_empty = state.show_empty_topics.load(Ordering::Relaxed);
    let res = tokio::task::spawn_blocking(move || {
        with_reader_sync(&readers, &db, |reader| {
            reader.topic_list_wire().map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("topic.list failed: {e}"),
                )
            })
        })
    })
    .await;

    match res {
        Ok(Ok((topics, members))) => {
            let rows: Vec<TopicRowWire> = topics
                .into_iter()
                .map(|t| (t.id, t.parent, t.name, t.pos, t.hidden))
                .collect();
            let member_rows: Vec<(i64, i64, i64)> = members
                .into_iter()
                .map(|m| (m.topic_id, m.group_id, m.pos))
                .collect();
            let payload = TopicListResult {
                cols: TOPIC_COLS
                    .iter()
                    .map(|c| (*c).to_owned())
                    .collect(),
                rows,
                members: member_rows,
                show_empty,
            };
            response_frame(id, &payload, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("topic.list worker failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_topic_create(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
) -> RawFrame {
    let params: TopicCreateParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid topic.create params: {err}"),
                );
            }
        };
    let pos = params.pos.unwrap_or(0);
    let slot = Arc::clone(&state.writer);
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&slot, &db, |w| {
            w.topic_create(&params.name, params.parent, pos)
        })
    })
    .await;

    match res {
        Ok(Ok(tid)) => {
            response_frame(id, &TopicCreateResult { tid }, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("topic.create worker failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_topic_rename(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
) -> RawFrame {
    let params: TopicRenameParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid topic.rename params: {err}"),
                );
            }
        };
    let slot = Arc::clone(&state.writer);
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&slot, &db, |w| {
            w.topic_rename(params.tid, &params.name)
        })
    })
    .await;

    match res {
        Ok(Ok(())) => response_frame(id, &json!({}), Vec::new()),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("topic.rename worker failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_topic_delete(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
) -> RawFrame {
    let params: TopicDeleteParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid topic.delete params: {err}"),
                );
            }
        };
    let slot = Arc::clone(&state.writer);
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&slot, &db, |w| w.topic_delete(params.tid))
    })
    .await;

    match res {
        Ok(Ok(())) => response_frame(id, &json!({}), Vec::new()),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("topic.delete worker failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_topic_move(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
) -> RawFrame {
    let params: TopicMoveParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid topic.move params: {err}"),
                );
            }
        };
    if params.targets.is_none() && params.pattern.is_none() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "topic.move requires `targets` or `pattern`".to_owned(),
        );
    }
    if params.copy && params.to.is_none() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "topic.move with `copy: true` requires `to`".to_owned(),
        );
    }

    let slot = Arc::clone(&state.writer);
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        let gids: Vec<GroupId> = if let Some(ids) = params.targets {
            ids.into_iter().map(GroupId::new).collect()
        } else {
            let pat = params.pattern.unwrap_or_default();
            let reader = open_or_init_reader(&db)?;
            let all = reader.group_list_wire(1, 9).map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("topic.move group lookup failed: {e}"),
                )
            })?;
            all.into_iter()
                .filter(|g| pattern_matches(&pat, &g.name))
                .map(|g| GroupId::new(g.gid))
                .collect()
        };
        if gids.is_empty() {
            return Ok(Vec::new());
        }
        with_writer_sync(&slot, &db, |w| {
            w.topic_move_groups(
                &gids,
                params.from,
                params.to,
                params.copy,
            )
        })
    })
    .await;

    match res {
        Ok(Ok(moved_ids)) => {
            let moved: Vec<i64> =
                moved_ids.into_iter().map(GroupId::get).collect();
            response_frame(id, &TopicMoveResult { moved }, Vec::new())
        }
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("topic.move worker failed: {err}"),
        ),
    }
}

pub(crate) async fn handle_topic_indent(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
) -> RawFrame {
    let params: TopicIndentParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid topic.indent params: {err}"),
                );
            }
        };
    if params.dir.is_none() && params.parent.is_none() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "topic.indent requires `dir` or `parent`".to_owned(),
        );
    }

    let tid = params.tid;
    let slot = Arc::clone(&state.writer);
    let db = state.meta_db_file.clone();
    let res = tokio::task::spawn_blocking(move || {
        with_writer_sync(&slot, &db, |w| {
            if let Some(dir) = params.dir {
                w.topic_indent_dir(tid, dir)
            } else if let Some(new_parent) = params.parent {
                w.topic_indent(tid, new_parent, None)?;
                Ok(new_parent)
            } else {
                unreachable!()
            }
        })
    })
    .await;

    match res {
        Ok(Ok(parent)) => response_frame(
            id,
            &TopicIndentResult { tid, parent },
            Vec::new(),
        ),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("topic.indent worker failed: {err}"),
        ),
    }
}

fn parse_hide_mode(
    mode: &TopicHideMode,
    field: &str,
) -> Result<Option<bool>, (RpcErrorCode, String)> {
    match mode {
        TopicHideMode::Bool(v) => Ok(Some(*v)),
        TopicHideMode::Action(s) if s == "toggle" => Ok(None),
        TopicHideMode::Action(other) => Err((
            RpcErrorCode::InvalidParams,
            format!(
                "{field} must be bool or \"toggle\", got '{other}'"
            ),
        )),
    }
}

pub(crate) async fn handle_topic_hide(
    id: u64,
    params_val: serde_json::Value,
    state: &ServerState,
) -> RawFrame {
    let params: TopicHideParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid topic.hide params: {err}"),
                );
            }
        };
    if params.tid.is_none() && params.show_empty.is_none() {
        return error_frame(
            Some(id),
            RpcErrorCode::InvalidParams,
            "topic.hide requires `tid` or `show_empty`".to_owned(),
        );
    }

    let hidden_mode = match params.hidden.as_ref() {
        Some(m) => match parse_hide_mode(m, "hidden") {
            Ok(parsed) => parsed,
            Err((code, msg)) => {
                return error_frame(Some(id), code, msg);
            }
        },
        None => None,
    };
    let show_empty_mode = match params.show_empty.as_ref() {
        Some(m) => match parse_hide_mode(m, "show_empty") {
            Ok(parsed) => Some(parsed),
            Err((code, msg)) => {
                return error_frame(Some(id), code, msg);
            }
        },
        None => None,
    };

    let mut hidden_result = None;
    if let Some(tid) = params.tid {
        let slot = Arc::clone(&state.writer);
        let db = state.meta_db_file.clone();
        let res = tokio::task::spawn_blocking(move || {
            with_writer_sync(&slot, &db, |w| {
                w.topic_toggle_hidden(tid, hidden_mode)
            })
        })
        .await;
        match res {
            Ok(Ok(val)) => hidden_result = Some(val),
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("topic.hide worker failed: {err}"),
                );
            }
        }
    }

    let show_empty = match show_empty_mode {
        Some(Some(val)) => {
            state.show_empty_topics.store(val, Ordering::Relaxed);
            val
        }
        Some(None) => {
            let prev = state
                .show_empty_topics
                .fetch_xor(true, Ordering::Relaxed);
            !prev
        }
        None => state.show_empty_topics.load(Ordering::Relaxed),
    };

    response_frame(
        id,
        &TopicHideResult {
            tid: params.tid,
            hidden: hidden_result,
            show_empty,
        },
        Vec::new(),
    )
}
