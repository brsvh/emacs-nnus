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

//! NNTP read-only server probing and `LIST ACTIVE` group discovery.

use std::time::Instant;

use nnus_core::now_unix_secs;
use nnus_nntp::{NntpConn, ServerPool, VerbAudit};
use nnus_store::{ActiveGroupEntry, StoreWriter};
use serde::Serialize;

use crate::SyncError;

use super::runtime::ResolvedNntpServer;

/// Summary returned by [`sync_nntp_active_list`].
#[derive(Debug, Clone, Serialize)]
pub struct ActiveListSyncReport {
    /// Server name in `meta.sqlite`.
    pub server: String,
    /// Target NNTP `host:port` endpoint.
    pub endpoint: String,
    /// Total groups discovered and upserted (`level = 8` for new
    /// groups; existing subscribed groups keep their level/pos).
    pub groups_discovered: usize,
    /// Negotiated TLS protocol version, if any.
    pub tls_version: Option<String>,
    /// True if `AUTHINFO` authenticated this session.
    pub authenticated: bool,
    /// True if RFC 8054 `COMPRESS DEFLATE` was activated.
    pub compression_active: bool,
    /// End-to-end wall clock seconds including single-tx DB upsert.
    pub elapsed_secs: f64,
    /// True iff zero write/transfer verbs were emitted.
    pub strictly_readonly: bool,
    /// Transmitted NNTP verb audit.
    pub audit: VerbAudit,
}

/// Summary returned by [`test_nntp_server`] and
/// [`probe_nntp_server`].
#[derive(Debug, Clone, Serialize)]
pub struct ServerTestReport {
    /// Configured logical server name.
    pub server: String,
    /// Target hostname or IP literal.
    pub host: String,
    /// Target TCP port.
    pub port: u16,
    /// Configured TLS mode (`implicit`, `starttls`, `none`).
    pub tls_mode: String,
    /// Negotiated TLS version (`TLSv1.3`, `TLSv1.2`, or `None`).
    pub tls_version: Option<String>,
    /// True if `AUTHINFO` authenticated this session.
    pub authenticated: bool,
    /// True if RFC 8054 `COMPRESS DEFLATE` was activated.
    pub compression_active: bool,
    /// Server `IMPLEMENTATION` banner if advertised.
    pub implementation: Option<String>,
    /// True if server advertises `OVER`.
    pub has_over: bool,
    /// True if server advertises `HDR`.
    pub has_hdr: bool,
    /// True if `OVERVIEW.FMT` includes `Xref`.
    pub has_xref: bool,
    /// True if server advertises `STARTTLS`.
    pub has_starttls: bool,
    /// True if server advertises `COMPRESS DEFLATE`.
    pub has_compress_deflate: bool,
    /// Wall clock seconds for the full read-only handshake test.
    pub elapsed_secs: f64,
    /// True iff zero write/transfer verbs were emitted.
    pub strictly_readonly: bool,
    /// Transmitted NNTP verb audit.
    pub audit: VerbAudit,
}

/// Verify connectivity, TLS/`STARTTLS`, authentication, and
/// `COMPRESS DEFLATE` negotiation against one NNTP server strictly
/// in read-only mode.
///
/// # Cancellation
///
/// Cancel-safe: performs read-only probing and closes the ephemeral
/// connection if dropped before completion.
///
/// # Errors
///
/// Returns [`SyncError`] on connection, TLS, authentication, or
/// protocol failure.
pub async fn test_nntp_server(
    resolved: &ResolvedNntpServer,
) -> Result<ServerTestReport, SyncError> {
    probe_nntp_server(resolved, None).await
}

/// Probe connectivity, TLS/`STARTTLS`, authentication, and
/// `COMPRESS DEFLATE` negotiation against one NNTP server in
/// read-only mode.
///
/// When `pool` is `Some`, acquires through the server pool so an
/// opened connection warms the pool (verifying live responsiveness
/// via `CAPABILITIES` when an idle socket is reused).
///
/// # Cancellation
///
/// Cancel-safe: any pooled connection dropped mid-probe is discarded
/// by [`nnus_nntp::PooledConn`]'s dirty guard rather than returned
/// to `pool`.
///
/// # Errors
///
/// Returns [`SyncError`] on connection, TLS, authentication, or
/// protocol failure.
pub async fn probe_nntp_server(
    resolved: &ResolvedNntpServer,
    pool: Option<&ServerPool>,
) -> Result<ServerTestReport, SyncError> {
    let started = Instant::now();
    let (caps, audit) = if let Some(p) = pool {
        let mut pooled = p.acquire().await?;
        let reused = pooled.was_reused();
        if reused {
            let probe = match pooled.conn_mut() {
                Some(c) => c.refresh_capabilities().await,
                None => Err(nnus_nntp::NntpError::ConnectionPoisoned),
            };
            match probe {
                Ok(caps) => {
                    let audit = pooled.conn_mut().map_or_else(
                        VerbAudit::default,
                        NntpConn::take_audit,
                    );
                    (caps, audit)
                }
                Err(_) => {
                    pooled.discard();
                    drop(pooled);
                    let mut fresh = p.acquire_fresh().await?;
                    let caps = fresh
                        .conn_mut()
                        .ok_or(
                            nnus_nntp::NntpError::ConnectionPoisoned,
                        )?
                        .capabilities()
                        .clone();
                    let audit = fresh.conn_mut().map_or_else(
                        VerbAudit::default,
                        NntpConn::take_audit,
                    );
                    (caps, audit)
                }
            }
        } else {
            let caps = pooled
                .conn_mut()
                .ok_or(nnus_nntp::NntpError::ConnectionPoisoned)?
                .capabilities()
                .clone();
            let audit = pooled.conn_mut().map_or_else(
                VerbAudit::default,
                NntpConn::take_audit,
            );
            (caps, audit)
        }
    } else {
        let conn = NntpConn::connect_readonly_configured(
            resolved.connect.clone(),
            resolved.auth.clone(),
        )
        .await?;
        let caps = conn.capabilities().clone();
        let audit = conn.quit().await?;
        (caps, audit)
    };

    Ok(ServerTestReport {
        server: resolved.server_name.clone(),
        host: resolved.connect.host.clone(),
        port: resolved.connect.port,
        tls_mode: resolved.connect.tls.as_str().to_owned(),
        tls_version: caps.tls_version,
        authenticated: caps.authenticated,
        compression_active: caps.compression_active,
        implementation: caps.implementation,
        has_over: caps.has_over,
        has_hdr: caps.has_hdr,
        has_xref: caps.overview_fmt.has_xref(),
        has_starttls: caps.has_starttls,
        has_compress_deflate: caps.has_compress_deflate,
        elapsed_secs: started.elapsed().as_secs_f64(),
        strictly_readonly: audit.is_strictly_readonly(),
        audit,
    })
}

