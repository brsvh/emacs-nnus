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

//! Credential provider execution (`pass` discovery, direct `argv`
//! helpers, and output parsing).

use std::fs;
use std::path::{Component, Path};
use std::process::Stdio;
use std::time::Duration;

use nnus_core::{
    AuthConfig, AuthError, CommandOutputFormat, SecretString,
    ServerConfig, pass_candidate_suffixes,
};
use tokio::io::AsyncReadExt;
use tokio::process::Command;
use zeroize::Zeroize;

use super::authinfo::{resolve_authinfo, resolve_secret_file};
use super::{
    HelperOverrides, MAX_HELPER_STDERR_BYTES, MAX_HELPER_STDOUT_BYTES,
};

pub(super) async fn resolve_provider(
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

pub(super) fn discover_pass_entry(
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

pub(super) fn validate_relative_entry(
    entry: &str,
) -> Result<(), AuthError> {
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

pub(super) async fn run_helper_command(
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

pub(super) async fn read_capped<R: AsyncReadExt + Unpin>(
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

pub(super) fn sanitize_stderr(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let first = text.lines().next().unwrap_or("").trim();
    let cleaned: String = first
        .chars()
        .filter(|c| !c.is_control())
        .take(160)
        .collect();
    cleaned
}

pub(super) fn parse_first_line_payload(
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

pub(super) fn parse_pass_payload(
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

pub(super) fn extract_username_from_pass_entry(
    entry: &str,
) -> Option<String> {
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

pub(super) fn validate_credential_line(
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
