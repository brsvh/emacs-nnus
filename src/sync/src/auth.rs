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

//! Pluggable credential cache and `config.toml` loader.

mod authinfo;
mod providers;

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use nnus_core::{
    AuthError, AuthFuture, AuthMode, CredentialSource, Credentials,
    NnusConfig, ServerConfig,
};
use serde::Serialize;
use tokio::sync::Mutex as AsyncMutex;

use providers::resolve_provider;

use crate::SyncError;

/// Hard cap on stdout read from external credential helpers (64 KiB).
const MAX_HELPER_STDOUT_BYTES: usize = 64 * 1024;

/// Hard cap on stderr read from external credential helpers (4 KiB).
const MAX_HELPER_STDERR_BYTES: usize = 4 * 1024;

/// Hard cap on restricted password file size (64 KiB).
const MAX_SECRET_FILE_BYTES: u64 = 64 * 1024;

/// Masked placeholder used in diagnostic output when a username is
/// resolved (never reveals personal account names).
const MASKED_USERNAME: &str = "<redacted>";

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
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future releases the per-server async
    /// mutex and terminates any in-flight external credential child
    /// process via `kill_on_drop`.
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
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future before acquiring the server
    /// slot lock leaves cached credentials unchanged.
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
    ///
    /// # Cancellation
    ///
    /// Cancel-safe: dropping the future cancels any in-flight
    /// provider lookup without mutating the credential cache.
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
