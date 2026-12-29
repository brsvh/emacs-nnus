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

use super::*;

#[test]
fn parses_multi_server_config_and_redacts_secrets()
-> Result<(), CoreError> {
    let raw = r#"
[general]
overview_depth = 5000
idle_timeout_secs = 120
io_timeout_secs = 30

[servers.local-inn]
kind = "nntp"
host = "127.0.0.1"
port = 1119
tls = "none"
compress = "off"
read_only = true

[servers.gmane]
kind = "nntp"
host = "news.gmane.io"
port = 119
tls = "starttls"
compress = "auto"

[servers.eternal-september]
kind = "nntp"
host = "news.eternal-september.org"
port = 563
tls = "implicit"
compress = "auto"

[servers.eternal-september.auth]
provider = "pass"
entry = "news.eternal-september.org/private-user"
mode = "proactive"

[servers.solani]
kind = "nntp"
host = "news.solani.org"
port = 563
tls = "implicit"

[servers.solani.auth]
provider = "pass"
"#;
    let cfg = NnusConfig::parse_toml(raw)?;
    let Some(local) = cfg.server("local-inn") else {
        return Err(CoreError::InvalidConfig(
            "missing local-inn".to_owned(),
        ));
    };
    assert_eq!(local.effective_overview_depth(&cfg.general), 0);
    assert_eq!(local.effective_max_conns(), 4);

    let Some(gmane) = cfg.server("gmane") else {
        return Err(CoreError::InvalidConfig(
            "missing gmane".to_owned(),
        ));
    };
    assert_eq!(gmane.effective_tls(), TlsMode::Starttls);
    assert_eq!(gmane.effective_port(), 119);
    assert_eq!(gmane.effective_overview_depth(&cfg.general), 5000);

    let Some(es) = cfg.server("eternal-september") else {
        return Err(CoreError::InvalidConfig(
            "missing eternal-september".to_owned(),
        ));
    };
    let json = es.to_redacted_json(&cfg.general)?;
    assert!(!json.contains("private-user"));
    assert!(json.contains("\"provider\":\"pass\""));
    assert!(json.contains("\"mode\":\"proactive\""));

    let Some(solani) = cfg.server("solani") else {
        return Err(CoreError::InvalidConfig(
            "missing solani".to_owned(),
        ));
    };
    assert!(matches!(
        solani.auth,
        Some(AuthConfig::Pass { entry: None, .. })
    ));
    Ok(())
}

#[test]
fn rejects_shell_c_and_plaintext_auth_and_tmp_file() {
    let shell_cfg = r#"
[servers.bad]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.bad.auth]
provider = "command"
username = "alice"
argv = ["/bin/sh", "-c", "cat /secret"]
"#;
    assert!(NnusConfig::parse_toml(shell_cfg).is_err());

    let plain_auth = r#"
[servers.bad]
host = "news.example.org"
port = 119
tls = "none"
[servers.bad.auth]
provider = "pass"
"#;
    assert!(NnusConfig::parse_toml(plain_auth).is_err());

    let tmp_file = r#"
[servers.bad]
host = "news.example.org"
port = 563
tls = "implicit"
[servers.bad.auth]
provider = "file"
username = "alice"
path = "/tmp/nnus-secret"
"#;
    assert!(NnusConfig::parse_toml(tmp_file).is_err());

    let reserved_local = r#"
[servers.local]
host = "127.0.0.1"
"#;
    assert!(NnusConfig::parse_toml(reserved_local).is_err());
}

#[test]
fn serializes_and_roundtrips_config_and_server_snippet()
-> Result<(), CoreError> {
    let raw = r#"
[general]
overview_depth = 200
idle_timeout_secs = 90
io_timeout_secs = 25

[servers.gmane]
kind = "nntp"
host = "news.gmane.io"
port = 119
tls = "starttls"
compress = "auto"
read_only = true
"#;
    let cfg = NnusConfig::parse_toml(raw)?;
    let rendered = cfg.to_toml_string()?;
    let reparsed = NnusConfig::parse_toml(&rendered)?;
    assert_eq!(cfg, reparsed);

    let Some(gmane) = cfg.server("gmane") else {
        return Err(CoreError::InvalidConfig(
            "missing gmane".to_owned(),
        ));
    };
    let snippet = gmane.to_toml_snippet()?;
    let restored = ServerConfig::parse_toml_snippet(
        "gmane-copy",
        &snippet,
        &cfg.general,
    )?;
    assert_eq!(&restored, gmane);
    Ok(())
}

