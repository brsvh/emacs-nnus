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

//! Read-only IMAP [`ServerBackend`], server resolution, active
//! mailbox listing, 3-path incremental sync, and `BODY.PEEK[]`
//! body download helpers.

mod bodies;
mod sync;

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use nnus_core::{
    AuthMode, CredentialSource, DEFAULT_IDLE_TIMEOUT_SECS,
    DEFAULT_IMAP_IDLE_RENEW_SECS, DEFAULT_LOCAL_MAX_CONNS,
    GeneralConfig, RedactedServerConfig, ServerConfig, ServerId,
    ServerKind, now_unix_secs,
};
use nnus_imap::{
    DEFAULT_IO_TIMEOUT, ExamineOptions, ImapConnectConfig, ImapPool,
    ImapRwPool, MailboxEntry,
};
use nnus_nntp::VerbAudit as NntpVerbAudit;
use nnus_store::{ActiveGroupEntry, StoreWriter};

use crate::SyncError;
use crate::backend::{
    BackendCapabilities, BackendFuture, BackendMidFetchResult,
    BackendServerRef, ServerBackend,
};
use crate::nntp::{NntpRuntime, ServerTestReport};

pub use bodies::{
    ImapBodyFetchRequest, download_imap_article, fetch_imap_bodies,
};
pub use sync::{
    ImapMailboxSyncReport, ImapServerSyncReport, ImapSyncPath,
    sync_imap_mailbox, sync_imap_server,
};

/// Resolved transport, credential, pool, and `IDLE` configuration
/// for one IMAP server.
#[derive(Clone)]
pub struct ResolvedImapServer {
    /// Logical server name (`server.name`).
    pub server_name: String,
    /// Low-level IMAP connection configuration.
    pub connect: ImapConnectConfig,
    /// Optional pluggable credential provider.
    pub auth: Option<Arc<dyn CredentialSource>>,
    /// Redacted non-sensitive JSON suitable for `server.config`.
    pub redacted_config_json: String,
    /// Maximum concurrent pooled connections.
    pub max_conns: usize,
    /// Idle pool connection eviction timeout.
    pub idle_timeout: Duration,
    /// Initial per-mailbox overview sliding window (`0` = unlimited).
    pub overview_depth: u64,
    /// Whether background RFC 2177 `IDLE` push watching is enabled.
    pub idle: bool,
    /// Mailboxes watched by background `IDLE`.
    pub idle_mailboxes: Vec<String>,
    /// RFC 2177 `IDLE` renewal interval in seconds.
    pub idle_renew_secs: u64,
    /// True when writes to this IMAP server are disabled.
    pub read_only: bool,
}

impl fmt::Debug for ResolvedImapServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedImapServer")
            .field("server_name", &self.server_name)
            .field("connect", &self.connect)
            .field("has_auth", &self.auth.is_some())
            .field("max_conns", &self.max_conns)
            .field("idle", &self.idle)
            .field("idle_mailboxes", &self.idle_mailboxes)
            .finish()
    }
}

