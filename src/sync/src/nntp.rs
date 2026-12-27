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

//! NNTP high-throughput overview sync, historical backfill, and
//! read-only network benchmark.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use nnus_core::{CredentialSource, Epoch, GroupId, ServerId};
use nnus_nntp::{
    DEFAULT_IO_TIMEOUT, MAX_IN_FLIGHT_DEFAULT, NntpConn,
    NntpConnectConfig, RawOverview, ServerPool, VerbAudit,
};
use nnus_store::{
    ActiveGroupEntry, EpochRemapResult, LEVEL_SUBSCRIBED_MAX,
    OverviewRow, StoreReader, StoreWriter, SyncRange, mid_hash,
};
use nnus_thread::{
    rethread, stitch_overview_batch, verify_thread_invariants,
};
use roaring::RoaringBitmap;
use serde::Serialize;
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::SyncError;
use crate::runtime::{ResolvedNntpServer, SessionHandle};

const DEFAULT_MAX_CONNS: usize = 4;
const DEFAULT_OVER_BATCH: u32 = 1_000;
const DEFAULT_DB_BATCH: usize = 25_000;
const WRITER_CHAN_CAP: usize = 4;
const WORKER_STREAM_SLICE: usize = 5_000;
const BULK_RETHREAD_THRESHOLD: usize = 10_000;

/// Configuration for [`sync_nntp_overviews`].
#[derive(Debug, Clone)]
pub struct SyncConfig {
    /// NNTP server `host:port` endpoint.
    pub endpoint: String,
    /// Server name in `meta.sqlite`.
    pub server_name: String,
    /// Optional single newsgroup name (`None` syncs subscribed
    /// `level <= 5` groups on this server; never pulls zombies).
    pub group: Option<String>,
    /// Maximum concurrent NNTP connections (default 4, capped 1..=8).
    pub max_conns: usize,
    /// Articles per `OVER` / `HDR` range command (default 1,000).
    pub over_batch_size: u32,
    /// Maximum pipelined in-flight commands per connection (<= 64).
    pub max_in_flight: usize,
    /// Overview rows per SQLite write transaction (default 25,000).
    pub db_batch_size: usize,
    /// Optional rich NNTP transport configuration (TLS, compression,
    /// auth mode); falls back to plain `endpoint` when `None`.
    pub connect: Option<NntpConnectConfig>,
    /// Optional pluggable credential source for authenticated
    /// servers.
    pub auth: Option<Arc<dyn CredentialSource>>,
    /// Optional shared per-server connection pool (reuses warm
    /// sockets and enforces per-server concurrency limits).
    pub pool: Option<ServerPool>,
    /// Optional redacted JSON configuration to upsert into SQLite
    /// `server.config` via `ON CONFLICT(name) DO UPDATE`.
    pub server_config_json: Option<String>,
    /// Initial overview sliding window depth (`0` = unlimited).
    pub overview_depth: u64,
}

impl SyncConfig {
    /// Build a [`SyncConfig`] with default plain-TCP pipelining
    /// parameters.
    #[must_use]
    pub fn new(
        endpoint: impl Into<String>,
        server_name: impl Into<String>,
    ) -> Self {
        Self {
            endpoint: endpoint.into(),
            server_name: server_name.into(),
            group: None,
            max_conns: DEFAULT_MAX_CONNS,
            over_batch_size: DEFAULT_OVER_BATCH,
            max_in_flight: MAX_IN_FLIGHT_DEFAULT,
            db_batch_size: DEFAULT_DB_BATCH,
            connect: None,
            auth: None,
            pool: None,
            server_config_json: None,
            overview_depth: 0,
        }
    }

    /// Build a [`SyncConfig`] from a resolved `config.toml` or
    /// database server descriptor.
    #[must_use]
    pub fn from_resolved(
        resolved: &ResolvedNntpServer,
        pool: Option<ServerPool>,
    ) -> Self {
        Self {
            endpoint: resolved.endpoint(),
            server_name: resolved.server_name.clone(),
            group: None,
            max_conns: resolved.max_conns,
            over_batch_size: DEFAULT_OVER_BATCH,
            max_in_flight: MAX_IN_FLIGHT_DEFAULT,
            db_batch_size: DEFAULT_DB_BATCH,
            connect: Some(resolved.connect.clone()),
            auth: resolved.auth.clone(),
            pool,
            server_config_json: Some(
                resolved.redacted_config_json.clone(),
            ),
            overview_depth: resolved.overview_depth,
        }
    }

    fn effective_connect(
        &self,
    ) -> Result<NntpConnectConfig, SyncError> {
        if let Some(ref cfg) = self.connect {
            return Ok(cfg.clone());
        }
        let mut cfg = NntpConnectConfig::plain_endpoint(
            &self.endpoint,
            DEFAULT_IO_TIMEOUT,
        )?;
        cfg.server_name = self.server_name.clone();
        Ok(cfg)
    }
}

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

/// Summary returned by [`test_nntp_server`].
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

/// Summary returned by [`sync_nntp_overviews`].
#[derive(Debug, Clone, Serialize)]
pub struct OverviewSyncReport {
    /// Target NNTP endpoint.
    pub endpoint: String,
    /// Server name in `meta.sqlite`.
    pub server: String,
    /// Number of groups synchronized.
    pub groups_synced: usize,
    /// Total overview rows downloaded from the server.
    pub rows_downloaded: usize,
    /// Newly inserted `article` rows.
    pub messages_inserted: usize,
    /// Newly inserted `group_article` rows.
    pub group_articles_inserted: usize,
    /// Total raw wire payload bytes received.
    pub wire_bytes: u64,
    /// Whether any connection fell back from `OVER` to `HDR`.
    pub used_hdr_fallback: bool,
    /// Whether `OVERVIEW.FMT` advertised `Xref`.
    pub has_xref: bool,
    /// Number of group numbering resets (`epoch += 1`) executed.
    pub epoch_remaps: Vec<EpochRemapResult>,
    /// Pure network worker completion time (seconds).
    pub network_secs: f64,
    /// End-to-end wall time including SQLite + threading (seconds).
    pub total_secs: f64,
    /// Post-sync thread invariant check result.
    pub invariants_ok: bool,
    /// Combined transmitted NNTP verb audit across all connections.
    pub audit: VerbAudit,
}

/// Configuration for [`backfill_nntp_group`].
#[derive(Debug, Clone)]
pub struct BackfillConfig {
    /// NNTP server `host:port` endpoint.
    pub endpoint: String,
    /// Server name in `meta.sqlite`.
    pub server_name: String,
    /// Newsgroup name to backfill.
    pub group: String,
    /// Maximum historical article numbers to pull downward from
    /// `ov_low - 1`.
    pub count: u32,
    /// Re-fetch `xflags.forgotten` headers instead of pulling older
    /// history below `ov_low`.
    pub refetch_forgotten: bool,
    /// Articles per `OVER` range command (default 1,000).
    pub over_batch_size: u32,
    /// Maximum pipelined in-flight commands (<= 64).
    pub max_in_flight: usize,
    /// Optional rich NNTP transport configuration.
    pub connect: Option<NntpConnectConfig>,
    /// Optional pluggable credential source.
    pub auth: Option<Arc<dyn CredentialSource>>,
    /// Optional shared per-server connection pool.
    pub pool: Option<ServerPool>,
}

