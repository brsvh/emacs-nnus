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

//! Daemon integration tests for declarative article washing and
//! `article.part` MIME extraction, saving, and quota degradation.

use std::env;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use nnus_core::PackId;
use nnus_mime::classify_raw;
use nnus_pack::{PackWriter, Pool, RecordKind};
use nnus_proto::{
    ArticleGetParams, ArticleGetResult, FrameKind, HelloParams,
    PROTOCOL_VERSION, RawFrame, RequestEnvelope,
};
use nnus_store::{
    FetchedBodyUpdate, PackMetaUpdate, StoreWriter, mid_hash,
};
use nnus_test_support::harness::{
    ChildGuard, find_bin_or_err as find_bin, rpc_roundtrip,
    wait_for_socket,
};

fn temp_dir(label: &str) -> PathBuf {
    nnus_test_support::harness::temp_dir("mime", label)
        .unwrap_or_else(|_| std::env::temp_dir())
}

#[test]
fn daemon_article_wash_options_roundtrip() -> Result<(), String> {
    let nnusd = find_bin("nnusd")?;
    let work = temp_dir("wash-rpc");
    let db = work.join("meta.sqlite");
    let packs = work.join("cache").join("g1");
    fs::create_dir_all(&packs).map_err(|e| e.to_string())?;

    let raw_html_alt = concat!(
        "From: Alice   <alice@xn--mnchen-3ya.de>\r\n",
        "Subject: Re: [emacs-devel] =?UTF-8?B?5rWL6K+V?=\r\n",
        "Newsgroups: comp.lang.lisp,comp.emacs.devel\r\n",
        "Date: Mon, 01 Dec 2025 10:00:00 +0000\r\n",
        "Message-ID: <wash-alt@ex>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/alternative; boundary=\"B\"\r\n",
        "\r\n",
        "--B\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "On Mon, Alice wrote:\r\n",
        "> short quote line\r\n",
        "\r\n",
        "\r\n",
        "Uryyb \x1b[31mJbeyq\x1b[0m\x0c   \r\n",
        "\r\n",
        "-- \r\n",
        "Sig line\r\n",
        "--B\r\n",
        "Content-Type: text/html; charset=utf-8\r\n",
        "\r\n",
        "<p><b>Hello</b> HTML</p>\r\n",
        "--B--\r\n"
    );

    let mut raw_pgp_patch = String::from(concat!(
        "From: Maintainer <dev@example.org>\r\n",
        "Subject: [PATCH] Signed patch with long prose\r\n",
        "Date: Mon, 01 Dec 2025 10:00:00 +0000\r\n",
        "Message-ID: <wash-pgp-patch@ex>\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n",
        "\r\n",
        "-----BEGIN PGP SIGNED MESSAGE-----\r\n",
        "Hash: SHA256\r\n",
        "\r\n",
        "signed   line with trailing spaces   \r\n",
        "-----BEGIN PGP SIGNATURE-----\r\n",
        "FAKE-SIG-DATA\r\n",
        "-----END PGP SIGNATURE-----\r\n",
        "\r\n",
        "diff --git a/foo.c b/foo.c\r\n",
        "--- a/foo.c\r\n",
        "+++ b/foo.c\r\n",
        "@@ -1,3 +1,3 @@\r\n",
    ));
    for i in 0..800 {
        raw_pgp_patch.push_str(&format!(
            "+int line_{i:04} = 42; /* keep exact spacing    */\r\n"
        ));
    }

    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    writer
        .ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
        .map_err(|e| e.to_string())?;
    let a1 = writer
        .insert_message_with_hash(
            mid_hash("wash-alt@ex"),
            "wash-alt@ex",
            Some("Re: [emacs-devel] Test"),
            Some("Alice"),
            Some(1_764_583_200),
            1,
        )
        .map_err(|e| e.to_string())?;
    let a2 = writer
        .insert_message_with_hash(
            mid_hash("wash-pgp-patch@ex"),
            "wash-pgp-patch@ex",
            Some("[PATCH] Signed patch with long prose"),
            Some("Maintainer"),
            Some(1_764_583_200),
            1,
        )
        .map_err(|e| e.to_string())?;

    let pid = PackId::new(1).map_err(|e| e.to_string())?;
    let pack_path = packs.join("pack-00000001.nnpk");
    let mut pw =
        PackWriter::create(&pack_path, Pool::Cache, pid, None)
            .map_err(|e| e.to_string())?;
    let r1 = pw
        .append(a1, RecordKind::ArticleRaw, raw_html_alt.as_bytes())
        .map_err(|e| e.to_string())?;
    let r2 = pw
        .append(a2, RecordKind::ArticleRaw, raw_pgp_patch.as_bytes())
        .map_err(|e| e.to_string())?;
    pw.sync().map_err(|e| e.to_string())?;
    let meta = PackMetaUpdate {
        pack_id: pid,
        pool: Pool::Cache as i64,
        generation: 1,
        path: pack_path.display().to_string(),
        dict_id: 0,
        level: 3,
        state: 0,
        frames: 2,
        bytes: pw.current_offset() as i64,
        live_frames: 2,
        live_bytes: i64::from(r1.comp_len + r2.comp_len),
        sealed: None,
    };
    writer
        .record_fetched_bodies(
            vec![
                FetchedBodyUpdate {
                    aid: a1,
                    loc: r1.loc,
                    body_h: [1u8; 16],
                    bytes: i64::from(r1.raw_len),
                    mime_class: Some(
                        classify_raw(raw_html_alt.as_bytes())
                            .as_i64(),
                    ),
                    extra: None,
                },
                FetchedBodyUpdate {
                    aid: a2,
                    loc: r2.loc,
                    body_h: [2u8; 16],
                    bytes: i64::from(r2.raw_len),
                    mime_class: Some(
                        classify_raw(raw_pgp_patch.as_bytes())
                            .as_i64(),
                    ),
                    extra: None,
                },
            ],
            Some(meta),
        )
        .map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    let sock = work.join("nnusd.sock");
    let child = Command::new(&nnusd)
        .args([
            "--foreground",
            "--socket",
            &sock.display().to_string(),
            "--db",
            &db.display().to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let _guard = ChildGuard(child);
    if !wait_for_socket(&sock, Duration::from_secs(5)) {
        return Err("nnusd socket did not appear".to_owned());
    }

    let mut stream =
        UnixStream::connect(&sock).map_err(|e| e.to_string())?;
    let _ = rpc_roundtrip(
        &mut stream,
        1,
        "hello",
        serde_json::to_value(&HelloParams {
            proto: PROTOCOL_VERSION,
            client: "wash-test".to_owned(),
            emacs: None,
            session: "wash-sess".to_owned(),
        })
        .map_err(|e| e.to_string())?,
    )?;

    // 1. HTML source + view all parts + UT date + hide list-id + IDNA
    //    + quote hide + signature hide + ANSI + ^L + ROT13.
    let mut wash = nnus_proto::ArticleWashWire {
        html_source: true,
        view_all_parts: true,
        date: nnus_proto::WashDateModeWire::Ut,
        hide_list_identifiers: true,
        idna: true,
        remove_header_whitespace: true,
        header_fold: nnus_proto::WashHeaderFoldWire::FoldNewsgroups,
        hide_citation: nnus_proto::WashQuoteHideWire::All,
        signature_hide: true,
        ansi: true,
        stop_page_break: true,
        trailing_space: true,
        multiple_blank_lines: true,
        caesar: Some(13),
        ..nnus_proto::ArticleWashWire::default()
    };
    let (v1, b1) = rpc_roundtrip(
        &mut stream,
        2,
        "article.get",
        serde_json::to_value(&ArticleGetParams {
            article_id: a1.get(),
            prefer: vec!["text/plain".to_owned()],
            raw: false,
            quote_fold: true,
            headers: nnus_proto::ArticleHeadersWire::Standard,
            charset: None,
            wash: Some(wash.clone()),
            select: false,
            view: None,
            group_id: None,
            fetch: false,
        })
        .map_err(|e| e.to_string())?,
    )?;
    let r1_res: ArticleGetResult =
        serde_json::from_value(v1).map_err(|e| e.to_string())?;
    assert_eq!(r1_res.date_epoch, Some(1_764_583_200));
    let hdr_map: std::collections::HashMap<_, _> = r1_res
        .headers
        .iter()
        .map(|[k, v]| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        hdr_map.get("Date").copied(),
        Some("Mon, 01 Dec 2025 10:00:00 UT")
    );
    assert_eq!(
        hdr_map.get("From").copied(),
        Some("Alice <alice@münchen.de>")
    );
    assert_eq!(hdr_map.get("Subject").copied(), Some("Re: 测试"));
    assert_eq!(
        hdr_map.get("Newsgroups").copied(),
        Some("comp.lang.lisp,\n  comp.emacs.devel")
    );
    assert!(r1_res.parts.iter().all(|p| p.kind != "signature"));
    assert!(r1_res.parts.iter().any(|p| p.kind == "quote" && p.fold));
    let html_part = r1_res
        .parts
        .iter()
        .find(|p| p.mime == "text/html")
        .ok_or("expected html part under view_all_parts")?;
    assert_eq!(html_part.kind, "code");
    let [off, len] = html_part.blob.ok_or("html blob")?;
    let html_txt =
        std::str::from_utf8(&b1[off..off + len]).unwrap_or("");
    assert!(html_txt.contains("<p><b>Hello</b>"));
    let body_text: String = r1_res
        .parts
        .iter()
        .filter(|p| p.kind == "text")
        .filter_map(|p| {
            let [o, l] = p.blob?;
            std::str::from_utf8(&b1[o..o + l]).ok()
        })
        .collect();
    assert!(
        body_text.contains("Hello World"),
        "expected ROT13+ANSI decoded body, got: {body_text:?}"
    );
    assert!(!body_text.contains('\x1b'));
    assert!(!body_text.contains('\x0c'));

    // 2. Toggle `html_source` off -> HTML renders back to html-text,
    //    headers=none yields empty headers, Show unfolds quotes.
    wash.html_source = false;
    wash.caesar = None;
    wash.hide_citation = nnus_proto::WashQuoteHideWire::Show;
    let (v2, _) = rpc_roundtrip(
        &mut stream,
        3,
        "article.get",
        serde_json::to_value(&ArticleGetParams {
            article_id: a1.get(),
            prefer: vec!["text/html".to_owned()],
            raw: false,
            quote_fold: true,
            headers: nnus_proto::ArticleHeadersWire::None,
            charset: None,
            wash: Some(wash),
            select: false,
            view: None,
            group_id: None,
            fetch: false,
        })
        .map_err(|e| e.to_string())?,
    )?;
    let r2_res: ArticleGetResult =
        serde_json::from_value(v2).map_err(|e| e.to_string())?;
    assert!(r2_res.headers.is_empty());
    assert!(
        r2_res
            .parts
            .iter()
            .any(|p| p.kind == "html-text" && p.mime == "text/html")
    );
    assert!(
        r2_res
            .parts
            .iter()
            .filter(|p| p.kind == "quote")
            .all(|p| !p.fold)
    );

    // 3. Prose washes on a patch+inline-PGP article must preserve the
    //    signed block and diff verbatim, and raw bytes stay intact.
    let aggressive = nnus_proto::ArticleWashWire {
        trailing_space: true,
        capitalize: true,
        fill_long_lines: true,
        multiple_blank_lines: true,
        ..nnus_proto::ArticleWashWire::default()
    };
    let (v3, b3) = rpc_roundtrip(
        &mut stream,
        4,
        "article.get",
        serde_json::to_value(&ArticleGetParams {
            article_id: a2.get(),
            prefer: vec!["text/plain".to_owned()],
            raw: false,
            quote_fold: true,
            headers: nnus_proto::ArticleHeadersWire::Standard,
            charset: None,
            wash: Some(aggressive),
            select: false,
            view: None,
            group_id: None,
            fetch: false,
        })
        .map_err(|e| e.to_string())?,
    )?;
    let r3_res: ArticleGetResult =
        serde_json::from_value(v3).map_err(|e| e.to_string())?;
    let all_text: String = r3_res
        .parts
        .iter()
        .filter_map(|p| {
            let [o, l] = p.blob?;
            std::str::from_utf8(&b3[o..o + l]).ok()
        })
        .collect();
    assert!(
        all_text.contains("signed   line with trailing spaces   "),
        "inline PGP signed text must not be altered by prose washes"
    );
    assert!(
        all_text.contains(
            "+int line_0000 = 42; /* keep exact spacing    */"
        ),
        "unified diff lines must stay verbatim under prose washes"
    );

    // 4. Raw article in pack remains byte-for-byte untouched.
    let (_v4, b4) = rpc_roundtrip(
        &mut stream,
        5,
        "article.raw",
        serde_json::json!({ "article_id": a1.get() }),
    )?;
    assert_eq!(b4, raw_html_alt.as_bytes());

    drop(stream);
    drop(_guard);
    let _ = fs::remove_dir_all(&work);
    Ok(())
}

fn encode_base64_std(data: &[u8]) -> String {
    const TABLE: &[u8] = concat!(
        "ABCDEFGHIJKLMNOPQRSTUVWXYZ",
        "abcdefghijklmnopqrstuvwxyz",
        "0123456789+/"
    )
    .as_bytes();
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[test]
fn daemon_article_part_save_10mib_quota_degrade_and_inband()
-> Result<(), String> {
    use std::time::Instant;

    let nnusd = find_bin("nnusd")?;
    let work = temp_dir("part-rpc");
    let db = work.join("meta.sqlite");
    let packs = work.join("cache").join("g1");
    fs::create_dir_all(&packs).map_err(|e| e.to_string())?;

    // 10 MiB deterministic attachment payload (fast to compress).
    let payload_10m: Vec<u8> =
        (0..10 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let b64_10m = encode_base64_std(&payload_10m);
    let raw_10m = format!(
        concat!(
            "From: Alice <alice@example.org>\r\n",
            "Subject: Ten MiB binary attachment\r\n",
            "Date: Mon, 01 Dec 2025 10:00:00 +0000\r\n",
            "Message-ID: <part-10m@ex>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"B10M\"\r\n",
            "\r\n",
            "--B10M\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "From line in body for mbox escape test.\r\n",
            "--B10M\r\n",
            "Content-Type: application/octet-stream; ",
            "name=\"blob10m.bin\"\r\n",
            "Content-Disposition: attachment; ",
            "filename=\"blob10m.bin\"\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "{b64_10m}\r\n",
            "--B10M--\r\n"
        ),
        b64_10m = b64_10m
    );

    // 128 KiB attachment for no-XDG_RUNTIME_DIR in-band test +
    // HTML with `cid:` inline image for browse-html test.
    let payload_128k = vec![0x5Au8; 128 * 1024];
    let b64_128k = encode_base64_std(&payload_128k);
    let tiny_png_b64 = concat!(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQV",
        "R42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII="
    );
    let raw_html_cid = format!(
        concat!(
            "From: Bob <bob@example.org>\r\n",
            "Subject: HTML with CID image and 128 KiB part\r\n",
            "Date: Mon, 01 Dec 2025 11:00:00 +0000\r\n",
            "Message-ID: <part-cid@ex>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/related; boundary=\"REL\"\r\n",
            "\r\n",
            "--REL\r\n",
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<p>Hello <img src=\"cid:logo@ex\"></p>\r\n",
            "--REL\r\n",
            "Content-Type: image/png; name=\"logo.png\"\r\n",
            "Content-ID: <logo@ex>\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "{tiny_png_b64}\r\n",
            "--REL\r\n",
            "Content-Type: application/octet-stream; ",
            "name=\"chunk.bin\"\r\n",
            "Content-Disposition: attachment; ",
            "filename=\"chunk.bin\"\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "{b64_128k}\r\n",
            "--REL--\r\n"
        ),
        tiny_png_b64 = tiny_png_b64,
        b64_128k = b64_128k
    );

    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    writer
        .ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
        .map_err(|e| e.to_string())?;
    let srv = writer
        .ensure_server("nntp", "mock-srv", "{}")
        .map_err(|e| e.to_string())?;
    let grp = writer
        .ensure_group(srv, "comp.mime.test", 0)
        .map_err(|e| e.to_string())?;
    let a1 = writer
        .insert_message_with_hash(
            mid_hash("part-10m@ex"),
            "part-10m@ex",
            Some("Ten MiB binary attachment"),
            Some("Alice"),
            Some(1_764_583_200),
            1,
        )
        .map_err(|e| e.to_string())?;
    let a2 = writer
        .insert_message_with_hash(
            mid_hash("part-cid@ex"),
            "part-cid@ex",
            Some("HTML with CID image and 128 KiB part"),
            Some("Bob"),
            Some(1_764_586_800),
            1,
        )
        .map_err(|e| e.to_string())?;
    let ep0 = nnus_core::Epoch::new(0);
    writer
        .add_group_article(grp, ep0, 1, a1, 0)
        .map_err(|e| e.to_string())?;
    writer
        .add_group_article(grp, ep0, 2, a2, 0)
        .map_err(|e| e.to_string())?;

    let pid = PackId::new(1).map_err(|e| e.to_string())?;
    let pack_path = packs.join("pack-00000001.nnpk");
    let mut pw =
        PackWriter::create(&pack_path, Pool::Cache, pid, None)
            .map_err(|e| e.to_string())?;
    let r1 = pw
        .append(a1, RecordKind::ArticleRaw, raw_10m.as_bytes())
        .map_err(|e| e.to_string())?;
    let r2 = pw
        .append(a2, RecordKind::ArticleRaw, raw_html_cid.as_bytes())
        .map_err(|e| e.to_string())?;
    pw.sync().map_err(|e| e.to_string())?;
    let meta = PackMetaUpdate {
        pack_id: pid,
        pool: Pool::Cache as i64,
        generation: 1,
        path: pack_path.display().to_string(),
        dict_id: 0,
        level: 3,
        state: 0,
        frames: 2,
        bytes: pw.current_offset() as i64,
        live_frames: 2,
        live_bytes: i64::from(r1.comp_len + r2.comp_len),
        sealed: None,
    };
    writer
        .record_fetched_bodies(
            vec![
                FetchedBodyUpdate {
                    aid: a1,
                    loc: r1.loc,
                    body_h: [1u8; 16],
                    bytes: i64::from(r1.raw_len),
                    mime_class: Some(
                        classify_raw(raw_10m.as_bytes()).as_i64(),
                    ),
                    extra: None,
                },
                FetchedBodyUpdate {
                    aid: a2,
                    loc: r2.loc,
                    body_h: [2u8; 16],
                    bytes: i64::from(r2.raw_len),
                    mime_class: Some(
                        classify_raw(raw_html_cid.as_bytes())
                            .as_i64(),
                    ),
                    extra: None,
                },
            ],
            Some(meta),
        )
        .map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    // Sub-test 1: Real tmpfs staging with 64 KiB session quota:
    //   - 10 MiB save writes directly to disk (sets mark[saved])
    //   - 10 MiB view degrades deterministically to notice block
    //   - browse-html stages HTML + rewritten cid: logo.png
    if let Ok(rt_dir) = env::var("XDG_RUNTIME_DIR")
        && Path::new(&rt_dir).is_dir()
    {
        let rt_sub = PathBuf::from(&rt_dir)
            .join(format!("nnus-part-rt-{}", std::process::id()));
        let _ = fs::remove_dir_all(&rt_sub);
        fs::create_dir_all(&rt_sub).map_err(|e| e.to_string())?;
        let sock = rt_sub.join("nnusd.sock");
        let child = Command::new(&nnusd)
            .env("XDG_RUNTIME_DIR", &rt_sub)
            .args([
                "--foreground",
                "--socket",
                &sock.display().to_string(),
                "--db",
                &db.display().to_string(),
                "--stage-session-quota",
                "65536",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let _guard = ChildGuard(child);
        if !wait_for_socket(&sock, Duration::from_secs(5)) {
            return Err("part daemon socket missing".to_owned());
        }
        let mut s =
            UnixStream::connect(&sock).map_err(|e| e.to_string())?;
        let _ = rpc_roundtrip(
            &mut s,
            1,
            "hello",
            serde_json::to_value(&HelloParams {
                proto: PROTOCOL_VERSION,
                client: "part-test".to_owned(),
                emacs: None,
                session: "part-sess".to_owned(),
            })
            .map_err(|e| e.to_string())?,
        )?;

        // Save 10 MiB attachment (part 2) to disk + mark[saved].
        let saved_path = work.join("saved_10m.bin");
        let t0 = Instant::now();
        let (v_save, _) = rpc_roundtrip(
            &mut s,
            2,
            "article.part",
            serde_json::json!({
                "article_id": a1.get(),
                "part": 2,
                "op": "save",
                "dest": saved_path.display().to_string(),
                "group_id": grp.get()
            }),
        )?;
        let elapsed_ms = t0.elapsed().as_millis();
        let res_save: nnus_proto::ArticlePartResult =
            serde_json::from_value(v_save)
                .map_err(|e| e.to_string())?;
        assert_eq!(res_save.mode, "saved");
        assert_eq!(res_save.bytes, payload_10m.len());
        assert!(res_save.saved_marked);
        assert_eq!(
            fs::read(&saved_path).map_err(|e| e.to_string())?,
            payload_10m
        );
        // Debug build stays fast; verify bounded wall time.
        assert!(
            elapsed_ms < 2_000,
            "10 MiB save took unexpectedly long: {elapsed_ms} ms"
        );

        // Viewing 10 MiB part exceeds 64 KiB session quota -> notice!
        let (v_deg, b_deg) = rpc_roundtrip(
            &mut s,
            3,
            "article.part",
            serde_json::json!({
                "article_id": a1.get(),
                "part": 2,
                "op": "view"
            }),
        )?;
        let res_deg: nnus_proto::ArticlePartResult =
            serde_json::from_value(v_deg)
                .map_err(|e| e.to_string())?;
        assert_eq!(res_deg.mode, "notice");
        assert!(res_deg.degraded);
        let notice_txt = String::from_utf8_lossy(&b_deg);
        assert!(notice_txt.contains("exceeds session staging quota"));

        // Save mbox format (`O m`) + append verify.
        let mbox_path = work.join("out.mbox");
        let (v_mb, _) = rpc_roundtrip(
            &mut s,
            4,
            "article.part",
            serde_json::json!({
                "article_id": a1.get(),
                "op": "save",
                "format": "mbox",
                "append": true,
                "dest": mbox_path.display().to_string(),
                "group_id": grp.get()
            }),
        )?;
        let res_mb: nnus_proto::ArticlePartResult =
            serde_json::from_value(v_mb)
                .map_err(|e| e.to_string())?;
        assert_eq!(res_mb.mode, "saved");
        let mbox_txt = fs::read_to_string(&mbox_path)
            .map_err(|e| e.to_string())?;
        assert!(mbox_txt.starts_with(
            "From alice@example.org Mon Dec  1 10:00:00 2025\n"
        ));
        assert!(mbox_txt.contains("\n>From line in body"));

        // Browse HTML stages HTML + cid: image under tmpfs stage/.
        let (v_bh, _) = rpc_roundtrip(
            &mut s,
            5,
            "article.part",
            serde_json::json!({
                "article_id": a2.get(),
                "op": "browse-html",
                "include_headers": true
            }),
        )?;
        let res_bh: nnus_proto::ArticlePartResult =
            serde_json::from_value(v_bh)
                .map_err(|e| e.to_string())?;
        assert_eq!(res_bh.mode, "stage");
        let html_file =
            res_bh.file.ok_or("missing browse-html staged file")?;
        assert!(html_file.starts_with(&rt_sub.display().to_string()));
        let staged_html = fs::read_to_string(&html_file)
            .map_err(|e| e.to_string())?;
        assert!(staged_html.contains("src=\"cid-1.png\""));
        let cid_path = Path::new(&html_file)
            .parent()
            .ok_or("stage parent")?
            .join("cid-1.png");
        assert!(cid_path.exists());

        drop(s);
        drop(_guard);
        let _ = fs::remove_dir_all(&rt_sub);

        // Verify mark[saved] persisted and DB integrity is clean.
        let rdr = nnus_store::StoreReader::open(&db)
            .map_err(|e| e.to_string())?;
        rdr.verify().map_err(|e| e.to_string())?;
        let saved_bm = rdr
            .with_conn(|conn| {
                let blob: Vec<u8> = conn.query_row(
                    concat!(
                        "SELECT bitmap FROM mark ",
                        "WHERE grp = ?1 AND epoch = 0 AND kind = ?2"
                    ),
                    rusqlite::params![
                        grp.get(),
                        nnus_store::ArticleMark::Saved as i64
                    ],
                    |r| r.get(0),
                )?;
                nnus_store::deserialize_bitmap(&blob)
            })
            .map_err(|e| e.to_string())?;
        assert!(
            saved_bm.contains(1),
            "expected artnum 1 marked saved"
        );
    }

    // Sub-test 2: Without XDG_RUNTIME_DIR, <= 64 MiB part transfers
    // in-band cleanly and browse-html refuses /tmp with
    // stage_unavailable.
    let sock_no_rt = work.join("nnusd-nort.sock");
    let child_nort = Command::new(&nnusd)
        .env_remove("XDG_RUNTIME_DIR")
        .args([
            "--foreground",
            "--socket",
            &sock_no_rt.display().to_string(),
            "--db",
            &db.display().to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let _guard_nort = ChildGuard(child_nort);
    if !wait_for_socket(&sock_no_rt, Duration::from_secs(5)) {
        return Err("no-rt socket missing".to_owned());
    }
    let mut s2 = UnixStream::connect(&sock_no_rt)
        .map_err(|e| e.to_string())?;
    let _ = rpc_roundtrip(
        &mut s2,
        1,
        "hello",
        serde_json::to_value(&HelloParams {
            proto: PROTOCOL_VERSION,
            client: "part-nort".to_owned(),
            emacs: None,
            session: "part-nort-sess".to_owned(),
        })
        .map_err(|e| e.to_string())?,
    )?;
    let (v_ib, b_ib) = rpc_roundtrip(
        &mut s2,
        2,
        "article.part",
        serde_json::json!({
            "article_id": a2.get(),
            "part": 3,
            "op": "view"
        }),
    )?;
    let res_ib: nnus_proto::ArticlePartResult =
        serde_json::from_value(v_ib).map_err(|e| e.to_string())?;
    assert_eq!(res_ib.mode, "inband");
    assert_eq!(b_ib, payload_128k);

    // browse-html without XDG_RUNTIME_DIR returns stage_unavailable.
    let bh_req = RequestEnvelope {
        i: 3,
        m: "article.part".to_owned(),
        p: serde_json::json!({
            "article_id": a2.get(),
            "op": "browse-html"
        }),
    };
    let f =
        RawFrame::from_json(FrameKind::Request, &bh_req, Vec::new())
            .map_err(|e| e.to_string())?;
    let mut wire = Vec::new();
    f.encode_into(&mut wire).map_err(|e| e.to_string())?;
    use std::io::Write as _;
    s2.write_all(&wire).map_err(|e| e.to_string())?;
    let reply = RawFrame::read_from(&mut s2)
        .map_err(|e| e.to_string())?
        .ok_or("eof on browse-html")?;
    assert_eq!(reply.kind, FrameKind::Error);
    let err_env: nnus_proto::ErrorEnvelope =
        serde_json::from_slice(&reply.json)
            .map_err(|e| e.to_string())?;
    assert_eq!(err_env.e.code, "stage_unavailable");

    drop(s2);
    drop(_guard_nort);
    let _ = fs::remove_dir_all(&work);
    Ok(())
}

#[test]
fn daemon_article_embed_html_meta_revisions_and_no_tmp()
-> Result<(), String> {
    let nnusd = find_bin("nnusd")?;
    let work = temp_dir("embed-html");
    let db = work.join("meta.sqlite");
    let packs = work.join("cache").join("g1");
    fs::create_dir_all(&packs).map_err(|e| e.to_string())?;

    // Minimal valid 1x1 PNG (not a tracking img because width=64).
    let png_b64 = concat!(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQV",
        "R42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII="
    );
    let raw_no_cid = concat!(
        "From: Newsletter <news@example.org>\r\n",
        "Subject: Weekly Update\r\n",
        "Date: Sun, 27 Dec 2026 10:00:00 +0000\r\n",
        "Message-ID: <embed-nocid@ex>\r\n",
        "X-Nnus-Feed-Link: https://lwn.net/Articles/4242/\r\n",
        "Archived-At: <https://lists.gnu.org/archive/4242>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: text/html; charset=utf-8\r\n\r\n",
        "<script>alert('xss')</script>",
        "<iframe src=\"https://evil.invalid/f\"></iframe>",
        "<form action=\"https://phish.invalid\"><input></form>",
        "<table><tr><td>ColA</td><td>ColB</td></tr></table>",
        "<img src=\"https://cdn.example.org/hero.png\" ",
        "alt=\"Hero\" width=\"400\">",
        "<img src=\"https://trk.evil/px.gif\" ",
        "width=\"1\" height=\"1\">",
        "<p><a href=\"https://gnu.org\">GNU</a></p>\r\n"
    );
    let raw_with_cid = format!(
        concat!(
            "From: Digest <digest@example.org>\r\n",
            "Subject: Illustrated Digest\r\n",
            "Date: Sun, 27 Dec 2026 11:00:00 +0000\r\n",
            "Message-ID: <embed-cid@ex>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/alternative; ",
            "boundary=\"ALT\"\r\n",
            "\r\n",
            "--ALT\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Plain fallback.\r\n",
            "--ALT\r\n",
            "Content-Type: multipart/related; ",
            "boundary=\"REL\"\r\n\r\n",
            "--REL\r\n",
            "Content-Type: text/html; charset=utf-8\r\n\r\n",
            "<p>Logo: <img src=\"cid:logo@ex\" width=\"64\"></p>",
            "<img src=\"https://cdn.example.org/banner.jpg\" ",
            "alt=\"Banner\">\r\n",
            "--REL\r\n",
            "Content-Type: image/png\r\n",
            "Content-ID: <logo@ex>\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "{png_b64}\r\n",
            "--REL--\r\n",
            "--ALT--\r\n"
        ),
        png_b64 = png_b64
    );

    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    writer
        .ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
        .map_err(|e| e.to_string())?;
    let a1 = writer
        .insert_message_with_hash(
            mid_hash("embed-nocid@ex"),
            "embed-nocid@ex",
            Some("Weekly Update"),
            Some("Newsletter <news@example.org>"),
            Some(1_766_829_600),
            1,
        )
        .map_err(|e| e.to_string())?;
    let a2 = writer
        .insert_message_with_hash(
            mid_hash("embed-cid@ex"),
            "embed-cid@ex",
            Some("Illustrated Digest"),
            Some("Digest <digest@example.org>"),
            Some(1_766_833_200),
            1,
        )
        .map_err(|e| e.to_string())?;

    let pid = PackId::new(1).map_err(|e| e.to_string())?;
    let pack_path = packs.join("pack-00000001.nnpk");
    let mut pw =
        PackWriter::create(&pack_path, Pool::Cache, pid, None)
            .map_err(|e| e.to_string())?;
    let r1 = pw
        .append(a1, RecordKind::ArticleRaw, raw_no_cid.as_bytes())
        .map_err(|e| e.to_string())?;
    let r2 = pw
        .append(a2, RecordKind::ArticleRaw, raw_with_cid.as_bytes())
        .map_err(|e| e.to_string())?;
    pw.sync().map_err(|e| e.to_string())?;
    let meta = PackMetaUpdate {
        pack_id: pid,
        pool: Pool::Cache as i64,
        generation: 1,
        path: pack_path.display().to_string(),
        dict_id: 0,
        level: 3,
        state: 0,
        frames: 2,
        bytes: pw.current_offset() as i64,
        live_frames: 2,
        live_bytes: i64::from(r1.comp_len + r2.comp_len),
        sealed: None,
    };
    writer
        .record_fetched_bodies(
            vec![
                FetchedBodyUpdate {
                    aid: a1,
                    loc: r1.loc,
                    body_h: [11u8; 16],
                    bytes: i64::from(r1.raw_len),
                    mime_class: Some(
                        classify_raw(raw_no_cid.as_bytes()).as_i64(),
                    ),
                    extra: None,
                },
                FetchedBodyUpdate {
                    aid: a2,
                    loc: r2.loc,
                    body_h: [12u8; 16],
                    bytes: i64::from(r2.raw_len),
                    mime_class: Some(
                        classify_raw(raw_with_cid.as_bytes())
                            .as_i64(),
                    ),
                    extra: None,
                },
            ],
            Some(meta),
        )
        .map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    // Seed two article_rev rows for a1 to verify revisions count.
    {
        let conn = rusqlite::Connection::open(&db)
            .map_err(|e| e.to_string())?;
        conn.execute(
            concat!(
                "INSERT INTO article_rev",
                "(aid, rev, loc, body_h, seen) VALUES ",
                "(?1, 1, ?2, ",
                "X'0102030405060708090a0b0c0d0e0f10', 1), ",
                "(?1, 2, ?2, ",
                "X'1112131415161718191a1b1c1d1e1f20', 0)"
            ),
            (a1.get(), r1.loc.as_raw()),
        )
        .map_err(|e| e.to_string())?;
    }

    // 1. Live daemon with active tmpfs XDG_RUNTIME_DIR.
    let sock = work.join("nnusd-embed.sock");
    let child = Command::new(&nnusd)
        .args([
            "--foreground",
            "--socket",
            &sock.display().to_string(),
            "--db",
            &db.display().to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let _guard = ChildGuard(child);
    if !wait_for_socket(&sock, Duration::from_secs(5)) {
        return Err("embed socket missing".to_owned());
    }
    let mut stream =
        UnixStream::connect(&sock).map_err(|e| e.to_string())?;
    let _ = rpc_roundtrip(
        &mut stream,
        1,
        "hello",
        serde_json::to_value(&HelloParams {
            proto: PROTOCOL_VERSION,
            client: "embed-test".to_owned(),
            emacs: None,
            session: "embed-sess".to_owned(),
        })
        .map_err(|e| e.to_string())?,
    )?;

    // article.get on a1 returns X-Nnus-Feed-Link, Archived-At,
    // html_meta, and revisions = Some(2).
    let (v1, _) = rpc_roundtrip(
        &mut stream,
        2,
        "article.get",
        serde_json::to_value(&ArticleGetParams {
            article_id: a1.get(),
            prefer: vec![
                "text/html".to_owned(),
                "text/plain".to_owned(),
            ],
            raw: false,
            quote_fold: true,
            headers: nnus_proto::ArticleHeadersWire::Standard,
            charset: None,
            wash: None,
            select: false,
            view: None,
            group_id: None,
            fetch: false,
        })
        .map_err(|e| e.to_string())?,
    )?;
    let g1: ArticleGetResult =
        serde_json::from_value(v1).map_err(|e| e.to_string())?;
    assert_eq!(g1.revisions, Some(2));
    assert!(g1.headers.iter().any(|[k, v]| {
        k == "X-Nnus-Feed-Link"
            && v == "https://lwn.net/Articles/4242/"
    }));
    assert!(g1.headers.iter().any(|[k, v]| {
        k == "Archived-At"
            && v == "<https://lists.gnu.org/archive/4242>"
    }));
    let hm1 = g1
        .parts
        .iter()
        .find(|p| p.kind == "html-text")
        .and_then(|p| p.html_meta.as_ref())
        .ok_or("missing html_meta on a1")?;
    assert!(hm1.rich);
    assert_eq!(hm1.remote_images, 1);
    assert_eq!(hm1.tracking_pixels, 1);
    assert_eq!(hm1.remote_domains, vec!["cdn.example.org"]);

    // embed-html on a1 (0 cid:): in-memory blob, blocked remote img,
    // XSS/tracking stripped, strict CSP present.
    let (ve1, be1) = rpc_roundtrip(
        &mut stream,
        3,
        "article.part",
        serde_json::json!({
            "article_id": a1.get(),
            "op": "embed-html",
            "allow_remote_images": false
        }),
    )?;
    let pe1: nnus_proto::ArticlePartResult =
        serde_json::from_value(ve1).map_err(|e| e.to_string())?;
    assert_eq!(pe1.mode, "blob");
    assert!(pe1.file.is_none());
    let html1 = String::from_utf8_lossy(&be1);
    assert!(html1.contains("img-src 'self' data: file:;"));
    assert!(html1.contains("[Blocked image: Hero]"));
    assert!(!html1.contains("<script"));
    assert!(!html1.contains("<iframe"));
    assert!(!html1.contains("<form"));
    assert!(!html1.contains("trk.evil"));
    assert!(!html1.contains("cdn.example.org/hero.png"));

    // embed-html with allow_remote_images: true keeps hero.png while
    // STILL stripping tracking pixel and XSS.
    let (ve2, be2) = rpc_roundtrip(
        &mut stream,
        4,
        "article.part",
        serde_json::json!({
            "article_id": a1.get(),
            "op": "embed-html",
            "allow_remote_images": true
        }),
    )?;
    let pe2: nnus_proto::ArticlePartResult =
        serde_json::from_value(ve2).map_err(|e| e.to_string())?;
    assert_eq!(pe2.mode, "blob");
    let html2 = String::from_utf8_lossy(&be2);
    assert!(
        html2.contains("img-src 'self' data: file: https: http:;")
    );
    assert!(
        html2.contains("src=\"https://cdn.example.org/hero.png\"")
    );
    assert!(!html2.contains("trk.evil"));
    assert!(!html2.contains("<script"));

    // embed-html on a2 (has cid: PNG) with tmpfs XDG_RUNTIME_DIR
    // stages under $XDG_RUNTIME_DIR/nnus/stage/ with cid-1.png.
    let has_tmpfs_rt = env::var_os("XDG_RUNTIME_DIR").is_some();
    let (ve3, be3) = rpc_roundtrip(
        &mut stream,
        5,
        "article.part",
        serde_json::json!({
            "article_id": a2.get(),
            "op": "embed-html",
            "allow_remote_images": false
        }),
    )?;
    let pe3: nnus_proto::ArticlePartResult =
        serde_json::from_value(ve3).map_err(|e| e.to_string())?;
    if has_tmpfs_rt && pe3.mode == "stage" {
        let fpath =
            pe3.file.as_deref().ok_or("missing staged file")?;
        assert!(!fpath.starts_with("/tmp/"));
        let staged_html =
            fs::read_to_string(fpath).map_err(|e| e.to_string())?;
        assert!(staged_html.contains("src=\"cid-1.png\""));
        let sibling = Path::new(fpath)
            .parent()
            .ok_or("missing stage parent")?
            .join("cid-1.png");
        assert!(sibling.exists());
    } else {
        assert_eq!(pe3.mode, "blob");
        let fallback_html = String::from_utf8_lossy(&be3);
        assert!(fallback_html.contains("data:image/png;base64,"));
    }

    drop(stream);
    drop(_guard);

    // 2. Without XDG_RUNTIME_DIR: embed-html with cid: PNG inlines
    //    data:image/png;base64 in memory (`mode = "blob"`) with zero
    //    files under `/tmp`.
    let sock_nort = work.join("nnusd-embed-nort.sock");
    let child_nort = Command::new(&nnusd)
        .env_remove("XDG_RUNTIME_DIR")
        .args([
            "--foreground",
            "--socket",
            &sock_nort.display().to_string(),
            "--db",
            &db.display().to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let _guard_nort = ChildGuard(child_nort);
    if !wait_for_socket(&sock_nort, Duration::from_secs(5)) {
        return Err("embed no-rt socket missing".to_owned());
    }
    let mut s2 =
        UnixStream::connect(&sock_nort).map_err(|e| e.to_string())?;
    let _ = rpc_roundtrip(
        &mut s2,
        1,
        "hello",
        serde_json::to_value(&HelloParams {
            proto: PROTOCOL_VERSION,
            client: "embed-nort".to_owned(),
            emacs: None,
            session: "embed-nort-sess".to_owned(),
        })
        .map_err(|e| e.to_string())?,
    )?;
    let (vn, bn) = rpc_roundtrip(
        &mut s2,
        2,
        "article.part",
        serde_json::json!({
            "article_id": a2.get(),
            "op": "embed-html",
            "allow_remote_images": false
        }),
    )?;
    let pn: nnus_proto::ArticlePartResult =
        serde_json::from_value(vn).map_err(|e| e.to_string())?;
    assert_eq!(pn.mode, "blob");
    assert!(pn.file.is_none());
    let inline_html = String::from_utf8_lossy(&bn);
    assert!(inline_html.contains("src=\"data:image/png;base64,"));
    assert!(inline_html.contains("[Blocked image: Banner]"));

    drop(s2);
    drop(_guard_nort);
    let _ = fs::remove_dir_all(&work);
    Ok(())
}
