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

//! `nnusctl show` and `nnusctl stage stats` subcommands.

mod bench_mime;

use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};

use nnus_core::{Aid, XdgPaths};
use nnus_mime::{DecodeOptions, PartKind, decode_article};
use nnus_pack::{PackDict, PackReader};
use nnus_proto::{
    ArticleGetParams, ArticleGetResult, ArticlePartWire,
    ArticleRawParams, ArticleRawResult, ArticleThreadWire,
    HelloParams, HelloResult, PROTOCOL_VERSION, StageStatsResult,
};
use nnus_store::{ArticleState, StoreReader, XFLAG_FORGOTTEN};
use serde::Serialize;

pub(crate) use self::bench_mime::run_bench_mime;
use crate::args::{ArgCursor, next_opt, take_opt, usage_error};
use crate::lock::open_writer;
use crate::ping::{
    IpcError, connect_socket, resolve_socket_path, rpc_call,
};

static SHOW_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

/// Dispatch `nnusctl show AID [OPTIONS]`.
pub(crate) fn run_show(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut aid: Option<i64> = None;
    let mut raw = false;
    let mut prefer: Option<Vec<String>> = None;
    let mut quote_fold = true;
    let mut socket: Option<PathBuf> = None;
    let mut db: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("show", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl show AID [--raw] ",
                        "[--prefer TYPE[,TYPE...]] ",
                        "[--no-quote-fold] ",
                        "[--socket PATH | --db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--raw" => raw = true,
            "--no-quote-fold" => quote_fold = false,
            "--json" => json = true,
            "--prefer" => {
                let v = take_opt!(cur.value("--prefer"), err);
                let list: Vec<String> = v
                    .split(',')
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .collect();
                if list.is_empty() {
                    return usage_error(
                        err,
                        "show: --prefer list cannot be empty",
                    );
                }
                prefer = Some(list);
            }
            "--socket" => {
                socket = Some(take_opt!(cur.path("--socket"), err));
            }
            "--db" => db = Some(take_opt!(cur.path("--db"), err)),
            other if !other.starts_with('-') && aid.is_none() => {
                match other.parse::<i64>() {
                    Ok(v) if v > 0 => aid = Some(v),
                    _ => {
                        return usage_error(
                            err,
                            format!(
                                "show: invalid article id '{other}'"
                            ),
                        );
                    }
                }
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let Some(aid_val) = aid else {
        let _ = writeln!(err, "show: AID is required");
        return ExitCode::from(2);
    };

    let prefer_list = prefer.unwrap_or_else(|| {
        vec!["text/plain".to_owned(), "text/html".to_owned()]
    });

    // Use daemon IPC when `--socket` is explicit, or when `--db` is
    // omitted and the default daemon socket exists.
    let use_ipc = if socket.is_some() {
        true
    } else if db.is_some() {
        false
    } else {
        resolve_socket_path(None)
            .map(|p| p.exists())
            .unwrap_or(false)
    };

    let res = if use_ipc {
        show_via_daemon(
            socket.as_deref(),
            aid_val,
            raw,
            prefer_list,
            quote_fold,
            json,
            out,
        )
    } else {
        show_standalone(
            db.as_deref(),
            aid_val,
            raw,
            prefer_list,
            quote_fold,
            json,
            out,
        )
        .map_err(IpcError::Other)
    };

    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(ipc_err) => {
            let _ = writeln!(err, "show: {}", ipc_err.message());
            ipc_err.exit_code()
        }
    }
}

/// Dispatch `nnusctl stage stats [--socket PATH] [--json]`.
pub(crate) fn run_stage(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") | None => {
            let _ = writeln!(
                out,
                "Usage: nnusctl stage stats [--socket PATH] [--json]"
            );
            ExitCode::SUCCESS
        }
        Some("stats") => run_stage_stats(&args[1..], out, err),
        Some(other) => {
            let _ = writeln!(
                err,
                concat!(
                    "stage: unknown subcommand '{}' ",
                    "(expected 'stats')"
                ),
                other
            );
            ExitCode::from(2)
        }
    }
}

