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

//! Combinatorial configuration tests: deterministic 9-dimension
//! pairwise (`t = 2`) covering array plus 48 explicit high-risk
//! `t = 3/4` safety and security boundary cases.

use std::collections::BTreeSet;
use std::time::Instant;

use nnus_core::{
    BackgroundAuthPolicy, BodyStorage, MailExpiryAction, NnusConfig,
    ServerKind,
};

#[derive(Debug, Clone, Copy)]
struct MatrixRow {
    kind: &'static str,
    body_storage: Option<&'static str>,
    read_only: Option<bool>,
    delete_mode: Option<&'static str>,
    expiry_action: &'static str,
    active_refresh: &'static str,
    background_auth: &'static str,
    tls: Option<&'static str>,
    auth: &'static str,
}

const KINDS: &[&str] = &["nntp", "imap", "maildir", "feed"];
const STORAGES: &[Option<&str>] =
    &[None, Some("nnpk"), Some("maildir")];
const READ_ONLYS: &[Option<bool>] = &[None, Some(true), Some(false)];
const DELETE_MODES: &[Option<&str>] =
    &[None, Some("trash-flag"), Some("unlink")];
const EXPIRY_ACTIONS: &[&str] = &["keep", "delete", "move"];
const REFRESHES: &[&str] = &["ttl", "manual", "always"];
const BG_AUTHS: &[&str] = &["no-prompt", "anonymous", "allow-prompt"];
const TLS_MODES: &[Option<&str>] =
    &[None, Some("none"), Some("implicit")];
const AUTHS: &[&str] = &["none", "file", "pass"];

/// Deterministic greedy IPOG pairwise (`t = 2`) generator over
/// `domains` (sizes of each dimension).
fn build_pairwise_array(domains: &[usize]) -> Vec<Vec<usize>> {
    let n = domains.len();
    let mut rows: Vec<Vec<usize>> = Vec::new();
    for a in 0..domains[0] {
        for b in 0..domains[1] {
            rows.push(vec![a, b]);
        }
    }

    for dim in 2..n {
        let dom_size = domains[dim];
        let mut uncovered: BTreeSet<(usize, usize, usize)> =
            BTreeSet::new();
        for (prev, &prev_size) in domains.iter().enumerate().take(dim)
        {
            for pv in 0..prev_size {
                for dv in 0..dom_size {
                    uncovered.insert((prev, pv, dv));
                }
            }
        }

        // Horizontal growth: assign the best value to existing rows.
        for row in &mut rows {
            let mut best_val = 0usize;
            let mut best_gain = 0usize;
            for dv in 0..dom_size {
                let gain = row
                    .iter()
                    .enumerate()
                    .filter(|&(p, &pv)| {
                        uncovered.contains(&(p, pv, dv))
                    })
                    .count();
                if gain > best_gain {
                    best_gain = gain;
                    best_val = dv;
                }
            }
            for (p, &pv) in row.iter().enumerate() {
                uncovered.remove(&(p, pv, best_val));
            }
            row.push(best_val);
        }

        // Vertical growth: add minimal rows for any remaining pairs.
        while let Some(&(p0, pv0, dv0)) = uncovered.iter().next() {
            let mut new_row: Vec<Option<usize>> = vec![None; dim + 1];
            new_row[p0] = Some(pv0);
            new_row[dim] = Some(dv0);
            for d in 0..dim {
                if new_row[d].is_some() {
                    continue;
                }
                let mut best_v = 0usize;
                let mut best_g = 0usize;
                for v in 0..domains[d] {
                    let g =
                        usize::from(uncovered.contains(&(d, v, dv0)));
                    if g > best_g {
                        best_g = g;
                        best_v = v;
                    }
                }
                new_row[d] = Some(best_v);
            }
            let filled: Vec<usize> =
                new_row.into_iter().map(|v| v.unwrap_or(0)).collect();
            for (p, &pv) in filled.iter().take(dim).enumerate() {
                uncovered.remove(&(p, pv, dv0));
            }
            rows.push(filled);
        }
    }
    rows
}

