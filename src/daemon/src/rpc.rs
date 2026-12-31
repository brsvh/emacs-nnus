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

//! Declarative JSON-RPC method registry and dispatch context for
//! `nnusd`.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use nnus_proto::{RawFrame, RpcErrorCode};

use crate::article::{
    handle_article_copy, handle_article_delete, handle_article_get,
    handle_article_move, handle_article_part, handle_article_raw,
};
use crate::errors::{error_frame, response_frame};
use crate::feeds::handle_feed_add;
use crate::groups::{
    handle_group_backfill, handle_group_catchup, handle_group_create,
    handle_group_delete, handle_group_describe, handle_group_expunge,
    handle_group_kill, handle_group_level, handle_group_list,
    handle_group_move, handle_group_rename, handle_group_sort,
    handle_group_subscribe, handle_group_yank, handle_sync_now,
};
use crate::lifecycle::{
    handle_agent_fetch, handle_agent_policy, handle_article_persist,
    handle_expire_run,
};
use crate::refer::handle_article_refer;
use crate::search::{handle_search_query, handle_search_save};
use crate::server::handle_ping;
use crate::servers::{
    handle_group_bogus, handle_server_browse, handle_server_close,
    handle_server_compact, handle_server_copy, handle_server_list,
    handle_server_open, handle_server_reload, handle_server_remove,
    handle_server_status, handle_server_upsert, handle_server_yank,
};
use crate::state::DaemonState;
use crate::topics::{
    handle_topic_create, handle_topic_delete, handle_topic_hide,
    handle_topic_indent, handle_topic_list, handle_topic_move,
    handle_topic_rename,
};
use crate::views::{
    handle_marks_apply, handle_view_close, handle_view_limit_pop,
    handle_view_limit_push, handle_view_next, handle_view_open,
    handle_view_process, handle_view_sort, handle_view_thread,
    handle_view_window,
};

/// Boxed `Send` future returned by every RPC method handler.
pub(crate) type HandlerFuture<'a> =
    Pin<Box<dyn Future<Output = RawFrame> + Send + 'a>>;

/// Function pointer type stored in [`MethodRegistry`] for RPC
/// dispatch.
pub(crate) type MethodHandler = for<'a> fn(
    RequestContext<'a>,
    serde_json::Value,
    Vec<u8>,
) -> HandlerFuture<'a>;

/// Per-request metadata passed to every RPC handler.
pub(crate) struct RequestContext<'a> {
    pub(crate) id: u64,
    pub(crate) state: &'a Arc<DaemonState>,
    pub(crate) session_id: &'a str,
    pub(crate) stage_session: Option<&'a str>,
}

impl RequestContext<'_> {
    /// Return the session ID authorized to create `stage/` files, or
    /// `None` when staging is disabled for this connection.
    pub(crate) const fn stage_session(&self) -> Option<&str> {
        self.stage_session
    }
}

/// Registry mapping IPC method names to async [`MethodHandler`]s.
pub(crate) struct MethodRegistry {
    handlers: HashMap<&'static str, MethodHandler>,
}

impl fmt::Debug for MethodRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut names: Vec<&'static str> =
            self.handlers.keys().copied().collect();
        names.sort_unstable();
        f.debug_struct("MethodRegistry")
            .field("methods", &names)
            .finish()
    }
}

macro_rules! register_rpc {
    ($reg:expr, $method:literal => state $handler:path) => {
        $reg.register($method, |ctx, params, _blob| {
            Box::pin($handler(ctx.id, params, ctx.state))
        });
    };
    ($reg:expr, $method:literal => session $handler:path) => {
        $reg.register($method, |ctx, params, _blob| {
            Box::pin($handler(
                ctx.id,
                params,
                ctx.state,
                ctx.session_id,
            ))
        });
    };
    ($reg:expr, $method:literal => custom $closure:expr) => {
        $reg.register($method, $closure);
    };
}

impl MethodRegistry {
    /// Create an empty RPC method dispatch registry.
    pub(crate) fn new() -> Self {
        Self {
            handlers: HashMap::new(),
        }
    }

