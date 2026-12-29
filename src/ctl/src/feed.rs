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

//! `nnusctl feed` subscription management and OPML import/export
//! subcommands.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use nnus_proto::FeedAddParams;
use nnus_store::{
    LEVEL_DEFAULT_SUBSCRIBED, StoreReader, StoreReaderPool,
    validate_group_level,
};
use nnus_sync::{
    AddFeedOptions, FeedHttpClient, OpmlImportOptions,
    export_opml_from_store, import_opml_to_store,
    parse_feed_group_params, parse_topic_path, poll_feed_group,
    register_feed_group,
};
use serde::Serialize;

use crate::args::{ArgCursor, next_opt, take_opt, usage_error};
use crate::lock::open_writer;
use crate::ping::execute_rpc;
use crate::server::resolve_db_path;
use crate::sync::{build_runtime, resolve_cache_dir};

/// Dispatch `nnusctl feed <add|list|opml-import|opml-export>`.
pub(crate) fn run_feed(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") | None => {
            print_feed_help(out);
            ExitCode::SUCCESS
        }
        Some("add") => run_add(&args[1..], out, err),
        Some("list") => run_list(&args[1..], out, err),
        Some("opml-import") => run_opml_import(&args[1..], out, err),
        Some("opml-export") => run_opml_export(&args[1..], out, err),
        Some(other) => {
            let _ =
                writeln!(err, "feed: unknown subcommand '{other}'");
            ExitCode::from(2)
        }
    }
}

fn print_feed_help(out: &mut impl Write) {
    let _ = writeln!(out, "Usage: nnusctl feed COMMAND [OPTIONS]");
    let _ = writeln!(out);
    let _ = writeln!(out, "Commands:");
    let _ = writeln!(
        out,
        "  add URL          subscribe to an RSS/Atom/JSON feed"
    );
    let _ = writeln!(
        out,
        "  list             list configured feeds and poll state"
    );
    let _ = writeln!(
        out,
        "  opml-import FILE import OPML feeds and topic folders"
    );
    let _ = writeln!(
        out,
        "  opml-export      export feed groups and topics as OPML 2.0"
    );
}

#[derive(Debug, Serialize)]
struct FeedAddCliReport {
    gid: i64,
    name: String,
    url: String,
    added: usize,
    updated: usize,
    unread: i64,
    fetched: bool,
}