#[test]
fn parses_refresh_ttl_background_auth_and_timers()
-> Result<(), CoreError> {
    let raw = r#"
[general]
active_refresh = "manual"
active_ttl_secs = 3600
description_refresh = "always"
description_ttl_secs = 7200
background_auth = "anonymous"
auto_sync_interval_secs = 600
auto_active_interval_secs = 1800

[servers.s1]
kind = "nntp"
host = "news.example.org"
active_refresh = "ttl"
active_ttl_secs = 120
background_auth = "allow-prompt"
auto_active_interval_secs = 0

[servers.s2]
kind = "nntp"
host = "news.example.net"
[servers.s2.auth]
provider = "file"
path = "/etc/nnus/secret"
username = "alice"
"#;
    let cfg = NnusConfig::parse_toml(raw)?;
    assert_eq!(cfg.general.active_refresh, RefreshPolicy::Manual);
    assert_eq!(cfg.general.active_ttl_secs, 3600);
    assert_eq!(
        cfg.general.description_refresh,
        RefreshPolicy::Always
    );
    assert_eq!(cfg.general.description_ttl_secs, 7200);
    assert_eq!(
        cfg.general.background_auth,
        BackgroundAuthPolicy::Anonymous
    );
    assert_eq!(cfg.general.auto_sync_interval_secs, 600);
    assert_eq!(cfg.general.auto_active_interval_secs, 1800);

    let s1 = cfg.server("s1").ok_or_else(|| {
        CoreError::InvalidConfig("missing s1".to_owned())
    })?;
    assert_eq!(
        s1.effective_active_refresh(&cfg.general),
        RefreshPolicy::Ttl
    );
    assert_eq!(s1.effective_active_ttl_secs(&cfg.general), 120);
    assert_eq!(
        s1.effective_background_auth(&cfg.general),
        BackgroundAuthPolicy::AllowPrompt
    );
    assert_eq!(
        s1.effective_auto_active_interval_secs(&cfg.general),
        0
    );
    assert_eq!(
        s1.effective_auto_sync_interval_secs(&cfg.general),
        600
    );

    let s2 = cfg.server("s2").ok_or_else(|| {
        CoreError::InvalidConfig("missing s2".to_owned())
    })?;
    assert!(
        s2.auth.as_ref().is_some_and(AuthConfig::is_noninteractive)
    );
    assert_eq!(
        s2.effective_active_refresh(&cfg.general),
        RefreshPolicy::Manual
    );

    // Zero TTLs must be rejected both globally and per-server.
    let bad_global = "[general]\nactive_ttl_secs = 0\n";
    assert!(NnusConfig::parse_toml(bad_global).is_err());
    let bad_srv = concat!(
        "[servers.x]\nkind = \"nntp\"\n",
        "host = \"news.example.org\"\n",
        "description_ttl_secs = 0\n"
    );
    assert!(NnusConfig::parse_toml(bad_srv).is_err());
    Ok(())
}

