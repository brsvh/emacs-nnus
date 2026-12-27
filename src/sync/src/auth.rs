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

//! Pluggable credential resolution (`pass`, `command`, `authinfo`,
//! `file`), single-flight memory caching, and `config.toml` loading.

use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use nnus_core::{
    AuthConfig, AuthError, AuthFuture, AuthMode, CommandOutputFormat,
    CredentialSource, Credentials, NnusConfig, SecretString,
    ServerConfig, is_disallowed_tmp_path, pass_candidate_suffixes,
};
use serde::Serialize;
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;
use zeroize::Zeroize;

use crate::SyncError;

/// Hard cap on stdout read from external credential helpers (64 KiB).
const MAX_HELPER_STDOUT_BYTES: usize = 64 * 1024;

/// Hard cap on stderr read from external credential helpers (4 KiB).
const MAX_HELPER_STDERR_BYTES: usize = 4 * 1024;

/// Hard cap on restricted password file size (64 KiB).
const MAX_SECRET_FILE_BYTES: u64 = 64 * 1024;

/// Masked placeholder used in diagnostic output when a username is
/// resolved (never reveals personal account names).
pub const MASKED_USERNAME: &str = "<redacted>";

/// Load and validate `config.toml` from `path`.
///
/// Missing files are not an error and yield [`NnusConfig::default`],
/// allowing CLI and daemon workflows to run without a config file.
///
/// # Errors
///
/// Returns [`SyncError::Io`] on unreadable files or
/// [`SyncError::Core`] on TOML syntax or validation failures.
pub fn load_config_file(
    path: &Path,
) -> Result<NnusConfig, SyncError> {
    match fs::read_to_string(path) {
        Ok(raw) => Ok(NnusConfig::parse_toml(&raw)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            Ok(NnusConfig::default())
        }
        Err(err) => Err(SyncError::Io(err)),
    }
}

/// Redacted result of probing a server's credential configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuthCheckReport {
    /// Configured server name.
    pub server: String,
    /// Whether an `[auth]` section is configured for this server.
    pub configured: bool,
    /// Provider name when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Authentication trigger policy when configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<AuthMode>,
    /// Whether credential resolution succeeded (or no auth needed).
    pub ok: bool,
    /// Whether a non-empty username was resolved.
    pub username_resolved: bool,
    /// Redacted username placeholder when resolved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username_mask: Option<String>,
    /// Sanitized error diagnostic on failure (never leaks secrets).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct HelperOverrides {
    pass_program: Option<PathBuf>,
    gpg_program: Option<PathBuf>,
    env: HashMap<String, OsString>,
}

impl HelperOverrides {
    fn env_var(&self, key: &str) -> Option<OsString> {
        if let Some(val) = self.env.get(key) {
            return (!val.is_empty()).then(|| val.clone());
        }
        env::var_os(key).filter(|v| !v.is_empty())
    }

