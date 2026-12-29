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

//! Protocol-agnostic upstream backend abstraction ([`ServerBackend`])
//! and multi-protocol registry ([`BackendHub`]).
//!
//! `nnusd` and higher-level orchestrators dispatch server-scoped
//! operations through [`BackendHub`] keyed by [`ServerKind`], keeping
//! protocol-specific transports (NNTP today, RSS/Atom/JSON Feed and
//! IMAP in future stages) cleanly isolated behind one boundary.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use nnus_core::ServerKind;
use nnus_store::ActiveGroupEntry;

use crate::SyncError;
use crate::feed::FeedBackend;
use crate::imap::ImapBackend;
use crate::maildir::MaildirBackend;
use crate::nntp::{
    NntpRuntime, ResolvedNntpServer, ServerTestReport,
    fetch_nntp_active_entries, fetch_nntp_mids_pipelined,
    probe_nntp_server,
};

/// Boxed `Send` future alias used by object-safe [`ServerBackend`]
/// methods.
pub type BackendFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, SyncError>> + Send + 'a>>;

/// Static capability flags advertised by a [`ServerBackend`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendCapabilities {
    /// Whether the backend supports enumerating upstream groups via
    /// active lists (e.g. NNTP `LIST ACTIVE`, IMAP `LIST`).
    pub active_list: bool,
    /// Whether the backend supports fetching group descriptions.
    pub descriptions: bool,
    /// Whether the backend supports fetching articles by `Message-ID`
    /// referral (`^`, `A ^`, `A R`, `A T`, `M-^`).
    pub refer_by_mid: bool,
}

/// Protocol-agnostic server descriptor passed to [`ServerBackend`]
/// operations.
#[derive(Debug, Clone)]
pub struct BackendServerRef<'a> {
    /// Configured server name.
    pub server_name: &'a str,
    /// Optional redacted JSON config from SQLite `server.config`.
    pub stored_config_json: Option<&'a str>,
}

/// Result of fetching articles by `Message-ID` from an upstream
/// backend.
#[derive(Debug)]
pub struct BackendMidFetchResult {
    /// Per-`Message-ID` raw RFC 5322 bodies (`None` if absent).
    pub results: Vec<(String, Option<Vec<u8>>)>,
}

/// Object-safe protocol backend interface registered in
/// [`BackendHub`].
pub trait ServerBackend: Send + Sync + fmt::Debug {
    /// Upstream protocol kind handled by this backend.
    fn kind(&self) -> ServerKind;

    /// Static capabilities supported by this backend.
    fn capabilities(&self) -> BackendCapabilities;

    /// Probe server reachability, TLS/auth negotiation, and live
    /// capabilities.
    fn probe_server<'a>(
        &'a self,
        server: BackendServerRef<'a>,
    ) -> BackendFuture<'a, ServerTestReport>;

    /// Fetch upstream active group entries for server browsing/sync.
    fn fetch_active_entries<'a>(
        &'a self,
        server: BackendServerRef<'a>,
    ) -> BackendFuture<'a, Vec<ActiveGroupEntry>>;

    /// Fetch `(group_name, description)` pairs for `wildmat` (or all
    /// groups when `None`).
    fn fetch_descriptions<'a>(
        &'a self,
        server: BackendServerRef<'a>,
        wildmat: Option<&'a str>,
    ) -> BackendFuture<'a, Vec<(String, String)>>;

    /// Fetch one or more articles by `Message-ID` for referral.
    fn fetch_mids<'a>(
        &'a self,
        server: BackendServerRef<'a>,
        mids: &'a [String],
    ) -> BackendFuture<'a, BackendMidFetchResult>;
}

/// Read-only NNTP implementation of [`ServerBackend`] backed by
/// [`NntpRuntime`].
#[derive(Debug, Clone)]
pub struct NntpBackend {
    runtime: Arc<NntpRuntime>,
}

impl NntpBackend {
    /// Wrap an existing [`NntpRuntime`] as a [`ServerBackend`].
    #[must_use]
    pub fn new(runtime: Arc<NntpRuntime>) -> Self {
        Self { runtime }
    }

    /// Resolve NNTP transport parameters from `server`.
    fn resolve(
        &self,
        server: BackendServerRef<'_>,
    ) -> Result<ResolvedNntpServer, SyncError> {
        self.runtime.resolve_nntp_server(
            server.server_name,
            server.stored_config_json,
        )
    }
}

