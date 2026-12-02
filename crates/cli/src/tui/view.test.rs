use std::path::PathBuf;

use clap::Parser;

use crate::args::Arguments;
use crate::config::WorkspaceConfig;
use crate::runner::OpenedWorkspace;
use crate::tui::app::{App, Overlay, View};
use crate::tui::snapshot::{buffer_to_plain_text, buffer_to_svg, render_buffer};

#[test]
fn headless_views_and_svg_snapshots_render_cleanly_at_wide_and_narrow_sizes() {
    let (_rt, mut app) = fixture();
    app.search.set_text("goethe");
    app.filter
        .set_text("birthYear >= 1700 SORT BY birthYear DESC");
    app.execute_query_blocking();

    let buf_wide = render_buffer(&mut app, 130, 36);
    let plain = buffer_to_plain_text(&buf_wide);
    assert!(plain.contains("◆ obj"));
    assert!(plain.contains("matches"));
    let svg = buffer_to_svg(&buf_wide, false);
    assert!(svg.starts_with("<svg"));
    assert!(svg.contains("◆ obj"));

    app.view = View::Files;
    let buf_files = render_buffer(&mut app, 100, 28);
    assert!(buffer_to_plain_text(&buf_files).contains("File Catalogue"));

    app.view = View::Records;
    app.open_selected_record_detail();
    let buf_detail = render_buffer(&mut app, 100, 28);
    assert!(buffer_to_plain_text(&buf_detail).contains("Structured"));

    app.view = View::Records;
    app.overlay = Some(Overlay::Diagnostics);
    let buf_diag = render_buffer(&mut app, 100, 30);
    assert!(buffer_to_plain_text(&buf_diag).contains("Configured Indexes"));

    // Narrow 80x24 check
    app.overlay = None;
    let buf_narrow = render_buffer(&mut app, 80, 24);
    assert!(buffer_to_plain_text(&buf_narrow).contains("◆ obj"));
}

fn fixture() -> (tokio::runtime::Runtime, App) {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let cfg_path = repo_root.join("examples/project/obj.json");
    let args = Arguments::try_parse_from([
        "obj",
        "-c",
        cfg_path.to_str().unwrap(),
        "--no-cache",
        "--tui",
    ])
    .unwrap();
    let cfg = WorkspaceConfig::resolve(&args, &repo_root).unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let ws = rt
        .block_on(OpenedWorkspace::open_or_build(cfg, false, false, false))
        .unwrap();

    let app = App::from_opened(ws, rt.handle().clone(), false);
    (rt, app)
}

#[test]
fn tui_export_overlay_renders_cleanly() {
    let (_rt, mut app) = fixture();
    app.open_export_modal(crate::tui::export::ExportScope::AllMatches);
    for (width, height) in [(100, 30), (64, 20)] {
        let text = buffer_to_plain_text(&render_buffer(&mut app, width, height));
        for label in ["Export JSON", "Path:", "Scope:", "Format:", "Payload:"] {
            assert!(text.contains(label), "{text}");
        }
    }
}
