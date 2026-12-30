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

//! `nnusctl search` and `nnusctl index` subcommands.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use nnus_core::{Aid, GroupId, ServerId, XdgPaths};
use nnus_index::{
    SearchIndex, SearchMode, SearchRequest, SearchScope,
};
use nnus_store::StoreReader;
use serde::Serialize;

use crate::args::{ArgCursor, next_opt, take_opt, usage_error};

#[derive(Debug, Serialize)]
struct SearchHitJson {
    aid: u32,
    date: Option<i64>,
    author: String,
    subject: String,
    groups: Vec<String>,
}

#[derive(Debug, Serialize)]
struct SearchCliOutput {
    query: String,
    total_matches: usize,
    truncated: bool,
    partial: bool,
    unindexed: usize,
    query_ms: f64,
    hits: Vec<SearchHitJson>,
}

fn resolve_db_and_index(
    db: Option<PathBuf>,
    index_dir: Option<PathBuf>,
) -> Result<(PathBuf, PathBuf), String> {
    let xdg = XdgPaths::from_env().map_err(|e| e.to_string())?;
    let derived_idx = if let Some(ref d) = db {
        d.parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join("index")
    } else {
        xdg.index_dir
    };
    let db_path = db.unwrap_or(xdg.meta_db);
    let idx_path = index_dir.unwrap_or(derived_idx);
    Ok((db_path, idx_path))
}