    fn home_dir(&self) -> Option<PathBuf> {
        self.env_var("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    }

    fn password_store_dir(&self) -> Option<PathBuf> {
        if let Some(dir) = self.env_var("PASSWORD_STORE_DIR") {
            let path = PathBuf::from(dir);
            if path.is_absolute() {
                return Some(path);
            }
        }
        self.home_dir().map(|h| h.join(".password-store"))
    }
}

#[derive(Debug)]
struct CacheEntry {
    generation: u64,
    cached: Option<Credentials>,
}

#[derive(Debug)]
struct ServerSlot {
    config: ServerConfig,
    state: AsyncMutex<CacheEntry>,
    warm: AtomicBool,
}

/// Process-wide single-flight credential cache implementing
/// [`CredentialSource`].
///
/// Concurrent callers requesting credentials for the same server
/// serialize on its async mutex so external helpers (`pass` or
/// `gpg-agent` pinentry) are invoked at most once per cache miss.
#[derive(Debug)]
pub struct CredentialCache {
    slots: RwLock<HashMap<String, Arc<ServerSlot>>>,
    overrides: HelperOverrides,
}

impl CredentialCache {
    /// Construct a cache populated from `config`.
    #[must_use]
    pub fn from_config(config: &NnusConfig) -> Self {
        Self::with_overrides(config, HelperOverrides::default())
    }

    fn with_overrides(
        config: &NnusConfig,
        overrides: HelperOverrides,
    ) -> Self {
        let mut map = HashMap::with_capacity(config.servers.len());
        for (name, srv) in &config.servers {
            map.insert(
                name.clone(),
                Arc::new(ServerSlot {
                    config: srv.clone(),
                    state: AsyncMutex::new(CacheEntry {
                        generation: 0,
                        cached: None,
                    }),
                    warm: AtomicBool::new(false),
                }),
            );
        }
        Self {
            slots: RwLock::new(map),
            overrides,
        }
    }

    /// Replace server definitions in-place, dropping cached entries
    /// for removed or modified servers.
    pub fn reload(&self, config: &NnusConfig) {
        let mut guard = match self.slots.write() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut next = HashMap::with_capacity(config.servers.len());
        for (name, srv) in &config.servers {
            if let Some(existing) = guard.get(name)
                && existing.config == *srv
            {
                next.insert(name.clone(), Arc::clone(existing));
                continue;
            }
            next.insert(
                name.clone(),
                Arc::new(ServerSlot {
                    config: srv.clone(),
                    state: AsyncMutex::new(CacheEntry {
                        generation: 0,
                        cached: None,
                    }),
                    warm: AtomicBool::new(false),
                }),
            );
        }
        *guard = next;
    }

    /// Resolve credentials for `server`, bypassing or reusing the
    /// single-flight cache.
    ///
    /// # Errors
    ///
    /// Returns [`AuthError`] if no auth is configured, file rules are
    /// violated, or the external provider fails or times out.
    pub async fn resolve_server(
        &self,
        server: &str,
    ) -> Result<Credentials, AuthError> {
        let slot = self.lookup_slot(server)?;
        let mut entry = slot.state.lock().await;
        if let Some(creds) = &entry.cached {
            return Ok(creds.clone());
        }
        let Some(auth_cfg) = &slot.config.auth else {
            return Err(AuthError::NotConfigured(server.to_owned()));
        };
        let (username, password) = resolve_provider(
            server,
            &slot.config,
            auth_cfg,
            &self.overrides,
        )
        .await?;
        entry.generation = entry.generation.saturating_add(1);
        let creds =
            Credentials::new(username, password, entry.generation);
        entry.cached = Some(creds.clone());
        slot.warm.store(true, Ordering::Release);
        Ok(creds)
    }

    /// Return true when credentials for `server` are currently warm
    /// in memory without invoking any external helper or blocking.
    #[must_use]
    pub fn is_warm(&self, server: &str) -> bool {
        self.lookup_slot(server)
            .is_ok_and(|slot| slot.warm.load(Ordering::Acquire))
    }

    /// Invalidate cached credentials for `server` if the stored
    /// generation still equals `failed_generation`.
    pub async fn invalidate_server(
        &self,
        server: &str,
        failed_generation: u64,
    ) {
        let Ok(slot) = self.lookup_slot(server) else {
            return;
        };
        let mut entry = slot.state.lock().await;
        if entry
            .cached
            .as_ref()
            .is_some_and(|c| c.generation() == failed_generation)
        {
            entry.cached = None;
            slot.warm.store(false, Ordering::Release);
        }
    }

    /// Probe credential resolution for `server` and return a redacted
    /// diagnostic report (never exposes passwords or account names).
    pub async fn check_server(
        &self,
        server: &str,
    ) -> AuthCheckReport {
        let slot = match self.lookup_slot(server) {
            Ok(s) => s,
            Err(err) => {
                return AuthCheckReport {
                    server: server.to_owned(),
                    configured: false,
                    provider: None,
                    mode: None,
                    ok: false,
                    username_resolved: false,
                    username_mask: None,
                    error: Some(err.to_string()),
                };
            }
        };
        let Some(auth_cfg) = &slot.config.auth else {
            return AuthCheckReport {
                server: server.to_owned(),
                configured: false,
                provider: None,
                mode: None,
                ok: true,
                username_resolved: false,
                username_mask: None,
                error: None,
            };
        };
        let provider = Some(auth_cfg.provider_name().to_owned());
        let mode = Some(auth_cfg.mode());
        match self.resolve_server(server).await {
            Ok(creds) => {
                let has_user = !creds.username().is_empty();
                AuthCheckReport {
                    server: server.to_owned(),
                    configured: true,
                    provider,
                    mode,
                    ok: true,
                    username_resolved: has_user,
                    username_mask: has_user
                        .then(|| MASKED_USERNAME.to_owned()),
                    error: None,
                }
            }
            Err(err) => AuthCheckReport {
                server: server.to_owned(),
                configured: true,
                provider,
                mode,
                ok: false,
                username_resolved: false,
                username_mask: None,
                error: Some(err.to_string()),
            },
        }
    }

    fn lookup_slot(
        &self,
        server: &str,
    ) -> Result<Arc<ServerSlot>, AuthError> {
        let guard = match self.slots.read() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.get(server).cloned().ok_or_else(|| {
            AuthError::NotConfigured(server.to_owned())
        })
    }
}

impl CredentialSource for CredentialCache {
    fn resolve<'a>(
        &'a self,
        server: &'a str,
    ) -> AuthFuture<'a, Result<Credentials, AuthError>> {
        Box::pin(self.resolve_server(server))
    }

