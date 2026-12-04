use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Parser;
use obj_core::FileDelivery;

use super::*;
use crate::args::Arguments;
use crate::config::WorkspaceConfig;
use crate::runner::OpenedWorkspace;

static TUI_APP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let id = TUI_APP_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("obj_cli_tui_app_{tag}_{}_{id}", std::process::id()));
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
fn strip_trailing_sort_preserves_quoted_strings_and_rewrites_sort() {
    assert_eq!(
        strip_trailing_sort("rating = 5 SORT BY helpful_vote DESC"),
        "rating = 5"
    );
    assert_eq!(
        strip_trailing_sort("title = 'SORT BY year'"),
        "title = 'SORT BY year'"
    );
    assert_eq!(strip_trailing_sort("SORT BY year ASC"), "");
}

#[test]
fn app_executes_fts_filter_sort_case_toggle_and_files_view() {
    let tmp = TempDir::new("basic");
    let data = tmp.0.join("docs");
    fs::create_dir_all(&data).unwrap();
    fs::write(
        data.join("a.json"),
        r#"{"title":"Faust","author":"Goethe","year":1808}"#,
    )
    .unwrap();
    fs::write(
        data.join("b.json"),
        r#"{"title":"Werther","author":"GOETHE","year":1774}"#,
    )
    .unwrap();
    fs::write(data.join("broken.json"), b"{not valid json").unwrap();

    let args =
        Arguments::try_parse_from(["obj", "-p", data.to_str().unwrap(), "-f", "year", "--tui"])
            .unwrap();
    let cfg = WorkspaceConfig::resolve(&args, &tmp.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let ws = rt
        .block_on(OpenedWorkspace::open_or_build(cfg, false, false, false))
        .unwrap();

    let mut app = App::from_opened(ws, rt.handle().clone(), false);
    {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        app.focus = Focus::Filter;
        super::super::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char(' '), KeyModifiers::CONTROL),
        );
        assert!(app.autocomplete.open());
        assert_eq!(
            (
                &*app.autocomplete.items[0].display,
                &*app.autocomplete.items[0].hint
            ),
            ("year", "[idx]")
        );
        super::super::handle_key(&mut app, KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.filter.text, "year");
        assert!(!app.autocomplete.open());
        app.filter.set_text("title = ");
        app.complete_filter(true);
        assert!(!app.autocomplete.open());
        app.filter.clear();
    }
    assert!(!app.case_sensitive);
    app.launch_query(false);
    let active = app.query_cancel.as_ref().unwrap().token();
    app.schedule_query();
    assert!(active.is_cancelled());
    assert!(app.query_task.is_none());
    assert_eq!(app.delivery, FileDelivery::Record);
    app.search.set_text("goethe");
    app.filter.set_text("year >= 1700 SORT BY year DESC");
    app.execute_query_blocking();
    assert_eq!(app.total, 2);
    assert_eq!(app.hits[0].id, "a");
    assert_eq!(app.hits[1].id, "b");
    assert!(app.hits[0].payload.is_none());
    assert!(app.hits[0].value.is_some());
    let tel = app.telemetry.as_ref().unwrap();
    assert_eq!(tel.sort_route(), SortRoute::Indexed { index: 0 });

    app.slots[0].spec.default_collation = Some(obj_core::SortCollation::new("de-DE"));
    app.apply_sort_choice(Some("title"), true);
    assert_eq!(app.active_sort_label().as_deref(), Some("title ↓ [de-DE]"));
    app.apply_sort_choice(Some("author"), false);
    assert_eq!(app.active_sort_label().as_deref(), Some("author ↑ [de-DE]"));

    // Flip to case-sensitive: only "GOETHE" matches "GOETHE".
    app.case_sensitive = true;
    app.search.set_text("GOETHE");
    app.execute_query_blocking();
    assert_eq!(app.total, 1);
    assert_eq!(app.hits[0].id, "b");

    // Alt+D cycles Record -> Bytes -> Locator -> Record.
    app.toggle_delivery();
    assert_eq!(app.delivery, FileDelivery::Bytes);
    app.toggle_delivery();
    assert_eq!(app.delivery, FileDelivery::Locator);
    app.execute_query_blocking();
    assert!(app.hits[0].payload.is_none());
    assert!(app.hits[0].value.is_none());

    // Opening Detail from Locator mode loads the structured Value via load_value(handle).
    app.open_selected_record_detail();
    assert_eq!(app.view, View::Detail);
    assert!(app.hits[0].value.is_some());
    app.view = View::Records;

    app.toggle_delivery();
    assert_eq!(app.delivery, FileDelivery::Record);

    // Files view exposes both indexed and failed files.
    let all_files = app.refresh_file_rows().len();
    assert_eq!(all_files, 3);
    app.files_failed_only = true;
    let failed_files = app.refresh_file_rows().len();
    assert_eq!(failed_files, 1);

    // Command Palette rebuild resets slots and completes a fresh live build.
    assert!(PaletteAction::ALL.contains(&PaletteAction::RebuildIndex));
    app.execute_palette_action(PaletteAction::RebuildIndex);
    assert!(app.is_indexing());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while app.is_indexing() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(10));
        app.tick(std::time::Instant::now());
    }
    assert!(!app.is_indexing());
    assert_eq!(app.slots[0].records(), 3);
}