impl ResolvedImapServer {
    /// Build a resolved IMAP server descriptor from a validated
    /// `config.toml` [`ServerConfig`].
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::InvalidArg`] if `srv.kind` is not IMAP.
    pub fn from_server_config(
        server_name: &str,
        srv: &ServerConfig,
        general: &GeneralConfig,
        auth: Option<Arc<dyn CredentialSource>>,
    ) -> Result<Self, SyncError> {
        if srv.kind != ServerKind::Imap {
            return Err(SyncError::InvalidArg(format!(
                "server '{server_name}' has kind '{}', not 'imap'",
                srv.kind.as_str()
            )));
        }
        let auth_mode = srv
            .auth
            .as_ref()
            .map_or(AuthMode::Proactive, |a| a.mode());
        let connect = ImapConnectConfig {
            server_name: server_name.to_owned(),
            host: srv.host.clone(),
            port: srv.effective_port(),
            tls: srv.effective_tls(),
            compress: srv.effective_compress(),
            allow_insecure_auth: srv.allow_insecure_auth,
            auth_mode,
            io_timeout: Duration::from_secs(
                srv.effective_io_timeout_secs(general),
            ),
            custom_roots: None,
        };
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
            idle: srv.effective_idle(),
            idle_mailboxes: srv.effective_idle_mailboxes(),
            idle_renew_secs: srv.effective_idle_renew_secs(),
            read_only: srv.effective_read_only(),
        })
    }

    /// Build a resolved IMAP server from redacted SQLite
    /// `server.config` JSON (used when not present in `config.toml`).
    ///
    /// # Errors
    ///
    /// Returns [`SyncError::InvalidArg`] if the JSON lacks a valid
    /// host or port.
    pub fn from_db_config(
        server_name: &str,
        raw_json: &str,
    ) -> Result<Self, SyncError> {
        let red: RedactedServerConfig = serde_json::from_str(
            raw_json,
        )
        .map_err(|e| {
            SyncError::InvalidArg(format!(
                "invalid stored IMAP config for '{server_name}': {e}"
            ))
        })?;
        if red.host.trim().is_empty() || red.port == 0 {
            return Err(SyncError::InvalidArg(format!(
                "stored IMAP server '{server_name}' lacks host/port"
            )));
        }
        let auth_mode =
            red.auth.as_ref().map_or(AuthMode::Proactive, |a| a.mode);
        let connect = ImapConnectConfig {
            server_name: server_name.to_owned(),
            host: red.host,
            port: red.port,
            tls: red.tls,
            compress: red.compress,
            allow_insecure_auth: red.allow_insecure_auth,
            auth_mode,
            io_timeout: Duration::from_secs(
                red.io_timeout_secs
                    .max(DEFAULT_IO_TIMEOUT.as_secs().min(1)),
            ),
            custom_roots: None,
        };
        Ok(Self {
            server_name: server_name.to_owned(),
            connect,
            auth: None,
            redacted_config_json: raw_json.to_owned(),
            max_conns: red
                .max_conns
                .max(DEFAULT_LOCAL_MAX_CONNS.min(1)),
            idle_timeout: Duration::from_secs(
                red.idle_timeout_secs
                    .max(DEFAULT_IDLE_TIMEOUT_SECS.min(1)),
            ),
            overview_depth: red.overview_depth,
            idle: red.idle.unwrap_or(true),
            idle_mailboxes: red
                .idle_mailboxes
                .unwrap_or_else(|| vec!["INBOX".to_owned()]),
            idle_renew_secs: red
                .idle_renew_secs
                .unwrap_or(DEFAULT_IMAP_IDLE_RENEW_SECS),
            read_only: red.read_only,
        })
    }

    /// Acquire or create a bounded [`ImapPool`] via `runtime`.
    #[must_use]
    pub fn pool_in(&self, runtime: &NntpRuntime) -> ImapPool {
        runtime.imap_pool_for(
            &self.server_name,
            &self.connect,
            self.auth.clone(),
            self.max_conns,
            self.idle_timeout,
        )
    }

    /// Acquire or create a bounded writable [`ImapRwPool`] via
    /// `runtime`.
    #[must_use]
    pub fn rw_pool_in(&self, runtime: &NntpRuntime) -> ImapRwPool {
        runtime.imap_rw_pool_for(
            &self.server_name,
            &self.connect,
            self.auth.clone(),
            self.max_conns,
            self.idle_timeout,
        )
    }
}

/// Resolve an IMAP server from `runtime`'s `config.toml` or fallback
/// SQLite `server.config` JSON.
///
/// # Errors
///
/// Returns [`SyncError::InvalidArg`] when the server is unknown or
/// not configured with `kind = "imap"`.
pub fn resolve_imap_server(
    runtime: &NntpRuntime,
    server_name: &str,
    fallback_db_config: Option<&str>,
) -> Result<ResolvedImapServer, SyncError> {
    let cfg = runtime.config();
    if let Some(srv) = cfg.server(server_name) {
        let auth: Option<Arc<dyn CredentialSource>> =
            srv.auth.as_ref().map(|_| {
                runtime.credentials() as Arc<dyn CredentialSource>
            });
        return ResolvedImapServer::from_server_config(
            server_name,
            srv,
            &cfg.general,
            auth,
        );
    }
    if let Some(raw) = fallback_db_config {
        return ResolvedImapServer::from_db_config(server_name, raw);
    }
    Err(SyncError::InvalidArg(format!(
        "unknown IMAP server '{server_name}'"
    )))
}

/// Probe connectivity, TLS/`STARTTLS`, authentication, compression,
/// and IMAP extensions in strictly read-only mode.
///
/// # Cancellation
///
/// Cancel-safe: dropping the future closes any temporary socket or
/// poisons and discards a checked-out pooled socket.
///
/// # Errors
///
/// Returns [`SyncError`] on connect, TLS, auth, or protocol failure.
pub async fn probe_imap_server(
    resolved: &ResolvedImapServer,
    pool: Option<&ImapPool>,
) -> Result<ServerTestReport, SyncError> {
    let started = Instant::now();
    let (probe, audit_verbs, strictly_ro) = if let Some(p) = pool {
        p.with_retry(|conn| {
            Box::pin(async move {
                conn.noop().await?;
                Ok((
                    conn.probe_report(),
                    conn.audit().verbs().to_vec(),
                    conn.audit().is_strictly_readonly(),
                ))
            })
        })
        .await?
    } else {
        let conn = nnus_imap::ImapConn::connect_readonly_configured(
            resolved.connect.clone(),
            resolved.auth.clone(),
        )
        .await?;
        let rep = conn.probe_report();
        let verbs = conn.audit().verbs().to_vec();
        let ro = conn.audit().is_strictly_readonly();
        let _ = conn.logout().await;
        (rep, verbs, ro)
    };

    let mut impl_parts = Vec::new();
    if probe.capabilities.imap4rev2 {
        impl_parts.push("IMAP4rev2");
    } else if probe.capabilities.imap4rev1 {
        impl_parts.push("IMAP4rev1");
    }
    if probe.capabilities.qresync {
        impl_parts.push("QRESYNC");
    } else if probe.capabilities.condstore {
        impl_parts.push("CONDSTORE");
    }
    if probe.capabilities.idle {
        impl_parts.push("IDLE");
    }
    if probe.capabilities.gmail_ext {
        impl_parts.push("X-GM-EXT-1");
    }
    let implementation =
        (!impl_parts.is_empty()).then(|| impl_parts.join(" "));

    let mut audit = NntpVerbAudit::default();
    for v in audit_verbs {
        audit.record(&v);
    }

    Ok(ServerTestReport {
        server: resolved.server_name.clone(),
        host: resolved.connect.host.clone(),
        port: resolved.connect.port,
        tls_mode: resolved.connect.tls.as_str().to_owned(),
        tls_version: probe.tls_version,
        authenticated: probe.authenticated,
        compression_active: probe.compress_active,
        implementation,
        has_over: false,
        has_hdr: false,
        has_xref: false,
        has_starttls: probe.capabilities.starttls,
        has_compress_deflate: probe.capabilities.compress_deflate,
        elapsed_secs: started.elapsed().as_secs_f64(),
        strictly_readonly: strictly_ro,
        audit,
    })
}

/// Convert selectable [`MailboxEntry`] rows into SQLite
/// [`ActiveGroupEntry`] and `group_info.params` metadata pairs.
fn mailbox_entries_to_active(
    entries: &[MailboxEntry],
) -> (Vec<ActiveGroupEntry>, Vec<(String, String)>) {
    let mut active = Vec::new();
    let mut params = Vec::new();
    for mb in entries {
        if mb.noselect || mb.name.is_empty() {
            continue;
        }
        let high = mb
            .status
            .as_ref()
            .and_then(|s| {
                s.uidnext
                    .map(|u| i64::from(u.saturating_sub(1)))
                    .or_else(|| s.messages.map(i64::from))
            })
            .unwrap_or(0);
        active.push(ActiveGroupEntry {
            name: mb.name.clone(),
            low: i64::from(high > 0),
            high,
            status: String::new(),
        });
        let mut obj = serde_json::Map::new();
        if let Some(ref su) = mb.special_use {
            obj.insert(
                "special_use".to_owned(),
                serde_json::Value::String(su.clone()),
            );
        }
        if let Some(ref d) = mb.delimiter {
            obj.insert(
                "delimiter".to_owned(),
                serde_json::Value::String(d.clone()),
            );
        }
        if !obj.is_empty() {
            params.push((
                mb.name.clone(),
                serde_json::Value::Object(obj).to_string(),
            ));
        }
    }
    (active, params)
}

/// Discover all selectable IMAP mailboxes via `LIST` (and
/// `LIST-STATUS`), persisting both zombie `group_info` entries and
/// `SPECIAL-USE` / delimiter parameters into SQLite.
///
/// # Cancellation
///
/// Cancel-safe during the IMAP `LIST` fetch (discarding any poisoned
/// socket); once the SQLite upsert begins, it completes atomically.
///
/// # Errors
///
/// Returns [`SyncError`] on network, protocol, or SQLite failure.
pub async fn sync_imap_active_list(
    writer: &StoreWriter,
    server_id: ServerId,
    resolved: &ResolvedImapServer,
    pool: Option<&ImapPool>,
) -> Result<usize, SyncError> {
    let mailboxes = if let Some(p) = pool {
        p.with_retry(|conn| {
            Box::pin(async move { conn.list_mailboxes().await })
        })
        .await?
    } else {
        let mut conn =
            nnus_imap::ImapConn::connect_readonly_configured(
                resolved.connect.clone(),
                resolved.auth.clone(),
            )
            .await?;
        let res = conn.list_mailboxes().await?;
        let _ = conn.logout().await;
        res
    };

    let (active, params) = mailbox_entries_to_active(&mailboxes);
    let count = active.len();
    let now = now_unix_secs();
    let w = writer.clone();
    tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
        w.upsert_active_groups(server_id, active, now)?;
        if !params.is_empty() {
            let _ =
                w.update_imap_mailbox_params(server_id, params)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;
    Ok(count)
}

/// Read-only IMAP implementation of [`ServerBackend`] backed by the
/// shared [`NntpRuntime`] configuration and credential cache.
#[derive(Debug, Clone)]
pub struct ImapBackend {
    runtime: Arc<NntpRuntime>,
}

impl ImapBackend {
    /// Construct an [`ImapBackend`] sharing `runtime`'s config,
    /// credential cache, and connection pools.
    #[must_use]
    pub fn new(runtime: Arc<NntpRuntime>) -> Self {
        Self { runtime }
    }

    fn resolve(
        &self,
        server: BackendServerRef<'_>,
    ) -> Result<ResolvedImapServer, SyncError> {
        resolve_imap_server(
            &self.runtime,
            server.server_name,
            server.stored_config_json,
        )
    }
}

impl ServerBackend for ImapBackend {
    fn kind(&self) -> ServerKind {
        ServerKind::Imap
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            active_list: true,
            descriptions: false,
            refer_by_mid: true,
        }
    }

    fn probe_server<'a>(
        &'a self,
        server: BackendServerRef<'a>,
    ) -> BackendFuture<'a, ServerTestReport> {
        Box::pin(async move {
            let resolved = self.resolve(server)?;
            let pool = resolved.pool_in(&self.runtime);
            probe_imap_server(&resolved, Some(&pool)).await
        })
    }

    fn fetch_active_entries<'a>(
        &'a self,
        server: BackendServerRef<'a>,
    ) -> BackendFuture<'a, Vec<ActiveGroupEntry>> {
        Box::pin(async move {
            let resolved = self.resolve(server)?;
            let pool = resolved.pool_in(&self.runtime);
            let mailboxes = pool
                .with_retry(|conn| {
                    Box::pin(
                        async move { conn.list_mailboxes().await },
                    )
                })
                .await?;
            let (active, _params) =
                mailbox_entries_to_active(&mailboxes);
            Ok(active)
        })
    }

    fn fetch_descriptions<'a>(
        &'a self,
        _server: BackendServerRef<'a>,
        _wildmat: Option<&'a str>,
    ) -> BackendFuture<'a, Vec<(String, String)>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn fetch_mids<'a>(
        &'a self,
        server: BackendServerRef<'a>,
        mids: &'a [String],
    ) -> BackendFuture<'a, BackendMidFetchResult> {
        Box::pin(async move {
            if mids.is_empty() {
                return Ok(BackendMidFetchResult {
                    results: Vec::new(),
                });
            }
            let resolved = self.resolve(server)?;
            let pool = resolved.pool_in(&self.runtime);
            let want: Vec<String> = mids.to_vec();
            let results = pool
                .with_retry(move |conn| {
                    let want_mids = want.clone();
                    Box::pin(async move {
                        let mboxes = conn.list_mailboxes().await?;
                        let search_mb = mboxes
                            .iter()
                            .find(|m| {
                                !m.noselect
                                    && m.special_use
                                        .as_deref()
                                        .is_some_and(|s| {
                                            s.eq_ignore_ascii_case(
                                                "\\All",
                                            )
                                        })
                            })
                            .map(|m| m.name.clone())
                            .unwrap_or_else(|| "INBOX".to_owned());
                        let _ = conn
                            .examine(
                                &search_mb,
                                &ExamineOptions::default(),
                            )
                            .await?;
                        let mut out =
                            Vec::with_capacity(want_mids.len());
                        for mid in want_mids {
                            let bracketed = if mid.starts_with('<') {
                                mid.clone()
                            } else {
                                format!("<{mid}>")
                            };
                            let uids = conn
                                .uid_search_message_id(&bracketed)
                                .await?;
                            if let Some(&uid) = uids.first() {
                                let bodies = conn
                                    .uid_fetch_bodies(&[uid])
                                    .await?;
                                let raw = bodies
                                    .into_iter()
                                    .next()
                                    .map(|b| b.raw);
                                out.push((mid, raw));
                            } else {
                                out.push((mid, None));
                            }
                        }
                        Ok(out)
                    })
                })
                .await?;
            Ok(BackendMidFetchResult { results })
        })
    }
}
