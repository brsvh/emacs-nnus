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

//! Engine integration tests for RSS/Atom/JSON Feed HTTP polling,
//! HTML `<link rel="alternate">` discovery, conditional `304`,
//! `301` URL update, SSRF redirect blocking, `article_rev`
//! revisions, vanished-entry retention, OPML Topics, and concurrent
//! batch polling.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use nnus_core::GroupId;
use nnus_feed::{FeedError, FeedHttpClient};
use nnus_store::{
    MarkAction, StoreReader, StoreReaderPool, StoreWriter,
    XFLAG_HAS_REVISIONS,
};
use nnus_sync::{
    AddFeedOptions, OpmlImportOptions, SyncError,
    export_opml_from_store, import_opml_to_store,
    parse_feed_group_params, poll_feed_group, poll_feeds_concurrent,
    register_feed_group,
};
use nnus_test_support::harness::secure_temp_dir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

struct MockState {
    atom_version: AtomicUsize,
}

async fn spawn_mock_feed_http(
    state: Arc<MockState>,
) -> std::io::Result<std::net::SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let st = Arc::clone(&state);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let path = first_line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("/");
                let inm = req.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("if-none-match")
                        .then(|| v.trim().to_owned())
                });

                let resp =
                    build_mock_response(path, inm.as_deref(), &st);
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });
    Ok(addr)
}

fn build_mock_response(
    path: &str,
    inm: Option<&str>,
    st: &MockState,
) -> String {
    match path {
        "/" => {
            let html = concat!(
                "<!doctype html><html><head>",
                "<link rel=\"alternate\" ",
                "type=\"application/rss+xml\" ",
                "href=\"file:///etc/passwd\">",
                "<link rel=\"alternate\" ",
                "type=\"application/atom+xml\" ",
                "title=\"Blog Atom\" href=\"/atom.xml\">",
                "</head><body><h1>Blog</h1></body></html>"
            );
            format!(
                concat!(
                    "HTTP/1.1 200 OK\r\n",
                    "Content-Type: text/html; charset=utf-8\r\n",
                    "Content-Length: {0}\r\n\r\n{1}"
                ),
                html.len(),
                html
            )
        }
        "/atom.xml" => {
            let ver = st.atom_version.load(Ordering::Acquire);
            let etag = format!("\"atom-v{ver}\"");
            if inm == Some(etag.as_str()) {
                return format!(
                    concat!(
                        "HTTP/1.1 304 Not Modified\r\n",
                        "ETag: {0}\r\n",
                        "Cache-Control: max-age=1800\r\n\r\n"
                    ),
                    etag
                );
            }
            let body = if ver == 1 {
                concat!(
                    "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
                    "<feed xmlns=\"http://www.w3.org/2005/Atom\">",
                    "<title>Emacs News</title>",
                    "<subtitle>Daily updates</subtitle>",
                    "<id>urn:uuid:emacs-news</id>",
                    "<updated>2026-01-01T00:00:00Z</updated>",
                    "<entry><title>Item One</title>",
                    "<id>guid-1</id>",
                    "<author><name>Alice</name></author>",
                    "<link href=\"https://blog.example/1\"/>",
                    "<updated>2026-01-01T01:00:00Z</updated>",
                    "<content type=\"html\">",
                    "&lt;p&gt;Version one body&lt;/p&gt;",
                    "</content></entry>",
                    "<entry><title>Item Two</title>",
                    "<id>guid-2</id>",
                    "<updated>2026-01-01T02:00:00Z</updated>",
                    "<content type=\"html\">",
                    "&lt;p&gt;Will roll off remote&lt;/p&gt;",
                    "</content></entry>",
                    "</feed>"
                )
            } else {
                concat!(
                    "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
                    "<feed xmlns=\"http://www.w3.org/2005/Atom\">",
                    "<title>Emacs News</title>",
                    "<id>urn:uuid:emacs-news</id>",
                    "<updated>2026-01-02T00:00:00Z</updated>",
                    "<entry><title>Item One Revised</title>",
                    "<id>guid-1</id>",
                    "<author><name>Alice</name></author>",
                    "<link href=\"https://blog.example/1\"/>",
                    "<updated>2026-01-02T01:00:00Z</updated>",
                    "<content type=\"html\">",
                    "&lt;p&gt;Version two edited body&lt;/p&gt;",
                    "</content></entry>",
                    "<entry><title>Item Three</title>",
                    "<id>guid-3</id>",
                    "<updated>2026-01-02T02:00:00Z</updated>",
                    "<content type=\"html\">",
                    "&lt;p&gt;Brand new post&lt;/p&gt;",
                    "</content></entry>",
                    "</feed>"
                )
            };
            format!(
                concat!(
                    "HTTP/1.1 200 OK\r\n",
                    "Content-Type: application/atom+xml\r\n",
                    "ETag: {0}\r\n",
                    "Content-Length: {1}\r\n\r\n{2}"
                ),
                etag,
                body.len(),
                body
            )
        }
        "/old-rss" => concat!(
            "HTTP/1.1 301 Moved Permanently\r\n",
            "Location: /rss.xml\r\n",
            "Content-Length: 0\r\n\r\n"
        )
        .to_owned(),
        "/rss.xml" => {
            let body = concat!(
                "<?xml version=\"1.0\"?>",
                "<rss version=\"2.0\"><channel>",
                "<title>Redirected RSS</title>",
                "<item><guid>r-1</guid><title>RSS Post</title>",
                "<description>Hello RSS</description></item>",
                "</channel></rss>"
            );
            format!(
                concat!(
                    "HTTP/1.1 200 OK\r\n",
                    "Content-Type: application/rss+xml\r\n",
                    "Content-Length: {0}\r\n\r\n{1}"
                ),
                body.len(),
                body
            )
        }
        "/evil-redir" => concat!(
            "HTTP/1.1 302 Found\r\n",
            "Location: file:///etc/passwd\r\n",
            "Content-Length: 0\r\n\r\n"
        )
        .to_owned(),
        other if other.starts_with("/multi/") => {
            let id = other.trim_start_matches("/multi/");
            let etag = format!("\"m-{id}\"");
            if inm == Some(etag.as_str()) {
                return format!(
                    concat!(
                        "HTTP/1.1 304 Not Modified\r\n",
                        "ETag: {0}\r\n\r\n"
                    ),
                    etag
                );
            }
            let body = format!(
                concat!(
                    "{{\"version\":",
                    "\"https://jsonfeed.org/version/1.1\",",
                    "\"title\":\"Feed {0}\",\"items\":[",
                    "{{\"id\":\"i-{0}\",\"title\":\"Post {0}\",",
                    "\"content_text\":\"Body {0}\"}}]}}"
                ),
                id
            );
            format!(
                concat!(
                    "HTTP/1.1 200 OK\r\n",
                    "Content-Type: application/feed+json\r\n",
                    "ETag: {0}\r\n",
                    "Content-Length: {1}\r\n\r\n{2}"
                ),
                etag,
                body.len(),
                body
            )
        }
        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"
            .to_owned(),
    }
}