/// Discover remote newsgroups via read-only `LIST ACTIVE` and upsert
/// them into `group_info` in a single `O(N)` transaction (`level = 8`
/// zombie for unknown groups; existing subscribed groups keep their
/// `level` and `pos`).
///
/// Never downloads any article overviews.
///
/// # Cancellation
///
/// Cancel-safe across network I/O: if dropped before the single-
/// transaction `StoreWriter` commit, SQLite remains unchanged and any
/// dirty pooled connection is discarded.
///
/// # Errors
///
/// Returns [`SyncError`] on network, authentication, protocol, or
/// store failure.
pub async fn sync_nntp_active_list(
    writer: &StoreWriter,
    resolved: &ResolvedNntpServer,
    pool: Option<&ServerPool>,
) -> Result<ActiveListSyncReport, SyncError> {
    let started = Instant::now();
    let (active, caps, audit) = if let Some(p) = pool {
        p.with_retry(|conn| {
            Box::pin(async move {
                let list = conn.list_active().await?;
                let caps = conn.capabilities().clone();
                let audit = conn.take_audit();
                Ok((list, caps, audit))
            })
        })
        .await?
    } else {
        let mut conn = NntpConn::connect_readonly_configured(
            resolved.connect.clone(),
            resolved.auth.clone(),
        )
        .await?;
        let list = conn.list_active().await?;
        let caps = conn.capabilities().clone();
        let audit = conn.quit().await?;
        (list, caps, audit)
    };

    let now = now_unix_secs();
    let caps_json = serde_json::to_string(&caps)?;
    let entries: Vec<ActiveGroupEntry> = active
        .into_iter()
        .map(|g| ActiveGroupEntry {
            name: g.name,
            low: i64::try_from(g.low).unwrap_or(i64::MAX),
            high: i64::try_from(g.high).unwrap_or(i64::MAX),
            status: g.status,
        })
        .collect();
    let w = writer.clone();
    let srv_name = resolved.server_name.clone();
    let srv_cfg_json = resolved.redacted_config_json.clone();
    let from_cfg = resolved.from_config_file;

    let groups_discovered = tokio::task::spawn_blocking(
        move || -> Result<usize, SyncError> {
            let sid = if from_cfg {
                w.upsert_server_config(
                    "nntp",
                    &srv_name,
                    &srv_cfg_json,
                )?
            } else {
                w.ensure_server("nntp", &srv_name, &srv_cfg_json)?
            };
            w.update_server_caps(sid, &caps_json)?;
            Ok(w.upsert_active_groups(sid, entries, now)?)
        },
    )
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    Ok(ActiveListSyncReport {
        server: resolved.server_name.clone(),
        endpoint: resolved.endpoint(),
        groups_discovered,
        tls_version: caps.tls_version,
        authenticated: caps.authenticated,
        compression_active: caps.compression_active,
        elapsed_secs: started.elapsed().as_secs_f64(),
        strictly_readonly: audit.is_strictly_readonly(),
        audit,
    })
}

/// Fetch raw read-only `LIST ACTIVE` entries from an NNTP server
/// without modifying `group_info` (used for bogus-group detection).
///
/// # Cancellation
///
/// Cancel-safe: purely read-only network query; dropping mid-fetch
/// discards any dirty pooled socket without mutating SQLite.
///
/// # Errors
///
/// Returns [`SyncError`] on network, authentication, or protocol
/// failure.
pub async fn fetch_nntp_active_entries(
    resolved: &ResolvedNntpServer,
    pool: Option<&ServerPool>,
) -> Result<Vec<ActiveGroupEntry>, SyncError> {
    let active = if let Some(p) = pool {
        p.with_retry(|conn| {
            Box::pin(async move { conn.list_active().await })
        })
        .await?
    } else {
        let mut conn = NntpConn::connect_readonly_configured(
            resolved.connect.clone(),
            resolved.auth.clone(),
        )
        .await?;
        let list = conn.list_active().await?;
        let _ = conn.quit().await?;
        list
    };
    Ok(active
        .into_iter()
        .map(|g| ActiveGroupEntry {
            name: g.name,
            low: i64::try_from(g.low).unwrap_or(i64::MAX),
            high: i64::try_from(g.high).unwrap_or(i64::MAX),
            status: g.status,
        })
        .collect())
}
