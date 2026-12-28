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

//! Shared `config.toml`, credential cache, and per-server NNTP
//! connection pool registry (`NntpRuntime`).

use std::collections::HashMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use nnus_core::{
    AuthError, BackgroundAuthPolicy, CredentialSource,
    DEFAULT_IDLE_TIMEOUT_SECS, DEFAULT_LOCAL_MAX_CONNS,
    GeneralConfig, NnusConfig, RedactedServerConfig, RefreshPolicy,
    ServerConfig, ServerKind,
};
use nnus_imap::{ImapConnectConfig, ImapPool, ImapRwPool};
use nnus_nntp::{
    DEFAULT_IO_TIMEOUT, NntpConn, NntpConnectConfig, PooledConn,
    ServerPool, VerbAudit,
};
use nnus_store::StoreWriter;

use crate::{CredentialCache, SyncError, load_config_file};

/// Effective refresh, TTL, cold-auth, and periodic timer policies
/// resolved for a single server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServerRefreshPolicies {
    /// On-demand `LIST ACTIVE` refresh policy.
    pub active_refresh: RefreshPolicy,
    /// `LIST ACTIVE` cache TTL in seconds.
    pub active_ttl_secs: u64,
    /// On-demand `LIST NEWSGROUPS` refresh policy.
    pub description_refresh: RefreshPolicy,
    /// `LIST NEWSGROUPS` cache TTL in seconds.
    pub description_ttl_secs: u64,
    /// Cold-credential gate for silent background refreshes.
    pub background_auth: BackgroundAuthPolicy,
    /// Periodic overview auto-sync interval (`0` = disabled).
    pub auto_sync_interval_secs: u64,
    /// Periodic active-list auto-refresh interval (`0` = disabled).
    pub auto_active_interval_secs: u64,
}

/// Resolved transport, auth, and pool settings for one NNTP server.
#[derive(Clone)]
pub struct ResolvedNntpServer {
    /// Logical server name (`server.name`).
    pub server_name: String,
    /// Low-level NNTP connection handshake configuration.
    pub connect: NntpConnectConfig,
    /// Optional pluggable credential provider.
    pub auth: Option<Arc<dyn CredentialSource>>,
    /// Redacted non-sensitive JSON suitable for SQLite
    /// `server.config`.
    pub redacted_config_json: String,
    /// Maximum concurrent connections allowed for this server.
    pub max_conns: usize,
    /// Idle pool eviction timeout for this server.
    pub idle_timeout: Duration,
    /// Initial overview sliding-window depth (`0` = unlimited).
    pub overview_depth: u64,
    /// True when resolved from `config.toml` rather than a legacy
    /// database `server.config` row.
    pub from_config_file: bool,
}

impl fmt::Debug for ResolvedNntpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedNntpServer")
            .field("server_name", &self.server_name)
            .field("connect", &self.connect)
            .field("has_auth", &self.auth.is_some())
            .field("max_conns", &self.max_conns)
            .field("idle_timeout", &self.idle_timeout)
            .field("overview_depth", &self.overview_depth)
            .field("from_config_file", &self.from_config_file)
            .finish()
    }
}

impl ResolvedNntpServer {
    /// Build a resolved NNTP server descriptor from a validated
    /// `config.toml` [`ServerConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::InvalidArg`] if `srv.kind` is not NNTP.
    pub fn from_server_config(
        server_name: &str,
        srv: &ServerConfig,
        general: &GeneralConfig,
        auth: Option<Arc<dyn CredentialSource>>,
    ) -> Result<Self, SyncError> {
        if srv.kind != ServerKind::Nntp {
            return Err(SyncError::InvalidArg(format!(
                "server '{server_name}' has kind '{}', not 'nntp'",
                srv.kind.as_str()
            )));
        }
        let connect = NntpConnectConfig::from_server_config(
            server_name,
            srv,
            general,
        );
        let eff_auth = srv.auth.as_ref().and(auth);
        let redacted_config_json = srv.to_redacted_json(general)?;
        let idle_secs = srv.effective_idle_timeout_secs(general);
        Ok(Self {
            server_name: server_name.to_owned(),
            connect,
            auth: eff_auth,
            redacted_config_json,
            max_conns: srv.effective_max_conns(),
            idle_timeout: Duration::from_secs(idle_secs),
            overview_depth: srv.effective_overview_depth(general),
            from_config_file: true,
        })
    }

