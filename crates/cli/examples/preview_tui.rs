//! Headless visual preview driver rendering scripted TUI states to true-color SVGs.
//!
//! Usage:
//!   cargo run --release -p obj-cli --example preview_tui -- <out_dir> [config.json]
//!
//! Rasterize SVGs to PNGs for visual inspection:
//!   magick -density 144 <out_dir>/01_records_dark.svg <out_dir>/01_records_dark.png

use std::fs;
use std::path::{Path, PathBuf};

use clap::Parser;
use obj_cli::args::Arguments;
use obj_cli::config::WorkspaceConfig;
use obj_cli::runner::OpenedWorkspace;
use obj_cli::tui::app::{App, Focus, Overlay, Scope, View};
use obj_cli::tui::snapshot::{buffer_to_plain_text, buffer_to_svg, render_buffer};
use obj_core::ingestion::BuildState;

fn save_shot(app: &mut App, dir: &Path, name: &str, width: u16, height: u16) {
    let buf = render_buffer(app, width, height);
    let svg = buffer_to_svg(&buf, app.light_theme);
    let txt = buffer_to_plain_text(&buf);
    fs::write(dir.join(format!("{name}.svg")), svg).expect("write svg");
    fs::write(dir.join(format!("{name}.txt")), txt).expect("write txt");
    println!("wrote {name}.svg ({width}x{height})");
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut cli_args = std::env::args().skip(1);
    let out_dir = PathBuf::from(
        cli_args
            .next()
            .ok_or("usage: preview_tui <out_dir> [config.json]")?,
    );
    fs::create_dir_all(&out_dir)?;

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let cfg_path = cli_args
        .next()
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root.join("examples/musenalm/obj.json"));

    let args = Arguments::try_parse_from([
        "obj",
        "-c",
        cfg_path.to_str().unwrap(),
        "--no-cache",
        "--tui",
    ])?;
    let cfg = WorkspaceConfig::resolve(&args, &repo_root)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let ws = rt.block_on(OpenedWorkspace::open_or_build(cfg, false, false, false))?;

    let mut app = App::from_opened(ws, rt.handle().clone(), false);

    // 1. Dark mode: Search + Filter + SORT BY + side Preview pane + Perf HUD.
    app.scope = Scope::All;
    app.focus = Focus::Results;
    app.search.set_text("Goethe");
    app.filter
        .set_text(r#"edit_state = "Edited" SORT BY musenalm_id DESC"#);
    app.execute_query_blocking();
    if app.hits.len() > 2 {
        app.selected = 1;
    }
    save_shot(&mut app, &out_dir, "01_records_dark", 134, 34);

    // 2. Light mode: exact same rich view to verify daylight contrast.
    app.light_theme = true;
    save_shot(&mut app, &out_dir, "02_records_light", 134, 34);
    app.light_theme = false;

    // 3. Indexing provisional state (simulating live mid-build progress).
    app.provisional = true;
    if let Some(first) = app.slots.first_mut() {
        first.progress.state = BuildState::Building;
    }
    save_shot(&mut app, &out_dir, "03_indexing_provisional", 134, 34);
    app.provisional = false;
    if let Some(first) = app.slots.first_mut() {
        first.progress.state = BuildState::Complete;
    }

    // 4. Files catalogue view.
    app.view = View::Files;
    app.file_selected = 2;
    save_shot(&mut app, &out_dir, "04_files_view", 124, 32);

    // 5. Record Detail view (collapsible structured JSON tree with highlight).
    app.view = View::Records;
    app.open_selected_record_detail();
    app.detail.cursor = 3;
    save_shot(&mut app, &out_dir, "05_detail_view", 124, 32);

    // 6. Diagnostics & Indexes modal over Records view.
    app.view = View::Records;
    app.overlay = Some(Overlay::Diagnostics);
    save_shot(&mut app, &out_dir, "06_diagnostics_overlay", 124, 34);

    // 7. Collections switcher modal over Records view.
    app.collection_picker = 2;
    app.overlay = Some(Overlay::Collections);
    save_shot(&mut app, &out_dir, "07_collections_overlay", 124, 32);

    // 8. Narrow 80x24 terminal with syntax error feedback.
    app.overlay = None;
    app.focus = Focus::Filter;
    app.filter.set_text("musenalm_id >= ");
    app.execute_query_blocking();
    save_shot(&mut app, &out_dir, "08_narrow_error_80x24", 80, 24);

    Ok(())
}
