//! Terminal lifecycle, input/mouse dispatch, and public entry point for `obj --tui`.

pub mod app;
mod autocomplete;
pub mod export;
pub mod input;
pub mod record;
pub mod snapshot;
pub mod theme;
pub mod view;

use std::io::{self, IsTerminal};
use std::time::{Duration, Instant};

use obj_core::FileDelivery;
use ratatui::crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
        KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
};

use crate::args::Arguments;
use crate::config::WorkspaceConfig;
use crate::tui::app::{App, Focus, Overlay, PaletteAction, Scope, View};

/// Run the interactive terminal UI until the user exits or interrupts.
pub fn run_tui(
    config: WorkspaceConfig,
    args: &Arguments,
    rt: &tokio::runtime::Runtime,
) -> Result<(), String> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(
            "--tui requires an interactive terminal (stdin and stdout must be a TTY)".into(),
        );
    }
    let delivery = if args.locator_only {
        FileDelivery::Locator
    } else {
        FileDelivery::Record
    };
    let initial_search = args
        .fts
        .clone()
        .or_else(|| args.regex.clone())
        .unwrap_or_default();
    let initial_filter = args.query.clone().unwrap_or_default();
    let light = theme::detect_light_terminal();

    let mut terminal = ratatui::try_init().map_err(|e| format!("terminal init failed: {e}"))?;
    let run_result = (|| -> Result<(), String> {
        execute!(io::stdout(), EnableMouseCapture)
            .map_err(|e| format!("mouse capture failed: {e}"))?;
        let mut app = App::start(
            config,
            rt.handle().clone(),
            initial_search,
            args.regex.is_some(),
            initial_filter,
            args.case_sensitive,
            delivery,
            light,
            args.refresh,
            args.rebuild,
        );
        app.selected_tags = args.tags.clone();
        app.selected_tags.sort();
        app.selected_tags.dedup();
        while !app.done {
            app.tick(Instant::now());
            terminal
                .draw(|frame| view::draw(frame, &mut app))
                .map_err(|e| format!("draw failed: {e}"))?;
            let poll_ms = if app.is_busy() { 30 } else { 150 };
            if !event::poll(Duration::from_millis(poll_ms))
                .map_err(|e| format!("event poll failed: {e}"))?
            {
                continue;
            }
            loop {
                match event::read().map_err(|e| format!("event read failed: {e}"))? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => {
                        handle_key(&mut app, key);
                    }
                    Event::Mouse(mouse) => handle_mouse(&mut app, mouse),
                    _ => {}
                }
                if app.done
                    || !event::poll(Duration::ZERO)
                        .map_err(|e| format!("event poll failed: {e}"))?
                {
                    break;
                }
            }
        }
        Ok(())
    })();

    let _ = execute!(io::stdout(), DisableMouseCapture);
    let _ = ratatui::try_restore();
    run_result
}

