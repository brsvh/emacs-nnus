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

//! Offline engine integration tests for IMAP & Maildir unified async
//! `sync_oplog` write-back, `CONDSTORE` `[MODIFIED]` conflict
//! resolution, `UID MOVE` & non-`MOVE` fallback, Maildir token and
//! custom-flag preservation, opt-in managed Maildir storage + Tantivy
//! indexing, crash-safe cold/hot archiving, writable mail `E`-expiry,
//! read-only NNTP rejection, and 10,000-message Maildir catch-up
//! latency.

use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use nnus_core::{
    AgentCategoryConfig, AgentConfig, Aid, DEFAULT_AGENT_CATEGORY,
    GroupId, MaildirLayout, NnusConfig,
};
use nnus_index::{
    SearchIndex, SearchMode, SearchRequest, SearchScope,
};
use nnus_maildir::{discover_folders, parse_filename};
use nnus_store::{
    ArticleMark, ArticleState, GroupKind, LEVEL_DEFAULT_SUBSCRIBED,
    MarkAction, OplogState, StoreReaderPool, StoreWriter,
};
use nnus_sync::{
    BodyResolver, NntpRuntime, SyncError, TransferContext,
    create_writable_group, delete_writable_group,
    drain_pending_oplog, execute_article_copy,
    execute_article_delete, execute_article_import,
    execute_article_move, expunge_writable_group,
    rename_writable_group, resolve_imap_server,
    resolve_maildir_server, run_writable_mail_expiry,
    sync_imap_active_list, sync_imap_mailbox, sync_maildir_server,
};
use nnus_test_support::harness::secure_temp_dir;
use nnus_test_support::mock_imap::{
    MockImapConfig, MockImapMessage, MockImapServer,
};

fn make_imap_msg(
    uid: u32,
    mid: &str,
    subject: &str,
    body: &str,
    flags: Vec<&str>,
) -> MockImapMessage {
    let raw = format!(
        concat!(
            "From: Alice <alice@example.org>\r\n",
            "To: Bob <bob@example.org>\r\n",
            "Date: Mon, 01 Jan 2026 12:00:00 +0000\r\n",
            "Subject: {subject}\r\n",
            "Message-ID: {mid}\r\n",
            "\r\n",
            "{body}\r\n"
        ),
        subject = subject,
        mid = mid,
        body = body,
    );
    MockImapMessage {
        uid,
        date: "Mon, 01 Jan 2026 12:00:00 +0000".to_owned(),
        internaldate: "01-Jan-2026 12:00:00 +0000".to_owned(),
        subject: subject.to_owned(),
        from_name: "Alice".to_owned(),
        from_mailbox: "alice".to_owned(),
        from_host: "example.org".to_owned(),
        to: vec![(
            "Bob".to_owned(),
            "bob".to_owned(),
            "example.org".to_owned(),
        )],
        cc: Vec::new(),
        message_id: mid.to_owned(),
        in_reply_to: None,
        references: None,
        raw_body: raw.into_bytes(),
        flags: flags.into_iter().map(str::to_owned).collect(),
        modseq: 1,
        gm_msgid: None,
        gm_labels: Vec::new(),
    }
}

fn write_raw_maildir(
    dir: &Path,
    subdir: &str,
    fname: &str,
    mid: &str,
    subject: &str,
    body: &str,
) -> Result<(), String> {
    let p = dir.join(subdir).join(fname);
    let mut f = fs::File::create(&p).map_err(|e| e.to_string())?;
    write!(
        f,
        concat!(
            "From: Sender <s@maildir.test>\r\n",
            "To: Reader <r@maildir.test>\r\n",
            "Date: Mon, 01 Jan 2026 10:00:00 +0000\r\n",
            "Subject: {subject}\r\n",
            "Message-ID: {mid}\r\n",
            "\r\n",
            "{body}\r\n"
        ),
        subject = subject,
        mid = mid,
        body = body
    )
    .map_err(|e| e.to_string())
}

fn make_transfer_ctx(
    dir: &Path,
    cfg: NnusConfig,
    writer: StoreWriter,
    readers: StoreReaderPool,
) -> TransferContext {
    TransferContext {
        runtime: Arc::new(NntpRuntime::new(cfg)),
        writer,
        reader_pool: readers,
        data_dir: dir.join("data"),
        persistent_dir: dir.join("data/persistent"),
        cache_dir: dir.join("cache"),
    }
}

