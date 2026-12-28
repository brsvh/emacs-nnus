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

//! CLI environment, diagnostics, and XDG safety integration tests.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use nnus_nntp::{NntpClient, validate_readonly_command};

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn unique_temp_dir(prefix: &str) -> Result<PathBuf, std::io::Error> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let dir = env::temp_dir()
        .join(format!("{prefix}-{}-{nanos}", std::process::id()));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

fn find_nnusctl_bin() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("NNUSCTL_BIN")
        && !explicit.is_empty()
    {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }

    let exe = env::current_exe().ok()?;
    let deps_dir = exe.parent()?;
    let profile_dir = deps_dir.parent()?;
    let direct = profile_dir.join("nnusctl");
    if direct.is_file() {
        return Some(direct);
    }
    let release =
        profile_dir.parent()?.join("release").join("nnusctl");
    if release.is_file() {
        return Some(release);
    }
    None
}

#[test]
fn check_no_gnus_script_blocks_injected_gnus_require()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = unique_temp_dir("nnus-no-gnus-test")?;
    let bad_file = dir.join("bad.el");
    fs::write(&bad_file, "(require 'gnus)\n")?;

    let script =
        repo_root().join("build-aux").join("check-no-gnus.sh");
    let out = Command::new("sh").arg(&script).arg(&dir).output()?;
    let _ = fs::remove_dir_all(&dir);

    assert!(
        !out.status.success(),
        "check-no-gnus.sh must fail on (require 'gnus)"
    );
    Ok(())
}

#[test]
fn nntp_readonly_client_rejects_write_verbs() {
    let client = NntpClient::new_readonly("127.0.0.1:1119");
    assert!(client.check_command("CAPABILITIES").is_ok());
    assert!(client.check_command("OVER 1-100").is_ok());
    assert!(client.check_command("POST").is_err());
    assert!(validate_readonly_command("IHAVE <test@local>").is_err());
    assert!(
        validate_readonly_command("TAKETHIS <test@local>").is_err()
    );
}

#[test]
fn nnusctl_doctor_degrades_cleanly_without_runtime_dir()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(bin) = find_nnusctl_bin() else {
        return Ok(());
    };
    let home = unique_temp_dir("nnus-cli-env-home")?;
    let out = Command::new(&bin)
        .args(["doctor", "--json"])
        .env_clear()
        .env("HOME", &home)
        .env("PATH", env::var("PATH").unwrap_or_default())
        .output()?;
    let _ = fs::remove_dir_all(&home);

    assert!(out.status.success(), "doctor failed: {:?}", out.status);
    assert!(out.stderr.is_empty());

    let text = String::from_utf8(out.stdout)?;
    let val: serde_json::Value = serde_json::from_str(&text)?;
    assert_eq!(val["runtime"]["configured"], false);
    assert_eq!(val["runtime"]["stage_enabled"], false);
    assert_eq!(val["runtime"]["payload_mode"], "inband_blob");
    assert_eq!(val["sqlite"]["strict_supported"], true);
    assert!(val["runtime"]["stage_dir"].is_null());
    assert!(
        !val["runtime"]["runtime_root"]
            .as_str()
            .unwrap_or("")
            .starts_with("/tmp")
    );
    Ok(())
}

#[test]
fn nnusctl_doctor_disables_stage_on_non_tmpfs_runtime_dir()
-> Result<(), Box<dyn std::error::Error>> {
    let Some(bin) = find_nnusctl_bin() else {
        return Ok(());
    };
    let dir = unique_temp_dir("nnus-cli-env-non-tmpfs")?;
    let out = Command::new(&bin)
        .args(["doctor", "--json"])
        .env_clear()
        .env("HOME", &dir)
        .env("XDG_RUNTIME_DIR", &dir)
        .env("PATH", env::var("PATH").unwrap_or_default())
        .output()?;
    let _ = fs::remove_dir_all(&dir);

    assert!(out.status.success(), "doctor failed: {:?}", out.status);
    assert!(out.stderr.is_empty());

    let val: serde_json::Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(val["runtime"]["configured"], true);
    let is_tmpfs =
        val["runtime"]["is_tmpfs"].as_bool().unwrap_or(false);
    if !is_tmpfs {
        assert_eq!(val["runtime"]["stage_enabled"], false);
        assert_eq!(val["runtime"]["payload_mode"], "inband_blob");
    }
    assert!(
        Path::new(val["paths"]["meta_db"].as_str().unwrap_or(""))
            .ends_with("meta.sqlite")
    );
    Ok(())
}

#[test]
fn nnusctl_default_db_write_blocked_by_active_nnusd_lock()
-> Result<(), String> {
    use std::fs::OpenOptions;

    let Some(ctl) = find_nnusctl_bin() else {
        return Ok(());
    };
    let root = unique_temp_dir("ctl-lock-guard")
        .map_err(|e| e.to_string())?;
    let rt_dir = root.join("runtime");
    let data_dir = root.join("data");
    let state_dir = root.join("state");
    let cache_dir = root.join("cache");
    let cfg_dir = root.join("config");
    let lock_dir = rt_dir.join("nnus");
    fs::create_dir_all(&lock_dir).map_err(|e| e.to_string())?;
    let lock_file = lock_dir.join("nnusd.lock");

    // Hold exclusive flock simulating a live nnusd instance.
    let holder = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_file)
        .map_err(|e| e.to_string())?;
    holder.try_lock().map_err(|e| e.to_string())?;

    // Writing to default XDG DB without --db must fail cleanly.
    let blocked = Command::new(&ctl)
        .args(["topic", "create", "Blocked"])
        .env("XDG_RUNTIME_DIR", &rt_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_STATE_HOME", &state_dir)
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        !blocked.status.success(),
        "default-DB write must fail while nnusd.lock is held"
    );
    let stderr = String::from_utf8_lossy(&blocked.stderr);
    assert!(
        stderr.contains("active nnusd holds"),
        "expected lock guidance on stderr, got: {stderr}"
    );

    // Explicit --db must still succeed while nnusd.lock is held.
    let explicit_db = root.join("offline.sqlite");
    let allowed = Command::new(&ctl)
        .args(["topic", "create", "Offline", "--db"])
        .arg(&explicit_db)
        .env("XDG_RUNTIME_DIR", &rt_dir)
        .env("XDG_DATA_HOME", &data_dir)
        .env("XDG_STATE_HOME", &state_dir)
        .env("XDG_CACHE_HOME", &cache_dir)
        .env("XDG_CONFIG_HOME", &cfg_dir)
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        allowed.status.success(),
        "explicit --db write must succeed: {}",
        String::from_utf8_lossy(&allowed.stderr)
    );

    drop(holder);
    let _ = fs::remove_dir_all(&root);
    Ok(())
}