/// Dispatch one keyboard event to the active overlay, view, or global shortcut.
pub fn handle_key(app: &mut App, key: KeyEvent) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // Universal exit keys.
    if ctrl && matches!(key.code, KeyCode::Char('q') | KeyCode::Char('c')) {
        app.done = true;
        return;
    }

    if app.overlay == Some(Overlay::Export) {
        handle_export_overlay_key(app, key);
        return;
    }
    if key.code == KeyCode::Esc && app.overlay.is_none() && app.is_exporting() {
        app.cancel_active_export();
        app.set_toast("Export cancelled".into());
        return;
    }
    if let Some(overlay) = app.overlay {
        handle_overlay_key(app, overlay, key);
        return;
    }

    if app.view == View::Records && app.focus == Focus::Filter {
        if ctrl && matches!(key.code, KeyCode::Char(' ') | KeyCode::Null) {
            app.complete_filter(true);
            return;
        }
        if app.autocomplete.open() {
            match key.code {
                KeyCode::Up | KeyCode::Down => {
                    app.autocomplete.step(key.code == KeyCode::Down);
                    return;
                }
                KeyCode::Tab | KeyCode::Enter => {
                    app.autocomplete.accept(&mut app.filter);
                    app.schedule_query();
                    return;
                }
                KeyCode::Esc => {
                    app.autocomplete = Default::default();
                    return;
                }
                _ if ctrl || alt || key.code == KeyCode::BackTab => {
                    app.autocomplete = Default::default()
                }
                _ => {}
            }
        }
    }
    // Detail in-record find input captures keys when open.
    if app.view == View::Detail && app.detail_find_input.is_some() {
        handle_detail_find_key(app, key);
        return;
    }

    // Global shortcuts active across views.
    match key.code {
        KeyCode::F(1) => {
            app.overlay = Some(Overlay::Help);
            return;
        }
        KeyCode::F(5) => {
            app.trigger_refresh();
            return;
        }
        KeyCode::Char('r') if ctrl => {
            app.trigger_refresh();
            return;
        }
        KeyCode::Char('e') if ctrl => {
            let scope = if app.view == View::Detail {
                export::ExportScope::SelectedRecord
            } else {
                export::ExportScope::AllMatches
            };
            app.open_export_modal(scope);
            return;
        }
        KeyCode::Char('s') if ctrl => {
            app.trigger_save();
            return;
        }
        KeyCode::Char('k') if ctrl => {
            app.action_picker = 0;
            app.overlay = Some(Overlay::Actions);
            return;
        }
        KeyCode::Char('o') if ctrl => {
            let has_collections = app.scope_picker_items().iter().any(|item| {
                matches!(
                    item,
                    app::ScopePickerItem::AllCollections | app::ScopePickerItem::Collection(_)
                )
            });
            app.collection_picker = if has_collections {
                match app.scope {
                    Scope::All => 0,
                    Scope::Single(i) => i + 1,
                }
            } else {
                0
            };
            app.overlay = Some(Overlay::Collections);
            return;
        }
        KeyCode::Char('i') if ctrl => {
            app.toggle_files_view();
            return;
        }
        KeyCode::Char('p') if ctrl => {
            app.show_preview = !app.show_preview;
            return;
        }
        KeyCode::Char('f') if ctrl => {
            app.view = View::Records;
            app.focus = Focus::Filter;
            return;
        }
        KeyCode::Char('c') if alt => {
            app.toggle_case_sensitivity();
            return;
        }
        KeyCode::Char('d') if alt => {
            app.toggle_delivery();
            return;
        }
        KeyCode::Char('s') if alt => {
            app.sort_picker = 0;
            app.overlay = Some(Overlay::Sort);
            return;
        }
        KeyCode::Char('i') if alt => {
            app.diag_scroll = 0;
            app.overlay = Some(Overlay::Diagnostics);
            return;
        }
        KeyCode::Char('t') if alt => {
            app.light_theme = !app.light_theme;
            return;
        }
        KeyCode::Char('b') if alt => {
            app.trigger_rebuild();
            return;
        }
        KeyCode::Char('x') if alt => {
            app.trigger_compact();
            return;
        }
        _ => {}
    }

    match app.view {
        View::Records => handle_records_key(app, key),
        View::Files => handle_files_key(app, key),
        View::Detail => handle_detail_key(app, key),
    }
}

fn handle_records_key(app: &mut App, key: KeyEvent) {
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Tab => {
            app.focus = match app.focus {
                Focus::Search => Focus::Filter,
                Focus::Filter => Focus::Results,
                Focus::Results => Focus::Search,
            };
        }
        KeyCode::BackTab => {
            app.focus = match app.focus {
                Focus::Search => Focus::Results,
                Focus::Filter => Focus::Search,
                Focus::Results => Focus::Filter,
            };
        }
        KeyCode::Up => app.move_selection(-1),
        KeyCode::Down => app.move_selection(1),
        KeyCode::PageUp => app.move_selection(-(app.viewport_rows.max(1) as isize)),
        KeyCode::PageDown => app.move_selection(app.viewport_rows.max(1) as isize),
        KeyCode::Left if alt => {
            app.column_offset = app.column_offset.saturating_sub(1);
        }
        KeyCode::Right if alt => {
            let max_col = app.visible_columns().len().saturating_sub(1);
            app.column_offset = (app.column_offset + 1).min(max_col);
        }
        KeyCode::Enter => match app.focus {
            Focus::Search | Focus::Filter => {
                app.launch_query(false);
                app.focus = Focus::Results;
            }
            Focus::Results => app.open_selected_record_detail(),
        },
        KeyCode::Esc => match app.focus {
            Focus::Search if !app.search.is_empty() => {
                app.search.clear();
                app.launch_query(false);
            }
            Focus::Filter if !app.filter.is_empty() => {
                app.filter.clear();
                app.launch_query(false);
            }
            Focus::Search | Focus::Filter => app.focus = Focus::Results,
            Focus::Results => app.focus = Focus::Search,
        },
        KeyCode::Char('/') if app.focus == Focus::Results => {
            app.focus = Focus::Search;
        }
        KeyCode::Char('j') if app.focus == Focus::Results => app.move_selection(1),
        KeyCode::Char('k') if app.focus == Focus::Results => app.move_selection(-1),
        KeyCode::Char('g') if app.focus == Focus::Results => {
            app.selected = 0;
            app.scroll = 0;
        }
        KeyCode::Char('G') if app.focus == Focus::Results => {
            app.move_selection(app.hit_count() as isize);
        }
        KeyCode::Char('?') if app.focus == Focus::Results => {
            app.overlay = Some(Overlay::Help);
        }
        _ => match app.focus {
            Focus::Search => {
                if app.search.handle_key(key) == Some(true) {
                    app.schedule_query();
                }
            }
            Focus::Filter => {
                if let Some(changed) = app.filter.handle_key(key) {
                    if changed {
                        app.schedule_query();
                    }
                    app.complete_filter(false);
                }
            }
            Focus::Results => {}
        },
    }
}

