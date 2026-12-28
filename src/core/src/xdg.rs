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

//! Strict XDG Base Directory path resolution (zero I/O).

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::CoreError;

const APP_DIR: &str = "nnus";

/// Ephemeral runtime paths strictly under `$XDG_RUNTIME_DIR/nnus`.
///
/// Never falls back to `/tmp`: when `$XDG_RUNTIME_DIR` is absent or
/// relative, runtime staging is disabled and IPC payloads fall back
/// to in-band blobs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RuntimePaths {
    /// Base runtime directory (`$XDG_RUNTIME_DIR/nnus`).
    pub root: PathBuf,
    /// Unix domain socket path (`$XDG_RUNTIME_DIR/nnus/nnusd.sock`).
    pub socket_file: PathBuf,
    /// Staging bypass root (`$XDG_RUNTIME_DIR/nnus/stage`).
    pub stage_dir: PathBuf,
    /// Daemon single-instance lock file.
    pub lock_file: PathBuf,
    /// Daemon PID file.
    pub pid_file: PathBuf,
}

impl RuntimePaths {
    /// Build [`RuntimePaths`] from an absolute `XDG_RUNTIME_DIR`.
    #[must_use]
    pub fn from_runtime_base(base: &Path) -> Self {
        let root = base.join(APP_DIR);
        Self {
            socket_file: root.join("nnusd.sock"),
            stage_dir: root.join("stage"),
            lock_file: root.join("nnusd.lock"),
            pid_file: root.join("nnusd.pid"),
            root,
        }
    }
}

/// Complete resolved XDG directory layout for `nnus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct XdgPaths {
    /// Configuration directory (`$XDG_CONFIG_HOME/nnus`).
    pub config_dir: PathBuf,
    /// Main configuration file (`$XDG_CONFIG_HOME/nnus/config.toml`).
    pub config_file: PathBuf,
    /// Persistent data directory (`$XDG_DATA_HOME/nnus`).
    pub data_dir: PathBuf,
    /// Primary SQLite metadata database (`meta.sqlite`).
    pub meta_db: PathBuf,
    /// Permanent packfile persistent directory (`persistent/`).
    pub persistent_dir: PathBuf,
    /// Managed Maildir directory (`$XDG_DATA_HOME/nnus/maildir`).
    pub maildir_dir: PathBuf,
    /// Zstd dictionary directory (`dict/`).
    pub dict_dir: PathBuf,
    /// Rebuildable cache directory (`$XDG_CACHE_HOME/nnus`).
    pub cache_dir: PathBuf,
    /// Ephemeral generational packfile cache (`cache/`).
    pub cache_pack_dir: PathBuf,
    /// Rebuildable Tantivy index directory (`index/`).
    pub index_dir: PathBuf,
    /// Persistent state directory (`$XDG_STATE_HOME/nnus`).
    pub state_dir: PathBuf,
    /// Rotating daemon log directory (`log/`).
    pub log_dir: PathBuf,
    /// Ephemeral runtime paths when `$XDG_RUNTIME_DIR` is valid.
    pub runtime: Option<RuntimePaths>,
}