    /// Build a resolved plain-TCP NNTP server from an explicit
    /// `host:port` endpoint string.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Nntp`] if `endpoint` cannot be parsed.
    pub fn from_plain_endpoint(
        server_name: &str,
        endpoint: &str,
    ) -> Result<Self, SyncError> {
        let mut connect = NntpConnectConfig::plain_endpoint(
            endpoint,
            DEFAULT_IO_TIMEOUT,
        )?;
        connect.server_name = server_name.to_owned();
        let redacted_config_json = serde_json::json!({
            "endpoint": endpoint,
        })
        .to_string();
        Ok(Self {
            server_name: server_name.to_owned(),
            connect,
            auth: None,
            redacted_config_json,
            max_conns: DEFAULT_LOCAL_MAX_CONNS,
            idle_timeout: Duration::from_secs(
                DEFAULT_IDLE_TIMEOUT_SECS,
            ),
            overview_depth: 0,
            from_config_file: false,
        })
    }

    /// Build a resolved NNTP server from a stored SQLite
    /// `server.config` JSON string, supporting both legacy
    /// `{"endpoint":"host:port"}` rows and redacted config objects.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Auth`] if the row requires authentication
    /// not present in `config.toml`, or [`SyncError::InvalidArg`] if
    /// no endpoint or host/port is present.
    pub fn from_db_config(
        server_name: &str,
        config_json: &str,
    ) -> Result<Self, SyncError> {
        // Prefer rich `RedactedServerConfig` before checking legacy
        // `{"endpoint":"host:port"}` because `RedactedServerConfig`
        // also carries `endpoint` alongside `tls` and `auth`.
        if let Ok(redacted) =
            serde_json::from_str::<RedactedServerConfig>(config_json)
        {
            if redacted.auth.is_some() {
                return Err(SyncError::Auth(
                    AuthError::NotConfigured(server_name.to_owned()),
                ));
            }
            let connect = NntpConnectConfig {
                server_name: server_name.to_owned(),
                host: redacted.host,
                port: redacted.port,
                tls: redacted.tls,
                compress: redacted.compress,
                auth_mode: None,
                allow_insecure_auth: redacted.allow_insecure_auth,
                io_timeout: Duration::from_secs(
                    redacted.io_timeout_secs.max(1),
                ),
                custom_roots: None,
            };
            return Ok(Self {
                server_name: server_name.to_owned(),
                connect,
                auth: None,
                redacted_config_json: config_json.to_owned(),
                max_conns: redacted.max_conns.clamp(1, 8),
                idle_timeout: Duration::from_secs(
                    redacted.idle_timeout_secs.max(1),
                ),
                overview_depth: redacted.overview_depth,
                from_config_file: false,
            });
        }

        let val: serde_json::Value =
            serde_json::from_str(config_json).map_err(|e| {
                SyncError::InvalidArg(format!(
                    concat!(
                        "invalid server.config JSON ",
                        "for '{server_name}': {e}"
                    ),
                    server_name = server_name,
                    e = e
                ))
            })?;

        if let Some(ep) = val
            .get("endpoint")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Self::from_plain_endpoint(server_name, ep);
        }

        Err(SyncError::InvalidArg(format!(
            "server '{server_name}' has no endpoint or host"
        )))
    }

    /// Return the formatted `host:port` endpoint string.
    #[must_use]
    pub fn endpoint(&self) -> String {
        self.connect.endpoint()
    }
}

struct RuntimeInner {
    config: NnusConfig,
    creds: Arc<CredentialCache>,
}

/// Shared configuration, single-flight credential cache, and
/// per-server bounded NNTP connection pool registry.
pub struct NntpRuntime {
    inner: StdRwLock<RuntimeInner>,
    pools: StdMutex<HashMap<String, ServerPool>>,
    imap_pools: StdMutex<HashMap<String, ImapPool>>,
    imap_rw_pools: StdMutex<HashMap<String, ImapRwPool>>,
}

impl fmt::Debug for NntpRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let srv_count = self
            .inner
            .read()
            .map(|g| g.config.servers.len())
            .unwrap_or(0);
        let pool_count =
            self.pools.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("NntpRuntime")
            .field("servers", &srv_count)
            .field("active_pools", &pool_count)
            .finish()
    }
}