impl ServerBackend for NntpBackend {
    fn kind(&self) -> ServerKind {
        ServerKind::Nntp
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            active_list: true,
            descriptions: true,
            refer_by_mid: true,
        }
    }

    fn probe_server<'a>(
        &'a self,
        server: BackendServerRef<'a>,
    ) -> BackendFuture<'a, ServerTestReport> {
        Box::pin(async move {
            let resolved = self.resolve(server)?;
            let pool = self.runtime.pool_for(&resolved);
            probe_nntp_server(&resolved, Some(&pool)).await
        })
    }

    fn fetch_active_entries<'a>(
        &'a self,
        server: BackendServerRef<'a>,
    ) -> BackendFuture<'a, Vec<ActiveGroupEntry>> {
        Box::pin(async move {
            let resolved = self.resolve(server)?;
            let pool = self.runtime.pool_for(&resolved);
            fetch_nntp_active_entries(&resolved, Some(&pool)).await
        })
    }

    fn fetch_descriptions<'a>(
        &'a self,
        server: BackendServerRef<'a>,
        wildmat: Option<&'a str>,
    ) -> BackendFuture<'a, Vec<(String, String)>> {
        Box::pin(async move {
            let resolved = self.resolve(server)?;
            let pool = self.runtime.pool_for(&resolved);
            let pat = wildmat.map(str::to_owned);
            let descs = pool
                .with_retry(move |conn| {
                    let p_ref = pat.clone();
                    Box::pin(async move {
                        conn.list_newsgroups(p_ref.as_deref()).await
                    })
                })
                .await?;
            Ok(descs
                .into_iter()
                .map(|d| (d.name, d.description))
                .collect())
        })
    }

    fn fetch_mids<'a>(
        &'a self,
        server: BackendServerRef<'a>,
        mids: &'a [String],
    ) -> BackendFuture<'a, BackendMidFetchResult> {
        Box::pin(async move {
            let resolved = self.resolve(server)?;
            let (results, _audit) = fetch_nntp_mids_pipelined(
                &self.runtime,
                &resolved,
                mids,
            )
            .await?;
            Ok(BackendMidFetchResult { results })
        })
    }
}

/// Multi-protocol registry mapping [`ServerKind`] to concrete
/// [`ServerBackend`] implementations.
#[derive(Debug, Clone)]
pub struct BackendHub {
    nntp: Arc<NntpRuntime>,
    backends: HashMap<&'static str, Arc<dyn ServerBackend>>,
}

impl BackendHub {
    /// Construct a [`BackendHub`] with the built-in [`NntpBackend`]
    /// and [`MaildirBackend`] registered.
    #[must_use]
    pub fn with_nntp(nntp: Arc<NntpRuntime>) -> Self {
        let mut backends: HashMap<
            &'static str,
            Arc<dyn ServerBackend>,
        > = HashMap::new();
        backends.insert(
            ServerKind::Nntp.as_str(),
            Arc::new(NntpBackend::new(Arc::clone(&nntp))),
        );
        backends.insert(
            ServerKind::Maildir.as_str(),
            Arc::new(MaildirBackend::new(Arc::clone(&nntp))),
        );
        backends.insert(
            ServerKind::Imap.as_str(),
            Arc::new(ImapBackend::new(Arc::clone(&nntp))),
        );
        backends
            .insert(ServerKind::Feed.as_str(), Arc::new(FeedBackend));
        Self { nntp, backends }
    }

    /// Register an additional protocol backend (e.g. RSS or IMAP).
    pub fn register(&mut self, backend: Arc<dyn ServerBackend>) {
        self.backends.insert(backend.kind().as_str(), backend);
    }

    /// Look up a backend by [`ServerKind`].
    #[must_use]
    pub fn get(
        &self,
        kind: ServerKind,
    ) -> Option<&Arc<dyn ServerBackend>> {
        self.backends.get(kind.as_str())
    }

    /// Look up a backend by canonical database `server.kind` string.
    #[must_use]
    pub fn get_by_kind_str(
        &self,
        kind: &str,
    ) -> Option<&Arc<dyn ServerBackend>> {
        self.backends.get(kind)
    }

    /// Access the underlying shared [`NntpRuntime`] for NNTP-specific
    /// pool, policy, and config operations.
    #[must_use]
    pub fn nntp_runtime(&self) -> &Arc<NntpRuntime> {
        &self.nntp
    }
}
