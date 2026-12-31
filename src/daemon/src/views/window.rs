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

//! `view.window` and `view.next` RPC handlers.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use nnus_core::{Aid, Epoch};
use nnus_mime::ExtraHeaders;
use nnus_proto::{
    RawFrame, RpcErrorCode, ViewNextParams, ViewNextPredWire,
    ViewNextResult, ViewWindowParams,
};
use nnus_store::{
    ArticleOrigin, GroupKind, OPLOG_ROW_FAILED, OPLOG_ROW_PENDING,
    StoreReader, XFLAG_HAS_REVISIONS,
};
use nnus_thread::{
    MFLAG_UNREAD, NavDir, RowRecipients, SnapshotEntry,
    SnapshotNavPred, ThreadError, ThreadSnapshot, ViewMode,
    WindowSlice, WindowSliceSpec, XFLAG_SYNC_FAILED,
    XFLAG_SYNC_PENDING, view_step, view_step_snapshot,
};
use serde_json::json;

use super::{MAX_WINDOW_SPAN, lock_entry, map_anchor_at};
use crate::errors::{
    error_frame, error_frame_with_data, map_store_err, response_frame,
};
use crate::state::{DaemonState, StoreHandles};

type RpcErr = (RpcErrorCode, String);
type WindowLabels = Option<Vec<Option<Vec<String>>>>;
type WindowRevisions = Option<Vec<Option<[u32; 2]>>>;

struct WindowProjections {
    thread_meta: Option<Vec<Option<[u32; 3]>>>,
    labels: WindowLabels,
    recipients: Option<Vec<Option<RowRecipients>>>,
    revisions: WindowRevisions,
    updated: Option<Vec<Option<i64>>>,
    writeback_pending: Option<usize>,
    writeback_failed: Option<usize>,
}

fn decode_opt_rfc2047(raw: Option<String>) -> Option<String> {
    raw.map(nnus_mime::decode_rfc2047_header)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn parse_row_recipients(raw: Option<&str>) -> Option<RowRecipients> {
    let text = raw?;
    let parsed: ExtraHeaders = serde_json::from_str(text).ok()?;
    let rec = RowRecipients {
        to: decode_opt_rfc2047(parsed.to),
        cc: decode_opt_rfc2047(parsed.cc),
        list_id: decode_opt_rfc2047(parsed.list_id),
        newsgroups: decode_opt_rfc2047(parsed.newsgroups),
        url: parsed
            .url
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty()),
    };
    if rec.is_empty() { None } else { Some(rec) }
}

struct WindowProjCtx<'a> {
    server_kind: &'a str,
    group_kind: i64,
    read_only: bool,
    origins: Option<&'a HashMap<u32, ArticleOrigin>>,
}

fn fill_maildir_row_sizes(
    reader: &StoreReader,
    gid: nnus_core::GroupId,
    epoch: Epoch,
    slice: &mut WindowSlice,
) -> Result<(), (RpcErrorCode, String)> {
    let missing_nums: Vec<u32> = slice
        .rows
        .iter()
        .filter_map(|r| {
            (r.bytes_missing && r.entry.artnum > 0)
                .then_some(r.entry.artnum)
        })
        .collect();
    if missing_nums.is_empty() {
        return Ok(());
    }
    let sizes = reader
        .maildir_entry_sizes_batch(gid, epoch, &missing_nums)
        .map_err(map_store_err)?;
    for row in &mut slice.rows {
        if row.bytes_missing
            && let Some(&sz) = sizes.get(&row.entry.artnum)
            && let Ok(sz_u64) = u64::try_from(sz)
        {
            row.bytes = sz_u64;
        }
    }
    Ok(())
}

