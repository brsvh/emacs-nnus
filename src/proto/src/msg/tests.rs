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
fn session_id_validator_rejects_traversal_and_empty() {
    assert!(is_valid_session_id("nnusctl-1234-1"));
    assert!(is_valid_session_id("abc_DEF-09"));
    assert!(!is_valid_session_id(""));
    assert!(!is_valid_session_id(".."));
    assert!(!is_valid_session_id("a/b"));
    assert!(!is_valid_session_id("a..b"));
    assert!(!is_valid_session_id(&"a".repeat(65)));
}

#[test]
fn rpc_error_codes_roundtrip_snake_case() -> Result<(), String> {
    assert_eq!(RpcErrorCode::ALL.len(), 34);
    let mut seen = std::collections::HashSet::new();
    for code in RpcErrorCode::ALL {
        let s = code.as_str();
        assert!(seen.insert(s), "duplicate error code {s}");
        assert_eq!(RpcErrorCode::from_str_code(s), Some(code));
        assert_eq!(code.to_string(), s);
        let encoded = serde_json::to_string(&code)
            .map_err(|e| e.to_string())?;
        assert_eq!(encoded, format!("\"{s}\""));
        let decoded: RpcErrorCode = serde_json::from_str(&encoded)
            .map_err(|e| e.to_string())?;
        assert_eq!(decoded, code);
    }
    assert_eq!(RpcErrorCode::from_str_code("no_such_code"), None);
    Ok(())
}