    fn invalidate<'a>(
        &'a self,
        server: &'a str,
        failed_generation: u64,
    ) -> AuthFuture<'a, ()> {
        Box::pin(self.invalidate_server(server, failed_generation))
    }
}

async fn resolve_provider(
    server_name: &str,
    server: &ServerConfig,
    auth: &AuthConfig,
    overrides: &HelperOverrides,
) -> Result<(String, SecretString), AuthError> {
    match auth {
        AuthConfig::Pass {
            entry,
            username,
            timeout_secs,
            ..
        } => {
            let timeout = timeout_secs
                .unwrap_or(nnus_core::DEFAULT_AUTH_TIMEOUT_SECS);
            let resolved_entry = match entry {
                Some(explicit) => explicit.clone(),
                None => {
                    let srv_c = server.clone();
                    let user_c = username.clone();
                    let ov_c = overrides.clone();
                    tokio::task::spawn_blocking(move || {
                        discover_pass_entry(
                            &srv_c,
                            user_c.as_deref(),
                            &ov_c,
                        )
                    })
                    .await
                    .map_err(|err| {
                        AuthError::ProviderFailed(format!(
                            "pass discovery task failed: {err}"
                        ))
                    })??
                }
            };
            let pass_bin = overrides
                .pass_program
                .as_deref()
                .unwrap_or_else(|| Path::new("pass"));
            let args = vec![
                "show".to_owned(),
                "--".to_owned(),
                resolved_entry.clone(),
            ];
            let mut stdout = run_helper_command(
                pass_bin, &args, timeout, overrides,
            )
            .await?;
            let parsed = parse_pass_payload(
                &stdout,
                Some(&resolved_entry),
                username.as_deref(),
            );
            stdout.zeroize();
            parsed
        }
        AuthConfig::Command {
            argv,
            username,
            format,
            timeout_secs,
            ..
        } => {
            let timeout = timeout_secs
                .unwrap_or(nnus_core::DEFAULT_AUTH_TIMEOUT_SECS);
            let Some(program) = argv.first() else {
                return Err(AuthError::ProviderFailed(format!(
                    "empty command argv for server '{server_name}'"
                )));
            };
            let mut stdout = run_helper_command(
                Path::new(program),
                &argv[1..],
                timeout,
                overrides,
            )
            .await?;
            let parsed = match format {
                CommandOutputFormat::FirstLine => {
                    parse_first_line_payload(
                        &stdout,
                        username.as_deref(),
                    )
                }
                CommandOutputFormat::PassKv => parse_pass_payload(
                    &stdout,
                    None,
                    username.as_deref(),
                ),
                _ => Err(AuthError::ProviderFailed(format!(
                    concat!(
                        "unsupported command output format ",
                        "for '{0}'"
                    ),
                    server_name
                ))),
            };
            stdout.zeroize();
            parsed
        }
        AuthConfig::Authinfo {
            file,
            username,
            port,
            timeout_secs,
            ..
        } => {
            let timeout = timeout_secs
                .unwrap_or(nnus_core::DEFAULT_AUTH_TIMEOUT_SECS);
            resolve_authinfo(
                server,
                file.as_deref(),
                username.as_deref(),
                port.as_deref(),
                timeout,
                overrides,
            )
            .await
        }
        AuthConfig::File { path, username, .. } => {
            let p_c = path.clone();
            let u_c = username.clone();
            let ov_c = overrides.clone();
            tokio::task::spawn_blocking(move || {
                resolve_secret_file(&p_c, &u_c, &ov_c)
            })
            .await
            .map_err(|err| {
                AuthError::ProviderFailed(format!(
                    "credential file task failed: {err}"
                ))
            })?
        }
        _ => Err(AuthError::ProviderFailed(format!(
            "unsupported auth provider for server '{server_name}'"
        ))),
    }
}