fn load_window_labels(
    reader: &StoreReader,
    gid: nnus_core::GroupId,
    epoch: Epoch,
    slice: &WindowSlice,
    slice_artnums: &[u32],
    ctx: &WindowProjCtx<'_>,
) -> Result<WindowLabels, RpcErr> {
    if ctx.server_kind == "imap" && !slice_artnums.is_empty() {
        let kw_map = reader
            .group_article_keywords_batch(gid, epoch, slice_artnums)
            .map_err(map_store_err)?;
        return Ok((!kw_map.is_empty()).then(|| {
            slice
                .rows
                .iter()
                .map(|r| kw_map.get(&r.entry.artnum).cloned())
                .collect()
        }));
    }
    let Some(omap) = ctx.origins else {
        return Ok(None);
    };
    let pairs: Vec<(nnus_core::GroupId, u32)> = slice
        .rows
        .iter()
        .filter_map(|r| {
            omap.get(&r.entry.aid).map(|o| (o.group_id, o.artnum))
        })
        .collect();
    if pairs.is_empty() {
        return Ok(None);
    }
    let kw_map = reader
        .group_article_keywords_for_origins(&pairs)
        .map_err(map_store_err)?;
    Ok((!kw_map.is_empty()).then(|| {
        slice
            .rows
            .iter()
            .map(|r| {
                omap.get(&r.entry.aid).and_then(|o| {
                    kw_map.get(&(o.group_id, o.artnum)).cloned()
                })
            })
            .collect()
    }))
}

fn apply_window_oplog_flags(
    reader: &StoreReader,
    gid: nnus_core::GroupId,
    epoch: Epoch,
    slice: &mut WindowSlice,
    slice_artnums: &[u32],
    ctx: &WindowProjCtx<'_>,
) -> Result<(Option<usize>, Option<usize>), (RpcErrorCode, String)> {
    if !matches!(ctx.server_kind, "imap" | "maildir") || ctx.read_only
    {
        return Ok((None, None));
    }
    let oplog = reader
        .group_oplog_summary(gid, epoch, slice_artnums)
        .map_err(map_store_err)?;
    if !oplog.by_artnum.is_empty() {
        for row in &mut slice.rows {
            if let Some(&bits) =
                oplog.by_artnum.get(&row.entry.artnum)
            {
                if (bits & OPLOG_ROW_PENDING) != 0 {
                    row.xflags |= XFLAG_SYNC_PENDING;
                }
                if (bits & OPLOG_ROW_FAILED) != 0 {
                    row.xflags |= XFLAG_SYNC_FAILED;
                }
            }
        }
    }
    Ok((
        (oplog.pending > 0).then_some(oplog.pending),
        (oplog.failed > 0).then_some(oplog.failed),
    ))
}

fn load_window_revisions(
    reader: &StoreReader,
    slice: &WindowSlice,
) -> Result<WindowRevisions, RpcErr> {
    let rev_mask = (XFLAG_HAS_REVISIONS & 0x00FF) as u16;
    let rev_aids: Vec<u32> = slice
        .rows
        .iter()
        .filter_map(|r| {
            ((r.xflags & rev_mask) != 0).then_some(r.entry.aid)
        })
        .collect();
    if rev_aids.is_empty() {
        return Ok(None);
    }
    let rev_map = reader
        .article_rev_summary_batch(&rev_aids)
        .map_err(map_store_err)?;
    Ok((!rev_map.is_empty()).then(|| {
        slice
            .rows
            .iter()
            .map(|r| {
                rev_map.get(&r.entry.aid).map(|&cnt| {
                    let uns = u32::from(
                        (r.entry.mflags & MFLAG_UNREAD) != 0,
                    );
                    [cnt, uns]
                })
            })
            .collect()
    }))
}

