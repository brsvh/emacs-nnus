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
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use nnus_core::{
    AuthError, CredentialSource, DEFAULT_IDLE_TIMEOUT_SECS,
    DEFAULT_LOCAL_MAX_CONNS, GeneralConfig, NnusConfig,
    RedactedServerConfig, ServerConfig, ServerKind,
};
use nnus_nntp::{
    DEFAULT_IO_TIMEOUT, NntpConn, NntpConnectConfig, PooledConn,
    ServerPool, VerbAudit,
};
use nnus_store::StoreWriter;

use crate::{CredentialCache, SyncError, load_config_file};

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

/// Shared configuration, single-flight credential cache, and
/// per-server bounded NNTP connection pool registry.
pub struct NntpRuntime {
    config: NnusConfig,
    creds: Arc<CredentialCache>,
    pools: StdMutex<HashMap<String, ServerPool>>,
}

impl fmt::Debug for NntpRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let pool_count =
            self.pools.lock().map(|g| g.len()).unwrap_or(0);
        f.debug_struct("NntpRuntime")
            .field("servers", &self.config.servers.len())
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
            config,
            creds,
            pools: StdMutex::new(HashMap::new()),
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

    /// Return the loaded [`NnusConfig`].
    #[must_use]
    pub const fn config(&self) -> &NnusConfig {
        &self.config
    }

    /// Return the shared [`CredentialCache`].
    #[must_use]
    pub fn credentials(&self) -> Arc<CredentialCache> {
        Arc::clone(&self.creds)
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
        let mut count = 0usize;
        for (name, srv) in &self.config.servers {
            let redacted =
                srv.to_redacted_json(&self.config.general)?;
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
        if let Some(srv) = self.config.server(server_name) {
            let auth: Option<Arc<dyn CredentialSource>> =
                srv.auth.as_ref().map(|_| {
                    Arc::clone(&self.creds)
                        as Arc<dyn CredentialSource>
                });
            return ResolvedNntpServer::from_server_config(
                server_name,
                srv,
                &self.config.general,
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

    /// Evict all cached idle connections across every server pool.
    pub fn evict_all_idle(&self) {
        let guard = match self.pools.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        for pool in guard.values() {
            pool.evict_all_idle();
        }
    }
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
