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

//! Offline integration tests for read-only IMAP sync (`QRESYNC`,
//! `CONDSTORE`, `FullScan`, `FastSkip`), `UIDVALIDITY` body reuse,
//! `sflags` delta preservation, Gmail `X-GM-EXT-1`, TLS/`STARTTLS`,
//! `COMPRESS=DEFLATE`, 1-shot auth retry, and RFC 2177 `IDLE`.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use nnus_core::{
    Aid, AuthError, AuthMode, CompressMode, CredentialSource,
    Credentials, Epoch, GroupId, SecretString, ServerId, TlsMode,
};
use nnus_imap::{
    ExamineOptions, IdleOutcome, ImapConn, ImapConnectConfig,
};
use nnus_store::{
    ArticleMark, GroupKind, LEVEL_DEFAULT_SUBSCRIBED, MarkOp,
    StoreError, StoreReader, StoreReaderPool, StoreWriter,
};
use nnus_sync::{
    ImapBodyFetchRequest, ImapSyncPath, ResolvedImapServer,
    fetch_imap_bodies, sync_imap_active_list, sync_imap_mailbox,
};
use nnus_test_support::harness::secure_temp_dir;
use nnus_test_support::mock_imap::{
    MockImapConfig, MockImapMessage, MockImapServer,
};
use tokio::sync::watch;

fn uid_to_aid(
    r: &StoreReader,
    gid: GroupId,
    uid: u32,
) -> Result<Option<Aid>, StoreError> {
    let rows = r.summary_window(gid, 0, 1_000)?;
    Ok(rows
        .into_iter()
        .find(|row| row.artnum == i64::from(uid))
        .map(|row| Aid::new(row.aid)))
}

fn sample_msg(
    uid: u32,
    mid: &str,
    subject: &str,
    refs: Option<&str>,
    flags: &[&str],
    body_text: &str,
) -> MockImapMessage {
    let raw = format!(
        concat!(
            "From: Alice <alice@example.org>\r\n",
            "To: Bob <bob@example.org>\r\n",
            "Cc: Carol <carol@example.org>\r\n",
            "Date: Mon, 01 Jan 2026 12:00:00 +0000\r\n",
            "Subject: {subject}\r\n",
            "Message-ID: {mid}\r\n",
            "{refs_hdr}",
            "\r\n",
            "{body_text}\r\n"
        ),
        subject = subject,
        mid = mid,
        refs_hdr = refs
            .map(|r| format!("References: {r}\r\n"))
            .unwrap_or_default(),
        body_text = body_text,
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
        cc: vec![(
            "Carol".to_owned(),
            "carol".to_owned(),
            "example.org".to_owned(),
        )],
        message_id: mid.to_owned(),
        in_reply_to: refs.map(str::to_owned),
        references: refs.map(str::to_owned),
        raw_body: raw.into_bytes(),
        flags: flags.iter().map(|s| (*s).to_owned()).collect(),
        modseq: 1,
        gm_msgid: None,
        gm_labels: Vec::new(),
    }
}

fn plain_resolved(
    name: &str,
    port: u16,
    compress: CompressMode,
) -> ResolvedImapServer {
    ResolvedImapServer {
        server_name: name.to_owned(),
        connect: ImapConnectConfig {
            server_name: name.to_owned(),
            host: "127.0.0.1".to_owned(),
            port,
            tls: TlsMode::None,
            compress,
            allow_insecure_auth: false,
            auth_mode: AuthMode::Proactive,
            io_timeout: Duration::from_secs(10),
            custom_roots: None,
        },
        auth: None,
        redacted_config_json: format!(
            concat!(
                "{{\"kind\":\"imap\",\"host\":\"127.0.0.1\",",
                "\"port\":{port},\"tls\":\"none\"}}"
            ),
            port = port
        ),
        max_conns: 2,
        idle_timeout: Duration::from_secs(60),
        overview_depth: 0,
        idle: true,
        idle_mailboxes: vec!["INBOX".to_owned()],
        idle_renew_secs: 600,
        read_only: false,
    }
}

