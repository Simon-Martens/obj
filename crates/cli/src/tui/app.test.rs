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
