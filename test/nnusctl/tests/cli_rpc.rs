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

//! CLI integration tests for `nnusctl rpc` passthrough and exit
//! codes.

use std::env;
use std::process::Command;

use nnus_test_support::daemon_guard::{DaemonGuard, make_temp_dir};
use nnus_test_support::harness::find_bin;

#[test]
fn cli_rpc_passthrough_handles_success_errors_and_exit_codes()
-> Result<(), String> {
    let Some(nnusd) = find_bin("NNUSD_BIN", "nnusd") else {
        return Ok(());
    };
    let Some(nnusctl) = find_bin("NNUSCTL_BIN", "nnusctl") else {
        return Ok(());
    };

    let root = make_temp_dir(&env::temp_dir(), "rpc")?;
    let sock = root.join("nnusd.sock");

    // Daemon not running -> exit 3, empty stdout.
    let down = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["ping", r#"{"bytes":64}"#])
        .output()
        .map_err(|e| e.to_string())?;
    assert_eq!(down.status.code(), Some(3));
    assert!(down.stdout.is_empty());
    assert!(!down.stderr.is_empty());

    let mut daemon =
        DaemonGuard::spawn(&nnusd, &sock, None, &root, root.clone())?;

    // Valid ping with JSON params -> exit 0, pure JSON stdout.
    let ok_ping = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["ping", r#"{"bytes":64}"#])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        ok_ping.status.success(),
        "rpc ping failed: {}",
        String::from_utf8_lossy(&ok_ping.stderr)
    );
    assert!(ok_ping.stderr.is_empty());
    let val: serde_json::Value =
        serde_json::from_slice(&ok_ping.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(val["ok"], true);
    assert_eq!(val["bytes"], 64);

    // Omitted JSON params default to {}.
    let ok_stats = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .arg("stage.stats")
        .output()
        .map_err(|e| e.to_string())?;
    assert!(ok_stats.status.success());
    assert!(ok_stats.stderr.is_empty());
    let stats: serde_json::Value =
        serde_json::from_slice(&ok_stats.stdout)
            .map_err(|e| e.to_string())?;
    assert_eq!(stats["enabled"], false);

    // Unknown method -> exit 1, empty stdout, unknown_method stderr.
    let unk = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .arg("no.such.method")
        .output()
        .map_err(|e| e.to_string())?;
    assert_eq!(unk.status.code(), Some(1));
    assert!(unk.stdout.is_empty());
    let unk_err = String::from_utf8_lossy(&unk.stderr);
    assert!(
        unk_err.contains("unknown_method"),
        "expected unknown_method in stderr, got: {unk_err}"
    );

    // Invalid JSON -> exit 2, empty stdout.
    let bad = Command::new(&nnusctl)
        .args(["rpc", "--socket"])
        .arg(&sock)
        .args(["ping", "{bad"])
        .output()
        .map_err(|e| e.to_string())?;
    assert_eq!(bad.status.code(), Some(2));
    assert!(bad.stdout.is_empty());

    let code = daemon.stop_gracefully()?;
    assert_eq!(code, 0);
    Ok(())
}