/// Execute `nnusctl search` against the local Tantivy index and
/// emit matching article summaries to `out`.
pub(crate) fn run_search(
    rest: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut query_parts: Vec<String> = Vec::new();
    let mut group_specs: Vec<String> = Vec::new();
    let mut server_spec: Option<String> = None;
    let mut limit: usize = 10_000;
    let mut db: Option<PathBuf> = None;
    let mut index_dir: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("nnusctl search", rest);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl search QUERY ",
                        "[--group SPEC]... [--server NAME] ",
                        "[--limit N] [--db FILE] ",
                        "[--index-dir DIR] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--db" => db = Some(take_opt!(cur.path("--db"), err)),
            "--index-dir" => {
                index_dir =
                    Some(take_opt!(cur.path("--index-dir"), err));
            }
            "--group" => {
                let g = take_opt!(cur.non_empty("--group"), err);
                if g.trim().is_empty() {
                    return usage_error(
                        err,
                        "nnusctl search: --group requires a value",
                    );
                }
                group_specs.push(g.to_owned());
            }
            "--server" => {
                let s = take_opt!(cur.non_empty("--server"), err);
                if s.trim().is_empty() {
                    return usage_error(
                        err,
                        "nnusctl search: --server requires a value",
                    );
                }
                server_spec = Some(s.to_owned());
            }
            "--limit" => {
                limit = take_opt!(
                    cur.parse_positive_usize("--limit"),
                    err
                );
            }
            other if other.starts_with("--") => {
                return usage_error(err, cur.unknown(other));
            }
            pos => query_parts.push(pos.to_owned()),
        }
    }
    take_opt!(cur.finish(), err);

    let query = query_parts.join(" ");
    if query.trim().is_empty() {
        let _ =
            writeln!(err, "nnusctl search: missing non-empty QUERY");
        return ExitCode::from(2);
    }
    if !group_specs.is_empty() && server_spec.is_some() {
        let _ = writeln!(
            err,
            "nnusctl search: cannot combine --group and --server"
        );
        return ExitCode::from(2);
    }

    let (db_path, idx_path) =
        match resolve_db_and_index(db, index_dir) {
            Ok(pair) => pair,
            Err(m) => {
                let _ = writeln!(err, "nnusctl search: {m}");
                return ExitCode::FAILURE;
            }
        };

    let reader = match StoreReader::open(&db_path) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "nnusctl search: {e}");
            return ExitCode::FAILURE;
        }
    };
    let index = match SearchIndex::open_or_create(&idx_path) {
        Ok(i) => i,
        Err(e) => {
            let _ = writeln!(err, "nnusctl search: {e}");
            return ExitCode::FAILURE;
        }
    };

    // Resolve optional scope.
    let scope = if !group_specs.is_empty() {
        let mut gids: Vec<GroupId> = Vec::new();
        for spec in &group_specs {
            match reader.resolve_group(spec) {
                Ok(Some(g)) => gids.push(g),
                Ok(None) => {
                    let _ = writeln!(
                        err,
                        "nnusctl search: group '{spec}' not found"
                    );
                    return ExitCode::FAILURE;
                }
                Err(e) => {
                    let _ = writeln!(err, "nnusctl search: {e}");
                    return ExitCode::FAILURE;
                }
            }
        }
        SearchScope::Groups(gids)
    } else if let Some(ref srv) = server_spec {
        match reader.server_by_name(srv) {
            Ok(Some(row)) => {
                SearchScope::Server(ServerId::new(row.id))
            }
            Ok(None) => {
                let _ = writeln!(
                    err,
                    "nnusctl search: server '{srv}' not found"
                );
                return ExitCode::FAILURE;
            }
            Err(e) => {
                let _ = writeln!(err, "nnusctl search: {e}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        SearchScope::All
    };

    let t0 = Instant::now();
    let outcome = match index.search(
        &reader,
        &SearchRequest {
            query: query.clone(),
            scope,
            mode: SearchMode::General,
            limit,
            within_aids: None,
            compute_scores: false,
        },
    ) {
        Ok(o) => o,
        Err(e) => {
            let _ = writeln!(err, "nnusctl search: {e}");
            return ExitCode::FAILURE;
        }
    };
    let query_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let aid_objs: Vec<Aid> = outcome
        .aids
        .iter()
        .map(|&a| Aid::new(i64::from(a)))
        .collect();
    let rows = match reader.index_articles_by_aids(&aid_objs) {
        Ok(v) => v,
        Err(e) => {
            let _ = writeln!(err, "nnusctl search: {e}");
            return ExitCode::FAILURE;
        }
    };
    let origins =
        match reader.article_active_memberships(&aid_objs, None) {
            Ok(m) => m,
            Err(e) => {
                let _ = writeln!(err, "nnusctl search: {e}");
                return ExitCode::FAILURE;
            }
        };

    let mut row_by_aid =
        std::collections::HashMap::with_capacity(rows.len());
    for r in rows {
        row_by_aid.insert(r.aid.get(), r);
    }

    let mut hits = Vec::with_capacity(outcome.aids.len());
    for aid_u32 in outcome.aids {
        let aid_i64 = i64::from(aid_u32);
        let (date, author, subject) = match row_by_aid.get(&aid_i64) {
            Some(r) => (
                r.date,
                r.author.clone().unwrap_or_default(),
                r.subject.clone().unwrap_or_default(),
            ),
            None => (None, String::new(), String::new()),
        };
        let groups: Vec<String> = origins
            .get(&aid_u32)
            .map(|list| {
                list.iter().map(|o| o.group_name.clone()).collect()
            })
            .unwrap_or_default();
        hits.push(SearchHitJson {
            aid: aid_u32,
            date,
            author,
            subject,
            groups,
        });
    }

    if json {
        let payload = SearchCliOutput {
            query,
            total_matches: outcome.total_matches,
            truncated: outcome.truncated,
            partial: outcome.partial,
            unindexed: outcome.unindexed,
            query_ms: (query_ms * 1000.0).round() / 1000.0,
            hits,
        };
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &payload)
        {
            let _ = writeln!(err, "nnusctl search: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        for h in &hits {
            let grp =
                h.groups.first().map(String::as_str).unwrap_or("-");
            let _ = writeln!(
                out,
                "{}\t{}\t{}\t{}",
                h.aid, grp, h.author, h.subject
            );
        }
        if outcome.partial {
            let _ = writeln!(
                err,
                "nnusctl search: partial results ({} unindexed)",
                outcome.unindexed
            );
        }
    }
    ExitCode::SUCCESS
}

/// Execute `nnusctl index status|sync|rebuild` to inspect, replay,
/// or rebuild the local Tantivy search index.
pub(crate) fn run_index(
    rest: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let Some(sub) = rest.first().map(String::as_str) else {
        print_index_help(out);
        return ExitCode::SUCCESS;
    };
    if matches!(sub, "-h" | "--help") {
        print_index_help(out);
        return ExitCode::SUCCESS;
    }
    if !matches!(sub, "status" | "sync" | "rebuild") {
        let _ = writeln!(
            err,
            "nnusctl index: unknown subcommand '{sub}'"
        );
        return ExitCode::from(2);
    }

    let mut db: Option<PathBuf> = None;
    let mut index_dir: Option<PathBuf> = None;
    let mut force_merge = false;
    let mut json = false;
    let mut cur = ArgCursor::new("nnusctl index", &rest[1..]);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                print_index_help(out);
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--force-merge" => force_merge = true,
            "--db" => db = Some(take_opt!(cur.path("--db"), err)),
            "--index-dir" => {
                index_dir =
                    Some(take_opt!(cur.path("--index-dir"), err));
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    let explicit_db = db.clone();
    let (db_path, idx_path) =
        match resolve_db_and_index(db, index_dir) {
            Ok(pair) => pair,
            Err(m) => {
                let _ = writeln!(err, "nnusctl index: {m}");
                return ExitCode::FAILURE;
            }
        };

    match sub {
        "status" => {
            let reader = match StoreReader::open(&db_path) {
                Ok(r) => r,
                Err(e) => {
                    let _ =
                        writeln!(err, "nnusctl index status: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let index = match SearchIndex::open_or_create(&idx_path) {
                Ok(i) => i,
                Err(e) => {
                    let _ =
                        writeln!(err, "nnusctl index status: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let st = match index.status(&reader) {
                Ok(s) => s,
                Err(e) => {
                    let _ =
                        writeln!(err, "nnusctl index status: {e}");
                    return ExitCode::FAILURE;
                }
            };
            if json {
                if let Err(e) =
                    serde_json::to_writer_pretty(&mut *out, &st)
                {
                    let _ =
                        writeln!(err, "nnusctl index status: {e}");
                    return ExitCode::FAILURE;
                }
                let _ = writeln!(out);
            } else {
                let _ = writeln!(
                    out,
                    "index_dir:     {}",
                    st.index_dir.display()
                );
                let _ = writeln!(
                    out,
                    "docs:          {} (header {}, body {})",
                    st.docs, st.header_docs, st.body_docs
                );
                let _ = writeln!(
                    out,
                    "index_bytes:   {}",
                    st.index_bytes
                );
                let _ = writeln!(
                    out,
                    "applied_seq:   {}",
                    st.applied_seq
                );
                let _ = writeln!(
                    out,
                    "queue_pending: {}",
                    st.queue_pending
                );
                let _ = writeln!(
                    out,
                    "needs_rebuild: {}",
                    st.needs_rebuild
                );
            }
            ExitCode::SUCCESS
        }
        "sync" => {
            let reader = match StoreReader::open(&db_path) {
                Ok(r) => r,
                Err(e) => {
                    let _ = writeln!(err, "nnusctl index sync: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let index = match SearchIndex::open_or_create(&idx_path) {
                Ok(i) => i,
                Err(e) => {
                    let _ = writeln!(err, "nnusctl index sync: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let mut resolver = nnus_sync::BodyResolver::new();
            let rep = match index.sync_from_queue_with_reader(
                &reader,
                force_merge,
                &mut resolver,
            ) {
                Ok(r) => r,
                Err(e) => {
                    let _ = writeln!(err, "nnusctl index sync: {e}");
                    return ExitCode::FAILURE;
                }
            };
            if rep.applied_seq > 0
                && let Ok(writer) = crate::lock::open_writer(
                    explicit_db.as_deref(),
                    &db_path,
                )
            {
                let _ = writer.prune_index_queue(rep.applied_seq);
                let _ = writer.shutdown();
            }
            if json {
                if let Err(e) =
                    serde_json::to_writer_pretty(&mut *out, &rep)
                {
                    let _ = writeln!(err, "nnusctl index sync: {e}");
                    return ExitCode::FAILURE;
                }
                let _ = writeln!(out);
            } else {
                let _ = writeln!(
                    out,
                    concat!(
                        "processed={} upserted={} bodies={} ",
                        "deleted={} seq={}"
                    ),
                    rep.entries_processed,
                    rep.docs_upserted,
                    rep.bodies_indexed,
                    rep.docs_deleted,
                    rep.applied_seq
                );
            }
            ExitCode::SUCCESS
        }
        "rebuild" => {
            let reader = match StoreReader::open(&db_path) {
                Ok(r) => r,
                Err(e) => {
                    let _ =
                        writeln!(err, "nnusctl index rebuild: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let index = match SearchIndex::open_or_create(&idx_path) {
                Ok(i) => i,
                Err(e) => {
                    let _ =
                        writeln!(err, "nnusctl index rebuild: {e}");
                    return ExitCode::FAILURE;
                }
            };
            let mut resolver = nnus_sync::BodyResolver::new();
            let rep = match index.rebuild_full_with_reader(
                &reader,
                force_merge,
                &mut resolver,
            ) {
                Ok(r) => r,
                Err(e) => {
                    let _ =
                        writeln!(err, "nnusctl index rebuild: {e}");
                    return ExitCode::FAILURE;
                }
            };
            if rep.applied_seq > 0
                && let Ok(writer) = crate::lock::open_writer(
                    explicit_db.as_deref(),
                    &db_path,
                )
            {
                let _ = writer.prune_index_queue(rep.applied_seq);
                let _ = writer.shutdown();
            }
            if json {
                if let Err(e) =
                    serde_json::to_writer_pretty(&mut *out, &rep)
                {
                    let _ =
                        writeln!(err, "nnusctl index rebuild: {e}");
                    return ExitCode::FAILURE;
                }
                let _ = writeln!(out);
            } else {
                let _ = writeln!(
                    out,
                    "docs={} bodies={} seq={} bytes={}",
                    rep.docs_indexed,
                    rep.bodies_indexed,
                    rep.applied_seq,
                    rep.index_bytes
                );
            }
            ExitCode::SUCCESS
        }
        _ => ExitCode::from(2),
    }
}

fn print_index_help(out: &mut impl Write) {
    let _ = writeln!(
        out,
        concat!(
            "Usage: nnusctl index status|sync|rebuild ",
            "[--db FILE] [--index-dir DIR] [--force-merge] [--json]"
        )
    );
}
