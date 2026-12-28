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

//! Dedicated OS-thread [`WriterEngine`] loop and `global_marks`
//! journal/snapshot commit coordinator.
//!
//! # Crash-Consistency Ordering (`W1`–`W4`)
//!
//! Every durable body write commits in strict order:
//! 1. Callers append frames to `.nnpk` and `fdatasync` the packfile
//!    before sending a [`WriteCmd`] over the bounded channel.
//! 2. [`WriterEngine`] mutates `article`, `group_article`, `mark`,
//!    `sync_range`, `index_queue`, and `global_marks_journal` inside
//!    one SQLite `IMMEDIATE` transaction and executes `COMMIT`.
//! 3. Only after SQLite `COMMIT` succeeds are the corresponding
//!    deltas applied to the in-memory `GlobalMarks` bitmaps.
//! 4. Once accumulated journal rows reach `JOURNAL_SNAPSHOT_BYTES`,
//!    a full `global_marks` snapshot is persisted outside individual
//!    command transactions to bound startup replay latency.

use std::sync::mpsc;

use rusqlite::{Connection, OptionalExtension};

use super::cmd::WriteCmd;
use super::marks_global::{JOURNAL_SNAPSHOT_BYTES, PendingJournal};
use crate::StoreError;
use crate::marks::GlobalMarks;
use crate::recovery::persist_global_marks_snapshot;

pub(super) struct WriterEngine {
    pub(super) conn: Connection,
    pub(super) global_marks: GlobalMarks,
    pub(super) journal_bytes: usize,
    pub(super) next_index_seq: i64,
}

