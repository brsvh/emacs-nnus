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

use super::decode::{
    decode_base64_blocks, decode_morse_body,
    decode_quoted_printable_body,
};
use super::*;

#[test]
fn date_formats_match_gnus_reference() {
    // Mon, 01 Dec 2025 10:00:00 +0000 => 1764583200
    let ep = 1_764_583_200i64;
    assert_eq!(
        format_date_epoch(ep, DateFormatMode::Ut, 0, None),
        "Mon, 01 Dec 2025 10:00:00 UT"
    );
    assert_eq!(
        format_date_epoch(ep, DateFormatMode::Local, 8 * 3600, None),
        "Mon, 01 Dec 2025 18:00:00 +0800"
    );
    assert_eq!(
        format_date_epoch(
            ep,
            DateFormatMode::Iso8601,
            8 * 3600,
            None
        ),
        "20251201T180000+0800"
    );
    assert_eq!(
        format_date_epoch(
            ep,
            DateFormatMode::English,
            8 * 3600,
            None
        ),
        "the 1st of December 2025 at 18:00"
    );
    assert_eq!(
        format_date_epoch(
            ep,
            DateFormatMode::Lapsed,
            0,
            Some(ep + 90_061)
        ),
        "1 day, 1 hour, 1 minute, 1 second ago"
    );
}

#[test]
fn caesar_morse_qp_base64_hz_and_idna_decode() {
    assert_eq!(caesar_rotate("Uryyb Jbeyq!", 13), "Hello World!");
    assert_eq!(caesar_rotate("Abc", 1), "Bcd");
    assert_eq!(
        decode_morse_body(
            ".... . .-.. .-.. --- / .-- --- .-. .-.. -.."
        ),
        "hello world"
    );
    assert_eq!(
        decode_quoted_printable_body("caf=C3=A9=\n world", None),
        "café world"
    );
    assert_eq!(
        decode_base64_blocks("SGVsbG8sIHdvcmxkIQ==", None),
        "Hello, world!"
    );
    assert_eq!(decode_hz_gb2312("Hi ~{Dc:C~}!"), "Hi 你好!");
    assert_eq!(
        decode_idna_in_text("Visit https://xn--mnchen-3ya.de/"),
        "Visit https://münchen.de/"
    );
    // Combined QP + Base64 wash must not eat Base64 `==\n`
    // padding as a QP soft line break.
    let combo_opts = WashOptions {
        decode_qp: true,
        decode_base64: true,
        decode_hz: true,
        ..WashOptions::default()
    };
    let combo = wash_body_text(
        "caf=C3=A9\nSGVsbG8gQmFzZTY0IQ==\n~{Dc:C~}".to_owned(),
        None,
        &combo_opts,
    );
    assert_eq!(combo, "café\nHello Base64!\n你好");
}

#[test]
fn whitespace_pem_banner_list_id_and_outlook_deuglify() {
    assert_eq!(
        strip_list_identifiers("Re: [emacs-devel] Fix bug"),
        "Re: Fix bug"
    );
    assert_eq!(
        collapse_header_whitespace("  Alice   \t <a@ex>  "),
        "Alice <a@ex>"
    );
    let pgp = concat!(
        "-----BEGIN PGP SIGNED MESSAGE-----\n",
        "Hash: SHA256\n\n",
        "Signed prose\n",
        "-----BEGIN PGP SIGNATURE-----\n",
        "iQIzBAEBCAAdFiEE\n",
        "-----END PGP SIGNATURE-----"
    );
    let opts_flow = WashOptions {
        strip_trailing_space: true,
        smartquotes: true,
        ..WashOptions::default()
    };
    // Inline PGP stays untouched under ordinary prose washes.
    let kept = wash_body_text(pgp.to_owned(), None, &opts_flow);
    assert_eq!(kept, pgp);

    // Explicit `hide_pem` strips armor headers and signature.
    let opts_pem = WashOptions {
        hide_pem: true,
        ..WashOptions::default()
    };
    assert_eq!(
        wash_body_text(pgp.to_owned(), None, &opts_pem).trim(),
        "Signed prose"
    );

    let outlook = concat!(
        "Top reply.\n\n",
        "-----Original Message-----\n",
        "From: Alice <a@ex>\n",
        "Sent: Mon, 01 Dec 2025\n\n",
        "Original body."
    );
    let opts_out = WashOptions {
        outlook_citation: true,
        ..WashOptions::default()
    };
    let rearr = wash_body_text(outlook.to_owned(), None, &opts_out);
    assert!(rearr.starts_with('>'));
    assert!(rearr.ends_with("Top reply."));

    let ansi_over = "\x1b[31mRed\x1b[0m a\x08ab\x08_";
    let opts_clean = WashOptions {
        treat_ansi: true,
        treat_overstrike: true,
        ..WashOptions::default()
    };
    assert_eq!(
        wash_body_text(ansi_over.to_owned(), None, &opts_clean),
        "Red ab"
    );
}