fn run_add(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut url: Option<String> = None;
    let mut name: Option<String> = None;
    let mut interval_secs: Option<u64> = None;
    let mut level: Option<i64> = None;
    let mut topic: Option<String> = None;
    let mut refresh_unread = false;
    let mut no_fetch = false;
    let mut socket_opt: Option<PathBuf> = None;
    let mut db_opt: Option<PathBuf> = None;
    let mut cache_dir_opt: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("feed add", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl feed add URL [--name NAME] ",
                        "[--interval SECS] [--level N] ",
                        "[--topic TOPIC] [--refresh-unread] ",
                        "[--no-fetch] [--socket PATH | --db FILE] ",
                        "[--cache-dir DIR] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--refresh-unread" => refresh_unread = true,
            "--no-fetch" => no_fetch = true,
            "--name" => {
                name = Some(
                    take_opt!(cur.non_empty("--name"), err)
                        .to_owned(),
                );
            }
            "--interval" => {
                let iv: u64 = take_opt!(cur.parse("--interval"), err);
                if iv == 0 {
                    return usage_error(
                        err,
                        "feed add: --interval must be >= 1",
                    );
                }
                interval_secs = Some(iv);
            }
            "--level" => {
                let lv: i64 = take_opt!(cur.parse("--level"), err);
                if validate_group_level(lv).is_err() {
                    return usage_error(
                        err,
                        "feed add: --level must be within 1..=9",
                    );
                }
                level = Some(lv);
            }
            "--topic" => {
                topic = Some(
                    take_opt!(cur.non_empty("--topic"), err)
                        .to_owned(),
                );
            }
            "--socket" => {
                socket_opt =
                    Some(take_opt!(cur.path("--socket"), err));
            }
            "--db" => {
                db_opt = Some(take_opt!(cur.path("--db"), err));
            }
            "--cache-dir" => {
                cache_dir_opt =
                    Some(take_opt!(cur.path("--cache-dir"), err));
            }
            other if !other.starts_with('-') => {
                if url.is_some() {
                    return usage_error(
                        err,
                        format!(
                            "feed add: unexpected argument '{other}'"
                        ),
                    );
                }
                if other.trim().is_empty() {
                    return usage_error(
                        err,
                        "feed add: URL cannot be empty",
                    );
                }
                url = Some(other.to_owned());
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let Some(feed_url) = url else {
        return usage_error(err, "feed add: URL is required");
    };

    if let Some(ref sock) = socket_opt {
        let params = FeedAddParams {
            url: feed_url,
            name,
            interval_secs,
            level,
            topic,
            refresh_unread_on_update: refresh_unread,
            no_fetch,
            sync: true,
        };
        let pval = match serde_json::to_value(&params) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(err, "feed add: {e}");
                return ExitCode::FAILURE;
            }
        };
        let res = match execute_rpc(Some(sock), "feed.add", &pval) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(err, "feed add: {}", e.message());
                return e.exit_code();
            }
        };
        if json {
            if let Err(e) =
                serde_json::to_writer_pretty(&mut *out, &res)
            {
                let _ = writeln!(err, "feed add: {e}");
                return ExitCode::FAILURE;
            }
            let _ = writeln!(out);
        } else {
            let _ = writeln!(
                out,
                "feed gid={} name={} added={} unread={} url={}",
                res["group_id"].as_i64().unwrap_or(0),
                res["name"].as_str().unwrap_or(""),
                res["added"].as_u64().unwrap_or(0),
                res["unread"].as_i64().unwrap_or(0),
                res["url"].as_str().unwrap_or(""),
            );
        }
        return ExitCode::SUCCESS;
    }

    let db = match resolve_db_path(db_opt.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "feed add: {e}");
            return ExitCode::FAILURE;
        }
    };
    let cache_dir = match resolve_cache_dir(cache_dir_opt.as_deref())
    {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "feed add: {e}");
            return ExitCode::FAILURE;
        }
    };
    let writer = match open_writer(db_opt.as_deref(), &db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "feed add: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writer.shutdown();
            let _ = writeln!(err, "feed add: {e}");
            return ExitCode::FAILURE;
        }
    };

    let opts = AddFeedOptions {
        url: feed_url,
        name,
        html_url: None,
        interval_secs,
        level,
        topic_path: parse_topic_path(topic.as_deref()),
        refresh_unread_on_update: refresh_unread,
    };
    let reg = match register_feed_group(&writer, &reader, &opts) {
        Ok(r) => r,
        Err(e) => {
            drop(reader);
            let _ = writer.shutdown();
            let _ = writeln!(err, "feed add: {e}");
            return ExitCode::FAILURE;
        }
    };
    drop(reader);

    let report = if no_fetch {
        let _ = writer.shutdown();
        FeedAddCliReport {
            gid: reg.group_id.get(),
            name: reg.name,
            url: reg.params.url,
            added: 0,
            updated: 0,
            unread: 0,
            fetched: false,
        }
    } else {
        let rt = match build_runtime() {
            Ok(r) => r,
            Err(e) => {
                let _ = writer.shutdown();
                let _ = writeln!(err, "feed add: {e}");
                return ExitCode::FAILURE;
            }
        };
        let pool = StoreReaderPool::new(db.clone(), 4);
        let client = FeedHttpClient::new();
        let res = rt.block_on(poll_feed_group(
            &writer,
            &pool,
            &client,
            &cache_dir,
            reg.group_id,
            true,
        ));
        let _ = writer.shutdown();
        match res {
            Ok(rep) => FeedAddCliReport {
                gid: rep.group_id,
                name: rep.name,
                url: rep.url,
                added: rep.added,
                updated: rep.updated,
                unread: rep.unread,
                fetched: true,
            },
            Err(e) => {
                let _ = writeln!(err, "feed add: {e}");
                return ExitCode::FAILURE;
            }
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "feed add: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "feed gid={} name={} added={} updated={} ",
                "unread={} url={}"
            ),
            report.gid,
            report.name,
            report.added,
            report.updated,
            report.unread,
            report.url,
        );
    }
    ExitCode::SUCCESS
}

#[derive(Debug, Serialize)]
struct FeedListItem {
    gid: i64,
    name: String,
    level: i64,
    unread: i64,
    url: String,
    interval_secs: u64,
    topic_path: Vec<String>,
    last_fetch: Option<i64>,
    next_fetch: Option<i64>,
    http_status: Option<i64>,
    error: Option<String>,
}

fn run_list(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut db_opt: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("feed list", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    "Usage: nnusctl feed list [--db FILE] [--json]"
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--db" => {
                db_opt = Some(take_opt!(cur.path("--db"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let db = match resolve_db_path(db_opt.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "feed list: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "feed list: {e}");
            return ExitCode::FAILURE;
        }
    };
    let rows = match reader.list_feed_groups() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "feed list: {e}");
            return ExitCode::FAILURE;
        }
    };

    let items: Vec<FeedListItem> = rows
        .into_iter()
        .map(|row| {
            let params = parse_feed_group_params(Some(&row.params));
            let (url, interval_secs) = match params {
                Some(p) => (p.url, p.interval_secs),
                None => (String::new(), 0),
            };
            FeedListItem {
                gid: row.group_id.get(),
                name: row.name,
                level: row.level,
                unread: row.unread,
                url,
                interval_secs,
                topic_path: row.topic_path,
                last_fetch: row
                    .state
                    .as_ref()
                    .and_then(|s| s.last_fetch),
                next_fetch: row
                    .state
                    .as_ref()
                    .and_then(|s| s.next_fetch),
                http_status: row
                    .state
                    .as_ref()
                    .and_then(|s| s.http_status),
                error: row.state.and_then(|s| s.error),
            }
        })
        .collect();

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &items)
        {
            let _ = writeln!(err, "feed list: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        for it in &items {
            let topic = if it.topic_path.is_empty() {
                "-".to_owned()
            } else {
                it.topic_path.join("/")
            };
            let _ = writeln!(
                out,
                "{}\tL{}\tunread={}\t{}\t{}\t{}",
                it.gid, it.level, it.unread, topic, it.name, it.url
            );
        }
    }
    ExitCode::SUCCESS
}