#[tokio::test]
async fn feed_discovery_304_revisions_ssrf_opml_and_concurrent_poll()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = secure_temp_dir("feed-sync", "engine")?;
    let db = dir.join("meta.sqlite");
    let cache = dir.join("cache");
    let writer = StoreWriter::open(&db)?;
    let pool = StoreReaderPool::new(&db, 4);
    let reader = StoreReader::open(&db)?;

    let mock_state = Arc::new(MockState {
        atom_version: AtomicUsize::new(1),
    });
    let addr = spawn_mock_feed_http(Arc::clone(&mock_state)).await?;
    let client = FeedHttpClient::with_test_policy(true, None);

    // 1. HTML auto-discovery from homepage URL (must ignore file://
    //    link and adopt discovered <title>).
    let reg = register_feed_group(
        &writer,
        &reader,
        &AddFeedOptions {
            url: format!("http://{addr}/"),
            name: None,
            html_url: None,
            interval_secs: None,
            level: None,
            topic_path: vec!["Tech".to_owned(), "Emacs".to_owned()],
            refresh_unread_on_update: false,
        },
    )?;
    let r1 = poll_feed_group(
        &writer,
        &pool,
        &client,
        &cache,
        reg.group_id,
        true,
    )
    .await?;
    assert_eq!(r1.name, "Emacs News");
    assert_eq!(r1.url, format!("http://{addr}/atom.xml"));
    assert_eq!(r1.added, 2);
    assert_eq!(r1.unread, 2);

    // 2. Conditional GET 304 Not Modified on unchanged feed.
    let r_304 = poll_feed_group(
        &writer,
        &pool,
        &client,
        &cache,
        reg.group_id,
        true,
    )
    .await?;
    assert!(r_304.not_modified);
    assert_eq!(r_304.http_status, Some(304));

    // Mark guid-1 as Read before v2 edit arrives.
    let items_v1 = reader.feed_items_for_group(reg.group_id)?;
    let item1 = items_v1
        .iter()
        .find(|i| i.guid == "guid-1")
        .ok_or("missing guid-1")?;
    let _ = writer.apply_mark_batch(
        reg.group_id,
        vec![u32::try_from(item1.aid.get())?],
        MarkAction::Read,
    )?;

    // 3. v2 edits guid-1, drops guid-2, adds guid-3.
    mock_state.atom_version.store(2, Ordering::Release);
    let r2 = poll_feed_group(
        &writer,
        &pool,
        &client,
        &cache,
        reg.group_id,
        true,
    )
    .await?;
    assert_eq!(r2.added, 1);
    assert_eq!(r2.updated, 1);
    // guid-1 kept Read, guid-2 retained unread, guid-3 new unread.
    assert_eq!(r2.unread, 2);
    assert_eq!(r2.total, 3);
    let revs = reader.article_revisions(item1.aid)?;
    assert_eq!(revs.len(), 2);
    let loc_row = reader.article_locs(&[item1.aid])?;
    assert_ne!(loc_row[0].xflags & XFLAG_HAS_REVISIONS, 0);

    // 4. 301 permanent redirect updates stored group_info.params URL.
    let reg_301 = register_feed_group(
        &writer,
        &reader,
        &AddFeedOptions {
            url: format!("http://{addr}/old-rss"),
            name: None,
            html_url: None,
            interval_secs: None,
            level: None,
            topic_path: Vec::new(),
            refresh_unread_on_update: false,
        },
    )?;
    let r_301 = poll_feed_group(
        &writer,
        &pool,
        &client,
        &cache,
        reg_301.group_id,
        true,
    )
    .await?;
    assert_eq!(r_301.added, 1);
    let meta_301 = reader
        .group_view_meta(reg_301.group_id)?
        .ok_or("missing 301 group")?;
    let params_301 =
        parse_feed_group_params(meta_301.group_params.as_deref())
            .ok_or("missing params")?;
    assert_eq!(params_301.url, format!("http://{addr}/rss.xml"));

    // 5. Redirect to file:// MUST be blocked by SSRF guard.
    let reg_evil = register_feed_group(
        &writer,
        &reader,
        &AddFeedOptions {
            url: format!("http://{addr}/evil-redir"),
            name: Some("evil".to_owned()),
            html_url: None,
            interval_secs: None,
            level: None,
            topic_path: Vec::new(),
            refresh_unread_on_update: false,
        },
    )?;
    let evil_res = poll_feed_group(
        &writer,
        &pool,
        &client,
        &cache,
        reg_evil.group_id,
        true,
    )
    .await;
    assert!(matches!(
        evil_res,
        Err(SyncError::Feed(FeedError::SsrfBlocked(_)))
    ));

    // 6. OPML export + re-import preserves Topic hierarchy.
    let opml_xml = export_opml_from_store(&reader, "Test OPML")?;
    assert!(opml_xml.contains("Tech"));
    assert!(opml_xml.contains("Emacs"));
    assert!(opml_xml.contains("/atom.xml"));
    let opml_rep = import_opml_to_store(
        &writer,
        &reader,
        opml_xml.as_bytes(),
        &OpmlImportOptions::default(),
    )?;
    assert_eq!(opml_rep.added, 0);
    assert!(opml_rep.updated >= 2);

    // 7. Concurrent poll of 20 JSON Feeds + immediate 304 pass.
    let mut multi_gids: Vec<GroupId> = Vec::with_capacity(20);
    for i in 0..20 {
        let m = register_feed_group(
            &writer,
            &reader,
            &AddFeedOptions {
                url: format!("http://{addr}/multi/{i}"),
                name: Some(format!("multi-{i}")),
                html_url: None,
                interval_secs: None,
                level: None,
                topic_path: Vec::new(),
                refresh_unread_on_update: false,
            },
        )?;
        multi_gids.push(m.group_id);
    }
    let first = poll_feeds_concurrent(
        &writer,
        &pool,
        &client,
        &cache,
        &multi_gids,
        true,
        16,
    )
    .await;
    assert_eq!(first.len(), 20);
    assert!(
        first.iter().all(|r| r.as_ref().is_ok_and(|x| x.added == 1))
    );
    let second = poll_feeds_concurrent(
        &writer,
        &pool,
        &client,
        &cache,
        &multi_gids,
        true,
        16,
    )
    .await;
    assert!(
        second
            .iter()
            .all(|r| r.as_ref().is_ok_and(|x| x.not_modified))
    );

    let verify = reader.verify()?;
    assert!(verify.ok, "verify errors: {:?}", verify.errors);
    drop(reader);
    writer.shutdown()?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[tokio::test]
