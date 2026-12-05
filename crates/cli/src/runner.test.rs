use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Parser;
use obj_core::{CaseSensitivity, FileDelivery, SortDirection, Term};

use super::*;
use crate::args::Arguments;
use crate::config::WorkspaceConfig;

static RUNNER_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = RUNNER_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("obj_cli_runner_{tag}_{}_{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn build_query_defaults_fts_insensitive_and_combines_filter_with_sort() {
    let q = build_query(
        Some("rating = 5 SORT BY helpful_vote DESC"),
        Some("Headphones"),
        false,
        vec![],
        10,
        Some(25),
    )
    .unwrap();
    assert_eq!(q.terms.len(), 2);
    assert_eq!(
        q.terms[1],
        Term::Fts {
            index: None,
            needle: "Headphones".into(),
            case: CaseSensitivity::Insensitive,
        }
    );
    assert_eq!(q.sort[0].direction, SortDirection::Descending);
    assert_eq!(q.offset, 10);
    assert_eq!(q.limit, Some(25));

    let sensitive = build_query(None, Some("Headphones"), true, vec![], 0, None).unwrap();
    assert_eq!(
        sensitive.terms,
        vec![Term::Fts {
            index: None,
            needle: "Headphones".into(),
            case: CaseSensitivity::Sensitive,
        }]
    );

    let quoted_pos = build_query(Some(r#""Goethe""#), None, false, vec![], 0, None).unwrap();
    assert_eq!(
        quoted_pos.terms,
        vec![Term::Fts {
            index: None,
            needle: "Goethe".into(),
            case: CaseSensitivity::Insensitive,
        }]
    );

    let conflict = build_query(
        Some("SORT BY year ASC"),
        None,
        false,
        crate::args::parse_sort_flags("year:desc").unwrap(),
        0,
        None,
    );
    assert!(conflict.is_err());
}

#[test]
fn multi_collection_open_cache_refresh_and_sorted_merge_work_end_to_end() {
    let tmp = TempDir::new("multi");
    let a_dir = tmp.0.join("a");
    let b_dir = tmp.0.join("b");
    let cache = tmp.0.join("cache");
    fs::create_dir_all(&a_dir).unwrap();
    fs::create_dir_all(&b_dir).unwrap();
    fs::write(
        a_dir.join("a1.json"),
        r#"{"title":"Goethe Faust","year":1808,"group":1,"suffix":[]}"#,
    )
    .unwrap();
    fs::write(
        a_dir.join("a2.json"),
        r#"{"title":"Schiller Tell","year":1804}"#,
    )
    .unwrap();
    fs::write(
        b_dir.join("b1.json"),
        r#"{"title":"Goethe Werther","year":1774,"group":1,"nullable":null}"#,
    )
    .unwrap();
    fs::write(
        tmp.0.join("obj.json"),
        r#"{
            "cache": "cache",
            "collections": {
                "a": { "path": "a", "fields": ["year","group"] },
                "b": { "path": "b", "fields": ["year","group"] }
            }
        }"#,
    )
    .unwrap();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let args = Arguments::try_parse_from([
            "obj",
            "-c",
            tmp.0.join("obj.json").to_str().unwrap(),
            "--fts",
            "goethe",
        ])
        .unwrap();
        let cfg = WorkspaceConfig::resolve(&args, &tmp.0).unwrap();
        let ws1 = OpenedWorkspace::open_or_build(cfg.clone(), false, false, false)
            .await
            .unwrap();
        assert_eq!(ws1.startup_mode, StartupMode::BuiltAndSaved);
        assert!(cache.join("index.bin").is_file());
        let meta = Query::parse("SORT BY @record.collection DESC, @file.path ASC").unwrap();
        let locators = ws1
            .query(&["a".into(), "b".into()], &meta)
            .delivery(FileDelivery::Locator)
            .run()
            .await
            .unwrap();
        assert_eq!(
            locators
                .hits
                .iter()
                .map(|h| h.collection.as_str())
                .collect::<Vec<_>>(),
            ["b", "a", "a"]
        );
        assert_eq!(
            locators.io.scan_files_opened + locators.io.delivery_files_opened,
            0
        );
        let path = Query::parse("@file.path = 'b/b1.json'").unwrap();
        assert_eq!(
            ws1.query(&["a".into(), "b".into()], &path)
                .delivery(FileDelivery::Locator)
                .run()
                .await
                .unwrap()
                .total,
            1
        );

        let q = build_query(
            Some("SORT BY year DESC"),
            Some("goethe"),
            false,
            vec![],
            0,
            Some(10),
        )
        .unwrap();
        let res = ws1
            .query(&["a".into(), "b".into()], &q)
            .delivery(FileDelivery::Record)
            .run()
            .await
            .unwrap();
        assert_eq!(res.total, 2);
        let ids: Vec<&str> = res.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec!["a1", "b1"]);
        assert!(
            res.hits
                .iter()
                .all(|h| h.payload.is_none() && h.value.is_some())
        );

        let compound = build_query(
            Some("SORT BY absent, year ASC"),
            None,
            false,
            vec![],
            0,
            None,
        )
        .unwrap();
        let sorted = ws1
            .query(&["a".into(), "b".into()], &compound)
            .delivery(FileDelivery::Locator)
            .run()
            .await
            .unwrap();
        assert_eq!(
            sorted
                .hits
                .iter()
                .map(|hit| hit.id.as_str())
                .collect::<Vec<_>>(),
            ["b1", "a2", "a1"]
        );

        let nulls = Query::parse("SORT BY absent, nullable DESC").unwrap();
        let sorted = ws1
            .query(&["a".into(), "b".into()], &nulls)
            .delivery(FileDelivery::Record)
            .run()
            .await
            .unwrap();
        assert_eq!(sorted.hits[0].id, "b1");
        let containers = Query::parse("SORT BY group, suffix").unwrap();
        assert!(
            ws1.query(&["a".into(), "b".into()], &containers)
                .delivery(FileDelivery::Locator)
                .run()
                .await
                .is_err()
        );

        let res_both = ws1
            .query(&["a".into(), "b".into()], &q)
            .delivery(FileDelivery::BytesAndRecord)
            .run()
            .await
            .unwrap();
        assert!(
            res_both
                .hits
                .iter()
                .all(|h| h.payload.is_some() && h.value.is_some())
        );

        // Reopen from cache with refresh.
        fs::write(
            b_dir.join("b2.json"),
            r#"{"title":"GOETHE Wahlverwandtschaften","year":1809}"#,
        )
        .unwrap();
        let ws2 = OpenedWorkspace::open_or_build(cfg.clone(), true, false, false)
            .await
            .unwrap();
        assert_eq!(ws2.startup_mode, StartupMode::OpenedCache);
        let res2 = ws2
            .query(&["a".into(), "b".into()], &q)
            .delivery(FileDelivery::Bytes)
            .run()
            .await
            .unwrap();
        assert_eq!(res2.total, 3);
        let ids2: Vec<&str> = res2.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids2, vec!["b2", "a1", "b1"]);

        // Force full rebuild from scratch overwrites saved index cleanly.
        let ws3 = OpenedWorkspace::open_or_build(cfg, false, true, false)
            .await
            .unwrap();
        assert_eq!(ws3.startup_mode, StartupMode::RebuiltCache);
        let res3 = ws3
            .query(&["a".into(), "b".into()], &q)
            .delivery(FileDelivery::Bytes)
            .run()
            .await
            .unwrap();
        assert_eq!(res3.total, 3);

        // Unsorted multi-collection parallel path (offset=0) preserves deterministic collection order and limit.
        let unsorted_all = build_query(None, Some("goethe"), false, vec![], 0, None).unwrap();
        let all_res = ws3
            .query(&["a".into(), "b".into()], &unsorted_all)
            .delivery(FileDelivery::Record)
            .run()
            .await
            .unwrap();
        let all_ids: Vec<&str> = all_res.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(all_res.total, 3);
        assert_eq!(all_ids, vec!["a1", "b1", "b2"]);

        let unsorted_lim = build_query(None, Some("goethe"), false, vec![], 0, Some(2)).unwrap();
        let lim_res = ws3
            .query(&["a".into(), "b".into()], &unsorted_lim)
            .delivery(FileDelivery::Record)
            .run()
            .await
            .unwrap();
        let lim_ids: Vec<&str> = lim_res.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(lim_res.total, 3);
        assert_eq!(lim_res.emitted, 2);
        assert_eq!(lim_ids, vec!["a1", "b1"]);

        // Paged multi-collection path (offset > 0) matches the exact tail slice.
        let unsorted_page = build_query(None, Some("goethe"), false, vec![], 1, Some(2)).unwrap();
        let page_res = ws3
            .query(&["a".into(), "b".into()], &unsorted_page)
            .delivery(FileDelivery::Record)
            .run()
            .await
            .unwrap();
        let page_ids: Vec<&str> = page_res.hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(page_res.total, 3);
        assert_eq!(page_ids, vec!["b1", "b2"]);
    });
}

