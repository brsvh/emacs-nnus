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

//! Opt-in read-only live acceptance tests against public NNTP
//! servers (`news.gmane.io`, `news.eternal-september.org`,
//! `news.solani.org`).
//!
//! Strictly gated behind `NNUS_LIVE_EXTERNAL=1` so offline `make
//! check`, `make distcheck`, and local `:1119` `make check-live`
//! never contact external networks.  All outputs redact credentials
//! and personal account names.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use nnus_mime::{DecodeOptions, PartKind, decode_article};
use nnus_pack::{PackDict, PackReader};
use nnus_store::{
    FetchSelector, LEVEL_SUBSCRIBED_MAX, LEVEL_ZOMBIE, StoreReader,
};
use nnus_sync::{
    FetchConfig, NntpRuntime, SyncConfig, fetch_nntp_bodies,
    sync_nntp_active_list, sync_nntp_overviews, test_nntp_server,
};
use serde_json::{Value, json};

type TestResult =
    Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn find_nnusctl() -> Option<PathBuf> {
    if let Ok(explicit) = env::var("NNUSCTL_BIN") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)?;
    for prof in ["debug", "release"] {
        let p = root.join("target").join(prof).join("nnusctl");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

#[derive(Debug)]
struct ExternalServerReport {
    server: String,
    host: String,
    port: u16,
    tls_mode: String,
    tls_version: Option<String>,
    authenticated: bool,
    compression_active: bool,
    implementation: Option<String>,
    groups_discovered: usize,
    active_list_secs: f64,
    all_discovered_zombie: bool,
    sample_group: String,
    overview_rows: usize,
    ov_low: Option<i64>,
    ov_high: i64,
    bodies_fetched: usize,
    bodies_decoded_ok: usize,
    strictly_readonly: bool,
    verb_counts: BTreeMap<String, u64>,
}

impl ExternalServerReport {
    fn to_json(&self) -> Value {
        json!({
            "server": self.server,
            "host": self.host,
            "port": self.port,
            "tls_mode": self.tls_mode,
            "tls_version": self.tls_version,
            "authenticated": self.authenticated,
            "compression_active": self.compression_active,
            "implementation": self.implementation,
            "groups_discovered": self.groups_discovered,
            "active_list_secs": self.active_list_secs,
            "all_discovered_zombie": self.all_discovered_zombie,
            "sample_group": self.sample_group,
            "overview_rows": self.overview_rows,
            "ov_low": self.ov_low,
            "ov_high": self.ov_high,
            "bodies_fetched": self.bodies_fetched,
            "bodies_decoded_ok": self.bodies_decoded_ok,
            "strictly_readonly": self.strictly_readonly,
            "verb_counts": self.verb_counts,
        })
    }
}

const EXTERNAL_CONFIG: &str = concat!(
    "[general]\n",
    "default_overview_depth = 200\n",
    "idle_timeout_secs = 120\n",
    "io_timeout_secs = 30\n\n",
    "[servers.gmane]\n",
    "kind = \"nntp\"\n",
    "host = \"news.gmane.io\"\n",
    "port = 119\n",
    "tls = \"starttls\"\n",
    "compress = \"auto\"\n",
    "read_only = true\n",
    "max_conns = 2\n",
    "overview_depth = 200\n\n",
    "[servers.eternal-september]\n",
    "kind = \"nntp\"\n",
    "host = \"news.eternal-september.org\"\n",
    "port = 563\n",
    "tls = \"implicit\"\n",
    "compress = \"auto\"\n",
    "read_only = true\n",
    "max_conns = 2\n",
    "overview_depth = 200\n\n",
    "[servers.eternal-september.auth]\n",
    "provider = \"pass\"\n",
    "mode = \"proactive\"\n\n",
    "[servers.solani]\n",
    "kind = \"nntp\"\n",
    "host = \"news.solani.org\"\n",
    "port = 563\n",
    "tls = \"implicit\"\n",
    "compress = \"auto\"\n",
    "read_only = true\n",
    "max_conns = 2\n",
    "overview_depth = 200\n\n",
    "[servers.solani.auth]\n",
    "provider = \"pass\"\n",
    "mode = \"proactive\"\n"
);

fn choose_sample_group(
    reader: &StoreReader,
    sid: nnus_core::ServerId,
    preferred: &[&str],
) -> Result<String, Box<dyn std::error::Error + Send + Sync>> {
    for &cand in preferred {
        let page =
            reader.group_browse_page(sid, Some(cand), 0, 10)?;
        if let Some(row) = page
            .rows
            .into_iter()
            .find(|r| r.name == cand && r.estimated_count >= 5)
        {
            return Ok(row.name);
        }
    }
    let page = reader.group_browse_page(sid, None, 0, 500)?;
    if let Some(row) =
        page.rows.into_iter().find(|r| r.estimated_count >= 5)
    {
        return Ok(row.name);
    }
    Err("no non-empty public newsgroup found on server".into())
}

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[ignore = "opt-in external public NNTP test (NNUS_LIVE_EXTERNAL=1)"]
async fn live_external_three_servers_readonly_acceptance()
-> TestResult {
    if env::var("NNUS_LIVE_EXTERNAL").as_deref() != Ok("1") {
        return Ok(());
    }

    let root = env::temp_dir()
        .join(format!("nnus-ext-live-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root)?;
    let _guard = TempDirGuard(root.clone());
    let db = root.join("meta.sqlite");
    let cache = root.join("cache");
    let cfg_path = root.join("config.toml");
    fs::write(&cfg_path, EXTERNAL_CONFIG)?;

    if let Some(nnusctl) = find_nnusctl() {
        let auth_out = Command::new(&nnusctl)
            .args(["auth", "check", "--config"])
            .arg(&cfg_path)
            .arg("--json")
            .output()?;
        assert!(
            auth_out.status.success(),
            "nnusctl auth check failed: {}",
            String::from_utf8_lossy(&auth_out.stderr)
        );
        let auth_json: serde_json::Value =
            serde_json::from_slice(&auth_out.stdout)?;
        assert_eq!(auth_json["ok"], true);
        let checks = auth_json["checks"]
            .as_array()
            .ok_or("missing checks array")?;
        assert_eq!(checks.len(), 2);
        for c in checks {
            assert_eq!(c["ok"], true);
            assert_eq!(c["username_mask"], "<redacted>");
        }
    }

    let runtime = NntpRuntime::load_from_path(&cfg_path)?;
    let targets: &[(&str, bool, &[&str])] = &[
        (
            "gmane",
            false,
            &["gmane.emacs.devel", "gmane.comp.version-control.git"],
        ),
        (
            "eternal-september",
            true,
            &[
                "eternal-september.support",
                "comp.lang.c",
                "comp.emacs",
            ],
        ),
        (
            "solani",
            true,
            &["solani.general", "comp.lang.c", "comp.emacs"],
        ),
    ];

    let mut reports = Vec::with_capacity(targets.len());

    for &(srv_name, expect_auth, preferred_groups) in targets {
        let resolved = runtime.resolve_nntp_server(srv_name, None)?;
        let pool = runtime.pool_for(&resolved);

        // 1. Handshake test.
        let test_rep = test_nntp_server(&resolved).await?;
        assert!(test_rep.strictly_readonly);
        assert!(
            test_rep.tls_version.is_some(),
            "{srv_name}: expected active TLS"
        );
        assert_eq!(
            test_rep.authenticated, expect_auth,
            "{srv_name}: unexpected auth state"
        );

        // 2. Active-list discovery (all level 8 zombies, 0 auto-sub).
        let act_rep = nnus_test_support::harness::with_test_store(
            &db,
            |w, _r| {
                let res_c = resolved.clone();
                let pool_c = pool.clone();
                async move {
                    sync_nntp_active_list(&w, &res_c, Some(&pool_c))
                        .await
                }
            },
        )
        .await?;
        assert!(act_rep.strictly_readonly);
        assert!(
            act_rep.groups_discovered > 0,
            "{srv_name}: expected >0 active groups"
        );

        let (sid, all_zombie, sample_group) = {
            let reader = StoreReader::open(&db)?;
            let (sid, cfg_json) = reader
                .server_config(srv_name)?
                .ok_or("server missing in db")?;
            assert!(
                !cfg_json.contains("password"),
                "unexpected password field in server.config"
            );
            let sub_cnt: i64 = reader.with_conn(|c| {
                Ok(c.query_row(
                    concat!(
                        "SELECT COUNT(*) FROM group_info ",
                        "WHERE server = ?1 AND level <= ?2"
                    ),
                    (sid.get(), LEVEL_SUBSCRIBED_MAX),
                    |r| r.get(0),
                )?)
            })?;
            let zombie_cnt: i64 = reader.with_conn(|c| {
                Ok(c.query_row(
                    concat!(
                        "SELECT COUNT(*) FROM group_info ",
                        "WHERE server = ?1 AND level = ?2"
                    ),
                    (sid.get(), LEVEL_ZOMBIE),
                    |r| r.get(0),
                )?)
            })?;
            assert_eq!(
                sub_cnt, 0,
                "{srv_name}: LIST ACTIVE auto-subscribed {sub_cnt}"
            );
            let all_z = usize::try_from(zombie_cnt).unwrap_or(0)
                == act_rep.groups_discovered;
            assert!(
                all_z,
                "{srv_name}: zombies={zombie_cnt} != discovered={}",
                act_rep.groups_discovered
            );
            let grp =
                choose_sample_group(&reader, sid, preferred_groups)?;
            (sid, all_z, grp)
        };

        // 3. Sliding-window overview sync (overview_depth = 200).
        let mut sync_cfg =
            SyncConfig::from_resolved(&resolved, Some(pool.clone()));
        sync_cfg.group = Some(sample_group.clone());
        sync_cfg.overview_depth = 200;
        let sync_rep = nnus_test_support::harness::with_test_store(
            &db,
            |w, r| async move {
                sync_nntp_overviews(&w, &r, &sync_cfg).await
            },
        )
        .await?;
        assert!(sync_rep.invariants_ok);
        assert!(sync_rep.audit.is_strictly_readonly());
        assert_eq!(sync_rep.groups_synced, 1);
        assert!(
            sync_rep.rows_downloaded > 0
                && sync_rep.rows_downloaded <= 200,
            "{srv_name}/{sample_group}: rows={}",
            sync_rep.rows_downloaded
        );

        let (gid, ov_low, ov_high) = {
            let reader = StoreReader::open(&db)?;
            let gid = reader
                .resolve_group_on_server(
                    &sample_group,
                    Some(srv_name),
                )?
                .ok_or("missing synced sample group")?;
            let st = reader.group_sync_state(gid)?;
            assert!(
                st.ov_low.is_some(),
                "{srv_name}/{sample_group}: missing ov_low"
            );
            (gid, st.ov_low, st.ov_high)
        };

        // 4. Checkout 5 most recent article bodies into cache .nnpk.
        let fcfg = FetchConfig {
            endpoint: resolved.endpoint(),
            group: sample_group.clone(),
            selector: FetchSelector::Recent(5),
            cache_dir: cache.clone(),
            dict_path: None,
            max_conns: 1,
            batch_size: 5,
            connect: Some(resolved.connect.clone()),
            auth: resolved.auth.clone(),
            pool: Some(pool.clone()),
        };
        let fetch_rep =
            nnus_test_support::harness::with_test_store(
                &db,
                |w, r| async move {
                    fetch_nntp_bodies(&w, &r, &fcfg).await
                },
            )
            .await?;
        assert!(fetch_rep.audit.is_strictly_readonly());
        assert!(
            fetch_rep.fetched >= 3,
            "{srv_name}/{sample_group}: fetched only {}",
            fetch_rep.fetched
        );

        // 5. Decode fetched articles via nnus-mime (zero errors).
        let decoded_ok = {
            let reader = StoreReader::open(&db)?;
            let aids: Vec<i64> = reader.with_conn(|c| {
                let mut stmt = c.prepare(concat!(
                    "SELECT ga.aid FROM group_article ga ",
                    "JOIN article a ON a.id = ga.aid ",
                    "WHERE ga.grp = ?1 AND a.loc IS NOT NULL ",
                    "ORDER BY ga.artnum DESC LIMIT 5"
                ))?;
                let rows = stmt
                    .query_map([gid.get()], |r| r.get::<_, i64>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(rows)
            })?;
            let mut ok_count = 0usize;
            for aid_i64 in aids {
                let rec = reader
                    .article_record(nnus_core::Aid::new(aid_i64))?
                    .ok_or("missing fetched article record")?;
                let loc = rec.loc.ok_or("missing pack loc")?;
                let ploc = reader
                    .pack_location(loc.pack_id())?
                    .ok_or("missing pack location")?;
                let dict = ploc
                    .dict_path
                    .as_ref()
                    .map(|p| {
                        PackDict::load(
                            ploc.dict_id,
                            &ploc.dict_scope,
                            p,
                        )
                    })
                    .transpose()?;
                let pr = PackReader::open(&ploc.path, dict.as_ref())?;
                let raw = pr.read_at(loc.offset(), rec.bytes)?;
                let decoded = decode_article(
                    &raw.raw,
                    &DecodeOptions::default(),
                );
                for part in &decoded.parts {
                    if !matches!(
                        part.kind,
                        PartKind::Image | PartKind::Attachment
                    ) {
                        let txt = std::str::from_utf8(
                            part.payload.as_bytes(),
                        )?;
                        assert!(
                            !txt.contains('\r'),
                            "CR found in decoded text part"
                        );
                    }
                }
                ok_count += 1;
            }
            ok_count
        };
        assert_eq!(decoded_ok, fetch_rep.fetched);

        let mut combined_audit = test_rep.audit;
        combined_audit.merge(&act_rep.audit);
        combined_audit.merge(&sync_rep.audit);
        combined_audit.merge(&fetch_rep.audit);
        assert!(combined_audit.is_strictly_readonly());
        let _ = sid;

        reports.push(ExternalServerReport {
            server: srv_name.to_owned(),
            host: test_rep.host,
            port: test_rep.port,
            tls_mode: test_rep.tls_mode,
            tls_version: test_rep.tls_version,
            authenticated: test_rep.authenticated,
            compression_active: test_rep.compression_active
                || act_rep.compression_active,
            implementation: test_rep.implementation,
            groups_discovered: act_rep.groups_discovered,
            active_list_secs: act_rep.elapsed_secs,
            all_discovered_zombie: all_zombie,
            sample_group,
            overview_rows: sync_rep.rows_downloaded,
            ov_low,
            ov_high,
            bodies_fetched: fetch_rep.fetched,
            bodies_decoded_ok: decoded_ok,
            strictly_readonly: combined_audit.is_strictly_readonly(),
            verb_counts: combined_audit.counts,
        });
    }

    runtime.evict_all_idle();

    let verify = StoreReader::open(&db)?.verify()?;
    assert!(
        verify.ok,
        "db verify failed after external live sync: {:?}",
        verify.errors
    );

    let suite = json!({
        "db_verify_ok": verify.ok,
        "servers": reports
            .iter()
            .map(ExternalServerReport::to_json)
            .collect::<Vec<_>>(),
    });
    let json = serde_json::to_string_pretty(&suite)?;
    if let Ok(out_path) = env::var("NNUS_EXTERNAL_REPORT")
        && !out_path.trim().is_empty()
    {
        fs::write(out_path, format!("{json}\n"))?;
    }

    Ok(())
}