#[test]
fn read_bounded_file_enforces_size_limit() {
    let dir = TempDir::new("bounded");
    let path = dir.0.join("detail");
    fs::write(&path, [7; 32]).unwrap();
    assert_eq!(read_bounded_file(&path, 32).unwrap(), [7; 32]);
    assert!(
        read_bounded_file(&path, 16)
            .unwrap_err()
            .contains("File too large")
    );
}

#[test]
fn filter_value_popup_uses_live_dictionaries_without_source_files() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let temp = TempDir::new("popup");
    let path = temp.0.join("record.json");
    fs::write(
        &path,
        serde_json::json!({"étiquette":["café","ca\"ne"],"unindexed":"value"}).to_string(),
    )
    .unwrap();
    let args = Arguments::try_parse_from([
        "obj",
        "-p",
        temp.0.to_str().unwrap(),
        "-f",
        "étiquette",
        "--tui",
    ])
    .unwrap();
    let config = WorkspaceConfig::resolve(&args, &temp.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    let ws = rt
        .block_on(OpenedWorkspace::open_or_build(config, false, false, false))
        .unwrap();
    let mut app = App::from_opened(ws, rt.handle().clone(), false);
    fs::remove_file(path).unwrap();
    let key =
        |app: &mut App, key| super::super::handle_key(app, KeyEvent::new(key, KeyModifiers::NONE));
    app.focus = Focus::Filter;
    app.filter.set_text("étiquette ");
    key(&mut app, KeyCode::Char('='));
    assert_eq!(app.autocomplete.items.len(), 2);
    assert_eq!(app.autocomplete.items[0].hint, "(1)");
    key(&mut app, KeyCode::Down);
    assert_eq!(app.autocomplete.selected, 1);
    key(&mut app, KeyCode::Up);
    assert_eq!(app.autocomplete.selected, 0);
    key(&mut app, KeyCode::Enter);
    assert!(!app.autocomplete.open());
    assert_eq!(app.filter.text, r#"étiquette ="ca\"ne""#);
    assert!(obj_core::Query::parse(&app.filter.text).is_ok());
    app.filter.set_text("étiquette = ca");
    app.complete_filter(true);
    key(&mut app, KeyCode::Esc);
    assert!(!app.autocomplete.open());
    assert_eq!(app.filter.text, "étiquette = ca");
    key(&mut app, KeyCode::Tab);
    assert_eq!(app.focus, Focus::Results);
}

#[test]
fn typing_fields_and_numeric_or_bool_indexed_values_autocompletes_with_arrows_and_enter() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let temp = TempDir::new("auto-fields-and-values");
    for (name, body) in [
        (
            "r1.json",
            r#"{"rating":5.0,"helpful_vote":10,"verified":true,"title":"Great","tags":["synth"]}"#,
        ),
        (
            "r2.json",
            r#"{"rating":5.0,"helpful_vote":0,"verified":true,"title":"Nice","tags":["piano"]}"#,
        ),
        (
            "r3.json",
            r#"{"rating":3.0,"helpful_vote":1,"verified":false,"title":"Okay","tags":["synth"]}"#,
        ),
        (
            "r4.json",
            r#"{"rating":4.0,"helpful_vote":12,"verified":null,"title":"Good","tags":["drums"]}"#,
        ),
    ] {
        fs::write(temp.0.join(name), body).unwrap();
    }
    let args = Arguments::try_parse_from([
        "obj",
        "-p",
        temp.0.to_str().unwrap(),
        "-f",
        "rating",
        "-f",
        "helpful_vote",
        "-f",
        "verified",
        "-f",
        "tags[*]",
        "--tui",
    ])
    .unwrap();
    let config = WorkspaceConfig::resolve(&args, &temp.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    let ws = rt
        .block_on(OpenedWorkspace::open_or_build(config, false, false, false))
        .unwrap();
    let mut app = App::from_opened(ws, rt.handle().clone(), false);
    let key =
        |app: &mut App, key| super::super::handle_key(app, KeyEvent::new(key, KeyModifiers::NONE));

    // Typing a field prefix automatically opens field suggestions without Ctrl+Space.
    app.focus = Focus::Filter;
    key(&mut app, KeyCode::Char('r'));
    assert!(app.autocomplete.open());
    assert_eq!(app.autocomplete.items[0].insert, "rating");
    assert_eq!(app.autocomplete.items[0].hint, "[idx]");
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.filter.text, "rating");
    assert!(!app.autocomplete.open());

    // Typing ` = ` opens numeric indexed values sorted by frequency; Down + Enter picks second.
    for ch in [' ', '=', ' '] {
        key(&mut app, KeyCode::Char(ch));
    }
    assert!(app.autocomplete.open());
    assert_eq!(app.autocomplete.items[0].insert, "5");
    assert_eq!(app.autocomplete.items[0].hint, "(2)");
    assert!(app.autocomplete.items.iter().any(|i| i.insert == "3"));
    assert!(app.autocomplete.items.iter().any(|i| i.insert == "4"));
    key(&mut app, KeyCode::Down);
    let picked = app.autocomplete.items[app.autocomplete.selected]
        .insert
        .clone();
    key(&mut app, KeyCode::Enter);
    assert!(!app.autocomplete.open());
    assert_eq!(app.filter.text, format!("rating = {picked}"));
    assert!(obj_core::Query::parse(&app.filter.text).is_ok());

    // Substring match (`vote` -> `helpful_vote`) and numeric prefix filtering (`1` -> 1, 10, 12).
    app.filter.set_text("rating = 5 && ");
    app.complete_filter(false);
    assert!(app.autocomplete.open());
    for ch in "vote".chars() {
        key(&mut app, KeyCode::Char(ch));
    }
    assert_eq!(app.autocomplete.items[0].insert, "helpful_vote");
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.filter.text, "rating = 5 && helpful_vote");

    for ch in [' ', '>', '=', ' ', '1'] {
        key(&mut app, KeyCode::Char(ch));
    }
    let inserts: Vec<_> = app
        .autocomplete
        .items
        .iter()
        .map(|i| i.insert.as_str())
        .collect();
    assert!(inserts.contains(&"1"));
    assert!(inserts.contains(&"10"));
    assert!(inserts.contains(&"12"));
    assert!(!inserts.contains(&"0"));
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Up);
    key(&mut app, KeyCode::Enter);
    assert!(obj_core::Query::parse(&app.filter.text).is_ok());

    // Boolean and null indexed values complete cleanly.
    app.filter.set_text("verified ");
    key(&mut app, KeyCode::Char('='));
    let bool_inserts: Vec<_> = app
        .autocomplete
        .items
        .iter()
        .map(|i| i.insert.as_str())
        .collect();
    assert!(bool_inserts.contains(&"true"));
    assert!(bool_inserts.contains(&"false"));
    assert!(bool_inserts.contains(&"null"));
    key(&mut app, KeyCode::Char(' '));
    key(&mut app, KeyCode::Char('f'));
    assert_eq!(app.autocomplete.items.len(), 1);
    assert_eq!(app.autocomplete.items[0].insert, "false");
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.filter.text, "verified = false");

    // Wildcard-indexed field (`tags[*]`) also completes when queried without `[*]`.
    app.filter.set_text("tags ");
    key(&mut app, KeyCode::Char('='));
    assert!(
        app.autocomplete
            .items
            .iter()
            .any(|i| i.insert == r#""synth""#)
    );

    // `SORT BY ` opens field suggestions and accepts with Enter.
    app.filter.set_text("rating = 5 SORT BY");
    key(&mut app, KeyCode::Char(' '));
    assert!(app.autocomplete.open());
    key(&mut app, KeyCode::Char('h'));
    assert_eq!(app.autocomplete.items[0].insert, "helpful_vote");
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.filter.text, "rating = 5 SORT BY helpful_vote");
    assert!(obj_core::Query::parse(&app.filter.text).is_ok());
}