#[test]
fn cli_merges_dictionaries_before_limiting_and_reports_fields() {
    let tmp = TempDir::new("facets");
    let mut paths = Vec::new();
    for (name, leader) in [("a", "local-a"), ("b", "local-b")] {
        let dir = tmp.0.join(name);
        fs::create_dir(&dir).unwrap();
        for (i, key) in [leader, leader, leader, "shared", "shared"]
            .into_iter()
            .enumerate()
        {
            fs::write(
                dir.join(format!("{i}.json")),
                serde_json::json!({"tag":[key,key],"seen":{"sub":1}}).to_string(),
            )
            .unwrap();
        }
        paths.push(dir);
    }
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    let run = |flags: &[&str]| {
        let mut argv = vec![
            "obj",
            "--no-config",
            "-p",
            paths[0].to_str().unwrap(),
            "-p",
            paths[1].to_str().unwrap(),
            "-f",
            "tag",
        ];
        argv.extend(flags);
        let args = Arguments::try_parse_from(argv).unwrap();
        args.validate().unwrap();
        let mut out = Vec::new();
        assert_eq!(
            rt.block_on(crate::run_cli(&args, &tmp.0, &mut out)),
            crate::ExitCode::Success
        );
        String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .collect::<Vec<_>>()
    };
    let events = run(&["--facets", "tag", "--limit", "1"]);
    let bucket = events.iter().find(|r| r["type"] == "facet").unwrap();
    assert_eq!(bucket["value"], "shared");
    assert_eq!(bucket["count"], 4);
    let summary = events.iter().find(|r| r["type"] == "facet_done").unwrap();
    assert_eq!(summary["distinct_total"], 3);
    assert_eq!(summary["truncated"], true);
    let fields = run(&["--fields"]);
    assert!(
        fields
            .iter()
            .any(|r| r["path"] == "seen.sub" && r["indexed"] == false)
    );
    for args in [
        ["--fields", "--tui"],
        ["--facets=tag", "--locator-only"],
        ["--facet-null", "--fields"],
    ] {
        assert!(
            Arguments::try_parse_from(["obj", args[0], args[1]])
                .map_or(true, |a| a.validate().is_err()),
            "{args:?}"
        );
    }
}

#[test]
fn cli_emits_optional_evidence_for_final_sorted_winners() {
    let temp = TempDir::new("evidence");
    let dirs = [temp.0.join("a"), temp.0.join("b")];
    for (i, d) in dirs.iter().enumerate() {
        fs::create_dir(d).unwrap();
        fs::write(
            d.join("row.json"),
            serde_json::json!({"year":1800+i,"title":"Goethe und Schiller"}).to_string(),
        )
        .unwrap();
    }
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    for enabled in [false, true] {
        let mut args = Arguments::try_parse_from([
            "obj",
            "-p",
            dirs[0].to_str().unwrap(),
            "-p",
            dirs[1].to_str().unwrap(),
            "-f",
            "year",
            "--limit",
            "1",
            "--offset",
            "1",
            "/Goethe|Schiller/i SORT BY year",
        ])
        .unwrap();
        args.evidence = enabled;
        let mut output = Vec::new();
        assert_eq!(
            rt.block_on(crate::run_cli(&args, &temp.0, &mut output)),
            crate::ExitCode::Success
        );
        let events = String::from_utf8(output)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap())
            .collect::<Vec<_>>();
        let hits: Vec<_> = events.iter().filter(|e| e["type"] == "hit").collect();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["collection"], "b");
        assert_eq!(hits[0].get("matches").is_some(), enabled);
        if enabled {
            assert_eq!(hits[0]["matches"][0]["target"], "title");
            assert_eq!(hits[0]["matches"][0]["spans"].as_array().unwrap().len(), 2);
        }
    }
}