fn load_window_feed_updated(
    reader: &StoreReader,
    gid: nnus_core::GroupId,
    slice: &WindowSlice,
    ctx: &WindowProjCtx<'_>,
) -> Result<Option<Vec<Option<i64>>>, (RpcErrorCode, String)> {
    let is_feed = ctx.group_kind == GroupKind::Feed.as_i64()
        || ctx.server_kind == "feed";
    if !is_feed || slice.rows.is_empty() {
        return Ok(None);
    }
    let slice_aids: Vec<u32> =
        slice.rows.iter().map(|r| r.entry.aid).collect();
    let upd_map = reader
        .feed_item_updated_batch(gid, &slice_aids)
        .map_err(map_store_err)?;
    Ok((!upd_map.is_empty()).then(|| {
        slice
            .rows
            .iter()
            .map(|r| upd_map.get(&r.entry.aid).copied())
            .collect()
    }))
}

fn hydrate_window_projections(
    reader: &StoreReader,
    vis_snap: &ThreadSnapshot,
    uncollapsed_snap: &ThreadSnapshot,
    slice: &mut WindowSlice,
    ctx: &WindowProjCtx<'_>,
) -> Result<WindowProjections, (RpcErrorCode, String)> {
    let entries: Vec<SnapshotEntry> =
        slice.rows.iter().map(|r| r.entry).collect();
    let thread_meta = if vis_snap.mode == ViewMode::Threaded {
        uncollapsed_snap.thread_meta_for_slice(&entries)
    } else {
        None
    };

    let gid = vis_snap.group_id;
    let epoch = Epoch::new(vis_snap.epoch);
    let slice_artnums: Vec<u32> = slice
        .rows
        .iter()
        .filter_map(|r| {
            (r.entry.artnum > 0).then_some(r.entry.artnum)
        })
        .collect();

    if ctx.server_kind == "maildir" {
        fill_maildir_row_sizes(reader, gid, epoch, slice)?;
    }

    let labels = load_window_labels(
        reader,
        gid,
        epoch,
        slice,
        &slice_artnums,
        ctx,
    )?;
    let (writeback_pending, writeback_failed) =
        apply_window_oplog_flags(
            reader,
            gid,
            epoch,
            slice,
            &slice_artnums,
            ctx,
        )?;
    let revisions = load_window_revisions(reader, slice)?;
    let updated = load_window_feed_updated(reader, gid, slice, ctx)?;

    let mut any_recips = false;
    let recip_vec: Vec<Option<RowRecipients>> = slice
        .rows
        .iter()
        .map(|r| {
            let rec = parse_row_recipients(r.extra.as_deref());
            any_recips |= rec.is_some();
            rec
        })
        .collect();

    Ok(WindowProjections {
        thread_meta,
        labels,
        recipients: any_recips.then_some(recip_vec),
        revisions,
        updated,
        writeback_pending,
        writeback_failed,
    })
}

fn assemble_window_wire_frame(
    id: u64,
    mut slice: WindowSlice,
    proj: WindowProjections,
    origins_map: Option<&HashMap<u32, ArticleOrigin>>,
    scores_map: Option<&HashMap<u32, u8>>,
    search_like_fallback: bool,
) -> RawFrame {
    for row in &mut slice.rows {
        row.subject = nnus_mime::decode_rfc2047_header(
            std::mem::take(&mut row.subject),
        );
        row.author = nnus_mime::decode_rfc2047_header(
            std::mem::take(&mut row.author),
        );
    }
    let mut wire = slice.to_wire_json();
    wire.thread_meta = proj.thread_meta;
    wire.labels = proj.labels;
    wire.recipients = proj.recipients;
    wire.revisions = proj.revisions;
    wire.updated = proj.updated;
    wire.writeback_pending = proj.writeback_pending;
    wire.writeback_failed = proj.writeback_failed;
    if let Some(omap) = origins_map {
        wire.origins = Some(
            slice
                .rows
                .iter()
                .map(|r| {
                    omap.get(&r.entry.aid).map(|o| {
                        (
                            o.group_id.get(),
                            o.group_name.clone(),
                            o.artnum,
                        )
                    })
                })
                .collect(),
        );
    }
    if let Some(smap) = scores_map
        && !smap.is_empty()
    {
        let mut any_rsv = false;
        let rsv_vec: Vec<Option<u8>> = slice
            .rows
            .iter()
            .map(|r| {
                let s = smap.get(&r.entry.aid).copied();
                any_rsv |= s.is_some();
                s
            })
            .collect();
        if any_rsv {
            wire.rsv = Some(rsv_vec);
        }
    }
    if search_like_fallback {
        wire.like_fallback = Some(true);
    }
    response_frame(id, &wire, Vec::new())
}

