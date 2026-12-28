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

//! `.authinfo.gpg`, `.authinfo`, `.netrc`, and restricted secret-file
//! credential resolvers.

use std::fs;
use std::path::{Path, PathBuf};

use nnus_core::{
    AuthError, SecretString, ServerConfig, is_disallowed_tmp_path,
};
use zeroize::Zeroize;

use super::providers::{
    parse_first_line_payload, run_helper_command,
    validate_credential_line,
};
use super::{HelperOverrides, MAX_SECRET_FILE_BYTES};

pub(super) fn resolve_secret_file(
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

pub(super) fn read_plaintext_authinfo(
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

pub(super) async fn resolve_authinfo(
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
pub(super) struct AuthinfoRecord {
    host: Option<String>,
    user: Option<String>,
    password: Option<SecretString>,
    port: Option<String>,
}

pub(super) fn select_authinfo_match(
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

pub(super) fn authinfo_port_matches(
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

pub(super) fn parse_authinfo_records(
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

pub(super) fn tokenize_authinfo(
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

pub(super) fn expand_tilde(
    path: &Path,
    home: Option<&Path>,
) -> PathBuf {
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
pub(super) fn check_unix_mode(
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
pub(super) fn check_unix_mode(
    _meta: &fs::Metadata,
    _forbidden_bits: u32,
    _expected_desc: &str,
) -> Result<(), AuthError> {
    Ok(())
}