impl XdgPaths {
    /// Resolve [`XdgPaths`] from the current process environment.
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::MissingBaseDir`] if an XDG directory is
    /// unset (or relative) and `HOME` is also unset or relative.
    pub fn from_env() -> Result<Self, CoreError> {
        Self::resolve(|key| env::var_os(key))
    }

    /// Resolve [`XdgPaths`] using a caller-supplied environment
    /// lookup function (pure and side-effect free).
    ///
    /// # Errors
    ///
    /// Returns [`CoreError::MissingBaseDir`] if a required base
    /// directory cannot be resolved to an absolute path.
    pub fn resolve<F>(mut lookup: F) -> Result<Self, CoreError>
    where
        F: FnMut(&str) -> Option<OsString>,
    {
        let home = lookup("HOME").and_then(absolute_path);

        let config_base = resolve_base(
            lookup("XDG_CONFIG_HOME"),
            home.as_deref(),
            ".config",
            "XDG_CONFIG_HOME",
        )?;
        let data_base = resolve_base(
            lookup("XDG_DATA_HOME"),
            home.as_deref(),
            ".local/share",
            "XDG_DATA_HOME",
        )?;
        let cache_base = resolve_base(
            lookup("XDG_CACHE_HOME"),
            home.as_deref(),
            ".cache",
            "XDG_CACHE_HOME",
        )?;
        let state_base = resolve_base(
            lookup("XDG_STATE_HOME"),
            home.as_deref(),
            ".local/state",
            "XDG_STATE_HOME",
        )?;

        let runtime = lookup("XDG_RUNTIME_DIR")
            .and_then(absolute_path)
            .map(|base| RuntimePaths::from_runtime_base(&base));

        let config_dir = config_base.join(APP_DIR);
        let data_dir = data_base.join(APP_DIR);
        let cache_dir = cache_base.join(APP_DIR);
        let state_dir = state_base.join(APP_DIR);

        Ok(Self {
            config_file: config_dir.join("config.toml"),
            config_dir,
            meta_db: data_dir.join("meta.sqlite"),
            persistent_dir: data_dir.join("persistent"),
            maildir_dir: data_dir.join("maildir"),
            dict_dir: data_dir.join("dict"),
            data_dir,
            cache_pack_dir: cache_dir.join("cache"),
            index_dir: cache_dir.join("index"),
            cache_dir,
            log_dir: state_dir.join("log"),
            state_dir,
            runtime,
        })
    }
}

fn absolute_path(raw: OsString) -> Option<PathBuf> {
    if raw.is_empty() {
        return None;
    }
    let path = PathBuf::from(raw);
    path.is_absolute().then_some(path)
}

/// Expand a leading `~` or `~/` using `HOME` and validate that the
/// resulting path is absolute and free of control characters.
///
/// # Errors
///
/// Returns [`CoreError::InvalidConfig`] if `raw` is empty, contains
/// control characters, or is relative without a `~/` prefix, or
/// [`CoreError::MissingBaseDir`] if `~/` is used while `HOME` is
/// unset or relative.
pub fn expand_tilde_path(raw: &str) -> Result<PathBuf, CoreError> {
    expand_tilde_path_with(raw, |k| env::var_os(k))
}

/// Pure testable variant of [`expand_tilde_path`] using caller
/// environment lookup `lookup`.
///
/// # Errors
///
/// Returns [`CoreError::InvalidConfig`] or
/// [`CoreError::MissingBaseDir`].
pub fn expand_tilde_path_with<F>(
    raw: &str,
    mut lookup: F,
) -> Result<PathBuf, CoreError>
where
    F: FnMut(&str) -> Option<OsString>,
{
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.bytes().any(|b| b < 0x20 || b == 0x7f)
    {
        return Err(CoreError::InvalidConfig(
            "path is empty or contains control characters".to_owned(),
        ));
    }
    if trimmed == "~" {
        return lookup("HOME")
            .and_then(absolute_path)
            .ok_or(CoreError::MissingBaseDir("HOME"));
    }
    if let Some(rest) = trimmed.strip_prefix("~/") {
        let home = lookup("HOME")
            .and_then(absolute_path)
            .ok_or(CoreError::MissingBaseDir("HOME"))?;
        return Ok(home.join(rest));
    }
    let path = PathBuf::from(trimmed);
    if !path.is_absolute() {
        return Err(CoreError::InvalidConfig(format!(
            "path '{trimmed}' must be absolute or start with '~/'"
        )));
    }
    Ok(path)
}

fn resolve_base(
    xdg_value: Option<OsString>,
    home: Option<&Path>,
    fallback_suffix: &str,
    var_name: &'static str,
) -> Result<PathBuf, CoreError> {
    if let Some(path) = xdg_value.and_then(absolute_path) {
        return Ok(path);
    }
    home.map(|base| base.join(fallback_suffix))
        .ok_or(CoreError::MissingBaseDir(var_name))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn map_lookup(
        pairs: &[(&str, &str)],
    ) -> impl FnMut(&str) -> Option<OsString> {
        let map: HashMap<String, OsString> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), OsString::from(v)))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn resolves_defaults_from_home_without_tmp_fallback()
    -> Result<(), CoreError> {
        let paths = XdgPaths::resolve(map_lookup(&[(
            "HOME",
            "/home/alice",
        )]))?;
        assert_eq!(
            paths.config_file,
            PathBuf::from("/home/alice/.config/nnus/config.toml")
        );
        assert_eq!(
            paths.meta_db,
            PathBuf::from(
                "/home/alice/.local/share/nnus/meta.sqlite"
            )
        );
        assert_eq!(
            paths.persistent_dir,
            PathBuf::from("/home/alice/.local/share/nnus/persistent")
        );
        assert_eq!(
            paths.cache_pack_dir,
            PathBuf::from("/home/alice/.cache/nnus/cache")
        );
        assert_eq!(
            paths.log_dir,
            PathBuf::from("/home/alice/.local/state/nnus/log")
        );
        assert!(paths.runtime.is_none());
        Ok(())
    }

    #[test]
    fn honors_explicit_xdg_and_rejects_relative_runtime_dir()
    -> Result<(), CoreError> {
        let paths = XdgPaths::resolve(map_lookup(&[
            ("HOME", "/home/alice"),
            ("XDG_CONFIG_HOME", "/cfg"),
            ("XDG_DATA_HOME", "/data"),
            ("XDG_CACHE_HOME", "/cache"),
            ("XDG_STATE_HOME", "/state"),
            ("XDG_RUNTIME_DIR", "relative/runtime"),
        ]))?;
        assert_eq!(
            paths.config_file,
            PathBuf::from("/cfg/nnus/config.toml")
        );
        assert_eq!(
            paths.meta_db,
            PathBuf::from("/data/nnus/meta.sqlite")
        );
        assert_eq!(
            paths.index_dir,
            PathBuf::from("/cache/nnus/index")
        );
        assert_eq!(paths.log_dir, PathBuf::from("/state/nnus/log"));
        assert!(paths.runtime.is_none());

        let with_rt = XdgPaths::resolve(map_lookup(&[
            ("HOME", "/home/alice"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
        ]))?;
        let rt = with_rt.runtime.as_ref();
        assert!(rt.is_some());
        if let Some(rt) = rt {
            assert_eq!(
                rt.socket_file,
                PathBuf::from("/run/user/1000/nnus/nnusd.sock")
            );
            assert_eq!(
                rt.stage_dir,
                PathBuf::from("/run/user/1000/nnus/stage")
            );
        }
        Ok(())
    }

    #[test]
    fn errors_when_home_and_xdg_are_missing() {
        let res = XdgPaths::resolve(map_lookup(&[]));
        assert_eq!(
            res,
            Err(CoreError::MissingBaseDir("XDG_CONFIG_HOME"))
        );
    }
}