impl NntpRuntime {
    /// Construct a runtime from an already-parsed [`NnusConfig`].
    #[must_use]
    pub fn new(config: NnusConfig) -> Self {
        let creds = Arc::new(CredentialCache::from_config(&config));
        Self {
            inner: StdRwLock::new(RuntimeInner { config, creds }),
            pools: StdMutex::new(HashMap::new()),
            imap_pools: StdMutex::new(HashMap::new()),
            imap_rw_pools: StdMutex::new(HashMap::new()),
        }
    }

    /// Load `config.toml` from `path` (returning an empty default
    /// configuration when the file does not exist).
    ///
    /// # Errors
    ///
    /// Returns [`SyncError`] if `path` exists but cannot be read or
    /// fails validation.
    pub fn load_from_path(path: &Path) -> Result<Self, SyncError> {
        let cfg = load_config_file(path)?;
        Ok(Self::new(cfg))
    }

    /// Return a cloned snapshot of the currently active
    /// [`NnusConfig`].
    #[must_use]
    pub fn config(&self) -> NnusConfig {
        match self.inner.read() {
            Ok(g) => g.config.clone(),
            Err(poisoned) => poisoned.into_inner().config.clone(),
        }
    }

    /// Return the currently active shared [`CredentialCache`].
    #[must_use]
    pub fn credentials(&self) -> Arc<CredentialCache> {
        match self.inner.read() {
            Ok(g) => Arc::clone(&g.creds),
            Err(poisoned) => Arc::clone(&poisoned.into_inner().creds),
        }
    }

    /// Atomically replace the active configuration, refreshing the
    /// credential cache (preserving warm entries for unchanged
    /// servers) and evicting stale pooled connections.
    pub fn replace_config(&self, config: NnusConfig) {
        {
            let mut guard = match self.inner.write() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.creds.reload(&config);
            guard.config = config;
        }
        let mut pools = match self.pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        for pool in pools.values() {
            pool.evict_all_idle();
        }
        pools.clear();
        let mut ipools = match self.imap_pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        for pool in ipools.values() {
            pool.evict_all_idle();
        }
        ipools.clear();
        let mut rwpools = match self.imap_rw_pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        for pool in rwpools.values() {
            pool.evict_all_idle();
        }
        rwpools.clear();
    }

    /// Return the effective refresh, TTL, cold-auth, and periodic
    /// timer policies for `server_name`.
    #[must_use]
    pub fn effective_policies(
        &self,
        server_name: &str,
    ) -> ServerRefreshPolicies {
        let cfg = self.config();
        if let Some(srv) = cfg.server(server_name) {
            ServerRefreshPolicies {
                active_refresh: srv
                    .effective_active_refresh(&cfg.general),
                active_ttl_secs: srv
                    .effective_active_ttl_secs(&cfg.general),
                description_refresh: srv
                    .effective_description_refresh(&cfg.general),
                description_ttl_secs: srv
                    .effective_description_ttl_secs(&cfg.general),
                background_auth: srv
                    .effective_background_auth(&cfg.general),
                auto_sync_interval_secs: srv
                    .effective_auto_sync_interval_secs(&cfg.general),
                auto_active_interval_secs: srv
                    .effective_auto_active_interval_secs(
                        &cfg.general,
                    ),
            }
        } else {
            ServerRefreshPolicies {
                active_refresh: cfg.general.active_refresh,
                active_ttl_secs: cfg.general.active_ttl_secs,
                description_refresh: cfg.general.description_refresh,
                description_ttl_secs: cfg
                    .general
                    .description_ttl_secs,
                background_auth: cfg.general.background_auth,
                auto_sync_interval_secs: cfg
                    .general
                    .auto_sync_interval_secs,
                auto_active_interval_secs: cfg
                    .general
                    .auto_active_interval_secs,
            }
        }
    }

    /// Return true when a silent background task (periodic timer or
    /// TTL/always revalidation) is permitted to touch `server_name`
    /// under its effective `background_auth` policy without risking
    /// an unexpected interactive credential prompt.
    #[must_use]
    pub fn allows_background_auth(
        &self,
        server_name: &str,
        fallback_db_config: Option<&str>,
    ) -> bool {
        let (cfg, creds) = {
            let guard = match self.inner.read() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            (guard.config.clone(), Arc::clone(&guard.creds))
        };
        if let Some(srv) = cfg.server(server_name) {
            let Some(ref auth_cfg) = srv.auth else {
                return true;
            };
            match srv.effective_background_auth(&cfg.general) {
                BackgroundAuthPolicy::AllowCold => true,
                BackgroundAuthPolicy::WarmOrNoninteractive => {
                    auth_cfg.is_noninteractive()
                        || creds.is_warm(server_name)
                }
                BackgroundAuthPolicy::AnonymousOnly | _ => false,
            }
        } else if let Some(raw) = fallback_db_config
            && let Ok(redacted) =
                serde_json::from_str::<RedactedServerConfig>(raw)
            && redacted.auth.is_some()
        {
            false
        } else {
            true
        }
    }