fn assert_strictly_readonly_verbs(verbs: &[String]) {
    let forbidden = [
        "SELECT", "STORE", "COPY", "MOVE", "APPEND", "EXPUNGE",
        "CREATE", "DELETE", "RENAME",
    ];
    for v in verbs {
        let up = v.to_ascii_uppercase();
        assert!(
            !forbidden.iter().any(|bad| up == *bad),
            "forbidden mutating IMAP verb sent: {v}"
        );
    }
}

async fn run_three_path_case(
    tag: &str,
    cfg: MockImapConfig,
    expected_inc: ImapSyncPath,
) -> Result<(), String> {
    let dir = secure_temp_dir("imap-path", tag)?;
    let db = dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let readers = StoreReaderPool::new(&db, 4);

    let mock = MockImapServer::spawn(cfg)
        .await
        .map_err(|e| e.to_string())?;
    mock.push_message(
        "INBOX",
        sample_msg(
            1,
            "<root@path.test>",
            "Thread root",
            None,
            &[],
            "Root body",
        ),
    );
    mock.push_message(
        "INBOX",
        sample_msg(
            2,
            "<child@path.test>",
            "Re: Thread root",
            Some("<root@path.test>"),
            &["$Project"],
            "Reply body",
        ),
    );
    mock.push_message(
        "INBOX",
        sample_msg(
            3,
            "<vanish@path.test>",
            "Will vanish",
            None,
            &[],
            "Vanish body",
        ),
    );

    let resolved =
        plain_resolved(tag, mock.addr().port(), CompressMode::Auto);
    let sid = writer
        .upsert_server_config(
            "imap",
            tag,
            &resolved.redacted_config_json,
        )
        .map_err(|e| e.to_string())?;
    let discovered =
        sync_imap_active_list(&writer, sid, &resolved, None)
            .await
            .map_err(|e| e.to_string())?;
    assert!(discovered >= 1);

    let gid = readers
        .with_reader(|r| r.resolve_group("INBOX"))
        .map_err(|e| e.to_string())?
        .ok_or("INBOX not discovered")?;
    writer
        .set_group_level(gid, LEVEL_DEFAULT_SUBSCRIBED)
        .map_err(|e| e.to_string())?;

    // 1. Initial sync populates 3 messages, ENVELOPE extra, JWZ
    //    parent/root link, and custom keyword `$Project`.
    let rep1 = sync_imap_mailbox(
        &writer, &readers, &resolved, None, gid, "INBOX", None,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(rep1.added, 3);
    assert!(rep1.strictly_readonly);

    let aid1 = readers
        .with_reader(|r| {
            let st =
                r.imap_group_sync_state(gid)?.ok_or_else(|| {
                    StoreError::NotFound("state".into())
                })?;
            let a1 = uid_to_aid(r, gid, 1)?.ok_or_else(|| {
                StoreError::NotFound("uid 1".into())
            })?;
            let a2 = uid_to_aid(r, gid, 2)?.ok_or_else(|| {
                StoreError::NotFound("uid 2".into())
            })?;
            let rec2 = r.article_record(a2)?.ok_or_else(|| {
                StoreError::NotFound("rec 2".into())
            })?;
            assert_eq!(
                rec2.parent,
                Some(a1.get()),
                "JWZ References stitch must link child -> root"
            );
            assert_eq!(rec2.root, Some(a1.get()));
            let extra = rec2.extra.unwrap_or_default();
            assert!(
                extra.contains("bob@example.org")
                    && extra.contains("carol@example.org"),
                "ENVELOPE To/Cc missing from extra: {extra}"
            );
            let kws = r.group_article_keywords(gid, st.epoch, 2)?;
            assert!(
                kws.iter().any(|k| k == "$Project"),
                "missing $Project keyword: {kws:?}"
            );
            Ok(a1)
        })
        .map_err(|e| e.to_string())?;

    // 2. User reads UID 1 locally in nnus (read-only phase does NOT
    //    write \Seen back to server).
    writer
        .apply_marks(gid, vec![1], MarkOp::Read)
        .map_err(|e| e.to_string())?;

    // 3. No server change -> FastSkip on QRESYNC/CONDSTORE.
    if expected_inc != ImapSyncPath::FullScan {
        let skip = sync_imap_mailbox(
            &writer, &readers, &resolved, None, gid, "INBOX", None,
        )
        .await
        .map_err(|e| e.to_string())?;
        assert_eq!(skip.path, ImapSyncPath::FastSkip);
        assert_eq!(skip.added, 0);
    }

    // 4. Server mutates UID 2 (\Flagged + $Urgent), expunges UID 3,
    //    and delivers UID 4.
    mock.set_flags(
        "INBOX",
        2,
        vec![
            "\\Flagged".to_owned(),
            "$Project".to_owned(),
            "$Urgent".to_owned(),
        ],
        None,
    );
    mock.expunge_uid("INBOX", 3);
    mock.push_message(
        "INBOX",
        sample_msg(
            4,
            "<new4@path.test>",
            "Fresh arrival",
            None,
            &["\\Seen"],
            "New body",
        ),
    );

    let rep2 = sync_imap_mailbox(
        &writer, &readers, &resolved, None, gid, "INBOX", None,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(
        rep2.path, expected_inc,
        "expected {expected_inc:?}, got {:?}",
        rep2.path
    );
    assert_eq!(rep2.added, 1);
    assert_eq!(rep2.vanished, 1);
    assert!(rep2.flags_updated >= 1);
    assert!(rep2.strictly_readonly);

    // Verify local Read mark on UID 1 did NOT regress, UID 2 got
    // Ticked + $Urgent, UID 3 vanished, and UID 4 arrived Read.
    readers
        .with_reader(|r| {
            let st =
                r.imap_group_sync_state(gid)?.ok_or_else(|| {
                    StoreError::NotFound("state".into())
                })?;
            let (_, read_bm) =
                r.group_mark_bitmap(gid, ArticleMark::Read)?;
            let (_, tick_bm) =
                r.group_mark_bitmap(gid, ArticleMark::Ticked)?;
            assert!(
                read_bm.contains(1),
                "UID 1 local Read mark regressed on rescan!"
            );
            assert!(
                read_bm.contains(4),
                "UID 4 server \\Seen not applied"
            );
            assert!(
                tick_bm.contains(2),
                "UID 2 server \\Flagged delta not applied"
            );
            assert!(
                uid_to_aid(r, gid, 3)?.is_none(),
                "UID 3 must be removed after VANISHED/expunge"
            );
            let kws = r.group_article_keywords(gid, st.epoch, 2)?;
            assert!(kws.iter().any(|k| k == "$Urgent"));
            assert!(r.article_record(aid1)?.is_some());
            Ok(())
        })
        .map_err(|e| e.to_string())?;

    assert_strictly_readonly_verbs(&mock.recorded_verbs());
    writer.shutdown().map_err(|e| e.to_string())?;
    Ok(())
}

#[tokio::test]
async fn imap_qresync_condstore_and_fullscan_paths_with_sflags_delta()
-> Result<(), String> {
    run_three_path_case(
        "qresync",
        MockImapConfig {
            qresync: true,
            condstore: true,
            ..Default::default()
        },
        ImapSyncPath::Qresync,
    )
    .await?;

    run_three_path_case(
        "condstore",
        MockImapConfig {
            qresync: false,
            condstore: true,
            ..Default::default()
        },
        ImapSyncPath::Condstore,
    )
    .await?;

    run_three_path_case(
        "fullscan",
        MockImapConfig {
            qresync: false,
            condstore: false,
            ..Default::default()
        },
        ImapSyncPath::FullScan,
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn imap_uidvalidity_reset_reuses_bodies_and_migrates_marks()
-> Result<(), String> {
    let dir = secure_temp_dir("imap-uidv", "reset")?;
    let db = dir.join("meta.sqlite");
    let cache_dir = dir.join("cache");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let readers = StoreReaderPool::new(&db, 4);

    let mock = MockImapServer::spawn(MockImapConfig::default())
        .await
        .map_err(|e| e.to_string())?;
    for i in 1..=3u32 {
        mock.push_message(
            "INBOX",
            sample_msg(
                i,
                &format!("<uidv-{i}@example.org>"),
                &format!("Msg {i}"),
                None,
                &[],
                &format!("Unique body payload {i}"),
            ),
        );
    }

    let resolved =
        plain_resolved("uidv", mock.addr().port(), CompressMode::Off);
    let sid = writer
        .upsert_server_config(
            "imap",
            "uidv",
            &resolved.redacted_config_json,
        )
        .map_err(|e| e.to_string())?;
    let gid = writer
        .ensure_group(sid, "INBOX", GroupKind::Mailbox as i64)
        .map_err(|e| e.to_string())?;

    let rep1 = sync_imap_mailbox(
        &writer, &readers, &resolved, None, gid, "INBOX", None,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(rep1.added, 3);
    assert_eq!(rep1.uidvalidity, 100);

    // Download all 3 bodies into .nnpk Pool::Cache via BODY.PEEK[].
    let aids = readers
        .with_reader(|r| {
            let mut out = Vec::new();
            for u in 1..=3 {
                if let Some(a) = uid_to_aid(r, gid, u)? {
                    out.push(a);
                }
            }
            Ok(out)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(aids.len(), 3);

    let fetch_rep = fetch_imap_bodies(
        &writer,
        &readers,
        &resolved,
        None,
        &ImapBodyFetchRequest {
            group_id: gid,
            mailbox: "INBOX",
            aids: &aids,
            cache_dir: &cache_dir,
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(fetch_rep.fetched, 3);

    // Mark UID 1 Read and UID 2 Ticked locally.
    writer
        .apply_marks(gid, vec![1], MarkOp::Read)
        .map_err(|e| e.to_string())?;
    writer
        .apply_marks(gid, vec![2], MarkOp::Tick)
        .map_err(|e| e.to_string())?;

    // Reset UIDVALIDITY from 100 -> 200 with UIDs shifted to 11..13.
    mock.reset_uidvalidity("INBOX", 200, 10);

    let rep2 = sync_imap_mailbox(
        &writer, &readers, &resolved, None, gid, "INBOX", None,
    )
    .await
    .map_err(|e| e.to_string())?;
    assert_eq!(rep2.path, ImapSyncPath::UidvalidityReset);
    assert_eq!(rep2.uidvalidity, 200);
    assert_eq!(rep2.rematched_articles, 3);
    assert_eq!(
        rep2.bodies_reused, 3,
        "all 3 cached .nnpk bodies must be reused without redownload"
    );

    // Verify old AIDs, cached locs, and migrated mark bitmaps!
    readers
        .with_reader(|r| {
            let st =
                r.imap_group_sync_state(gid)?.ok_or_else(|| {
                    StoreError::NotFound("state".into())
                })?;
            assert_eq!(st.epoch, Epoch::new(200));
            for (idx, new_uid) in [11u32, 12, 13].iter().enumerate() {
                let mapped = uid_to_aid(r, gid, *new_uid)?
                    .ok_or_else(|| {
                        StoreError::NotFound(
                            "missing remapped uid".into(),
                        )
                    })?;
                assert_eq!(mapped, aids[idx]);
                let rec =
                    r.article_record(mapped)?.ok_or_else(|| {
                        StoreError::NotFound("missing rec".into())
                    })?;
                assert!(
                    rec.loc.is_some(),
                    "body loc must survive UIDVALIDITY reset"
                );
            }
            let (_, read_bm) =
                r.group_mark_bitmap(gid, ArticleMark::Read)?;
            let (_, tick_bm) =
                r.group_mark_bitmap(gid, ArticleMark::Ticked)?;
            assert!(
                read_bm.contains(11),
                "Read mark must migrate 1 -> 11"
            );
            assert!(
                tick_bm.contains(12),
                "Ticked mark must migrate 2 -> 12"
            );
            Ok(())
        })
        .map_err(|e| e.to_string())?;

    assert_strictly_readonly_verbs(&mock.recorded_verbs());
    writer.shutdown().map_err(|e| e.to_string())?;
    Ok(())
}

#[tokio::test]
async fn imap_gmail_extensions_dedup_labels_and_all_mail_preference()
-> Result<(), String> {
    let dir = secure_temp_dir("imap-gmail", "ext")?;
    let db = dir.join("meta.sqlite");
    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let readers = StoreReaderPool::new(&db, 4);

    let mock = MockImapServer::spawn(MockImapConfig {
        gmail_ext: true,
        ..Default::default()
    })
    .await
    .map_err(|e| e.to_string())?;
    mock.add_mailbox("[Gmail]/All Mail", 300, Some("\\All"), false);

    // Same Gmail message in both INBOX and [Gmail]/All Mail.
    let mut shared = sample_msg(
        1,
        "<shared@gmail.test>",
        "Shared Gmail message",
        None,
        &[],
        "Shared body",
    );
    shared.gm_msgid = Some(9001);
    shared.gm_labels =
        vec!["\\Inbox".to_owned(), "Projects/Nnus".to_owned()];
    mock.push_message("INBOX", shared.clone());
    shared.uid = 50;
    mock.push_message("[Gmail]/All Mail", shared);

    // Two distinct Gmail messages with colliding broken Message-ID.
    let mut dup_a = sample_msg(
        2,
        "<broken-dup@gmail.test>",
        "Dup A",
        None,
        &[],
        "Body A",
    );
    dup_a.gm_msgid = Some(9002);
    let mut dup_b = sample_msg(
        3,
        "<broken-dup@gmail.test>",
        "Dup B",
        None,
        &[],
        "Body B",
    );
    dup_b.gm_msgid = Some(9003);

    // Missing RFC Message-ID with X-GM-MSGID fallback.
    let mut no_mid =
        sample_msg(4, "", "No MID", None, &[], "Body no mid");
    no_mid.gm_msgid = Some(9004);

    mock.push_message("INBOX", dup_a);
    mock.push_message("INBOX", dup_b);
    mock.push_message("INBOX", no_mid);

    let resolved = plain_resolved(
        "gmail",
        mock.addr().port(),
        CompressMode::Off,
    );
    let sid = writer
        .upsert_server_config(
            "imap",
            "gmail",
            &resolved.redacted_config_json,
        )
        .map_err(|e| e.to_string())?;
    sync_imap_active_list(&writer, sid, &resolved, None)
        .await
        .map_err(|e| e.to_string())?;

    let gid_inbox = readers
        .with_reader(|r| r.resolve_group("INBOX"))
        .map_err(|e| e.to_string())?
        .ok_or("INBOX missing")?;
    let gid_all = readers
        .with_reader(|r| r.resolve_group("[Gmail]/All Mail"))
        .map_err(|e| e.to_string())?
        .ok_or("[Gmail]/All Mail missing")?;
    writer
        .set_group_level(gid_inbox, LEVEL_DEFAULT_SUBSCRIBED)
        .map_err(|e| e.to_string())?;
    writer
        .set_group_level(gid_all, LEVEL_DEFAULT_SUBSCRIBED)
        .map_err(|e| e.to_string())?;

    sync_imap_mailbox(
        &writer, &readers, &resolved, None, gid_inbox, "INBOX", None,
    )
    .await
    .map_err(|e| e.to_string())?;
    sync_imap_mailbox(
        &writer,
        &readers,
        &resolved,
        None,
        gid_all,
        "[Gmail]/All Mail",
        None,
    )
    .await
    .map_err(|e| e.to_string())?;

    readers
        .with_reader(|r| {
            let a_inbox =
                uid_to_aid(r, gid_inbox, 1)?.ok_or_else(|| {
                    StoreError::NotFound("inbox 1".into())
                })?;
            let a_all =
                uid_to_aid(r, gid_all, 50)?.ok_or_else(|| {
                    StoreError::NotFound("all 50".into())
                })?;
            assert_eq!(
                a_inbox, a_all,
                "same X-GM-MSGID across folders must deduplicate"
            );

            // Preferred fetch location selects [Gmail]/All Mail.
            let loc = r
                .article_imap_location(a_inbox)?
                .ok_or_else(|| StoreError::NotFound("loc".into()))?;
            assert_eq!(loc.group_name, "[Gmail]/All Mail");
            assert_eq!(loc.uid, 50);

            // Gmail labels stored as keywords.
            let kws = r.group_article_keywords(
                gid_inbox,
                Epoch::new(100),
                1,
            )?;
            assert!(
                kws.iter().any(|k| k == "Projects/Nnus"),
                "missing Gmail label keyword: {kws:?}"
            );

            // Colliding Message-IDs with distinct gm_msgid stay
            // distinct articles, and empty Message-ID gets synthetic
            // gm-9004@gmail.nnus.invalid.
            let a_dup_a =
                uid_to_aid(r, gid_inbox, 2)?.ok_or_else(|| {
                    StoreError::NotFound("dup a".into())
                })?;
            let a_dup_b =
                uid_to_aid(r, gid_inbox, 3)?.ok_or_else(|| {
                    StoreError::NotFound("dup b".into())
                })?;
            let a_no_mid =
                uid_to_aid(r, gid_inbox, 4)?.ok_or_else(|| {
                    StoreError::NotFound("nomid".into())
                })?;
            assert_ne!(a_dup_a, a_dup_b);
            let rec_nomid =
                r.article_record(a_no_mid)?.ok_or_else(|| {
                    StoreError::NotFound("rec nomid".into())
                })?;
            assert!(
                rec_nomid.mid.contains("gm-9004@gmail.nnus.invalid"),
                "unexpected synthetic mid: {}",
                rec_nomid.mid
            );
            Ok(())
        })
        .map_err(|e| e.to_string())?;

    writer.shutdown().map_err(|e| e.to_string())?;
    Ok(())
}

#[derive(Debug)]
struct StubCredSource {
    gen_ctr: AtomicUsize,
    invalidations: AtomicUsize,
}

impl CredentialSource for StubCredSource {
    fn resolve<'a>(
        &'a self,
        _server: &'a str,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Credentials, AuthError>>
                + Send
                + 'a,
        >,
    > {
        let g = self.gen_ctr.load(Ordering::SeqCst) as u64;
        Box::pin(async move {
            Ok::<Credentials, AuthError>(Credentials::new(
                "imapuser".to_owned(),
                SecretString::new("s3cr3t-pass".to_owned()),
                g,
            ))
        })
    }

    fn invalidate<'a>(
        &'a self,
        _server: &'a str,
        _failed_generation: u64,
    ) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        self.invalidations.fetch_add(1, Ordering::SeqCst);
        self.gen_ctr.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {})
    }
}

#[tokio::test]
async fn imap_tls_starttls_compress_auth_retry_and_idle_wakeup()
-> Result<(), String> {
    // 1. Implicit TLS + COMPRESS=DEFLATE + auth with fail_first_auth
    //    (proves 1-shot credential cache invalidation + retry).
    let mock_tls = MockImapServer::spawn(MockImapConfig {
        implicit_tls: true,
        compress_deflate: true,
        require_auth: Some((
            "imapuser".to_owned(),
            "s3cr3t-pass".to_owned(),
        )),
        fail_first_auth: true,
        ..Default::default()
    })
    .await
    .map_err(|e| e.to_string())?;
    let ca = mock_tls.ca_cert().ok_or("missing mock TLS cert")?;
    let creds = Arc::new(StubCredSource {
        gen_ctr: AtomicUsize::new(1),
        invalidations: AtomicUsize::new(0),
    });
    let cfg_tls = ImapConnectConfig {
        server_name: "tls-mock".to_owned(),
        host: "localhost".to_owned(),
        port: mock_tls.addr().port(),
        tls: TlsMode::Implicit,
        compress: CompressMode::Auto,
        allow_insecure_auth: false,
        auth_mode: AuthMode::Proactive,
        io_timeout: Duration::from_secs(10),
        custom_roots: Some(vec![ca]),
    };
    let conn = ImapConn::connect_readonly_configured(
        cfg_tls,
        Some(creds.clone()),
    )
    .await
    .map_err(|e| e.to_string())?;
    assert!(conn.is_authenticated());
    assert!(conn.is_compressed());
    assert!(conn.is_tls());
    assert_eq!(mock_tls.auth_attempts(), 2);
    assert_eq!(creds.invalidations.load(Ordering::SeqCst), 1);
    conn.logout().await.map_err(|e| e.to_string())?;

    // 2. STARTTLS upgrade with custom CA cert.
    let mock_stls = MockImapServer::spawn(MockImapConfig {
        starttls: true,
        compress_deflate: false,
        ..Default::default()
    })
    .await
    .map_err(|e| e.to_string())?;
    let ca2 = mock_stls.ca_cert().ok_or("missing STARTTLS cert")?;
    let cfg_stls = ImapConnectConfig {
        server_name: "stls-mock".to_owned(),
        host: "localhost".to_owned(),
        port: mock_stls.addr().port(),
        tls: TlsMode::Starttls,
        compress: CompressMode::Off,
        allow_insecure_auth: false,
        auth_mode: AuthMode::Proactive,
        io_timeout: Duration::from_secs(10),
        custom_roots: Some(vec![ca2]),
    };
    let conn2 = ImapConn::connect_readonly_configured(cfg_stls, None)
        .await
        .map_err(|e| e.to_string())?;
    assert!(conn2.is_tls());
    conn2.logout().await.map_err(|e| e.to_string())?;

    // 3. RFC 2177 IDLE wakeup on live incoming mail + cancellation.
    let mock_idle = MockImapServer::spawn(MockImapConfig::default())
        .await
        .map_err(|e| e.to_string())?;
    let cfg_idle = ImapConnectConfig {
        server_name: "idle-mock".to_owned(),
        host: "127.0.0.1".to_owned(),
        port: mock_idle.addr().port(),
        tls: TlsMode::None,
        compress: CompressMode::Auto,
        allow_insecure_auth: false,
        auth_mode: AuthMode::Proactive,
        io_timeout: Duration::from_secs(10),
        custom_roots: None,
    };
    let mut iconn =
        ImapConn::connect_readonly_configured(cfg_idle, None)
            .await
            .map_err(|e| e.to_string())?;
    let _ = iconn
        .examine("INBOX", &ExamineOptions::default())
        .await
        .map_err(|e| e.to_string())?;

    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let mut cancel_rx1 = cancel_rx.clone();
    let t0 = Instant::now();
    let push_fut = async {
        tokio::time::sleep(Duration::from_millis(60)).await;
        mock_idle.push_message(
            "INBOX",
            sample_msg(
                1,
                "<idle1@example.org>",
                "Pushed via IDLE",
                None,
                &[],
                "Live push",
            ),
        );
    };
    let (idle_res, _) = tokio::join!(
        iconn.idle(Duration::from_secs(5), &mut cancel_rx1),
        push_fut
    );
    let outcome = idle_res.map_err(|e| e.to_string())?;
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "IDLE wakeup took too long: {:?}",
        t0.elapsed()
    );
    match outcome {
        IdleOutcome::Exists(n) => {
            assert!(n >= 1);
        }
        other => {
            return Err(format!("expected Exists, got {other:?}"));
        }
    }

    // Verify watch cancellation exits IDLE cleanly.
    let cancel_fut = async {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let _ = cancel_tx.send(true);
    };
    let (cancel_res, _) = tokio::join!(
        iconn.idle(Duration::from_secs(5), &mut cancel_rx),
        cancel_fut
    );
    assert_eq!(
        cancel_res.map_err(|e| e.to_string())?,
        IdleOutcome::Cancelled
    );
    iconn.logout().await.map_err(|e| e.to_string())?;
    let _ = (ServerId::new(1), GroupId::new(1));
    Ok(())
}