fn discover_pass_entry(
    server: &ServerConfig,
    username: Option<&str>,
    overrides: &HelperOverrides,
) -> Result<String, AuthError> {
    let store_dir =
        overrides.password_store_dir().ok_or_else(|| {
            AuthError::ProviderFailed(
                "neither PASSWORD_STORE_DIR nor HOME is set"
                    .to_owned(),
            )
        })?;
    if !store_dir.is_dir() {
        return Err(AuthError::ProviderFailed(
            "password-store directory does not exist".to_owned(),
        ));
    }

    let port = server.effective_port();
    let suffixes =
        pass_candidate_suffixes(&server.host, Some(port), username);
    for suffix in &suffixes {
        let candidate = store_dir.join(format!("{suffix}.gpg"));
        if candidate.is_file() {
            return Ok(suffix.clone());
        }
    }

    // When username is omitted, look for a unique *.gpg entry under
    // `<host>:<port>/` or `<host>/` (matching `<host>/<account>`).
    if username.is_none() {
        let mut dir_candidates = Vec::new();
        let clean_host = server.host.trim().trim_end_matches('.');
        let labels: Vec<&str> = clean_host.split('.').collect();
        let domains: Vec<String> = if labels.len() <= 2 {
            vec![clean_host.to_owned()]
        } else {
            (0..=(labels.len() - 2))
                .map(|i| labels[i..].join("."))
                .collect()
        };
        for domain in domains {
            dir_candidates.push(format!("{domain}:{port}"));
            dir_candidates.push(domain);
        }

        for dir_rel in dir_candidates {
            let dir_path = store_dir.join(&dir_rel);
            if !dir_path.is_dir() {
                continue;
            }
            let Ok(read_dir) = fs::read_dir(&dir_path) else {
                continue;
            };
            let mut found = Vec::new();
            for entry in read_dir.flatten() {
                let p = entry.path();
                if p.is_file()
                    && p.extension().and_then(|e| e.to_str())
                        == Some("gpg")
                    && let Some(stem) =
                        p.file_stem().and_then(|s| s.to_str())
                    && !stem.is_empty()
                {
                    found.push(format!("{dir_rel}/{stem}"));
                }
            }
            if found.len() == 1 {
                if let Some(unique) = found.into_iter().next() {
                    validate_relative_entry(&unique)?;
                    return Ok(unique);
                }
            } else if found.len() > 1 {
                return Err(AuthError::ProviderFailed(format!(
                    concat!(
                        "multiple password-store entries match ",
                        "'{0}'; specify auth.entry or auth.username ",
                        "in config.toml"
                    ),
                    server.host
                )));
            }
        }
    }

    Err(AuthError::ProviderFailed(format!(
        "no matching password-store entry found for '{}'",
        server.host
    )))
}

fn validate_relative_entry(entry: &str) -> Result<(), AuthError> {
    let path = Path::new(entry);
    if entry.is_empty()
        || path.is_absolute()
        || path.components().any(|c| {
            matches!(c, Component::ParentDir | Component::RootDir)
        })
    {
        return Err(AuthError::InsecureSource(
            "discovered pass entry has invalid path".to_owned(),
        ));
    }
    Ok(())
}