fn render_matrix_toml(r: MatrixRow) -> String {
    let mut s = String::new();
    s.push_str("[general]\n");
    s.push_str("overview_depth = 500\n");
    s.push_str(&format!(
        "active_refresh = \"{}\"\n",
        r.active_refresh
    ));
    s.push_str(&format!(
        "background_auth = \"{}\"\n\n",
        r.background_auth
    ));

    s.push_str("[agent.categories.default]\n");
    s.push_str(&format!(
        "mail_expiry_action = \"{}\"\n",
        r.expiry_action
    ));
    if r.expiry_action == "move" {
        s.push_str("mail_expiry_group = \"local:archive.2026\"\n");
    }
    s.push('\n');

    s.push_str("[servers.s]\n");
    s.push_str(&format!("kind = \"{}\"\n", r.kind));
    if r.kind == "maildir" {
        s.push_str("path = \"/var/mail/test\"\n");
    } else {
        s.push_str("host = \"srv.example.org\"\n");
    }
    if let Some(bs) = r.body_storage {
        s.push_str(&format!("body_storage = \"{bs}\"\n"));
    }
    if let Some(ro) = r.read_only {
        s.push_str(&format!("read_only = {ro}\n"));
    }
    if let Some(dm) = r.delete_mode {
        s.push_str(&format!("delete_mode = \"{dm}\"\n"));
    }
    if let Some(tls) = r.tls {
        s.push_str(&format!("tls = \"{tls}\"\n"));
    }
    match r.auth {
        "file" => {
            s.push_str("[servers.s.auth]\n");
            s.push_str("provider = \"file\"\n");
            s.push_str("path = \"/etc/nnus/secret\"\n");
            s.push_str("username = \"alice\"\n");
        }
        "pass" => {
            s.push_str("[servers.s.auth]\n");
            s.push_str("provider = \"pass\"\n");
            s.push_str("entry = \"mail/example\"\n");
        }
        _ => {}
    }
    s
}

/// Independent specification oracle predicting whether `r` must be
/// accepted by `NnusConfig::parse_toml`.
fn expected_valid(r: MatrixRow) -> bool {
    if r.kind == "maildir" {
        if r.auth != "none" || r.tls.is_some() {
            return false;
        }
        if r.body_storage == Some("nnpk") {
            return false;
        }
    } else {
        if r.delete_mode.is_some() {
            return false;
        }
        if r.kind == "feed" && r.read_only == Some(false) {
            return false;
        }
        if r.auth != "none" && r.tls == Some("none") {
            return false;
        }
    }
    true
}

#[test]
fn pairwise_nine_dimension_config_matrix() -> Result<(), String> {
    let start = Instant::now();
    let domains = [
        KINDS.len(),
        STORAGES.len(),
        READ_ONLYS.len(),
        DELETE_MODES.len(),
        EXPIRY_ACTIONS.len(),
        REFRESHES.len(),
        BG_AUTHS.len(),
        TLS_MODES.len(),
        AUTHS.len(),
    ];
    let array = build_pairwise_array(&domains);
    assert!(
        array.len() >= 12 && array.len() <= 24,
        "unexpected pairwise array size: {}",
        array.len()
    );

    // Mathematically verify 100% t=2 pairwise coverage.
    for i in 0..domains.len() {
        for j in (i + 1)..domains.len() {
            let mut seen = BTreeSet::new();
            for row in &array {
                seen.insert((row[i], row[j]));
            }
            assert_eq!(
                seen.len(),
                domains[i] * domains[j],
                "incomplete pairwise coverage for dims ({i}, {j})"
            );
        }
    }

    for (idx, row) in array.iter().enumerate() {
        let spec = MatrixRow {
            kind: KINDS[row[0]],
            body_storage: STORAGES[row[1]],
            read_only: READ_ONLYS[row[2]],
            delete_mode: DELETE_MODES[row[3]],
            expiry_action: EXPIRY_ACTIONS[row[4]],
            active_refresh: REFRESHES[row[5]],
            background_auth: BG_AUTHS[row[6]],
            tls: TLS_MODES[row[7]],
            auth: AUTHS[row[8]],
        };
        let raw = render_matrix_toml(spec);
        let parsed = NnusConfig::parse_toml(&raw);
        let expect_ok = expected_valid(spec);
        assert_eq!(
            parsed.is_ok(),
            expect_ok,
            "case #{idx} mismatch for {spec:?}: result={parsed:?}"
        );

        if let Ok(cfg) = parsed {
            let serialized =
                cfg.to_toml_string().map_err(|e| e.to_string())?;
            let reparsed = NnusConfig::parse_toml(&serialized)
                .map_err(|e| e.to_string())?;
            assert_eq!(cfg, reparsed, "case #{idx} TOML round-trip");

            let srv = cfg
                .server("s")
                .ok_or_else(|| format!("case #{idx} missing s"))?;
            let redacted = srv
                .to_redacted_json(&cfg.general)
                .map_err(|e| e.to_string())?;
            assert!(
                !redacted.contains("alice")
                    && !redacted.contains("mail/example"),
                "case #{idx} leaked credential metadata"
            );

            let warns = cfg.warnings();
            let expect_nntp_md = spec.kind == "nntp"
                && spec.body_storage == Some("maildir");
            assert_eq!(
                warns.iter().any(|w| w.contains("inode usage")),
                expect_nntp_md,
                "case #{idx} NNTP+Maildir warning mismatch"
            );
            let expect_nntp_rw =
                spec.kind == "nntp" && spec.read_only == Some(false);
            assert_eq!(
                warns.iter().any(|w| w.contains("read_only = false")),
                expect_nntp_rw,
                "case #{idx} NNTP read_only=false warning mismatch"
            );
            let expect_bg_skip = spec.auth != "none"
                && spec.active_refresh == "always"
                && spec.background_auth == "anonymous";
            assert_eq!(
                warns
                    .iter()
                    .any(|w| w.contains("always skips silent")),
                expect_bg_skip,
                "case #{idx} anonymous bg-auth warning mismatch"
            );
        }
    }

    assert!(
        start.elapsed().as_millis() < 1_500,
        "pairwise suite exceeded 1.5s budget: {:?}",
        start.elapsed()
    );
    Ok(())
}