impl BackfillConfig {
    fn effective_connect(
        &self,
    ) -> Result<NntpConnectConfig, SyncError> {
        if let Some(ref cfg) = self.connect {
            return Ok(cfg.clone());
        }
        let mut cfg = NntpConnectConfig::plain_endpoint(
            &self.endpoint,
            DEFAULT_IO_TIMEOUT,
        )?;
        cfg.server_name = self.server_name.clone();
        Ok(cfg)
    }
}

/// Summary returned by [`backfill_nntp_group`].
#[derive(Debug, Clone, Serialize)]
pub struct BackfillReport {
    /// Target newsgroup name.
    pub group: String,
    /// Overview rows fetched from the server.
    pub rows_fetched: usize,
    /// Forgotten headers restored (when `refetch_forgotten = true`).
    pub restored_forgotten: usize,
    /// Count of article numbers marked `server_gone`
    /// (`< active_low`).
    pub server_gone_marked: u64,
    /// Updated `group_info.ov_low` after backfill.
    pub new_ov_low: Option<i64>,
    /// True if backfill reached or crossed `active_low`.
    pub reached_srv_low: bool,
    /// Transmitted NNTP verb audit.
    pub audit: VerbAudit,
}

/// Summary returned by [`fetch_nntp_descriptions`].
#[derive(Debug, Clone, Serialize)]
pub struct DescribeGroupsReport {
    /// Target NNTP endpoint.
    pub endpoint: String,
    /// Server name in `meta.sqlite`.
    pub server: String,
    /// Total description rows returned by `LIST NEWSGROUPS`.
    pub fetched_rows: usize,
    /// Number of matching `group_info` rows updated in SQLite.
    pub updated: usize,
    /// Wall clock seconds for fetch and persistence.
    pub elapsed_secs: f64,
    /// True iff zero write/transfer verbs were emitted.
    pub strictly_readonly: bool,
    /// Transmitted NNTP verb audit.
    pub audit: VerbAudit,
}

/// Summary returned by [`bench_nntp_overview_readonly`].
#[derive(Debug, Clone, Serialize)]
pub struct NntpBenchReport {
    /// Target NNTP endpoint.
    pub endpoint: String,
    /// Suite label (`"overview"`).
    pub suite: String,
    /// Number of groups scanned.
    pub groups_scanned: usize,
    /// Total overview rows read from the wire.
    pub rows: usize,
    /// Total raw wire payload bytes read.
    pub wire_bytes: u64,
    /// Wall clock seconds for pure network download.
    pub secs: f64,
    /// Effective overview lines per second.
    pub rows_per_sec: f64,
    /// Effective wire throughput in MiB/s.
    pub mib_per_sec: f64,
    /// True iff zero write/transfer verbs were emitted.
    pub strictly_readonly: bool,
    /// Combined verb audit across all connections.
    pub audit: VerbAudit,
}

enum WriterMsg {
    Rows {
        rows: Vec<OverviewRow>,
    },
    MarkRanges {
        group: GroupId,
        kind: SyncRange,
        ranges: Vec<(u32, u32)>,
    },
    Watermarks {
        group: GroupId,
        active_low: Option<i64>,
        active_high: Option<i64>,
        active_count: Option<i64>,
        ov_low: Option<i64>,
        ov_high: Option<i64>,
    },
}

struct WorkerOutcome {
    groups_synced: usize,
    rows_downloaded: usize,
    wire_bytes: u64,
    used_hdr_fallback: bool,
    epoch_remaps: Vec<EpochRemapResult>,
    audit: VerbAudit,
}

struct WriterOutcome {
    messages_inserted: usize,
    group_articles_inserted: usize,
    total_rows: usize,
    used_incremental_stitch: bool,
    missing_sparse: Vec<String>,
}