async fn run_helper_command(
    program: &Path,
    args: &[String],
    timeout_secs: u64,
    overrides: &HelperOverrides,
) -> Result<Vec<u8>, AuthError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    for (k, v) in &overrides.env {
        if v.is_empty() {
            cmd.env_remove(k);
        } else {
            cmd.env(k, v);
        }
    }

    let mut child = cmd.spawn().map_err(|err| {
        AuthError::ProviderFailed(format!(
            "failed to spawn '{}': {err}",
            program.display()
        ))
    })?;

    let mut child_stdout = child.stdout.take().ok_or_else(|| {
        AuthError::ProviderFailed(
            "credential helper stdout unavailable".to_owned(),
        )
    })?;
    let mut child_stderr = child.stderr.take().ok_or_else(|| {
        AuthError::ProviderFailed(
            "credential helper stderr unavailable".to_owned(),
        )
    })?;

    let fut = async {
        let read_out = read_capped(
            &mut child_stdout,
            MAX_HELPER_STDOUT_BYTES,
            true,
        );
        let read_err = read_capped(
            &mut child_stderr,
            MAX_HELPER_STDERR_BYTES,
            false,
        );
        let (out_res, err_res, status_res) =
            tokio::join!(read_out, read_err, child.wait());
        let mut stdout = out_res?;
        let stderr = err_res.unwrap_or_default();
        let status = status_res.map_err(|err| {
            stdout.zeroize();
            AuthError::ProviderFailed(format!(
                "credential helper wait error: {err}"
            ))
        })?;
        if !status.success() {
            stdout.zeroize();
            let diag = sanitize_stderr(&stderr);
            let code_str = status.code().map_or_else(
                || "signal".to_owned(),
                |c| c.to_string(),
            );
            let msg = if diag.is_empty() {
                format!("credential helper exited with {code_str}")
            } else {
                format!(
                    "credential helper exited with {code_str}: {diag}"
                )
            };
            return Err(AuthError::ProviderFailed(msg));
        }
        Ok(stdout)
    };

    tokio::time::timeout(Duration::from_secs(timeout_secs), fut)
        .await
        .map_err(|_| AuthError::Timeout(timeout_secs))?
}

async fn read_capped<R: AsyncReadExt + Unpin>(
    reader: &mut R,
    limit: usize,
    error_on_overflow: bool,
) -> Result<Vec<u8>, AuthError> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = reader.read(&mut chunk).await.map_err(|err| {
            buf.zeroize();
            AuthError::ProviderFailed(format!(
                "failed reading helper output: {err}"
            ))
        })?;
        if n == 0 {
            break;
        }
        if buf.len().saturating_add(n) > limit {
            if error_on_overflow {
                buf.zeroize();
                chunk.zeroize();
                return Err(AuthError::ProviderFailed(format!(
                    "credential helper output exceeded {limit} bytes"
                )));
            }
            let take = limit.saturating_sub(buf.len());
            buf.extend_from_slice(&chunk[..take]);
            // Drain remainder without retaining it.
            continue;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    chunk.zeroize();
    Ok(buf)
}

fn sanitize_stderr(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let first = text.lines().next().unwrap_or("").trim();
    let cleaned: String = first
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect();
    cleaned
}

fn parse_first_line_payload(
    raw: &[u8],
    explicit_username: Option<&str>,
) -> Result<(String, SecretString), AuthError> {
    let text = std::str::from_utf8(raw).map_err(|_| {
        AuthError::ProviderFailed(
            "credential helper output is not valid UTF-8".to_owned(),
        )
    })?;
    let password = text
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .find(|l| !l.is_empty())
        .ok_or_else(|| {
            AuthError::ProviderFailed(
                "credential helper returned empty password"
                    .to_owned(),
            )
        })?;
    let user = explicit_username
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| {
            AuthError::ProviderFailed(
                "username is required for first-line command output"
                    .to_owned(),
            )
        })?;
    validate_credential_line(user, password)?;
    Ok((user.to_owned(), SecretString::new(password)))
}

fn parse_pass_payload(
    raw: &[u8],
    entry_path: Option<&str>,
    explicit_username: Option<&str>,
) -> Result<(String, SecretString), AuthError> {
    let text = std::str::from_utf8(raw).map_err(|_| {
        AuthError::ProviderFailed(
            "password-store entry is not valid UTF-8".to_owned(),
        )
    })?;
    let mut lines = text.lines().map(|l| l.trim_end_matches('\r'));
    let mut password_opt = None;
    for line in &mut lines {
        if !line.is_empty() {
            password_opt = Some(line);
            break;
        }
    }
    let password = password_opt.ok_or_else(|| {
        AuthError::ProviderFailed(
            "password-store entry has no password line".to_owned(),
        )
    })?;

    let mut meta_user: Option<String> = None;
    for line in lines {
        if let Some((key, val)) = line.split_once(':') {
            let k = key.trim().to_ascii_lowercase();
            let v = val.trim();
            if !v.is_empty()
                && matches!(k.as_str(), "username" | "user" | "login")
                && meta_user.is_none()
            {
                meta_user = Some(v.to_owned());
            }
        }
    }

    let user = explicit_username
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .map(str::to_owned)
        .or(meta_user)
        .or_else(|| {
            entry_path.and_then(extract_username_from_pass_entry)
        })
        .ok_or_else(|| {
            AuthError::ProviderFailed(
                concat!(
                    "could not resolve username from pass entry; ",
                    "add a 'user:' field or set auth.username"
                )
                .to_owned(),
            )
        })?;

    validate_credential_line(&user, password)?;
    Ok((user, SecretString::new(password)))
}

