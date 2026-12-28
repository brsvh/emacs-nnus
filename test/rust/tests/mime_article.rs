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

//! Integration tests: MIME decoding, HTML sanitization,
//! `format=flowed`, binary/patch classification, `stage/` LRU quota,
//! `nnusd` `article.get`/`article.raw`/`stage.stats`, and real
//! article corpus verification.

use std::env;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use nnus_core::PackId;
use nnus_mime::{
    DecodeOptions, MimeClass, PartKind, classify_raw, decode_article,
};
use nnus_pack::{PackWriter, Pool, RecordKind};
use nnus_proto::{
    ArticleGetParams, ArticleGetResult, FrameKind, HelloParams,
    HelloResult, PROTOCOL_VERSION, RawFrame, RequestEnvelope,
    StageStatsResult,
};
use nnus_store::{
    FetchedBodyUpdate, PackMetaUpdate, StoreWriter, mid_hash,
};
use nnus_testkit::harness::{
    ChildGuard, find_bin_or_err as find_bin, rpc_roundtrip,
    wait_for_socket,
};
use serde_json::Value;

fn temp_dir(label: &str) -> PathBuf {
    nnus_testkit::harness::temp_dir("mime", label)
        .unwrap_or_else(|_| std::env::temp_dir())
}

#[test]
fn mime_charsets_flowed_html_binary_and_patch_fixtures() {
    // 1. Malformed charset names (`3dutf-8`, `utf-8stipulation`),
    //    GB2312, and bare invalid UTF-8 8-bit bytes.
    let malformed_3d = concat!(
        "From: User <u@example.org>\r\n",
        "Subject: =?utf-8?B?5rWL6K+V?=\r\n",
        "Content-Type: text/plain; charset=3dutf-8\r\n\r\n",
        "Hello UTF-8!\r\n"
    )
    .as_bytes();
    let d1 = decode_article(malformed_3d, &DecodeOptions::default());
    assert!(
        d1.headers
            .iter()
            .any(|(k, v)| k == "Subject" && v == "测试")
    );
    assert_eq!(d1.parts[0].payload.as_text(), Some("Hello UTF-8!\n"));

    let mut gb2312 = Vec::new();
    gb2312.extend_from_slice(
        concat!(
            "From: CN <cn@example.org>\r\n",
            "Subject: GB2312\r\n",
            "Content-Type: text/plain; charset=gb2312\r\n\r\n"
        )
        .as_bytes(),
    );
    gb2312.extend_from_slice(&[0xD6, 0xD0, 0xCE, 0xC4, b'\r', b'\n']);
    let d_gb = decode_article(&gb2312, &DecodeOptions::default());
    assert_eq!(d_gb.parts[0].payload.as_text(), Some("中文\n"));
    assert!(d_gb.mime_class.contains(MimeClass::NON_UTF8));

    let mut bare8 = Vec::new();
    bare8.extend_from_slice(b"From: FR <fr@example.org>\r\n");
    bare8.extend_from_slice(b"Subject: Bare8\r\n\r\ncaf\xe9\r\n");
    let d_bare = decode_article(&bare8, &DecodeOptions::default());
    assert_eq!(d_bare.parts[0].payload.as_text(), Some("café\n"));
    assert!(d_bare.mime_class.contains(MimeClass::NON_UTF8));

    // 2. RFC 3676 format=flowed (DelSp=yes + space-unstuff + quote
    //    folding + signature separator).
    let flowed = concat!(
        "From: Flow <f@example.org>\r\n",
        "Subject: Flowed\r\n",
        "Content-Type: text/plain; charset=utf-8; ",
        "format=flowed; delsp=yes\r\n\r\n",
        "Line one \r\n",
        " continues here.\r\n",
        "> Q1\r\n",
        "> Q2\r\n",
        "> Q3\r\n",
        "> Q4\r\n",
        "-- \r\n",
        "Sig line\r\n"
    )
    .as_bytes();
    let df = decode_article(flowed, &DecodeOptions::default());
    assert_eq!(df.parts[0].kind, PartKind::Text);
    assert_eq!(
        df.parts[0].payload.as_text(),
        Some("Line onecontinues here.")
    );
    assert_eq!(df.parts[1].kind, PartKind::Quote);
    assert!(df.parts[1].fold);
    assert_eq!(df.parts[2].kind, PartKind::Signature);

    // 3. Evil HTML sanitization + multipart/alternative preference.
    let evil_html = concat!(
        "From: Evil <e@example.org>\r\n",
        "Subject: HTML test\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/alternative; ",
        "boundary=\"B1\"\r\n\r\n",
        "--B1\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Plain fallback.\r\n",
        "--B1\r\n",
        "Content-Type: text/html; charset=utf-8\r\n\r\n",
        "<html><body><script>alert(1)</script>",
        "<iframe src=\"https://evil.invalid/x\"></iframe>",
        "<img src=\"https://track.invalid/t.gif\" width=1 height=1>",
        "<p>Safe <a href=\"javascript:steal()\">link</a> text.</p>",
        "</body></html>\r\n",
        "--B1--\r\n"
    )
    .as_bytes();
    let d_plain =
        decode_article(evil_html, &DecodeOptions::default());
    assert!(d_plain.mime_class.contains(MimeClass::MULTIPART));
    assert!(d_plain.mime_class.contains(MimeClass::HTML));
    assert_eq!(d_plain.parts[0].kind, PartKind::Text);

    let d_html = decode_article(
        evil_html,
        &DecodeOptions {
            prefer: vec![
                "text/html".to_owned(),
                "text/plain".to_owned(),
            ],
            quote_fold: true,
            ..DecodeOptions::default()
        },
    );
    assert_eq!(d_html.parts[0].kind, PartKind::HtmlText);
    let htxt = d_html.parts[0].payload.as_text().unwrap_or("");
    assert!(htxt.contains("Safe"));
    assert!(!htxt.contains("alert"));
    assert!(!htxt.contains("javascript:"));
    assert!(!htxt.contains("track.invalid"));
    assert!(!htxt.contains("evil.invalid"));

    // 4. Synthetic yEnc & uuencode fixtures (Appendix B #7).
    let yenc = concat!(
        "From: Bin <b@example.org>\r\n",
        "Subject: yEnc\r\n\r\n",
        "=ybegin line=128 size=10 name=foo.bin\r\n",
        "data\r\n=yend size=10\r\n"
    )
    .as_bytes();
    assert!(classify_raw(yenc).contains(MimeClass::BINARY));

    let uu = concat!(
        "From: Bin <b@example.org>\r\n",
        "Subject: uu\r\n\r\n",
        "begin 644 demo.bin\r\n",
        "$=&5S=`\r\n`\r\nend\r\n"
    )
    .as_bytes();
    assert!(classify_raw(uu).contains(MimeClass::BINARY));
    let d_uu = decode_article(uu, &DecodeOptions::default());
    assert_eq!(classify_raw(uu), d_uu.mime_class);
    assert!(
        d_uu.parts.iter().any(|p| p.kind == PartKind::Notice
            && p.name.as_deref() == Some("demo.bin")),
        "expected Notice part for inline uuencode: {:?}",
        d_uu.parts
    );
    assert!(
        !d_uu.plain_text_noquote.contains("$=&5S=`"),
        "uuencode body must not pollute plain_text_noquote"
    );

    // 5. Parity of classify_raw and decode_article across signed,
    //    encrypted, text/x-patch, and forwarded message/rfc822.
    let signed_msg = concat!(
        "From: Alice <a@example.org>\r\n",
        "Subject: Signed\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/signed; ",
        "protocol=\"application/pgp-signature\"; ",
        "boundary=\"SIG\"\r\n\r\n",
        "--SIG\r\n",
        "Content-Type: text/x-patch; charset=utf-8\r\n\r\n",
        "plain body without diff header\r\n",
        "--SIG\r\n",
        "Content-Type: application/pgp-signature; ",
        "name=\"signature.asc\"\r\n\r\n",
        "-----BEGIN PGP SIGNATURE-----\r\n",
        "abc\r\n-----END PGP SIGNATURE-----\r\n",
        "--SIG--\r\n"
    )
    .as_bytes();
    let d_sig = decode_article(signed_msg, &DecodeOptions::default());
    assert_eq!(classify_raw(signed_msg), d_sig.mime_class);
    assert!(d_sig.mime_class.contains(MimeClass::SIGNED));
    assert!(d_sig.mime_class.contains(MimeClass::PATCH));
    assert!(
        !d_sig.mime_class.contains(MimeClass::ATTACHMENT),
        "pgp-signature must not set ATTACHMENT"
    );

    let enc_msg = concat!(
        "From: Bob <b@example.org>\r\n",
        "Subject: Encrypted\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/encrypted; ",
        "protocol=\"application/pgp-encrypted\"; ",
        "boundary=\"ENC\"\r\n\r\n",
        "--ENC\r\n",
        "Content-Type: application/pgp-encrypted\r\n\r\n",
        "Version: 1\r\n",
        "--ENC\r\n",
        "Content-Type: application/octet-stream; ",
        "name=\"encrypted.asc\"\r\n\r\n",
        "-----BEGIN PGP MESSAGE-----\r\n",
        "xyz\r\n-----END PGP MESSAGE-----\r\n",
        "--ENC--\r\n"
    )
    .as_bytes();
    let d_enc = decode_article(enc_msg, &DecodeOptions::default());
    assert_eq!(classify_raw(enc_msg), d_enc.mime_class);
    assert!(d_enc.mime_class.contains(MimeClass::ENCRYPTED));
    assert!(
        !d_enc.mime_class.contains(MimeClass::ATTACHMENT),
        "multipart/encrypted payload must not set ATTACHMENT"
    );

    let fwd_msg = concat!(
        "From: Carol <c@example.org>\r\n",
        "Subject: Fwd: inner\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"FWD\"\r\n\r\n",
        "--FWD\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "See forwarded message below.\r\n",
        "--FWD\r\n",
        "Content-Type: message/rfc822\r\n\r\n",
        "From: Inner <i@example.org>\r\n",
        "Subject: Inner\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Forwarded secret text.\r\n",
        "--FWD--\r\n"
    )
    .as_bytes();
    let d_fwd = decode_article(fwd_msg, &DecodeOptions::default());
    assert_eq!(classify_raw(fwd_msg), d_fwd.mime_class);
    assert!(
        d_fwd.parts.iter().any(|p| p.kind == PartKind::Text
            && p.payload.as_text().is_some_and(
                |t| t.contains("Forwarded secret text.")
            )),
        "forwarded message/rfc822 must decode nested text: {:?}",
        d_fwd.parts
    );

    // 6. Large synthetic yEnc payload (10 MiB) stays bounded in
    //    plain_text_noquote and emits a Notice without panicking.
    let mut big_yenc = Vec::with_capacity(10 * 1024 * 1024 + 256);
    big_yenc.extend_from_slice(
        concat!(
            "From: Big <big@example.org>\r\n",
            "Subject: Huge yEnc\r\n\r\n",
            "Header text.\r\n",
            "=ybegin line=128 size=10485760 name=huge.bin\r\n"
        )
        .as_bytes(),
    );
    let line = vec![b'A'; 128];
    for _ in 0..(10 * 1024 * 1024 / 128) {
        big_yenc.extend_from_slice(&line);
        big_yenc.extend_from_slice(b"\r\n");
    }
    big_yenc.extend_from_slice(b"=yend size=10485760\r\n");
    let d_big = decode_article(&big_yenc, &DecodeOptions::default());
    assert_eq!(classify_raw(&big_yenc), d_big.mime_class);
    assert!(d_big.mime_class.contains(MimeClass::BINARY));
    assert!(
        d_big.plain_text_noquote.len() < 1024,
        "10 MiB yEnc leaked into plain_text_noquote ({} bytes)",
        d_big.plain_text_noquote.len()
    );
    assert!(d_big.parts.iter().any(|p| p.kind == PartKind::Notice
        && p.name.as_deref() == Some("huge.bin")));

    // 7. HTML attachment sets both HTML and ATTACHMENT bits in both
    //    `classify_raw` and `decode_article`.
    let html_att = concat!(
        "From: H <h@example.org>\r\n",
        "Subject: HTML attachment\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"HA\"\r\n\r\n",
        "--HA\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "See attached report.\r\n",
        "--HA\r\n",
        "Content-Type: text/html; charset=utf-8\r\n",
        "Content-Disposition: attachment; ",
        "filename=\"report.html\"\r\n\r\n",
        "<p>Report body</p>\r\n",
        "--HA--\r\n"
    )
    .as_bytes();
    let d_ha = decode_article(html_att, &DecodeOptions::default());
    assert_eq!(classify_raw(html_att), d_ha.mime_class);
    assert!(d_ha.mime_class.contains(MimeClass::HTML));
    assert!(d_ha.mime_class.contains(MimeClass::ATTACHMENT));

    // 8. UTF-8 BOM followed by invalid UTF-8 bytes in text/html must
    //    preserve `classify_raw == decode_article` parity and set
    //    `NON_UTF8`.
    let mut bom_bad_html =
        b"From: B <b@ex>\r\nContent-Type: text/html\r\n\r\n".to_vec();
    bom_bad_html.extend_from_slice(b"\xEF\xBB\xBF<p>caf\xe9</p>\r\n");
    let d_bom =
        decode_article(&bom_bad_html, &DecodeOptions::default());
    assert_eq!(classify_raw(&bom_bad_html), d_bom.mime_class);
    assert!(d_bom.mime_class.contains(MimeClass::NON_UTF8));

    // 9. Linear-time guard on 50,000 unclosed yEnc lines (no O(N^2)).
    let mut unclosed_yenc =
        b"From: U <u@ex>\r\nSubject: DoS\r\n\r\n".to_vec();
    for _ in 0..50_000 {
        unclosed_yenc.extend_from_slice(b"=ybegin a\r\n");
    }
    let d_unc =
        decode_article(&unclosed_yenc, &DecodeOptions::default());
    assert_eq!(classify_raw(&unclosed_yenc), d_unc.mime_class);
    assert!(!d_unc.mime_class.contains(MimeClass::BINARY));
}