/// Verify connectivity, TLS/`STARTTLS`, authentication, and
/// `COMPRESS DEFLATE` negotiation against one NNTP server strictly
/// in read-only mode.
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
/// # Errors
///
/// Returns [`SyncError`] on network, authentication, protocol, or
/// store failure.
pub async fn sync_nntp_active_list(
    db_path: &Path,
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

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0);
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
    let db_owned = db_path.to_path_buf();
    let srv_name = resolved.server_name.clone();
    let srv_cfg_json = resolved.redacted_config_json.clone();
    let from_cfg = resolved.from_config_file;

    let groups_discovered = tokio::task::spawn_blocking(
        move || -> Result<usize, SyncError> {
            let writer = StoreWriter::open(&db_owned)?;
            let sid = if from_cfg {
                writer.upsert_server_config(
                    "nntp",
                    &srv_name,
                    &srv_cfg_json,
                )?
            } else {
                writer.ensure_server(
                    "nntp",
                    &srv_name,
                    &srv_cfg_json,
                )?
            };
            writer.update_server_caps(sid, &caps_json)?;
            let count =
                writer.upsert_active_groups(sid, entries, now)?;
            writer.shutdown()?;
            Ok(count)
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

/// Synchronize NNTP overview headers into `db_path` using pipelined
/// `OVER` (with automatic `HDR` fallback, Linux `TCP_QUICKACK`,
/// numbering-reset epoch remap, `overview_depth` sliding window, and
/// thread stitching).
///
/// When `cfg.group` is `None`, only subscribed groups (`level <= 5`)
/// belonging to `cfg.server_name` are synchronized; zombie
/// (`level = 8`) groups discovered by [`sync_nntp_active_list`] are
/// never pulled automatically.
///
/// # Errors
///
/// Returns [`SyncError`] on network, protocol, store, or thread
/// failure.
pub async fn sync_nntp_overviews(
    db_path: &Path,
    cfg: &SyncConfig,
) -> Result<OverviewSyncReport, SyncError> {
    let total_start = Instant::now();
    let db_owned = db_path.to_path_buf();

    let writer = Arc::new(
        tokio::task::spawn_blocking({
            let p = db_owned.clone();
            move || StoreWriter::open(&p)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??,
    );

    let res = sync_nntp_overviews_inner(
        &db_owned,
        cfg,
        Arc::clone(&writer),
        total_start,
    )
    .await;

    let shutdown_res = shutdown_writer(writer).await;
    let mut report = res?;
    shutdown_res?;

    let invariants_ok = tokio::task::spawn_blocking(move || {
        let r = StoreReader::open(&db_owned)?;
        let inv = r.with_conn(|c| {
            verify_thread_invariants(c).map_err(|e| {
                nnus_store::StoreError::InvalidInput(e.to_string())
            })
        })?;
        Ok::<bool, SyncError>(inv.ok)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    report.invariants_ok = invariants_ok;
    report.total_secs = total_start.elapsed().as_secs_f64();
    Ok(report)
}

async fn sync_nntp_overviews_inner(
    db_owned: &Path,
    cfg: &SyncConfig,
    writer: Arc<StoreWriter>,
    total_start: Instant,
) -> Result<OverviewSyncReport, SyncError> {
    let connect_cfg = cfg.effective_connect()?;
    let explicit_cfg = cfg.server_config_json.clone();
    let fallback_cfg = serde_json::json!({
        "endpoint": cfg.endpoint,
    })
    .to_string();
    let acct_id = tokio::task::spawn_blocking({
        let w = Arc::clone(&writer);
        let name = cfg.server_name.clone();
        move || {
            if let Some(redacted) = explicit_cfg {
                w.upsert_server_config("nntp", &name, &redacted)
            } else {
                w.ensure_server("nntp", &name, &fallback_cfg)
            }
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0);

    // Determine target groups BEFORE connecting so omitting `--group`
    // with zero subscribed groups never touches the network or
    // zombie (`level = 8`) groups.
    let (groups, explicit_gid) = if let Some(ref g) = cfg.group {
        let gid = tokio::task::spawn_blocking({
            let w = Arc::clone(&writer);
            let name = g.clone();
            move || w.ensure_group(acct_id, &name, 0)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;
        (vec![g.clone()], Some(gid))
    } else {
        let sub_groups = tokio::task::spawn_blocking({
            let p = db_owned.to_path_buf();
            move || -> Result<Vec<String>, SyncError> {
                let r = StoreReader::open(&p)?;
                let mut list: Vec<_> = r
                    .group_list(LEVEL_SUBSCRIBED_MAX, false)?
                    .into_iter()
                    .filter(|g| g.server_id == acct_id.get())
                    .collect();
                // Largest estimated span first for balanced parallel
                // worker scheduling.
                list.sort_by(|a, b| {
                    let sa = a
                        .active_high
                        .unwrap_or(0)
                        .saturating_sub(a.active_low.unwrap_or(0));
                    let sb = b
                        .active_high
                        .unwrap_or(0)
                        .saturating_sub(b.active_low.unwrap_or(0));
                    sb.cmp(&sa).then_with(|| a.name.cmp(&b.name))
                });
                Ok(list.into_iter().map(|g| g.name).collect())
            }
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;
        (sub_groups, None)
    };

    if groups.is_empty() {
        return Ok(OverviewSyncReport {
            endpoint: cfg.endpoint.clone(),
            server: cfg.server_name.clone(),
            groups_synced: 0,
            rows_downloaded: 0,
            messages_inserted: 0,
            group_articles_inserted: 0,
            wire_bytes: 0,
            used_hdr_fallback: false,
            has_xref: false,
            epoch_remaps: Vec::new(),
            network_secs: 0.0,
            total_secs: total_start.elapsed().as_secs_f64(),
            invariants_ok: true,
            audit: VerbAudit::default(),
        });
    }

    // 1. Control handshake: refresh CAPABILITIES + OVERVIEW.FMT and
    //    fetch O(1) `LIST ACTIVE <group>` status for explicit group.
    let explicit_name = cfg.group.clone();
    let (caps, explicit_status, mut total_audit) =
        if let Some(ref p) = cfg.pool {
            let grp_pat = explicit_name.clone();
            p.with_retry(move |conn| {
                let pat = grp_pat.clone();
                Box::pin(async move {
                    let status = if let Some(ref g) = pat {
                        conn.list_active_wildmat(Some(g))
                            .await
                            .ok()
                            .and_then(|v| {
                                v.into_iter()
                                    .find(|a| a.name == *g)
                                    .map(|a| a.status)
                            })
                    } else {
                        None
                    };
                    let caps = conn.capabilities().clone();
                    let audit = conn.take_audit();
                    Ok((caps, status, audit))
                })
            })
            .await?
        } else {
            let mut ctrl = NntpConn::connect_readonly_configured(
                connect_cfg.clone(),
                cfg.auth.clone(),
            )
            .await?;
            let status = if let Some(ref g) = explicit_name {
                ctrl.list_active_wildmat(Some(g)).await.ok().and_then(
                    |v| {
                        v.into_iter()
                            .find(|a| a.name == *g)
                            .map(|a| a.status)
                    },
                )
            } else {
                None
            };
            let caps = ctrl.capabilities().clone();
            let audit = ctrl.quit().await?;
            (caps, status, audit)
        };

    let caps_json = serde_json::to_string(&caps)?;
    let has_xref = caps.overview_fmt.has_xref();
    tokio::task::spawn_blocking({
        let w = Arc::clone(&writer);
        move || -> Result<(), SyncError> {
            w.update_server_caps(acct_id, &caps_json)?;
            if let (Some(gid), Some(st)) =
                (explicit_gid, explicit_status)
            {
                w.update_group_active_status(gid, &st, now)?;
            }
            Ok(())
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    // Estimate whether this sync is small (incremental stitch) or
    // bulk (pre-insert sparse + one fast memory rethread).  Only
    // start in bulk mode for fresh multi-group databases; existing
    // databases stay incremental unless > BULK_RETHREAD_THRESHOLD
    // rows arrive.
    let existing_msgs = tokio::task::spawn_blocking({
        let p = db_owned.to_path_buf();
        move || -> Result<i64, SyncError> {
            let r = StoreReader::open(&p)?;
            let cnt: i64 = r.with_conn(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM article",
                    [],
                    |row| row.get(0),
                )?)
            })?;
            Ok(cnt)
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;
    let bulk_mode =
        cfg.group.is_none() && groups.len() > 1 && existing_msgs == 0;

    let (tx, mut rx) = mpsc::channel::<WriterMsg>(WRITER_CHAN_CAP);
    let writer_handle = tokio::spawn({
        let w = Arc::clone(&writer);
        let db_batch = cfg.db_batch_size.max(100);
        async move {
            let mut out = WriterOutcome {
                messages_inserted: 0,
                group_articles_inserted: 0,
                total_rows: 0,
                used_incremental_stitch: !bulk_mode,
                missing_sparse: Vec::new(),
            };
            let mut seen_real_h: HashSet<i64> = HashSet::new();
            let mut missing_ph: HashMap<i64, String> = HashMap::new();
            let mut pending: Vec<OverviewRow> =
                Vec::with_capacity(db_batch);
            let mut pending_marks: HashMap<
                (GroupId, SyncRange),
                Vec<(u32, u32)>,
            > = HashMap::new();
            let mut pending_watermarks: PendingWatermarkMap =
                HashMap::new();

            while let Some(msg) = rx.recv().await {
                match msg {
                    WriterMsg::Rows { rows } => {
                        for r in rows {
                            out.total_rows += 1;
                            if bulk_mode
                                || out.total_rows
                                    > BULK_RETHREAD_THRESHOLD
                            {
                                out.used_incremental_stitch = false;
                            }
                            seen_real_h.insert(r.mid_h);
                            missing_ph.remove(&r.mid_h);
                            for rm in &r.ref_mids {
                                let rh = mid_hash(rm);
                                if !seen_real_h.contains(&rh) {
                                    missing_ph
                                        .entry(rh)
                                        .or_insert_with(|| {
                                            rm.clone()
                                        });
                                }
                            }
                            pending.push(r);
                            if pending.len() >= db_batch {
                                let batch = std::mem::replace(
                                    &mut pending,
                                    Vec::with_capacity(db_batch),
                                );
                                flush_rows_batch(
                                    &w,
                                    acct_id,
                                    batch,
                                    out.used_incremental_stitch,
                                    &mut out,
                                )
                                .await?;
                                flush_marks_and_watermarks(
                                    &w,
                                    &mut pending_marks,
                                    &mut pending_watermarks,
                                )
                                .await?;
                            }
                        }
                    }
                    WriterMsg::MarkRanges {
                        group,
                        kind,
                        ranges,
                    } => {
                        pending_marks
                            .entry((group, kind))
                            .or_default()
                            .extend(ranges);
                    }
                    WriterMsg::Watermarks {
                        group,
                        active_low,
                        active_high,
                        active_count,
                        ov_low,
                        ov_high,
                    } => {
                        pending_watermarks.insert(
                            group,
                            (
                                active_low,
                                active_high,
                                active_count,
                                ov_low,
                                ov_high,
                            ),
                        );
                    }
                }
            }

            if !pending.is_empty() {
                flush_rows_batch(
                    &w,
                    acct_id,
                    pending,
                    out.used_incremental_stitch,
                    &mut out,
                )
                .await?;
            }
            flush_marks_and_watermarks(
                &w,
                &mut pending_marks,
                &mut pending_watermarks,
            )
            .await?;
            if !out.used_incremental_stitch {
                out.missing_sparse =
                    missing_ph.into_values().collect();
            }
            Ok::<WriterOutcome, SyncError>(out)
        }
    });

    // 2. Spawn concurrent NNTP worker pool.
    let net_start = Instant::now();
    let group_count = groups.len();
    let queue = Arc::new(Mutex::new(VecDeque::from(groups)));
    let cancel = Arc::new(AtomicBool::new(false));
    let pool_cap = cfg
        .pool
        .as_ref()
        .map_or(cfg.max_conns, ServerPool::max_conns);
    let n_workers = cfg
        .max_conns
        .min(pool_cap)
        .clamp(1, 8)
        .min(group_count.max(1));
    let over_batch = cfg.over_batch_size.clamp(100, 2_000);
    let max_in_flight =
        cfg.max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);
    let stream_slice =
        cfg.db_batch_size.clamp(100, WORKER_STREAM_SLICE);

    let mut workers = JoinSet::new();
    for _ in 0..n_workers {
        let q = Arc::clone(&queue);
        let c = Arc::clone(&cancel);
        let w = Arc::clone(&writer);
        let tx_c = tx.clone();
        let conn_cfg = connect_cfg.clone();
        let auth_c = cfg.auth.clone();
        let pool_c = cfg.pool.clone();
        let ov_depth = cfg.overview_depth;
        let db_p = db_owned.to_path_buf();
        workers.spawn(async move {
            run_sync_worker(
                conn_cfg,
                auth_c,
                pool_c,
                ov_depth,
                db_p,
                acct_id,
                q,
                c,
                w,
                tx_c,
                over_batch,
                max_in_flight,
                stream_slice,
            )
            .await
        });
    }
    drop(tx);

    let mut groups_synced = 0usize;
    let mut rows_downloaded = 0usize;
    let mut wire_bytes = 0u64;
    let mut used_hdr_fallback = false;
    let mut epoch_remaps = Vec::new();
    let mut worker_err: Option<SyncError> = None;

    // Drain every worker cooperatively (never `abort_all()` while
    // workers may hold in-flight `spawn_blocking` `Arc<StoreWriter>`
    // handles) so `shutdown_writer` always owns the sole `Arc`.
    while let Some(joined) = workers.join_next().await {
        match joined {
            Ok(Ok(res)) => {
                groups_synced += res.groups_synced;
                rows_downloaded += res.rows_downloaded;
                wire_bytes += res.wire_bytes;
                used_hdr_fallback |= res.used_hdr_fallback;
                epoch_remaps.extend(res.epoch_remaps);
                total_audit.merge(&res.audit);
            }
            Ok(Err(err)) => {
                cancel.store(true, Ordering::Relaxed);
                if worker_err.is_none() {
                    worker_err = Some(err);
                }
            }
            Err(err) => {
                cancel.store(true, Ordering::Relaxed);
                if worker_err.is_none() && !err.is_cancelled() {
                    worker_err =
                        Some(SyncError::Task(err.to_string()));
                }
            }
        }
    }
    let network_secs = net_start.elapsed().as_secs_f64();

    // Check consumer result BEFORE worker errors so a real DB/store
    // failure is never masked by a producer `channel closed` error.
    let writer_out = writer_handle
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

    // 3. Finalize bulk threading whenever unstitched rows were
    //    committed, EVEN if a worker failed partway through, so
    //    already-committed groups never stay permanently unthreaded
    //    after a retry skips their `OvSynced` ranges.
    if !writer_out.used_incremental_stitch
        && writer_out.total_rows > 0
    {
        let missing = writer_out.missing_sparse;
        let single_group = cfg.group.clone();
        let srv_name = (!cfg.server_name.is_empty())
            .then(|| cfg.server_name.clone());
        let db_p = db_owned.to_path_buf();
        tokio::task::spawn_blocking({
            let w = Arc::clone(&writer);
            move || -> Result<(), SyncError> {
                if !missing.is_empty() {
                    w.ensure_sparse(missing)?;
                }
                let gid = if let Some(ref fname) = single_group {
                    let r = StoreReader::open(&db_p)?;
                    r.resolve_group_on_server(
                        fname,
                        srv_name.as_deref(),
                    )?
                } else {
                    None
                };
                let _ = rethread(&w, gid)?;
                Ok(())
            }
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;
    }

    if let Some(err) = worker_err {
        return Err(err);
    }

    Ok(OverviewSyncReport {
        endpoint: cfg.endpoint.clone(),
        server: cfg.server_name.clone(),
        groups_synced,
        rows_downloaded,
        messages_inserted: writer_out.messages_inserted,
        group_articles_inserted: writer_out.group_articles_inserted,
        wire_bytes,
        used_hdr_fallback,
        has_xref,
        epoch_remaps,
        network_secs,
        total_secs: total_start.elapsed().as_secs_f64(),
        invariants_ok: true,
        audit: total_audit,
    })
}

async fn flush_rows_batch(
    writer: &Arc<StoreWriter>,
    server: ServerId,
    rows: Vec<OverviewRow>,
    incremental_stitch: bool,
    out: &mut WriterOutcome,
) -> Result<(), SyncError> {
    let w = Arc::clone(writer);
    let (msgs, mems) = tokio::task::spawn_blocking(move || {
        if incremental_stitch {
            let imp = w.import_overviews(server, rows.clone())?;
            let _ = stitch_overview_batch(&w, server, &rows)?;
            Ok::<(usize, usize), SyncError>((
                imp.messages_inserted,
                imp.group_articles_inserted,
            ))
        } else {
            let imp = w.import_overviews(server, rows)?;
            Ok((imp.messages_inserted, imp.group_articles_inserted))
        }
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;
    out.messages_inserted += msgs;
    out.group_articles_inserted += mems;
    Ok(())
}

type PendingWatermarkMap = HashMap<
    GroupId,
    (
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
    ),
>;

async fn flush_marks_and_watermarks(
    writer: &Arc<StoreWriter>,
    pending_marks: &mut HashMap<
        (GroupId, SyncRange),
        Vec<(u32, u32)>,
    >,
    pending_watermarks: &mut PendingWatermarkMap,
) -> Result<(), SyncError> {
    if pending_marks.is_empty() && pending_watermarks.is_empty() {
        return Ok(());
    }
    let marks = std::mem::take(pending_marks);
    let wms = std::mem::take(pending_watermarks);
    let w = Arc::clone(writer);
    tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
        for ((group, kind), ranges) in marks {
            w.mark_group_ranges(group, kind, ranges)?;
        }
        for (group, (sl, sh, sc, ol, oh)) in wms {
            w.update_group_watermarks(group, sl, sh, sc, ol, oh)?;
        }
        Ok(())
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal NNTP overview worker task context"
)]
async fn run_sync_worker(
    connect_cfg: NntpConnectConfig,
    auth: Option<Arc<dyn CredentialSource>>,
    pool: Option<ServerPool>,
    overview_depth: u64,
    db_path: PathBuf,
    server: ServerId,
    queue: Arc<Mutex<VecDeque<String>>>,
    cancel: Arc<AtomicBool>,
    writer: Arc<StoreWriter>,
    tx: mpsc::Sender<WriterMsg>,
    over_batch: u32,
    max_in_flight: usize,
    db_batch: usize,
) -> Result<WorkerOutcome, SyncError> {
    let mut outcome = WorkerOutcome {
        groups_synced: 0,
        rows_downloaded: 0,
        wire_bytes: 0,
        used_hdr_fallback: false,
        epoch_remaps: Vec::new(),
        audit: VerbAudit::default(),
    };

    if cancel.load(Ordering::Relaxed) {
        return Ok(outcome);
    }
    let first_group = pop_next_group(&queue);
    let Some(mut cur_group) = first_group else {
        return Ok(outcome);
    };

    let mut sess = SessionHandle::open(
        &connect_cfg,
        auth.as_ref(),
        pool.as_ref(),
    )
    .await?;

    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let gi = match sess.conn_mut()?.select_group(&cur_group).await
        {
            Ok(info) => info,
            Err(err)
                if sess.is_reused_pooled()
                    && ServerPool::is_retryable_error(&err) =>
            {
                sess = sess
                    .reopen_fresh(
                        &connect_cfg,
                        auth.as_ref(),
                        pool.as_ref(),
                    )
                    .await?;
                sess.conn_mut()?.select_group(&cur_group).await?
            }
            Err(err) => return Err(err.into()),
        };

        // Ensure group exists and read its current sync state.
        let (gid, mut state) = tokio::task::spawn_blocking({
            let w = Arc::clone(&writer);
            let p = db_path.clone();
            let gname = cur_group.clone();
            move || -> Result<_, SyncError> {
                let gid = w.ensure_group(server, &gname, 0)?;
                let r = StoreReader::open(&p)?;
                let st = r.group_sync_state(gid)?;
                Ok((gid, st))
            }
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

        // Step 2: NNTP numbering reset (high < ov_high).
        if state.ov_high > 0 && gi.high < state.ov_high as u64 {
            let new_epoch = Epoch::new(state.epoch + 1);
            let remap_ranges = if gi.high > 0 && gi.high >= gi.low {
                chunk_range(
                    gi.low.max(1) as u32,
                    gi.high as u32,
                    over_batch,
                )
            } else {
                Vec::new()
            };
            let (pairs, nb) = sess
                .conn_mut()?
                .hdr_field_pipelined(
                    "Message-ID",
                    &remap_ranges,
                    max_in_flight,
                )
                .await?;
            outcome.wire_bytes += nb;

            let remap = tokio::task::spawn_blocking({
                let w = Arc::clone(&writer);
                move || w.remap_group_epoch(gid, new_epoch, pairs)
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))??;
            outcome.epoch_remaps.push(remap);

            // Refresh state after epoch rotation (including
            // clearing stale `active_low` so Step 3 never marks
            // old-epoch numbers as ServerGone in the new epoch).
            state.epoch = new_epoch.get();
            state.active_low = None;
            state.ov_low = None;
            state.ov_high = 0;
            state.ov_synced = RoaringBitmap::new();
            state.server_gone = RoaringBitmap::new();
        }

        // Step 3: Rising active_low -> marks[ServerGone].
        if let Some(prev_low) = state.active_low
            && gi.low > prev_low as u64
            && gi.low > 1
        {
            let gone_lo = prev_low.max(1) as u32;
            let gone_hi = (gi.low - 1) as u32;
            if gone_lo <= gone_hi {
                tx.send(WriterMsg::MarkRanges {
                    group: gid,
                    kind: SyncRange::ServerGone,
                    ranges: vec![(gone_lo, gone_hi)],
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))?;
                state.server_gone.insert_range(gone_lo..=gone_hi);
            }
        }

        // Step 4: Compute missing ranges (sliding window on initial
        // remote sync when `overview_depth > 0`, otherwise head +
        // internal gaps).
        let (chunks, window_floor) = if state.ov_high == 0
            && overview_depth > 0
            && gi.high > 0
            && gi.high >= gi.low
        {
            let span = overview_depth.saturating_sub(1);
            let win_lo =
                gi.high.saturating_sub(span).max(gi.low).max(1);
            let lo_u32 = u32::try_from(win_lo).unwrap_or(u32::MAX);
            let hi_u32 = u32::try_from(gi.high).unwrap_or(u32::MAX);
            (
                chunk_range(lo_u32, hi_u32, over_batch),
                Some(i64::from(lo_u32)),
            )
        } else {
            (
                compute_missing_chunks(
                    gi.low,
                    gi.high,
                    state.ov_low,
                    state.ov_high,
                    &state.ov_synced,
                    &state.server_gone,
                    over_batch,
                ),
                None,
            )
        };

        let mut min_synced = state.ov_low.or(window_floor);
        let mut max_synced = state.ov_high;

        // Step 5: Pipelined OVER (or HDR fallback) in waves.
        for wave in chunks.chunks(max_in_flight) {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let out = sess
                .conn_mut()?
                .fetch_overviews(wave, max_in_flight)
                .await?;
            outcome.wire_bytes += out.wire_bytes;
            outcome.used_hdr_fallback |= out.used_hdr_fallback;
            outcome.rows_downloaded += out.rows.len();

            if let (Some(&(lo, _)), Some(&(_, hi))) =
                (wave.first(), wave.last())
            {
                min_synced = Some(match min_synced {
                    Some(prev) => prev.min(i64::from(lo)),
                    None => i64::from(lo),
                });
                max_synced = max_synced.max(i64::from(hi));
            }

            // Bound per-wave channel memory by streaming converted
            // overview rows in `db_batch`-sized slices instead of
            // queuing entire 64k-row waves in the bounded channel.
            let mut batch_buf: Vec<OverviewRow> =
                Vec::with_capacity(db_batch);
            for raw_ov in out.rows {
                if let Some(row) =
                    convert_raw_overview(&cur_group, raw_ov)
                {
                    batch_buf.push(row);
                    if batch_buf.len() >= db_batch {
                        let send_rows = std::mem::replace(
                            &mut batch_buf,
                            Vec::with_capacity(db_batch),
                        );
                        tx.send(WriterMsg::Rows { rows: send_rows })
                            .await
                            .map_err(|e| {
                                SyncError::Task(e.to_string())
                            })?;
                    }
                }
            }
            if !batch_buf.is_empty() {
                tx.send(WriterMsg::Rows { rows: batch_buf })
                    .await
                    .map_err(|e| SyncError::Task(e.to_string()))?;
            }
            // Mark entire scanned range in OvSynced (incl. holes).
            tx.send(WriterMsg::MarkRanges {
                group: gid,
                kind: SyncRange::OvSynced,
                ranges: wave.to_vec(),
            })
            .await
            .map_err(|e| SyncError::Task(e.to_string()))?;
        }

        if cancel.load(Ordering::Relaxed) {
            break;
        }

        // Update group server & overview watermarks.
        tx.send(WriterMsg::Watermarks {
            group: gid,
            active_low: Some(gi.low as i64),
            active_high: Some(gi.high as i64),
            active_count: Some(gi.count as i64),
            ov_low: min_synced,
            ov_high: Some(max_synced.max(gi.high as i64)),
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))?;

        outcome.groups_synced += 1;

        match pop_next_group(&queue) {
            Some(next) => cur_group = next,
            None => break,
        }
    }

    outcome.audit = sess.finish().await?;
    Ok(outcome)
}

/// Backfill historical overviews below `ov_low` or re-fetch
/// `xflags.forgotten` headers in one newsgroup.
///
/// # Errors
///
/// Returns [`SyncError`] on network, protocol, or store failure.
pub async fn backfill_nntp_group(
    db_path: &Path,
    cfg: &BackfillConfig,
) -> Result<BackfillReport, SyncError> {
    let db_owned = db_path.to_path_buf();

    let writer = Arc::new(
        tokio::task::spawn_blocking({
            let p = db_owned.clone();
            move || StoreWriter::open(&p)
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??,
    );

    let res = backfill_nntp_group_inner(
        &db_owned,
        cfg,
        Arc::clone(&writer),
    )
    .await;

    let shutdown_res = shutdown_writer(writer).await;
    let report = res?;
    shutdown_res?;
    Ok(report)
}

async fn backfill_nntp_group_inner(
    db_owned: &Path,
    cfg: &BackfillConfig,
    writer: Arc<StoreWriter>,
) -> Result<BackfillReport, SyncError> {
    let over_batch = cfg.over_batch_size.clamp(100, 2_000);
    let max_in_flight =
        cfg.max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);

    let acct_cfg = serde_json::json!({
        "endpoint": cfg.endpoint,
    })
    .to_string();
    let (acct_id, gid, state, forgotten) =
        tokio::task::spawn_blocking({
            let w = Arc::clone(&writer);
            let p = db_owned.to_path_buf();
            let aname = cfg.server_name.clone();
            let gname = cfg.group.clone();
            let want_fg = cfg.refetch_forgotten;
            move || -> Result<_, SyncError> {
                let acct =
                    w.ensure_server("nntp", &aname, &acct_cfg)?;
                let gid = w.ensure_group(acct, &gname, 0)?;
                let r = StoreReader::open(&p)?;
                let st = r.group_sync_state(gid)?;
                let fg = if want_fg {
                    r.forgotten_nums(gid)?
                } else {
                    Vec::new()
                };
                Ok((acct, gid, st, fg))
            }
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;

    let connect_cfg = cfg.effective_connect()?;
    let mut sess = SessionHandle::open(
        &connect_cfg,
        cfg.auth.as_ref(),
        cfg.pool.as_ref(),
    )
    .await?;
    let gi = match sess.conn_mut()?.select_group(&cfg.group).await {
        Ok(info) => info,
        Err(err)
            if sess.is_reused_pooled()
                && ServerPool::is_retryable_error(&err) =>
        {
            sess = sess
                .reopen_fresh(
                    &connect_cfg,
                    cfg.auth.as_ref(),
                    cfg.pool.as_ref(),
                )
                .await?;
            sess.conn_mut()?.select_group(&cfg.group).await?
        }
        Err(err) => return Err(err.into()),
    };

    let mut rows_fetched = 0usize;
    let mut restored_forgotten = 0usize;
    let mut server_gone_marked = 0u64;
    let mut new_ov_low = state.ov_low;
    let mut reached_srv_low = false;

    if cfg.refetch_forgotten {
        let ranges = compress_nums_to_ranges(&forgotten, over_batch);
        for wave in ranges.chunks(max_in_flight) {
            let out = sess
                .conn_mut()?
                .fetch_overviews(wave, max_in_flight)
                .await?;
            rows_fetched += out.rows.len();
            let converted: Vec<OverviewRow> = out
                .rows
                .into_iter()
                .filter_map(|r| convert_raw_overview(&cfg.group, r))
                .collect();
            if !converted.is_empty() {
                let n = tokio::task::spawn_blocking({
                    let w = Arc::clone(&writer);
                    move || -> Result<usize, SyncError> {
                        let c = w.restore_forgotten_overviews(
                            converted.clone(),
                        )?;
                        if c > 0 {
                            let _ = stitch_overview_batch(
                                &w, acct_id, &converted,
                            )?;
                        }
                        Ok(c)
                    }
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))??;
                restored_forgotten += n;
            }
        }
    }
    if cfg.count > 0 {
        let hi_i64 = state
            .ov_low
            .map_or(gi.high as i64, |low| low.saturating_sub(1));
        let srv_lo = gi.low as i64;
        if hi_i64 < 1 || hi_i64 < srv_lo {
            reached_srv_low = true;
            if hi_i64 >= 1 {
                let gone_lo =
                    (hi_i64 - i64::from(cfg.count) + 1).max(1) as u32;
                let gone_hi = hi_i64 as u32;
                if gone_lo <= gone_hi {
                    server_gone_marked =
                        u64::from(gone_hi - gone_lo) + 1;
                    tokio::task::spawn_blocking({
                        let w = Arc::clone(&writer);
                        move || {
                            w.mark_group_ranges(
                                gid,
                                SyncRange::ServerGone,
                                vec![(gone_lo, gone_hi)],
                            )
                        }
                    })
                    .await
                    .map_err(|e| SyncError::Task(e.to_string()))??;
                }
            }
        } else {
            let want_lo = (hi_i64 - i64::from(cfg.count) + 1).max(1);
            if want_lo < srv_lo {
                reached_srv_low = true;
                let gone_lo = want_lo as u32;
                let gone_hi = (srv_lo - 1) as u32;
                if gone_lo <= gone_hi {
                    server_gone_marked =
                        u64::from(gone_hi - gone_lo) + 1;
                    tokio::task::spawn_blocking({
                        let w = Arc::clone(&writer);
                        move || {
                            w.mark_group_ranges(
                                gid,
                                SyncRange::ServerGone,
                                vec![(gone_lo, gone_hi)],
                            )
                        }
                    })
                    .await
                    .map_err(|e| SyncError::Task(e.to_string()))??;
                }
            }
            let fetch_lo = want_lo.max(srv_lo) as u32;
            let fetch_hi = hi_i64.min(gi.high as i64) as u32;
            if fetch_lo <= fetch_hi {
                let chunks = missing_in_span(
                    fetch_lo,
                    fetch_hi,
                    &state.ov_synced,
                    &state.server_gone,
                    over_batch,
                );
                for wave in chunks.chunks(max_in_flight) {
                    let out = sess
                        .conn_mut()?
                        .fetch_overviews(wave, max_in_flight)
                        .await?;
                    rows_fetched += out.rows.len();
                    let converted: Vec<OverviewRow> = out
                        .rows
                        .into_iter()
                        .filter_map(|r| {
                            convert_raw_overview(&cfg.group, r)
                        })
                        .collect();
                    let wave_vec = wave.to_vec();
                    tokio::task::spawn_blocking({
                        let w = Arc::clone(&writer);
                        move || -> Result<(), SyncError> {
                            if !converted.is_empty() {
                                let _ = w.import_overviews(
                                    acct_id,
                                    converted.clone(),
                                )?;
                                let _ = stitch_overview_batch(
                                    &w, acct_id, &converted,
                                )?;
                            }
                            w.mark_group_ranges(
                                gid,
                                SyncRange::OvSynced,
                                wave_vec,
                            )?;
                            Ok(())
                        }
                    })
                    .await
                    .map_err(|e| SyncError::Task(e.to_string()))??;
                }
                let lowered = i64::from(fetch_lo);
                new_ov_low = Some(match new_ov_low {
                    Some(prev) => prev.min(lowered),
                    None => lowered,
                });
                let new_ov_high =
                    state.ov_high.max(i64::from(fetch_hi));
                tokio::task::spawn_blocking({
                    let w = Arc::clone(&writer);
                    move || {
                        w.update_group_watermarks(
                            gid,
                            Some(gi.low as i64),
                            Some(gi.high as i64),
                            Some(gi.count as i64),
                            new_ov_low,
                            Some(new_ov_high),
                        )
                    }
                })
                .await
                .map_err(|e| SyncError::Task(e.to_string()))??;
            }
        }
    }

    let audit = sess.finish().await?;

    Ok(BackfillReport {
        group: cfg.group.clone(),
        rows_fetched,
        restored_forgotten,
        server_gone_marked,
        new_ov_low,
        reached_srv_low,
        audit,
    })
}

/// Pure network-only read-only overview download benchmark against
/// `endpoint` (`nnusctl bench nntp HOST:PORT --read-only --suite
/// overview`).
///
/// # Errors
///
/// Returns [`SyncError`] on connection or protocol failure.
pub async fn bench_nntp_overview_readonly(
    endpoint: &str,
    group: Option<&str>,
    max_conns: usize,
    over_batch: u32,
    max_in_flight: usize,
) -> Result<NntpBenchReport, SyncError> {
    let mut ctrl =
        NntpConn::connect_readonly(endpoint.to_owned()).await?;
    let groups: Vec<(String, u64, u64)> = if let Some(g) = group {
        let gi = ctrl.select_group(g).await?;
        vec![(gi.name, gi.low, gi.high)]
    } else {
        let mut active = ctrl.list_active().await?;
        active.retain(|g| g.high > 0 && g.high >= g.low);
        active.sort_by(|a, b| {
            let sa = a.high.saturating_sub(a.low);
            let sb = b.high.saturating_sub(b.low);
            sb.cmp(&sa)
        });
        active
            .into_iter()
            .map(|g| (g.name, g.low, g.high))
            .collect()
    };
    let mut total_audit = ctrl.quit().await?;

    let started = Instant::now();
    let queue = Arc::new(Mutex::new(VecDeque::from(groups)));
    let cancel = Arc::new(AtomicBool::new(false));
    let n_workers = max_conns.clamp(1, 8);
    let batch = over_batch.clamp(100, 2_000);
    let inflight = max_in_flight.clamp(1, MAX_IN_FLIGHT_DEFAULT);

    let mut workers = JoinSet::new();
    for _ in 0..n_workers {
        let q = Arc::clone(&queue);
        let c = Arc::clone(&cancel);
        let ep = endpoint.to_owned();
        workers.spawn(async move {
            let mut rows = 0usize;
            let mut wire_bytes = 0u64;
            let mut scanned = 0usize;
            if c.load(Ordering::Relaxed) {
                return Ok::<_, SyncError>((
                    0usize,
                    0u64,
                    0usize,
                    VerbAudit::default(),
                ));
            }
            let Some(mut item) = pop_next_group(&q) else {
                return Ok::<_, SyncError>((
                    0usize,
                    0u64,
                    0usize,
                    VerbAudit::default(),
                ));
            };
            let mut conn = NntpConn::connect_readonly(ep).await?;
            loop {
                if c.load(Ordering::Relaxed) {
                    break;
                }
                let (name, _low_hint, _high_hint) = item;
                let gi = conn.select_group(&name).await?;
                if gi.high > 0 && gi.high >= gi.low {
                    let chunks = chunk_range(
                        gi.low.max(1) as u32,
                        gi.high as u32,
                        batch,
                    );
                    for wave in chunks.chunks(inflight) {
                        if c.load(Ordering::Relaxed) {
                            break;
                        }
                        let out = conn
                            .fetch_overviews(wave, inflight)
                            .await?;
                        rows += out.rows.len();
                        wire_bytes += out.wire_bytes;
                    }
                }
                scanned += 1;
                match pop_next_group(&q) {
                    Some(next) => item = next,
                    None => break,
                }
            }
            let audit = conn.quit().await?;
            Ok((rows, wire_bytes, scanned, audit))
        });
    }

    let mut total_rows = 0usize;
    let mut total_bytes = 0u64;
    let mut groups_scanned = 0usize;
    let mut worker_err: Option<SyncError> = None;
    while let Some(joined) = workers.join_next().await {
        match joined {
            Ok(Ok((r, b, g, a))) => {
                total_rows += r;
                total_bytes += b;
                groups_scanned += g;
                total_audit.merge(&a);
            }
            Ok(Err(err)) => {
                cancel.store(true, Ordering::Relaxed);
                if worker_err.is_none() {
                    worker_err = Some(err);
                    workers.abort_all();
                }
            }
            Err(err) => {
                cancel.store(true, Ordering::Relaxed);
                if worker_err.is_none() && !err.is_cancelled() {
                    worker_err =
                        Some(SyncError::Task(err.to_string()));
                    workers.abort_all();
                }
            }
        }
    }
    if let Some(err) = worker_err {
        return Err(err);
    }

    let secs = started.elapsed().as_secs_f64().max(1e-9);
    let rows_per_sec = (total_rows as f64) / secs;
    let mib_per_sec = (total_bytes as f64) / (1024.0 * 1024.0) / secs;
    let strictly_readonly = total_audit.is_strictly_readonly();

    Ok(NntpBenchReport {
        endpoint: endpoint.to_owned(),
        suite: "overview".to_owned(),
        groups_scanned,
        rows: total_rows,
        wire_bytes: total_bytes,
        secs,
        rows_per_sec,
        mib_per_sec,
        strictly_readonly,
        audit: total_audit,
    })
}

fn pop_next_group<T>(queue: &Mutex<VecDeque<T>>) -> Option<T> {
    let mut guard = queue.lock().ok()?;
    guard.pop_front()
}

pub(crate) async fn shutdown_writer(
    writer: Arc<StoreWriter>,
) -> Result<(), SyncError> {
    tokio::task::spawn_blocking(move || -> Result<(), SyncError> {
        match Arc::try_unwrap(writer) {
            Ok(w) => w.shutdown()?,
            Err(arc) => drop(arc),
        }
        Ok(())
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))?
}

fn convert_raw_overview(
    group: &str,
    raw: RawOverview,
) -> Option<OverviewRow> {
    let subject = nnus_mime::decode_rfc2047_header(raw.subject);
    let from = nnus_mime::decode_rfc2047_header(raw.from);
    OverviewRow::from_fields(
        group,
        raw.num,
        subject,
        from,
        &raw.date,
        &raw.message_id,
        &raw.references,
        raw.bytes,
        raw.lines,
    )
}

fn chunk_range(lo: u32, hi: u32, batch: u32) -> Vec<(u32, u32)> {
    if lo == 0 || lo > hi {
        return Vec::new();
    }
    let step = batch.max(1);
    let mut out = Vec::new();
    let mut cur = lo;
    while cur <= hi {
        let end = cur.saturating_add(step - 1).min(hi);
        out.push((cur, end));
        if end == u32::MAX {
            break;
        }
        cur = end + 1;
    }
    out
}

fn compute_missing_chunks(
    active_low: u64,
    active_high: u64,
    ov_low: Option<i64>,
    ov_high: i64,
    ov_synced: &RoaringBitmap,
    server_gone: &RoaringBitmap,
    batch: u32,
) -> Vec<(u32, u32)> {
    if active_high == 0 || active_low > active_high {
        return Vec::new();
    }
    let lo_u32 = active_low.max(1) as u32;
    let hi_u32 = active_high as u32;

    let mut out = Vec::new();

    // 1. Internal gaps inside [ov_low ..= ov_high] clipped to server.
    if let Some(ol) = ov_low
        && ov_high >= ol
        && ov_high > 0
    {
        let gap_lo = (ol.max(1) as u32).max(lo_u32);
        let gap_hi = (ov_high as u32).min(hi_u32);
        if gap_lo <= gap_hi {
            out.extend(missing_in_span(
                gap_lo,
                gap_hi,
                ov_synced,
                server_gone,
                batch,
            ));
        }
    }

    // 2. New head above ov_high.
    let head_lo = if ov_high > 0 {
        ((ov_high as u32).saturating_add(1)).max(lo_u32)
    } else {
        lo_u32
    };
    if head_lo <= hi_u32 {
        out.extend(chunk_range(head_lo, hi_u32, batch));
    }

    out
}

fn missing_in_span(
    lo: u32,
    hi: u32,
    ov_synced: &RoaringBitmap,
    server_gone: &RoaringBitmap,
    batch: u32,
) -> Vec<(u32, u32)> {
    if lo > hi {
        return Vec::new();
    }
    // Fast path: if neither bitmap covers any part of lo..=hi.
    if ov_synced.is_empty() && server_gone.is_empty() {
        return chunk_range(lo, hi, batch);
    }
    let mut covered = RoaringBitmap::new();
    covered.insert_range(lo..=hi);
    covered -= ov_synced;
    covered -= server_gone;
    if covered.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut iter = covered.iter();
    let Some(mut run_start) = iter.next() else {
        return out;
    };
    let mut run_end = run_start;
    for n in iter {
        if n == run_end + 1 && (n - run_start + 1) <= batch {
            run_end = n;
        } else {
            out.push((run_start, run_end));
            run_start = n;
            run_end = n;
        }
    }
    out.push((run_start, run_end));
    out
}

fn compress_nums_to_ranges(
    nums: &[u32],
    batch: u32,
) -> Vec<(u32, u32)> {
    if nums.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut run_start = nums[0];
    let mut run_end = nums[0];
    for &n in &nums[1..] {
        if n == run_end + 1 && (n - run_start + 1) <= batch {
            run_end = n;
        } else {
            out.push((run_start, run_end));
            run_start = n;
            run_end = n;
        }
    }
    out.push((run_start, run_end));
    out
}

/// Fetch newsgroup descriptions via read-only `LIST NEWSGROUPS` and
/// persist them into `group_info.{description, desc_fetched}`.
///
/// # Errors
///
/// Returns [`SyncError`] on network, protocol, or store failure.
pub async fn fetch_nntp_descriptions(
    db_path: &Path,
    endpoint: &str,
    server_name: &str,
    wildmat: Option<&str>,
) -> Result<DescribeGroupsReport, SyncError> {
    let resolved = ResolvedNntpServer::from_plain_endpoint(
        server_name,
        endpoint,
    )?;
    fetch_nntp_descriptions_configured(
        db_path, &resolved, None, wildmat,
    )
    .await
}

/// Fetch newsgroup descriptions using full transport/auth/pool
/// configuration (`TLS`/`STARTTLS`/`AUTHINFO`/`COMPRESS DEFLATE`) and
/// persist them into `group_info.{description, desc_fetched}`.
///
/// # Errors
///
/// Returns [`SyncError`] on network, auth, protocol, or store
/// failure.
pub async fn fetch_nntp_descriptions_configured(
    db_path: &Path,
    resolved: &ResolvedNntpServer,
    pool: Option<&ServerPool>,
    wildmat: Option<&str>,
) -> Result<DescribeGroupsReport, SyncError> {
    let started = Instant::now();
    let (descs, audit) = if let Some(p) = pool {
        let pat = wildmat.map(str::to_owned);
        p.with_retry(move |conn| {
            let p_ref = pat.clone();
            Box::pin(async move {
                let list =
                    conn.list_newsgroups(p_ref.as_deref()).await?;
                let audit = conn.take_audit();
                Ok((list, audit))
            })
        })
        .await?
    } else {
        let mut conn = NntpConn::connect_readonly_configured(
            resolved.connect.clone(),
            resolved.auth.clone(),
        )
        .await?;
        let list = conn.list_newsgroups(wildmat).await?;
        let audit = conn.quit().await?;
        (list, audit)
    };
    let fetched_rows = descs.len();

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0);
    let pairs: Vec<(String, String)> =
        descs.into_iter().map(|d| (d.name, d.description)).collect();

    let db_owned = db_path.to_path_buf();
    let srv_owned = resolved.server_name.clone();
    let cfg_json = resolved.redacted_config_json.clone();
    let updated = tokio::task::spawn_blocking(move || {
        nnus_store::persist_group_descriptions(
            &db_owned, "nntp", &srv_owned, &cfg_json, &pairs, now,
        )
        .map_err(SyncError::from)
    })
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    Ok(DescribeGroupsReport {
        endpoint: resolved.endpoint(),
        server: resolved.server_name.clone(),
        fetched_rows,
        updated,
        elapsed_secs: started.elapsed().as_secs_f64(),
        strictly_readonly: audit.is_strictly_readonly(),
        audit,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn early_error_shuts_down_writer_cleanly_off_async_thread()
    -> Result<(), String> {
        let dir = std::env::temp_dir().join(format!(
            "nnus-sync-early-err-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let db = dir.join("meta.sqlite");

        // Bind then drop an ephemeral port so connect fails fast.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| e.to_string())?;
        let addr = listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .to_string();
        drop(listener);

        let mut cfg = SyncConfig::new(addr, "local-nntp");
        cfg.group = Some("g.fail".to_owned());
        let err = sync_nntp_overviews(&db, &cfg).await;
        assert!(err.is_err());

        // DB must be cleanly readable immediately after shutdown.
        let reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        assert_eq!(
            reader.db_stats().map_err(|e| e.to_string())?.messages,
            0
        );

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