#[test]
fn agent_config_parses_validates_and_resolves_categories()
-> Result<(), CoreError> {
    let raw = concat!(
        "[agent]\n",
        "plugged = false\n",
        "covered_servers = [\"local-inn\"]\n",
        "auto_persist_ticked = true\n",
        "\n",
        "[agent.categories.default]\n",
        "fetch_mode = \"none\"\n",
        "expire_read_days = 10\n",
        "\n",
        "[agent.categories.emacs]\n",
        "fetch_mode = \"recent\"\n",
        "recent_count = 50\n",
        "max_bytes = 65536\n",
        "max_lines = 500\n",
        "unread_only = false\n",
        "expire_read_days = 14\n",
        "expire_unread_days = 60\n",
        "expirable_wait_days = 3\n",
        "forget_after_days = 90\n",
        "groups = [\"gmane.emacs.devel\"]\n",
    );
    let mut cfg = NnusConfig::parse_toml(raw)?;
    assert!(!cfg.agent.plugged);
    assert!(cfg.agent.auto_persist_ticked);
    assert!(cfg.agent.is_server_covered("local-inn"));

    let (cat_name, cat) =
        cfg.agent.effective_category_for_group("gmane.emacs.devel");
    assert_eq!(cat_name, "emacs");
    assert_eq!(cat.fetch_mode, AgentFetchMode::Recent);
    assert_eq!(cat.recent_count, 50);
    assert_eq!(cat.max_bytes, 65_536);
    assert_eq!(cat.forget_after_days, 90);

    let (def_name, def_cat) =
        cfg.agent.effective_category_for_group("comp.security.ssh");
    assert_eq!(def_name, "default");
    assert_eq!(def_cat.expire_read_days, 10);

    cfg.agent.assign_group("emacs", "comp.security.ssh");
    assert_eq!(
        cfg.agent
            .effective_category_for_group("comp.security.ssh")
            .0,
        "emacs"
    );
    assert!(cfg.agent.unassign_group("comp.security.ssh"));
    assert_eq!(
        cfg.agent
            .effective_category_for_group("comp.security.ssh")
            .0,
        "default"
    );

    let rendered = cfg.to_toml_string()?;
    let reparsed = NnusConfig::parse_toml(&rendered)?;
    assert_eq!(reparsed, cfg);

    let bad_cat = "[agent.categories.\"bad name\"]\n";
    assert!(NnusConfig::parse_toml(bad_cat).is_err());
    Ok(())
}

#[test]
fn maildir_server_config_validates_and_warns_on_nntp_maildir()
-> Result<(), CoreError> {
    let raw = concat!(
        "[general]\n",
        "body_storage = \"nnpk\"\n",
        "\n",
        "[servers.work]\n",
        "kind = \"maildir\"\n",
        "path = \"~/Mail/work\"\n",
        "layout = \"maildirpp\"\n",
        "delete_mode = \"trash-flag\"\n",
        "\n",
        "[servers.nntp-md]\n",
        "kind = \"nntp\"\n",
        "host = \"127.0.0.1\"\n",
        "port = 1119\n",
        "body_storage = \"maildir\"\n",
    );
    let cfg = NnusConfig::parse_toml(raw)?;
    assert_eq!(cfg.general.body_storage, BodyStorage::Nnpk);

    let work = cfg.server("work").ok_or_else(|| {
        CoreError::InvalidConfig("missing work".to_owned())
    })?;
    assert_eq!(work.kind, ServerKind::Maildir);
    assert_eq!(work.effective_layout(), MaildirLayout::Maildirpp);
    assert_eq!(
        work.effective_delete_mode(),
        MaildirDeleteMode::TrashFlag
    );
    assert_eq!(
        work.effective_body_storage(&cfg.general),
        BodyStorage::Maildir
    );
    assert_eq!(work.effective_port(), 0);
    assert_eq!(work.endpoint(), "~/Mail/work");
    let red = work.redacted(&cfg.general);
    assert_eq!(red.path.as_deref(), Some("~/Mail/work"));
    assert_eq!(red.body_storage, BodyStorage::Maildir);

    // Non-blocking warning on NNTP with body_storage = "maildir".
    let warns = cfg.warnings();
    assert_eq!(warns.len(), 1);
    assert!(warns[0].contains("nntp-md"));

    // Relative path rejected on maildir.
    let bad_rel = concat!(
        "[servers.bad]\n",
        "kind = \"maildir\"\n",
        "path = \"relative/Mail\"\n",
    );
    assert!(NnusConfig::parse_toml(bad_rel).is_err());

    // Auth rejected on maildir.
    let bad_auth = concat!(
        "[servers.bad]\n",
        "kind = \"maildir\"\n",
        "path = \"/tmp/md\"\n",
        "[servers.bad.auth]\n",
        "provider = \"pass\"\n",
    );
    assert!(NnusConfig::parse_toml(bad_auth).is_err());

    // `path` rejected on non-maildir server.
    let bad_nntp = concat!(
        "[servers.bad]\n",
        "kind = \"nntp\"\n",
        "host = \"127.0.0.1\"\n",
        "path = \"/tmp/md\"\n",
    );
    assert!(NnusConfig::parse_toml(bad_nntp).is_err());

    // Tilde expansion helper works without touching real $HOME.
    let expanded =
        crate::expand_tilde_path_with("~/Mail/work", |k| {
            (k == "HOME")
                .then(|| std::ffi::OsString::from("/home/alice"))
        })?;
    assert_eq!(
        expanded,
        std::path::PathBuf::from("/home/alice/Mail/work")
    );
    Ok(())
}