#[test]
fn daemon_show_stage_lru_quota_and_no_tmpfs_degrade()
-> Result<(), String> {
    let nnusd = find_bin("nnusd")?;
    let nnusctl = find_bin("nnusctl")?;

    let work = temp_dir("daemon-show");
    let db = work.join("meta.sqlite");
    let pack_dir = work.join("cache").join("g1");
    fs::create_dir_all(&pack_dir).map_err(|e| e.to_string())?;

    // Build 3 test articles:
    //  aid=1: > 40 KiB git patch (triggers stage/ > 32 KiB)
    //  aid=2: > 40 KiB git patch (triggers LRU at 64 KiB cap)
    //  aid=3: multipart/mixed with PNG image + PDF attachment
    let raw1 = make_large_patch("patch-1@test.local", 42_000);
    let raw2 = make_large_patch("patch-2@test.local", 42_000);
    let raw3 = make_multipart_image_and_pdf();

    let writer = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    writer
        .ensure_zdict_row(0, "none", &[0u8; 32], "", 0)
        .map_err(|e| e.to_string())?;

    let a1 = writer
        .insert_message_with_hash(
            mid_hash("patch-1@test.local"),
            "patch-1@test.local",
            Some("[PATCH 1]"),
            Some("Dev"),
            Some(1_766_700_001),
            1,
        )
        .map_err(|e| e.to_string())?;
    let a2 = writer
        .insert_message_with_hash(
            mid_hash("patch-2@test.local"),
            "patch-2@test.local",
            Some("[PATCH 2]"),
            Some("Dev"),
            Some(1_766_700_002),
            1,
        )
        .map_err(|e| e.to_string())?;
    let a3 = writer
        .insert_message_with_hash(
            mid_hash("media-3@test.local"),
            "media-3@test.local",
            Some("Media"),
            Some("Dev"),
            Some(1_766_700_003),
            1,
        )
        .map_err(|e| e.to_string())?;

    let pid = PackId::new(1).map_err(|e| e.to_string())?;
    let pack_path = pack_dir.join("pack-00000001.nnpk");
    let mut pw =
        PackWriter::create(&pack_path, Pool::Cache, pid, None)
            .map_err(|e| e.to_string())?;
    let r1 = pw
        .append(a1, RecordKind::ArticleRaw, &raw1)
        .map_err(|e| e.to_string())?;
    let r2 = pw
        .append(a2, RecordKind::ArticleRaw, &raw2)
        .map_err(|e| e.to_string())?;
    let r3 = pw
        .append(a3, RecordKind::ArticleRaw, &raw3)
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
        frames: 3,
        bytes: pw.current_offset() as i64,
        live_frames: 3,
        live_bytes: i64::from(
            r1.comp_len + r2.comp_len + r3.comp_len,
        ),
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
                    mime_class: Some(classify_raw(&raw1).as_i64()),
                    extra: None,
                },
                FetchedBodyUpdate {
                    aid: a2,
                    loc: r2.loc,
                    body_h: [2u8; 16],
                    bytes: i64::from(r2.raw_len),
                    mime_class: Some(classify_raw(&raw2).as_i64()),
                    extra: None,
                },
                FetchedBodyUpdate {
                    aid: a3,
                    loc: r3.loc,
                    body_h: [3u8; 16],
                    bytes: i64::from(r3.raw_len),
                    mime_class: Some(classify_raw(&raw3).as_i64()),
                    extra: None,
                },
            ],
            Some(meta),
        )
        .map_err(|e| e.to_string())?;
    writer.shutdown().map_err(|e| e.to_string())?;

    // Sub-test 1: Standalone `nnusctl show --db ... --json`.
    let out_standalone = Command::new(&nnusctl)
        .args([
            "show",
            &a3.get().to_string(),
            "--db",
            &db.display().to_string(),
            "--json",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !out_standalone.status.success() {
        return Err(format!(
            "standalone show failed: {}",
            String::from_utf8_lossy(&out_standalone.stderr)
        ));
    }
    let j3: Value = serde_json::from_slice(&out_standalone.stdout)
        .map_err(|e| e.to_string())?;
    let parts3 = j3["parts"]
        .as_array()
        .ok_or_else(|| "missing parts".to_owned())?;
    assert!(
        parts3.iter().any(|p| p["kind"] == "image"
            && p["w"] == 16
            && p["h"] == 16),
        "expected probed 16x16 PNG part: {parts3:?}"
    );
    assert!(
        parts3
            .iter()
            .any(|p| p["kind"] == "attachment"
                && p["name"] == "spec.pdf"),
        "expected spec.pdf attachment part: {parts3:?}"
    );

    // Sub-test 2: Daemon with real tmpfs XDG_RUNTIME_DIR and 64 KiB
    // session quota -> verify staging bypass AND LRU eviction!
    if let Ok(rt_dir) = env::var("XDG_RUNTIME_DIR")
        && Path::new(&rt_dir).is_dir()
    {
        let rt_sub = PathBuf::from(&rt_dir)
            .join(format!("nnus-mime-rt-{}", std::process::id()));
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
            return Err("nnusd socket did not appear".to_owned());
        }

        // Open a single persistent session to observe LRU eviction
        // between article 1 (>40 KiB) and article 2 (>40 KiB) under
        // the 65,536-byte session cap.
        let mut stream =
            UnixStream::connect(&sock).map_err(|e| e.to_string())?;
        let (h_val, _) = rpc_roundtrip(
            &mut stream,
            1,
            "hello",
            serde_json::to_value(&HelloParams {
                proto: PROTOCOL_VERSION,
                client: "mime-test".to_owned(),
                emacs: None,
                session: "m7-lru-sess".to_owned(),
            })
            .map_err(|e| e.to_string())?,
        )?;
        let hello: HelloResult = serde_json::from_value(h_val)
            .map_err(|e| e.to_string())?;
        assert!(hello.stage.is_some(), "expected tmpfs stage active");

        let (g1_val, _) = rpc_roundtrip(
            &mut stream,
            2,
            "article.get",
            serde_json::to_value(&ArticleGetParams {
                aid: a1.get(),
                prefer: vec!["text/plain".to_owned()],
                raw: false,
                quote_fold: true,
                headers: nnus_proto::ArticleHeadersWire::Standard,
                charset: None,
                wash: None,
                select: false,
                view: None,
                group: None,
                fetch: true,
            })
            .map_err(|e| e.to_string())?,
        )?;
        let g1: ArticleGetResult = serde_json::from_value(g1_val)
            .map_err(|e| e.to_string())?;
        let f1 =
            g1.parts.iter().find_map(|p| p.file.clone()).ok_or_else(
                || "expected staged diff for aid 1".to_owned(),
            )?;
        assert!(Path::new(&f1).exists());

        // Fetch aid 2 (> 40 KiB) -> 42K + 42K > 64K -> must evict f1!
        let (g2_val, _) = rpc_roundtrip(
            &mut stream,
            3,
            "article.get",
            serde_json::to_value(&ArticleGetParams {
                aid: a2.get(),
                prefer: vec!["text/plain".to_owned()],
                raw: false,
                quote_fold: true,
                headers: nnus_proto::ArticleHeadersWire::Standard,
                charset: None,
                wash: None,
                select: false,
                view: None,
                group: None,
                fetch: true,
            })
            .map_err(|e| e.to_string())?,
        )?;
        let g2: ArticleGetResult = serde_json::from_value(g2_val)
            .map_err(|e| e.to_string())?;
        let f2 =
            g2.parts.iter().find_map(|p| p.file.clone()).ok_or_else(
                || "expected staged diff for aid 2".to_owned(),
            )?;
        assert!(Path::new(&f2).exists());
        assert!(
            !Path::new(&f1).exists(),
            "LRU should have evicted oldest staged file {f1}"
        );

        // Same-session re-hello must be idempotent and MUST NOT
        // delete live staged files (`f2` stays on disk).
        let (h_same, _) = rpc_roundtrip(
            &mut stream,
            30,
            "hello",
            serde_json::to_value(&HelloParams {
                proto: PROTOCOL_VERSION,
                client: "mime-test".to_owned(),
                emacs: None,
                session: "m7-lru-sess".to_owned(),
            })
            .map_err(|e| e.to_string())?,
        )?;
        let same_hello: HelloResult = serde_json::from_value(h_same)
            .map_err(|e| e.to_string())?;
        assert_eq!(same_hello.stage, hello.stage);
        assert!(
            Path::new(&f2).exists(),
            "same-session re-hello deleted live staged file {f2}"
        );

        // Verify `article.get(raw=true)` returns ArticleGetResult
        // (single `message/rfc822` part), not ArticleRawResult.
        let (gr_val, _) = rpc_roundtrip(
            &mut stream,
            4,
            "article.get",
            serde_json::to_value(&ArticleGetParams {
                aid: a1.get(),
                prefer: vec!["text/plain".to_owned()],
                raw: true,
                quote_fold: true,
                headers: nnus_proto::ArticleHeadersWire::Standard,
                charset: None,
                wash: None,
                select: false,
                view: None,
                group: None,
                fetch: true,
            })
            .map_err(|e| e.to_string())?,
        )?;
        let gr: ArticleGetResult = serde_json::from_value(gr_val)
            .map_err(|e| e.to_string())?;
        assert_eq!(gr.aid, a1.get());
        assert_eq!(gr.parts.len(), 1);
        assert_eq!(gr.parts[0].mime, "message/rfc822");

        // Second connection without hello must get `hello_required`.
        let mut s_unauth =
            UnixStream::connect(&sock).map_err(|e| e.to_string())?;
        let env = RequestEnvelope {
            i: 1,
            m: "stage.stats".to_owned(),
            p: serde_json::json!({}),
        };
        let frame =
            RawFrame::from_json(FrameKind::Request, &env, Vec::new())
                .map_err(|e| e.to_string())?;
        frame.write_to(&mut s_unauth).map_err(|e| e.to_string())?;
        let err_reply = RawFrame::read_from(&mut s_unauth)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                "EOF waiting for hello_required".to_owned()
            })?;
        assert_eq!(err_reply.kind, FrameKind::Error);
        assert!(
            String::from_utf8_lossy(&err_reply.json)
                .contains("hello_required")
        );

        // Duplicate active session ID must be rejected
        // (`session_in_use`).
        let dup_env = RequestEnvelope {
            i: 2,
            m: "hello".to_owned(),
            p: serde_json::to_value(&HelloParams {
                proto: PROTOCOL_VERSION,
                client: "m7-dup".to_owned(),
                emacs: None,
                session: "m7-lru-sess".to_owned(),
            })
            .map_err(|e| e.to_string())?,
        };
        RawFrame::from_json(FrameKind::Request, &dup_env, Vec::new())
            .map_err(|e| e.to_string())?
            .write_to(&mut s_unauth)
            .map_err(|e| e.to_string())?;
        let dup_reply = RawFrame::read_from(&mut s_unauth)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                "EOF waiting for session_in_use".to_owned()
            })?;
        assert_eq!(dup_reply.kind, FrameKind::Error);
        assert!(
            String::from_utf8_lossy(&dup_reply.json)
                .contains("session_in_use")
        );
        // Re-hello on an already-authenticated second connection with
        // an in-use session ID must return `session_in_use` AND
        // preserve that connection's existing active session.
        let (h_other, _) = rpc_roundtrip(
            &mut s_unauth,
            3,
            "hello",
            serde_json::to_value(&HelloParams {
                proto: PROTOCOL_VERSION,
                client: "m7-other".to_owned(),
                emacs: None,
                session: "m7-other-sess".to_owned(),
            })
            .map_err(|e| e.to_string())?,
        )?;
        let other_hello: HelloResult =
            serde_json::from_value(h_other)
                .map_err(|e| e.to_string())?;
        assert!(other_hello.stage.is_some());

        let dup_rehello = RequestEnvelope {
            i: 4,
            m: "hello".to_owned(),
            p: serde_json::to_value(&HelloParams {
                proto: PROTOCOL_VERSION,
                client: "m7-other".to_owned(),
                emacs: None,
                session: "m7-lru-sess".to_owned(),
            })
            .map_err(|e| e.to_string())?,
        };
        RawFrame::from_json(
            FrameKind::Request,
            &dup_rehello,
            Vec::new(),
        )
        .map_err(|e| e.to_string())?
        .write_to(&mut s_unauth)
        .map_err(|e| e.to_string())?;
        let rehello_err = RawFrame::read_from(&mut s_unauth)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| {
                "EOF waiting for rehello session_in_use".to_owned()
            })?;
        assert_eq!(rehello_err.kind, FrameKind::Error);
        assert!(
            String::from_utf8_lossy(&rehello_err.json)
                .contains("session_in_use")
        );

        // Existing `m7-other-sess` must still be active and usable!
        let (st_after, _) = rpc_roundtrip(
            &mut s_unauth,
            5,
            "stage.stats",
            serde_json::json!({}),
        )?;
        let st_after_parsed: StageStatsResult =
            serde_json::from_value(st_after)
                .map_err(|e| e.to_string())?;
        assert!(st_after_parsed.sessions >= 2);
        drop(s_unauth);

        // Verify `nnusctl show --raw --socket --json` materializes
        // raw bytes without exposing a dangling stage `file` path.
        let raw_show = Command::new(&nnusctl)
            .env("XDG_RUNTIME_DIR", &rt_sub)
            .args([
                "show",
                &a1.get().to_string(),
                "--raw",
                "--socket",
                &sock.display().to_string(),
                "--json",
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if !raw_show.status.success() {
            return Err(format!(
                "show --raw --json failed: {}",
                String::from_utf8_lossy(&raw_show.stderr)
            ));
        }
        let raw_json: Value =
            serde_json::from_slice(&raw_show.stdout)
                .map_err(|e| e.to_string())?;
        assert!(
            raw_json.get("file").is_none(),
            "show --raw --json must not expose dangling stage file"
        );
        assert!(
            raw_json["text"]
                .as_str()
                .is_some_and(|t| t.contains("diff --git a/src/a.c"))
        );

        // Verify `nnusctl stage stats --json` reports the eviction.
        let st_out = Command::new(&nnusctl)
            .env("XDG_RUNTIME_DIR", &rt_sub)
            .args([
                "stage",
                "stats",
                "--socket",
                &sock.display().to_string(),
                "--json",
            ])
            .output()
            .map_err(|e| e.to_string())?;
        if !st_out.status.success() {
            return Err(format!(
                "stage stats failed: {}",
                String::from_utf8_lossy(&st_out.stderr)
            ));
        }
        let stats: StageStatsResult =
            serde_json::from_slice(&st_out.stdout)
                .map_err(|e| e.to_string())?;
        assert!(stats.enabled);
        assert!(
            stats.evictions >= 1,
            "expected >=1 eviction: {stats:?}"
        );
        assert!(stats.bytes_used <= 65_536);

        drop(stream);
        drop(_guard);
        let _ = fs::remove_dir_all(&rt_sub);
    }

    // Sub-test 3: Degraded mode without XDG_RUNTIME_DIR -> in-band
    // blob delivery of > 40 KiB patch, stage.enabled == false.
    let sock_deg = work.join("nnusd-deg.sock");
    let child_deg = Command::new(&nnusd)
        .env_remove("XDG_RUNTIME_DIR")
        .env("XDG_STATE_HOME", work.join("state"))
        .args([
            "--foreground",
            "--socket",
            &sock_deg.display().to_string(),
            "--db",
            &db.display().to_string(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    let _guard_deg = ChildGuard(child_deg);
    if !wait_for_socket(&sock_deg, Duration::from_secs(5)) {
        return Err("degraded nnusd socket did not appear".to_owned());
    }

    // Direct RPC check: degraded daemon delivers > 32 KiB diff
    // in-band with zero staged files.
    let mut deg_stream =
        UnixStream::connect(&sock_deg).map_err(|e| e.to_string())?;
    let _ = rpc_roundtrip(
        &mut deg_stream,
        1,
        "hello",
        serde_json::to_value(&HelloParams {
            proto: PROTOCOL_VERSION,
            client: "m7-deg".to_owned(),
            emacs: None,
            session: "m7-deg-sess".to_owned(),
        })
        .map_err(|e| e.to_string())?,
    )?;
    let (deg_val, deg_blob) = rpc_roundtrip(
        &mut deg_stream,
        2,
        "article.get",
        serde_json::to_value(&ArticleGetParams {
            aid: a1.get(),
            prefer: vec!["text/plain".to_owned()],
            raw: false,
            quote_fold: true,
            headers: nnus_proto::ArticleHeadersWire::Standard,
            charset: None,
            wash: None,
            select: false,
            view: None,
            group: None,
            fetch: true,
        })
        .map_err(|e| e.to_string())?,
    )?;
    let deg_wire: ArticleGetResult =
        serde_json::from_value(deg_val).map_err(|e| e.to_string())?;
    assert!(
        deg_wire.parts.iter().all(|p| p.file.is_none()),
        "degraded mode must never stage files"
    );
    assert!(
        deg_wire.parts.iter().any(|p| p.kind == "diff"
            && p.blob.is_some()
            && p.bytes > 32_768),
        "expected >32 KiB diff delivered in-band"
    );
    assert!(deg_blob.len() > 32_768);
    drop(deg_stream);

    // CLI `nnusctl show --socket --json` must return self-contained
    // JSON with materialized text and no dangling stage file paths.
    let deg_show = Command::new(&nnusctl)
        .env_remove("XDG_RUNTIME_DIR")
        .args([
            "show",
            &a1.get().to_string(),
            "--socket",
            &sock_deg.display().to_string(),
            "--json",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !deg_show.status.success() {
        return Err(format!(
            "degraded show failed: {}",
            String::from_utf8_lossy(&deg_show.stderr)
        ));
    }
    let deg_json: Value = serde_json::from_slice(&deg_show.stdout)
        .map_err(|e| e.to_string())?;
    let deg_parts = deg_json["parts"]
        .as_array()
        .ok_or_else(|| "missing parts in show --json".to_owned())?;
    assert!(
        deg_parts.iter().all(|p| p.get("file").is_none()),
        "show --json must not expose dangling stage file paths"
    );
    assert!(
        deg_parts.iter().any(|p| p["kind"] == "diff"
            && p["text"].as_str().is_some_and(|t| t.len() > 32_768)),
        "expected materialized >32 KiB diff text in show --json"
    );

    let deg_stats_out = Command::new(&nnusctl)
        .env_remove("XDG_RUNTIME_DIR")
        .args([
            "stage",
            "stats",
            "--socket",
            &sock_deg.display().to_string(),
            "--json",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    let deg_stats: StageStatsResult =
        serde_json::from_slice(&deg_stats_out.stdout)
            .map_err(|e| e.to_string())?;
    assert!(!deg_stats.enabled);

    drop(_guard_deg);

    // Stopped daemon must return exit code 3.
    let missing_sock = work.join("no-such-nnusd.sock");
    for cmd_args in [
        vec!["ping", "--socket"],
        vec!["stage", "stats", "--socket"],
        vec!["show", "1", "--socket"],
    ] {
        let mut full_args: Vec<String> =
            cmd_args.into_iter().map(str::to_owned).collect();
        full_args.push(missing_sock.display().to_string());
        let st = Command::new(&nnusctl)
            .args(&full_args)
            .output()
            .map_err(|e| e.to_string())?;
        assert_eq!(
            st.status.code(),
            Some(3),
            "expected exit 3 for {full_args:?}, got {:?}",
            st.status.code()
        );
    }

    let _ = fs::remove_dir_all(&work);
    Ok(())
}

#[test]
fn forgotten_batch_fetch_skips_and_explicit_show_restores()
-> Result<(), String> {
    use nnus_store::{FetchSelector, OverviewRow, StoreReader};
    use nnus_sync::{FetchConfig, fetch_nntp_bodies};
    use nnus_testkit::mock_nntp::{
        MockArticle, MockGroup, MockNntpServer, MockNntpState,
    };

    let nnusd = find_bin("nnusd")?;
    let nnusctl = find_bin("nnusctl")?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;

    let mut state = MockNntpState::default();
    let raw_standalone = concat!(
        "From: Alice <alice@example.org>\r\n",
        "Subject: Restored Standalone Title\r\n",
        "Date: Fri, 26 Dec 2026 08:00:00 +0000\r\n",
        "Message-ID: <fg-standalone@test.local>\r\n",
        "References: <root-ref@test.local>\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Standalone body text restored from NNTP.\r\n"
    )
    .as_bytes()
    .to_vec();
    let raw_daemon = concat!(
        "From: Bob <bob@example.org>\r\n",
        "Subject: Restored Daemon Title\r\n",
        "Date: Fri, 26 Dec 2026 08:01:00 +0000\r\n",
        "Message-ID: <fg-daemon@test.local>\r\n",
        "References: <root-ref@test.local>\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Daemon IPC body text restored from NNTP.\r\n"
    )
    .as_bytes()
    .to_vec();
    state.by_mid.insert(
        "<fg-standalone@test.local>".to_owned(),
        raw_standalone.clone(),
    );
    state.by_mid.insert(
        "<fg-daemon@test.local>".to_owned(),
        raw_daemon.clone(),
    );
    let mut grp = MockGroup {
        low: 1,
        high: 3,
        ..MockGroup::default()
    };
    grp.articles.insert(
        1,
        MockArticle {
            num: 1,
            subject: "Restored Standalone Title".to_owned(),
            from: "Alice <alice@example.org>".to_owned(),
            date: "Fri, 26 Dec 2026 08:00:00 +0000".to_owned(),
            message_id: "<fg-standalone@test.local>".to_owned(),
            references: "<root-ref@test.local>".to_owned(),
            bytes: raw_standalone.len() as i64,
            lines: 8,
            xref: None,
        },
    );
    grp.articles.insert(
        2,
        MockArticle {
            num: 2,
            subject: "Restored Daemon Title".to_owned(),
            from: "Bob <bob@example.org>".to_owned(),
            date: "Fri, 26 Dec 2026 08:01:00 +0000".to_owned(),
            message_id: "<fg-daemon@test.local>".to_owned(),
            references: "<root-ref@test.local>".to_owned(),
            bytes: raw_daemon.len() as i64,
            lines: 8,
            xref: None,
        },
    );
    state.groups.insert("g.fg".to_owned(), grp);
    // Note: <fg-gone@test.local> is intentionally absent from by_mid
    // so ARTICLE <fg-gone@test.local> returns 430.

    let srv = rt
        .block_on(MockNntpServer::start(state))
        .map_err(|e| e.to_string())?;
    let ep = srv.endpoint();

    let work = temp_dir("fg-restore");
    let db = work.join("meta.sqlite");
    let cache_dir = work.join("cache");
    fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct_cfg = serde_json::json!({ "endpoint": ep }).to_string();
    let acct = w
        .ensure_server("nntp", "mock", &acct_cfg)
        .map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    for (num, mid) in [
        (1u32, "<fg-standalone@test.local>"),
        (2u32, "<fg-daemon@test.local>"),
        (3u32, "<fg-gone@test.local>"),
    ] {
        rows.push(
            OverviewRow::from_fields(
                "g.fg",
                num,
                "Old".to_owned(),
                "Old <o@ex>".to_owned(),
                "Fri, 26 Dec 2026 07:00:00 +0000",
                mid,
                "",
                Some(100),
                Some(4),
            )
            .ok_or_else(|| "bad row".to_owned())?,
        );
    }
    let _ =
        w.import_overviews(acct, rows).map_err(|e| e.to_string())?;

    let (aid_sa, aid_dm, aid_gone): (i64, i64, i64) = w
        .with_write_tx(|tx| {
            tx.execute(
                concat!(
                    "UPDATE article SET xflags = xflags | 4, ",
                    "subject = NULL, author = NULL, refs = NULL"
                ),
                [],
            )?;
            tx.execute("DELETE FROM index_queue", [])?;
            let a1: i64 = tx.query_row(
                concat!(
                    "SELECT id FROM article ",
                    "WHERE mid = 'fg-standalone@test.local'"
                ),
                [],
                |r| r.get(0),
            )?;
            let a2: i64 = tx.query_row(
                concat!(
                    "SELECT id FROM article ",
                    "WHERE mid = 'fg-daemon@test.local'"
                ),
                [],
                |r| r.get(0),
            )?;
            let a3: i64 = tx.query_row(
                concat!(
                    "SELECT id FROM article ",
                    "WHERE mid = 'fg-gone@test.local'"
                ),
                [],
                |r| r.get(0),
            )?;
            Ok((a1, a2, a3))
        })
        .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    // 1. Batch fetch must skip all Forgotten rows (planned == 0).
    let fetch_rep = rt
        .block_on(nnus_testkit::harness::with_test_store(
            &db,
            |w, r| {
                let cfg = FetchConfig {
                    endpoint: ep.clone(),
                    group: "g.fg".to_owned(),
                    selector: FetchSelector::All,
                    cache_dir: cache_dir.clone(),
                    dict_path: None,
                    max_conns: 1,
                    batch_size: 10,
                    connect: None,
                    auth: None,
                    pool: None,
                };
                async move { fetch_nntp_bodies(&w, &r, &cfg).await }
            },
        ))
        .map_err(|e| e.to_string())?;
    assert_eq!(fetch_rep.planned, 0);
    assert_eq!(fetch_rep.fetched, 0);

    // 2. Explicit standalone `nnusctl show` restores headers + body,
    //    clears xflags.forgotten, upgrades state=2, writes op=2.
    let sa_out = Command::new(&nnusctl)
        .args([
            "show",
            &aid_sa.to_string(),
            "--db",
            &db.display().to_string(),
            "--json",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !sa_out.status.success() {
        return Err(format!(
            "standalone show failed: {}",
            String::from_utf8_lossy(&sa_out.stderr)
        ));
    }
    let sa_json: Value = serde_json::from_slice(&sa_out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(sa_json["state"].as_i64(), Some(2));
    assert!(
        sa_json["parts"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("Standalone body text restored")
    );
    // Standalone restore (no daemon index worker running yet) must
    // enqueue an `op = 2` (body upsert) entry in `index_queue`.
    {
        let pre_reader =
            StoreReader::open(&db).map_err(|e| e.to_string())?;
        let pre_iq: i64 = pre_reader
            .with_conn(|c| {
                let n: i64 = c.query_row(
                    concat!(
                        "SELECT COUNT(*) FROM index_queue ",
                        "WHERE aid = ?1 AND op = 2"
                    ),
                    [aid_sa],
                    |r| r.get(0),
                )?;
                Ok(n)
            })
            .map_err(|e| e.to_string())?;
        assert_eq!(pre_iq, 1);
    }

    // 3. Explicit daemon `article.get` restores second Forgotten row.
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
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let _guard = ChildGuard(child);
    assert!(wait_for_socket(&sock, Duration::from_secs(5)));

    let dm_out = Command::new(&nnusctl)
        .args([
            "show",
            &aid_dm.to_string(),
            "--socket",
            &sock.display().to_string(),
            "--json",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !dm_out.status.success() {
        return Err(format!(
            "daemon show failed: {}",
            String::from_utf8_lossy(&dm_out.stderr)
        ));
    }
    let dm_json: Value = serde_json::from_slice(&dm_out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(dm_json["state"].as_i64(), Some(2));
    assert!(
        dm_json["parts"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("Daemon IPC body text restored")
    );
    // Confirm daemon restore also updated the search index via
    // `index_queue(op = 2)`.
    let sr_out = Command::new(&nnusctl)
        .args([
            "rpc",
            "search.query",
            r#"{"q":"body:restored","scope":"all"}"#,
            "--socket",
            &sock.display().to_string(),
        ])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(
        sr_out.status.success(),
        "search after restore failed: {}",
        String::from_utf8_lossy(&sr_out.stderr)
    );
    let sr_json: Value = serde_json::from_slice(&sr_out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(sr_json["total"].as_u64(), Some(2));

    // 4. Remote 430 sets remote_absent and keeps Forgotten intact.
    let gone_out = Command::new(&nnusctl)
        .args([
            "show",
            &aid_gone.to_string(),
            "--socket",
            &sock.display().to_string(),
        ])
        .output()
        .map_err(|e| e.to_string())?;
    assert!(!gone_out.status.success());

    // Verify DB state for all 3 rows.
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    reader
        .with_conn(|c| {
            for (aid, exp_subj, exp_auth) in [
                (
                    aid_sa,
                    "Restored Standalone Title",
                    "Alice <alice@example.org>",
                ),
                (
                    aid_dm,
                    "Restored Daemon Title",
                    "Bob <bob@example.org>",
                ),
            ] {
                let (st, xf, subj, auth, has_refs, loc): (
                    i64,
                    i64,
                    Option<String>,
                    Option<String>,
                    bool,
                    Option<i64>,
                ) = c.query_row(
                    concat!(
                        "SELECT state, xflags, subject, author, ",
                        "refs IS NOT NULL, loc FROM article ",
                        "WHERE id = ?1"
                    ),
                    [aid],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                        ))
                    },
                )?;
                assert_eq!(st, 2);
                assert_eq!(xf & (1 << 2), 0);
                assert_eq!(subj.as_deref(), Some(exp_subj));
                assert_eq!(auth.as_deref(), Some(exp_auth));
                assert!(has_refs);
                assert!(loc.is_some());
            }

            let (gst, gxf, gsubj, gloc): (
                i64,
                i64,
                Option<String>,
                Option<i64>,
            ) = c.query_row(
                concat!(
                    "SELECT state, xflags, subject, loc ",
                    "FROM article WHERE id = ?1"
                ),
                [aid_gone],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?;
            assert_eq!(gst, 1);
            assert_eq!(gxf & 1, 1, "430 must set remote_absent");
            assert_eq!(
                gxf & (1 << 2),
                1 << 2,
                "430 must keep forgotten"
            );
            assert!(gsubj.is_none());
            assert!(gloc.is_none());
            Ok(())
        })
        .map_err(|e| e.to_string())?;

    let v = reader.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {:?}", v.errors);

    // Verify flat `cache/g1/` layout with zero `g1/g1` nesting.
    assert!(
        !cache_dir.join("g1").join("g1").exists(),
        "nested cache/g1/g1 directory must not be created"
    );
    let expected_gen_dir = cache_dir.join("g1");
    reader
        .with_conn(|c| {
            let mut stmt = c.prepare(
                "SELECT path FROM pack WHERE pool = 1 ORDER BY id",
            )?;
            let paths: Vec<String> = stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            assert_eq!(paths.len(), 2);
            for p in &paths {
                assert_eq!(
                    Path::new(p).parent(),
                    Some(expected_gen_dir.as_path()),
                    "unexpected pack path {p}"
                );
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;

    drop(reader);
    drop(_guard);
    drop(srv);
    let _ = fs::remove_dir_all(&work);
    Ok(())
}

#[test]
fn concurrent_daemon_forgotten_restores_do_not_race_or_corrupt()
-> Result<(), String> {
    use nnus_store::{OverviewRow, StoreReader};
    use nnus_testkit::mock_nntp::{
        MockArticle, MockGroup, MockNntpServer, MockNntpState,
    };

    let nnusd = find_bin("nnusd")?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;

    let mut state = MockNntpState::default();
    let raw_a = concat!(
        "From: Alpha <a@example.org>\r\n",
        "Subject: Concurrent Alpha\r\n",
        "Date: Fri, 26 Dec 2026 09:00:00 +0000\r\n",
        "Message-ID: <conc-a@test.local>\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "BODY-ALPHA-UNIQUE-PAYLOAD\r\n"
    )
    .as_bytes()
    .to_vec();
    let raw_b = concat!(
        "From: Beta <b@example.org>\r\n",
        "Subject: Concurrent Beta\r\n",
        "Date: Fri, 26 Dec 2026 09:01:00 +0000\r\n",
        "Message-ID: <conc-b@test.local>\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "BODY-BETA-UNIQUE-PAYLOAD\r\n"
    )
    .as_bytes()
    .to_vec();
    state
        .by_mid
        .insert("<conc-a@test.local>".to_owned(), raw_a.clone());
    state
        .by_mid
        .insert("<conc-b@test.local>".to_owned(), raw_b.clone());
    let mut grp = MockGroup {
        low: 1,
        high: 2,
        ..MockGroup::default()
    };
    grp.articles.insert(
        1,
        MockArticle {
            num: 1,
            subject: "Concurrent Alpha".to_owned(),
            from: "Alpha <a@example.org>".to_owned(),
            date: "Fri, 26 Dec 2026 09:00:00 +0000".to_owned(),
            message_id: "<conc-a@test.local>".to_owned(),
            references: String::new(),
            bytes: raw_a.len() as i64,
            lines: 6,
            xref: None,
        },
    );
    grp.articles.insert(
        2,
        MockArticle {
            num: 2,
            subject: "Concurrent Beta".to_owned(),
            from: "Beta <b@example.org>".to_owned(),
            date: "Fri, 26 Dec 2026 09:01:00 +0000".to_owned(),
            message_id: "<conc-b@test.local>".to_owned(),
            references: String::new(),
            bytes: raw_b.len() as i64,
            lines: 6,
            xref: None,
        },
    );
    state.groups.insert("g.conc".to_owned(), grp);

    let srv = rt
        .block_on(MockNntpServer::start(state))
        .map_err(|e| e.to_string())?;
    let ep = srv.endpoint();

    let work = temp_dir("fg-conc");
    let db = work.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let acct_cfg = serde_json::json!({ "endpoint": ep }).to_string();
    let acct = w
        .ensure_server("nntp", "mock", &acct_cfg)
        .map_err(|e| e.to_string())?;
    let rows = vec![
        OverviewRow::from_fields(
            "g.conc",
            1,
            "OldA".to_owned(),
            "Old <o@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:00:00 +0000",
            "<conc-a@test.local>",
            "",
            Some(100),
            Some(4),
        )
        .ok_or_else(|| "bad row a".to_owned())?,
        OverviewRow::from_fields(
            "g.conc",
            2,
            "OldB".to_owned(),
            "Old <o@ex>".to_owned(),
            "Fri, 26 Dec 2026 07:01:00 +0000",
            "<conc-b@test.local>",
            "",
            Some(100),
            Some(4),
        )
        .ok_or_else(|| "bad row b".to_owned())?,
    ];
    let _ =
        w.import_overviews(acct, rows).map_err(|e| e.to_string())?;
    let (aid_a, aid_b): (i64, i64) = w
        .with_write_tx(|tx| {
            tx.execute(
                concat!(
                    "UPDATE article SET xflags = xflags | 4, ",
                    "subject = NULL, author = NULL, refs = NULL"
                ),
                [],
            )?;
            let a: i64 = tx.query_row(
                concat!(
                    "SELECT id FROM article ",
                    "WHERE mid = 'conc-a@test.local'"
                ),
                [],
                |r| r.get(0),
            )?;
            let b: i64 = tx.query_row(
                concat!(
                    "SELECT id FROM article ",
                    "WHERE mid = 'conc-b@test.local'"
                ),
                [],
                |r| r.get(0),
            )?;
            Ok((a, b))
        })
        .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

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
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let _guard = ChildGuard(child);
    assert!(wait_for_socket(&sock, Duration::from_secs(5)));

    // Launch 4 concurrent UDS sessions hitting both distinct and
    // identical Forgotten articles simultaneously.
    let plan = [
        ("conc-s1", aid_a, "BODY-ALPHA-UNIQUE-PAYLOAD"),
        ("conc-s2", aid_b, "BODY-BETA-UNIQUE-PAYLOAD"),
        ("conc-s3", aid_a, "BODY-ALPHA-UNIQUE-PAYLOAD"),
        ("conc-s4", aid_b, "BODY-BETA-UNIQUE-PAYLOAD"),
    ];
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
    let mut handles = Vec::new();
    for (sess, target_aid, needle) in plan {
        let sp = sock.clone();
        let bar = std::sync::Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<(), String> {
            let mut stream = UnixStream::connect(&sp)
                .map_err(|e| format!("{sess} connect: {e}"))?;
            let hp = HelloParams {
                proto: PROTOCOL_VERSION,
                client: "m7-conc-test".to_owned(),
                emacs: None,
                session: sess.to_owned(),
            };
            let (hv, _) = rpc_roundtrip(
                &mut stream,
                1,
                "hello",
                serde_json::to_value(&hp)
                    .map_err(|e| e.to_string())?,
            )?;
            let _: HelloResult = serde_json::from_value(hv)
                .map_err(|e| e.to_string())?;

            bar.wait();

            let gp = ArticleGetParams {
                aid: target_aid,
                prefer: vec!["text/plain".to_owned()],
                raw: false,
                quote_fold: true,
                headers: nnus_proto::ArticleHeadersWire::Standard,
                charset: None,
                wash: None,
                select: false,
                view: None,
                group: None,
                fetch: true,
            };
            let (gv, blob) = rpc_roundtrip(
                &mut stream,
                2,
                "article.get",
                serde_json::to_value(&gp)
                    .map_err(|e| e.to_string())?,
            )?;
            let res: ArticleGetResult = serde_json::from_value(gv)
                .map_err(|e| e.to_string())?;
            if res.state != 2 {
                return Err(format!(
                    "{sess}: expected state 2, got {}",
                    res.state
                ));
            }
            let txt = String::from_utf8_lossy(&blob);
            if !txt.contains(needle) {
                return Err(format!(
                    "{sess}: missing '{needle}' in '{txt}'"
                ));
            }
            Ok(())
        }));
    }
    for h in handles {
        h.join().map_err(|_| "worker panicked".to_owned())??;
    }

    // Re-read both articles after concurrent restore to confirm zero
    // pack truncation or cross-article corruption.
    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = reader.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "verify failed: {:?}", v.errors);
    assert!(!work.join("cache").join("g1").join("g1").exists());
    drop(reader);
    drop(_guard);
    drop(srv);
    let _ = fs::remove_dir_all(&work);
    Ok(())
}

#[test]
fn daemon_article_get_fetch_select_headers_charset_and_ephemeral()
-> Result<(), String> {
    use nnus_proto::ErrorEnvelope;
    use nnus_store::{OverviewRow, StoreReader};
    use nnus_testkit::mock_nntp::{
        MockArticle, MockGroup, MockNntpServer, MockNntpState,
    };

    let nnusd = find_bin("nnusd")?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;

    let mut state = MockNntpState::default();
    let mut grp_a = MockGroup {
        low: 1,
        high: 3,
        ..MockGroup::default()
    };
    let mut gbk_raw = Vec::new();
    gbk_raw.extend_from_slice(
        concat!(
            "From: Alice <a@example.org>\r\n",
            "Newsgroups: g.main,g.sib\r\n",
            "Subject: Fetch and select\r\n",
            "Date: Sun, 27 Dec 2026 10:00:00 +0000\r\n",
            "Message-ID: <sel-1@test.local>\r\n",
            "X-Custom-Header: custom-val\r\n",
            "Content-Type: text/plain; charset=iso-8859-1\r\n\r\n"
        )
        .as_bytes(),
    );
    gbk_raw
        .extend_from_slice(&[0xD6u8, 0xD0, 0xCE, 0xC4, b'\r', b'\n']);
    let raw2 = concat!(
        "From: Bob <b@example.org>\r\n",
        "Newsgroups: g.main\r\n",
        "Subject: Ticked article\r\n",
        "Date: Sun, 27 Dec 2026 10:01:00 +0000\r\n",
        "Message-ID: <sel-2@test.local>\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Keep my tick mark.\r\n"
    )
    .as_bytes()
    .to_vec();
    let raw3 = concat!(
        "From: Carol <c@example.org>\r\n",
        "Newsgroups: g.main\r\n",
        "Subject: Ephemeral article\r\n",
        "Date: Sun, 27 Dec 2026 10:02:00 +0000\r\n",
        "Message-ID: <sel-3@test.local>\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Ephemeral body.\r\n"
    )
    .as_bytes()
    .to_vec();

    state
        .by_mid
        .insert("<sel-1@test.local>".to_owned(), gbk_raw.clone());
    state
        .by_mid
        .insert("<sel-2@test.local>".to_owned(), raw2.clone());
    state
        .by_mid
        .insert("<sel-3@test.local>".to_owned(), raw3.clone());
    grp_a.articles.insert(
        1,
        MockArticle {
            num: 1,
            message_id: "<sel-1@test.local>".to_owned(),
            subject: "Fetch and select".to_owned(),
            from: "Alice <a@example.org>".to_owned(),
            date: "Sun, 27 Dec 2026 10:00:00 +0000".to_owned(),
            references: String::new(),
            bytes: gbk_raw.len() as i64,
            lines: 2,
            xref: Some("mock g.main:1 g.sib:10".to_owned()),
        },
    );
    grp_a.articles.insert(
        2,
        MockArticle {
            num: 2,
            message_id: "<sel-2@test.local>".to_owned(),
            subject: "Ticked article".to_owned(),
            from: "Bob <b@example.org>".to_owned(),
            date: "Sun, 27 Dec 2026 10:01:00 +0000".to_owned(),
            references: String::new(),
            bytes: raw2.len() as i64,
            lines: 2,
            xref: None,
        },
    );
    grp_a.articles.insert(
        3,
        MockArticle {
            num: 3,
            message_id: "<sel-3@test.local>".to_owned(),
            subject: "Ephemeral article".to_owned(),
            from: "Carol <c@example.org>".to_owned(),
            date: "Sun, 27 Dec 2026 10:02:00 +0000".to_owned(),
            references: String::new(),
            bytes: raw3.len() as i64,
            lines: 2,
            xref: None,
        },
    );
    let mut grp_b = MockGroup {
        low: 10,
        high: 10,
        ..MockGroup::default()
    };
    grp_b.articles.insert(
        10,
        MockArticle {
            num: 10,
            message_id: "<sel-1@test.local>".to_owned(),
            subject: "Fetch and select".to_owned(),
            from: "Alice <a@example.org>".to_owned(),
            date: "Sun, 27 Dec 2026 10:00:00 +0000".to_owned(),
            references: String::new(),
            bytes: gbk_raw.len() as i64,
            lines: 2,
            xref: Some("mock g.main:1 g.sib:10".to_owned()),
        },
    );
    state.groups.insert("g.main".to_owned(), grp_a);
    state.groups.insert("g.sib".to_owned(), grp_b);

    let srv = rt
        .block_on(MockNntpServer::start(state))
        .map_err(|e| e.to_string())?;
    let ep = srv.endpoint();

    let work = temp_dir("art-select");
    let db = work.join("meta.sqlite");
    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let cfg = serde_json::json!({ "endpoint": ep }).to_string();
    let sid = w
        .ensure_server("nntp", "mock", &cfg)
        .map_err(|e| e.to_string())?;
    let rows = vec![
        OverviewRow::from_fields(
            "g.main",
            1,
            "Fetch and select".to_owned(),
            "Alice <a@example.org>".to_owned(),
            "Sun, 27 Dec 2026 10:00:00 +0000",
            "<sel-1@test.local>",
            "",
            Some(220),
            Some(2),
        )
        .ok_or_else(|| "bad row 1".to_owned())?,
        OverviewRow::from_fields(
            "g.sib",
            10,
            "Fetch and select".to_owned(),
            "Alice <a@example.org>".to_owned(),
            "Sun, 27 Dec 2026 10:00:00 +0000",
            "<sel-1@test.local>",
            "",
            Some(220),
            Some(2),
        )
        .ok_or_else(|| "bad row sib".to_owned())?,
        OverviewRow::from_fields(
            "g.main",
            2,
            "Ticked article".to_owned(),
            "Bob <b@example.org>".to_owned(),
            "Sun, 27 Dec 2026 10:01:00 +0000",
            "<sel-2@test.local>",
            "",
            Some(200),
            Some(2),
        )
        .ok_or_else(|| "bad row 2".to_owned())?,
        OverviewRow::from_fields(
            "g.main",
            3,
            "Ephemeral article".to_owned(),
            "Carol <c@example.org>".to_owned(),
            "Sun, 27 Dec 2026 10:02:00 +0000",
            "<sel-3@test.local>",
            "",
            Some(200),
            Some(2),
        )
        .ok_or_else(|| "bad row 3".to_owned())?,
    ];
    let _ =
        w.import_overviews(sid, rows).map_err(|e| e.to_string())?;
    let (gid_main, gid_sib, a1, a2, a3): (i64, i64, i64, i64, i64) =
        w.with_write_tx(|tx| {
            let gm: i64 = tx.query_row(
                "SELECT id FROM group_info WHERE name = 'g.main'",
                [],
                |r| r.get(0),
            )?;
            let gs: i64 = tx.query_row(
                "SELECT id FROM group_info WHERE name = 'g.sib'",
                [],
                |r| r.get(0),
            )?;
            let id1: i64 = tx.query_row(
                "SELECT id FROM article WHERE mid = ?1",
                ["sel-1@test.local"],
                |r| r.get(0),
            )?;
            let id2: i64 = tx.query_row(
                "SELECT id FROM article WHERE mid = ?1",
                ["sel-2@test.local"],
                |r| r.get(0),
            )?;
            let id3: i64 = tx.query_row(
                "SELECT id FROM article WHERE mid = ?1",
                ["sel-3@test.local"],
                |r| r.get(0),
            )?;
            Ok((gm, gs, id1, id2, id3))
        })
        .map_err(|e| e.to_string())?;
    let _ = w
        .apply_mark_batch(
            nnus_core::GroupId::new(gid_main),
            vec![a2 as u32],
            nnus_store::MarkAction::Tick,
        )
        .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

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
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let _guard = ChildGuard(child);
    if !wait_for_socket(&sock, Duration::from_secs(5)) {
        return Err("nnusd failed to start".to_owned());
    }

    let mut stream =
        UnixStream::connect(&sock).map_err(|e| e.to_string())?;
    let _ = rpc_roundtrip(
        &mut stream,
        1,
        "hello",
        serde_json::to_value(&HelloParams {
            proto: PROTOCOL_VERSION,
            client: "art-select-test".to_owned(),
            emacs: None,
            session: "art-select-sess".to_owned(),
        })
        .map_err(|e| e.to_string())?,
    )?;

    // Open a normal view on g.main.
    let (v_open, _) = rpc_roundtrip(
        &mut stream,
        2,
        "view.open",
        serde_json::json!({
            "group": gid_main,
            "all": true,
            "auto_sync": false
        }),
    )?;
    let vid = v_open["view"]
        .as_u64()
        .ok_or_else(|| "missing view id".to_owned())?;

    // 1. fetch=false on uncached Overview returns body_unavailable.
    let no_fetch_env = RequestEnvelope {
        i: 3,
        m: "article.get".to_owned(),
        p: serde_json::json!({ "aid": a1, "fetch": false }),
    };
    RawFrame::from_json(
        FrameKind::Request,
        &no_fetch_env,
        Vec::new(),
    )
    .map_err(|e| e.to_string())?
    .write_to(&mut stream)
    .map_err(|e| e.to_string())?;
    let nf_reply = loop {
        let f = RawFrame::read_from(&mut stream)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "EOF from nnusd".to_owned())?;
        if f.kind == FrameKind::Event {
            continue;
        }
        break f;
    };
    assert_eq!(nf_reply.kind, FrameKind::Error);
    let nf_err: ErrorEnvelope =
        serde_json::from_slice(&nf_reply.json)
            .map_err(|e| e.to_string())?;
    assert_eq!(nf_err.e.code, "body_unavailable");

    // 2. Normal Overview on-demand fetch + select + charset override.
    let (g1_val, g1_blob) = rpc_roundtrip(
        &mut stream,
        4,
        "article.get",
        serde_json::json!({
            "aid": a1,
            "view": vid,
            "select": true,
            "headers": "standard",
            "charset": "gbk"
        }),
    )?;
    let g1: ArticleGetResult =
        serde_json::from_value(g1_val).map_err(|e| e.to_string())?;
    assert!(g1.fetched_remote);
    assert_eq!(g1.state, 2);
    assert_eq!(g1.unread, Some(2));
    assert_eq!(g1.xref, vec![[gid_sib, 0]]);
    let mf1 = g1.mflags.ok_or_else(|| "missing mflags".to_owned())?;
    assert_eq!(mf1 & (1 << 0), 0, "UNREAD must be cleared");
    assert_eq!(mf1 & (1 << 9), 0, "UNSEEN must be cleared");
    assert_ne!(mf1 & (1 << 13), 0, "FETCHED must be set");
    assert!(
        !g1.headers.iter().any(|[k, _]| k == "X-Custom-Header"),
        "standard headers should hide X-Custom-Header"
    );
    let txt1 = String::from_utf8_lossy(&g1_blob);
    assert!(
        txt1.contains("中文"),
        "charset=gbk decode failed: {txt1}"
    );

    // 3. Second read hits cache; headers=all exposes custom headers.
    let (g1_all_val, _) = rpc_roundtrip(
        &mut stream,
        5,
        "article.get",
        serde_json::json!({
            "aid": a1,
            "view": vid,
            "select": false,
            "headers": "all"
        }),
    )?;
    let g1_all: ArticleGetResult = serde_json::from_value(g1_all_val)
        .map_err(|e| e.to_string())?;
    assert!(!g1_all.fetched_remote);
    assert!(
        g1_all.headers.iter().any(|[k, _]| k == "X-Custom-Header")
    );
    assert!(g1_all.headers.iter().any(|[k, _]| k == "Message-ID"));

    // 4. Selecting ticked a2 keeps Ticked/Unread and clears Unseen.
    let (g2_val, _) = rpc_roundtrip(
        &mut stream,
        6,
        "article.get",
        serde_json::json!({
            "aid": a2,
            "view": vid,
            "select": true
        }),
    )?;
    let g2: ArticleGetResult =
        serde_json::from_value(g2_val).map_err(|e| e.to_string())?;
    assert!(g2.fetched_remote);
    assert_eq!(g2.unread, Some(2));
    let mf2 = g2.mflags.ok_or_else(|| "missing mflags".to_owned())?;
    assert_ne!(mf2 & (1 << 1), 0, "TICKED must be preserved");
    assert_ne!(mf2 & (1 << 0), 0, "UNREAD stays set on ticked");
    assert_eq!(mf2 & (1 << 9), 0, "UNSEEN must be cleared");

    // 5. Ephemeral view select must NOT mutate DB unread for a3.
    let (ev_open, _) = rpc_roundtrip(
        &mut stream,
        7,
        "view.open",
        serde_json::json!({
            "group": gid_main,
            "all": true,
            "ephemeral": true,
            "auto_sync": false
        }),
    )?;
    let evid = ev_open["view"]
        .as_u64()
        .ok_or_else(|| "missing ephemeral view".to_owned())?;
    let (g3_val, _) = rpc_roundtrip(
        &mut stream,
        8,
        "article.get",
        serde_json::json!({
            "aid": a3,
            "view": evid,
            "select": true
        }),
    )?;
    let g3: ArticleGetResult =
        serde_json::from_value(g3_val).map_err(|e| e.to_string())?;
    assert!(g3.fetched_remote);
    let mf3 = g3.mflags.ok_or_else(|| "missing mflags".to_owned())?;
    assert_eq!(mf3 & (1 << 0), 0, "ephemeral view clears UNREAD");
    assert_eq!(mf3 & (1 << 9), 0, "ephemeral view clears UNSEEN");

    drop(stream);
    drop(_guard);
    drop(srv);

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let v = reader.verify().map_err(|e| e.to_string())?;
    assert!(v.ok, "store verify failed: {v:?}");
    let unread_main: i64 = reader
        .with_conn(|c| {
            c.query_row(
                "SELECT unread FROM group_info WHERE name = 'g.main'",
                [],
                |r| r.get(0),
            )
            .map_err(nnus_store::StoreError::from)
        })
        .map_err(|e| e.to_string())?;
    assert_eq!(unread_main, 2, "ephemeral select must not mutate DB");

    let _ = fs::remove_dir_all(&work);
    Ok(())
}

#[test]
#[ignore = "requires local real article sample corpus"]
fn live_real_corpus_zero_panic_and_throughput() -> Result<(), String>
{
    let dir = Path::new("/tmp/nnus-probe/data/articles");
    if !dir.is_dir() {
        return Err(
            "missing /tmp/nnus-probe/data/articles".to_owned()
        );
    }
    let nnusctl = find_bin("nnusctl")?;
    let out = Command::new(&nnusctl)
        .args(["bench", "mime", &dir.display().to_string(), "--json"])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "bench mime failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    let v: Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| e.to_string())?;
    assert_eq!(v["articles"].as_u64(), Some(2289));
    assert_eq!(v["utf8_lf_valid"].as_bool(), Some(true));
    let rate =
        v["single_thread_articles_per_sec"].as_f64().unwrap_or(0.0);
    let p95 = v["patch_64k_p95_ms"].as_f64().unwrap_or(999.0);
    assert!(
        rate >= 2_000.0,
        "MIME throughput {rate:.1} art/s < 2,000 art/s"
    );
    assert!(
        p95 <= 2.0,
        "64 KiB patch decode P95 {p95:.3} ms > 2.0 ms"
    );
    Ok(())
}

fn make_large_patch(mid: &str, min_bytes: usize) -> Vec<u8> {
    let mut s = format!(
        concat!(
            "From: Dev <dev@example.org>\r\n",
            "Subject: [PATCH] Large diff\r\n",
            "Date: Fri, 26 Dec 2026 07:00:00 +0000\r\n",
            "Message-ID: <{}>\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "Summary line.\r\n\r\n",
            "diff --git a/src/a.c b/src/a.c\r\n",
            "--- a/src/a.c\r\n",
            "+++ b/src/a.c\r\n",
            "@@ -1,400 +1,400 @@\r\n"
        ),
        mid
    );
    let mut i = 0usize;
    while s.len() < min_bytes {
        s.push_str(&format!("-    old_line_{i:04}();\r\n"));
        s.push_str(&format!("+    new_line_{i:04}();\r\n"));
        i += 1;
    }
    s.into_bytes()
}

fn make_multipart_image_and_pdf() -> Vec<u8> {
    // Minimal 16x16 PNG header (24 bytes) base64-encoded:
    // 89 50 4E 47 0D 0A 1A 0A 00 00 00 0D 49 48 44 52
    // 00 00 00 10 00 00 00 10
    let png_b64 = "iVBORw0KGgoAAAANSUhEUgAAABAAAAAQ";
    let pdf_b64 = "JVBERi0xLjQK";
    format!(
        concat!(
            "From: Media <m@example.org>\r\n",
            "Subject: Media message\r\n",
            "Message-ID: <media-3@test.local>\r\n",
            "MIME-Version: 1.0\r\n",
            "Content-Type: multipart/mixed; boundary=\"MIX\"\r\n\r\n",
            "--MIX\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n\r\n",
            "See attached PNG and PDF.\r\n",
            "--MIX\r\n",
            "Content-Type: image/png; name=\"icon.png\"\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "{}\r\n",
            "--MIX\r\n",
            "Content-Type: application/pdf; name=\"spec.pdf\"\r\n",
            "Content-Disposition: attachment; ",
            "filename=\"spec.pdf\"\r\n",
            "Content-Transfer-Encoding: base64\r\n\r\n",
            "{}\r\n",
            "--MIX--\r\n"
        ),
        png_b64, pdf_b64
    )
    .into_bytes()
}

#[test]
fn daemon_concurrent_cold_article_fetch_and_warm_writer()
-> Result<(), String> {
    use std::time::Instant;

    use nnus_store::{OverviewRow, StoreReader};
    use nnus_testkit::mock_nntp::{
        MockArticle, MockGroup, MockNntpServer, MockNntpState,
    };

    let nnusd = find_bin("nnusd")?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;

    let mut slow_state = MockNntpState {
        article_delay_ms: 450,
        ..MockNntpState::default()
    };
    let slow_raw = concat!(
        "From: Slow <slow@example.org>\r\n",
        "Subject: Slow article\r\n",
        "Date: Fri, 26 Dec 2026 08:00:00 +0000\r\n",
        "Message-ID: <slow-art@test.local>\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Slow remote body.\r\n"
    )
    .as_bytes()
    .to_vec();
    slow_state
        .by_mid
        .insert("<slow-art@test.local>".to_owned(), slow_raw.clone());
    let mut slow_grp = MockGroup {
        low: 1,
        high: 1,
        ..MockGroup::default()
    };
    slow_grp.articles.insert(
        1,
        MockArticle {
            num: 1,
            subject: "Slow article".to_owned(),
            from: "Slow <slow@example.org>".to_owned(),
            date: "Fri, 26 Dec 2026 08:00:00 +0000".to_owned(),
            message_id: "<slow-art@test.local>".to_owned(),
            references: String::new(),
            bytes: slow_raw.len() as i64,
            lines: 6,
            xref: None,
        },
    );
    slow_state.groups.insert("g.slow".to_owned(), slow_grp);

    let mut fast_state = MockNntpState::default();
    let fast_raw = concat!(
        "From: Fast <fast@example.org>\r\n",
        "Subject: Fast article\r\n",
        "Date: Fri, 26 Dec 2026 08:01:00 +0000\r\n",
        "Message-ID: <fast-art@test.local>\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Fast remote body.\r\n"
    )
    .as_bytes()
    .to_vec();
    fast_state
        .by_mid
        .insert("<fast-art@test.local>".to_owned(), fast_raw.clone());
    let mut fast_grp = MockGroup {
        low: 1,
        high: 1,
        ..MockGroup::default()
    };
    fast_grp.articles.insert(
        1,
        MockArticle {
            num: 1,
            subject: "Fast article".to_owned(),
            from: "Fast <fast@example.org>".to_owned(),
            date: "Fri, 26 Dec 2026 08:01:00 +0000".to_owned(),
            message_id: "<fast-art@test.local>".to_owned(),
            references: String::new(),
            bytes: fast_raw.len() as i64,
            lines: 6,
            xref: None,
        },
    );
    fast_state.groups.insert("g.fast".to_owned(), fast_grp);

    let slow_srv = rt
        .block_on(MockNntpServer::start(slow_state))
        .map_err(|e| e.to_string())?;
    let fast_srv = rt
        .block_on(MockNntpServer::start(fast_state))
        .map_err(|e| e.to_string())?;

    let work = temp_dir("conc-art");
    let db = work.join("meta.sqlite");
    let cache_dir = work.join("cache");
    let sock = work.join("nnusd.sock");
    fs::create_dir_all(&cache_dir).map_err(|e| e.to_string())?;

    let w = StoreWriter::open(&db).map_err(|e| e.to_string())?;
    let slow_cfg =
        serde_json::json!({ "endpoint": slow_srv.endpoint() })
            .to_string();
    let fast_cfg =
        serde_json::json!({ "endpoint": fast_srv.endpoint() })
            .to_string();
    let s_slow = w
        .ensure_server("nntp", "slow", &slow_cfg)
        .map_err(|e| e.to_string())?;
    let s_fast = w
        .ensure_server("nntp", "fast", &fast_cfg)
        .map_err(|e| e.to_string())?;
    let r_slow = OverviewRow::from_fields(
        "g.slow",
        1,
        "Slow article".to_owned(),
        "Slow <slow@example.org>".to_owned(),
        "Fri, 26 Dec 2026 08:00:00 +0000",
        "<slow-art@test.local>",
        "",
        Some(slow_raw.len() as i64),
        Some(6),
    )
    .ok_or_else(|| "bad slow overview".to_owned())?;
    let r_fast = OverviewRow::from_fields(
        "g.fast",
        1,
        "Fast article".to_owned(),
        "Fast <fast@example.org>".to_owned(),
        "Fri, 26 Dec 2026 08:01:00 +0000",
        "<fast-art@test.local>",
        "",
        Some(fast_raw.len() as i64),
        Some(6),
    )
    .ok_or_else(|| "bad fast overview".to_owned())?;
    w.import_overviews(s_slow, vec![r_slow])
        .map_err(|e| e.to_string())?;
    w.import_overviews(s_fast, vec![r_fast])
        .map_err(|e| e.to_string())?;
    w.shutdown().map_err(|e| e.to_string())?;

    let reader = StoreReader::open(&db).map_err(|e| e.to_string())?;
    let slow_aid = reader
        .lookup_by_mid("<slow-art@test.local>")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing slow aid".to_owned())?;
    let fast_aid = reader
        .lookup_by_mid("<fast-art@test.local>")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "missing fast aid".to_owned())?;
    let g_fast_id = reader
        .group_list(9, true)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|g| g.name == "g.fast")
        .ok_or_else(|| "missing g.fast".to_owned())?
        .id;
    drop(reader);

    let child = Command::new(&nnusd)
        .env("XDG_CACHE_HOME", work.join("xdg-cache"))
        .env("XDG_STATE_HOME", work.join("xdg-state"))
        .env("XDG_CONFIG_HOME", work.join("xdg-cfg"))
        .env_remove("XDG_RUNTIME_DIR")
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

    let sock_slow = sock.clone();
    let slow_t =
        std::thread::spawn(move || -> Result<u128, String> {
            let mut s = UnixStream::connect(&sock_slow)
                .map_err(|e| e.to_string())?;
            let _ = rpc_roundtrip(
                &mut s,
                1,
                "hello",
                serde_json::to_value(&HelloParams {
                    proto: PROTOCOL_VERSION,
                    client: "slow-cli".to_owned(),
                    emacs: None,
                    session: "slow-sess".to_owned(),
                })
                .map_err(|e| e.to_string())?,
            )?;
            let t0 = Instant::now();
            let (val, _) = rpc_roundtrip(
                &mut s,
                2,
                "article.get",
                serde_json::to_value(&ArticleGetParams {
                    aid: slow_aid.aid,
                    prefer: vec!["text/plain".to_owned()],
                    raw: false,
                    quote_fold: true,
                    headers: nnus_proto::ArticleHeadersWire::Standard,
                    charset: None,
                    wash: None,
                    select: false,
                    view: None,
                    group: None,
                    fetch: true,
                })
                .map_err(|e| e.to_string())?,
            )?;
            let res: ArticleGetResult = serde_json::from_value(val)
                .map_err(|e| e.to_string())?;
            assert!(res.fetched_remote);
            Ok(t0.elapsed().as_millis())
        });

    // Give the slow request time to enter the remote NNTP delay.
    std::thread::sleep(Duration::from_millis(80));

    let mut fast_s =
        UnixStream::connect(&sock).map_err(|e| e.to_string())?;
    let _ = rpc_roundtrip(
        &mut fast_s,
        1,
        "hello",
        serde_json::to_value(&HelloParams {
            proto: PROTOCOL_VERSION,
            client: "fast-cli".to_owned(),
            emacs: None,
            session: "fast-sess".to_owned(),
        })
        .map_err(|e| e.to_string())?,
    )?;

    // First write RPC must use the warm startup StoreWriter and
    // must not block behind the in-flight slow article download.
    let w_t0 = Instant::now();
    let _ = rpc_roundtrip(
        &mut fast_s,
        2,
        "group.level",
        serde_json::json!({
            "targets": [g_fast_id],
            "level": 3
        }),
    )?;
    let write_ms = w_t0.elapsed().as_millis();
    assert!(
        write_ms < 50,
        "warm first write RPC took {write_ms} ms (>= 50 ms)"
    );

    // Concurrent cold article fetch on fast server must complete
    // well before the 450 ms slow server returns.
    let f_t0 = Instant::now();
    let (fval, _) = rpc_roundtrip(
        &mut fast_s,
        3,
        "article.get",
        serde_json::to_value(&ArticleGetParams {
            aid: fast_aid.aid,
            prefer: vec!["text/plain".to_owned()],
            raw: false,
            quote_fold: true,
            headers: nnus_proto::ArticleHeadersWire::Standard,
            charset: None,
            wash: None,
            select: false,
            view: None,
            group: None,
            fetch: true,
        })
        .map_err(|e| e.to_string())?,
    )?;
    let fast_ms = f_t0.elapsed().as_millis();
    let fres: ArticleGetResult =
        serde_json::from_value(fval).map_err(|e| e.to_string())?;
    assert!(fres.fetched_remote);
    assert!(
        fast_ms < 250,
        "fast cold fetch blocked behind slow fetch: {fast_ms} ms"
    );

    let slow_ms = slow_t
        .join()
        .map_err(|_| "slow thread panicked".to_owned())??;
    assert!(
        slow_ms >= 400,
        "expected delayed slow fetch >= 400 ms, got {slow_ms} ms"
    );

    drop(fast_s);
    drop(_guard);
    let _ = fs::remove_dir_all(&work);
    Ok(())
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
            aid: a1.get(),
            prefer: vec!["text/plain".to_owned()],
            raw: false,
            quote_fold: true,
            headers: nnus_proto::ArticleHeadersWire::Standard,
            charset: None,
            wash: Some(wash.clone()),
            select: false,
            view: None,
            group: None,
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
            aid: a1.get(),
            prefer: vec!["text/html".to_owned()],
            raw: false,
            quote_fold: true,
            headers: nnus_proto::ArticleHeadersWire::None,
            charset: None,
            wash: Some(wash),
            select: false,
            view: None,
            group: None,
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
            aid: a2.get(),
            prefer: vec!["text/plain".to_owned()],
            raw: false,
            quote_fold: true,
            headers: nnus_proto::ArticleHeadersWire::Standard,
            charset: None,
            wash: Some(aggressive),
            select: false,
            view: None,
            group: None,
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
        serde_json::json!({ "aid": a1.get() }),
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
                "aid": a1.get(),
                "part": 2,
                "op": "save",
                "dest": saved_path.display().to_string(),
                "group": grp.get()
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
                "aid": a1.get(),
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
                "aid": a1.get(),
                "op": "save",
                "format": "mbox",
                "append": true,
                "dest": mbox_path.display().to_string(),
                "group": grp.get()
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
                "aid": a2.get(),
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
            "aid": a2.get(),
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
            "aid": a2.get(),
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