fn extract_username_from_pass_entry(entry: &str) -> Option<String> {
    if let Some((_, leaf)) = entry.rsplit_once('/') {
        let trimmed = leaf.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    if let Some((user, _)) = entry.split_once('@') {
        let trimmed = user.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

fn validate_credential_line(
    user: &str,
    password: &str,
) -> Result<(), AuthError> {
    if user.is_empty() || user.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(AuthError::ProviderFailed(
            "resolved username contains invalid control characters"
                .to_owned(),
        ));
    }
    if password.is_empty()
        || password.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(AuthError::ProviderFailed(
            "resolved password contains invalid control characters"
                .to_owned(),
        ));
    }
    Ok(())
}

fn resolve_secret_file(
    raw_path: &Path,
    username: &str,
    overrides: &HelperOverrides,
) -> Result<(String, SecretString), AuthError> {
    let path =
        expand_tilde(raw_path, overrides.home_dir().as_deref());
    if is_disallowed_tmp_path(&path) {
        return Err(AuthError::InsecureSource(
            "credential file must not reside under /tmp".to_owned(),
        ));
    }
    let meta = fs::metadata(&path).map_err(|err| {
        AuthError::ProviderFailed(format!(
            "cannot stat credential file: {err}"
        ))
    })?;
    if !meta.is_file() {
        return Err(AuthError::InsecureSource(
            "credential path must be a regular file".to_owned(),
        ));
    }
    if let Ok(canon) = fs::canonicalize(&path)
        && is_disallowed_tmp_path(&canon)
    {
        return Err(AuthError::InsecureSource(
            "credential file symlink resolves under /tmp".to_owned(),
        ));
    }
    check_unix_mode(&meta, 0o177, "0600 or 0400")?;
    if meta.len() > MAX_SECRET_FILE_BYTES {
        return Err(AuthError::ProviderFailed(format!(
            "credential file exceeds {MAX_SECRET_FILE_BYTES} bytes"
        )));
    }
    let mut raw = fs::read(&path).map_err(|err| {
        AuthError::ProviderFailed(format!(
            "cannot read credential file: {err}"
        ))
    })?;
    let parsed = parse_first_line_payload(&raw, Some(username));
    raw.zeroize();
    parsed
}

fn read_plaintext_authinfo(
    path: &Path,
) -> Result<Vec<u8>, AuthError> {
    if is_disallowed_tmp_path(path) {
        return Err(AuthError::InsecureSource(
            "authinfo file must not reside under /tmp".to_owned(),
        ));
    }
    let meta = fs::metadata(path).map_err(|err| {
        AuthError::ProviderFailed(format!(
            "cannot stat authinfo file: {err}"
        ))
    })?;
    if !meta.is_file() {
        return Err(AuthError::InsecureSource(
            "authinfo path must be a regular file".to_owned(),
        ));
    }
    if let Ok(canon) = fs::canonicalize(path)
        && is_disallowed_tmp_path(&canon)
    {
        return Err(AuthError::InsecureSource(
            "authinfo symlink resolves under /tmp".to_owned(),
        ));
    }
    check_unix_mode(&meta, 0o077, "0600 (no group/other access)")?;
    if meta.len() > MAX_SECRET_FILE_BYTES {
        return Err(AuthError::ProviderFailed(format!(
            "authinfo file exceeds {MAX_SECRET_FILE_BYTES} bytes"
        )));
    }
    fs::read(path).map_err(|err| {
        AuthError::ProviderFailed(format!(
            "cannot read authinfo file: {err}"
        ))
    })
}

async fn resolve_authinfo(
    server: &ServerConfig,
    explicit_file: Option<&Path>,
    filter_user: Option<&str>,
    filter_port: Option<&str>,
    timeout_secs: u64,
    overrides: &HelperOverrides,
) -> Result<(String, SecretString), AuthError> {
    let home = overrides.home_dir();
    let path = if let Some(p) = explicit_file {
        expand_tilde(p, home.as_deref())
    } else {
        let Some(h) = home else {
            return Err(AuthError::ProviderFailed(
                "HOME is not set for default authinfo lookup"
                    .to_owned(),
            ));
        };
        tokio::task::spawn_blocking(move || {
            let candidates = [
                h.join(".authinfo.gpg"),
                h.join(".authinfo"),
                h.join(".netrc"),
            ];
            candidates.into_iter().find(|p| p.is_file()).ok_or_else(
                || {
                    AuthError::ProviderFailed(
                        concat!(
                            "no ~/.authinfo.gpg, ~/.authinfo, ",
                            "or ~/.netrc file found"
                        )
                        .to_owned(),
                    )
                },
            )
        })
        .await
        .map_err(|err| {
            AuthError::ProviderFailed(format!(
                "authinfo lookup task failed: {err}"
            ))
        })??
    };

    let is_gpg =
        path.extension().and_then(|e| e.to_str()) == Some("gpg");
    let mut raw = if is_gpg {
        let gpg_bin = overrides
            .gpg_program
            .as_deref()
            .unwrap_or_else(|| Path::new("gpg"));
        let args = vec![
            "--quiet".to_owned(),
            "--batch".to_owned(),
            "--decrypt".to_owned(),
            "--".to_owned(),
            path.to_string_lossy().into_owned(),
        ];
        run_helper_command(gpg_bin, &args, timeout_secs, overrides)
            .await?
    } else {
        let p_c = path.clone();
        tokio::task::spawn_blocking(move || {
            read_plaintext_authinfo(&p_c)
        })
        .await
        .map_err(|err| {
            AuthError::ProviderFailed(format!(
                "authinfo read task failed: {err}"
            ))
        })??
    };

    let text = match std::str::from_utf8(&raw) {
        Ok(t) => t,
        Err(_) => {
            raw.zeroize();
            return Err(AuthError::ProviderFailed(
                "authinfo content is not valid UTF-8".to_owned(),
            ));
        }
    };
    let result = select_authinfo_match(
        text,
        &server.host,
        server.effective_port(),
        filter_port,
        filter_user,
    );
    raw.zeroize();
    result
}

#[derive(Debug, Default)]
struct AuthinfoRecord {
    host: Option<String>,
    user: Option<String>,
    password: Option<SecretString>,
    port: Option<String>,
}

fn select_authinfo_match(
    content: &str,
    host: &str,
    port: u16,
    filter_port: Option<&str>,
    filter_user: Option<&str>,
) -> Result<(String, SecretString), AuthError> {
    let records = parse_authinfo_records(content)?;
    let port_str = port.to_string();
    let mut best_default: Option<(String, SecretString)> = None;

    for rec in records {
        let is_exact_host = match &rec.host {
            Some(h) if h.eq_ignore_ascii_case(host) => true,
            Some(_) => continue,
            None => false,
        };
        if let Some(entry_port) = &rec.port
            && !authinfo_port_matches(
                entry_port,
                port,
                &port_str,
                filter_port,
            )
        {
            continue;
        }
        let Some(user) = rec.user.filter(|u| !u.is_empty()) else {
            continue;
        };
        if let Some(req_user) = filter_user
            && user != req_user
        {
            continue;
        }
        let Some(password) = rec.password.filter(|p| !p.is_empty())
        else {
            continue;
        };
        validate_credential_line(&user, password.expose())?;
        if is_exact_host {
            return Ok((user, password));
        }
        if best_default.is_none() {
            best_default = Some((user, password));
        }
    }

    best_default.ok_or_else(|| {
        AuthError::ProviderFailed(format!(
            "no matching authinfo entry found for '{host}'"
        ))
    })
}

fn authinfo_port_matches(
    entry_port: &str,
    port: u16,
    port_str: &str,
    filter_port: Option<&str>,
) -> bool {
    if entry_port == port_str {
        return true;
    }
    if let Some(fp) = filter_port
        && entry_port.eq_ignore_ascii_case(fp)
    {
        return true;
    }
    match port {
        119 => entry_port.eq_ignore_ascii_case("nntp"),
        563 => {
            entry_port.eq_ignore_ascii_case("nntps")
                || entry_port.eq_ignore_ascii_case("snews")
        }
        143 => entry_port.eq_ignore_ascii_case("imap"),
        993 => entry_port.eq_ignore_ascii_case("imaps"),
        465 => entry_port.eq_ignore_ascii_case("smtps"),
        587 => {
            entry_port.eq_ignore_ascii_case("submission")
                || entry_port.eq_ignore_ascii_case("smtp")
        }
        _ => false,
    }
}

fn parse_authinfo_records(
    content: &str,
) -> Result<Vec<AuthinfoRecord>, AuthError> {
    let tokens = tokenize_authinfo(content)?;
    let mut records = Vec::new();
    let mut current: Option<AuthinfoRecord> = None;
    let mut i = 0usize;

    while i < tokens.len() {
        let key = tokens[i].as_str();
        if key == "default" {
            if let Some(rec) = current.take() {
                records.push(rec);
            }
            current = Some(AuthinfoRecord::default());
            i += 1;
            continue;
        }
        if key == "machine" {
            if let Some(rec) = current.take() {
                records.push(rec);
            }
            let val = tokens.get(i + 1).ok_or_else(|| {
                AuthError::ProviderFailed(
                    "authinfo 'machine' keyword missing host value"
                        .to_owned(),
                )
            })?;
            current = Some(AuthinfoRecord {
                host: Some(val.clone()),
                ..AuthinfoRecord::default()
            });
            i += 2;
            continue;
        }
        let Some(val) = tokens.get(i + 1) else {
            break;
        };
        let rec = current.get_or_insert_with(AuthinfoRecord::default);
        match key {
            "login" | "account" | "user" => {
                rec.user = Some(val.clone());
            }
            "password" | "secret" => {
                rec.password = Some(SecretString::new(val.as_str()));
            }
            "port" | "protocol" => {
                rec.port = Some(val.clone());
            }
            _ => {}
        }
        i += 2;
    }
    if let Some(rec) = current {
        records.push(rec);
    }
    Ok(records)
}

fn tokenize_authinfo(
    content: &str,
) -> Result<Vec<String>, AuthError> {
    let mut tokens = Vec::new();
    let bytes = content.as_bytes();
    let mut i = 0usize;
    let mut line_start = true;

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\n' {
            i += 1;
            line_start = true;
            continue;
        }
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'#' && line_start {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        line_start = false;
        if b == b'"' || b == b'\'' {
            let quote = b;
            i += 1;
            let mut buf = Vec::new();
            let mut closed = false;
            while i < bytes.len() {
                let c = bytes[i];
                if quote == b'"' && c == b'\\' && i + 1 < bytes.len()
                {
                    i += 1;
                    buf.push(bytes[i]);
                    i += 1;
                    continue;
                }
                if c == quote {
                    i += 1;
                    closed = true;
                    break;
                }
                buf.push(c);
                i += 1;
            }
            if !closed {
                return Err(AuthError::ProviderFailed(
                    "unterminated quoted token in authinfo"
                        .to_owned(),
                ));
            }
            let s = String::from_utf8(buf).map_err(|_| {
                AuthError::ProviderFailed(
                    "invalid UTF-8 in authinfo token".to_owned(),
                )
            })?;
            tokens.push(s);
        } else {
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            tokens.push(content[start..i].to_owned());
        }
    }
    Ok(tokens)
}