#[test]
fn high_risk_t3_t4_safety_and_security_boundaries()
-> Result<(), String> {
    let mut executed = 0usize;

    // Matrix A (24 cases): writable mail destructive boundary
    // kind(2) x read_only(2) x delete_mode(2) x expiry(3).
    for kind in ["maildir", "imap"] {
        for read_only in [true, false] {
            for dm in [None, Some("unlink")] {
                for action in ["keep", "delete", "move"] {
                    executed += 1;
                    let mut raw = format!(
                        concat!(
                            "[agent.categories.default]\n",
                            "mail_expiry_action = \"{0}\"\n"
                        ),
                        action
                    );
                    if action == "move" {
                        raw.push_str(
                            "mail_expiry_group = \"local:arch\"\n",
                        );
                    }
                    raw.push_str("\n[servers.m]\n");
                    raw.push_str(&format!("kind = \"{kind}\"\n"));
                    if kind == "maildir" {
                        raw.push_str("path = \"/var/mail/work\"\n");
                    } else {
                        raw.push_str("host = \"imap.example.org\"\n");
                    }
                    raw.push_str(&format!(
                        "read_only = {read_only}\n"
                    ));
                    if let Some(d) = dm {
                        raw.push_str(&format!(
                            "delete_mode = \"{d}\"\n"
                        ));
                    }

                    let res = NnusConfig::parse_toml(&raw);
                    if kind == "imap" && dm.is_some() {
                        assert!(
                            res.is_err(),
                            "imap must reject delete_mode"
                        );
                        continue;
                    }
                    let cfg = res.map_err(|e| {
                        format!(
                            "err for {kind}/{read_only}/{action}: {e}"
                        )
                    })?;
                    let srv = cfg.server("m").ok_or("missing m")?;
                    assert_eq!(srv.effective_read_only(), read_only);
                    if kind == "maildir" {
                        assert_eq!(
                            srv.effective_body_storage(&cfg.general),
                            BodyStorage::Maildir
                        );
                    }
                    let (_, cat) =
                        cfg.agent.effective_category_for_group("IN");
                    match action {
                        "keep" => assert_eq!(
                            cat.mail_expiry_action,
                            MailExpiryAction::Keep
                        ),
                        "delete" => {
                            assert_eq!(
                                cat.mail_expiry_action,
                                MailExpiryAction::Delete
                            );
                            let has_ro_warn =
                                cfg.warnings().iter().any(|w| {
                                    w.contains("no writable mail")
                                });
                            assert_eq!(has_ro_warn, read_only);
                        }
                        "move" => {
                            assert_eq!(
                                cat.mail_expiry_action,
                                MailExpiryAction::Move
                            );
                            assert_eq!(
                                cat.effective_mail_expiry_group(),
                                Some("local:arch")
                            );
                            let has_ro_warn =
                                cfg.warnings().iter().any(|w| {
                                    w.contains("no writable mail")
                                });
                            assert_eq!(has_ro_warn, read_only);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    // Matrix B (18 cases): auth x tls x allow_insecure_auth x
    // background_auth and provider red-line rejections.
    let auth_cases: &[(&str, &str, bool, &str, bool, bool)] = &[
        // (provider_toml, tls, insecure, bg_auth, expect_ok, warn)
        (
            concat!(
                "provider = \"file\"\npath = \"/etc/s\"\n",
                "username = \"u\"\n"
            ),
            "none",
            false,
            "no-prompt",
            false,
            false,
        ),
        (
            concat!(
                "provider = \"file\"\npath = \"/etc/s\"\n",
                "username = \"u\"\n"
            ),
            "none",
            true,
            "no-prompt",
            true,
            false,
        ),
        (
            concat!(
                "provider = \"file\"\npath = \"/tmp/leak\"\n",
                "username = \"u\"\n"
            ),
            "implicit",
            false,
            "no-prompt",
            false,
            false,
        ),
        (
            "provider = \"pass\"\nentry = \"../escape\"\n",
            "implicit",
            false,
            "no-prompt",
            false,
            false,
        ),
        (
            "provider = \"pass\"\nentry = \"/abs/path\"\n",
            "implicit",
            false,
            "no-prompt",
            false,
            false,
        ),
        (
            concat!(
                "provider = \"command\"\n",
                "argv = [\"sh\", \"-c\", \"echo pw\"]\n",
                "username = \"u\"\n"
            ),
            "implicit",
            false,
            "no-prompt",
            false,
            false,
        ),
        (
            concat!(
                "provider = \"command\"\n",
                "argv = [\"/usr/bin/bash\", \"-lc\", \"echo pw\"]\n",
                "username = \"u\"\n"
            ),
            "implicit",
            false,
            "no-prompt",
            false,
            false,
        ),
        (
            "provider = \"command\"\nargv = []\nusername = \"u\"\n",
            "implicit",
            false,
            "no-prompt",
            false,
            false,
        ),
        (
            concat!(
                "provider = \"command\"\n",
                "argv = [\"/usr/bin/secret-tool\", \"lookup\"]\n"
            ),
            "implicit",
            false,
            "no-prompt",
            false,
            false,
        ),
        (
            concat!(
                "provider = \"command\"\n",
                "argv = [\"/usr/bin/secret-tool\", \"lookup\"]\n",
                "format = \"pass-kv\"\n"
            ),
            "implicit",
            false,
            "no-prompt",
            true,
            false,
        ),
        (
            "provider = \"pass\"\nentry = \"mail/a\"\n",
            "starttls",
            false,
            "anonymous",
            true,
            true,
        ),
        (
            "provider = \"pass\"\nentry = \"mail/a\"\n",
            "starttls",
            false,
            "no-prompt",
            true,
            false,
        ),
        (
            "provider = \"pass\"\nentry = \"mail/a\"\n",
            "starttls",
            false,
            "allow-prompt",
            true,
            false,
        ),
        (
            "provider = \"authinfo\"\nfile = \"/etc/authinfo\"\n",
            "implicit",
            false,
            "no-prompt",
            true,
            false,
        ),
        (
            concat!(
                "provider = \"authinfo\"\n",
                "file = \"/etc/authinfo.gpg\"\n"
            ),
            "implicit",
            false,
            "anonymous",
            true,
            true,
        ),
        (
            concat!(
                "provider = \"file\"\npath = \"/etc/s\"\n",
                "username = \"u\"\n"
            ),
            "implicit",
            false,
            "anonymous",
            true,
            true,
        ),
        (
            concat!(
                "provider = \"pass\"\nentry = \"mail/a\"\n",
                "timeout_secs = 0\n"
            ),
            "implicit",
            false,
            "no-prompt",
            false,
            false,
        ),
        (
            concat!(
                "provider = \"pass\"\nentry = \"mail/a\"\n",
                "timeout_secs = 301\n"
            ),
            "implicit",
            false,
            "no-prompt",
            false,
            false,
        ),
    ];

    for (
        idx,
        &(auth_toml, tls, insecure, bg, expect_ok, expect_warn),
    ) in auth_cases.iter().enumerate()
    {
        executed += 1;
        let raw = format!(
            concat!(
                "[servers.sec]\n",
                "kind = \"imap\"\n",
                "host = \"imap.example.org\"\n",
                "tls = \"{0}\"\n",
                "allow_insecure_auth = {1}\n",
                "background_auth = \"{2}\"\n",
                "auto_sync_interval_secs = 120\n",
                "[servers.sec.auth]\n{3}"
            ),
            tls, insecure, bg, auth_toml
        );
        let parsed = NnusConfig::parse_toml(&raw);
        assert_eq!(
            parsed.is_ok(),
            expect_ok,
            "Matrix B case #{idx} mismatch: {parsed:?}"
        );
        if let Ok(cfg) = parsed {
            let warns = cfg.warnings();
            assert_eq!(
                warns
                    .iter()
                    .any(|w| w.contains("always skips silent")),
                expect_warn,
                "Matrix B case #{idx} warning mismatch: {warns:?}"
            );
            let srv = cfg.server("sec").ok_or("missing sec")?;
            let bg_eff = srv.effective_background_auth(&cfg.general);
            assert_eq!(bg_eff.as_str(), bg);
            if bg == "no-prompt" {
                assert_eq!(bg_eff, BackgroundAuthPolicy::NoPrompt);
            }
        }
    }

    // Matrix C (6 cases): Feed and Agent coverage edge cases.
    let feed_and_agent_cases: &[(&str, bool, Option<&str>)] = &[
        (
            concat!(
                "[[feeds]]\n",
                "url = \"https://example.org/atom.xml\"\n",
                "interval_secs = 30\n"
            ),
            true,
            Some("clamped to 900s"),
        ),
        (
            concat!(
                "[[feeds]]\n",
                "url = \"file:///var/feeds/local.xml\"\n",
                "interval_secs = 10\n"
            ),
            true,
            None,
        ),
        (
            concat!(
                "[servers.f]\nkind = \"feed\"\n",
                "host = \"example.org\"\nread_only = false\n"
            ),
            false,
            None,
        ),
        (
            concat!(
                "[agent]\ncovered_servers = [\"missing-srv\"]\n",
                "[servers.f]\nkind = \"feed\"\n",
                "host = \"example.org\"\n"
            ),
            true,
            Some("missing-srv"),
        ),
        (
            concat!(
                "[agent.categories.c]\n",
                "mail_expiry_action = \"move\"\n",
                "mail_expiry_group = \"unknown:arch\"\n"
            ),
            false,
            None,
        ),
        (
            concat!(
                "[agent.categories.c]\n",
                "mail_expiry_action = \"delete\"\n",
                "mail_expiry_group = \"local:arch\"\n"
            ),
            false,
            None,
        ),
    ];

    for (idx, &(raw, expect_ok, warn_sub)) in
        feed_and_agent_cases.iter().enumerate()
    {
        executed += 1;
        let parsed = NnusConfig::parse_toml(raw);
        assert_eq!(
            parsed.is_ok(),
            expect_ok,
            "Matrix C case #{idx} mismatch: {parsed:?}"
        );
        if let Ok(cfg) = parsed {
            let warns = cfg.warnings();
            if let Some(sub) = warn_sub {
                assert!(
                    warns.iter().any(|w| w.contains(sub)),
                    "case #{idx} expected '{sub}', got {warns:?}"
                );
            } else {
                assert!(
                    warns.is_empty(),
                    "case #{idx} unexpected warnings: {warns:?}"
                );
            }
            if let Some(f) = cfg.server("f") {
                assert_eq!(f.kind, ServerKind::Feed);
                assert!(f.effective_read_only());
            }
        }
    }

    assert_eq!(executed, 48, "expected exactly 48 t=3/4 cases");
    Ok(())
}