#[test]
fn feeds_config_parses_validates_and_enforces_interval_floor()
-> Result<(), CoreError> {
    let raw = concat!(
        "[[feeds]]\n",
        "url = \"https://planet.emacslife.com/atom.xml\"\n",
        "name = \"planet.emacslife\"\n",
        "interval_secs = 60\n",
        "level = 2\n",
        "topic = \"News\"\n",
        "\n",
        "[[feeds]]\n",
        "url = \"file:///var/local/sample.xml\"\n",
        "interval_secs = 30\n",
        "refresh_unread_on_update = true\n",
    );
    let cfg = NnusConfig::parse_toml(raw)?;
    assert_eq!(cfg.feeds.len(), 2);

    assert!(!cfg.feeds[0].is_local_source());
    assert_eq!(
        cfg.feeds[0].effective_interval_secs(),
        MIN_REMOTE_FEED_INTERVAL_SECS
    );
    assert_eq!(cfg.feeds[0].effective_level(), 2);
    assert!(!cfg.feeds[0].refresh_unread_on_update);

    assert!(cfg.feeds[1].is_local_source());
    assert_eq!(cfg.feeds[1].effective_interval_secs(), 30);
    assert_eq!(cfg.feeds[1].effective_level(), 3);
    assert!(cfg.feeds[1].refresh_unread_on_update);

    let rendered = cfg.to_toml_string()?;
    let reparsed = NnusConfig::parse_toml(&rendered)?;
    assert_eq!(reparsed, cfg);

    // Unsupported scheme rejected.
    let bad_scheme = "[[feeds]]\nurl = \"ftp://example.org/rss\"\n";
    assert!(NnusConfig::parse_toml(bad_scheme).is_err());

    // Zero interval and out-of-range level rejected.
    let bad_iv = concat!(
        "[[feeds]]\n",
        "url = \"https://example.org/rss\"\n",
        "interval_secs = 0\n",
    );
    assert!(NnusConfig::parse_toml(bad_iv).is_err());
    let bad_lv = concat!(
        "[[feeds]]\n",
        "url = \"https://example.org/rss\"\n",
        "level = 10\n",
    );
    assert!(NnusConfig::parse_toml(bad_lv).is_err());

    // Duplicate explicit names rejected.
    let dup_name = concat!(
        "[[feeds]]\n",
        "url = \"https://a.example/feed\"\n",
        "name = \"same\"\n",
        "[[feeds]]\n",
        "url = \"https://b.example/feed\"\n",
        "name = \"same\"\n",
    );
    assert!(NnusConfig::parse_toml(dup_name).is_err());
    Ok(())
}

