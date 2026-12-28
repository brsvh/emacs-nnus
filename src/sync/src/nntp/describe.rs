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

//! NNTP `LIST NEWSGROUPS` group description fetching and storage.

use std::time::Instant;

use nnus_core::now_unix_secs;
use nnus_nntp::{NntpConn, ServerPool, VerbAudit};
use nnus_store::StoreWriter;
use serde::Serialize;

use crate::SyncError;

use super::runtime::ResolvedNntpServer;

/// Summary returned by [`fetch_nntp_descriptions`] and
/// [`fetch_nntp_descriptions_configured`].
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

/// Fetch newsgroup descriptions via read-only `LIST NEWSGROUPS` and
/// persist them into `group_info.{description, desc_fetched}`.
///
/// # Cancellation
///
/// Cancel-safe across network I/O: dropping before the `StoreWriter`
/// commit leaves cached descriptions untouched.
///
/// # Errors
///
/// Returns [`SyncError`] on network, protocol, or store failure.
pub async fn fetch_nntp_descriptions(
    writer: &StoreWriter,
    endpoint: &str,
    server_name: &str,
    wildmat: Option<&str>,
) -> Result<DescribeGroupsReport, SyncError> {
    let resolved = ResolvedNntpServer::from_plain_endpoint(
        server_name,
        endpoint,
    )?;
    fetch_nntp_descriptions_configured(
        writer, &resolved, None, wildmat,
    )
    .await
}

/// Fetch newsgroup descriptions using full transport/auth/pool
/// configuration (`TLS`/`STARTTLS`/`AUTHINFO`/`COMPRESS DEFLATE`) and
/// persist them into `group_info.{description, desc_fetched}`.
///
/// # Cancellation
///
/// Cancel-safe across network I/O: any pooled socket dropped
/// mid-transfer is discarded and SQLite stays unchanged until commit.
///
/// # Errors
///
/// Returns [`SyncError`] on network, auth, protocol, or store
/// failure.
pub async fn fetch_nntp_descriptions_configured(
    writer: &StoreWriter,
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

    let now = now_unix_secs();
    let pairs: Vec<(String, String)> =
        descs.into_iter().map(|d| (d.name, d.description)).collect();

    let w = writer.clone();
    let srv_owned = resolved.server_name.clone();
    let cfg_json = resolved.redacted_config_json.clone();
    let updated = tokio::task::spawn_blocking(
        move || -> Result<usize, SyncError> {
            let sid =
                w.ensure_server("nntp", &srv_owned, &cfg_json)?;
            Ok(w.update_group_descriptions(sid, pairs, now)?)
        },
    )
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