    /// Reload `config.toml` from `path`, replacing in-memory state
    /// and returning the number of configured servers.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError`] if `path` cannot be read or validated.
    pub fn reload_from_path(
        &self,
        path: &Path,
    ) -> Result<usize, SyncError> {
        let cfg = load_config_file(path)?;
        let count = cfg.servers.len();
        self.replace_config(cfg);
        Ok(count)
    }

    /// Upsert all non-sensitive server definitions from `config.toml`
    /// into SQLite via `ON CONFLICT(name) DO UPDATE`, preserving any
    /// existing `server.id` and foreign keys.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::Store`] if SQLite upsert fails.
    pub fn sync_servers_to_store(
        &self,
        writer: &StoreWriter,
    ) -> Result<usize, SyncError> {
        let cfg = self.config();
        let mut count = 0usize;
        for (name, srv) in &cfg.servers {
            let redacted = srv.to_redacted_json(&cfg.general)?;
            let _ = writer.upsert_server_config(
                srv.kind.as_str(),
                name,
                &redacted,
            )?;
            count += 1;
        }
        Ok(count)
    }

    /// Resolve an NNTP server by `server_name`, preferring
    /// `config.toml` and falling back to a stored `server.config`
    /// JSON row for legacy endpoints.
    ///
    /// # Errors
    ///
    /// Returns [`SyncError`] if the server cannot be resolved.
    pub fn resolve_nntp_server(
        &self,
        server_name: &str,
        fallback_db_config: Option<&str>,
    ) -> Result<ResolvedNntpServer, SyncError> {
        let (cfg, creds) = {
            let guard = match self.inner.read() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            (guard.config.clone(), Arc::clone(&guard.creds))
        };
        if let Some(srv) = cfg.server(server_name) {
            let auth: Option<Arc<dyn CredentialSource>> = srv
                .auth
                .as_ref()
                .map(|_| creds as Arc<dyn CredentialSource>);
            return ResolvedNntpServer::from_server_config(
                server_name,
                srv,
                &cfg.general,
                auth,
            );
        }
        if let Some(raw_json) = fallback_db_config {
            return ResolvedNntpServer::from_db_config(
                server_name,
                raw_json,
            );
        }
        Err(SyncError::InvalidArg(format!(
            "unknown NNTP server '{server_name}'"
        )))
    }

    /// Return (or create) the bounded [`ServerPool`] for `resolved`.
    #[must_use]
    pub fn pool_for(
        &self,
        resolved: &ResolvedNntpServer,
    ) -> ServerPool {
        let mut guard = match self.pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(existing) = guard.get(&resolved.server_name)
            && existing.config().endpoint()
                == resolved.connect.endpoint()
            && existing.config().tls == resolved.connect.tls
            && existing.config().compress == resolved.connect.compress
        {
            return existing.clone();
        }
        let pool = ServerPool::new(
            resolved.connect.clone(),
            resolved.auth.clone(),
            resolved.max_conns,
            resolved.idle_timeout,
        );
        guard.insert(resolved.server_name.clone(), pool.clone());
        pool
    }

    /// Return (or create) the bounded [`ImapPool`] for `server_name`.
    #[must_use]
    pub fn imap_pool_for(
        &self,
        server_name: &str,
        connect: &ImapConnectConfig,
        auth: Option<Arc<dyn CredentialSource>>,
        max_conns: usize,
        idle_timeout: Duration,
    ) -> ImapPool {
        let mut guard = match self.imap_pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(existing) = guard.get(server_name)
            && existing.config().endpoint() == connect.endpoint()
            && existing.config().tls == connect.tls
            && existing.config().compress == connect.compress
        {
            return existing.clone();
        }
        let pool = ImapPool::new(
            connect.clone(),
            auth,
            max_conns,
            idle_timeout,
        );
        guard.insert(server_name.to_owned(), pool.clone());
        pool
    }