impl WriterEngine {
    /// Initialize the writer engine and restore the monotonic
    /// `index_queue` sequence watermark.
    ///
    /// Taking `max(MAX(index_queue.seq), meta['index_queue_seq'])`
    /// plus `1` preserves strict monotonicity even after
    /// `index_queue` drains empty (avoiding SQLite `AUTOINCREMENT`
    /// table-lock overhead).
    pub(super) fn new(
        conn: Connection,
        global_marks: GlobalMarks,
    ) -> Self {
        let iq_max: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM index_queue",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let meta_max: i64 = conn
            .query_row(
                concat!(
                    "SELECT CAST(value AS INTEGER) FROM meta ",
                    "WHERE key = 'index_queue_seq'"
                ),
                [],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or(0);
        Self {
            conn,
            global_marks,
            journal_bytes: 0,
            next_index_seq: iq_max.max(meta_max).saturating_add(1),
        }
    }

    /// Drain write commands serially on the `nnus-db-writer` OS
    /// thread until `WriteCmd::Shutdown` or channel closure,
    /// compacting `global_marks_journal` once it crosses the byte
    /// threshold.
    pub(super) fn run(&mut self, rx: mpsc::Receiver<WriteCmd>) {
        for cmd in rx {
            if self.dispatch_cmd(cmd) {
                break;
            }
            if self.journal_bytes >= JOURNAL_SNAPSHOT_BYTES {
                let _ = self.snapshot_global_marks();
            }
        }
    }

    fn dispatch_cmd(&mut self, cmd: WriteCmd) -> bool {
        let Some(cmd) = self.dispatch_server_or_topic(cmd) else {
            return false;
        };
        let Some(cmd) = self.dispatch_group(cmd) else {
            return false;
        };
        let Some(cmd) = self.dispatch_overview_or_marks(cmd) else {
            return false;
        };
        self.dispatch_pack_or_control(cmd)
    }

    fn dispatch_server_or_topic(
        &mut self,
        cmd: WriteCmd,
    ) -> Option<WriteCmd> {
        match cmd {
            WriteCmd::EnsureServer {
                kind,
                name,
                config,
                reply,
            } => {
                let _ = reply
                    .send(self.ensure_server(&kind, &name, &config));
            }
            WriteCmd::UpsertServerConfig {
                kind,
                name,
                config,
                reply,
            } => {
                let _ = reply.send(
                    self.upsert_server_config(&kind, &name, &config),
                );
            }
            WriteCmd::UpsertEphemeralServer {
                kind,
                name,
                config,
                ephemeral,
                reply,
            } => {
                let _ = reply.send(self.upsert_ephemeral_server(
                    &kind, &name, &config, ephemeral,
                ));
            }
            WriteCmd::UpdateServerCaps {
                server,
                caps,
                reply,
            } => {
                let _ = reply
                    .send(self.update_server_caps(server, &caps));
            }
            WriteCmd::UpdateServerState {
                server,
                state,
                reply,
            } => {
                let _ = reply
                    .send(self.update_server_state(server, state));
            }
            WriteCmd::DeleteServerIfUnused { server, reply } => {
                let _ =
                    reply.send(self.delete_server_if_unused(server));
            }
            WriteCmd::DeleteEphemeralServerIfUnsubscribed {
                server,
                reply,
            } => {
                let _ = reply.send(
                    self.delete_ephemeral_server_if_unsubscribed(
                        server,
                    ),
                );
            }
            WriteCmd::SweepEphemeralServers { reply } => {
                let _ = reply.send(self.sweep_ephemeral_servers());
            }
            WriteCmd::CompactStore { reply } => {
                let _ = reply.send(self.compact_store());
            }
            WriteCmd::TopicCreate {
                name,
                parent,
                pos,
                reply,
            } => {
                let _ =
                    reply.send(self.topic_create(&name, parent, pos));
            }
            WriteCmd::TopicRename {
                topic_id,
                new_name,
                reply,
            } => {
                let _ = reply
                    .send(self.topic_rename(topic_id, &new_name));
            }
            WriteCmd::TopicDelete { topic_id, reply } => {
                let _ = reply.send(self.topic_delete(topic_id));
            }
            WriteCmd::TopicIndent {
                topic_id,
                new_parent,
                new_pos,
                reply,
            } => {
                let _ = reply.send(
                    self.topic_indent(topic_id, new_parent, new_pos),
                );
            }
            WriteCmd::TopicIndentDir {
                topic_id,
                dir,
                reply,
            } => {
                let _ =
                    reply.send(self.topic_indent_dir(topic_id, dir));
            }
            WriteCmd::TopicMoveGroup {
                group,
                topic_id,
                pos,
                reply,
            } => {
                let _ = reply.send(
                    self.topic_move_group(group, topic_id, pos),
                );
            }
            WriteCmd::TopicMoveGroups {
                groups,
                from_topic,
                to_topic,
                copy,
                reply,
            } => {
                let _ = reply.send(self.topic_move_groups(
                    &groups, from_topic, to_topic, copy,
                ));
            }
            WriteCmd::TopicSetHidden {
                topic_id,
                hidden,
                reply,
            } => {
                let _ = reply
                    .send(self.topic_set_hidden(topic_id, hidden));
            }
            WriteCmd::TopicToggleHidden {
                topic_id,
                mode,
                reply,
            } => {
                let _ = reply
                    .send(self.topic_toggle_hidden(topic_id, mode));
            }
            other => return Some(other),
        }
        None
    }

    fn dispatch_group(&mut self, cmd: WriteCmd) -> Option<WriteCmd> {
        match cmd {
            WriteCmd::EnsureGroup {
                server,
                name,
                kind,
                level,
                reply,
            } => {
                let _ = reply.send(self.ensure_group_with_level(
                    server, &name, kind, level,
                ));
            }
            WriteCmd::SetGroupLevel {
                group,
                level,
                reply,
            } => {
                let _ =
                    reply.send(self.set_group_level(group, level));
            }
            WriteCmd::SetGroupsLevel {
                groups,
                level,
                toggle,
                reply,
            } => {
                let _ = reply.send(
                    self.set_groups_level(&groups, level, toggle),
                );
            }
            WriteCmd::SubscribeGroups {
                server_name,
                names,
                level,
                reply,
            } => {
                let _ = reply.send(self.subscribe_groups(
                    &server_name,
                    &names,
                    level,
                ));
            }
            WriteCmd::KillGroup { group, reply } => {
                let _ = reply.send(self.kill_group(group));
            }
            WriteCmd::KillGroups {
                targets,
                exact_level,
                level_max,
                reply,
            } => {
                let _ = reply.send(self.kill_groups(
                    targets.as_deref(),
                    exact_level,
                    level_max,
                ));
            }
            WriteCmd::YankGroup {
                group,
                restore_level,
                reply,
            } => {
                let _ =
                    reply.send(self.yank_group(group, restore_level));
            }
            WriteCmd::YankGroupsBefore {
                entries,
                before,
                reply,
            } => {
                let _ = reply
                    .send(self.yank_groups_before(&entries, before));
            }
            WriteCmd::MoveGroup {
                group,
                delta,
                before,
                reply,
            } => {
                let _ =
                    reply.send(self.move_group(group, delta, before));
            }
            WriteCmd::SortGroups {
                by,
                reverse,
                targets,
                reply,
            } => {
                let _ = reply.send(self.sort_groups(
                    by,
                    reverse,
                    targets.as_deref(),
                ));
            }
            WriteCmd::UpsertActiveGroups {
                server,
                entries,
                now,
                reply,
            } => {
                let _ = reply.send(
                    self.upsert_active_groups(server, &entries, now),
                );
            }
            WriteCmd::UpdateGroupActiveStatus {
                group,
                status,
                now,
                reply,
            } => {
                let _ =
                    reply.send(self.update_group_active_status(
                        group, &status, now,
                    ));
            }
            WriteCmd::UpdateGroupDescriptions {
                server,
                descriptions,
                fetched_at,
                reply,
            } => {
                let _ = reply.send(self.update_group_descriptions(
                    server,
                    &descriptions,
                    fetched_at,
                ));
            }
            WriteCmd::SetGroupParams {
                group,
                policy,
                reply,
            } => {
                let _ = reply.send(
                    self.set_group_params(group, policy.as_deref()),
                );
            }
            WriteCmd::SaveSearchGroup {
                name,
                params_json,
                level,
                reply,
            } => {
                let _ = reply.send(self.save_search_group(
                    &name,
                    &params_json,
                    level,
                ));
            }
            WriteCmd::ClearGroupData { group, reply } => {
                let _ = reply.send(self.clear_group_data(group));
            }
            WriteCmd::RotateGroupEpoch {
                group,
                new_epoch,
                reply,
            } => {
                let _ = reply
                    .send(self.rotate_group_epoch(group, new_epoch));
            }
            WriteCmd::UpdateGroupWatermarks {
                group,
                active_low,
                active_high,
                active_count,
                ov_low,
                ov_high,
                reply,
            } => {
                let _ = reply.send(self.update_group_watermarks(
                    group,
                    active_low,
                    active_high,
                    active_count,
                    ov_low,
                    ov_high,
                ));
            }
            WriteCmd::MarkGroupRanges {
                group,
                kind,
                ranges,
                reply,
            } => {
                let _ = reply.send(
                    self.mark_group_ranges(group, kind, &ranges),
                );
            }
            WriteCmd::RemapGroupEpoch {
                group,
                new_epoch,
                num_mids,
                reply,
            } => {
                let _ =
                    reply.send(self.remap_group_epoch(
                        group, new_epoch, &num_mids,
                    ));
            }
            other => return Some(other),
        }
        None
    }

    fn dispatch_overview_or_marks(
        &mut self,
        cmd: WriteCmd,
    ) -> Option<WriteCmd> {
        match cmd {
            WriteCmd::ImportOverviews {
                server,
                rows,
                reply,
            } => {
                let _ =
                    reply.send(self.import_overviews(server, &rows));
            }
            WriteCmd::AddGroupArticle {
                group,
                epoch,
                num,
                aid,
                sflags,
                reply,
            } => {
                let _ = reply.send(self.add_group_article(
                    group, epoch, num, aid, sflags,
                ));
            }
            WriteCmd::DeleteGroupArticles {
                group,
                epoch,
                nums,
                reply,
            } => {
                let _ = reply.send(
                    self.delete_group_articles(group, epoch, &nums),
                );
            }
            WriteCmd::InsertMessageExplicitHash {
                mid_h,
                mid,
                subject,
                author,
                date,
                state,
                reply,
            } => {
                let _ = reply.send(self.insert_message_with_hash(
                    mid_h,
                    &mid,
                    subject.as_deref(),
                    author.as_deref(),
                    date,
                    state,
                ));
            }
            WriteCmd::AddGroupArticleKeyword {
                server,
                group,
                epoch,
                num,
                keyword,
                reply,
            } => {
                let _ = reply.send(self.add_group_article_keyword(
                    server, group, epoch, num, &keyword,
                ));
            }
            WriteCmd::ApplyMarks {
                group,
                nums,
                op,
                reply,
            } => {
                let _ =
                    reply.send(self.apply_marks(group, &nums, op));
            }
            WriteCmd::ApplyMarkBatch {
                group,
                aids,
                action,
                reply,
            } => {
                let _ = reply.send(
                    self.apply_mark_batch(group, &aids, action),
                );
            }
            WriteCmd::MarkArticleSelected { group, aid, reply } => {
                let _ = reply
                    .send(self.mark_article_selected(group, aid));
            }
            WriteCmd::MergeSeenBitmap { group, seen, reply } => {
                let _ =
                    reply.send(self.merge_seen_bitmap(group, &seen));
            }
            WriteCmd::CatchupGroup { group, all, reply } => {
                let _ = reply.send(self.catchup_group(group, all));
            }
            WriteCmd::MarkThread {
                group,
                root,
                op,
                reply,
            } => {
                let _ = reply.send(self.mark_thread(group, root, op));
            }
            WriteCmd::MarkSameSubject {
                group,
                aid,
                op,
                reply,
            } => {
                let _ = reply
                    .send(self.mark_same_subject(group, aid, op));
            }
            WriteCmd::SetPersistent {
                aids,
                persistent,
                reply,
            } => {
                let _ = reply
                    .send(self.set_persistent(&aids, persistent));
            }
            other => return Some(other),
        }
        None
    }

    fn dispatch_pack_or_control(&mut self, cmd: WriteCmd) -> bool {
        match cmd {
            WriteCmd::RestoreForgottenOverviews { rows, reply } => {
                let _ = reply
                    .send(self.restore_forgotten_overviews(&rows));
            }
            WriteCmd::EnsureSparse { mids, reply } => {
                let _ = reply.send(self.ensure_sparse(&mids));
            }
            WriteCmd::EnsureZdictRow {
                dict_id,
                scope,
                sha256,
                path,
                samples,
                reply,
            } => {
                let _ = reply.send(self.ensure_zdict_row(
                    dict_id, &scope, &sha256, &path, samples,
                ));
            }
            WriteCmd::RegisterZdict {
                scope,
                sha256,
                path,
                samples,
                reply,
            } => {
                let _ =
                    reply.send(self.register_zdict(
                        &scope, &sha256, &path, samples,
                    ));
            }
            WriteCmd::AllocateNextPackId { reply } => {
                let _ = reply.send(self.allocate_next_pack_id());
            }
            WriteCmd::UpsertPackMeta { meta, reply } => {
                let _ = reply.send(self.upsert_pack_meta(&meta));
            }
            WriteCmd::RecordFetchedBodies {
                updates,
                pack_meta,
                reply,
            } => {
                let _ = reply.send(self.record_fetched_bodies(
                    &updates,
                    pack_meta.as_ref(),
                ));
            }
            WriteCmd::RecordBenchBodies {
                rows,
                pack_meta,
                reply,
            } => {
                let _ =
                    reply.send(self.record_bench_bodies(
                        &rows,
                        pack_meta.as_ref(),
                    ));
            }
            WriteCmd::UpgradeReferredArticles {
                updates,
                pack_meta,
                reply,
            } => {
                let _ = reply.send(self.upgrade_referred_articles(
                    &updates,
                    pack_meta.as_ref(),
                ));
            }
            WriteCmd::MarkRemoteAbsent {
                aids,
                checked_at,
                reply,
            } => {
                let _ = reply
                    .send(self.mark_remote_absent(&aids, checked_at));
            }
            WriteCmd::MigrateArticleLocs {
                updates,
                target_pack,
                reply,
            } => {
                let _ = reply.send(
                    self.migrate_article_locs(&updates, &target_pack),
                );
            }
            WriteCmd::ExpireArticleBodies { items, reply } => {
                let _ =
                    reply.send(self.expire_article_bodies(&items));
            }
            WriteCmd::ReleasePersistentToMaildir { items, reply } => {
                let _ = reply
                    .send(self.release_persistent_to_maildir(&items));
            }
            WriteCmd::UpsertMaildirFolderState {
                group,
                rel_path,
                cur_mtime_ns,
                new_mtime_ns,
                last_scan,
                reply,
            } => {
                let _ = reply.send(self.upsert_maildir_folder_state(
                    group,
                    &rel_path,
                    cur_mtime_ns,
                    new_mtime_ns,
                    last_scan,
                ));
            }
            WriteCmd::RefreshMaildirEntryLocation {
                refresh,
                reply,
            } => {
                let _ = reply.send(
                    self.refresh_maildir_entry_location(&refresh),
                );
            }
            WriteCmd::CommitMaildirScan { commit, reply } => {
                let _ = reply.send(self.commit_maildir_scan(&commit));
            }
            WriteCmd::UpsertFeedGroup { req, reply } => {
                let _ = reply.send(self.upsert_feed_group(&req));
            }
            WriteCmd::UpsertFeedState { state, reply } => {
                let _ = reply.send(self.upsert_feed_state(&state));
            }
            WriteCmd::CommitFeedPoll { commit, reply } => {
                let _ = reply.send(self.commit_feed_poll(&commit));
            }
            WriteCmd::UpdateImapMailboxParams {
                server,
                params,
                reply,
            } => {
                let _ = reply.send(
                    self.update_imap_mailbox_params(server, &params),
                );
            }
            WriteCmd::BeginImapUidvalidityReset {
                group,
                new_uidvalidity,
                now,
                reply,
            } => {
                let _ =
                    reply.send(self.begin_imap_uidvalidity_reset(
                        group,
                        new_uidvalidity,
                        now,
                    ));
            }
            WriteCmd::CommitImapSyncBatch { batch, reply } => {
                let _ =
                    reply.send(self.commit_imap_sync_batch(&batch));
            }
            WriteCmd::PruneImapOrphanEpochs {
                group,
                cutoff_unix,
                reply,
            } => {
                let _ = reply.send(
                    self.prune_imap_orphan_epochs(group, cutoff_unix),
                );
            }
            WriteCmd::ForgetArticleHeaders { aids, reply } => {
                let _ =
                    reply.send(self.forget_article_headers(&aids));
            }
            WriteCmd::MarkPackDead { pack_id, reply } => {
                let _ = reply.send(self.mark_pack_dead(pack_id));
            }
            WriteCmd::SetPackSealed {
                pack_id,
                bytes,
                sealed_at,
                reply,
            } => {
                let _ = reply.send(
                    self.set_pack_sealed(pack_id, bytes, sealed_at),
                );
            }
            WriteCmd::PruneIndexQueue { max_seq, reply } => {
                let _ = reply.send(self.prune_index_queue(max_seq));
            }
            WriteCmd::EnqueueOplog { entries, reply } => {
                let _ = reply.send(self.enqueue_oplog(&entries));
            }
            WriteCmd::ClaimPendingOplog {
                group,
                limit,
                reply,
            } => {
                let _ = reply
                    .send(self.claim_pending_oplog(group, limit));
            }
            WriteCmd::CompleteOplogBatch { completions, reply } => {
                let _ = reply
                    .send(self.complete_oplog_batch(&completions));
            }
            WriteCmd::ResetInflightOplog { reply } => {
                let _ = reply.send(self.reset_inflight_oplog());
            }
            WriteCmd::PruneDoneOplog {
                older_than_unix,
                reply,
            } => {
                let _ = reply
                    .send(self.prune_done_oplog(older_than_unix));
            }
            WriteCmd::ClearGroupOplog { group, reply } => {
                let _ = reply.send(self.clear_group_oplog(group));
            }
            WriteCmd::UpdateImapWritebackState {
                group,
                epoch,
                sflag_updates,
                highest_modseq,
                reply,
            } => {
                let _ = reply.send(self.update_imap_writeback_state(
                    group,
                    epoch,
                    &sflag_updates,
                    highest_modseq,
                ));
            }
            WriteCmd::CommitMaildirWriteback {
                group,
                epoch,
                renames,
                removed_artnums,
                cur_mtime_ns,
                new_mtime_ns,
                now,
                reply,
            } => {
                let _ = reply.send(self.commit_maildir_writeback(
                    group,
                    epoch,
                    &renames,
                    &removed_artnums,
                    cur_mtime_ns,
                    new_mtime_ns,
                    now,
                ));
            }
            WriteCmd::RenameGroup {
                group,
                new_name,
                new_maildir_rel_path,
                reply,
            } => {
                let _ = reply.send(self.rename_group(
                    group,
                    &new_name,
                    new_maildir_rel_path.as_deref(),
                ));
            }
            WriteCmd::DeleteGroupCascade { group, reply } => {
                let _ = reply.send(self.delete_group_cascade(group));
            }
            WriteCmd::RemoveGroupArticlesLocal {
                group,
                epoch,
                artnums,
                oplog_ops,
                reply,
            } => {
                let _ = reply.send(self.remove_group_articles_local(
                    group, epoch, &artnums, &oplog_ops,
                ));
            }
            WriteCmd::AttachArticleToGroup { req, reply } => {
                let _ =
                    reply.send(self.attach_article_to_group(&req));
            }
            WriteCmd::WithWriteTx { job, reply } => {
                let res = (|| -> Result<(), StoreError> {
                    let tx = self.conn.transaction()?;
                    job(&tx)?;
                    tx.commit()?;
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            WriteCmd::SnapshotGlobalMarks { reply } => {
                let _ = reply.send(self.snapshot_global_marks());
            }
            WriteCmd::GlobalMarksCopy { reply } => {
                let _ = reply.send(Ok(self.global_marks.clone()));
            }
            WriteCmd::Shutdown { reply } => {
                let res = self.snapshot_global_marks().map(|_| ());
                let _ = reply.send(res);
                return true;
            }
            _ => {}
        }
        false
    }

    pub(super) fn snapshot_global_marks(
        &mut self,
    ) -> Result<i64, StoreError> {
        let tx = self.conn.transaction()?;
        persist_global_marks_snapshot(&tx, &self.global_marks)?;
        tx.commit()?;
        self.journal_bytes = 0;
        Ok(self.global_marks.seq())
    }

    pub(super) fn apply_pending_global_marks(
        &mut self,
        pending: PendingJournal,
    ) {
        for (seq, kind, op, aids) in pending {
            self.journal_bytes += aids.len() * 4 + 24;
            self.global_marks.apply_journal(seq, kind, op, &aids);
        }
    }
}
