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

//! `nnusctl refer` ancestor, thread, and Message-ID referral command.

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use nnus_core::Aid;
use nnus_store::StoreReaderPool;
use nnus_sync::{
    DEFAULT_REFER_THREAD_LIMIT, ReferArticleConfig, ReferConfig,
    ReferDepth, ReferThreadConfig, refer_ancestors, refer_article,
    refer_thread,
};

use crate::args::{ArgCursor, next_opt, take_opt, usage_error};
use crate::server::{resolve_db_path, resolve_nntp_for_cli};
use crate::sync::{build_runtime, resolve_cache_dir};

/// Dispatch `nnusctl refer` (`AID`, `--thread AID`, or `--mid MID`).
pub(crate) fn run_refer(
    args: &[String],
    out: &mut impl Write,
    err: &mut impl Write,
) -> ExitCode {
    let mut aid: Option<Aid> = None;
    let mut depth: Option<ReferDepth> = None;
    let mut thread_mode = false;
    let mut mid_spec: Option<String> = None;
    let mut group_scope: Option<String> = None;
    let mut limit = DEFAULT_REFER_THREAD_LIMIT;
    let mut server_opt: Option<String> = None;
    let mut endpoint_opt: Option<String> = None;
    let mut config_opt: Option<PathBuf> = None;
    let mut db_path: Option<PathBuf> = None;
    let mut cache_dir: Option<PathBuf> = None;
    let mut dict_path: Option<PathBuf> = None;
    let mut json = false;
    let mut cur = ArgCursor::new("refer", args);

    loop {
        match next_opt!(cur, err) {
            "-h" | "--help" => {
                let _ = writeln!(
                    out,
                    concat!(
                        "Usage: nnusctl refer ",
                        "(AID [--parent [N] | --root] | ",
                        "--thread AID [--group GROUP] [--limit N] | ",
                        "--mid MID) ",
                        "[--server NAME] [--endpoint HOST:PORT] ",
                        "[--config FILE] [--cache-dir DIR] ",
                        "[--dict FILE] [--db FILE] [--json]"
                    )
                );
                return ExitCode::SUCCESS;
            }
            "--json" => json = true,
            "--root" => depth = Some(ReferDepth::Root),
            "--thread" => {
                thread_mode = true;
                if aid.is_none() && cur.peek_non_flag().is_some() {
                    let n: i64 =
                        take_opt!(cur.parse("--thread"), err);
                    if n <= 0 {
                        return usage_error(
                            err,
                            format!(
                                "refer: invalid --thread aid '{n}'"
                            ),
                        );
                    }
                    aid = Some(Aid::new(n));
                }
            }
            "--mid" => {
                let v = take_opt!(cur.non_empty("--mid"), err);
                if v.trim().is_empty() {
                    return usage_error(
                        err,
                        "refer: --mid requires a Message-ID",
                    );
                }
                mid_spec = Some(v.to_owned());
            }
            "--group" => {
                group_scope = Some(
                    take_opt!(cur.non_empty("--group"), err)
                        .to_owned(),
                );
            }
            "--limit" => {
                limit = take_opt!(
                    cur.parse_positive_usize("--limit"),
                    err
                );
            }
            "--parent" => {
                if cur.peek_non_flag().is_some() {
                    let n = take_opt!(
                        cur.parse_positive_usize("--parent"),
                        err
                    );
                    depth = Some(ReferDepth::Parent(n));
                } else {
                    depth = Some(ReferDepth::Parent(1));
                }
            }
            "--server" => {
                server_opt = Some(
                    take_opt!(cur.non_empty("--server"), err)
                        .to_owned(),
                );
            }
            "--endpoint" => {
                endpoint_opt = Some(
                    take_opt!(cur.non_empty("--endpoint"), err)
                        .to_owned(),
                );
            }
            "--config" => {
                config_opt =
                    Some(take_opt!(cur.path("--config"), err));
            }
            "--cache-dir" => {
                cache_dir =
                    Some(take_opt!(cur.path("--cache-dir"), err));
            }
            "--dict" => {
                dict_path = Some(take_opt!(cur.path("--dict"), err));
            }
            "--db" => {
                db_path = Some(take_opt!(cur.path("--db"), err));
            }
            other if !other.starts_with('-') && aid.is_none() => {
                match other.parse::<i64>() {
                    Ok(n) if n > 0 => aid = Some(Aid::new(n)),
                    _ => {
                        return usage_error(
                            err,
                            format!("refer: invalid aid '{other}'"),
                        );
                    }
                }
            }
            other => return usage_error(err, cur.unknown(other)),
        }
    }
    take_opt!(cur.finish(), err);

    if mid_spec.is_some()
        && (thread_mode || depth.is_some() || aid.is_some())
    {
        let _ = writeln!(
            err,
            "refer: --mid cannot be combined with AID or --thread"
        );
        return ExitCode::from(2);
    }
    if thread_mode && depth.is_some() {
        let _ = writeln!(
            err,
            "refer: --thread cannot be combined with --parent/--root"
        );
        return ExitCode::from(2);
    }

    let db = match resolve_db_path(db_path.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "refer: {e}");
            return ExitCode::FAILURE;
        }
    };
    let cdir = match resolve_cache_dir(cache_dir.as_deref()) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(err, "refer: {e}");
            return ExitCode::FAILURE;
        }
    };
    let server_name = match (&server_opt, &endpoint_opt) {
        (Some(s), _) => s.as_str(),
        (None, Some(_)) => "",
        (None, None) => "local-nntp",
    };
    let resolved = match resolve_nntp_for_cli(
        config_opt.as_deref(),
        &db,
        server_name,
        endpoint_opt.as_deref(),
    ) {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "refer: {e}");
            return ExitCode::FAILURE;
        }
    };
    let endpoint = resolved.endpoint();
    let rt = match build_runtime() {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "refer: {e}");
            return ExitCode::FAILURE;
        }
    };

    if let Some(mid) = mid_spec {
        let cfg = ReferArticleConfig {
            endpoint,
            mid,
            cache_dir: cdir,
            dict_path,
            now_secs: None,
            connect: Some(resolved.connect),
            auth: resolved.auth,
            pool: None,
        };
        let writer =
            match crate::lock::open_writer(db_path.as_deref(), &db) {
                Ok(w) => w,
                Err(e) => {
                    let _ = writeln!(err, "refer: {e}");
                    return ExitCode::FAILURE;
                }
            };
        let readers = StoreReaderPool::new(db.clone(), 4);
        let res = rt.block_on(refer_article(&writer, &readers, &cfg));
        let _ = writer.shutdown();
        let report = match res {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "refer: {e}");
                return ExitCode::FAILURE;
            }
        };
        if json {
            if let Err(e) =
                serde_json::to_writer_pretty(&mut *out, &report)
            {
                let _ = writeln!(err, "refer: {e}");
                return ExitCode::FAILURE;
            }
            let _ = writeln!(out);
        } else {
            let _ = writeln!(
                out,
                concat!(
                    "refer mid={} aid={:?} found={} ",
                    "already_local={} fetched={} absent={} ",
                    "invariants_ok={}"
                ),
                report.mid,
                report.aid,
                report.found,
                report.already_local,
                report.fetched,
                report.remote_absent,
                report.invariants_ok,
            );
        }
        return if report.invariants_ok
            && report.audit.is_strictly_readonly()
        {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    let Some(target_aid) = aid else {
        let _ = writeln!(err, "refer: AID or --mid is required");
        return ExitCode::from(2);
    };

    if thread_mode {
        let cfg = ReferThreadConfig {
            endpoint,
            aid: target_aid,
            group: group_scope,
            limit,
            cache_dir: cdir,
            dict_path,
            now_secs: None,
            connect: Some(resolved.connect),
            auth: resolved.auth,
            pool: None,
        };
        let writer =
            match crate::lock::open_writer(db_path.as_deref(), &db) {
                Ok(w) => w,
                Err(e) => {
                    let _ = writeln!(err, "refer: {e}");
                    return ExitCode::FAILURE;
                }
            };
        let readers = StoreReaderPool::new(db.clone(), 4);
        let res = rt.block_on(refer_thread(&writer, &readers, &cfg));
        let _ = writer.shutdown();
        let report = match res {
            Ok(r) => r,
            Err(e) => {
                let _ = writeln!(err, "refer: {e}");
                return ExitCode::FAILURE;
            }
        };
        if json {
            if let Err(e) =
                serde_json::to_writer_pretty(&mut *out, &report)
            {
                let _ = writeln!(err, "refer: {e}");
                return ExitCode::FAILURE;
            }
            let _ = writeln!(out);
        } else {
            let _ = writeln!(
                out,
                concat!(
                    "refer thread start={} root={} total={} ",
                    "referred={} absent={} truncated={} ",
                    "invariants_ok={}"
                ),
                report.start_aid,
                report.root_aid,
                report.thread_articles,
                report.referred,
                report.marked_absent,
                report.truncated,
                report.invariants_ok,
            );
        }
        return if report.invariants_ok
            && report.audit.is_strictly_readonly()
        {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    let cfg = ReferConfig {
        endpoint,
        aid: target_aid,
        depth: depth.unwrap_or(ReferDepth::Root),
        cache_dir: cdir,
        dict_path,
        now_secs: None,
        connect: Some(resolved.connect),
        auth: resolved.auth,
        pool: None,
    };

    let writer =
        match crate::lock::open_writer(db_path.as_deref(), &db) {
            Ok(w) => w,
            Err(e) => {
                let _ = writeln!(err, "refer: {e}");
                return ExitCode::FAILURE;
            }
        };
    let readers = StoreReaderPool::new(db.clone(), 4);
    let res = rt.block_on(refer_ancestors(&writer, &readers, &cfg));
    let _ = writer.shutdown();
    let report = match res {
        Ok(r) => r,
        Err(e) => {
            let _ = writeln!(err, "refer: {e}");
            return ExitCode::FAILURE;
        }
    };

    if json {
        if let Err(e) =
            serde_json::to_writer_pretty(&mut *out, &report)
        {
            let _ = writeln!(err, "refer: {e}");
            return ExitCode::FAILURE;
        }
        let _ = writeln!(out);
    } else {
        let _ = writeln!(
            out,
            concat!(
                "refer aid={} referred={} absent={} ",
                "cooldown_skip={} overrides={} rounds={} ",
                "invariants_ok={}"
            ),
            report.start_aid,
            report.referred,
            report.marked_absent,
            report.skipped_cooldown,
            report.provisional_overrides,
            report.rounds,
            report.invariants_ok,
        );
    }
    if report.invariants_ok && report.audit.is_strictly_readonly() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