fn snap_expired_frame(id: u64, err: ThreadError) -> RawFrame {
    match err {
        ThreadError::SnapExpired { requested, current } => {
            error_frame_with_data(
                Some(id),
                RpcErrorCode::SnapExpired,
                format!(
                    "snapshot {requested} expired (current {current})"
                ),
                Some(json!({
                    "requested": requested,
                    "current_snap": current,
                })),
            )
        }
        other => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            other.to_string(),
        ),
    }
}

/// Handle `view.window`: slice an anchored viewport window from the
/// active snapshot ring (returning `snap_expired` with latest
/// version metadata on eviction) and hydrate display rows.
pub(crate) async fn handle_view_window(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ViewWindowParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.window params: {err}"),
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

    let (
        snap_pair_res,
        proc_bm,
        server_kind,
        group_kind,
        read_only,
        origins_map,
        scores_map,
        search_like_fallback,
    ) = {
        let g = lock_entry(&entry_arc);
        (
            g.ring.get_pair(params.snap),
            g.process.bitmap().clone(),
            g.server_kind.clone(),
            g.group_kind,
            g.read_only,
            g.search.as_ref().map(|m| m.origins.clone()),
            g.search.as_ref().map(|m| m.scores.clone()),
            g.search.as_ref().is_some_and(|m| m.like_fallback),
        )
    };
    let (snap, uncollapsed_snap) = match snap_pair_res {
        Ok(pair) => pair,
        Err(err) => return snap_expired_frame(id, err),
    };

    let anchor = if let Some(artnum) = params.artnum {
        let Some(found) = snap.aid_for_artnum(artnum) else {
            return error_frame(
                Some(id),
                RpcErrorCode::NotFound,
                format!("article #{artnum} is not in current view"),
            );
        };
        Some(found)
    } else {
        params.anchor.map(Aid::new)
    };

    let at = map_anchor_at(params.at);
    let prev_index = params.prev_index;
    let before = params.before.min(MAX_WINDOW_SPAN);
    let after = params.after.min(MAX_WINDOW_SPAN);
    let store = state.store.clone();
    let req_snap = params.snap;
    let origins_for_blocking = origins_map.clone();
    let sliced = tokio::task::spawn_blocking(move || {
        store.with_reader(|reader| {
            let mut slice = snap
                .slice_window_with_spec(
                    reader,
                    &WindowSliceSpec {
                        snap_ver: req_snap,
                        anchor,
                        at,
                        prev_index,
                        before,
                        after,
                        process: Some(&proc_bm),
                    },
                )
                .map_err(|e| {
                    (
                        RpcErrorCode::StoreError,
                        format!("window slice failed: {e}"),
                    )
                })?;
            let proj_ctx = WindowProjCtx {
                server_kind: &server_kind,
                group_kind,
                read_only,
                origins: origins_for_blocking.as_ref(),
            };
            let proj = hydrate_window_projections(
                reader,
                &snap,
                &uncollapsed_snap,
                &mut slice,
                &proj_ctx,
            )?;
            Ok((slice, proj))
        })
    })
    .await;

    match sliced {
        Ok(Ok((slice, proj))) => assemble_window_wire_frame(
            id,
            slice,
            proj,
            origins_map.as_ref(),
            scores_map.as_ref(),
            search_like_fallback,
        ),
        Ok(Err((code, msg))) => error_frame(Some(id), code, msg),
        Err(err) => error_frame(
            Some(id),
            RpcErrorCode::InternalError,
            format!("view.window task failed: {err}"),
        ),
    }
}