fn handle_files_key(app: &mut App, key: KeyEvent) {
    if app.file_filter_active {
        match key.code {
            KeyCode::Esc => {
                if !app.file_filter.is_empty() {
                    app.file_filter.clear();
                } else {
                    app.file_filter_active = false;
                }
            }
            KeyCode::Enter => app.file_filter_active = false,
            KeyCode::Up => app.move_file_selection(-1),
            KeyCode::Down => app.move_file_selection(1),
            _ => {
                let _ = app.file_filter.handle_key(key);
            }
        }
        return;
    }
    match key.code {
        KeyCode::Esc => app.view = View::Records,
        KeyCode::Char('/') => app.file_filter_active = true,
        KeyCode::Char('f') => {
            app.files_failed_only = !app.files_failed_only;
            app.file_selected = 0;
            app.file_scroll = 0;
        }
        KeyCode::Up | KeyCode::Char('k') => app.move_file_selection(-1),
        KeyCode::Down | KeyCode::Char('j') => app.move_file_selection(1),
        KeyCode::PageUp => app.move_file_selection(-(app.viewport_rows.max(1) as isize)),
        KeyCode::PageDown => app.move_file_selection(app.viewport_rows.max(1) as isize),
        KeyCode::Enter => app.open_selected_file_detail(),
        _ => {}
    }
}

fn handle_detail_key(app: &mut App, key: KeyEvent) {
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    match key.code {
        KeyCode::Esc => {
            app.view = app.detail_return_view;
            app.detail_standalone_hit = None;
        }
        KeyCode::Char('e') => app.open_export_modal(export::ExportScope::SelectedRecord),
        KeyCode::Char('r') if app.current_raw_hit().is_none() => {
            app.detail.raw = !app.detail.raw;
            app.detail.raw_scroll = 0;
        }
        KeyCode::Char('/') => {
            app.detail_find_input = Some(input::Input::with_text(app.detail.find_text.clone()));
        }
        KeyCode::Up | KeyCode::Char('k') => {
            if app.detail.raw {
                app.detail.raw_scroll = app.detail.raw_scroll.saturating_sub(1);
            } else {
                app.detail.cursor = app.detail.cursor.saturating_sub(1);
            }
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if app.detail.raw {
                app.detail.raw_scroll += 1;
            } else {
                app.detail.cursor += 1;
            }
        }
        KeyCode::PageUp => {
            let step = app.viewport_rows.max(1);
            if app.detail.raw {
                app.detail.raw_scroll = app.detail.raw_scroll.saturating_sub(step);
            } else {
                app.detail.cursor = app.detail.cursor.saturating_sub(step);
            }
        }
        KeyCode::PageDown => {
            let step = app.viewport_rows.max(1);
            if app.detail.raw {
                app.detail.raw_scroll += step;
            } else {
                app.detail.cursor += step;
            }
        }
        KeyCode::Enter | KeyCode::Char(' ') => toggle_detail_cursor_branch(app),
        KeyCode::Left if alt => step_detail_hit(app, -1),
        KeyCode::Right if alt => step_detail_hit(app, 1),
        KeyCode::Char('[') => step_detail_hit(app, -1),
        KeyCode::Char(']') => step_detail_hit(app, 1),
        _ => {}
    }
}

fn toggle_detail_cursor_branch(app: &mut App) {
    app.ensure_current_hit_parsed();
    let branch = app.current_hit().and_then(|hit| {
        let val = app.hit_value(hit)?;
        let rows = app.detail.build_rows(
            val,
            hit.evidence.as_ref(),
            &app.detail.find_text,
            app.case_sensitive,
        );
        rows.get(app.detail.cursor)
            .and_then(|row| row.branch.clone())
    });
    if let Some((key, is_array, _)) = branch {
        app.detail.toggle_branch(&key, is_array);
    }
}

fn step_detail_hit(app: &mut App, delta: isize) {
    if app.detail_standalone_hit.is_some() || app.hit_count() == 0 {
        return;
    }
    app.move_selection(delta);
    app.open_selected_record_detail();
}

fn handle_detail_find_key(app: &mut App, key: KeyEvent) {
    match key.code {
        KeyCode::Esc => {
            app.detail_find_input = None;
        }
        KeyCode::Enter => {
            if let Some(input) = app.detail_find_input.take() {
                app.detail.find_text = input.text;
            }
        }
        _ => {
            if let Some(input) = &mut app.detail_find_input {
                let _ = input.handle_key(key);
                app.detail.find_text = input.text.clone();
            }
        }
    }
}