#[test]
fn imap_server_config_defaults_and_validation()
-> Result<(), CoreError> {
    let raw = concat!(
        "[servers.fastmail]\n",
        "kind = \"imap\"\n",
        "host = \"imap.fastmail.com\"\n",
        "\n",
        "[servers.starttls-imap]\n",
        "kind = \"imap\"\n",
        "host = \"mail.example.org\"\n",
        "port = 143\n",
        "idle = false\n",
        "idle_mailboxes = [\"INBOX\", \"Work\"]\n",
        "idle_renew_secs = 900\n",
    );
    let cfg = NnusConfig::parse_toml(raw)?;

    let fm = cfg.server("fastmail").ok_or_else(|| {
        CoreError::InvalidConfig("missing fastmail".to_owned())
    })?;
    assert_eq!(fm.kind, ServerKind::Imap);
    assert_eq!(fm.effective_tls(), TlsMode::Implicit);
    assert_eq!(fm.effective_port(), 993);
    assert!(fm.effective_idle());
    assert_eq!(fm.effective_idle_mailboxes(), vec!["INBOX"]);
    assert_eq!(
        fm.effective_idle_renew_secs(),
        DEFAULT_IMAP_IDLE_RENEW_SECS
    );
    let red = fm.redacted(&cfg.general);
    assert_eq!(red.idle, Some(true));
    assert_eq!(
        red.idle_renew_secs,
        Some(DEFAULT_IMAP_IDLE_RENEW_SECS)
    );

    let st = cfg.server("starttls-imap").ok_or_else(|| {
        CoreError::InvalidConfig("missing starttls-imap".to_owned())
    })?;
    assert_eq!(st.effective_tls(), TlsMode::Starttls);
    assert_eq!(st.effective_port(), 143);
    assert!(!st.effective_idle());
    assert_eq!(st.effective_idle_mailboxes(), vec!["INBOX", "Work"]);
    assert_eq!(st.effective_idle_renew_secs(), 900);

    // Non-IMAP server rejects idle options.
    let bad_nntp = concat!(
        "[servers.n]\n",
        "kind = \"nntp\"\n",
        "host = \"127.0.0.1\"\n",
        "idle = true\n",
    );
    assert!(NnusConfig::parse_toml(bad_nntp).is_err());

    // Out-of-range idle_renew_secs rejected.
    let bad_renew = concat!(
        "[servers.i]\n",
        "kind = \"imap\"\n",
        "host = \"127.0.0.1\"\n",
        "idle_renew_secs = 1800\n",
    );
    assert!(NnusConfig::parse_toml(bad_renew).is_err());

    // Effective read_only defaults: true for NNTP, false for IMAP
    // and Maildir unless explicitly overridden; mail_expiry_action
    // defaults to keep.
    let ro_cfg = NnusConfig::parse_toml(concat!(
        "[agent.categories.default]\n",
        "mail_expiry_action = \"keep\"\n",
        "[agent.categories.arch]\n",
        "mail_expiry_action = \"move\"\n",
        "mail_expiry_group = \"local:archive.2026\"\n",
        "groups = [\"INBOX\"]\n",
        "[servers.nntp-def]\n",
        "kind = \"nntp\"\n",
        "host = \"127.0.0.1\"\n",
        "[servers.imap-def]\n",
        "kind = \"imap\"\n",
        "host = \"127.0.0.1\"\n",
        "[servers.imap-ro]\n",
        "kind = \"imap\"\n",
        "host = \"127.0.0.1\"\n",
        "read_only = true\n",
        "[servers.md-def]\n",
        "kind = \"maildir\"\n",
        "path = \"/tmp/md\"\n",
    ))?;
    assert!(
        ro_cfg
            .server("nntp-def")
            .is_some_and(ServerConfig::effective_read_only)
    );
    assert!(
        !ro_cfg
            .server("imap-def")
            .is_some_and(ServerConfig::effective_read_only)
    );
    assert!(
        ro_cfg
            .server("imap-ro")
            .is_some_and(ServerConfig::effective_read_only)
    );
    assert!(
        !ro_cfg
            .server("md-def")
            .is_some_and(ServerConfig::effective_read_only)
    );
    let (_, def_cat) =
        ro_cfg.agent.effective_category_for_group("other");
    assert_eq!(def_cat.mail_expiry_action, MailExpiryAction::Keep);
    assert_eq!(def_cat.effective_mail_expiry_group(), None);
    let (_, arch_cat) =
        ro_cfg.agent.effective_category_for_group("INBOX");
    assert_eq!(arch_cat.mail_expiry_action, MailExpiryAction::Move);
    assert_eq!(
        arch_cat.effective_mail_expiry_group(),
        Some("local:archive.2026")
    );
    Ok(())
}

