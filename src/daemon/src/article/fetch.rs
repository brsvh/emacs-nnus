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

//! Cached article loading and on-demand single-article remote fetch.

use std::path::{Path, PathBuf};

use nnus_core::Aid;
use nnus_proto::RpcErrorCode;
use nnus_store::{
    SERVER_STATE_DISABLED, SERVER_STATE_OFFLINE, StoreReader,
    StoreWriter,
};
use nnus_sync::BodyResolver;

use crate::errors::map_sync_err_code;
use crate::state::DaemonState;

/// Raw RFC 5322 article bytes and thread metadata loaded from local
/// storage or downloaded on demand.
pub(super) struct LoadedArticle {
    pub(super) state: i64,
    pub(super) parent: Option<i64>,
    pub(super) root: Option<i64>,
    pub(super) depth: u32,
    pub(super) revisions: Option<u32>,
    pub(super) raw: Vec<u8>,
}

enum ArticleLoadOutcome {
    Cached(LoadedArticle),
    NntpRemoteFetch {
        server_name: String,
        server_config: String,
        cache_dir: PathBuf,
    },
    ImapRemoteFetch {
        server_name: String,
        server_config: String,
        group_name: String,
        uid: u32,
        cache_dir: PathBuf,
    },
}

/// Load raw RFC 5322 article bytes from local storage (`.nnpk` or
/// Maildir) on `spawn_blocking`, falling back to a singleflight
/// on-demand read-only NNTP fetch when `allow_fetch` is true and the
/// server is online.
pub(super) async fn load_or_fetch_article(
    state: &DaemonState,
    aid: Aid,
    allow_fetch: bool,
) -> Result<(LoadedArticle, bool), (RpcErrorCode, String)> {
    let first = probe_local_article(state, aid, allow_fetch).await?;
    if let ArticleLoadOutcome::Cached(art) = first {
        return Ok((art, false));
    }

    // Deduplicate concurrent network fetches for the same article
    // while allowing distinct articles and servers to download in
    // parallel without holding the store writer or cache-pack lock.
    let aid_lock = state.article_fetch_lock(aid);
    let _aid_guard = aid_lock.lock().await;

    let (download, eff_cache_dir) =
        match probe_local_article(state, aid, allow_fetch).await? {
            ArticleLoadOutcome::Cached(art) => {
                return Ok((art, false));
            }
            ArticleLoadOutcome::NntpRemoteFetch {
                server_name,
                server_config,
                cache_dir,
            } => {
                let resolved = state
                    .nntp()
                    .resolve_nntp_server(
                        &server_name,
                        Some(&server_config),
                    )
                    .map_err(|e| {
                        (
                            map_sync_err_code(&e),
                            format!(
                                "article fetch config failed: {e}"
                            ),
                        )
                    })?;
                let pool = state.nntp().pool_for(&resolved);
                let dl = nnus_sync::download_nntp_article_configured(
                    state.store.reader_pool(),
                    aid,
                    &resolved,
                    Some(&pool),
                )
                .await
                .map_err(|e| {
                    (
                        map_sync_err_code(&e),
                        format!("article fetch failed: {e}"),
                    )
                })?;
                (dl, cache_dir)
            }
            ArticleLoadOutcome::ImapRemoteFetch {
                server_name,
                server_config,
                group_name,
                uid,
                cache_dir,
            } => {
                let resolved = nnus_sync::resolve_imap_server(
                    state.nntp(),
                    &server_name,
                    Some(&server_config),
                )
                .map_err(|e| {
                    (
                        map_sync_err_code(&e),
                        format!(
                            "IMAP article fetch config failed: {e}"
                        ),
                    )
                })?;
                let pool = resolved.pool_in(state.nntp());
                let dl = nnus_sync::download_imap_article(
                    state.store.reader_pool(),
                    aid,
                    &resolved,
                    Some(&pool),
                    &group_name,
                    uid,
                )
                .await
                .map_err(|e| {
                    (
                        map_sync_err_code(&e),
                        format!("IMAP article fetch failed: {e}"),
                    )
                })?;
                (dl, cache_dir)
            }
        };

    let outcome =
        persist_downloaded(state, aid, download, eff_cache_dir)
            .await?;

    match outcome {
        nnus_sync::ArticleFetchOutcome::RemoteAbsent => {
            return Err((
                RpcErrorCode::RemoteAbsent,
                format!(
                    "article {aid} unavailable on remote server (430)"
                ),
            ));
        }
        nnus_sync::ArticleFetchOutcome::NotFound => {
            return Err((
                RpcErrorCode::NotFound,
                format!("article {aid} not found"),
            ));
        }
        nnus_sync::ArticleFetchOutcome::Fetched(_)
        | nnus_sync::ArticleFetchOutcome::AlreadyCached => {}
    }

    let fetched_remote =
        matches!(outcome, nnus_sync::ArticleFetchOutcome::Fetched(_));
    let store = state.store.clone();
    let art = tokio::task::spawn_blocking(move || {
        let writer = store.writer().ok();
        store.with_reader(|reader| {
            load_raw_article_with_reader(reader, writer, aid)
        })
    })
    .await
    .map_err(|e| {
        (
            RpcErrorCode::InternalError,
            format!("article reload task failed: {e}"),
        )
    })??;
    Ok((art, fetched_remote))
}