fn handle_export_overlay_key(app: &mut App, key: KeyEvent) {
    let Some(m) = app.export_modal.as_mut() else {
        return;
    };
    match key.code {
        KeyCode::Esc => {
            app.overlay = None;
            app.export_modal = None;
        }
        KeyCode::Enter => app.confirm_export(),
        KeyCode::Tab | KeyCode::Down => m.next_field(),
        KeyCode::BackTab | KeyCode::Up => m.prev_field(),
        _ if m.focus == export::ExportField::Path => {
            if m.path.handle_key(key) == Some(true) {
                m.path_edited = true;
            }
        }
        KeyCode::Right | KeyCode::Char(' ') => m.toggle_focused(true),
        KeyCode::Left => m.toggle_focused(false),
        _ => {}
    }
}

fn handle_overlay_key(app: &mut App, overlay: Overlay, key: KeyEvent) {
    match key.code {
        KeyCode::Esc => app.overlay = None,
        KeyCode::Up | KeyCode::Char('k') => match overlay {
            Overlay::Collections => {
                app.collection_picker = app.collection_picker.saturating_sub(1);
            }
            Overlay::Sort => {
                app.sort_picker = app.sort_picker.saturating_sub(1);
            }
            Overlay::Actions => {
                app.action_picker = app.action_picker.saturating_sub(1);
            }
            Overlay::Diagnostics => {
                app.diag_scroll = app.diag_scroll.saturating_sub(1);
            }
            Overlay::Export | Overlay::Help => {}
        },
        KeyCode::Down | KeyCode::Char('j') => match overlay {
            Overlay::Collections => {
                app.collection_picker = (app.collection_picker + 1)
                    .min(app.scope_picker_items().len().saturating_sub(1));
            }
            Overlay::Sort => {
                let max_idx = app.sort_choices().len().saturating_sub(1);
                app.sort_picker = (app.sort_picker + 1).min(max_idx);
            }
            Overlay::Actions => {
                app.action_picker = (app.action_picker + 1).min(PaletteAction::ALL.len() - 1);
            }
            Overlay::Diagnostics => {
                app.diag_scroll += 1;
            }
            Overlay::Export | Overlay::Help => {}
        },
        KeyCode::PageUp if overlay == Overlay::Diagnostics => {
            app.diag_scroll = app.diag_scroll.saturating_sub(8);
        }
        KeyCode::PageDown if overlay == Overlay::Diagnostics => {
            app.diag_scroll += 8;
        }
        KeyCode::Char(' ') if overlay == Overlay::Collections => app.select_scope_picker_item(true),
        KeyCode::Char(' ') if overlay == Overlay::Sort => {
            app.sort_descending = !app.sort_descending;
        }
        KeyCode::Enter => match overlay {
            Overlay::Collections => app.select_scope_picker_item(false),
            Overlay::Sort => {
                let choice = app.sort_choices().get(app.sort_picker).cloned();
                app.overlay = None;
                if let Some(c) = choice {
                    app.apply_sort_choice(c.path.as_deref(), app.sort_descending);
                }
            }
            Overlay::Actions => {
                if let Some(&action) = PaletteAction::ALL.get(app.action_picker) {
                    app.execute_palette_action(action);
                }
            }
            Overlay::Export | Overlay::Diagnostics | Overlay::Help => app.overlay = None,
        },
        _ => {}
    }
}

fn handle_mouse(app: &mut App, mouse: MouseEvent) {
    if app.overlay.is_some() {
        return;
    }
    match mouse.kind {
        MouseEventKind::ScrollUp => match app.view {
            View::Records => app.move_selection(-3),
            View::Files => app.move_file_selection(-3),
            View::Detail => {
                if app.detail.raw {
                    app.detail.raw_scroll = app.detail.raw_scroll.saturating_sub(3);
                } else {
                    app.detail.cursor = app.detail.cursor.saturating_sub(3);
                }
            }
        },
        MouseEventKind::ScrollDown => match app.view {
            View::Records => app.move_selection(3),
            View::Files => app.move_file_selection(3),
            View::Detail => {
                if app.detail.raw {
                    app.detail.raw_scroll += 3;
                } else {
                    app.detail.cursor += 3;
                }
            }
        },
        MouseEventKind::Down(MouseButton::Left)
            if app.view == View::Records
                && mouse.row > app.results_area.y
                && mouse.row < app.results_area.bottom()
                && mouse.column >= app.results_area.x
                && mouse.column < app.results_area.right() =>
        {
            let row = (mouse.row - app.results_area.y - 1) as usize;
            if let Some(idx) = app.index_at_row(app.scroll + row) {
                app.focus = Focus::Results;
                app.autocomplete = Default::default();
                app.selected = idx;
            }
        }
        _ => {}
    }
}