    /// Register an async handler function for RPC `method`.
    pub(crate) fn register(
        &mut self,
        method: &'static str,
        handler: MethodHandler,
    ) {
        self.handlers.insert(method, handler);
    }

    /// Look up the registered handler for RPC `method`.
    pub(crate) fn get(&self, method: &str) -> Option<MethodHandler> {
        self.handlers.get(method).copied()
    }

    /// Construct the default registry populated with all implemented
    /// `nnusd` RPC methods.
    pub(crate) fn default_registry() -> Self {
        let mut reg = Self::new();

        // Session & diagnostics.
        register_rpc!(reg, "hello" => custom |ctx, _p, _b| {
            Box::pin(async move {
                error_frame(
                    Some(ctx.id),
                    RpcErrorCode::InternalError,
                    concat!(
                        "hello must be handled on the connection ",
                        "control loop"
                    )
                    .to_owned(),
                )
            })
        });
        register_rpc!(reg, "ping" => custom |ctx, params, blob| {
            Box::pin(async move {
                let sess = ctx.stage_session().map(str::to_owned);
                handle_ping(
                    ctx.id,
                    params,
                    blob,
                    ctx.state,
                    sess.as_deref(),
                )
                .await
            })
        });
        register_rpc!(reg, "stage.stats" => custom |ctx, _p, _b| {
            Box::pin(async move {
                let stats = ctx.state.stage.stats();
                response_frame(ctx.id, &stats, Vec::new())
            })
        });

        // Articles & referral.
        register_rpc!(reg, "article.get" => custom |ctx, params, _b| {
            Box::pin(async move {
                let sess_id = ctx.session_id.to_owned();
                let stage_sess =
                    ctx.stage_session().map(str::to_owned);
                handle_article_get(
                    ctx.id,
                    params,
                    ctx.state,
                    &sess_id,
                    stage_sess.as_deref(),
                )
                .await
            })
        });
        register_rpc!(reg, "article.raw" => custom |ctx, params, _b| {
            Box::pin(async move {
                let sess = ctx.stage_session().map(str::to_owned);
                handle_article_raw(
                    ctx.id,
                    params,
                    ctx.state,
                    sess.as_deref(),
                )
                .await
            })
        });
        register_rpc!(
            reg,
            "article.part" => custom |ctx, params, _b| {
                Box::pin(async move {
                    let sess_id = ctx.session_id.to_owned();
                    let stage_sess =
                        ctx.stage_session().map(str::to_owned);
                    handle_article_part(
                        ctx.id,
                        params,
                        ctx.state,
                        &sess_id,
                        stage_sess.as_deref(),
                    )
                    .await
                })
            }
        );
        register_rpc!(
            reg,
            "article.refer" => custom |ctx, params, _b| {
                Box::pin(async move {
                    let sess_id = ctx.session_id.to_owned();
                    handle_article_refer(
                        ctx.id,
                        params,
                        ctx.state,
                        &sess_id,
                    )
                    .await
                })
            }
        );
        register_rpc!(
            reg,
            "article.move" => session handle_article_move
        );
        register_rpc!(
            reg,
            "article.copy" => custom |ctx, params, blob| {
                Box::pin(async move {
                    let sess_id = ctx.session_id.to_owned();
                    handle_article_copy(
                        ctx.id,
                        params,
                        blob,
                        ctx.state,
                        &sess_id,
                    )
                    .await
                })
            }
        );
        register_rpc!(
            reg,
            "article.delete" => session handle_article_delete
        );

        // Groups & sync.
        register_rpc!(reg, "group.list" => state handle_group_list);
        register_rpc!(
            reg,
            "group.describe" => state handle_group_describe
        );
        register_rpc!(reg, "sync.now" => state handle_sync_now);
        register_rpc!(reg, "feed.add" => state handle_feed_add);
        register_rpc!(
            reg,
            "group.backfill" => state handle_group_backfill
        );
        register_rpc!(reg, "group.level" => state handle_group_level);
        register_rpc!(
            reg,
            "group.subscribe" => state handle_group_subscribe
        );
        register_rpc!(reg, "group.kill" => state handle_group_kill);
        register_rpc!(reg, "group.yank" => state handle_group_yank);
        register_rpc!(reg, "group.move" => state handle_group_move);
        register_rpc!(reg, "group.sort" => state handle_group_sort);
        register_rpc!(
            reg,
            "group.catchup" => state handle_group_catchup
        );
        register_rpc!(reg, "group.bogus" => state handle_group_bogus);
        register_rpc!(
            reg,
            "group.create" => state handle_group_create
        );
        register_rpc!(
            reg,
            "group.rename" => state handle_group_rename
        );
        register_rpc!(
            reg,
            "group.delete" => state handle_group_delete
        );
        register_rpc!(
            reg,
            "group.expunge" => state handle_group_expunge
        );

        // Topics.
        register_rpc!(reg, "topic.list" => state handle_topic_list);
        register_rpc!(
            reg,
            "topic.create" => state handle_topic_create
        );
        register_rpc!(
            reg,
            "topic.rename" => state handle_topic_rename
        );
        register_rpc!(
            reg,
            "topic.delete" => state handle_topic_delete
        );
        register_rpc!(reg, "topic.move" => state handle_topic_move);
        register_rpc!(
            reg,
            "topic.indent" => state handle_topic_indent
        );
        register_rpc!(reg, "topic.hide" => state handle_topic_hide);

        // Servers.
        register_rpc!(reg, "server.list" => state handle_server_list);
        register_rpc!(
            reg,
            "server.status" => state handle_server_status
        );
        register_rpc!(reg, "server.open" => state handle_server_open);
        register_rpc!(
            reg,
            "server.close" => state handle_server_close
        );
        register_rpc!(
            reg,
            "server.browse" => state handle_server_browse
        );
        register_rpc!(
            reg,
            "server.reload" => state handle_server_reload
        );
        register_rpc!(
            reg,
            "server.upsert" => state handle_server_upsert
        );
        register_rpc!(reg, "server.copy" => state handle_server_copy);
        register_rpc!(
            reg,
            "server.remove" => state handle_server_remove
        );
        register_rpc!(reg, "server.yank" => state handle_server_yank);
        register_rpc!(
            reg,
            "server.compact" => state handle_server_compact
        );

        // Views & marks.
        register_rpc!(reg, "view.open" => session handle_view_open);
        register_rpc!(
            reg,
            "view.window" => session handle_view_window
        );
        register_rpc!(reg, "view.next" => session handle_view_next);
        register_rpc!(reg, "view.close" => session handle_view_close);
        register_rpc!(
            reg,
            "view.process" => session handle_view_process
        );
        register_rpc!(
            reg,
            "view.limit.push" => session handle_view_limit_push
        );
        register_rpc!(
            reg,
            "view.limit.pop" => session handle_view_limit_pop
        );
        register_rpc!(
            reg,
            "view.thread" => session handle_view_thread
        );
        register_rpc!(reg, "view.sort" => session handle_view_sort);
        register_rpc!(
            reg,
            "marks.apply" => session handle_marks_apply
        );

        // Persistence, Agent, Expiry & Search.
        register_rpc!(
            reg,
            "article.persist" => custom |ctx, params, _b| {
                Box::pin(handle_article_persist(
                    ctx.id,
                    params,
                    ctx.state,
                    ctx.session_id,
                    true,
                ))
            }
        );
        register_rpc!(
            reg,
            "article.unpersist" => custom |ctx, params, _b| {
                Box::pin(handle_article_persist(
                    ctx.id,
                    params,
                    ctx.state,
                    ctx.session_id,
                    false,
                ))
            }
        );
        register_rpc!(
            reg,
            "agent.policy" => state handle_agent_policy
        );
        register_rpc!(
            reg,
            "agent.fetch" => session handle_agent_fetch
        );
        register_rpc!(reg, "expire.run" => state handle_expire_run);
        register_rpc!(
            reg,
            "search.query" => session handle_search_query
        );
        register_rpc!(reg, "search.save" => state handle_search_save);

        reg
    }
}