fn run_opml_import(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut file_opt: Option<PathBuf> = None;
    let mut level = LEVEL_DEFAULT_SUBSCRIBED;
    let mut interval_secs: Option<u64> = None;
    let mut map_topics = true;
    let mut db_opt: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("feed opml-import", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl feed opml-import FILE ",
                        "[--level N] [--interval SECS] ",
                        "[--no-topics] [--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--no-topics" => map_topics = false,
            "--level" => {
                let lv: i64 = take_opt!(cur.parse("--level"), err);
                if validate_group_level(lv).is_err() {
                    return usage_error(
                        err,
                        "feed opml-import: --level must be 1..=9",
                    );
                }
                level = lv;
            }
            "--interval" => {
                let iv: u64 = take_opt!(cur.parse("--interval"), err);
                if iv == 0 {
                    return usage_error(
                        err,
                        "feed opml-import: --interval must be >= 1",
                    );
                }
                interval_secs = Some(iv);
            }
            "--db" => {
                db_opt = Some(take_opt!(cur.path("--db"), err));
            }
            other if !other.starts_with('-') => {
                if file_opt.is_some() {
                    return usage_error(
                        err,
                        format!(
                            "feed opml-import: unexpected '{other}'"
                        ),
                    );
                }
                if other.trim().is_empty() {
                    return usage_error(
                        err,
                        "feed opml-import: FILE cannot be empty",
                    );
                }
                file_opt = Some(PathBuf::from(other));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let Some(opml_path) = file_opt else {
        return usage_error(
            err,
            "feed opml-import: FILE is required",
        );
    };
    let bytes = match fs::read(&opml_path) {
        Ok(b) => b,
        Err(e) => {
            let _ = writeln!(
                err,
                "feed opml-import: {}: {e}",
                opml_path.display()
            );
            return ExitCode::FAILURE;
        }
    };

    let db = match resolve_db_path(db_opt.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "feed opml-import: {e}");
            return ExitCode::FAILURE;
        }
    };
    let writer = match open_writer(db_opt.as_deref(), &db) {
        Ok(w) => w,
        Err(e) => {
            let _ = writeln!(err, "feed opml-import: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writer.shutdown();
            let _ = writeln!(err, "feed opml-import: {e}");
            return ExitCode::FAILURE;
        }
    };

    let opts = OpmlImportOptions {
        level,
        interval_secs,
        map_topics,
    };
    let res = import_opml_to_store(&writer, &reader, &bytes, &opts);
    drop(reader);
    let _ = writer.shutdown();
    let report = match res {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "feed opml-import: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "feed opml-import: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            "opml-import total={} added={} updated={} skipped={}",
            report.total,
            report.added,
            report.updated,
            report.skipped
        );
    }
    ExitCode::SUCCESS
}

fn run_opml_export(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut out_file: Option<PathBuf> = None;
    let mut title = "nnus Feeds".to_owned();
    let mut db_opt: Option<PathBuf> = None;
    let mut cur = ArgCursor::new("feed opml-export", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl feed opml-export ",
                        "[--out FILE] [--title TITLE] [--db FILE]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--out" => {
                out_file = Some(take_opt!(cur.path("--out"), err));
            }
            "--title" => {
                title = take_opt!(cur.non_empty("--title"), err)
                    .to_owned();
            }
            "--db" => {
                db_opt = Some(take_opt!(cur.path("--db"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let db = match resolve_db_path(db_opt.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "feed opml-export: {e}");
            return ExitCode::FAILURE;
        }
    };
    let reader = match StoreReader::open(&db) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "feed opml-export: {e}");
            return ExitCode::FAILURE;
        }
    };
    let xml = match export_opml_from_store(&reader, &title) {
        Ok(s) => s,
        Err(e) => {
            let _ = writeln!(err, "feed opml-export: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(ref dest) = out_file {
        if let Err(e) = fs::write(dest, xml.as_bytes()) {
            let _ = writeln!(
                err,
                "feed opml-export: {}: {e}",
                dest.display()
            );
            return ExitCode::FAILURE;
        }
    } else if let Err(e) = out.write_all(xml.as_bytes()) {
        let _ = writeln!(err, "feed opml-export: {e}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
