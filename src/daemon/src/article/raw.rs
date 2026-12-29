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

//! `article.raw` RPC handler returning verbatim RFC 5322 bytes.

use std::sync::Arc;

use nnus_core::Aid;
use nnus_proto::{
    ArticleRawParams, ArticleRawResult, MAX_BLOB_BYTES, RawFrame,
    RpcErrorCode, STAGE_THRESHOLD_BYTES,
};

use super::fetch::load_or_fetch_article;
use crate::errors::{error_frame, response_frame};
use crate::state::DaemonState;

/// Handle `article.raw`: read unmodified RFC 5322 bytes from `.nnpk`
/// on `spawn_blocking` and return them via tmpfs staging or in-band
/// binary blob.
pub(crate) async fn handle_article_raw(
    id: u64,
    params_val: serde_json::Value,
    state: &DaemonState,
    session: Option<&str>,
) -> RawFrame {
    let params: ArticleRawParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid article.raw params: {err}"),
                );
            }
        };

    let mgr = Arc::clone(&state.stage);
    let sess = session.map(str::to_owned);
    let aid = params.article_id;

    let (loaded, _) =
        match load_or_fetch_article(state, Aid::new(aid), true).await
        {
            Ok(art) => art,
            Err((code, msg)) => {
                return error_frame(Some(id), code, msg);
            }
        };

    let res = tokio::task::spawn_blocking(move || {
        let raw = loaded.raw;
        let len = raw.len();

        let stage_ready =
            sess.as_deref().is_some_and(|s| mgr.has_session(s));
        if stage_ready
            && len > STAGE_THRESHOLD_BYTES
            && let Some(ref s) = sess
        {
            let fname = format!("a{aid}-raw.eml");
            if let Ok(path) = mgr.write_file(s, &fname, &raw) {
                return Ok((
                    ArticleRawResult {
                        article_id: aid,
                        bytes: len,
                        mode: "stage".to_owned(),
                        file: Some(
                            path.to_string_lossy().into_owned(),
                        ),
                    },
                    Vec::new(),
                ));
            }
        }

        if len > MAX_BLOB_BYTES {
            return Err((
                RpcErrorCode::PayloadTooLarge,
                format!("article raw size {len} exceeds 64 MiB"),
            ));
        }

        Ok((
            ArticleRawResult {
                article_id: aid,
                bytes: len,
                mode: "inband".to_owned(),
                file: None,
            },
            raw,
        ))
    })
    .await;

    match res {
        Ok(Ok((body, blob))) => response_frame(id, &body, blob),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("article.raw task failed: {err}"),
        ),
    }
}