#[test]
fn cli_locale_defaults_and_inline_overrides_apply_to_the_merged_page() {
    let dir = TempDir::new("locales");
    for (name, titles) in [("a", ["Ähre", "Zürich"]), ("b", ["Öl", "Buch"])] {
        let collection = dir.0.join(name);
        fs::create_dir(&collection).unwrap();
        for (i, title) in titles.into_iter().enumerate() {
            fs::write(
                collection.join(format!("{i}.json")),
                serde_json::json!({"title":title}).to_string(),
            )
            .unwrap();
        }
    }
    fs::write(
        dir.0.join("obj.json"),
        r#"{"locale":"de-DE","collections":{
        "a":{"path":"a","locale":"sv-SE"},"b":{"path":"b"}}}"#,
    )
    .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .unwrap();
    for (args, expected) in [
        (
            vec!["obj", "--sort", "title"],
            vec!["Ähre", "Buch", "Öl", "Zürich"],
        ),
        (
            vec!["obj", "SORT BY title COLLATE \"sv-SE\""],
            vec!["Buch", "Zürich", "Ähre", "Öl"],
        ),
        (
            vec!["obj", "--collection", "a", "--sort", "title"],
            vec!["Zürich", "Ähre"],
        ),
        (
            vec![
                "obj",
                "--collection",
                "a",
                "--locale",
                "de",
                "--sort",
                "title",
            ],
            vec!["Ähre", "Zürich"],
        ),
    ] {
        let args = Arguments::try_parse_from(args).unwrap();
        let mut buf = Vec::new();
        assert_eq!(
            rt.block_on(crate::run_cli(&args, &dir.0, &mut buf)),
            crate::ExitCode::Success
        );
        let titles = std::str::from_utf8(&buf)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap())
            .filter(|v| v["type"] == "hit")
            .map(|v| v["data"]["title"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        assert_eq!(titles, expected);
    }
}

#[test]
fn configured_domains_filter_and_sort_across_collections() {
    let dir = TempDir::new("domain-sort");
    let early = "2026-03-01T00:00:00+02:00";
    let late = "2026-02-28T23:00:00Z";
    let mut collections = serde_json::Map::new();
    for (name, ts) in [("a", late), ("b", early)] {
        let path = dir.0.join(name);
        fs::create_dir(&path).unwrap();
        fs::write(
            path.join("row.json"),
            serde_json::json!({"ts":ts,"ip":if name == "a" {"10.0.0.10"} else {"10.0.0.2"}})
                .to_string(),
        )
        .unwrap();
        let config = serde_json::json!({
            "path": name,
            "fields": ["ts", "ip"],
            "field_types": {"ts": "datetime", "ip": "ip"}
        });
        collections.insert(name.into(), config);
    }
    fs::write(
        dir.0.join("obj.json"),
        serde_json::json!({"collections":collections}).to_string(),
    )
    .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .unwrap();
    for filter in [
        "ip = 10.0.0.0/8 SORT BY ts",
        r#"ts >= "2026-02-28 22:00:00" SORT BY ip"#,
        r#"ip = "10.0.0.0/8" SORT BY ts"#,
    ] {
        let args = Arguments::try_parse_from(["obj", "--evidence", filter]).unwrap();
        let mut output = Vec::new();
        assert_eq!(
            rt.block_on(crate::run_cli(&args, &dir.0, &mut output)),
            crate::ExitCode::Success
        );
        let events = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str::<serde_json::Value>(s).unwrap())
            .collect::<Vec<_>>();
        let hits = events
            .iter()
            .filter(|v| v["type"] == "hit")
            .collect::<Vec<_>>();
        assert_eq!(hits.len(), 2);
        for (hit, name) in hits.into_iter().zip(["b", "a"]) {
            assert_eq!(hit["collection"], name);
            let ts = if name == "b" { early } else { late };
            assert_eq!(
                hit["data"]["ts"],
                obj_core::DatetimeKey::parse(ts).unwrap().format()
            );
            assert_eq!(
                hit["matches"][0]["target"],
                filter.split_whitespace().next().unwrap()
            );
        }
    }
}

#[test]
fn changing_only_loader_types_rebuilds_the_workspace_cache() {
    let dir = TempDir::new("cached-domain");
    fs::create_dir(dir.0.join("docs")).unwrap();
    fs::write(dir.0.join("docs/a.json"), r#"{"date":"2026-03-01"}"#).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        for (types, mode, count) in [
            (serde_json::json!({}), StartupMode::BuiltAndSaved, 0),
            (
                serde_json::json!({"date":"date"}),
                StartupMode::RebuiltCache,
                1,
            ),
            (
                serde_json::json!({"date":"date"}),
                StartupMode::OpenedCache,
                1,
            ),
        ] {
            let config = serde_json::json!({"cache":"cache", "collections":{
                "docs":{"path":"docs","fields":["date"],"field_types":types}
            }});
            fs::write(dir.0.join("obj.json"), config.to_string()).unwrap();
            let args = Arguments::try_parse_from(["obj", "date = 2026-03"]).unwrap();
            let cfg = WorkspaceConfig::resolve(&args, &dir.0).unwrap();
            let ws = OpenedWorkspace::open_or_build(cfg, false, false, false)
                .await
                .unwrap();
            assert_eq!(ws.startup_mode, mode);
            let result = ws
                .query(&["docs".into()], &Query::parse("date = 2026-03").unwrap())
                .delivery(FileDelivery::Locator)
                .run()
                .await
                .unwrap();
            assert_eq!(result.total, count);
            assert_eq!(result.io.candidates_scanned, 0);
        }
    });
}

