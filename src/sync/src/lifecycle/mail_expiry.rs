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

//! Writable-mail explicit `Expirable` (`E`) expiry (`delete` or
//! crash-safe archive move via `mail_expiry_action` and
//! `mail_expiry_group`).
//!
//! Strictly orthogonal to local `.nnpk` cache eviction:
//! - Disabled by default (`mail_expiry_action = "keep"`),
//!   protecting external Maildir and IMAP folders from accidental
//!   deletion.
//! - Evaluates wait days against `COALESCE(article.arrived,
//!   article.date, 0)` (or immediately when `now = true`).
//! - Never expires `Ticked`, `Dormant`, or `Persistent` articles.
//! - Archive targets execute crash-safely via
//!   [`crate::transfer::execute_article_move`]: destination `.nnpk`
//!   or managed Maildir write + `fdatasync` + SQLite commit completes
//!   **before** removing the source row and enqueuing source
//!   `sync_oplog` deletion.

use std::collections::HashSet;

use nnus_core::{
    AgentConfig, Aid, GroupId, MailExpiryAction, now_unix_secs,
};
use nnus_store::{LEVEL_KILLED, server_is_oplog_writable};
use serde::Serialize;

use crate::SyncError;
use crate::transfer::{
    TransferContext, execute_article_delete, execute_article_move,
};

/// Summary returned by [`run_writable_mail_expiry`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct MailExpiryReport {
    /// Writable-mail `E`-marked articles deleted via
    /// `mail_expiry_action = "delete"`.
    pub mail_expired: usize,
    /// Writable-mail `E`-marked articles moved to an archive group.
    pub mail_archived: usize,
    /// Total `sync_oplog` rows enqueued across deleted/archived mail.
    pub oplog_enqueued: usize,
}

/// Evaluate explicit `Expirable` (`E`) expiry for writable `imap`
/// and `maildir` groups whose effective Agent category configures
/// `mail_expiry_action` (`"delete"` or `"move"`).
///
/// # Cancellation
///
/// Dropping the future stops processing remaining candidate groups;
/// any group already processed retains destination-before-source
/// crash consistency via `sync_oplog`.
///
/// # Errors
///
/// Returns [`SyncError`] on SQLite, storage, or transfer failure.
pub async fn run_writable_mail_expiry(
    ctx: &TransferContext,
    agent: &AgentConfig,
    groups: &[GroupId],
    now_flag: bool,
    now_secs_override: Option<i64>,
) -> Result<MailExpiryReport, SyncError> {
    let now_secs = now_secs_override.unwrap_or_else(now_unix_secs);
    let target_set: Option<HashSet<i64>> = if groups.is_empty() {
        None
    } else {
        Some(groups.iter().map(|g| g.get()).collect())
    };

    let pool = ctx.reader_pool.clone();
    let writable_groups = tokio::task::spawn_blocking(
        move || -> Result<Vec<(GroupId, String)>, SyncError> {
            pool.try_with_reader(|r| {
                let servers: HashSet<i64> = r
                    .server_list()?
                    .into_iter()
                    .filter(|s| {
                        server_is_oplog_writable(&s.kind, &s.config)
                    })
                    .map(|s| s.id)
                    .collect();
                let list = r.group_list(LEVEL_KILLED, false)?;
                Ok(list
                    .into_iter()
                    .filter(|g| {
                        servers.contains(&g.server_id)
                            && target_set
                                .as_ref()
                                .is_none_or(|s| s.contains(&g.id))
                    })
                    .map(|g| (GroupId::new(g.id), g.name))
                    .collect())
            })
        },
    )
    .await
    .map_err(|e| SyncError::Task(e.to_string()))??;

    let mut report = MailExpiryReport::default();
    for (gid, gname) in writable_groups {
        let (_, cat) = agent.effective_category_for_group(&gname);
        let action = cat.mail_expiry_action;
        if action == MailExpiryAction::Keep {
            continue;
        }
        let move_target = if action == MailExpiryAction::Move {
            let Some(t) = cat.effective_mail_expiry_group() else {
                continue;
            };
            Some(t)
        } else {
            None
        };
        let cutoff = if now_flag {
            None
        } else {
            Some(now_secs.saturating_sub(
                i64::from(cat.expirable_wait_days) * 86_400,
            ))
        };

        let pool = ctx.reader_pool.clone();
        let cands = tokio::task::spawn_blocking(move || {
            pool.with_reader(|r| {
                r.mail_expiry_candidates(gid, cutoff)
            })
        })
        .await
        .map_err(|e| SyncError::Task(e.to_string()))??;
        if cands.is_empty() {
            continue;
        }
        let aids: Vec<Aid> =
            cands.into_iter().map(|c| c.aid).collect();

        match action {
            MailExpiryAction::Delete => {
                let del =
                    execute_article_delete(ctx, gid, &aids).await?;
                report.mail_expired += del.deleted;
                report.oplog_enqueued += del.oplog_enqueued;
            }
            MailExpiryAction::Move => {
                if let Some(target) = move_target {
                    let moved =
                        execute_article_move(ctx, gid, &aids, target)
                            .await?;
                    report.mail_archived += moved.count;
                    report.oplog_enqueued += moved.oplog_enqueued;
                }
            }
            MailExpiryAction::Keep | _ => {}
        }
    }

    Ok(report)
}