/// Handle `view.next`.
pub(crate) async fn handle_view_next(
    id: u64,
    params_val: serde_json::Value,
    state: &Arc<DaemonState>,
    session: &str,
) -> RawFrame {
    let params: ViewNextParams =
        match serde_json::from_value(params_val) {
            Ok(p) => p,
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InvalidParams,
                    format!("invalid view.next params: {err}"),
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

    let snap_res = {
        let g = lock_entry(&entry_arc);
        match params.snap {
            Some(v) => g.ring.get_arc(v),
            None => {
                g.ring.current_arc().ok_or(ThreadError::SnapExpired {
                    requested: 0,
                    current: 0,
                })
            }
        }
    };
    let snap = match snap_res {
        Ok(s) => s,
        Err(err) => return snap_expired_frame(id, err),
    };

    let from_idx =
        params.from.and_then(|a| snap.index_of(Aid::new(a)));
    let dir = if params.dir < 0 {
        NavDir::Backward
    } else {
        NavDir::Forward
    };
    let count = params.n.max(1);

    let hit_idx = if params.pred == ViewNextPredWire::Subject {
        let Some(anchor_aid) = params
            .from
            .or_else(|| snap.entry_at(0).map(|e| i64::from(e.aid)))
        else {
            return response_frame(
                id,
                &ViewNextResult {
                    article_id: None,
                    index: None,
                    wrapped: false,
                },
                Vec::new(),
            );
        };
        let store = state.store.clone();
        let snap_for_q = Arc::clone(&snap);
        match tokio::task::spawn_blocking(move || {
            find_same_subject_step(
                &store,
                &snap_for_q,
                anchor_aid,
                from_idx,
                dir,
                count,
            )
        })
        .await
        {
            Ok(Ok(idx)) => idx,
            Ok(Err((code, msg))) => {
                return error_frame(Some(id), code, msg);
            }
            Err(err) => {
                return error_frame(
                    Some(id),
                    RpcErrorCode::InternalError,
                    format!("view.next task failed: {err}"),
                );
            }
        }
    } else {
        let pred = match params.pred {
            ViewNextPredWire::Unread => SnapshotNavPred::Unread,
            ViewNextPredWire::Any => SnapshotNavPred::Any,
            ViewNextPredWire::Unseen => SnapshotNavPred::Unseen,
            ViewNextPredWire::Best => SnapshotNavPred::Best,
            ViewNextPredWire::FirstUnread => {
                SnapshotNavPred::FirstUnread
            }
            ViewNextPredWire::Subject => SnapshotNavPred::Unread,
        };
        view_step_snapshot(&snap, from_idx, dir, pred, count, None)
    };

    let aid = hit_idx
        .and_then(|i| snap.entry_at(i))
        .map(|e| i64::from(e.aid));
    response_frame(
        id,
        &ViewNextResult {
            article_id: aid,
            index: hit_idx,
            wrapped: false,
        },
        Vec::new(),
    )
}

fn find_same_subject_step(
    store: &StoreHandles,
    snap: &ThreadSnapshot,
    anchor_aid: i64,
    from_idx: Option<usize>,
    dir: NavDir,
    count: usize,
) -> Result<Option<usize>, (RpcErrorCode, String)> {
    let (target_hash, aids) = store.with_reader(|reader| {
        reader
            .same_subject_aids(snap.group_id, snap.epoch, anchor_aid)
            .map_err(map_store_err)
    })?;
    let Some(sh) = target_hash else {
        return Ok(None);
    };
    let matching_aids: HashSet<u32> = aids.into_iter().collect();
    let hashes: Vec<Option<i64>> = snap
        .entries()
        .iter()
        .map(|e| matching_aids.contains(&e.aid).then_some(sh))
        .collect();
    Ok(view_step(
        snap.entries(),
        from_idx,
        dir,
        SnapshotNavPred::SameSubject(sh),
        count,
        Some(&hashes),
    ))
}