    /// Return (or create) the bounded writable [`ImapRwPool`] for
    /// `server_name`.
    #[must_use]
    pub fn imap_rw_pool_for(
        &self,
        server_name: &str,
        connect: &ImapConnectConfig,
        auth: Option<Arc<dyn CredentialSource>>,
        max_conns: usize,
        idle_timeout: Duration,
    ) -> ImapRwPool {
        let mut guard = match self.imap_rw_pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(existing) = guard.get(server_name)
            && existing.config().endpoint() == connect.endpoint()
            && existing.config().tls == connect.tls
            && existing.config().compress == connect.compress
        {
            return existing.clone();
        }
        let pool = ImapRwPool::new(
            connect.clone(),
            auth,
            max_conns,
            idle_timeout,
        );
        guard.insert(server_name.to_owned(), pool.clone());
        pool
    }

    /// Evict cached idle connections and drop the pool entry for
    /// `server_name`.
    pub fn evict_server(&self, server_name: &str) {
        let mut guard = match self.pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(pool) = guard.remove(server_name) {
            pool.evict_all_idle();
        }
        let mut iguard = match self.imap_pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(pool) = iguard.remove(server_name) {
            pool.evict_all_idle();
        }
        let mut rwguard = match self.imap_rw_pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(pool) = rwguard.remove(server_name) {
            pool.evict_all_idle();
        }
    }

    /// Return the number of active plus idle pooled connections for
    /// `server_name`.
    #[must_use]
    pub fn active_conns(&self, server_name: &str) -> usize {
        let guard = match self.pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let nntp = guard
            .get(server_name)
            .map_or(0, |p| p.in_use_count() + p.idle_count());
        let iguard = match self.imap_pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let imap = iguard
            .get(server_name)
            .map_or(0, |p| p.in_use_count() + p.idle_count());
        let rwguard = match self.imap_rw_pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let imap_rw = rwguard
            .get(server_name)
            .map_or(0, |p| p.in_use_count() + p.idle_count());
        nntp + imap + imap_rw
    }

    /// Evict all cached idle connections across every server pool.
    pub fn evict_all_idle(&self) {
        let guard = match self.pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        for pool in guard.values() {
            pool.evict_all_idle();
        }
        let iguard = match self.imap_pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        for pool in iguard.values() {
            pool.evict_all_idle();
        }
        let rwguard = match self.imap_rw_pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        for pool in rwguard.values() {
            pool.evict_all_idle();
        }
    }
}

/// Atomically serialize and write a validated [`NnusConfig`] to
/// `path` with `0600` permissions using a sibling temporary file.
///
/// # Errors
///
/// Returns [`SyncError`] on config validation failure or I/O error.
pub fn write_config_atomic(
    path: &Path,
    config: &NnusConfig,
) -> Result<(), SyncError> {
    if path.as_os_str().is_empty() {
        return Err(SyncError::InvalidArg(
            "config path must not be empty".to_owned(),
        ));
    }
    let rendered = config.to_toml_string()?;
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.as_os_str().is_empty() {
        fs::create_dir_all(parent)?;
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let tmp_name =
        format!(".nnus-config-{}-{stamp}.tmp", std::process::id());
    let tmp_path = parent.join(tmp_name);

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }

    let write_res = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp_path)?;
        f.write_all(rendered.as_bytes())?;
        f.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(SyncError::Io(err));
    }
    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(SyncError::Io(err));
    }
    Ok(())
}

/// Unified read-only NNTP session backed by either a pooled socket or
/// a one-shot direct connection.
pub(crate) enum SessionHandle {
    Direct(NntpConn),
    Pooled(PooledConn),
}

impl SessionHandle {
    pub(crate) async fn open(
        connect: &NntpConnectConfig,
        auth: Option<&Arc<dyn CredentialSource>>,
        pool: Option<&ServerPool>,
    ) -> Result<Self, SyncError> {
        if let Some(p) = pool {
            Ok(Self::Pooled(p.acquire().await?))
        } else {
            let conn = NntpConn::connect_readonly_configured(
                connect.clone(),
                auth.cloned(),
            )
            .await?;
            Ok(Self::Direct(conn))
        }
    }