async fn probe_local_article(
    state: &DaemonState,
    aid: Aid,
    allow_fetch: bool,
) -> Result<ArticleLoadOutcome, (RpcErrorCode, String)> {
    let default_cache = state.cache_pack_dir.clone();
    let store = state.store.clone();
    let plugged = state.is_plugged();
    tokio::task::spawn_blocking(move || {
        let writer = store.writer().ok();
        store.with_reader(|reader| {
            load_raw_article_or_fetch_hint_with_reader(
                reader,
                writer,
                &default_cache,
                aid,
                allow_fetch,
                plugged,
            )
        })
    })
    .await
    .map_err(|e| {
        (
            RpcErrorCode::InternalError,
            format!("article load task failed: {e}"),
        )
    })?
}

async fn persist_downloaded(
    state: &DaemonState,
    aid: Aid,
    download: nnus_sync::ArticleDownload,
    eff_cache_dir: PathBuf,
) -> Result<nnus_sync::ArticleFetchOutcome, (RpcErrorCode, String)> {
    let _restore_guard = state.restore_lock.lock().await;
    let store = state.store.clone();
    tokio::task::spawn_blocking(move || {
        let writer = store.writer()?;
        nnus_sync::persist_downloaded_article(
            &writer,
            aid,
            download,
            &eff_cache_dir,
            None,
        )
        .map_err(|e| {
            (
                map_sync_err_code(&e),
                format!("article persist failed: {e}"),
            )
        })
    })
    .await
    .map_err(|e| {
        (
            RpcErrorCode::InternalError,
            format!("article persist task failed: {e}"),
        )
    })?
}

