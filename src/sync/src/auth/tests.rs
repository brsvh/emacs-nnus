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

use std::env;
use std::error::Error;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};

use nnus_core::is_disallowed_tmp_path;

use super::authinfo::select_authinfo_match;
use super::*;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

static NEXT_DIR: AtomicU64 = AtomicU64::new(1);

fn non_tmp_test_dir(tag: &str) -> Result<PathBuf, io::Error> {
    let base = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && !is_disallowed_tmp_path(p))
        .or_else(|| {
            let td = env::temp_dir();
            (!is_disallowed_tmp_path(&td)).then_some(td)
        })
        .or_else(|| {
            env::var_os("CARGO_TARGET_DIR")
                .map(PathBuf::from)
                .filter(|p| !is_disallowed_tmp_path(p))
        })
        .unwrap_or_else(|| {
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/test-auth")
        });
    let id = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let dir = base
        .join(format!("nnus-auth-{tag}-{}-{id}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[cfg(unix)]
fn write_mode(
    path: &Path,
    content: &str,
    mode: u32,
) -> Result<(), io::Error> {
    use std::os::unix::fs::PermissionsExt;

    fs::write(path, content)?;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(mode);
    fs::set_permissions(path, perms)
}

#[test]
fn load_missing_config_returns_default() -> TestResult {
    let dir = non_tmp_test_dir("missing-cfg")?;
    let cfg = load_config_file(&dir.join("does-not-exist.toml"))?;
    assert!(cfg.servers.is_empty());
    assert_eq!(cfg.general.default_overview_depth, 5_000);
    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn parses_authinfo_quotes_escapes_and_aliases() -> TestResult {
    let body = concat!(
        "# comment line\n",
        "default login fallback password \"fallback-pass\"\n",
        "machine news.example.org port nntps ",
        "account 'alice' password \"pa\\\"ss\\\\word\"\n",
        "machine news.other.org port 119 ",
        "login bob password barepass\n",
    );
    let (u, p) = select_authinfo_match(
        body,
        "news.example.org",
        563,
        None,
        None,
    )?;
    assert_eq!(u, "alice");
    assert_eq!(p.expose(), "pa\"ss\\word");

    let (du, dp) = select_authinfo_match(
        body,
        "unknown.example.org",
        563,
        None,
        None,
    )?;
    assert_eq!(du, "fallback");
    assert_eq!(dp.expose(), "fallback-pass");
    Ok(())
}

#[tokio::test]
async fn file_provider_enforces_mode_and_non_tmp() -> TestResult {
    let dir = non_tmp_test_dir("file-prov")?;
    let good = dir.join("secret.txt");
    let bad_mode = dir.join("world-readable.txt");
    write_mode(&good, "my-secret\n", 0o600)?;
    write_mode(&bad_mode, "my-secret\n", 0o644)?;

    let raw_good = format!(
        r#"
[servers.s1]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.s1.auth]
provider = "file"
username = "alice"
path = "{}"
"#,
        good.display()
    );
    let cfg = NnusConfig::parse_toml(&raw_good)?;
    let cache = CredentialCache::from_config(&cfg);
    let creds = cache.resolve_server("s1").await?;
    assert_eq!(creds.username(), "alice");
    assert_eq!(creds.password().expose(), "my-secret");
    assert_eq!(creds.generation(), 1);

    let check = cache.check_server("s1").await;
    assert!(check.ok);
    assert!(check.username_resolved);
    assert_eq!(check.username_mask.as_deref(), Some("<redacted>"));
    let json = serde_json::to_string(&check)?;
    assert!(!json.contains("alice"));
    assert!(!json.contains("my-secret"));

    let raw_bad = format!(
        r#"
[servers.s2]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.s2.auth]
provider = "file"
username = "alice"
path = "{}"
"#,
        bad_mode.display()
    );
    let bad_cfg = NnusConfig::parse_toml(&raw_bad)?;
    let bad_cache = CredentialCache::from_config(&bad_cfg);
    let err = bad_cache.resolve_server("s2").await;
    assert!(matches!(err, Err(AuthError::InsecureSource(_))));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn single_flight_cache_runs_command_once_and_invalidates()
-> TestResult {
    let dir = non_tmp_test_dir("singleflight")?;
    let counter_file = dir.join("calls.txt");
    let helper = dir.join("fake-helper");
    let script = [
        "#!/bin/sh",
        "n=0",
        &format!(
            "if [ -f '{0}' ]; then n=$(cat '{0}'); fi",
            counter_file.display()
        ),
        "n=$((n + 1))",
        &format!("printf '%s' \"$n\" > '{}'", counter_file.display()),
        "printf 'pass-gen-%s\\nuser: alice\\n' \"$n\"",
        "",
    ]
    .join("\n");
    write_mode(&helper, &script, 0o700)?;

    let raw = format!(
        r#"
[servers.s1]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.s1.auth]
provider = "command"
format = "pass-kv"
argv = ["{}"]
"#,
        helper.display()
    );
    let cfg = NnusConfig::parse_toml(&raw)?;
    let cache = Arc::new(CredentialCache::from_config(&cfg));

    let mut tasks = Vec::new();
    for _ in 0..4 {
        let c = Arc::clone(&cache);
        tasks.push(tokio::spawn(async move {
            c.resolve_server("s1").await
        }));
    }
    for t in tasks {
        let creds = t.await??;
        assert_eq!(creds.username(), "alice");
        assert_eq!(creds.password().expose(), "pass-gen-1");
        assert_eq!(creds.generation(), 1);
    }
    assert_eq!(fs::read_to_string(&counter_file)?, "1");

    cache.invalidate_server("s1", 99).await;
    assert_eq!(cache.resolve_server("s1").await?.generation(), 1);
    cache.invalidate_server("s1", 1).await;
    let refreshed = cache.resolve_server("s1").await?;
    assert_eq!(refreshed.generation(), 2);
    assert_eq!(refreshed.password().expose(), "pass-gen-2");
    assert_eq!(fs::read_to_string(&counter_file)?, "2");

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn pass_provider_auto_discovers_unique_host() -> TestResult {
    let dir = non_tmp_test_dir("pass-auto")?;
    let store = dir.join("pwstore");
    let host_dir = store.join("news.example.org");
    fs::create_dir_all(&host_dir)?;
    write_mode(&host_dir.join("auto-acct.gpg"), "dummy", 0o600)?;

    let fake_pass = dir.join("fake-pass");
    write_mode(
        &fake_pass,
        "#!/bin/sh\nprintf 'secret-from-pass\\n'\n",
        0o700,
    )?;

    let raw = r#"
[servers.example]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.example.auth]
provider = "pass"
"#;
    let cfg = NnusConfig::parse_toml(raw)?;
    let mut env_map = HashMap::new();
    env_map.insert(
        "PASSWORD_STORE_DIR".to_owned(),
        store.as_os_str().to_os_string(),
    );
    let cache = CredentialCache::with_overrides(
        &cfg,
        HelperOverrides {
            pass_program: Some(fake_pass),
            gpg_program: None,
            env: env_map,
        },
    );
    let creds = cache.resolve_server("example").await?;
    assert_eq!(creds.username(), "auto-acct");
    assert_eq!(creds.password().expose(), "secret-from-pass");

    write_mode(&host_dir.join("second.gpg"), "dummy", 0o600)?;
    cache.invalidate_server("example", creds.generation()).await;
    let err = cache.resolve_server("example").await;
    assert!(matches!(err, Err(AuthError::ProviderFailed(_))));
    if let Err(e) = err {
        let msg = e.to_string();
        assert!(!msg.contains("auto-acct"));
        assert!(!msg.contains("second"));
    }

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn plaintext_authinfo_checks_mode() -> TestResult {
    let dir = non_tmp_test_dir("authinfo-mode")?;
    let ai = dir.join("authinfo");
    write_mode(
        &ai,
        "machine news.example.org login alice password secret\n",
        0o644,
    )?;
    let raw = format!(
        r#"
[servers.ai]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.ai.auth]
provider = "authinfo"
file = "{}"
"#,
        ai.display()
    );
    let cfg = NnusConfig::parse_toml(&raw)?;
    let cache = CredentialCache::from_config(&cfg);
    let err = cache.resolve_server("ai").await;
    assert!(matches!(err, Err(AuthError::InsecureSource(_))));

    write_mode(
        &ai,
        "machine news.example.org login alice password secret\n",
        0o600,
    )?;
    let creds = cache.resolve_server("ai").await?;
    assert_eq!(creds.username(), "alice");
    assert_eq!(creds.password().expose(), "secret");

    // Plaintext authinfo directly under /tmp or via symlink to
    // /tmp must be rejected as an insecure source (use literal
    // `/tmp` so Nix sandboxes with `TMPDIR=/build` test `/tmp`).
    let tmp_ai = Path::new("/tmp").join(format!(
        "nnus-authinfo-tmp-{}-{}.netrc",
        std::process::id(),
        dir.file_name().and_then(|s| s.to_str()).unwrap_or("test")
    ));
    write_mode(
        &tmp_ai,
        "machine news.example.org login alice password secret\n",
        0o600,
    )?;
    let raw_tmp = format!(
        r#"
[servers.ai_tmp]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.ai_tmp.auth]
provider = "authinfo"
file = "{}"
"#,
        tmp_ai.display()
    );
    let tmp_cfg = NnusConfig::parse_toml(&raw_tmp)?;
    let tmp_cache = CredentialCache::from_config(&tmp_cfg);
    assert!(matches!(
        tmp_cache.resolve_server("ai_tmp").await,
        Err(AuthError::InsecureSource(_))
    ));

    let link_ai = dir.join("authinfo-link");
    std::os::unix::fs::symlink(&tmp_ai, &link_ai)?;
    let raw_link = format!(
        r#"
[servers.ai_link]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.ai_link.auth]
provider = "authinfo"
file = "{}"
"#,
        link_ai.display()
    );
    let link_cfg = NnusConfig::parse_toml(&raw_link)?;
    let link_cache = CredentialCache::from_config(&link_cfg);
    assert!(matches!(
        link_cache.resolve_server("ai_link").await,
        Err(AuthError::InsecureSource(_))
    ));
    let _ = fs::remove_file(&tmp_ai);

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
async fn gpg_authinfo_invokes_gpg_and_command_timeout_triggers()
-> TestResult {
    let dir = non_tmp_test_dir("authinfo-gpg")?;
    let gpg_file = dir.join("authinfo.gpg");
    write_mode(&gpg_file, "ciphertext", 0o600)?;
    let fake_gpg = dir.join("fake-gpg");
    let gpg_script = concat!(
        "#!/bin/sh\n",
        "printf 'machine news.example.org port 563 ",
        "login bob password \"gpg-secret\"\\n'\n",
    );
    write_mode(&fake_gpg, gpg_script, 0o700)?;

    let raw = format!(
        r#"
[servers.g]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.g.auth]
provider = "authinfo"
file = "{}"
"#,
        gpg_file.display()
    );
    let cfg = NnusConfig::parse_toml(&raw)?;
    let cache = CredentialCache::with_overrides(
        &cfg,
        HelperOverrides {
            pass_program: None,
            gpg_program: Some(fake_gpg),
            env: HashMap::new(),
        },
    );
    let creds = cache.resolve_server("g").await?;
    assert_eq!(creds.username(), "bob");
    assert_eq!(creds.password().expose(), "gpg-secret");

    let slow = dir.join("slow-helper");
    write_mode(&slow, "#!/bin/sh\nsleep 5\n", 0o700)?;
    let slow_cfg_raw = format!(
        r#"
[servers.slow]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.slow.auth]
provider = "command"
username = "bob"
argv = ["{}"]
timeout_secs = 1
"#,
        slow.display()
    );
    let slow_cfg = NnusConfig::parse_toml(&slow_cfg_raw)?;
    let slow_cache = CredentialCache::from_config(&slow_cfg);
    let err = slow_cache.resolve_server("slow").await;
    assert!(matches!(err, Err(AuthError::Timeout(1))));

    let _ = fs::remove_dir_all(&dir);
    Ok(())
}