fn expand_tilde(path: &Path, home: Option<&Path>) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path.to_path_buf();
    };
    if let Some(rest) = s.strip_prefix("~/")
        && let Some(h) = home
    {
        return h.join(rest);
    }
    if s == "~"
        && let Some(h) = home
    {
        return h.to_path_buf();
    }
    path.to_path_buf()
}

#[cfg(unix)]
fn check_unix_mode(
    meta: &fs::Metadata,
    forbidden_bits: u32,
    expected_desc: &str,
) -> Result<(), AuthError> {
    use std::os::unix::fs::PermissionsExt;

    let mode = meta.permissions().mode() & 0o777;
    if mode & forbidden_bits != 0 {
        return Err(AuthError::InsecureSource(format!(
            concat!(
                "file permissions {0:04o} are too permissive; ",
                "expected {1}"
            ),
            mode, expected_desc
        )));
    }
    Ok(())
}

#[cfg(not(unix))]
fn check_unix_mode(
    _meta: &fs::Metadata,
    _forbidden_bits: u32,
    _expected_desc: &str,
) -> Result<(), AuthError> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::atomic::{AtomicU64, Ordering};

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
        let dir = base.join(format!(
            "nnus-auth-{tag}-{}-{id}",
            std::process::id()
        ));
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
        assert_eq!(
            check.username_mask.as_deref(),
            Some("<redacted>")
        );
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
            &format!(
                "printf '%s' \"$n\" > '{}'",
                counter_file.display()
            ),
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
    async fn pass_provider_auto_discovers_unique_host_entry()
    -> TestResult {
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
            dir.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("test")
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
}