fn load_raw_article_or_fetch_hint_with_reader(
    reader: &StoreReader,
    writer: Option<StoreWriter>,
    default_cache_dir: &Path,
    aid: Aid,
    allow_fetch: bool,
    plugged: bool,
) -> Result<ArticleLoadOutcome, (RpcErrorCode, String)> {
    let Some(rec) = reader.article_record(aid).map_err(|e| {
        (
            RpcErrorCode::StoreError,
            format!("failed reading article: {e}"),
        )
    })?
    else {
        return Err((
            RpcErrorCode::NotFound,
            format!("article {aid} not found"),
        ));
    };

    let mut resolver = match writer {
        Some(w) => BodyResolver::with_writer(w),
        None => BodyResolver::new(),
    };
    if let Some(raw) = resolver
        .read_raw_with_loc(reader, aid, rec.loc, rec.bytes)
        .map_err(|e| {
            (map_sync_err_code(&e), format!("body read failed: {e}"))
        })?
    {
        let revisions =
            reader.article_rev_count(aid).ok().filter(|&n| n > 1);
        return Ok(ArticleLoadOutcome::Cached(LoadedArticle {
            state: rec.state,
            parent: rec.parent,
            root: rec.root,
            depth: rec.depth,
            revisions,
            raw,
        }));
    }

    if allow_fetch
        && !rec.mid.is_empty()
        && let Some((server_name, server_config, srv_state)) = reader
            .article_server_status_by_kind(aid, "nntp")
            .map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("server lookup: {e}"),
                )
            })?
    {
        if !plugged {
            return Err((
                RpcErrorCode::BodyUnavailable,
                "nnus is unplugged (offline)".to_owned(),
            ));
        }
        if srv_state == SERVER_STATE_DISABLED
            || srv_state == SERVER_STATE_OFFLINE
        {
            return Err((
                RpcErrorCode::BodyUnavailable,
                format!(
                    "server '{server_name}' is denied or offline"
                ),
            ));
        }
        let cache_dir = reader
            .cache_pack_dir_hint()
            .ok()
            .flatten()
            .unwrap_or_else(|| default_cache_dir.to_path_buf());
        return Ok(ArticleLoadOutcome::NntpRemoteFetch {
            server_name,
            server_config,
            cache_dir,
        });
    }

    if allow_fetch
        && let Some(loc) =
            reader.article_imap_location(aid).map_err(|e| {
                (
                    RpcErrorCode::StoreError,
                    format!("IMAP location lookup: {e}"),
                )
            })?
    {
        if !plugged {
            return Err((
                RpcErrorCode::BodyUnavailable,
                "nnus is unplugged (offline)".to_owned(),
            ));
        }
        if loc.server_state == SERVER_STATE_DISABLED
            || loc.server_state == SERVER_STATE_OFFLINE
        {
            return Err((
                RpcErrorCode::BodyUnavailable,
                format!(
                    "server '{}' is denied or offline",
                    loc.server_name
                ),
            ));
        }
        let cache_dir = reader
            .cache_pack_dir_hint()
            .ok()
            .flatten()
            .unwrap_or_else(|| default_cache_dir.to_path_buf());
        return Ok(ArticleLoadOutcome::ImapRemoteFetch {
            server_name: loc.server_name,
            server_config: loc.server_config,
            group_name: loc.group_name,
            uid: loc.uid,
            cache_dir,
        });
    }

    Err((
        RpcErrorCode::BodyUnavailable,
        format!(
            "article {aid} has no cached body (state={})",
            rec.state
        ),
    ))
}

fn load_raw_article_with_reader(
    reader: &StoreReader,
    writer: Option<StoreWriter>,
    aid: Aid,
) -> Result<LoadedArticle, (RpcErrorCode, String)> {
    let Some(rec) = reader.article_record(aid).map_err(|e| {
        (
            RpcErrorCode::StoreError,
            format!("failed reading article: {e}"),
        )
    })?
    else {
        return Err((
            RpcErrorCode::NotFound,
            format!("article {aid} not found"),
        ));
    };
    let mut resolver = match writer {
        Some(w) => BodyResolver::with_writer(w),
        None => BodyResolver::new(),
    };
    let Some(raw) = resolver
        .read_raw_with_loc(reader, aid, rec.loc, rec.bytes)
        .map_err(|e| {
            (map_sync_err_code(&e), format!("body read failed: {e}"))
        })?
    else {
        return Err((
            RpcErrorCode::BodyUnavailable,
            format!(
                "article {aid} has no cached body (state={})",
                rec.state
            ),
        ));
    };
    let revisions =
        reader.article_rev_count(aid).ok().filter(|&n| n > 1);
    Ok(LoadedArticle {
        state: rec.state,
        parent: rec.parent,
        root: rec.root,
        depth: rec.depth,
        revisions,
        raw,
    })
}

/// Read raw RFC 5322 bytes for `aid` from `.nnpk` or Maildir when
/// locally available, returning `None` if uncached or unreadable.
pub(crate) fn load_cached_raw_bytes(
    reader: &StoreReader,
    aid: Aid,
) -> Option<Vec<u8>> {
    BodyResolver::new()
        .read_raw_for_aid(reader, aid, None)
        .ok()
        .flatten()
}