#[test]
fn raw_and_structured_pages_merge_independently_across_collections() {
    let tmp = TempDir::new("mixed-sections");
    for (name, valid, broken) in [("a", "w", "z"), ("b", "c", "b")] {
        let dir = tmp.0.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(format!("{valid}.json")), r#"{"text":"needle"}"#).unwrap();
        fs::write(dir.join(format!("{broken}.json")), "{broken needle").unwrap();
    }
    fs::write(
        tmp.0.join("obj.json"),
        r#"{"collections":{"a":{"path":"a"},"b":{"path":"b"}}}"#,
    )
    .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .build()
        .unwrap();
    for (filter, valid, broken) in [
        (r#""needle""#, "c", "b.json"),
        (r#""needle" SORT BY @file.name"#, "w", "z.json"),
    ] {
        let args = Arguments::try_parse_from([
            "obj",
            "--no-cache",
            "--offset",
            "1",
            "--limit",
            "1",
            "--evidence",
            filter,
        ])
        .unwrap();
        let mut out = Vec::new();
        assert_eq!(
            rt.block_on(crate::run_cli(&args, &tmp.0, &mut out)),
            crate::ExitCode::Success
        );
        let events = std::str::from_utf8(&out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .collect::<Vec<_>>();
        let by_kind = |kind: &str| events.iter().find(|e| e["type"] == kind).unwrap();
        assert_eq!(by_kind("hit")["id"], valid);
        let raw = by_kind("raw_hit");
        assert_eq!(raw["id"], broken);
        assert_eq!(raw["raw"], "{broken needle");
        assert_eq!(raw["matches"][0]["target"], "@root");
        let done = by_kind("query_done");
        assert_eq!(done["total"], 2);
        assert_eq!(done["raw_total"], 2);
        assert_eq!(done["raw_emitted"], 1);
    }
}

#[test]
fn raw_table_shows_late_unicode_match_without_evidence_flag() {
    let dir = TempDir::new("table-snippet");
    fs::write(
        dir.0.join("bad.json"),
        format!("{}Schiller", "é".repeat(900)),
    )
    .unwrap();
    let args = Arguments::try_parse_from([
        "obj",
        "-p",
        dir.0.to_str().unwrap(),
        "--format",
        "table",
        "/Schiller/",
    ])
    .unwrap();
    let mut output = Vec::new();
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    assert_eq!(
        rt.block_on(crate::run_cli(&args, &dir.0, &mut output)),
        crate::ExitCode::Success
    );
    let output = String::from_utf8(output).unwrap();
    assert!(
        output
            .split_once("Raw fallback matches (1)")
            .unwrap()
            .1
            .contains("éSchiller")
    );
}

#[test]
fn cli_reports_typed_fields_and_qualified_relation_facets() {
    let tmp = TempDir::new("relation-facets");
    fs::create_dir(tmp.0.join("docs")).unwrap();
    fs::write(tmp.0.join("docs/doc.json"), r#"{"id":"123","ref":"456"}"#).unwrap();
    let config = tmp.0.join("obj.json");
    fs::write(
        &config,
        r#"{"collections":{"docs":{"path":"docs","fields":["id","ref"],"field_types":{"id":"id"},
        "relations":{"ref":"places"}}}}"#,
    )
    .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    let run = |args: &[&str]| {
        let args =
            Arguments::try_parse_from(std::iter::once("obj").chain(args.iter().copied())).unwrap();
        let mut output = Vec::new();
        let rc = rt.block_on(crate::run_cli(&args, &tmp.0, &mut output));
        assert_eq!(rc, crate::ExitCode::Success);
        String::from_utf8(output).unwrap()
    };
    let fields = run(&["--fields"]);
    assert!(fields.contains(r#""kind":"Id""#));
    assert!(fields.contains(r#""targets":["places"]"#));
    let facets = run(&["--facets", "ref"]);
    assert!(facets.contains(r#""collection":"places""#));
    assert!(facets.contains(r#""id":"456""#));
    assert!(run(&["--format", "table", "--facets", "ref"]).contains("places:456"));
}

#[test]
fn relation_filters_and_sort_work_in_selected_and_merged_cli_queries() {
    let tmp = TempDir::new("relation-cli");
    for name in ["a", "b", "entries"] {
        fs::create_dir(tmp.0.join(name)).unwrap();
    }
    fs::write(tmp.0.join("a/first.json"), r#"{"entry":"late"}"#).unwrap();
    fs::write(tmp.0.join("b/second.json"), r#"{"entry":"early"}"#).unwrap();
    fs::write(tmp.0.join("entries/early.json"), r#"{"year":1801}"#).unwrap();
    fs::write(tmp.0.join("entries/late.json"), r#"{"year":1900}"#).unwrap();
    fs::write(
        tmp.0.join("obj.json"),
        r#"{"collections":{
        "a":{"path":"a","fields":["entry"],"relations":{"entry":"entries"}},
        "b":{"path":"b","fields":["entry"],"relations":{"entry":"entries"}},
        "entries":{"path":"entries","fields":["year"]}}}"#,
    )
    .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    for single in [true, false] {
        let mut args = vec!["obj", "--diagnostic", "--evidence"];
        if single {
            args.extend(["--collection", "a"]);
        }
        args.push("entry.year >= 1800 SORT BY entry.year ASC");
        let args = Arguments::try_parse_from(args).unwrap();
        let mut out = Vec::new();
        assert_eq!(
            rt.block_on(crate::run_cli(&args, &tmp.0, &mut out)),
            crate::ExitCode::Success
        );
        let output = String::from_utf8(out).unwrap();
        assert!(output.contains("RelationExact"));
        let hits: Vec<_> = output
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .filter(|e| e["type"] == "hit")
            .collect();
        assert_eq!(hits.len(), if single { 1 } else { 2 });
        assert_eq!(hits[0]["collection"], if single { "a" } else { "b" });
        assert_eq!(hits[0]["matches"][0]["target"], "entry");
    }
}

#[test]
fn merged_relation_sort_reuses_extractor_cache_and_reports_io() {
    let tmp = TempDir::new("merged-rel-sort-cache");
    for name in ["a", "b", "entries"] {
        fs::create_dir(tmp.0.join(name)).unwrap();
    }
    for i in 0..4 {
        fs::write(tmp.0.join(format!("a/a{i}.json")), r#"{"entry":"shared"}"#).unwrap();
        fs::write(tmp.0.join(format!("b/b{i}.json")), r#"{"entry":"shared"}"#).unwrap();
    }
    fs::write(
        tmp.0.join("entries/shared.json"),
        r#"{"year":1800,"title":"Almanach"}"#,
    )
    .unwrap();
    fs::write(
        tmp.0.join("obj.json"),
        r#"{"collections":{
        "a":{"path":"a","fields":["entry"],"relations":{"entry":"entries"}},
        "b":{"path":"b","fields":["entry"],"relations":{"entry":"entries"}},
        "entries":{"path":"entries","fields":["year","title"]}}}"#,
    )
    .unwrap();
    let args = Arguments::try_parse_from(["obj", "--no-cache", "--tui"]).unwrap();
    let cfg = WorkspaceConfig::resolve(&args, &tmp.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    let ws = rt
        .block_on(OpenedWorkspace::open_or_build(cfg, false, false, false))
        .unwrap();
    let query = Query::parse("SORT BY entry.year ASC, entry.title ASC").unwrap();
    let res = rt
        .block_on(
            ws.query(&["a".into(), "b".into()], &query)
                .delivery(FileDelivery::Locator)
                .run(),
        )
        .unwrap();
    assert_eq!(res.total, 8);
    assert_eq!(res.hits.len(), 8);
    // Per-collection ranks and merge keys both resolve from indexed fields.
    assert_eq!(
        (res.io.candidates_scanned, res.io.scan_files_opened),
        (0, 0)
    );

    // Unindexed target predicate on real disk files also propagates target scan_files_opened.
    let unindexed = Query::parse(r#"entry.title:lower = "almanach""#).unwrap();
    let target_scan = rt
        .block_on(
            ws.query(&["a".into()], &unindexed)
                .delivery(FileDelivery::Locator)
                .run(),
        )
        .unwrap();
    assert_eq!(target_scan.total, 4);
    assert!(target_scan.io.candidates_scanned > 0);
    assert!(target_scan.io.scan_files_opened > 0);
}

fn export_args(args: &[&str]) -> Arguments {
    Arguments::try_parse_from(std::iter::once("obj").chain(args.iter().copied())).unwrap()
}

fn run_export(dir: &std::path::Path, args: &[&str], out: impl std::io::Write) -> crate::ExitCode {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(crate::run_cli(&export_args(args), dir, out))
}

#[test]
fn cli_format_json_compact_and_pretty_preserve_domain_types_and_exact_decimals() {
    let dir = TempDir::new("export-types");
    fs::create_dir(dir.0.join("a")).unwrap();
    fs::write(dir.0.join("a/info.json"),r#"{"id":"001","date":"2026-03-01","ts":"2026-03-01T00:00:00+02:00","ip":"2001:0db8::1","ref":"002","x":1.20,"big":1e500}"#).unwrap();
    fs::write(dir.0.join("obj.json"),r#"{"collections":{"a":{"path":"a","field_types":{"date":"date","ts":"datetime","ip":"ip","id":"id"},"relations":{"ref":"a"}}}}"#).unwrap();
    for (format, flag) in [
        ("json", None),
        ("json", Some("--pretty")),
        ("json", Some("--envelope")),
        ("json", Some("--evidence")),
        ("json", Some("--relations-as-id")),
        ("compact", None),
    ] {
        let mut args = vec!["--format", format, "id = '001'"];
        args.extend(flag);
        let mut out = Vec::new();
        assert_eq!(
            run_export(&dir.0, &args, &mut out),
            crate::ExitCode::Success
        );
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("1.20") && text.contains("1e500"), "{text}");
        let doc: serde_json::Value = serde_json::from_str(&text).unwrap();
        let hit = if format == "json" { &doc[0] } else { &doc };
        let row = hit.get("data").unwrap_or(hit);
        assert_eq!(row["id"], "001");
        assert_eq!(row["date"], "2026-03-01");
        assert_eq!(row["ip"], "2001:db8::1");
        assert_eq!(
            row["ts"],
            obj_core::DatetimeKey::parse("2026-02-28T22:00:00Z")
                .unwrap()
                .format()
        );
        if flag == Some("--relations-as-id") {
            assert_eq!(row["ref"], "002");
        } else {
            assert_eq!(row["ref"]["id"], "002");
        }
        if flag == Some("--evidence") {
            assert!(hit["matches"].is_array());
        }
    }
}

#[test]
fn cli_output_flag_writes_valid_json_file_and_cleans_up_on_error() {
    let dir = TempDir::new("export-file");
    fs::create_dir(dir.0.join("data")).unwrap();
    fs::write(dir.0.join("data/doc.json"), r#"{"x":1}"#).unwrap();
    let dest = dir.0.join("out.json");
    let path = dir.0.join("data");
    let mut args = vec![
        "--format",
        "json",
        "--pretty",
        "-p",
        path.to_str().unwrap(),
        "-o",
        "out.json",
        "x = 1",
    ];
    let mut out = Vec::new();
    assert_eq!(
        run_export(&dir.0, &args, &mut out),
        crate::ExitCode::Success
    );
    assert!(out.is_empty());
    let saved = fs::read(&dest).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&saved).unwrap()[0]["x"],
        1
    );
    *args.last_mut().unwrap() = "x = ";
    assert_ne!(
        run_export(&dir.0, &args, &mut out),
        crate::ExitCode::Success
    );
    assert_eq!(saved, fs::read(dest).unwrap());
    assert!(
        !dir.0
            .read_dir()
            .unwrap()
            .flatten()
            .any(|e| e.path().extension().is_some_and(|x| x == "tmp"))
    );
}

#[test]
fn cli_streaming_broken_pipe_exits_with_success() {
    struct Pipe(usize);
    impl std::io::Write for Pipe {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            let n = self.0.min(buf.len());
            self.0 -= n;
            Ok(n)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let dir = TempDir::new("pipe");
    fs::write(
        dir.0.join("a.json"),
        r#"{"x":1,"name":"long enough to fill pipe"}"#,
    )
    .unwrap();
    for f in ["json", "compact", "ndjson"] {
        assert_eq!(
            run_export(
                &dir.0,
                &["-p", dir.0.to_str().unwrap(), "--format", f, "x = 1"],
                Pipe(10)
            ),
            crate::ExitCode::Success
        );
    }
}

#[test]
fn cli_streaming_multi_collection_unsorted_and_sorted_export_matches_oracle() {
    let dir = TempDir::new("export-merge");
    for name in ["a", "b", "targets"] {
        fs::create_dir(dir.0.join(name)).unwrap();
    }
    for (i, n) in [3, 0, 4, 2, 1, 5].into_iter().enumerate() {
        let col = if i < 3 { "a" } else { "b" };
        fs::write(
            dir.0.join(format!("{col}/{i}.json")),
            format!(r#"{{"n":{n},"link":"{i}"}}"#),
        )
        .unwrap();
        fs::write(
            dir.0.join(format!("targets/{i}.json")),
            format!(r#"{{"rev":{}}}"#, 5 - n),
        )
        .unwrap();
    }
    fs::write(dir.0.join("obj.json"),r#"{"collections":{"a":{"path":"a","relations":{"link":"targets"}},"b":{"path":"b","relations":{"link":"targets"}},"targets":{"path":"targets"}}}"#).unwrap();
    for (query, ids) in [
        ("n >= 0", [1, 2, 3]),
        ("n >= 0 SORT BY n DESC", [2, 0, 3]),
        ("n >= 0 SORT BY link.rev DESC", [4, 3, 0]),
    ] {
        for format in ["json", "compact", "ndjson"] {
            for locator in [false, true] {
                let mut args = vec!["--offset", "1", "--limit", "3", "--format", format, query];
                if locator {
                    args.push("--locator-only");
                } else if format != "ndjson" {
                    args.push("--envelope");
                }
                let mut out = Vec::new();
                assert_eq!(
                    run_export(&dir.0, &args, &mut out),
                    crate::ExitCode::Success
                );
                let rows: Vec<serde_json::Value> = if format == "json" {
                    serde_json::from_slice(&out).unwrap()
                } else {
                    std::str::from_utf8(&out)
                        .unwrap()
                        .lines()
                        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
                        .filter(|v| format != "ndjson" || v["type"] == "hit")
                        .collect()
                };
                assert_eq!(
                    rows.iter()
                        .map(|v| v["id"].as_str().unwrap().parse::<i32>().unwrap())
                        .collect::<Vec<_>>(),
                    ids
                );
                assert!(rows.iter().all(|v| v.get("data").is_none() == locator));
            }
        }
    }
}

#[tokio::test]
async fn open_or_build_cancellable_stops_rebuild_and_preserves_cache() {
    let dir = TempDir::new("cancel-rebuild");
    fs::create_dir(dir.0.join("docs")).unwrap();
    fs::write(dir.0.join("docs/a.json"), "{}").unwrap();
    fs::write(
        dir.0.join("obj.json"),
        r#"{"cache":"cache","collections":{"docs":{"path":"docs"}}}"#,
    )
    .unwrap();
    let args = Arguments::try_parse_from(["obj", "--fields"]).unwrap();
    let config = || WorkspaceConfig::resolve(&args, &dir.0).unwrap();
    OpenedWorkspace::open_or_build(config(), false, false, false)
        .await
        .unwrap();
    let top = dir.0.join("cache/index.bin");
    let col = dir.0.join("cache/collections/docs");
    let manifest = col.join("manifest.bin");
    let before = (fs::read(&top).unwrap(), fs::read(&manifest).unwrap());
    let source = obj_core::CancelSource::new();
    source.cancel();
    let res =
        OpenedWorkspace::open_or_build_cancellable(config(), false, true, false, &source.token())
            .await;
    assert!(matches!(res, Err(RunError::Cancelled)));
    assert_eq!(
        before,
        (fs::read(top).unwrap(), fs::read(manifest).unwrap())
    );
    assert!(
        fs::read_dir(col)
            .unwrap()
            .flatten()
            .all(|e| !e.file_name().to_string_lossy().starts_with(".build-"))
    );
}

#[test]
fn repeated_tag_flags_filter_exports_and_changed_rules_invalidate_cache() {
    let dir = TempDir::new("tags-cache");
    fs::create_dir(dir.0.join("docs")).unwrap();
    fs::write(dir.0.join("docs/r.json"), r#"{"items":[{"x":1}]}"#).unwrap();
    let config = r#"{"cache":"cache","collections":{"docs":{"path":"docs","tags":["root","common"],"sub_records":[{"field":"items","tags":["item","common"]}]}}}"#;
    fs::write(dir.0.join("obj.json"), config).unwrap();
    let args = [
        "--format",
        "json",
        "--envelope",
        "--tag",
        "item",
        "--tag",
        "common",
    ];
    for expected in [1, 0] {
        let mut out = Vec::new();
        assert_eq!(
            run_export(&dir.0, &args, &mut out),
            crate::ExitCode::Success
        );
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows.len(), expected);
        if expected == 1 {
            assert_eq!(rows[0]["tags"], serde_json::json!(["item", "common"]));
            assert_eq!(rows[0]["data"]["x"], 1);
            fs::write(
                dir.0.join("obj.json"),
                config.replace("\"item\"", "\"renamed\""),
            )
            .unwrap();
        }
    }
}

#[test]
fn folder_tag_rules_filter_single_collection_and_invalidate_cache() {
    let dir = TempDir::new("folder-tags-cache");
    fs::create_dir_all(dir.0.join("data/entries")).unwrap();
    fs::create_dir_all(dir.0.join("data/agents")).unwrap();
    fs::write(
        dir.0.join("data/entries/e1.json"),
        r#"{"items":[{"source_id":"it1","basis":true}]}"#,
    )
    .unwrap();
    fs::write(dir.0.join("data/agents/a1.json"), r#"{"name":"Goethe"}"#).unwrap();
    let config = r#"{"cache":"cache","collections":{"all":{"path":"data","recursive":true,"folders":{"agents":{"tags":["agent"]},"entries":{"tags":["entry"],"sub_records":[{"field":"items","id_field":"source_id","tags":["entry_item"]}]}}}}}"#;
    fs::write(dir.0.join("obj.json"), config).unwrap();
    let mut out = Vec::new();
    assert_eq!(
        run_export(
            &dir.0,
            &[
                "--format",
                "json",
                "--envelope",
                "#entry && items.basis = true",
            ],
            &mut out,
        ),
        crate::ExitCode::Success
    );
    let entry_rows: Vec<serde_json::Value> = serde_json::from_slice(&out).unwrap();
    assert_eq!(entry_rows.len(), 1);
    assert_eq!(entry_rows[0]["tags"], serde_json::json!(["entry"]));

    for expected in [1, 0] {
        let mut out = Vec::new();
        assert_eq!(
            run_export(
                &dir.0,
                &["--format", "json", "--envelope", "--tag", "entry_item"],
                &mut out,
            ),
            crate::ExitCode::Success
        );
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows.len(), expected);
        if expected == 1 {
            assert_eq!(rows[0]["id"], "it1");
            assert_eq!(rows[0]["data"]["basis"], true);
            fs::write(
                dir.0.join("obj.json"),
                config.replace("\"entry_item\"", "\"renamed_item\""),
            )
            .unwrap();
        }
    }
}

#[test]
fn filename_id_mode_supports_relation_filtering_across_tagged_folders() {
    let dir = TempDir::new("folder-self-relations");
    fs::create_dir_all(dir.0.join("data/entries")).unwrap();
    fs::create_dir_all(dir.0.join("data/agents")).unwrap();
    fs::write(dir.0.join("data/agents/a1.json"), r#"{"name":"Krause"}"#).unwrap();
    fs::write(
        dir.0.join("data/entries/e1.json"),
        r#"{"title":"Almanach","agents":[{"source_id":"ea1","agent":"a1"}]}"#,
    )
    .unwrap();
    let config = r#"{
        "collections": {
            "musenalm": {
                "path": "data",
                "recursive": true,
                "id_mode": "filename",
                "relations": {
                    "agents[*].agent": "musenalm",
                    "agent": "musenalm"
                },
                "fields": ["name", "agents.agent", "agent"],
                "folders": {
                    "agents": { "tags": ["agent"] },
                    "entries": {
                        "tags": ["entry"],
                        "sub_records": [
                            { "field": "agents", "id_field": "source_id", "tags": ["entry_agent"] }
                        ]
                    }
                }
            }
        }
    }"#;
    fs::write(dir.0.join("obj.json"), config).unwrap();
    for (query, expected_id) in [
        (r#"#entry && agents.agent.name ?= "Krause""#, "e1"),
        (r#"#entry_agent && agent.name = "Krause""#, "ea1"),
    ] {
        let mut out = Vec::new();
        assert_eq!(
            run_export(&dir.0, &["--format", "json", "--envelope", query], &mut out),
            crate::ExitCode::Success
        );
        let rows: Vec<serde_json::Value> = serde_json::from_slice(&out).unwrap();
        assert_eq!(rows.len(), 1, "{query}");
        assert_eq!(rows[0]["id"], expected_id, "{query}");
    }
}

#[test]
fn schema_cli_summary_filtering_and_output_formats() {
    let dir = TempDir::new("schema_cli");
    fs::create_dir(dir.0.join("docs")).unwrap();
    fs::write(dir.0.join("docs/good.json"), r#"{"n":1}"#).unwrap();
    fs::write(dir.0.join("docs/bad.json"), r#"{"n":"x"}"#).unwrap();
    fs::write(
        dir.0.join("definition.json"),
        r#"{"type":"object","fields":{"n":{"type":"integer"}}}"#,
    )
    .unwrap();
    let config = dir.0.join("obj.json");
    fs::write(&config,r#"{"collections":{"docs":{"path":"docs","fields":["n"],"schema_file":"definition.json"}}}"#).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let run = |flags: &[&str]| {
        let mut argv = vec!["obj", "--config", config.to_str().unwrap()];
        argv.extend(flags);
        let args = Arguments::try_parse_from(argv).unwrap();
        let mut out = Vec::new();
        let code = rt.block_on(crate::run_cli(&args, &dir.0, &mut out));
        (code as u8, String::from_utf8(out).unwrap())
    };
    let (code, summary) = run(&["--validate", "--no-schema-scan", "--format", "json"]);
    assert_eq!(code, 2);
    let summary: serde_json::Value = serde_json::from_str(&summary).unwrap();
    assert_eq!(summary[0]["invalid"], 1);
    assert_eq!(summary[0]["files_opened"], 0);
    assert_eq!(run(&["--validate", "n = 1"]).0, 0);
    for format in ["ndjson", "json", "compact", "table", "ids"] {
        let (code, output) = run(&["--schema-mode", "invalid-only", "--format", format]);
        assert_eq!(code, 0, "{output}");
        if format == "table" {
            assert!(output.contains("VALID") && output.contains("1 err"));
        } else if format == "ids" {
            assert!(output.starts_with("docs\tbad\t"));
        } else {
            assert!(output.contains("\"valid\":false"), "{output}");
        }
    }
    let (_, plain) = run(&["n = 1", "--format", "json"]);
    assert!(!plain.contains("validation"));
    let (_, annotated) = run(&[
        "--schema",
        "definition.json",
        "--check-fs",
        "--strict-schema-tags",
        "--format",
        "json",
    ]);
    assert!(annotated.contains("\"validation\""));
}

#[test]
fn schema_cli_pretty_table_ndjson_and_error_paths() {
    let dir = TempDir::new("schema_cli_extra");
    fs::create_dir(dir.0.join("docs")).unwrap();
    fs::write(dir.0.join("docs/good.json"), r#"{"n":1,"extra":"ok"}"#).unwrap();
    fs::write(dir.0.join("docs/bad.json"), r#"{"n":"x","extra":2}"#).unwrap();
    fs::write(
        dir.0.join("unindexed.json"),
        r#"{"type":"object","fields":{"extra":{"type":"string"}}}"#,
    )
    .unwrap();
    let config = dir.0.join("obj.json");
    fs::write(
        &config,
        r#"{"collections":{"docs":{"path":"docs","fields":["n"]}}}"#,
    )
    .unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let run = |flags: &[&str]| {
        let mut argv = vec!["obj", "--config", config.to_str().unwrap()];
        argv.extend(flags);
        let args = Arguments::try_parse_from(argv).unwrap();
        let mut out = Vec::new();
        let code = rt.block_on(crate::run_cli(&args, &dir.0, &mut out));
        (code, String::from_utf8(out).unwrap())
    };
    let (code, _) = run(&["--check-fs"]);
    assert_eq!(code, crate::ExitCode::Arguments);

    let (code, _) = run(&["--validate"]);
    assert_eq!(code, crate::ExitCode::Operation);

    let (code, _) = run(&[
        "--validate",
        "--schema",
        "unindexed.json",
        "--no-schema-scan",
    ]);
    assert_eq!(code, crate::ExitCode::Operation);

    let (code, pretty) = run(&[
        "--validate",
        "--schema",
        "unindexed.json",
        "--format",
        "json",
        "--pretty",
    ]);
    assert_eq!(code, crate::ExitCode::VALIDATION_FAILED);
    assert!(pretty.contains('\n'));
    let parsed: serde_json::Value = serde_json::from_str(&pretty).unwrap();
    assert_eq!(parsed[0]["invalid"], 1);

    let (code, table) = run(&[
        "--validate",
        "--schema",
        "unindexed.json",
        "--format",
        "table",
    ]);
    assert_eq!(code, crate::ExitCode::VALIDATION_FAILED);
    assert!(table.contains("PATH") && table.contains("VIOLATIONS") && table.contains("1/2 valid"));

    let (code, ndjson) = run(&[
        "--validate",
        "--schema",
        "unindexed.json",
        "--format",
        "ndjson",
    ]);
    assert_eq!(code, crate::ExitCode::VALIDATION_FAILED);
    let line: serde_json::Value = serde_json::from_str(ndjson.trim()).unwrap();
    assert_eq!(line["collection"], "docs");

    let (code, valid_only) = run(&[
        "--schema",
        "unindexed.json",
        "--schema-mode",
        "valid-only",
        "--format",
        "ids",
    ]);
    assert_eq!(code, crate::ExitCode::Success);
    assert!(valid_only.starts_with("docs\tgood\t"));
}

#[test]
fn extension_schema_cli_scan_policy_and_diagnostics() {
    use serde_json::json;
    let dir = TempDir::new("schema_extensions_cli");
    fs::create_dir(dir.0.join("docs")).unwrap();
    let config = dir.0.join("obj.json");
    fs::write(
        &config,
        r#"{"collections":{"docs":{"path":"docs","fields":["n","payload","tags"]}}}"#,
    )
    .unwrap();
    for (id, doc) in [
        (
            "good",
            json!({"n":0.3,"payload":"eyJzdWIiOjF9","tags":["x"]}),
        ),
        ("bad", json!({"n":0.31,"payload":"e30","tags":[]})),
        ("encoding", json!({"payload":"!"})),
        ("media", json!({"payload":"_w"})),
    ] {
        fs::write(dir.0.join(format!("docs/{id}.json")), doc.to_string()).unwrap();
    }
    let mut schema = json!({"type":"object","fields":{
        "n":{"type":"number","number":{"multiple_of":"0.1"}},
        "payload":{"type":"string","content":{"encoding":"base64url","media_type":"application/json","schema":{"type":"object","fields":{"sub":{"required":true}}}}}
    }});
    let path = dir.0.join("schema.json");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let run = |flags: &[&str]| {
        let mut argv = vec![
            "obj",
            "--config",
            config.to_str().unwrap(),
            "--schema",
            path.to_str().unwrap(),
        ];
        argv.extend(flags);
        let args = Arguments::try_parse_from(argv).unwrap();
        let mut out = Vec::new();
        let code = rt.block_on(crate::run_cli(&args, &dir.0, &mut out));
        (code, String::from_utf8(out).unwrap())
    };
    fs::write(&path, schema.to_string()).unwrap();
    let (code, out) = run(&["--validate", "--no-schema-scan", "--format", "json"]);
    assert_eq!(code, crate::ExitCode::VALIDATION_FAILED);
    let summary: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(summary[0]["files_opened"], 0);
    assert_eq!(
        run(&["--validate", "--no-schema-scan", "n = 0.3"]).0,
        crate::ExitCode::Success
    );
    schema["fields"]["tags"] = json!({"type":"array","contains":{"type":"string"}});
    fs::write(&path, schema.to_string()).unwrap();
    assert_eq!(
        run(&["--validate", "--no-schema-scan"]).0,
        crate::ExitCode::Operation
    );
    for format in ["table", "json", "ndjson"] {
        let (code, out) = run(&["--validate", "--format", format]);
        assert_eq!(code, crate::ExitCode::VALIDATION_FAILED, "{out}");
        assert!(out.contains("tags"), "{out}");
        let (code, out) = run(&["--schema-mode", "invalid-only", "--format", format]);
        assert_eq!(code, crate::ExitCode::Success);
        for diagnostic in [
            "number_not_multiple_of",
            "array_contains_out_of_range",
            "invalid_content_encoding",
            "invalid_content_media_type",
            "payload.sub",
        ] {
            assert!(out.contains(diagnostic), "{diagnostic} in {out}");
        }
    }
    schema["fields"]["tags"]["array"] = json!({"min_contains":0});
    fs::write(&path, schema.to_string()).unwrap();
    assert_eq!(
        run(&["--validate", "--no-schema-scan", "n = 0.3"]).0,
        crate::ExitCode::Success
    );
}

#[test]
fn temporal_bounds_cli_reports_utc_preview_without_schema_scans() {
    let dir = TempDir::new("temporal_schema");
    fs::create_dir(dir.0.join("docs")).unwrap();
    fs::write(
        dir.0.join("docs/good.json"),
        r#"{"t":"2024-01-01T05:30:00+05:30"}"#,
    )
    .unwrap();
    fs::write(
        dir.0.join("docs/bad.json"),
        r#"{"t":"2023-12-31T16:59:59-07:00"}"#,
    )
    .unwrap();
    let config = dir.0.join("obj.json");
    fs::write(&config,r#"{"collections":{"docs":{"path":"docs","fields":["t"],"field_types":{"t":"datetime"},"schema":{"type":"object","fields":{"t":{"type":"datetime","temporal":{"min":"2024-01-01T00:00:00Z"}}}}}}}"#).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let run = |flags: &[&str]| {
        let mut args = vec![
            "obj",
            "--config",
            config.to_str().unwrap(),
            "--no-schema-scan",
            "--format",
            "json",
        ];
        args.extend(flags);
        let args = Arguments::try_parse_from(args).unwrap();
        let mut out = Vec::new();
        let code = rt.block_on(crate::run_cli(&args, &dir.0, &mut out));
        (code, String::from_utf8(out).unwrap())
    };
    let (code, out) = run(&["--validate"]);
    assert_eq!(code, crate::ExitCode::VALIDATION_FAILED, "{out}");
    let summary: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(summary[0]["files_opened"], 0);
    assert_eq!(summary[0]["invalid"], 1);
    let (code, out) = run(&["--schema-mode", "invalid-only"]);
    assert_eq!(code, crate::ExitCode::Success);
    assert!(
        out.contains("temporal_out_of_range")
            && out.contains("Min 2024-01-01T00:00:00Z")
            && out.contains("2023-12-31T23:59:59Z"),
        "{out}"
    );
}