    pub(crate) async fn reopen_fresh(
        self,
        connect: &NntpConnectConfig,
        auth: Option<&Arc<dyn CredentialSource>>,
        pool: Option<&ServerPool>,
    ) -> Result<Self, SyncError> {
        self.discard();
        if let Some(p) = pool {
            Ok(Self::Pooled(p.acquire_fresh().await?))
        } else {
            let conn = NntpConn::connect_readonly_configured(
                connect.clone(),
                auth.cloned(),
            )
            .await?;
            Ok(Self::Direct(conn))
        }
    }

    pub(crate) fn is_reused_pooled(&self) -> bool {
        matches!(self, Self::Pooled(p) if p.was_reused())
    }

    pub(crate) fn conn_mut(
        &mut self,
    ) -> Result<&mut NntpConn, SyncError> {
        match self {
            Self::Direct(c) => Ok(c),
            Self::Pooled(p) => p.conn_mut().ok_or_else(|| {
                SyncError::Nntp(
                    nnus_nntp::NntpError::ConnectionPoisoned,
                )
            }),
        }
    }

    pub(crate) fn discard(self) {
        match self {
            Self::Direct(c) => drop(c),
            Self::Pooled(mut p) => {
                p.discard();
                drop(p);
            }
        }
    }

    pub(crate) async fn finish(self) -> Result<VerbAudit, SyncError> {
        match self {
            Self::Direct(c) => Ok(c.quit().await?),
            Self::Pooled(mut p) => {
                let audit = p.conn_mut().map_or_else(
                    VerbAudit::default,
                    NntpConn::take_audit,
                );
                drop(p);
                Ok(audit)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_config_atomic_and_runtime_reload_roundtrip()
    -> Result<(), String> {
        let dir = std::env::temp_dir()
            .join(format!("nnus-rt-cfg-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let cfg_path = dir.join("config.toml");

        let mut cfg = NnusConfig::default();
        cfg.servers.insert(
            "gmane".to_owned(),
            ServerConfig {
                kind: ServerKind::Nntp,
                host: "news.gmane.io".to_owned(),
                path: None,
                layout: None,
                delete_mode: None,
                body_storage: None,
                port: Some(119),
                tls: Some(nnus_core::TlsMode::Starttls),
                compress: Some(nnus_core::CompressMode::Auto),
                read_only: Some(true),
                allow_insecure_auth: false,
                max_conns: Some(2),
                overview_depth: Some(200),
                idle_timeout_secs: None,
                io_timeout_secs: None,
                active_refresh: None,
                active_ttl_secs: None,
                description_refresh: None,
                description_ttl_secs: None,
                background_auth: None,
                auto_sync_interval_secs: None,
                auto_active_interval_secs: None,
                idle: None,
                idle_mailboxes: None,
                idle_renew_secs: None,
                auth: None,
            },
        );
        write_config_atomic(&cfg_path, &cfg)
            .map_err(|e| e.to_string())?;

        let rt = NntpRuntime::load_from_path(&cfg_path)
            .map_err(|e| e.to_string())?;
        assert_eq!(rt.config().servers.len(), 1);
        assert!(rt.config().server("gmane").is_some());

        cfg.servers.insert(
            "local-inn".to_owned(),
            ServerConfig {
                kind: ServerKind::Nntp,
                host: "127.0.0.1".to_owned(),
                path: None,
                layout: None,
                delete_mode: None,
                body_storage: None,
                port: Some(1119),
                tls: Some(nnus_core::TlsMode::None),
                compress: Some(nnus_core::CompressMode::Off),
                read_only: Some(true),
                allow_insecure_auth: false,
                max_conns: Some(4),
                overview_depth: Some(0),
                idle_timeout_secs: None,
                io_timeout_secs: None,
                active_refresh: None,
                active_ttl_secs: None,
                description_refresh: None,
                description_ttl_secs: None,
                background_auth: None,
                auto_sync_interval_secs: None,
                auto_active_interval_secs: None,
                idle: None,
                idle_mailboxes: None,
                idle_renew_secs: None,
                auth: None,
            },
        );
        write_config_atomic(&cfg_path, &cfg)
            .map_err(|e| e.to_string())?;
        let n = rt
            .reload_from_path(&cfg_path)
            .map_err(|e| e.to_string())?;
        assert_eq!(n, 2);
        assert!(rt.config().server("local-inn").is_some());

        let _ = fs::remove_dir_all(&dir);
        Ok(())
    }
}