#[test]
fn cross_key_conflict_diagnostics_enforce_errors_and_warnings()
-> Result<(), CoreError> {
    // Rule 1: maildir rejects network transport fields.
    for extra in [
        "host = \"mail.example.org\"\n",
        "port = 993\n",
        "tls = \"implicit\"\n",
        "compress = \"auto\"\n",
        "max_conns = 2\n",
        "allow_insecure_auth = true\n",
    ] {
        let raw = format!(
            concat!(
                "[servers.md]\nkind = \"maildir\"\n",
                "path = \"/var/mail\"\n{0}"
            ),
            extra
        );
        assert!(
            NnusConfig::parse_toml(&raw).is_err(),
            "maildir must reject {extra}"
        );
    }

    // Rule 1 positive: maildir accepts body_storage = "maildir",
    // layout, and delete_mode with zero warnings.
    let valid_md = NnusConfig::parse_toml(concat!(
        "[servers.md]\nkind = \"maildir\"\n",
        "path = \"/var/mail\"\nbody_storage = \"maildir\"\n",
        "layout = \"nested\"\ndelete_mode = \"trash-flag\"\n"
    ))?;
    assert!(valid_md.warnings().is_empty());

    // Rule 2: non-maildir rejects path, layout, and delete_mode.
    for extra in [
        "path = \"/var/mail\"\n",
        "layout = \"maildirpp\"\n",
        "delete_mode = \"unlink\"\n",
    ] {
        let raw = format!(
            concat!(
                "[servers.im]\nkind = \"imap\"\n",
                "host = \"127.0.0.1\"\n{0}"
            ),
            extra
        );
        assert!(
            NnusConfig::parse_toml(&raw).is_err(),
            "imap must reject {extra}"
        );
    }

    // Rule 3: maildir rejects body_storage = "nnpk", and non-imap
    // rejects idle_mailboxes / idle_renew_secs.
    assert!(
        NnusConfig::parse_toml(concat!(
            "[servers.md]\nkind = \"maildir\"\n",
            "path = \"/var/mail\"\nbody_storage = \"nnpk\"\n"
        ))
        .is_err()
    );
    for extra in
        ["idle_mailboxes = [\"INBOX\"]\n", "idle_renew_secs = 600\n"]
    {
        let raw = format!(
            concat!(
                "[servers.n]\nkind = \"nntp\"\n",
                "host = \"127.0.0.1\"\n{0}"
            ),
            extra
        );
        assert!(
            NnusConfig::parse_toml(&raw).is_err(),
            "nntp must reject {extra}"
        );
    }

    // Rule 4: feed rejects read_only = false.
    assert!(
        NnusConfig::parse_toml(concat!(
            "[servers.f]\nkind = \"feed\"\n",
            "host = \"example.org\"\nread_only = false\n"
        ))
        .is_err()
    );

    // Rule 7 errors: move requires group, keep/delete forbid group,
    // unknown server prefix rejected.
    assert!(
        NnusConfig::parse_toml(
            "[agent.categories.c]\nmail_expiry_action = \"move\"\n"
        )
        .is_err()
    );
    assert!(
        NnusConfig::parse_toml(concat!(
            "[agent.categories.c]\n",
            "mail_expiry_action = \"keep\"\n",
            "mail_expiry_group = \"local:archive\"\n"
        ))
        .is_err()
    );
    assert!(
        NnusConfig::parse_toml(concat!(
            "[agent.categories.c]\n",
            "mail_expiry_action = \"move\"\n",
            "mail_expiry_group = \"typo:archive\"\n"
        ))
        .is_err()
    );

    // Rules 5, 6, 7(warn), 8, 9: non-blocking advisories.
    let warn_cfg = NnusConfig::parse_toml(concat!(
        "[agent]\n",
        "covered_servers = [\"ghost-srv\", \"md\"]\n",
        "[agent.categories.del]\n",
        "mail_expiry_action = \"delete\"\n",
        "[servers.news]\n",
        "kind = \"nntp\"\n",
        "host = \"news.example.org\"\n",
        "read_only = false\n",
        "background_auth = \"anonymous\"\n",
        "auto_sync_interval_secs = 60\n",
        "[servers.news.auth]\n",
        "provider = \"pass\"\n",
        "entry = \"nntp/news\"\n",
        "[servers.md]\n",
        "kind = \"maildir\"\n",
        "path = \"/var/mail\"\n",
        "read_only = true\n",
        "[[feeds]]\n",
        "url = \"https://example.org/feed.xml\"\n",
        "interval_secs = 60\n",
    ))?;
    let warns = warn_cfg.warnings();
    assert!(warns.iter().any(|w| w.contains("read_only = false")));
    assert!(warns.iter().any(|w| w.contains("ghost-srv")));
    assert!(warns.iter().any(|w| w.contains("has no effect")));
    assert!(warns.iter().any(|w| w.contains("no writable mail")));
    assert!(warns.iter().any(|w| w.contains("always skips silent")));
    assert!(warns.iter().any(|w| w.contains("clamped to 900s")));
    Ok(())
}