#[ignore = "release performance benchmark: 100-feed incremental poll"]
async fn bench_100_feeds_incremental_poll()
-> Result<(), Box<dyn std::error::Error>> {
    use std::time::Instant;

    let dir = secure_temp_dir("feed-bench", "100feeds")?;
    let db = dir.join("meta.sqlite");
    let cache = dir.join("cache");
    let writer = StoreWriter::open(&db)?;
    let pool = StoreReaderPool::new(&db, 8);
    let reader = StoreReader::open(&db)?;

    let round = Arc::new(AtomicUsize::new(1));
    let round_srv = Arc::clone(&round);
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let r_arc = Arc::clone(&round_srv);
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let Ok(n) = sock.read(&mut buf).await else {
                    return;
                };
                if n == 0 {
                    return;
                }
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let inm = req.lines().find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("if-none-match")
                        .then(|| v.trim().to_owned())
                });
                let idx: usize = path
                    .trim_start_matches("/f/")
                    .parse()
                    .unwrap_or(0);
                let cur_round = r_arc.load(Ordering::Acquire);
                // 90% of feeds remain unchanged (304); 10% publish a
                // fresh entry each incremental round.
                let ver = if idx < 10 { cur_round } else { 1 };
                let etag = format!("\"f-{idx}-v{ver}\"");
                let resp = if inm.as_deref() == Some(etag.as_str()) {
                    format!(
                        concat!(
                            "HTTP/1.1 304 Not Modified\r\n",
                            "ETag: {0}\r\n\r\n"
                        ),
                        etag
                    )
                } else {
                    let body = format!(
                        concat!(
                            "{{\"version\":",
                            "\"https://jsonfeed.org/version/1.1\",",
                            "\"title\":\"Bench Feed {0}\",",
                            "\"items\":[{{\"id\":\"e-{0}-{1}\",",
                            "\"title\":\"Post {0} v{1}\",",
                            "\"content_html\":",
                            "\"<p>Payload {0} round {1}</p>\"}}]}}"
                        ),
                        idx, ver
                    );
                    format!(
                        concat!(
                            "HTTP/1.1 200 OK\r\n",
                            "Content-Type: application/feed+json\r\n",
                            "ETag: {0}\r\n",
                            "Content-Length: {1}\r\n\r\n{2}"
                        ),
                        etag,
                        body.len(),
                        body
                    )
                };
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.shutdown().await;
            });
        }
    });

    let client = FeedHttpClient::with_test_policy(true, None);
    let mut gids = Vec::with_capacity(100);
    for i in 0..100 {
        let reg = register_feed_group(
            &writer,
            &reader,
            &AddFeedOptions {
                url: format!("http://{addr}/f/{i}"),
                name: Some(format!("bench-feed-{i:03}")),
                html_url: None,
                interval_secs: None,
                level: None,
                topic_path: Vec::new(),
                refresh_unread_on_update: false,
            },
        )?;
        gids.push(reg.group_id);
    }

    // Initial full populate of all 100 feeds.
    let t_init = Instant::now();
    let init_res = poll_feeds_concurrent(
        &writer, &pool, &client, &cache, &gids, true, 16,
    )
    .await;
    let init_ms = t_init.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(init_res.len(), 100);
    assert!(
        init_res
            .iter()
            .all(|r| r.as_ref().is_ok_and(|x| x.added == 1))
    );

    // 3 incremental poll rounds (90 x 304 + 10 x new item).
    let mut inc_ms = Vec::with_capacity(3);
    for r in 2..=4 {
        round.store(r, Ordering::Release);
        let t0 = Instant::now();
        let res = poll_feeds_concurrent(
            &writer, &pool, &client, &cache, &gids, true, 16,
        )
        .await;
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let n_304 = res
            .iter()
            .filter(|x| x.as_ref().is_ok_and(|p| p.not_modified))
            .count();
        let n_added: usize = res
            .iter()
            .filter_map(|x| x.as_ref().ok().map(|p| p.added))
            .sum();
        assert_eq!(n_304, 90);
        assert_eq!(n_added, 10);
        inc_ms.push(elapsed_ms);
    }
    inc_ms.sort_by(|a, b| a.total_cmp(b));
    let median_ms = inc_ms[1];
    println!(
        concat!(
            "BENCH_100_FEEDS init_ms={0:.2} ",
            "inc_runs_ms={1:?} inc_median_ms={2:.2}"
        ),
        init_ms, inc_ms, median_ms
    );
    assert!(
        median_ms <= 2000.0,
        "100-feed incremental poll exceeded 2000 ms: {median_ms:.2}"
    );

    let verify = reader.verify()?;
    assert!(verify.ok, "verify errors: {:?}", verify.errors);
    drop(reader);
    writer.shutdown()?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
