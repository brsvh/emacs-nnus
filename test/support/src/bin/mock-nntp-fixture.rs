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

//! Standalone read-only NNTP fixture server binary backed by
//! [`nnus_test_support::mock_nntp::MockNntpServer`].

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use nnus_test_support::mock_nntp::{
    MockArticle, MockGroup, MockNntpServer, MockNntpState,
};
use serde_json::Value;

fn parse_args() -> Result<(PathBuf, Option<PathBuf>), String> {
    let mut fixture: Option<PathBuf> = None;
    let mut port_file: Option<PathBuf> = None;
    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--fixture" => {
                let p = args.next().ok_or_else(|| {
                    "missing --fixture path".to_owned()
                })?;
                fixture = Some(PathBuf::from(p));
            }
            "--port-file" => {
                let p = args.next().ok_or_else(|| {
                    "missing --port-file path".to_owned()
                })?;
                port_file = Some(PathBuf::from(p));
            }
            other => {
                return Err(format!("unknown argument: {other}"));
            }
        }
    }
    let fix = fixture.ok_or_else(|| {
        "usage: mock-nntp-fixture --fixture FILE".to_owned()
    })?;
    Ok((fix, port_file))
}

fn load_fixture_state(
    path: &PathBuf,
) -> Result<MockNntpState, String> {
    let text = fs::read_to_string(path).map_err(|e| {
        format!("read fixture {}: {e}", path.display())
    })?;
    let root: Value = serde_json::from_str(&text)
        .map_err(|e| format!("parse fixture json: {e}"))?;
    let groups_obj =
        root.get("groups").and_then(Value::as_object).ok_or_else(
            || "fixture missing 'groups' object".to_owned(),
        )?;

    let mut state = MockNntpState::default();
    for (gname, gval) in groups_obj {
        let low = gval.get("low").and_then(Value::as_u64).unwrap_or(1)
            as u32;
        let high =
            gval.get("high").and_then(Value::as_u64).unwrap_or(0)
                as u32;
        let status = gval
            .get("status")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let description = gval
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let mut articles = BTreeMap::new();
        if let Some(arr) =
            gval.get("articles").and_then(Value::as_array)
        {
            for item in arr {
                let num = item
                    .get("num")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as u32;
                let subject = item
                    .get("subject")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let from = item
                    .get("from")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let date = item
                    .get("date")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let message_id = item
                    .get("message_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let references = item
                    .get("references")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let xref = item
                    .get("xref")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let raw_str = item
                    .get("raw")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let raw_bytes = raw_str.as_bytes().to_vec();
                let body_lines = raw_str
                    .split_once("\r\n\r\n")
                    .map_or(0, |(_, b)| b.lines().count())
                    as i64;
                let bytes = raw_bytes.len() as i64;
                if !raw_bytes.is_empty() && !message_id.is_empty() {
                    state
                        .by_mid
                        .insert(message_id.clone(), raw_bytes);
                }
                articles.insert(
                    num,
                    MockArticle {
                        num,
                        subject,
                        from,
                        date,
                        message_id,
                        references,
                        bytes,
                        lines: body_lines,
                        xref,
                    },
                );
            }
        }
        state.groups.insert(
            gname.clone(),
            MockGroup {
                low,
                high,
                status,
                description,
                articles,
            },
        );
    }
    Ok(state)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let (fixture_path, port_file) = match parse_args() {
        Ok(v) => v,
        Err(err) => {
            eprintln!("mock-nntp-fixture: {err}");
            return ExitCode::from(2);
        }
    };
    let state = match load_fixture_state(&fixture_path) {
        Ok(st) => st,
        Err(err) => {
            eprintln!("mock-nntp-fixture: {err}");
            return ExitCode::from(1);
        }
    };
    let srv = match MockNntpServer::start(state).await {
        Ok(s) => s,
        Err(err) => {
            eprintln!("mock-nntp-fixture: bind failed: {err}");
            return ExitCode::from(1);
        }
    };
    let ep = srv.endpoint();
    let port = ep.rsplit_once(':').map_or("", |(_, p)| p);
    if let Some(pf) = port_file
        && let Err(err) = fs::write(&pf, format!("{port}\n"))
    {
        eprintln!(
            "mock-nntp-fixture: failed writing {}: {err}",
            pf.display()
        );
        return ExitCode::from(1);
    }
    println!("{ep}");

    let _ = tokio::signal::ctrl_c().await;
    drop(srv);
    ExitCode::SUCCESS
}