#[tokio::test]
async fn imap_oplog_condstore_conflict_move_fallback_and_lifecycle()
-> Result<(), String> {
    let mock = MockImapServer::spawn(MockImapConfig {
        condstore: true,
        qresync: true,
        move_ext: false,
        ..Default::default()
    })
    .await
    .map_err(|e| e.to_string())?;
    mock.add_mailbox("Archive", 200, Some("\\Archive"), false);
    mock.push_message(
        "INBOX",
        make_imap_msg(
            1,
            "<wb-im-1@test>",
            "Conflict Test",
            "Body 1",
            vec![],
        ),
    );
    mock.push_message(
        "INBOX",
        make_imap_msg(
            2,
            "<wb-im-2@test>",
            "Move Fallback",
            "Body 2",
            vec![],
        ),
    );

    let dir = secure_temp_dir("wb-imap", "conflict")?;
    let db = dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let readers = StoreReaderPool::new(&db, 4);

    let toml = format!(
        concat!(
            "[servers.im]\n",
            "kind = \"imap\"\n",
            "host = \"127.0.0.1\"\n",
            "port = {}\n",
            "tls = \"none\"\n",
            "read_only = false\n"
        ),
        mock.addr().port()
    );
    let cfg =
        NnusConfig::parse_toml(&toml).map_err(|e| e.to_string())?;
    let ctx =
        make_transfer_ctx(&dir, cfg, writer.clone(), readers.clone());
    let resolved = resolve_imap_server(&ctx.runtime, "im", None)
        .map_err(|e| e.to_string())?;
    let sid = writer
        .upsert_server_config(
            "imap",
            "im",
            &resolved.redacted_config_json,
        )
        .map_err(|e| e.to_string())?;
    sync_imap_active_list(&writer, sid, &resolved, None)
        .await
        .map_err(|e| e.to_string())?;

    let inbox_gid = readers
        .with_reader(|r| {
            r.resolve_group_on_server("INBOX", Some("im"))
        })
        .map_err(|e| e.to_string())?
        .ok_or("INBOX missing")?;
    sync_imap_mailbox(
        &writer, &readers, &resolved, None, inbox_gid, "INBOX", None,
    )
    .await
    .map_err(|e| e.to_string())?;

    let rows = readers
        .with_reader(|r| r.summary_window(inbox_gid, 0, 10))
        .map_err(|e| e.to_string())?;
    let aid1 = Aid::new(
        rows.iter()
            .find(|r| r.artnum == 1)
            .ok_or("uid 1 missing")?
            .aid,
    );
    let aid2 = Aid::new(
        rows.iter()
            .find(|r| r.artnum == 2)
            .ok_or("uid 2 missing")?
            .aid,
    );

    // Mutate UID 1 remotely on the server before draining local mark
    // so server MODSEQ exceeds stored highest_modseq -> triggers
    // CONDSTORE `[MODIFIED]` conflict merge (`\Seen` union,
    // `\Flagged` server wins).
    mock.set_flags("INBOX", 1, vec!["\\Flagged".to_owned()], None);
    writer
        .apply_mark_batch(
            inbox_gid,
            vec![aid1.get() as u32],
            MarkAction::Read,
        )
        .map_err(|e| e.to_string())?;

    let drain1 = drain_pending_oplog(
        &ctx.runtime,
        &writer,
        &readers,
        Some(inbox_gid),
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(
        drain1.rows_conflict, 1,
        "expected CONDSTORE conflict resolved: {drain1:?}"
    );
    let srv_flags = mock
        .message_flags("INBOX", 1)
        .ok_or("uid 1 missing on mock")?;
    assert!(
        srv_flags.iter().any(|f| f.eq_ignore_ascii_case("\\Seen")),
        "\\Seen union must preserve local read: {srv_flags:?}"
    );
    assert!(
        srv_flags
            .iter()
            .any(|f| f.eq_ignore_ascii_case("\\Flagged")),
        "\\Flagged server-wins must keep remote flag: {srv_flags:?}"
    );
    // Reconciled server-won flags must also update local SQLite
    // `mark` bitmaps so local views match the server immediately.
    let (_, read_bm) = readers
        .with_reader(|r| {
            r.group_mark_bitmap(inbox_gid, ArticleMark::Read)
        })
        .map_err(|e| e.to_string())?;
    let (_, tick_bm) = readers
        .with_reader(|r| {
            r.group_mark_bitmap(inbox_gid, ArticleMark::Ticked)
        })
        .map_err(|e| e.to_string())?;
    assert!(
        read_bm.contains(1),
        "local Read mark must include UID 1 after conflict merge"
    );
    assert!(
        tick_bm.contains(1),
        "local Ticked mark must include server-won \\Flagged on UID 1"
    );

    // Move UID 2 INBOX -> Archive with `move_ext = false` verifying
    // UID COPY + UID STORE +FLAGS (\Deleted) + UID EXPUNGE fallback!
    let mv =
        execute_article_move(&ctx, inbox_gid, &[aid2], "im:Archive")
            .await
            .map_err(|e| e.to_string())?;
    assert_eq!(mv.count, 1);
    assert_eq!(mv.oplog_enqueued, 1);

    let drain2 = drain_pending_oplog(
        &ctx.runtime,
        &writer,
        &readers,
        Some(inbox_gid),
    )
    .await
    .map_err(|e| e.to_string())?;
    assert!(drain2.rows_completed >= 1);
    assert_eq!(mock.mailbox_uids("INBOX"), vec![1]);
    assert_eq!(mock.mailbox_uids("Archive").len(), 1);
    let verbs = mock.recorded_verbs();
    assert!(
        verbs.iter().any(|v| v == "UID COPY")
            && verbs.iter().any(|v| v == "UID EXPUNGE"),
        "expected non-MOVE fallback verbs, got {verbs:?}"
    );

    // Writable IMAP folder lifecycle: create -> rename -> delete.
    let created = create_writable_group(&ctx, "im", "Projects", None)
        .await
        .map_err(|e| e.to_string())?;
    assert!(mock.mailbox_names().contains(&"Projects".to_owned()));

    let renamed =
        rename_writable_group(&ctx, created.group_id, "Projects2")
            .await
            .map_err(|e| e.to_string())?;
    assert_eq!(renamed.name, "Projects2");
    assert!(mock.mailbox_names().contains(&"Projects2".to_owned()));
    assert!(!mock.mailbox_names().contains(&"Projects".to_owned()));

    let deleted =
        delete_writable_group(&ctx, created.group_id, false)
            .await
            .map_err(|e| e.to_string())?;
    assert_eq!(deleted.group_id, created.group_id);
    assert!(!mock.mailbox_names().contains(&"Projects2".to_owned()));

    writer.shutdown().map_err(|e| e.to_string())?;
    Ok(())
}

#[tokio::test]
async fn maildir_tokens_managed_archive_and_writable_expiry()
-> Result<(), String> {
    let dir = secure_temp_dir("wb-maildir", "all")?;
    let ext_root = dir.join("ext-mail");
    for folder in ["INBOX", "Work"] {
        let base = if folder == "INBOX" {
            ext_root.clone()
        } else {
            ext_root.join(folder)
        };
        for sub in ["cur", "new", "tmp"] {
            fs::create_dir_all(base.join(sub))
                .map_err(|e| e.to_string())?;
        }
    }
    write_raw_maildir(
        &ext_root,
        "cur",
        "1700000001.M1P1.h,U=42,FMD5=deadbeef:2,a",
        "<md-tok-1@test>",
        "Token Preserve",
        "Preserved maildir body token",
    )?;
    write_raw_maildir(
        &ext_root,
        "cur",
        "1700000002.M2P1.h,U=43,FMD5=cafebabe:2,S",
        "<md-arc-2@test>",
        "Cold Archive Me",
        "UniqueArchiveToken_88421",
    )?;
    write_raw_maildir(
        &ext_root,
        "cur",
        "1700000003.M3P1.h,U=44:2,S",
        "<md-exp-3@test>",
        "Expire Me",
        "Expirable mail payload",
    )?;

    let db = dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let readers = StoreReaderPool::new(&db, 4);

    let toml_a2 = format!(
        concat!(
            "[general]\n",
            "body_storage = \"maildir\"\n\n",
            "[servers.mext]\n",
            "kind = \"maildir\"\n",
            "path = \"{}\"\n",
            "read_only = false\n",
            "delete_mode = \"trash-flag\"\n\n",
            "[servers.nntp-ro]\n",
            "kind = \"nntp\"\n",
            "host = \"127.0.0.1\"\n",
            "port = 1119\n"
        ),
        ext_root.display()
    );
    let cfg = NnusConfig::parse_toml(&toml_a2)
        .map_err(|e| e.to_string())?;
    let ctx =
        make_transfer_ctx(&dir, cfg, writer.clone(), readers.clone());
    let mres = resolve_maildir_server(&ctx.runtime, "mext", None)
        .map_err(|e| e.to_string())?;
    readers
        .with_reader(|r| {
            sync_maildir_server(&writer, r, &mres, None, false)
                .map_err(|e| {
                    nnus_store::StoreError::InvalidInput(
                        e.to_string(),
                    )
                })
        })
        .map_err(|e| e.to_string())?;

    let inbox_gid = readers
        .with_reader(|r| {
            r.resolve_group_on_server("INBOX", Some("mext"))
        })
        .map_err(|e| e.to_string())?
        .ok_or("INBOX missing")?;
    let rows = readers
        .with_reader(|r| r.summary_window(inbox_gid, 0, 10))
        .map_err(|e| e.to_string())?;
    assert_eq!(rows.len(), 3);
    let aid_by_sub = |sub: &str| -> Result<Aid, String> {
        rows.iter()
            .find(|r| r.subject.as_deref() == Some(sub))
            .map(|r| Aid::new(r.aid))
            .ok_or_else(|| format!("missing {sub}"))
    };
    let aid_tok = aid_by_sub("Token Preserve")?;
    let aid_arc = aid_by_sub("Cold Archive Me")?;
    let aid_exp = aid_by_sub("Expire Me")?;

    // 1. Flag write-back preserves `,U=42,FMD5=deadbeef` and custom
    //    lowercase `a` flag!
    writer
        .apply_mark_batch(
            inbox_gid,
            vec![aid_tok.get() as u32],
            MarkAction::Read,
        )
        .map_err(|e| e.to_string())?;
    drain_pending_oplog(
        &ctx.runtime,
        &writer,
        &readers,
        Some(inbox_gid),
    )
    .await
    .map_err(|e| e.to_string())?;
    let cur_read: Vec<String> = fs::read_dir(ext_root.join("cur"))
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        cur_read.iter().any(|n| {
            n == "1700000001.M1P1.h,U=42,FMD5=deadbeef:2,Sa"
        }),
        "expected preserved tokens+Sa, got {cur_read:?}"
    );
    writer
        .apply_mark_batch(
            inbox_gid,
            vec![aid_tok.get() as u32],
            MarkAction::Tick,
        )
        .map_err(|e| e.to_string())?;
    drain_pending_oplog(
        &ctx.runtime,
        &writer,
        &readers,
        Some(inbox_gid),
    )
    .await
    .map_err(|e| e.to_string())?;

    let cur_names: Vec<String> = fs::read_dir(ext_root.join("cur"))
        .map_err(|e| e.to_string())?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        cur_names.iter().any(|n| {
            n == "1700000001.M1P1.h,U=42,FMD5=deadbeef:2,Fa"
        }),
        "expected preserved tokens+Fa, got {cur_names:?}"
    );

    // 2. Cross-folder Maildir move strips `,U=` and `,FMD5=` tokens!
    let mv_work = execute_article_move(
        &ctx,
        inbox_gid,
        &[aid_tok],
        "mext:Work",
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(mv_work.count, 1);
    drain_pending_oplog(&ctx.runtime, &writer, &readers, None)
        .await
        .map_err(|e| e.to_string())?;
    let work_names: Vec<String> =
        fs::read_dir(ext_root.join("Work/cur"))
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
    assert_eq!(work_names.len(), 1);
    assert!(
        !work_names[0].contains(",U=")
            && !work_names[0].contains(",FMD5="),
        "cross-folder move must strip UID/FMD5: {work_names:?}"
    );

    // 3. Managed Maildir storage (`local:ManagedArc`) + Tantivy
    //    body indexing!
    let cp_managed = execute_article_copy(
        &ctx,
        inbox_gid,
        &[aid_arc],
        "local:ManagedArc",
        false,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(cp_managed.count, 1);
    let managed_gid = GroupId::new(cp_managed.dst_gid);
    let managed_dir = ctx.data_dir.join("maildir/local/ManagedArc");
    assert!(
        managed_dir.join("cur").is_dir(),
        "managed maildir must exist at {}",
        managed_dir.display()
    );
    let idx_dir = dir.join("index");
    let search_idx = SearchIndex::open_or_create(&idx_dir)
        .map_err(|e| e.to_string())?;
    let mut resolver = BodyResolver::new();
    let synced = readers
        .with_reader(|r| {
            search_idx
                .sync_from_queue_with_reader(r, false, &mut resolver)
                .map_err(|e| {
                    nnus_store::StoreError::InvalidInput(
                        e.to_string(),
                    )
                })
        })
        .map_err(|e| e.to_string())?;
    assert!(synced.entries_processed > 0);
    let outcome = readers
        .with_reader(|r| {
            search_idx
                .search(
                    r,
                    &SearchRequest {
                        query: "UniqueArchiveToken_88421".to_owned(),
                        scope: SearchScope::Groups(vec![managed_gid]),
                        mode: SearchMode::BodyOnly,
                        limit: 10,
                        within_aids: None,
                    },
                )
                .map_err(|e| {
                    nnus_store::StoreError::InvalidInput(
                        e.to_string(),
                    )
                })
        })
        .map_err(|e| e.to_string())?;
    assert!(
        outcome.aids.contains(&(aid_arc.get() as u32)),
        "managed Maildir body must be searchable in Tantivy"
    );

    // 4. Cold archive into local `.nnpk` `Persistent` (`ColdArc`).
    let toml_cold = format!(
        concat!(
            "[servers.mext]\n",
            "kind = \"maildir\"\n",
            "path = \"{}\"\n",
            "read_only = false\n",
            "delete_mode = \"trash-flag\"\n"
        ),
        ext_root.display()
    );
    let cfg_nnpk = NnusConfig::parse_toml(&toml_cold)
        .map_err(|e| e.to_string())?;
    let ctx_cold = make_transfer_ctx(
        &dir,
        cfg_nnpk,
        writer.clone(),
        readers.clone(),
    );
    let mv_cold = execute_article_move(
        &ctx_cold,
        inbox_gid,
        &[aid_arc],
        "local:ColdArc",
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(mv_cold.count, 1);
    let art_state = readers
        .with_reader(|r| {
            Ok(r.article_record(aid_arc)?.map(|rec| rec.state))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(art_state, Some(ArticleState::Persistent as i64));
    drain_pending_oplog(
        &ctx_cold.runtime,
        &writer,
        &readers,
        Some(inbox_gid),
    )
    .await
    .map_err(|e| e.to_string())?;
    let cur_after_trash: Vec<String> =
        fs::read_dir(ext_root.join("cur"))
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
    assert!(
        cur_after_trash.iter().any(|n| {
            n.starts_with("1700000002.")
                && parse_filename(n).is_ok_and(|p| p.flags.trashed)
        }),
        "trash-flag must set T flag: {cur_after_trash:?}"
    );
    let exp_out = expunge_writable_group(&ctx_cold, inbox_gid)
        .await
        .map_err(|e| e.to_string())?;
    // Both moved source messages (`aid_tok` -> Work and `aid_arc` ->
    // ColdArc) were marked `:2,...T` under `trash-flag` mode and are
    // now expunged together by `G x`.
    assert_eq!(exp_out.expunged, 2);

    // 5. Writable mail `E`-expiry:
    //    - Default `"none"` -> ZERO deletions even with `now = true`!
    writer
        .apply_mark_batch(
            inbox_gid,
            vec![aid_exp.get() as u32],
            MarkAction::Expirable,
        )
        .map_err(|e| e.to_string())?;
    let default_agent = AgentConfig::default();
    let rep_none = run_writable_mail_expiry(
        &ctx_cold,
        &default_agent,
        &[inbox_gid],
        true,
        None,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(rep_none.mail_expired, 0);
    assert_eq!(rep_none.mail_archived, 0);

    //    - Explicit archive target `"local:AutoExpired"` archives
    //      crash-safely into local `.nnpk` `Persistent`!
    let mut arc_agent = AgentConfig::default();
    arc_agent.categories.insert(
        DEFAULT_AGENT_CATEGORY.to_owned(),
        AgentCategoryConfig {
            mail_expiry_target: Some("local:AutoExpired".to_owned()),
            ..Default::default()
        },
    );
    let rep_arc = run_writable_mail_expiry(
        &ctx_cold,
        &arc_agent,
        &[inbox_gid],
        true,
        None,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(rep_arc.mail_archived, 1);
    let exp_state = readers
        .with_reader(|r| {
            Ok(r.article_record(aid_exp)?.map(|rec| rec.state))
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(exp_state, Some(ArticleState::Persistent as i64));

    // 6. NNTP read-only server rejection on all writable operations.
    let nsid = writer
        .upsert_server_config("nntp", "nntp-ro", "{}")
        .map_err(|e| e.to_string())?;
    let ngid = writer
        .ensure_group(
            nsid,
            "comp.ro.test",
            GroupKind::Newsgroup as i64,
        )
        .map_err(|e| e.to_string())?;
    assert!(matches!(
        create_writable_group(&ctx, "nntp-ro", "comp.new", None)
            .await,
        Err(SyncError::ReadOnlyServer(_))
    ));
    assert!(matches!(
        rename_writable_group(&ctx, ngid, "comp.renamed").await,
        Err(SyncError::ReadOnlyServer(_))
    ));
    assert!(matches!(
        delete_writable_group(&ctx, ngid, true).await,
        Err(SyncError::ReadOnlyServer(_))
    ));
    assert!(matches!(
        execute_article_delete(&ctx, ngid, &[aid_exp]).await,
        Err(SyncError::ReadOnlyServer(_))
    ));
    assert!(matches!(
        execute_article_import(
            &ctx,
            ngid,
            b"From: a\r\n\r\nb".to_vec()
        )
        .await,
        Err(SyncError::ReadOnlyServer(_))
    ));

    let folders = discover_folders(&ext_root, MaildirLayout::Auto)
        .map_err(|e| e.to_string())?;
    assert!(folders.iter().any(|f| f.name == "INBOX"));
    assert!(folders.iter().any(|f| f.name == "Work"));

    writer.shutdown().map_err(|e| e.to_string())?;
    Ok(())
}

#[tokio::test]
async fn maildir_10k_catchup_under_50ms_and_async_rename_drain()
-> Result<(), String> {
    const N: usize = 10_000;
    let dir = secure_temp_dir("wb-md10k", "catchup")?;
    let mroot = dir.join("mail");
    for sub in ["cur", "new", "tmp"] {
        fs::create_dir_all(mroot.join(sub))
            .map_err(|e| e.to_string())?;
    }
    for i in 1..=N {
        let fname = format!("1700{i:06}.M{i}P1.b:2,");
        write_raw_maildir(
            &mroot,
            "cur",
            &fname,
            &format!("<md10k-{i}@bench.test>"),
            &format!("Bench #{i}"),
            "Short body.",
        )?;
    }

    let db = dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let readers = StoreReaderPool::new(&db, 4);
    let toml = format!(
        concat!(
            "[servers.md10k]\n",
            "kind = \"maildir\"\n",
            "path = \"{}\"\n",
            "read_only = false\n"
        ),
        mroot.display()
    );
    let cfg =
        NnusConfig::parse_toml(&toml).map_err(|e| e.to_string())?;
    let runtime = NntpRuntime::new(cfg);
    let mres = resolve_maildir_server(&runtime, "md10k", None)
        .map_err(|e| e.to_string())?;
    readers
        .with_reader(|r| {
            sync_maildir_server(&writer, r, &mres, None, false)
                .map_err(|e| {
                    nnus_store::StoreError::InvalidInput(
                        e.to_string(),
                    )
                })
        })
        .map_err(|e| e.to_string())?;
    let gid = readers
        .with_reader(|r| {
            r.resolve_group_on_server("INBOX", Some("md10k"))
        })
        .map_err(|e| e.to_string())?
        .ok_or("INBOX missing")?;
    writer
        .set_group_level(gid, LEVEL_DEFAULT_SUBSCRIBED)
        .map_err(|e| e.to_string())?;

    // Foreground 10k catch-up must complete <= 50 ms!
    let t0 = Instant::now();
    let cu = writer
        .catchup_group(gid, false)
        .map_err(|e| e.to_string())?;
    let catchup_ms = t0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(cu.unread, 0);
    let pending_stats = readers
        .with_reader(|r| r.oplog_stats())
        .map_err(|e| e.to_string())?;
    assert_eq!(pending_stats.pending, N);
    eprintln!(
        "MAILDIR_10K_CATCHUP_MS: {:.2} (pending={})",
        catchup_ms, pending_stats.pending
    );
    assert!(
        catchup_ms <= 50.0,
        "10k Maildir catchup exceeded 50ms budget: {catchup_ms:.2}ms"
    );

    // Background async drain renames all 10k files with `:2,S`.
    let d0 = Instant::now();
    let rep =
        drain_pending_oplog(&runtime, &writer, &readers, Some(gid))
            .await
            .map_err(|e| e.to_string())?;
    let drain_ms = d0.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(rep.rows_completed, N);
    assert_eq!(rep.rows_failed, 0);
    let done_stats = readers
        .with_reader(|r| r.oplog_stats())
        .map_err(|e| e.to_string())?;
    assert_eq!(done_stats.pending, 0);
    assert_eq!(done_stats.done, N);
    eprintln!("MAILDIR_10K_DRAIN_MS: {:.2}", drain_ms);

    assert!(mroot.join("cur/1700000001.M1P1.b:2,S").is_file());
    assert!(mroot.join("cur/1700010000.M10000P1.b:2,S").is_file());
    assert!(
        readers
            .with_reader(|r| {
                Ok(r.oplog_entries(
                    Some(gid),
                    Some(OplogState::Pending),
                    10,
                )?
                .is_empty())
            })
            .map_err(|e| e.to_string())?
    );

    // Verify local read marks survive a follow-up rescan untouched!
    let rescan = readers
        .with_reader(|r| {
            sync_maildir_server(&writer, r, &mres, None, false)
                .map_err(|e| {
                    nnus_store::StoreError::InvalidInput(
                        e.to_string(),
                    )
                })
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(rescan.added, 0);
    let (_, read_bm) = readers
        .with_reader(|r| r.group_mark_bitmap(gid, ArticleMark::Read))
        .map_err(|e| e.to_string())?;
    assert_eq!(read_bm.len(), N as u64);

    writer.shutdown().map_err(|e| e.to_string())?;
    Ok(())
}

#[tokio::test]
async fn delete_forgets_self_move_noop_and_maildir_to_imap_safe()
-> Result<(), String> {
    let mock = MockImapServer::spawn(MockImapConfig {
        condstore: true,
        qresync: true,
        move_ext: true,
        ..Default::default()
    })
    .await
    .map_err(|e| e.to_string())?;
    mock.add_mailbox("Imported", 300, None, false);

    let dir = secure_temp_dir("wb-audit", "safety")?;
    let mroot = dir.join("maildir");
    for sub in ["cur", "new", "tmp"] {
        fs::create_dir_all(mroot.join(sub))
            .map_err(|e| e.to_string())?;
    }
    let base_self = "1700000100.M1P1.h,U=11,FMD5=1111aaaa";
    let base_del = "1700000101.M2P1.h,U=12,FMD5=2222bbbb";
    let base_im = "1700000102.M3P1.h,U=13,FMD5=3333cccc";
    write_raw_maildir(
        &mroot,
        "cur",
        &format!("{base_self}:2,Sa"),
        "<self-move@test>",
        "Self Move Subject",
        "Keep tokens intact",
    )?;
    write_raw_maildir(
        &mroot,
        "cur",
        &format!("{base_del}:2,S"),
        "<ghost-del@test>",
        "GhostUniqueToken991",
        "Must never reappear after rebuild",
    )?;
    write_raw_maildir(
        &mroot,
        "cur",
        &format!("{base_im}:2,S"),
        "<md-to-imap@test>",
        "Cross Server Move",
        "Payload survives Maildir drain before IMAP APPEND",
    )?;

    let db = dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let readers = StoreReaderPool::new(&db, 4);
    let toml = format!(
        concat!(
            "[servers.md]\n",
            "kind = \"maildir\"\n",
            "path = \"{}\"\n",
            "read_only = false\n",
            "delete_mode = \"unlink\"\n\n",
            "[servers.im]\n",
            "kind = \"imap\"\n",
            "host = \"127.0.0.1\"\n",
            "port = {}\n",
            "tls = \"none\"\n",
            "read_only = false\n"
        ),
        mroot.display(),
        mock.addr().port()
    );
    let cfg =
        NnusConfig::parse_toml(&toml).map_err(|e| e.to_string())?;
    let ctx =
        make_transfer_ctx(&dir, cfg, writer.clone(), readers.clone());

    let mres = resolve_maildir_server(&ctx.runtime, "md", None)
        .map_err(|e| e.to_string())?;
    readers
        .with_reader(|r| {
            sync_maildir_server(&writer, r, &mres, None, false)
                .map_err(|e| {
                    nnus_store::StoreError::InvalidInput(
                        e.to_string(),
                    )
                })
        })
        .map_err(|e| e.to_string())?;
    let ires = resolve_imap_server(&ctx.runtime, "im", None)
        .map_err(|e| e.to_string())?;
    let im_sid = writer
        .upsert_server_config(
            "imap",
            "im",
            &ires.redacted_config_json,
        )
        .map_err(|e| e.to_string())?;
    sync_imap_active_list(&writer, im_sid, &ires, None)
        .await
        .map_err(|e| e.to_string())?;

    let md_gid = readers
        .with_reader(|r| {
            r.resolve_group_on_server("INBOX", Some("md"))
        })
        .map_err(|e| e.to_string())?
        .ok_or("md INBOX missing")?;
    let im_gid = readers
        .with_reader(|r| {
            r.resolve_group_on_server("Imported", Some("im"))
        })
        .map_err(|e| e.to_string())?
        .ok_or("im Imported missing")?;
    let rows = readers
        .with_reader(|r| r.summary_window(md_gid, 0, 10))
        .map_err(|e| e.to_string())?;
    let aid_by_subj = |needle: &str| -> Result<Aid, String> {
        rows.iter()
            .find(|r| {
                r.subject
                    .as_deref()
                    .is_some_and(|s| s.contains(needle))
            })
            .map(|r| Aid::new(r.aid))
            .ok_or_else(|| format!("missing {needle}"))
    };
    let aid_self = aid_by_subj("Self Move")?;
    let aid_del = aid_by_subj("GhostUniqueToken991")?;
    let aid_im = aid_by_subj("Cross Server Move")?;

    // 1. Self-move is a clean no-op preserving file & sync tokens.
    let self_rep =
        execute_article_move(&ctx, md_gid, &[aid_self], "md:INBOX")
            .await
            .map_err(|e| e.to_string())?;
    assert_eq!(self_rep.count, 0);
    assert!(
        mroot
            .join("cur")
            .join(format!("{base_self}:2,Sa"))
            .is_file()
    );

    // 2. Deleting a message keeps it absent from both Tantivy rebuild
    // and SQLite LIKE fallback search.
    let del_rep = execute_article_delete(&ctx, md_gid, &[aid_del])
        .await
        .map_err(|e| e.to_string())?;
    assert_eq!(del_rep.deleted, 1);

    let idx_dir = dir.join("search");
    let index = SearchIndex::open_or_create(&idx_dir)
        .map_err(|e| e.to_string())?;
    let mut body_reader = BodyResolver::new();
    let _ = readers
        .with_reader(|r| {
            index
                .rebuild_full_with_reader(r, false, &mut body_reader)
                .map_err(|e| {
                    nnus_store::StoreError::InvalidInput(
                        e.to_string(),
                    )
                })
        })
        .map_err(|e| e.to_string())?;
    let hits = readers
        .with_reader(|r| {
            index
                .search(
                    r,
                    &SearchRequest {
                        query: "GhostUniqueToken991".to_owned(),
                        mode: SearchMode::General,
                        scope: SearchScope::All,
                        limit: 10,
                        within_aids: None,
                    },
                )
                .map_err(|e| {
                    nnus_store::StoreError::InvalidInput(
                        e.to_string(),
                    )
                })
        })
        .map_err(|e| e.to_string())?;
    assert!(
        hits.aids.is_empty(),
        "deleted email resurrected in Tantivy rebuild: {:?}",
        hits.aids
    );
    let like_hits = readers
        .with_reader(|r| {
            r.like_search_fallback(
                &["GhostUniqueToken991".to_owned()],
                None,
                10,
            )
        })
        .map_err(|e| e.to_string())?;
    assert!(
        like_hits.is_empty(),
        "deleted email resurrected in LIKE fallback: {like_hits:?}"
    );

    // 3. Move Maildir -> IMAP: drain Maildir (unlinks source file!)
    // FIRST, then drain IMAP APPEND -> body must still survive!
    let mv_im =
        execute_article_move(&ctx, md_gid, &[aid_im], "im:Imported")
            .await
            .map_err(|e| e.to_string())?;
    assert_eq!(mv_im.count, 1);
    let md_drain = drain_pending_oplog(
        &ctx.runtime,
        &writer,
        &readers,
        Some(md_gid),
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(md_drain.rows_failed, 0);
    assert!(
        !mroot.join("cur").join(format!("{base_im}:2,S")).exists(),
        "source Maildir file should be unlinked before IMAP drain"
    );
    let im_drain = drain_pending_oplog(
        &ctx.runtime,
        &writer,
        &readers,
        Some(im_gid),
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(im_drain.rows_failed, 0);
    assert_eq!(im_drain.rows_completed, 1);
    assert_eq!(mock.mailbox_uids("Imported").len(), 1);

    writer.shutdown().map_err(|e| e.to_string())?;
    Ok(())
}
