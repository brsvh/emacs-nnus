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

//! Engine integration tests for MIME decoding, HTML sanitization,
//! `format=flowed`, binary/patch classification, and corpus scans.

use std::path::Path;
use std::process::Command;

use nnus_mime::{
    DecodeOptions, MimeClass, PartKind, classify_raw, decode_article,
};
use nnus_test_support::harness::find_bin_or_err as find_bin;
use serde_json::Value;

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
#[ignore = "requires NNUS_BENCH_ARTICLES_DIR article corpus"]
fn live_real_corpus_zero_panic_and_throughput() -> Result<(), String>
{
    let raw_dir =
        std::env::var("NNUS_BENCH_ARTICLES_DIR").map_err(|_| {
            "set NNUS_BENCH_ARTICLES_DIR to a corpus directory"
                .to_owned()
        })?;
    let dir = Path::new(&raw_dir);
    if !dir.is_dir() {
        return Err(format!(
            "corpus directory not found: {}",
            dir.display()
        ));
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
    assert!(
        v["articles"].as_u64().unwrap_or(0) > 0,
        "expected at least one decoded article"
    );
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