#[test]
fn group_rpc_payloads_deserialize_defaults() -> Result<(), String> {
    let gl: GroupListParams =
        serde_json::from_str("{}").map_err(|e| e.to_string())?;
    assert_eq!(gl.min_level, 1);
    assert_eq!(gl.max_level, 5);
    assert!(!gl.with_desc);

    let gd_all: GroupDescribeParams =
        serde_json::from_str(r#"{"groups":"all","refresh":true}"#)
            .map_err(|e| e.to_string())?;
    assert_eq!(gd_all.groups, GroupSelector::All("all".to_owned()));
    assert!(gd_all.refresh);

    let gd_ids: GroupDescribeParams =
        serde_json::from_str(r#"{"groups":[1,2]}"#)
            .map_err(|e| e.to_string())?;
    assert_eq!(gd_ids.groups, GroupSelector::Ids(vec![1, 2]));
    assert!(!gd_ids.refresh);

    let bf: GroupBackfillParams =
        serde_json::from_str(r#"{"group_id":7}"#)
            .map_err(|e| e.to_string())?;
    assert_eq!(bf.group_id, 7);
    assert_eq!(bf.count, 5000);
    assert!(!bf.refetch_forgotten);

    let gs: GroupSortParams =
        serde_json::from_str(r#"{"by":"real-name"}"#)
            .map_err(|e| e.to_string())?;
    assert_eq!(gs.by, GroupSortKeyWire::RealName);
    assert!(!gs.reverse);
    assert!(gs.targets.is_none());

    let gy: GroupYankParams =
        serde_json::from_str("{}").map_err(|e| e.to_string())?;
    assert_eq!(gy.count, 1);
    assert!(gy.before.is_none());

    let gc: GroupCatchupParams =
        serde_json::from_str(r#"{"targets":[1,2],"clear":true}"#)
            .map_err(|e| e.to_string())?;
    assert_eq!(gc.targets, vec![1, 2]);
    assert!(gc.clear);
    assert!(!gc.all);

    let ti_dir: TopicIndentParams =
        serde_json::from_str(r#"{"topic_id":4,"dir":1}"#)
            .map_err(|e| e.to_string())?;
    assert_eq!(ti_dir.dir, Some(1));
    assert_eq!(ti_dir.parent, None);

    let ti_root: TopicIndentParams =
        serde_json::from_str(r#"{"topic_id":4,"parent":null}"#)
            .map_err(|e| e.to_string())?;
    assert_eq!(ti_root.parent, Some(None));

    let th: TopicHideParams = serde_json::from_str(
        r#"{"topic_id":2,"hidden":"toggle","show_empty":false}"#,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(th.topic_id, Some(2));
    assert_eq!(
        th.hidden,
        Some(TopicHideMode::Action("toggle".to_owned()))
    );
    assert_eq!(th.show_empty, Some(TopicHideMode::Bool(false)));

    let sb: ServerBrowseParams =
        serde_json::from_str(r#"{"server_id":2}"#)
            .map_err(|e| e.to_string())?;
    assert_eq!(sb.server_id, Some(2));
    assert_eq!(sb.offset, 0);
    assert_eq!(sb.limit, 500);
    assert!(!sb.refresh);

    let sc: ServerCloseParams =
        serde_json::from_str(r#"{"server_id":2,"deny":true}"#)
            .map_err(|e| e.to_string())?;
    assert!(sc.deny);
    assert!(!sc.all);
    assert!(!sc.remove_denials);

    let su: ServerUpsertParams = serde_json::from_str(
        r#"{"name":"gmane","host":"news.gmane.io"}"#,
    )
    .map_err(|e| e.to_string())?;
    assert!(su.read_only);
    assert_eq!(su.host, "news.gmane.io");

    let vo: ViewOpenParams =
        serde_json::from_str(r#"{"group_id":3}"#)
            .map_err(|e| e.to_string())?;
    assert_eq!(vo.group_id, Some(3));
    assert_eq!(vo.mode, ViewModeWire::Threaded);
    assert_eq!(vo.sort, ViewSortWire::Activity);
    assert!(!vo.all);
    assert!(!vo.ephemeral);
    assert!(vo.auto_sync);

    let vw: ViewWindowParams = serde_json::from_str(
        r#"{"view":7,"snap":1,"at":"first-unread"}"#,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(vw.at, ViewAnchorAtWire::FirstUnread);
    assert!(
        serde_json::from_str::<ViewWindowParams>(
            r#"{"view":7,"snap":1,"at":"unread-first"}"#,
        )
        .is_err()
    );
    assert_eq!(vw.before, 10);
    assert_eq!(vw.after, 60);

    let vn: ViewNextParams = serde_json::from_str(
        r#"{"view":7,"from":42,"dir":-1,"pred":"unseen","n":2}"#,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(vn.dir, -1);
    assert_eq!(vn.pred, ViewNextPredWire::Unseen);
    assert_eq!(vn.n, 2);

    let vc: ViewCloseParams = serde_json::from_str(r#"{"view":7}"#)
        .map_err(|e| e.to_string())?;
    assert!(vc.merge_seen);

    let ar: ArticleReferParams =
        serde_json::from_str(r#"{"article_id":42,"mode":"thread"}"#)
            .map_err(|e| e.to_string())?;
    assert_eq!(ar.mode, ArticleReferModeWire::Thread);
    assert_eq!(ar.depth, 1);
    assert_eq!(ar.limit, 500);
    assert!(!ar.server_wide);

    let vlp: ViewLimitPushParams = serde_json::from_str(
        r#"{"view":7,"op":"author","pattern":"alice"}"#,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(vlp.op, ViewLimitOpWire::Author);
    assert!(vlp.case_fold);
    assert!(!vlp.exclude);
    assert!(vlp.sync_remote);

    let pop: ViewLimitPopParams =
        serde_json::from_str(r#"{"view":7}"#)
            .map_err(|e| e.to_string())?;
    assert!(!pop.all);

    let excl: MarkScopeWire = serde_json::from_str(r#""excluded""#)
        .map_err(|e| e.to_string())?;
    assert_eq!(excl, MarkScopeWire::Excluded);

    let vt: ViewThreadParams = serde_json::from_str(
        r#"{"view":7,"op":"kill","article_id":42}"#,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(vt.op, ViewThreadOpWire::Kill);
    assert_eq!(vt.n, 1);
    assert_eq!(vt.mark, ViewThreadKillMarkWire::Killed);
    assert!(vt.hide_killed);

    let vs: ViewSortParams = serde_json::from_str(
        r#"{"view":7,"by":"most-recent-date","reverse":true}"#,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(vs.by, ViewSortByWire::MostRecentDate);
    assert!(vs.reverse);
    assert!(vs.case_fold);
    Ok(())
}

#[test]
fn group_list_14_cols_and_sparse_projections_roundtrip()
-> Result<(), String> {
    assert_eq!(GROUP_COLS.len(), 14);
    assert_eq!(GROUP_COLS[11], "server");
    assert_eq!(GROUP_COLS[12], "server_kind");
    assert_eq!(GROUP_COLS[13], "server_state");

    let params: GroupListParams =
        serde_json::from_str("{}").map_err(|e| e.to_string())?;
    assert!(!params.with_detail);
    let with_det: GroupListParams =
        serde_json::from_str(r#"{"with_detail":true}"#)
            .map_err(|e| e.to_string())?;
    assert!(with_det.with_detail);

    let health = GroupRowHealth {
        imap_idle: true,
        feed_error: None,
        feed_http_status: None,
        oplog_pending: 0,
        oplog_failed: 2,
        last_sync: Some(1_767_000_000),
    };
    assert!(!health.is_empty());
    assert!(GroupRowHealth::default().is_empty());
    let h_val =
        serde_json::to_value(&health).map_err(|e| e.to_string())?;
    assert_eq!(h_val["imap_idle"], true);
    assert_eq!(h_val["oplog_failed"], 2);
    assert!(h_val.get("oplog_pending").is_none());
    assert!(h_val.get("feed_error").is_none());

    let detail = GroupRowDetail {
        dormant: 4,
        ov_low: Some(10),
        ov_high: Some(500),
        active_low: Some(1),
        active_high: Some(500),
        active_count: Some(500),
        highest_modseq: Some(42),
        body_storage: Some("ext-maildir".to_owned()),
        maildir_bytes: Some(8192),
        agent_category: Some("work".to_owned()),
        params_summary: Some("[strict-refs]".to_owned()),
    };

    let res = GroupListResult {
        cols: GROUP_COLS.iter().map(|s| (*s).to_owned()).collect(),
        rows: vec![GroupRowWire(
            1,
            2,
            5,
            1,
            20,
            "INBOX".to_owned(),
            None,
            1,
            Some(9),
            0,
            Some("Work mail".to_owned()),
            "fastmail".to_owned(),
            "imap".to_owned(),
            "opened".to_owned(),
        )],
        special_use: Some(vec![Some("\\Inbox".to_owned())]),
        health: Some(vec![Some(health)]),
        detail: Some(vec![Some(detail)]),
        plugged: false,
        last_sync: Some(1_767_000_000),
        writeback_pending: 3,
        writeback_failed: 2,
        config_warnings: 1,
    };
    let val =
        serde_json::to_value(&res).map_err(|e| e.to_string())?;
    assert_eq!(val["cols"].as_array().map(Vec::len), Some(14));
    assert_eq!(val["rows"][0].as_array().map(Vec::len), Some(14));
    assert_eq!(val["rows"][0][11], "fastmail");
    assert_eq!(val["rows"][0][12], "imap");
    assert_eq!(val["rows"][0][13], "opened");
    assert_eq!(val["special_use"][0], "\\Inbox");
    assert_eq!(val["detail"][0]["maildir_bytes"], 8192);
    assert_eq!(val["plugged"], false);
    assert_eq!(val["writeback_pending"], 3);
    assert_eq!(val["writeback_failed"], 2);
    assert_eq!(val["config_warnings"], 1);
    let back: GroupListResult =
        serde_json::from_value(val).map_err(|e| e.to_string())?;
    assert_eq!(back, res);
    Ok(())
}

#[test]
fn article_html_meta_revisions_and_embed_html_roundtrip()
-> Result<(), String> {
    let ep: ArticlePartParams = serde_json::from_str(
        r#"{"article_id":7,"part":2,"op":"embed-html"}"#,
    )
    .map_err(|e| e.to_string())?;
    assert_eq!(ep.op, ArticlePartOpWire::EmbedHtml);
    assert!(!ep.allow_remote_images);

    let ep_allow: ArticlePartParams = serde_json::from_str(concat!(
        r#"{"article_id":7,"op":"embed-html","#,
        r#""allow_remote_images":true}"#,
    ))
    .map_err(|e| e.to_string())?;
    assert!(ep_allow.allow_remote_images);

    let meta = ArticleHtmlMetaWire {
        rich: true,
        has_plain_alt: true,
        remote_images: 2,
        tracking_pixels: 1,
        remote_domains: vec!["cdn.example.org".to_owned()],
        cid_images: 1,
    };
    let part = ArticlePartWire {
        id: 2,
        kind: "html-text".to_owned(),
        mime: "text/html".to_owned(),
        charset_orig: Some("utf-8".to_owned()),
        name: None,
        depth: None,
        fold: false,
        bytes: 42,
        lines: Some(3),
        w: None,
        h: None,
        blob: Some([0, 42]),
        file: None,
        html_meta: Some(meta),
        undownloaded: false,
    };
    let pv =
        serde_json::to_value(&part).map_err(|e| e.to_string())?;
    assert_eq!(pv["html_meta"]["rich"], true);
    assert_eq!(pv["html_meta"]["remote_images"], 2);
    assert_eq!(pv["html_meta"]["tracking_pixels"], 1);
    assert!(pv.get("undownloaded").is_none());

    let res = ArticleGetResult {
        article_id: 7,
        state: 2,
        mime_class: 0x02,
        headers: vec![[
            "X-Nnus-Feed-Link".to_owned(),
            "https://lwn.net/Articles/1/".to_owned(),
        ]],
        parts: vec![part],
        crypto: Vec::new(),
        thread: ArticleThreadWire::default(),
        unread: None,
        mflags: None,
        xref: Vec::new(),
        fetched_remote: false,
        date_epoch: None,
        revisions: Some(3),
    };
    let rv = serde_json::to_value(&res).map_err(|e| e.to_string())?;
    assert_eq!(rv["revisions"], 3);
    let back: ArticleGetResult =
        serde_json::from_value(rv).map_err(|e| e.to_string())?;
    assert_eq!(back, res);
    Ok(())
}