fn run_stage_stats(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut socket: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("stage stats", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl stage stats ",
                        "[--socket PATH] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--socket" => {
                socket = Some(take_opt!(cur.path("--socket"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let res = (|| -> Result<StageStatsResult, IpcError> {
        let mut stream = connect_and_hello(socket.as_deref())?.0;
        let (val, _) = rpc_call(
            &mut stream,
            2,
            "stage.stats",
            &serde_json::json!({}),
            Vec::new(),
        )?;
        serde_json::from_value(val).map_err(|e| {
            IpcError::Other(format!("invalid stage.stats reply: {e}"))
        })
    })();

    match res {
        Ok(stats) => {
            if json {
                if let Err(e) =
                    serde_json::to_writer_pretty(&mut *out, &stats)
                {
                    let _ = writeln!(err, "stage stats: {e}");
                    return ExitCode::FAILURE;
                }
                let _ = writeln!(out);
            } else {
                let _ = writeln!(
                    out,
                    concat!(
                        "stage enabled={} bytes_used={} files={} ",
                        "sessions={} evictions={} evicted_bytes={} ",
                        "session_quota={} global_quota={}"
                    ),
                    stats.enabled,
                    stats.bytes_used,
                    stats.files,
                    stats.sessions,
                    stats.evictions,
                    stats.evicted_bytes,
                    stats.session_quota_bytes,
                    stats.global_quota_bytes,
                );
            }
            ExitCode::SUCCESS
        }
        Err(ipc_err) => {
            let _ =
                writeln!(err, "stage stats: {}", ipc_err.message());
            ipc_err.exit_code()
        }
    }
}

fn connect_and_hello(
    socket: Option<&Path>,
) -> Result<(UnixStream, HelloResult), IpcError> {
    let mut stream = connect_socket(socket)?;

    let seq = SHOW_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let session =
        format!("nnusctl-show-{}-{seq}", std::process::id());
    let params = HelloParams {
        proto: PROTOCOL_VERSION,
        client: format!("nnusctl/{}", nnus_core::PACKAGE_VERSION),
        emacs: None,
        session,
    };
    let (val, _) =
        rpc_call(&mut stream, 1, "hello", &params, Vec::new())?;
    let hello: HelloResult = serde_json::from_value(val)
        .map_err(|e| format!("invalid hello reply: {e}"))?;
    Ok((stream, hello))
}

#[derive(Debug, Serialize)]
struct RawShowJson {
    aid: i64,
    bytes: usize,
    mode: String,
    text: String,
}

fn show_via_daemon(
    socket: Option<&Path>,
    aid: i64,
    raw: bool,
    prefer: Vec<String>,
    quote_fold: bool,
    json: bool,
    out: &mut impl Write,
) -> Result<(), IpcError> {
    let (mut stream, _hello) = connect_and_hello(socket)?;

    if raw {
        let params = ArticleRawParams { aid };
        let (val, blob) = rpc_call(
            &mut stream,
            2,
            "article.raw",
            &params,
            Vec::new(),
        )?;
        let res: ArticleRawResult = serde_json::from_value(val)
            .map_err(|e| format!("invalid article.raw reply: {e}"))?;
        let raw_bytes = if let Some(ref fpath) = res.file {
            fs::read(fpath)
                .map_err(|e| format!("read {fpath}: {e}"))?
        } else {
            blob
        };
        if json {
            let obj = RawShowJson {
                aid: res.aid,
                bytes: res.bytes,
                mode: res.mode,
                text: String::from_utf8_lossy(&raw_bytes)
                    .into_owned(),
            };
            serde_json::to_writer_pretty(&mut *out, &obj)
                .map_err(|e| e.to_string())?;
            writeln!(out).map_err(|e| e.to_string())?;
        } else {
            out.write_all(&raw_bytes).map_err(|e| e.to_string())?;
        }
        return Ok(());
    }

    let params = ArticleGetParams {
        aid,
        prefer,
        raw: false,
        quote_fold,
        headers: nnus_proto::ArticleHeadersWire::Standard,
        charset: None,
        wash: None,
        select: false,
        view: None,
        group: None,
        fetch: true,
    };
    let (val, blob) =
        rpc_call(&mut stream, 2, "article.get", &params, Vec::new())?;
    let res: ArticleGetResult = serde_json::from_value(val)
        .map_err(|e| format!("invalid article.get reply: {e}"))?;

    if json {
        let mut parts = Vec::with_capacity(res.parts.len());
        for p in res.parts {
            let text = match p.kind.as_str() {
                "image" | "attachment" => None,
                _ => {
                    if let Some(ref fpath) = p.file {
                        let data = fs::read(fpath).map_err(|e| {
                            format!("read {fpath}: {e}")
                        })?;
                        Some(
                            String::from_utf8_lossy(&data)
                                .into_owned(),
                        )
                    } else if let Some([off, len]) = p.blob {
                        let end = off.checked_add(len).ok_or_else(
                            || "blob slice overflow".to_owned(),
                        )?;
                        let slice =
                            blob.get(off..end).ok_or_else(|| {
                                "blob slice out of range".to_owned()
                            })?;
                        Some(
                            String::from_utf8_lossy(slice)
                                .into_owned(),
                        )
                    } else {
                        None
                    }
                }
            };
            parts.push(StandalonePartJson {
                id: p.id,
                kind: p.kind,
                mime: p.mime,
                charset_orig: p.charset_orig,
                name: p.name,
                depth: p.depth,
                fold: p.fold,
                bytes: p.bytes,
                lines: p.lines,
                w: p.w,
                h: p.h,
                text,
            });
        }
        let obj = StandaloneShowJson {
            aid: res.aid,
            state: res.state,
            mime_class: res.mime_class,
            headers: res.headers,
            parts,
            thread: res.thread,
        };
        serde_json::to_writer_pretty(&mut *out, &obj)
            .map_err(|e| e.to_string())?;
        writeln!(out).map_err(|e| e.to_string())?;
        return Ok(());
    }

    render_article_wire(&res, &blob, out).map_err(IpcError::Other)
}

#[derive(Debug, Serialize)]
struct StandaloneShowJson {
    aid: i64,
    state: i64,
    mime_class: u32,
    headers: Vec<[String; 2]>,
    parts: Vec<StandalonePartJson>,
    thread: ArticleThreadWire,
}

#[derive(Debug, Serialize)]
struct StandalonePartJson {
    id: u32,
    kind: String,
    mime: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    charset_orig: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    depth: Option<u16>,
    fold: bool,
    bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    lines: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    w: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    h: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
}

fn show_standalone(
    explicit_db: Option<&Path>,
    aid: i64,
    raw: bool,
    prefer: Vec<String>,
    quote_fold: bool,
    json: bool,
    out: &mut impl Write,
) -> Result<(), String> {
    let (db_path, default_cache_dir) = if let Some(p) = explicit_db {
        let cdir = p
            .parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join("cache");
        (p.to_path_buf(), cdir)
    } else {
        let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
        (xdg.meta_db, xdg.cache_pack_dir)
    };

    let mut reader =
        StoreReader::open(&db_path).map_err(|e| e.to_string())?;
    let mut rec = reader
        .article_record(Aid::new(aid))
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("article {aid} not found"))?;
    if rec.loc.is_none()
        && rec.state == ArticleState::Overview.as_i64()
        && (rec.xflags & XFLAG_FORGOTTEN) != 0
        && let Some(endpoint) = reader
            .article_endpoint_by_kind(Aid::new(aid), "nntp")
            .map_err(|e| e.to_string())?
    {
        let cache_dir = reader
            .cache_pack_dir_hint()
            .ok()
            .flatten()
            .unwrap_or(default_cache_dir);
        drop(reader);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let writer = open_writer(explicit_db, &db_path)?;
        let readers =
            nnus_store::StoreReaderPool::new(db_path.clone(), 2);
        let res =
            rt.block_on(nnus_sync::restore_forgotten_nntp_article(
                &writer,
                &readers,
                Aid::new(aid),
                &endpoint,
                &cache_dir,
                None,
            ));
        let _ = writer.shutdown();
        let outcome = res.map_err(|e| e.to_string())?;
        if matches!(
            outcome,
            nnus_sync::ForgottenRestoreOutcome::RemoteAbsent
        ) {
            return Err(format!(
                concat!(
                    "article {aid} unavailable on remote server ",
                    "(430); kept forgotten"
                ),
                aid = aid
            ));
        }

        reader =
            StoreReader::open(&db_path).map_err(|e| e.to_string())?;
        rec = reader
            .article_record(Aid::new(aid))
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("article {aid} not found"))?;
    }
    let Some(loc) = rec.loc else {
        return Err(format!(
            "article {aid} has no cached body (state={})",
            rec.state
        ));
    };
    let Some(ploc) = reader
        .pack_location(loc.pack_id())
        .map_err(|e| e.to_string())?
    else {
        return Err(format!("pack {} not registered", loc.pack_id()));
    };
    let dict = if let Some(ref dp) = ploc.dict_path {
        Some(
            PackDict::load(ploc.dict_id, &ploc.dict_scope, dp)
                .map_err(|e| e.to_string())?,
        )
    } else {
        None
    };
    let pr = PackReader::open(&ploc.path, dict.as_ref())
        .map_err(|e| e.to_string())?;
    let pack_rec = pr
        .read_at(loc.offset(), rec.bytes)
        .map_err(|e| e.to_string())?;

    if raw {
        if json {
            let meta = RawShowJson {
                aid,
                bytes: pack_rec.raw.len(),
                mode: "standalone".to_owned(),
                text: String::from_utf8_lossy(&pack_rec.raw)
                    .into_owned(),
            };
            serde_json::to_writer_pretty(&mut *out, &meta)
                .map_err(|e| e.to_string())?;
            writeln!(out).map_err(|e| e.to_string())?;
        } else {
            out.write_all(&pack_rec.raw)
                .map_err(|e| e.to_string())?;
        }
        return Ok(());
    }

    let opts = DecodeOptions {
        prefer,
        quote_fold,
        ..DecodeOptions::default()
    };
    let decoded = decode_article(&pack_rec.raw, &opts);

    if json {
        let parts = decoded
            .parts
            .into_iter()
            .map(|p| {
                let bytes = p.payload.len();
                let text = match p.kind {
                    PartKind::Image | PartKind::Attachment => None,
                    _ => p.payload.as_text().map(str::to_owned),
                };
                StandalonePartJson {
                    id: p.id,
                    kind: p.kind.as_str().to_owned(),
                    mime: p.mime,
                    charset_orig: p.charset_orig,
                    name: p.name,
                    depth: p.depth,
                    fold: p.fold,
                    bytes,
                    lines: p.lines,
                    w: p.width,
                    h: p.height,
                    text,
                }
            })
            .collect();
        let obj = StandaloneShowJson {
            aid,
            state: rec.state,
            mime_class: decoded.mime_class.bits(),
            headers: decoded
                .headers
                .into_iter()
                .map(|(k, v)| [k, v])
                .collect(),
            parts,
            thread: ArticleThreadWire {
                parent: rec.parent,
                root: rec.root,
                depth: rec.depth,
            },
        };
        serde_json::to_writer_pretty(&mut *out, &obj)
            .map_err(|e| e.to_string())?;
        writeln!(out).map_err(|e| e.to_string())?;
        return Ok(());
    }

    let mut blob = Vec::new();
    let mut wire_parts = Vec::with_capacity(decoded.parts.len());
    for p in decoded.parts {
        let bytes = p.payload.as_bytes();
        let len = bytes.len();
        let part_blob = match p.kind {
            PartKind::Image | PartKind::Attachment => None,
            _ => {
                let off = blob.len();
                blob.extend_from_slice(bytes);
                Some([off, len])
            }
        };
        wire_parts.push(ArticlePartWire {
            id: p.id,
            kind: p.kind.as_str().to_owned(),
            mime: p.mime,
            charset_orig: p.charset_orig,
            name: p.name,
            depth: p.depth,
            fold: p.fold,
            bytes: len,
            lines: p.lines,
            w: p.width,
            h: p.height,
            blob: part_blob,
            file: None,
        });
    }
    let res = ArticleGetResult {
        aid,
        state: rec.state,
        mime_class: decoded.mime_class.bits(),
        headers: decoded
            .headers
            .into_iter()
            .map(|(k, v)| [k, v])
            .collect(),
        parts: wire_parts,
        crypto: Vec::new(),
        thread: ArticleThreadWire {
            parent: rec.parent,
            root: rec.root,
            depth: rec.depth,
        },
        unread: None,
        mflags: None,
        xref: Vec::new(),
        fetched_remote: false,
        date_epoch: decoded.date_epoch,
    };
    render_article_wire(&res, &blob, out)
}

fn render_article_wire(
    res: &ArticleGetResult,
    blob: &[u8],
    out: &mut impl Write,
) -> Result<(), String> {
    for [k, v] in &res.headers {
        writeln!(out, "{k}: {v}").map_err(|e| e.to_string())?;
    }
    writeln!(
        out,
        "--- aid={} state={} mime_class=0x{:02x} parts={} ---",
        res.aid,
        res.state,
        res.mime_class,
        res.parts.len()
    )
    .map_err(|e| e.to_string())?;

    for p in &res.parts {
        match p.kind.as_str() {
            "image" => {
                let dims = match (p.w, p.h) {
                    (Some(w), Some(h)) => format!(" {w}x{h}"),
                    _ => String::new(),
                };
                let loc = p
                    .file
                    .as_deref()
                    .map(|f| format!(" file={f}"))
                    .unwrap_or_default();
                writeln!(
                    out,
                    "[part {} image {}{} {}B{}]",
                    p.id, p.mime, dims, p.bytes, loc
                )
                .map_err(|e| e.to_string())?;
            }
            "attachment" => {
                let name = p.name.as_deref().unwrap_or("unnamed");
                writeln!(
                    out,
                    "[part {} attachment {} \"{}\" {}B]",
                    p.id, p.mime, name, p.bytes
                )
                .map_err(|e| e.to_string())?;
            }
            _ => {
                let text = if let Some(ref fpath) = p.file {
                    fs::read_to_string(fpath)
                        .map_err(|e| format!("read {fpath}: {e}"))?
                } else if let Some([off, len]) = p.blob {
                    let end =
                        off.checked_add(len).ok_or_else(|| {
                            "blob slice overflow".to_owned()
                        })?;
                    let slice =
                        blob.get(off..end).ok_or_else(|| {
                            "blob slice out of range".to_owned()
                        })?;
                    String::from_utf8_lossy(slice).into_owned()
                } else {
                    String::new()
                };
                writeln!(
                    out,
                    "[part {} {} ({}, {}B){}]",
                    p.id,
                    p.kind,
                    p.mime,
                    p.bytes,
                    if p.fold { " fold" } else { "" }
                )
                .map_err(|e| e.to_string())?;
                writeln!(out, "{text}").map_err(|e| e.to_string())?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_article_wire_rejects_out_of_range_blob_without_panic() {
        let res = ArticleGetResult {
            aid: 1,
            state: 2,
            mime_class: 0,
            headers: Vec::new(),
            parts: vec![ArticlePartWire {
                id: 1,
                kind: "text".to_owned(),
                mime: "text/plain".to_owned(),
                charset_orig: None,
                name: None,
                depth: None,
                fold: false,
                bytes: 10,
                lines: Some(1),
                w: None,
                h: None,
                blob: Some([999, 10]),
                file: None,
            }],
            crypto: Vec::new(),
            thread: ArticleThreadWire {
                parent: None,
                root: Some(1),
                depth: 0,
            },
            unread: None,
            mflags: None,
            xref: Vec::new(),
            fetched_remote: false,
            date_epoch: None,
        };
        let mut out = Vec::new();
        let err = render_article_wire(&res, b"", &mut out);
        assert!(err.is_err());
    }
}