#[test]
fn raw_matches_open_as_text_with_line_relative_evidence() {
    use crate::tui::snapshot::{buffer_to_plain_text, render_buffer};
    let temp = TempDir::new("raw-results");
    fs::write(
        temp.0.join("broken.json"),
        "unterminated {\r\nexact needle here",
    )
    .unwrap();
    let args =
        Arguments::try_parse_from(["obj", "-p", temp.0.to_str().unwrap(), "--tui", "--no-cache"])
            .unwrap();
    let config = WorkspaceConfig::resolve(&args, &temp.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let ws = rt
        .block_on(OpenedWorkspace::open_or_build(config, false, false, false))
        .unwrap();
    let mut app = App::from_opened(ws, rt.handle().clone(), false);
    app.delivery = FileDelivery::Locator;
    app.search.set_text("needle");
    app.execute_query_blocking();
    assert_eq!(app.total, 0);
    assert_eq!(app.raw_total, 1);
    assert!(app.raw_hits[0].payload.is_none());
    app.open_export_modal(ExportScope::SelectedRecord);
    let dest = temp.0.join("raw-export.json");
    app.export_modal
        .as_mut()
        .unwrap()
        .path
        .set_text(dest.to_str().unwrap());
    finish_export(&mut app);
    let item: serde_json::Value = serde_json::from_slice(&fs::read(dest).unwrap()).unwrap();
    assert_eq!(item["raw"], "unterminated {\r\nexact needle here");
    assert_eq!(item["failure_kind"], "parse");
    let list = buffer_to_plain_text(&render_buffer(&mut app, 95, 24));
    assert!(list.contains("Raw fallback matches (1)"));
    assert!(list.contains("[RAW]"));
    app.open_selected_record_detail();
    assert_eq!(app.view, View::Detail);
    let frame = render_buffer(&mut app, 95, 24);
    let text = buffer_to_plain_text(&frame);
    let error = app.raw_hits[0].error.as_ref().unwrap();
    assert!(text.contains(&error.chars().take(20).collect::<String>()));
    assert!(text.contains("exact needle here"));
    let highlight = crate::tui::theme::Theme::for_mode(false).match_bg;
    let highlights: String = frame
        .content
        .iter()
        .filter(|cell| cell.bg == highlight)
        .map(|c| c.symbol())
        .collect();
    assert!(highlights.contains("needle"));
}

#[test]
fn scoped_completion_and_search_follow_an_unindexed_relation() {
    let tmp = TempDir::new("relation-completion");
    for name in ["docs", "entries"] {
        fs::create_dir(tmp.0.join(name)).unwrap();
    }
    fs::write(tmp.0.join("docs/d.json"), r#"{"entry":"a"}"#).unwrap();
    fs::write(tmp.0.join("entries/a.json"), r#"{"title":"Faust"}"#).unwrap();
    fs::write(tmp.0.join("obj.json"),r#"{"collections":{"docs":{"path":"docs","relations":{"entry":"entries"}},"entries":{"path":"entries","fields":["title"]}}}"#).unwrap();
    let args = Arguments::try_parse_from(["obj", "--tui"]).unwrap();
    let cfg = WorkspaceConfig::resolve(&args, &tmp.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    let ws = rt
        .block_on(OpenedWorkspace::open_or_build(cfg, false, false, false))
        .unwrap();
    let mut app = App::from_opened(ws, rt.handle().clone(), false);
    app.scope = Scope::Single(
        app.slots
            .iter()
            .position(|s| s.spec.name == "docs")
            .unwrap(),
    );
    for (input, expected) in [
        ("entry.", "entry.title"),
        (r#"entry.title = "F"#, r#""Faust""#),
    ] {
        app.filter.set_text(input);
        app.complete_filter(true);
        assert!(app.autocomplete.items.iter().any(|i| i.insert == expected));
    }
    app.filter.set_text(r#"entry.title = "Faust""#);
    app.execute_query_blocking();
    assert_eq!(app.hits.len(), 1);
    assert_eq!(app.hits[0].id, "d");
}

#[test]
fn relation_autocomplete_handles_wildcards_second_hop_and_unindexed_hints() {
    let tmp = TempDir::new("relation-autocomplete-wildcards");
    for name in ["docs", "entries", "places"] {
        fs::create_dir(tmp.0.join(name)).unwrap();
    }
    fs::write(
        tmp.0.join("docs/d.json"),
        r#"{"entry":"a","places":["p1"]}"#,
    )
    .unwrap();
    fs::write(
        tmp.0.join("entries/a.json"),
        r#"{"title":"Faust","places":["p1"]}"#,
    )
    .unwrap();
    fs::write(tmp.0.join("places/p1.json"), r#"{"name":"Berlin"}"#).unwrap();
    fs::write(
        tmp.0.join("obj.json"),
        r#"{"collections":{
            "docs":{"path":"docs","fields":["places[*]"],"relations":{"entry":"entries","places[*]":"places"}},
            "entries":{"path":"entries","fields":["title","places[*]"],"relations":{"places[*]":"places"}},
            "places":{"path":"places","fields":["name"]}
        }}"#,
    )
    .unwrap();
    let args = Arguments::try_parse_from(["obj", "--tui"]).unwrap();
    let cfg = WorkspaceConfig::resolve(&args, &tmp.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
    let ws = rt
        .block_on(OpenedWorkspace::open_or_build(cfg, false, false, false))
        .unwrap();
    let mut app = App::from_opened(ws, rt.handle().clone(), false);
    app.scope = Scope::Single(
        app.slots
            .iter()
            .position(|s| s.spec.name == "docs")
            .unwrap(),
    );
    for (input, insert, hint) in [
        ("entry.", "entry.title", "[rel->entries]"),
        ("places.", "places.name", "[idx rel->places]"),
        ("places[*].", "places[*].name", "[idx rel->places]"),
        ("places[0].", "places[0].name", "[rel->places]"),
        ("entry.places.", "entry.places.name", "[rel->places]"),
    ] {
        app.filter.set_text(input);
        app.complete_filter(true);
        let item = app
            .autocomplete
            .items
            .iter()
            .find(|i| i.insert == insert)
            .unwrap_or_else(|| panic!("missing {insert} for input {input}"));
        assert_eq!(item.hint, hint, "wrong hint for {input} -> {insert}");
    }
    for input in [
        r#"places.name = "B"#,
        r#"places[*].name = "B"#,
        r#"places[0].name = "B"#,
        r#"entry.places[*].name = "B"#,
    ] {
        app.filter.set_text(input);
        app.complete_filter(true);
        assert!(
            app.autocomplete
                .items
                .iter()
                .any(|i| i.insert == r#""Berlin""#),
            "missing value completion for {input}"
        );
    }
}

fn export_fixture(count: usize) -> (TempDir, tokio::runtime::Runtime, App) {
    let tmp = TempDir::new("export");
    let data = tmp.0.join("docs");
    fs::create_dir(&data).unwrap();
    for i in 0..count {
        fs::write(
            data.join(format!("{i:03}.json")),
            format!(r#"{{"n":{i},"title":"export me"}}"#),
        )
        .unwrap();
    }
    let args =
        Arguments::try_parse_from(["obj", "-p", data.to_str().unwrap(), "--no-cache", "--tui"])
            .unwrap();
    let cfg = WorkspaceConfig::resolve(&args, &tmp.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let ws = rt
        .block_on(OpenedWorkspace::open_or_build(cfg, false, false, false))
        .unwrap();
    let mut app = App::from_opened(ws, rt.handle().clone(), false);
    app.search.set_text("export");
    app.execute_query_blocking();
    (tmp, rt, app)
}

fn finish_export(app: &mut App) {
    app.confirm_export();
    let deadline = Instant::now() + std::time::Duration::from_secs(5);
    while app.is_exporting() && Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(2));
        app.tick(Instant::now());
    }
    assert!(!app.is_exporting());
}

#[test]
fn tui_export_all_matches_exceeding_page_size_streams_all_records() {
    use super::super::export::{ExportFormat::*, ExportPayload};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (tmp, _rt, mut app) = export_fixture(150);
    assert_eq!(app.hits.len(), 100);
    for f in [JsonPretty, JsonCompact, Ndjson] {
        super::super::handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
        );
        assert_eq!(app.overlay, Some(Overlay::Export));
        let m = app.export_modal.as_mut().unwrap();
        assert_eq!(m.scope, ExportScope::AllMatches);
        m.format = f;
        let dest = tmp.0.join("all");
        m.path.set_text(dest.to_str().unwrap());
        if f == Ndjson {
            m.payload = ExportPayload::MetadataEnvelope;
        }
        finish_export(&mut app);
        assert!(
            app.toast
                .as_ref()
                .unwrap()
                .0
                .contains("Exported 150 records")
        );
        let bytes = fs::read(dest).unwrap();
        let rows: Vec<serde_json::Value> = if f == Ndjson {
            std::str::from_utf8(&bytes)
                .unwrap()
                .lines()
                .map(|l| {
                    let envelope: serde_json::Value = serde_json::from_str(l).unwrap();
                    assert!(!envelope["matches"].as_array().unwrap().is_empty());
                    envelope["data"].clone()
                })
                .collect()
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        assert_eq!(
            rows.iter()
                .map(|v| v["n"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            (0..150).collect::<Vec<_>>()
        );
    }
}

#[test]
fn tui_export_selected_record_works_in_locator_mode() {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (tmp, _rt, mut app) = export_fixture(1);
    app.delivery = FileDelivery::Locator;
    app.execute_query_blocking();
    assert!(app.current_hit().unwrap().value.is_none());
    app.view = View::Detail;
    super::super::handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE),
    );
    let m = app.export_modal.as_mut().unwrap();
    assert_eq!(m.scope, ExportScope::SelectedRecord);
    let dest = tmp.0.join("one.json");
    m.path.set_text(dest.to_str().unwrap());
    finish_export(&mut app);
    let row: serde_json::Value = serde_json::from_slice(&fs::read(dest).unwrap()).unwrap();
    assert_eq!(row["title"], "export me");
}

#[test]
fn tui_export_overlay_default_filename_updates_until_user_edits_path() {
    use super::super::export::ExportField;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let (_tmp, _rt, mut app) = export_fixture(1);
    let collection = app.current_hit().unwrap().collection.clone();
    app.open_export_modal(ExportScope::AllMatches);
    let m = app.export_modal.as_mut().unwrap();
    assert_eq!(m.path.text, "obj-export.json");
    m.focus = ExportField::Format;
    m.toggle_focused(false);
    assert_eq!(m.path.text, "obj-export.ndjson");
    m.focus = ExportField::Scope;
    m.toggle_focused(true);
    assert_eq!(m.path.text, format!("{collection}-000.ndjson"));
    m.focus = ExportField::Path;
    super::super::handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE),
    );
    let m = app.export_modal.as_mut().unwrap();
    let edited = m.path.text.clone();
    assert!(edited.ends_with("ndjsonj"));
    m.next_field();
    m.toggle_focused(true);
    assert_eq!(m.path.text, edited);
}

#[test]
fn tui_export_invalid_directory_shows_error_toast_without_crashing() {
    let (tmp, _rt, mut app) = export_fixture(1);
    app.open_export_modal(ExportScope::AllMatches);
    app.export_modal
        .as_mut()
        .unwrap()
        .path
        .set_text(tmp.0.join("missing/out").to_str().unwrap());
    finish_export(&mut app);
    assert!(app.toast.as_ref().unwrap().0.contains("Export failed:"));
}

#[test]
fn tui_cancelled_export_preserves_target() {
    use super::super::export::{ExportFormat, ExportPayload};
    let (tmp, rt, app) = export_fixture(1);
    let dest = tmp.0.join("previous");
    fs::write(&dest, "saved").unwrap();
    let src = obj_core::CancelSource::new();
    src.cancel();
    let job = app.export_job(ExportScope::AllMatches).unwrap();
    assert!(matches!(
        rt.block_on(run_export_job(
            job,
            dest.clone(),
            ExportFormat::JsonPretty,
            ExportPayload::RecordsOnly,
            src.token()
        )),
        Err(ExportRunError::Cancelled)
    ));
    assert_eq!(fs::read(dest).unwrap(), b"saved");
    assert!(
        !tmp.0
            .read_dir()
            .unwrap()
            .flatten()
            .any(|e| e.path().extension().is_some_and(|x| x == "tmp"))
    );
}

#[test]
fn picker_tags_drive_pages_exports_completion_and_scrolling() {
    use super::super::snapshot::{buffer_to_plain_text, render_buffer};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let temp = TempDir::new("tag-picker");
    fs::create_dir(temp.0.join("a")).unwrap();
    fs::create_dir(temp.0.join("b")).unwrap();
    fs::write(temp.0.join("a/row.json"), r#"{"items":[{}]}"#).unwrap();
    fs::write(temp.0.join("b/row.json"), "{}").unwrap();
    let tags: Vec<_> = (0..26).map(|i| format!("tag{i:02}")).collect();
    let config = serde_json::json!({"collections":{"a":{"path":"a","tags":["entry"],"sub_records":[{"field":"items","tags":["entry_item","quoted tag"]}]},"b":{"path":"b","tags":tags}}});
    fs::write(temp.0.join("obj.json"), config.to_string()).unwrap();
    let args = Arguments::try_parse_from(["obj", "--no-cache", "--tui"]).unwrap();
    let cfg = WorkspaceConfig::resolve(&args, &temp.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let ws = rt
        .block_on(OpenedWorkspace::open_or_build(cfg, false, false, false))
        .unwrap();
    let mut app = App::from_opened(ws, rt.handle().clone(), false);
    let key = |app: &mut App, code| {
        super::super::handle_key(app, KeyEvent::new(code, KeyModifiers::NONE))
    };
    let pick = |app: &mut App, name: &str| {
        app.overlay = Some(Overlay::Collections);
        app.collection_picker = app
            .scope_picker_items()
            .iter()
            .position(|item| matches!(item,ScopePickerItem::Tag{name:tag,..} if tag==name))
            .unwrap();
    };
    pick(&mut app, "tag25");
    let text = buffer_to_plain_text(&render_buffer(&mut app, 90, 19));
    assert!(text.contains("Collections & Tags"));
    assert!(text.contains("#tag25"));
    pick(&mut app, "entry_item");
    key(&mut app, KeyCode::Enter);
    assert!(app.overlay.is_none());
    pick(&mut app, "quoted tag");
    key(&mut app, KeyCode::Char(' '));
    assert_eq!(app.overlay, Some(Overlay::Collections));
    assert_eq!(app.selected_tags, ["entry_item", "quoted tag"]);
    key(&mut app, KeyCode::Esc);
    app.execute_query_blocking();
    assert_eq!(app.total, 1);
    assert!(app.scope_label().ends_with("#entry_item #\"quoted tag\""));
    let ExportJob::AllMatches { query, .. } = app.export_job(ExportScope::AllMatches).unwrap()
    else {
        panic!()
    };
    assert_eq!(query.terms.len(), 2);
    app.open_selected_record_detail();
    for width in [72, 120] {
        let text = buffer_to_plain_text(&render_buffer(&mut app, width, 25));
        assert!(text.contains("#entry_item"), "{text}");
        if width == 120 {
            assert!(text.contains("#\"quoted tag\""), "{text}");
        }
    }
    app.view = View::Records;
    for (prefix, name, insert) in [
        ("#en", "#entry_item", "#entry_item"),
        ("#qu", "#\"quoted tag\"", "#\"quoted tag\""),
    ] {
        app.filter.set_text(prefix);
        app.complete_filter(false);
        let item = app
            .autocomplete
            .items
            .iter()
            .find(|i| i.display == name)
            .unwrap();
        assert_eq!(item.insert, insert);
        assert_eq!(item.hint, "(1)");
    }
    app.filter.clear();
    app.overlay = Some(Overlay::Collections);
    app.collection_picker = 2;
    key(&mut app, KeyCode::Enter);
    assert!(app.selected_tags.is_empty());
    assert_eq!(app.scope, Scope::Single(1));
    pick(&mut app, "tag00");
    key(&mut app, KeyCode::Char(' '));
    app.collection_picker = app
        .scope_picker_items()
        .iter()
        .position(|i| *i == ScopePickerItem::AllTags)
        .unwrap();
    key(&mut app, KeyCode::Enter);
    assert!(app.selected_tags.is_empty());
}

#[test]
fn single_collection_with_folder_tags_opens_tags_only_picker() {
    use super::super::snapshot::{buffer_to_plain_text, render_buffer};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    let temp = TempDir::new("single-folder-tags");
    fs::create_dir_all(temp.0.join("data/entries")).unwrap();
    fs::create_dir_all(temp.0.join("data/agents")).unwrap();
    fs::write(
        temp.0.join("data/entries/e1.json"),
        r#"{"items":[{"source_id":"it1","basis":true}]}"#,
    )
    .unwrap();
    fs::write(temp.0.join("data/agents/a1.json"), r#"{"name":"Goethe"}"#).unwrap();
    let config = serde_json::json!({
        "collections": {
            "musenalm": {
                "path": "data",
                "recursive": true,
                "folders": {
                    "agents": { "tags": ["agent"] },
                    "entries": {
                        "tags": ["entry"],
                        "sub_records": [
                            { "field": "items", "id_field": "source_id", "tags": ["entry_item"] }
                        ]
                    }
                }
            }
        }
    });
    fs::write(temp.0.join("obj.json"), config.to_string()).unwrap();
    let args = Arguments::try_parse_from(["obj", "--no-cache", "--tui"]).unwrap();
    let cfg = WorkspaceConfig::resolve(&args, &temp.0).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let ws = rt
        .block_on(OpenedWorkspace::open_or_build(cfg, false, false, false))
        .unwrap();
    let mut app = App::from_opened(ws, rt.handle().clone(), false);
    super::super::handle_key(
        &mut app,
        KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
    );
    assert_eq!(app.overlay, Some(Overlay::Collections));
    assert_eq!(app.collection_picker, 0);
    let items = app.scope_picker_items();
    assert_eq!(items[0], ScopePickerItem::AllTags);
    assert_eq!(items.len(), 4);
    let text = buffer_to_plain_text(&render_buffer(&mut app, 80, 18));
    assert!(text.contains("Tags · Enter select"));
    assert!(!text.contains("All collections"));
    assert!(text.contains("#entry_item"));
    app.collection_picker = items
        .iter()
        .position(|i| matches!(i, ScopePickerItem::Tag { name, .. } if name == "entry_item"))
        .unwrap();
    super::super::handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    app.execute_query_blocking();
    assert_eq!(app.total, 1);
    assert_eq!(app.hits[0].id, "it1");
}
