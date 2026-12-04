//! Ratatui rendering for all TUI screens, perf HUD, preview pane, and modal overlays.

use obj_core::FileDelivery;
use obj_core::diagnostics::SortRoute;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{
        Block, BorderType, Borders, Clear, Padding, Paragraph, Scrollbar, ScrollbarOrientation,
        ScrollbarState, Wrap,
    },
};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::output::{format_access_route, format_ms, format_sort_route};
use crate::tui::app::{
    App, FileRowStatus, Focus, Overlay, PaletteAction, RouteSeverity, Scope, View,
    format_index_target,
};
use crate::tui::input::Input;
use crate::tui::record::{ValueKind, column_cell, format_bytes, hit_snippet};
use crate::tui::theme::Theme;

/// Render the entire active TUI frame.
pub fn draw(frame: &mut Frame<'_>, app: &mut App) {
    let theme = Theme::for_mode(app.light_theme);
    let area = frame.area();
    frame.render_widget(
        Block::new().style(Style::new().bg(theme.bg).fg(theme.text)),
        area,
    );

    if area.height < 6 || area.width < 32 {
        frame.render_widget(
            Paragraph::new("Terminal too small (min 32×6)")
                .style(Style::new().fg(theme.dim).bg(theme.bg)),
            area,
        );
        return;
    }

    let [header, main, footer] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Fill(1),
        Constraint::Length(1),
    ])
    .areas(area);

    draw_header(frame, app, &theme, header);

    if app.opening_cache {
        draw_opening_splash(frame, app, &theme, main);
    } else {
        match app.view {
            View::Records => draw_records_view(frame, app, &theme, main),
            View::Files => draw_files_view(frame, app, &theme, main),
            View::Detail => draw_detail_view(frame, app, &theme, main),
        }
    }

    draw_footer(frame, app, &theme, footer);

    if let Some(overlay) = app.overlay {
        draw_overlay(frame, app, &theme, area, overlay);
    }
}

fn draw_header(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect) {
    frame.render_widget(Block::new().style(Style::new().bg(theme.surface)), area);
    let compact = area.width < 96;
    let (dot, label, color) = header_status(app, theme, compact);
    let right_text = format!("{dot}{label} ");
    let right_w = if area.width >= 52 {
        (right_text.width() as u16).min(area.width / 2 + 8)
    } else {
        0
    };
    let [left_area, right_area] =
        Layout::horizontal([Constraint::Fill(1), Constraint::Length(right_w)]).areas(area);

    let multi = app.slots.len() > 1 || app.has_any_tags();
    let mut left_spans = vec![
        Span::styled(
            " ◆ obj ",
            Style::new()
                .fg(theme.accent)
                .bg(theme.accent_bg)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled("  ", Style::new().bg(theme.surface)),
        Span::styled(
            app.scope_label(),
            Style::new()
                .fg(theme.text)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD),
        ),
    ];
    if multi {
        left_spans.push(Span::styled(
            " ▾",
            Style::new().fg(theme.dim).bg(theme.surface),
        ));
    }
    if !compact {
        left_spans.push(Span::styled(
            "  Ctrl+O",
            Style::new().fg(theme.faint).bg(theme.surface),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(left_spans)), left_area);

    if right_w > 0 {
        let right = Line::from(vec![
            Span::styled(dot, Style::new().fg(color).bg(theme.surface)),
            Span::styled(
                format!("{label} "),
                Style::new()
                    .fg(color)
                    .bg(theme.surface)
                    .add_modifier(Modifier::BOLD),
            ),
        ]);
        frame.render_widget(Paragraph::new(right).right_aligned(), right_area);
    }
}

fn header_status(app: &App, theme: &Theme, compact: bool) -> (&'static str, String, Color) {
    if app.opening_cache {
        let ms = app.started_at.elapsed().as_millis();
        return ("◐ ", format!("Opening cache… {ms} ms"), theme.amber);
    }
    if let Some(op) = &app.bg_op {
        return ("⟳ ", op.clone(), theme.accent);
    }
    let (files, records, segments, failed) = app.total_progress();
    if app.is_indexing() {
        let ms = app.started_at.elapsed().as_millis();
        let text = if compact {
            format!("Indexing {} rec", fmt_count(records))
        } else {
            format!(
                "Indexing {} files · {} rec · {} ms",
                fmt_count(files),
                fmt_count(records),
                ms
            )
        };
        return ("◐ ", text, theme.amber);
    }
    let color = if failed > 0 { theme.amber } else { theme.green };
    if compact {
        return ("● ", format!("{} rec", fmt_count(records)), color);
    }
    let fail_suffix = if failed > 0 {
        format!(" · {} failed", fmt_count(failed))
    } else {
        String::new()
    };
    let startup = app
        .startup_ns
        .map_or_else(String::new, |ns| format!(" · {} ms", format_ms(ns)));
    (
        "● ",
        format!(
            "Ready · {} rec · {} segs{startup}{fail_suffix}",
            fmt_count(records),
            fmt_count(segments),
        ),
        color,
    )
}

fn draw_opening_splash(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect) {
    let elapsed = format_ms(app.started_at.elapsed().as_nanos());
    let cache = app
        .config
        .cache_dir
        .as_ref()
        .map_or_else(|| "cache".into(), |p| p.display().to_string());
    let text = vec![
        Line::from(""),
        Line::from(Span::styled(
            format!("  ◐ Opening persisted index… {elapsed} ms"),
            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            format!("    {cache}"),
            Style::new().fg(theme.dim),
        )),
    ];
    frame.render_widget(Paragraph::new(text).style(Style::new().bg(theme.bg)), area);
}

fn draw_records_view(frame: &mut Frame<'_>, app: &mut App, theme: &Theme, area: Rect) {
    let [search_row, filter_row, hud_row, divider_row, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);

    draw_search_bar(frame, app, theme, search_row);
    draw_filter_bar(frame, app, theme, filter_row);
    draw_perf_hud(frame, app, theme, hud_row);
    draw_hairline(frame, theme, divider_row);

    let show_preview = app.show_preview && body.width >= 112 && app.hit_count() > 0;
    if show_preview {
        let preview_w = (body.width * 2 / 5).clamp(40, 56);
        let [table_area, preview_area] =
            Layout::horizontal([Constraint::Fill(1), Constraint::Length(preview_w)]).areas(body);
        draw_results_table(frame, app, theme, table_area);
        draw_preview_pane(frame, app, theme, preview_area);
    } else {
        draw_results_table(frame, app, theme, body);
    }
    if app.focus == Focus::Filter && app.overlay.is_none() && app.autocomplete.open() {
        let popup = &app.autocomplete;
        let x_offset = if area.width >= 36 { 10u16 } else { 2u16 };
        let width = area.width.saturating_sub(x_offset + 1).min(60);
        let height = (area.bottom() - filter_row.bottom())
            .min(8)
            .min(popup.items.len() as u16);
        let first = (popup.selected + 1).saturating_sub(height as usize);
        for (i, item) in popup
            .items
            .iter()
            .enumerate()
            .skip(first)
            .take(height as usize)
        {
            let selected = i == popup.selected;
            let row = Rect::new(
                area.x + x_offset,
                filter_row.bottom() + (i - first) as u16,
                width,
                1,
            );
            let bg = if selected {
                theme.selected_bg
            } else {
                theme.surface
            };
            let label_style = Style::new()
                .fg(theme.text)
                .bg(bg)
                .add_modifier(if selected {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                });
            let hint_color = if item.hint.starts_with("[idx") {
                theme.green
            } else {
                theme.dim
            };
            let hint_w = (item.hint.width() as u16 + 2).min(width.saturating_sub(4));
            frame.render_widget(Clear, row);
            let [label, hint] =
                Layout::horizontal([Constraint::Fill(1), Constraint::Length(hint_w)]).areas(row);
            let label_line = Line::from(vec![
                Span::styled(
                    if selected { "▌ " } else { "  " },
                    Style::new().fg(theme.accent).bg(bg),
                ),
                Span::styled(item.display.as_str(), label_style),
            ]);
            frame.render_widget(Paragraph::new(label_line).style(Style::new().bg(bg)), label);
            frame.render_widget(
                Paragraph::new(format!("{} ", item.hint))
                    .style(Style::new().fg(hint_color).bg(bg))
                    .right_aligned(),
                hint,
            );
        }
    }
}

fn draw_search_bar(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect) {
    let focused = app.overlay.is_none() && app.focus == Focus::Search;
    let case_badge = if app.case_sensitive {
        " Aa: Sens "
    } else {
        " Aa: Insens "
    };
    let delivery_badge = match app.delivery {
        FileDelivery::Record => " Record ",
        FileDelivery::Bytes => " Bytes ",
        FileDelivery::Locator => " Locator ",
        FileDelivery::BytesAndRecord => " Bytes+Rec ",
    };
    let badges_width = (case_badge.width() + delivery_badge.width() + 3) as u16;
    let show_badges = area.width > badges_width + 24;
    let input_width = if show_badges {
        area.width.saturating_sub(badges_width)
    } else {
        area.width
    };

    render_input_line(
        frame,
        if app.regex_search { "Regex" } else { "Search" },
        &app.search,
        if app.regex_search {
            "whole-record regex…"
        } else {
            "whole-record FTS…"
        },
        focused,
        theme,
        Rect {
            width: input_width,
            ..area
        },
    );

    if show_badges {
        let badge_area = Rect {
            x: area.x + input_width,
            y: area.y,
            width: badges_width,
            height: 1,
        };
        let case_color = if app.case_sensitive {
            theme.accent
        } else {
            theme.dim
        };
        let deliv_color = match app.delivery {
            FileDelivery::Record => theme.green,
            FileDelivery::Bytes | FileDelivery::BytesAndRecord => theme.dim,
            FileDelivery::Locator => theme.amber,
        };
        let line = Line::from(vec![
            Span::styled(case_badge, Style::new().fg(case_color).bg(theme.badge_bg)),
            Span::raw(" "),
            Span::styled(
                delivery_badge,
                Style::new().fg(deliv_color).bg(theme.badge_bg),
            ),
            Span::raw(" "),
        ]);
        frame.render_widget(Paragraph::new(line).right_aligned(), badge_area);
    }
}

fn draw_filter_bar(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect) {
    let focused = app.overlay.is_none() && app.focus == Focus::Filter;
    let sort_badge = app.active_sort_label().map(|s| format!(" {s} "));
    let badge_w = sort_badge.as_ref().map_or(0, |b| b.width() as u16 + 2);
    let show_badge = badge_w > 0 && area.width > badge_w + 26;
    let input_w = if show_badge {
        area.width.saturating_sub(badge_w)
    } else {
        area.width
    };
    render_input_line(
        frame,
        "Filter",
        &app.filter,
        "e.g. year >= 1800 SORT BY year DESC",
        focused,
        theme,
        Rect {
            width: input_w,
            ..area
        },
    );
    if show_badge && let Some(badge) = sort_badge {
        let badge_area = Rect {
            x: area.x + input_w,
            y: area.y,
            width: badge_w,
            height: 1,
        };
        let line = Line::from(vec![
            Span::styled(
                badge,
                Style::new()
                    .fg(theme.accent)
                    .bg(theme.accent_bg)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
        ]);
        frame.render_widget(Paragraph::new(line).right_aligned(), badge_area);
    }
}

fn render_input_line(
    frame: &mut Frame<'_>,
    label: &str,
    input: &Input,
    placeholder: &str,
    focused: bool,
    theme: &Theme,
    area: Rect,
) {
    let prefix_w = 11u16; // "▌ Search ❯ "
    let bar = if focused { "▌ " } else { "  " };
    let prompt = if focused { "❯ " } else { "› " };
    let label_style = if focused {
        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD)
    } else {
        Style::new().fg(theme.dim)
    };
    let text_avail = area.width.saturating_sub(prefix_w) as usize;
    let (visible_text, cursor_col) = horizontal_slice_input(input, text_avail);
    let mut spans = vec![
        Span::styled(bar, Style::new().fg(theme.accent)),
        Span::styled(format!("{label:<6} "), label_style),
        Span::styled(prompt, label_style),
    ];
    if input.is_empty() && !focused {
        spans.push(Span::styled(
            clip_width(placeholder, text_avail),
            Style::new().fg(theme.faint),
        ));
    } else {
        spans.push(Span::styled(visible_text, Style::new().fg(theme.text)));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
    if focused {
        let cx =
            area.x + prefix_w + (cursor_col as u16).min(area.width.saturating_sub(prefix_w + 1));
        frame.set_cursor_position(Position::new(cx, area.y));
    }
}

fn draw_perf_hud(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect) {
    if let Some(err) = &app.query_error {
        let line = Line::from(vec![
            Span::styled(
                "  ⚠ ",
                Style::new().fg(theme.red).add_modifier(Modifier::BOLD),
            ),
            Span::styled(err.as_str(), Style::new().fg(theme.red)),
        ]);
        frame.render_widget(Paragraph::new(line), area);
        return;
    }
    let mut spans = vec![Span::raw("  ")];
    if app.provisional {
        spans.push(Span::styled(
            " provisional ",
            Style::new()
                .fg(theme.bg)
                .bg(theme.amber)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::raw(" "));
    }
    if app.searching {
        spans.push(Span::styled(
            "Searching… ",
            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::styled(
        fmt_count(app.total as usize),
        Style::new().fg(theme.text).add_modifier(Modifier::BOLD),
    ));
    spans.push(Span::styled(
        format!(" matches · {} loaded", fmt_count(app.hits.len())),
        Style::new().fg(theme.dim),
    ));

    if app.raw_total > 0 {
        spans.push(Span::styled(
            format!(" · {} raw", app.raw_total),
            Style::new().fg(theme.amber),
        ));
    }
    if let Some(tel) = &app.telemetry {
        spans.push(Span::styled("  ·  ", Style::new().fg(theme.faint)));
        spans.push(Span::styled(
            format!("{} ms", format_ms(tel.elapsed_ns)),
            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
        ));
        if let Some(first) = tel.first_hit_ns {
            spans.push(Span::styled(
                format!(" (1st {} ms)", format_ms(first)),
                Style::new().fg(theme.dim),
            ));
        }
        let route_color = match (tel.worst_access(), tel.sort_route()) {
            (RouteSeverity::Scan, _) | (_, SortRoute::Computed) => theme.red,
            (RouteSeverity::Candidates, _) => theme.amber,
            _ => theme.green,
        };
        spans.push(Span::raw("  "));
        spans.push(Span::styled(
            format!(" {} ", tel.route_badge()),
            Style::new()
                .fg(route_color)
                .bg(theme.badge_bg)
                .add_modifier(Modifier::BOLD),
        ));
        let total_io = tel.io.scan_files_opened + tel.io.delivery_files_opened;
        let scan_style = if tel.io.candidates_scanned > 0 {
            Style::new().fg(theme.amber)
        } else {
            Style::new().fg(theme.dim)
        };
        spans.push(Span::styled("  scan ", Style::new().fg(theme.faint)));
        spans.push(Span::styled(
            fmt_count(tel.io.candidates_scanned as usize),
            scan_style,
        ));
        spans.push(Span::styled(" · io ", Style::new().fg(theme.faint)));
        spans.push(Span::styled(
            fmt_count(total_io as usize),
            Style::new().fg(theme.dim),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_results_table(frame: &mut Frame<'_>, app: &mut App, theme: &Theme, area: Rect) {
    app.results_area = area;
    app.viewport_rows = area.height.saturating_sub(1).max(1) as usize;
    if area.height == 0 || area.width < 12 {
        return;
    }

    let columns = result_columns(app, area);
    draw_result_header(frame, theme, area, &columns);
    if app.hit_count() == 0 {
        let msg = if app.is_indexing() {
            "  Indexing in progress — matches will appear live…"
        } else if app.searching {
            "  Searching…"
        } else if app.query_error.is_some() {
            "  Fix the filter syntax above and press Enter."
        } else {
            "  No matches. Clear Search/Filter or switch collection (Ctrl+O)."
        };
        frame.render_widget(
            Paragraph::new(msg).style(Style::new().fg(theme.dim)),
            Rect {
                y: area.y + 1,
                height: 1,
                ..area
            },
        );
        return;
    }

    let end = (app.scroll + app.viewport_rows)
        .min(app.hit_count() + usize::from(!app.raw_hits.is_empty()));
    app.ensure_hits_parsed(app.scroll..end);
    for (row_offset, row) in (app.scroll..end).enumerate() {
        let widget = match app.index_at_row(row) {
            Some(idx) if idx < app.hits.len() => result_row(app, theme, &columns, idx),
            Some(idx) => {
                let hit = &app.raw_hits[idx - app.hits.len()];
                let bg = if idx == app.selected {
                    theme.selected_bg
                } else {
                    theme.bg
                };
                Paragraph::new(format!(
                    "  [RAW] {}  {}",
                    hit.path.display(),
                    hit.error.as_deref().unwrap_or("Malformed record")
                ))
                .style(Style::new().fg(theme.amber).bg(bg))
            }
            None => Paragraph::new(format!("── Raw fallback matches ({}) ──", app.raw_total))
                .style(Style::new().fg(theme.amber)),
        };
        frame.render_widget(
            widget,
            Rect {
                x: area.x,
                y: area.y + 1 + row_offset as u16,
                width: area.width.saturating_sub(1),
                height: 1,
            },
        );
    }

    draw_results_scrollbar(frame, app, theme, area);
}

/// Visible result columns and their widths for this frame.
struct ResultColumns {
    show_col: bool,
    col_w: usize,
    id_w: usize,
    field_w: usize,
    summary_w: usize,
    fields: Vec<String>,
}

fn result_columns(app: &App, area: Rect) -> ResultColumns {
    let show_col = matches!(app.scope, Scope::All) && app.slots.len() > 1;
    let compact = area.width < 92;
    let col_w = if show_col {
        if compact { 10usize } else { 13 }
    } else {
        0
    };
    let id_w = if compact { 14usize } else { 20 };
    let field_w = if area.width >= 120 { 18usize } else { 14 };
    let scroll_w = 1usize;
    let fixed = 4 + (if show_col { col_w + 2 } else { 0 }) + id_w + 2 + scroll_w;
    let min_summary = if compact { 18usize } else { 26 };
    let extra_space = (area.width as usize).saturating_sub(fixed + min_summary + 2);
    let all_cols = app.visible_columns();
    let max_fields = (extra_space / (field_w + 2)).min(3);
    let fields: Vec<String> = all_cols
        .into_iter()
        .skip(app.column_offset)
        .take(max_fields)
        .collect();
    let used_by_fields = fields.len() * (field_w + 2);
    let summary_w = (area.width as usize).saturating_sub(fixed + used_by_fields);

    ResultColumns {
        col_w,
        id_w,
        field_w,
        summary_w,
        show_col,
        fields,
    }
}

fn draw_result_header(frame: &mut Frame<'_>, theme: &Theme, area: Rect, columns: &ResultColumns) {
    let mut header_spans = vec![Span::styled("    ", Style::new().fg(theme.faint))];
    if columns.show_col {
        header_spans.push(Span::styled(
            pad_clip("COLLECTION", columns.col_w),
            Style::new().fg(theme.faint).add_modifier(Modifier::BOLD),
        ));
        header_spans.push(Span::raw("  "));
    }
    header_spans.push(Span::styled(
        pad_clip("ID", columns.id_w),
        Style::new().fg(theme.faint).add_modifier(Modifier::BOLD),
    ));
    header_spans.push(Span::raw("  "));
    header_spans.push(Span::styled(
        pad_clip("MATCH / SUMMARY", columns.summary_w),
        Style::new().fg(theme.faint).add_modifier(Modifier::BOLD),
    ));
    for f in &columns.fields {
        header_spans.push(Span::raw("  "));
        header_spans.push(Span::styled(
            pad_clip(&f.to_uppercase(), columns.field_w),
            Style::new().fg(theme.faint).add_modifier(Modifier::BOLD),
        ));
    }
    frame.render_widget(
        Paragraph::new(Line::from(header_spans)),
        Rect { height: 1, ..area },
    );
}

fn result_row(app: &App, theme: &Theme, columns: &ResultColumns, idx: usize) -> Paragraph<'static> {
    let hit = &app.hits[idx];
    let parsed = app.hit_value(hit);
    let selected = idx == app.selected;
    let row_bg = if selected {
        theme.selected_bg
    } else {
        theme.bg
    };
    let (snippet, ranges) = hit_snippet(hit, parsed, columns.summary_w);
    let mut spans = vec![
        Span::styled(
            if selected { "▌ " } else { "  " },
            Style::new().fg(theme.accent).bg(row_bg),
        ),
        Span::styled("● ", Style::new().fg(theme.green).bg(row_bg)),
    ];
    if columns.show_col {
        spans.push(Span::styled(
            pad_clip(&hit.collection, columns.col_w),
            Style::new().fg(theme.violet).bg(row_bg),
        ));
        spans.push(Span::styled("  ", Style::new().bg(row_bg)));
    }
    spans.push(Span::styled(
        pad_clip(&hit.id, columns.id_w),
        Style::new()
            .fg(if selected { theme.text } else { theme.dim })
            .bg(row_bg)
            .add_modifier(if selected {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
    ));
    spans.push(Span::styled("  ", Style::new().bg(row_bg)));
    spans.extend(highlighted_cell_spans(
        &snippet,
        &ranges,
        columns.summary_w,
        theme,
        row_bg,
    ));
    for f in &columns.fields {
        let cell = column_cell(parsed, f);
        let fg = if cell.starts_with('[') || cell.starts_with('{') {
            theme.dim
        } else {
            theme.text
        };
        spans.push(Span::styled("  ", Style::new().bg(row_bg)));
        spans.push(Span::styled(
            pad_clip(&cell, columns.field_w),
            Style::new().fg(fg).bg(row_bg),
        ));
    }

    Paragraph::new(Line::from(spans)).style(Style::new().bg(row_bg))
}

fn draw_results_scrollbar(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect) {
    if app.hit_count() > app.viewport_rows {
        let mut sb_state = ScrollbarState::new(app.hit_count()).position(app.selected);
        frame.render_stateful_widget(
            Scrollbar::new(ScrollbarOrientation::VerticalRight)
                .thumb_symbol("┃")
                .track_symbol(Some("│"))
                .begin_symbol(None)
                .end_symbol(None)
                .thumb_style(Style::new().fg(theme.accent))
                .track_style(Style::new().fg(theme.border)),
            Rect {
                y: area.y,
                height: area.height,
                ..area
            },
            &mut sb_state,
        );
    } else {
        draw_vertical_divider(
            frame,
            theme,
            Rect {
                x: area.right().saturating_sub(1),
                y: area.y,
                width: 1,
                height: area.height,
            },
        );
    }
}

fn draw_preview_pane(frame: &mut Frame<'_>, app: &mut App, theme: &Theme, area: Rect) {
    if let Some(raw) = app.current_raw_hit() {
        draw_fallback_detail(frame, theme, area, raw, 0);
        return;
    }
    app.ensure_current_hit_parsed();
    let Some(hit) = app.hits.get(app.selected) else {
        return;
    };
    let [title_row, meta_row, sep_row, content_area] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);

    let mut title = Line::from(vec![
        Span::styled(" ", Style::new()),
        Span::styled(
            &hit.collection,
            Style::new().fg(theme.violet).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" / ", Style::new().fg(theme.faint)),
        Span::styled(
            &hit.id,
            Style::new().fg(theme.text).add_modifier(Modifier::BOLD),
        ),
    ]);
    if !hit.tags.is_empty() {
        let formatted: Vec<_> = hit
            .tags
            .iter()
            .map(|tag| super::autocomplete::format_tag_token(tag))
            .collect();
        title.spans.push(Span::styled(
            format!(" · {}", formatted.join(" ")),
            Style::new().fg(theme.green),
        ));
    }
    frame.render_widget(Paragraph::new(title), title_row);

    let meta = format!(
        " {} · {}",
        format_bytes(hit.version.len),
        clip_width(
            &hit.path.display().to_string(),
            area.width.saturating_sub(14) as usize
        )
    );
    frame.render_widget(
        Paragraph::new(meta).style(Style::new().fg(theme.faint)),
        meta_row,
    );
    draw_hairline(frame, theme, sep_row);

    if let Some(parsed) = app.hit_value(hit) {
        draw_preview_rows(frame, app, theme, content_area, parsed);
    } else {
        let msg = vec![
            Line::from(""),
            Line::from(Span::styled(
                " Locator-only mode active (Alt+D for Record)",
                Style::new().fg(theme.amber),
            )),
            Line::from(Span::styled(
                " Press Enter to read full record in Detail",
                Style::new().fg(theme.dim),
            )),
        ];
        frame.render_widget(Paragraph::new(msg), content_area);
    }
}

fn draw_preview_rows(
    frame: &mut Frame<'_>,
    app: &App,
    theme: &Theme,
    content_area: Rect,
    parsed: &obj_core::Value,
) {
    let inner = Rect {
        x: content_area.x.saturating_add(1),
        width: content_area.width.saturating_sub(2),
        ..content_area
    };
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let all_rows = app.detail.build_rows(
        parsed,
        app.hits.get(app.selected).and_then(|h| h.evidence.as_ref()),
        "",
        app.case_sensitive,
    );
    let mut empty_hidden = 0usize;
    let populated: Vec<_> = all_rows
        .into_iter()
        .filter(|r| {
            let is_empty = !r.matched && r.kind == ValueKind::String && r.value.is_empty();
            if is_empty {
                empty_hidden += 1;
            }
            !is_empty
        })
        .collect();
    let max_lines = inner.height as usize;
    let mut lines = Vec::with_capacity(populated.len().min(max_lines) + 1);
    for r in populated.into_iter().take(max_lines) {
        let indent = "  ".repeat(r.depth.min(4));
        let prefix = format!("{indent}{}: ", r.label);
        let key_color = if r.matched {
            theme.accent
        } else {
            theme.key_fg
        };
        let mut spans = vec![Span::styled(prefix, Style::new().fg(key_color))];
        if r.matched {
            spans.extend(highlighted_value_spans(
                &r.value,
                &r.highlight_spans,
                value_color(r.kind, theme),
                theme,
                theme.bg,
            ));
        } else {
            spans.push(Span::styled(
                r.value,
                Style::new().fg(value_color(r.kind, theme)),
            ));
        }
        lines.push(Line::from(spans));
    }
    if empty_hidden > 0 {
        lines.push(Line::from(Span::styled(
            format!("+ {empty_hidden} empty fields · Enter for full Detail"),
            Style::new().fg(theme.faint),
        )));
    }
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

fn draw_files_view(frame: &mut Frame<'_>, app: &mut App, theme: &Theme, area: Rect) {
    let [bar_row, filter_row, divider_row, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);

    let (total_files, _, _, total_failed) = app.total_progress();
    let mode_badge = if app.files_failed_only {
        format!(" Failed only ({}) ", fmt_count(total_failed))
    } else {
        format!(" All files ({}) ", fmt_count(total_files))
    };
    let bar = Line::from(vec![
        Span::styled(
            "  File Catalogue  ",
            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            mode_badge,
            Style::new()
                .fg(if app.files_failed_only {
                    theme.red
                } else {
                    theme.text
                })
                .bg(theme.badge_bg),
        ),
        Span::styled(
            "   f toggle failed · / filter path · Enter inspect · Ctrl+I back to search",
            Style::new().fg(theme.faint),
        ),
    ]);
    frame.render_widget(Paragraph::new(bar), bar_row);

    render_input_line(
        frame,
        "Files",
        &app.file_filter,
        "press / to filter paths…",
        app.overlay.is_none() && app.file_filter_active,
        theme,
        filter_row,
    );
    draw_hairline(frame, theme, divider_row);

    app.results_area = body;
    app.viewport_rows = body.height.saturating_sub(1).max(1) as usize;
    let show_col = matches!(app.scope, Scope::All) && app.slots.len() > 1;
    let status_w = 10usize;
    let col_w = if show_col { 13usize } else { 0 };
    let size_w = 11usize;
    let fixed = 4 + status_w + 2 + (if show_col { col_w + 2 } else { 0 }) + size_w + 4;
    let path_w = (body.width as usize).saturating_sub(fixed).max(16);

    let mut hdr = vec![
        Span::raw("    "),
        Span::styled(
            pad_clip("STATUS", status_w),
            Style::new().fg(theme.faint).add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
    ];
    if show_col {
        hdr.push(Span::styled(
            pad_clip("COLLECTION", col_w),
            Style::new().fg(theme.faint).add_modifier(Modifier::BOLD),
        ));
        hdr.push(Span::raw("  "));
    }
    hdr.push(Span::styled(
        pad_clip("RELATIVE PATH", path_w),
        Style::new().fg(theme.faint).add_modifier(Modifier::BOLD),
    ));
    hdr.push(Span::raw("  "));
    hdr.push(Span::styled(
        pad_clip("SIZE", size_w),
        Style::new().fg(theme.faint).add_modifier(Modifier::BOLD),
    ));
    frame.render_widget(Paragraph::new(Line::from(hdr)), Rect { height: 1, ..body });

    let rows: Vec<_> = app.refresh_file_rows().to_vec();
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new("  No matching files.").style(Style::new().fg(theme.dim)),
            Rect {
                y: body.y + 1,
                height: 1,
                ..body
            },
        );
        return;
    }

    for (idx, row) in rows
        .iter()
        .enumerate()
        .skip(app.file_scroll)
        .take(app.viewport_rows)
    {
        let vis = idx - app.file_scroll;
        let selected = idx == app.file_selected;
        let bg = if selected {
            theme.selected_bg
        } else {
            theme.bg
        };
        let (dot_color, status_text, extra_msg) = match &row.status {
            FileRowStatus::Indexed(n) => (theme.green, format!("ok ({n})"), None),
            FileRowStatus::Parsing => (theme.amber, "parsing".into(), None),
            FileRowStatus::Failed(msg) => (theme.red, "FAILED".into(), Some(msg.as_str())),
        };
        let path_cell = if let Some(err) = extra_msg {
            format!("{}  —  {err}", row.relative_path)
        } else {
            row.relative_path.clone()
        };
        let size_str = row
            .version
            .map_or_else(|| "—".into(), |v| format_bytes(v.len));

        let mut spans = vec![
            Span::styled(
                if selected { "▌ " } else { "  " },
                Style::new().fg(theme.accent).bg(bg),
            ),
            Span::styled("● ", Style::new().fg(dot_color).bg(bg)),
            Span::styled(
                pad_clip(&status_text, status_w),
                Style::new().fg(dot_color).bg(bg),
            ),
            Span::styled("  ", Style::new().bg(bg)),
        ];
        if show_col {
            spans.push(Span::styled(
                pad_clip(&row.collection, col_w),
                Style::new().fg(theme.violet).bg(bg),
            ));
            spans.push(Span::styled("  ", Style::new().bg(bg)));
        }
        spans.push(Span::styled(
            pad_clip(&path_cell, path_w),
            Style::new()
                .fg(if extra_msg.is_some() {
                    theme.red
                } else {
                    theme.text
                })
                .bg(bg),
        ));
        spans.push(Span::styled("  ", Style::new().bg(bg)));
        spans.push(Span::styled(
            pad_clip(&size_str, size_w),
            Style::new().fg(theme.dim).bg(bg),
        ));
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::new().bg(bg)),
            Rect {
                x: body.x,
                y: body.y + 1 + vis as u16,
                width: body.width.saturating_sub(1),
                height: 1,
            },
        );
    }
}

fn draw_detail_view(frame: &mut Frame<'_>, app: &mut App, theme: &Theme, area: Rect) {
    if let Some(raw) = app.current_raw_hit() {
        draw_fallback_detail(frame, theme, area, raw, app.detail.raw_scroll);
        return;
    }
    app.ensure_current_hit_parsed();
    let Some(hit) = app.current_hit() else {
        frame.render_widget(
            Paragraph::new("  No record selected.").style(Style::new().fg(theme.dim)),
            area,
        );
        return;
    };
    let [title_row, meta_row, sep_row, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);

    draw_detail_header(frame, app, theme, hit, [title_row, meta_row, sep_row]);
    let parsed = app.hit_value(hit);
    if app.detail.raw {
        draw_raw_detail(frame, theme, body, parsed, hit, app.detail.raw_scroll);
        return;
    }

    let Some(val) = parsed else {
        let raw = hit
            .payload
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_else(|| "Record bytes could not be read or parsed as JSON.".into());
        frame.render_widget(
            Paragraph::new(format!("  {raw}"))
                .style(Style::new().fg(theme.red))
                .wrap(Wrap { trim: false }),
            body,
        );
        return;
    };

    let rows = app.detail.build_rows(
        val,
        hit.evidence.as_ref(),
        &app.detail.find_text,
        app.case_sensitive,
    );
    app.viewport_rows = body.height.max(1) as usize;
    if app.detail.cursor >= rows.len() {
        app.detail.cursor = rows.len().saturating_sub(1);
    }
    if app.detail.cursor < app.detail.scroll {
        app.detail.scroll = app.detail.cursor;
    } else if app.detail.cursor >= app.detail.scroll + app.viewport_rows {
        app.detail.scroll = app.detail.cursor + 1 - app.viewport_rows;
    }

    draw_detail_rows(frame, app, theme, body, &rows);
}

fn draw_raw_detail(
    frame: &mut Frame<'_>,
    theme: &Theme,
    body: Rect,
    parsed: Option<&obj_core::Value>,
    hit: &crate::runner::OwnedHit,
    raw_scroll: usize,
) {
    let raw_text = parsed
        .and_then(|v| obj_core::record_to_json_string_pretty(v).ok())
        .or_else(|| {
            hit.payload
                .as_deref()
                .map(|b| String::from_utf8_lossy(b).into_owned())
        })
        .unwrap_or_else(|| "<payload unavailable>".into());
    draw_raw_lines(frame, theme, body, &raw_text, &[], raw_scroll);
}

fn draw_fallback_detail(
    frame: &mut Frame<'_>,
    theme: &Theme,
    area: Rect,
    hit: &crate::runner::OwnedRawHit,
    scroll: usize,
) {
    let [title, error, body] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Fill(1),
    ])
    .areas(area);
    frame.render_widget(
        Paragraph::new(format!(
            "  [RAW] {} / {}",
            hit.collection,
            hit.path.display()
        ))
        .style(Style::new().fg(theme.amber)),
        title,
    );
    frame.render_widget(
        Paragraph::new(hit.error.as_deref().unwrap_or("Malformed record"))
            .style(Style::new().fg(theme.red)),
        error,
    );
    let Some(bytes) = &hit.payload else {
        frame.render_widget(Paragraph::new("Open detail to read the raw bytes."), body);
        return;
    };
    let mut ranges = Vec::new();
    if let Some(evidence) = &hit.evidence {
        for m in &evidence.matches {
            if matches!(&m.target, obj_core::Target::Data(p) if p.0.is_empty()) {
                ranges.extend(m.spans.iter().map(|s| obj_core::MatchSpan {
                    start: m.value_start + s.start,
                    end: m.value_start + s.end,
                }));
            }
        }
        ranges.sort_unstable_by_key(|s| s.start);
    }
    draw_raw_lines(
        frame,
        theme,
        body,
        &String::from_utf8_lossy(bytes),
        &ranges,
        scroll,
    );
}

fn draw_raw_lines(
    frame: &mut Frame<'_>,
    theme: &Theme,
    body: Rect,
    text: &str,
    ranges: &[obj_core::MatchSpan],
    scroll: usize,
) {
    let lines = text
        .split_inclusive('\n')
        .scan(0, |offset, part| {
            let start = *offset;
            *offset += part.len();
            let line = part.strip_suffix('\n').unwrap_or(part);
            Some((start, line.strip_suffix('\r').unwrap_or(line)))
        })
        .skip(scroll)
        .take(body.height as usize)
        .map(|(start, line)| {
            let mut spans = vec![Span::raw("  ")];
            let mut pos = 0;
            let normal = Style::new().fg(theme.text);
            let matched = Style::new()
                .fg(theme.match_fg)
                .bg(theme.match_bg)
                .add_modifier(Modifier::BOLD);
            for range in ranges
                .iter()
                .filter(|s| s.start < start + line.len() && s.end > start)
            {
                let left = range.start.saturating_sub(start).max(pos);
                let right = (range.end - start).min(line.len());
                if left < right {
                    spans.push(Span::styled(&line[pos..left], normal));
                    spans.push(Span::styled(&line[left..right], matched));
                    pos = right;
                }
            }
            spans.push(Span::styled(&line[pos..], normal));
            Line::from(spans)
        })
        .collect::<Vec<_>>();
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), body);
}

fn draw_detail_header(
    frame: &mut Frame<'_>,
    app: &App,
    theme: &Theme,
    hit: &crate::runner::OwnedHit,
    [title_row, meta_row, sep_row]: [Rect; 3],
) {
    let pos_label = if app.detail_standalone_hit.is_none() && !app.hits.is_empty() {
        format!("  [{} / {}]", app.selected + 1, app.hits.len())
    } else {
        String::new()
    };
    let mode_pill = if app.detail.raw {
        " Raw JSON "
    } else {
        " Structured "
    };
    let mut title = Line::from(vec![
        Span::styled("  ← Esc  ", Style::new().fg(theme.faint)),
        Span::styled(
            &hit.collection,
            Style::new().fg(theme.violet).add_modifier(Modifier::BOLD),
        ),
        Span::styled(" / ", Style::new().fg(theme.faint)),
        Span::styled(
            &hit.id,
            Style::new().fg(theme.text).add_modifier(Modifier::BOLD),
        ),
        Span::styled(pos_label, Style::new().fg(theme.dim)),
        Span::raw("  "),
        Span::styled(mode_pill, Style::new().fg(theme.accent).bg(theme.badge_bg)),
    ]);
    if !hit.tags.is_empty() {
        let formatted: Vec<_> = hit
            .tags
            .iter()
            .map(|tag| super::autocomplete::format_tag_token(tag))
            .collect();
        title.spans.push(Span::styled(
            format!(" · {}", formatted.join(" ")),
            Style::new().fg(theme.green),
        ));
    }
    frame.render_widget(Paragraph::new(title), title_row);

    let meta = format!(
        "  {}  ·  bytes {}..{} ({})",
        hit.path.display(),
        hit.range.start,
        hit.range.end,
        format_bytes(hit.version.len),
    );
    frame.render_widget(
        Paragraph::new(meta).style(Style::new().fg(theme.dim)),
        meta_row,
    );
    draw_hairline(frame, theme, sep_row);
}

fn draw_detail_rows(
    frame: &mut Frame<'_>,
    app: &App,
    theme: &Theme,
    body: Rect,
    rows: &[super::record::RecordRow],
) {
    let visible = rows.iter().skip(app.detail.scroll).take(app.viewport_rows);
    for (vis, row) in visible.enumerate() {
        let selected = app.detail.scroll + vis == app.detail.cursor;
        let bg = if selected {
            theme.selected_bg
        } else {
            theme.bg
        };
        let indent = "  ".repeat(row.depth);
        let branch_icon = match &row.branch {
            Some((_, _, true)) => "▸ ",
            Some((_, _, false)) => "▾ ",
            None => "  ",
        };
        let key_prefix = format!("{indent}{branch_icon}{}: ", row.label);
        let avail = (body.width as usize).saturating_sub(key_prefix.width() + 4);
        let mut spans = vec![
            Span::styled(
                if selected { "▌ " } else { "  " },
                Style::new().fg(theme.accent).bg(bg),
            ),
            Span::styled(
                key_prefix,
                Style::new()
                    .fg(if row.matched {
                        theme.accent
                    } else {
                        theme.key_fg
                    })
                    .bg(bg)
                    .add_modifier(if selected {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    }),
            ),
        ];
        if row.matched {
            spans.extend(highlighted_cell_spans(
                &row.value,
                &row.highlight_spans,
                avail,
                theme,
                bg,
            ));
        } else {
            spans.push(Span::styled(
                clip_width(&row.value, avail),
                Style::new().fg(value_color(row.kind, theme)).bg(bg),
            ));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)).style(Style::new().bg(bg)),
            Rect {
                x: body.x,
                y: body.y + vis as u16,
                width: body.width.saturating_sub(1),
                height: 1,
            },
        );
    }
}

fn draw_overlay(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect, overlay: Overlay) {
    match overlay {
        Overlay::Collections => draw_collections_overlay(frame, app, theme, area),
        Overlay::Sort => draw_sort_overlay(frame, app, theme, area),
        Overlay::Diagnostics => draw_diagnostics_overlay(frame, app, theme, area),
        Overlay::Actions => draw_actions_overlay(frame, app, theme, area),
        Overlay::Export => draw_export_overlay(frame, app, theme, area),
        Overlay::Help => draw_help_overlay(frame, theme, area),
    }
}

fn centered_modal(area: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(area.width.saturating_sub(4)).max(28);
    let h = height.min(area.height.saturating_sub(4)).max(8);
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

fn modal_block<'a>(title: &'a str, theme: &Theme) -> Block<'a> {
    Block::default()
        .title(Span::styled(
            format!(" {title} "),
            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme.border))
        .padding(Padding::horizontal(1))
        .style(Style::new().bg(theme.surface).fg(theme.text))
}

fn draw_collections_overlay(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect) {
    use super::app::ScopePickerItem::*;
    let items = app.scope_picker_items();
    let has_collections = items
        .iter()
        .any(|item| matches!(item, AllCollections | Collection(_)));
    let has_tags = items.contains(&AllTags);
    let has_divider = has_collections && has_tags;
    let height = (items.len() + usize::from(has_divider) + 2).min(24) as u16;
    let rect = centered_modal(area, 70, height);
    frame.render_widget(Clear, rect);
    let title = match (has_collections, has_tags) {
        (true, true) => "Collections & Tags · Enter select · Space toggle tag · Esc close",
        (false, true) => "Tags · Enter select · Space toggle tag · Esc close",
        _ => "Collections · Enter select · Esc close",
    };
    let block = modal_block(title, theme);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let mut lines = Vec::new();
    let mut selected_line = 0;
    for (i, item) in items.iter().enumerate() {
        if has_divider && *item == AllTags {
            lines.push(Line::styled("  ── Tags ──", Style::new().fg(theme.faint)));
        }
        let selected = i == app.collection_picker;
        if selected {
            selected_line = lines.len();
        }
        let (text, color) = match item {
            AllCollections => {
                let (_, records, segments, _) = app.total_progress();
                let mark = if app.scope == Scope::All {
                    "● "
                } else {
                    "  "
                };
                (
                    format!(
                        "{mark}All collections      {} rec · {} segs",
                        fmt_count(records),
                        fmt_count(segments)
                    ),
                    theme.text,
                )
            }
            Collection(i) => {
                let slot = &app.slots[*i];
                let mark = if app.scope == Scope::Single(*i) {
                    "● "
                } else {
                    "  "
                };
                (
                    format!(
                        "{mark}{:<20} {} rec · {} fields{}",
                        clip_width(&slot.spec.name, 19),
                        fmt_count(slot.records()),
                        slot.spec.field_labels.len(),
                        if slot.spec.settings.auto_fts {
                            " · FTS"
                        } else {
                            ""
                        }
                    ),
                    theme.violet,
                )
            }
            AllTags => (
                format!(
                    "[{}] All tags",
                    if app.selected_tags.is_empty() {
                        "x"
                    } else {
                        " "
                    }
                ),
                theme.text,
            ),
            Tag { name, count } => (
                format!(
                    "[{}] {:<32} {} rec",
                    if app.selected_tags.contains(name) {
                        "x"
                    } else {
                        " "
                    },
                    clip_width(&super::autocomplete::format_tag_token(name), 32),
                    fmt_count_u64(*count),
                ),
                theme.green,
            ),
        };
        let bg = if selected {
            theme.selected_bg
        } else {
            theme.surface
        };
        lines.push(
            Line::from(vec![
                Span::styled(
                    if selected { "▌ " } else { "  " },
                    Style::new().fg(theme.accent),
                ),
                Span::styled(text, Style::new().fg(color)),
            ])
            .style(Style::new().bg(bg)),
        );
    }
    let scroll = (selected_line + 1).saturating_sub(inner.height as usize);
    frame.render_widget(
        Paragraph::new(lines.into_iter().skip(scroll).collect::<Vec<_>>()),
        inner,
    );
}

fn draw_sort_overlay(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect) {
    let choices = app.sort_choices();
    let rect = centered_modal(area, 58, (choices.len() as u16 + 6).min(20));
    frame.render_widget(Clear, rect);
    let dir_label = if app.sort_descending {
        "DESC ↓"
    } else {
        "ASC ↑"
    };
    let title = format!("Sort ({dir_label} · Space flip · Enter apply)");
    let block = modal_block(&title, theme);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let mut lines = Vec::new();
    for (idx, choice) in choices.iter().enumerate() {
        let sel = idx == app.sort_picker;
        let bg = if sel {
            theme.selected_bg
        } else {
            theme.surface
        };
        let badge = if choice.path.is_none() {
            ("default", theme.dim)
        } else if choice.indexed {
            ("indexed", theme.green)
        } else {
            ("computed", theme.amber)
        };
        lines.push(
            Line::from(vec![
                Span::styled(
                    if sel { "▌ " } else { "  " },
                    Style::new().fg(theme.accent).bg(bg),
                ),
                Span::styled(
                    format!("{:<32}", clip_width(&choice.label, 31)),
                    Style::new().fg(theme.text).bg(bg),
                ),
                Span::styled(format!(" [{}] ", badge.0), Style::new().fg(badge.1).bg(bg)),
            ])
            .style(Style::new().bg(bg)),
        );
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_diagnostics_overlay(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect) {
    let rect = centered_modal(area, 88, 28);
    frame.render_widget(Clear, rect);
    let block = modal_block(
        "Query Plan, I/O & Index Diagnostics · ↑↓ scroll · Esc close",
        theme,
    );
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let mut lines = Vec::new();
    let startup_mode = app.startup_mode.map_or("building", |m| m.as_str());
    let startup_ms = app
        .startup_ns
        .map_or_else(|| "—".into(), |ns| format!("{} ms", format_ms(ns)));
    let cache_text = app.config.cache_dir.as_ref().map_or_else(
        || "disabled (in-memory)".into(),
        |p| p.display().to_string(),
    );
    lines.push(Line::from(vec![
        Span::styled(
            "Startup: ",
            Style::new().fg(theme.key_fg).add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "{startup_mode} ({startup_ms}) · mmap={}",
                app.config.cache_options.use_mmap
            ),
            Style::new().fg(theme.text),
        ),
    ]));
    lines.push(Line::from(vec![
        Span::styled(
            "Cache:   ",
            Style::new().fg(theme.key_fg).add_modifier(Modifier::BOLD),
        ),
        Span::styled(cache_text, Style::new().fg(theme.dim)),
    ]));
    lines.push(Line::from(""));

    if let Some(tel) = &app.telemetry {
        lines.push(Line::from(Span::styled(
            "Last Query Execution",
            Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
        )));
        let first = tel
            .first_hit_ns
            .map_or_else(|| "—".into(), |ns| format!("{} ms", format_ms(ns)));
        lines.push(Line::from(format!(
            "  elapsed {} ms · first hit {first} · delivery {:?}",
            format_ms(tel.elapsed_ns),
            tel.delivery
        )));
        lines.push(Line::from(format!(
            "  scanned {} · scan opens {} · delivery opens {} · reused {} · read {}",
            fmt_count(tel.io.candidates_scanned as usize),
            fmt_count(tel.io.scan_files_opened as usize),
            fmt_count(tel.io.delivery_files_opened as usize),
            format_bytes(tel.io.payload_bytes_reused),
            format_bytes(tel.io.payload_bytes_read),
        )));
        for (col, exp) in &tel.explanations {
            let mut has_scan = false;
            let mut has_cand = false;
            let terms = if exp.terms.is_empty() {
                "All".to_owned()
            } else {
                exp.terms
                    .iter()
                    .map(|t| {
                        let tag = format_access_route(t.route);
                        if tag.starts_with("Scan") {
                            has_scan = true;
                        } else if tag == "Candidates" {
                            has_cand = true;
                        }
                        format!("t{}:{tag}", t.term_index)
                    })
                    .collect::<Vec<_>>()
                    .join("  ")
            };
            let sort_tag = format_sort_route(exp.sort);
            let route_color = if has_scan || exp.sort == SortRoute::Computed {
                theme.red
            } else if has_cand {
                theme.amber
            } else {
                theme.green
            };
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {:<12}", clip_width(col, 11)),
                    Style::new().fg(theme.violet).add_modifier(Modifier::BOLD),
                ),
                Span::styled(format!("{terms:<36}"), Style::new().fg(route_color)),
                Span::styled(" │ ", Style::new().fg(theme.border)),
                Span::styled(sort_tag, Style::new().fg(route_color)),
            ]));
        }
        lines.push(Line::from(""));
    }

    lines.push(Line::from(Span::styled(
        "Configured Indexes",
        Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
    )));
    for slot in &app.slots {
        let idx_list: Vec<String> = slot
            .index_infos()
            .into_iter()
            .map(|info| format_index_target(&info.target))
            .collect();
        lines.push(Line::from(vec![
            Span::styled(
                format!("  {:<12}", clip_width(&slot.spec.name, 11)),
                Style::new().fg(theme.violet).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "{:>7} rec · {:>3} segs · ",
                    fmt_count(slot.records()),
                    slot.segments()
                ),
                Style::new().fg(theme.dim),
            ),
            Span::styled(
                clip_width(
                    &idx_list.join(", "),
                    inner.width.saturating_sub(38) as usize,
                ),
                Style::new().fg(theme.text),
            ),
        ]));
    }

    let total_lines = lines.len();
    let visible_h = inner.height as usize;
    let max_scroll = total_lines.saturating_sub(visible_h);
    let scroll = app.diag_scroll.min(max_scroll);
    let shown: Vec<Line<'_>> = lines.into_iter().skip(scroll).take(visible_h).collect();
    frame.render_widget(Paragraph::new(shown), inner);
}

fn draw_actions_overlay(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect) {
    let rect = centered_modal(area, 56, PaletteAction::ALL.len() as u16 + 2);
    frame.render_widget(Clear, rect);
    let block = modal_block("Command Palette (Enter run · Esc close)", theme);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let lines: Vec<Line<'_>> = PaletteAction::ALL
        .iter()
        .enumerate()
        .map(|(idx, action)| {
            let sel = idx == app.action_picker;
            let bg = if sel {
                theme.selected_bg
            } else {
                theme.surface
            };
            let (name, key) = action.label();
            Line::from(vec![
                Span::styled(
                    if sel { "▌ " } else { "  " },
                    Style::new().fg(theme.accent).bg(bg),
                ),
                Span::styled(format!("{name:<34}"), Style::new().fg(theme.text).bg(bg)),
                Span::styled(format!("{key:>12}"), Style::new().fg(theme.accent).bg(bg)),
            ])
            .style(Style::new().bg(bg))
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_help_overlay(frame: &mut Frame<'_>, theme: &Theme, area: Rect) {
    let rect = centered_modal(area, 66, 24);
    frame.render_widget(Clear, rect);
    let block = modal_block("Keyboard Shortcuts (Esc close)", theme);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);

    let items = [
        ("Navigation", ""),
        ("  Tab / Shift+Tab", "Cycle Search → Filter → Results"),
        (
            "  ↑↓ / PgUp / PgDn",
            "Scroll records, files, or JSON fields",
        ),
        (
            "  Ctrl+Space / ↑↓",
            "Autocomplete fields & indexed values (Enter/Tab)",
        ),
        ("  Enter / Esc", "Open record detail / Return or clear"),
        ("  Ctrl+I", "Toggle Files catalogue ↔ Records search"),
        ("  Ctrl+O", "Switch collection (All or single)"),
        ("Search & Performance", ""),
        ("  Alt+C", "Toggle FTS Case Sensitivity (Insens ↔ Sens)"),
        ("  Alt+D", "Cycle Delivery Mode (Record → Bytes → Locator)"),
        ("  Alt+S", "Sort picker (ASC / DESC, indexed vs computed)"),
        ("  Alt+I", "Query Plan, I/O & Index Diagnostics"),
        ("  Ctrl+P / Alt+T", "Toggle Preview pane / Dark↔Light theme"),
        ("Persistence & Lifecycle", ""),
        ("  F5 / Ctrl+R", "Refresh index from disk (metadata diff)"),
        ("  Alt+B", "Rebuild index from scratch & save"),
        (
            "  Ctrl+E",
            "Export query results or selected record to JSON",
        ),
        ("  Ctrl+S / Alt+X", "Save index / Compact index segments"),
        ("  Ctrl+K / Ctrl+Q", "Command Palette / Quit"),
    ];
    let lines: Vec<Line<'_>> = items
        .iter()
        .map(|(left, right)| {
            if right.is_empty() {
                Line::from(Span::styled(
                    *left,
                    Style::new().fg(theme.accent).add_modifier(Modifier::BOLD),
                ))
            } else {
                Line::from(vec![
                    Span::styled(format!("{left:<22}"), Style::new().fg(theme.text)),
                    Span::styled(*right, Style::new().fg(theme.dim)),
                ])
            }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_footer(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect) {
    frame.render_widget(Block::new().style(Style::new().bg(theme.surface)), area);
    if let Some(find) = &app.detail_find_input {
        let line = Line::from(vec![
            Span::styled(
                " Find ❯ ",
                Style::new()
                    .fg(theme.accent)
                    .bg(theme.surface)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(&find.text, Style::new().fg(theme.text).bg(theme.surface)),
        ]);
        frame.render_widget(Paragraph::new(line), area);
        let cx =
            area.x + 8 + (find.cursor_display_width() as u16).min(area.width.saturating_sub(9));
        frame.set_cursor_position(Position::new(cx, area.y));
        return;
    }
    if let Some((msg, _)) = &app.toast {
        let line = Line::from(vec![
            Span::styled("  ● ", Style::new().fg(theme.accent).bg(theme.surface)),
            Span::styled(msg.as_str(), Style::new().fg(theme.text).bg(theme.surface)),
        ]);
        frame.render_widget(Paragraph::new(line), area);
        return;
    }

    let pairs: &[(&str, &str)] = match app.view {
        View::Detail => &[
            ("Esc", "back"),
            ("Enter", "fold"),
            ("r", "raw"),
            ("e", "export"),
            ("/", "find"),
            ("Alt+←→", "prev/next"),
            ("Ctrl+Q", "quit"),
        ],
        View::Files => &[
            ("Ctrl+I", "search"),
            ("/", "filter"),
            ("f", "failed"),
            ("Enter", "inspect"),
            ("F5", "refresh"),
            ("Ctrl+Q", "quit"),
        ],
        View::Records if app.focus == Focus::Filter && app.autocomplete.open() => &[
            ("↑↓", "select"),
            ("Enter/Tab", "accept"),
            ("Esc", "close"),
            ("Ctrl+Q", "quit"),
        ],
        View::Records if area.width < 88 => &[
            ("Tab", "focus"),
            ("Ctrl+E", "export"),
            ("Enter", "open"),
            ("Alt+C", "case"),
            ("Ctrl+I", "files"),
            ("Ctrl+K", "cmds"),
            ("Ctrl+Q", "quit"),
        ],
        View::Records => &[
            ("Tab", "focus"),
            ("Ctrl+E", "export"),
            ("Enter", "detail"),
            ("Ctrl+I", "files"),
            ("Alt+C", "case"),
            ("Alt+D", "delivery"),
            ("Alt+S", "sort"),
            ("Alt+I", "diag"),
            ("F5", "refresh"),
            ("Ctrl+K", "cmds"),
            ("Ctrl+Q", "quit"),
        ],
    };
    let mut spans = vec![Span::styled(" ", Style::new().bg(theme.surface))];
    for (idx, (key, desc)) in pairs.iter().enumerate() {
        if idx > 0 {
            spans.push(Span::styled("  ", Style::new().bg(theme.surface)));
        }
        spans.push(Span::styled(
            *key,
            Style::new()
                .fg(theme.accent)
                .bg(theme.surface)
                .add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(
            format!(" {desc}"),
            Style::new().fg(theme.dim).bg(theme.surface),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_hairline(frame: &mut Frame<'_>, theme: &Theme, area: Rect) {
    let line = "─".repeat(area.width as usize);
    frame.render_widget(
        Paragraph::new(line).style(Style::new().fg(theme.border)),
        area,
    );
}

fn draw_vertical_divider(frame: &mut Frame<'_>, theme: &Theme, area: Rect) {
    let lines: Vec<Line<'_>> = (0..area.height)
        .map(|_| Line::from(Span::styled("│", Style::new().fg(theme.border))))
        .collect();
    frame.render_widget(Paragraph::new(lines), area);
}

fn value_color(kind: ValueKind, theme: &Theme) -> Color {
    match kind {
        ValueKind::String | ValueKind::Domain => theme.string_fg,
        ValueKind::Number => theme.number_fg,
        ValueKind::Bool => theme.bool_fg,
        ValueKind::Null => theme.faint,
        ValueKind::Container => theme.dim,
    }
}

/// Highlight matched byte ranges across a full, unwrapped field value without truncation.
fn highlighted_value_spans(
    text: &str,
    ranges: &[obj_core::MatchSpan],
    value_fg: Color,
    theme: &Theme,
    bg: Color,
) -> Vec<Span<'static>> {
    let normal = Style::new().fg(value_fg).bg(bg);
    let highlight = Style::new()
        .fg(theme.match_fg)
        .bg(theme.match_bg)
        .add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let mut pos = 0;
    for range in ranges {
        let start = range.start.min(text.len()).max(pos);
        let stop = range.end.min(text.len());
        if start >= stop || !text.is_char_boundary(start) || !text.is_char_boundary(stop) {
            continue;
        }
        if start > pos {
            spans.push(Span::styled(text[pos..start].to_owned(), normal));
        }
        spans.push(Span::styled(text[start..stop].to_owned(), highlight));
        pos = stop;
    }
    if pos < text.len() || spans.is_empty() {
        spans.push(Span::styled(text[pos..].to_owned(), normal));
    }
    spans
}

fn highlighted_cell_spans(
    text: &str,
    ranges: &[obj_core::MatchSpan],
    width: usize,
    theme: &Theme,
    bg: Color,
) -> Vec<Span<'static>> {
    let clipped = clip_width(text, width);
    let end = if clipped != text {
        clipped.strip_suffix('…').unwrap_or(&clipped).len()
    } else {
        clipped.len()
    };
    let normal = Style::new().fg(theme.text).bg(bg);
    let highlight = Style::new()
        .fg(theme.match_fg)
        .bg(theme.match_bg)
        .add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let mut pos = 0;
    for range in ranges {
        let start = range.start.max(pos);
        let stop = range.end.min(end);
        if start >= stop {
            continue;
        }
        if start > pos {
            spans.push(Span::styled(text[pos..start].to_owned(), normal));
        }
        spans.push(Span::styled(text[start..stop].to_owned(), highlight));
        pos = stop;
    }
    spans.push(Span::styled(
        format!(
            "{}{}",
            &clipped[pos..],
            " ".repeat(width.saturating_sub(clipped.width()))
        ),
        normal,
    ));
    spans
}

fn horizontal_slice_input(input: &Input, avail: usize) -> (String, usize) {
    if avail == 0 {
        return (String::new(), 0);
    }
    let cursor_w = input.cursor_display_width();
    if input.text.width() <= avail {
        return (input.text.clone(), cursor_w);
    }
    let target_offset = cursor_w.saturating_sub(avail.saturating_sub(2));
    let mut skipped = 0usize;
    let mut visible = String::new();
    let mut used = 0usize;
    for ch in input.text.chars() {
        let cw = ch.width().unwrap_or(0);
        if skipped < target_offset {
            skipped += cw;
            continue;
        }
        if used + cw > avail {
            break;
        }
        visible.push(ch);
        used += cw;
    }
    (visible, cursor_w.saturating_sub(skipped))
}

fn clip_width(text: &str, max_width: usize) -> String {
    if max_width == 0 {
        return String::new();
    }
    if text.width() <= max_width {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let target = max_width.saturating_sub(1);
    for ch in text.chars() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > target {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
}

fn pad_clip(text: &str, width: usize) -> String {
    let clipped = clip_width(text, width);
    let pad = width.saturating_sub(clipped.width());
    if pad == 0 {
        clipped
    } else {
        format!("{clipped}{}", " ".repeat(pad))
    }
}

fn fmt_count(n: usize) -> String {
    fmt_count_u64(n as u64)
}

fn fmt_count_u64(n: u64) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, &b) in bytes.iter().enumerate() {
        if idx > 0 && (bytes.len() - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

#[cfg(test)]
#[path = "view.test.rs"]
mod tests;

fn draw_export_overlay(frame: &mut Frame<'_>, app: &App, theme: &Theme, area: Rect) {
    use super::export::{ExportField, ExportFormat, ExportPayload, ExportScope};
    let Some(m) = &app.export_modal else { return };
    let rect = centered_modal(area, 68, 12).intersection(area);
    frame.render_widget(Clear, rect);
    let block = modal_block("Export JSON", theme);
    let inner = block.inner(rect);
    frame.render_widget(block, rect);
    let scope = match m.scope {
        ExportScope::AllMatches => format!("All query matches ({})", m.total_matches),
        ExportScope::SelectedRecord => format!(
            "Selected record ({}:{})",
            m.selected_collection.as_deref().unwrap_or(""),
            m.selected_id.as_deref().unwrap_or("")
        ),
    };
    let scope = if m.can_export_selected {
        format!("‹ {scope} ›")
    } else {
        scope
    };
    let format = match m.format {
        ExportFormat::JsonPretty => "‹ JSON (pretty) ›",
        ExportFormat::JsonCompact => "‹ JSON (compact) ›",
        ExportFormat::Ndjson => "‹ NDJSON ›",
    };
    let payload = match m.payload {
        ExportPayload::RecordsOnly => "‹ Records only ›",
        ExportPayload::MetadataEnvelope => "‹ With metadata & evidence ›",
    };
    let width = usize::from(inner.width.saturating_sub(12));
    let cursor = m.path.cursor_display_width();
    let mut skipped = 0;
    let path = m.path.text.trim_start_matches(|c: char| {
        if skipped >= cursor.saturating_sub(width) {
            return false;
        }
        skipped += unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        true
    });
    let rows = [
        (ExportField::Path, "Path:", path),
        (ExportField::Scope, "Scope:", scope.as_str()),
        (ExportField::Format, "Format:", format),
        (ExportField::Payload, "Payload:", payload),
    ];
    let mut lines: Vec<_> = rows
        .into_iter()
        .map(|(field, label, value)| {
            let style = if field == m.focus {
                Style::new().bg(theme.selected_bg)
            } else {
                Style::new()
            };
            Line::styled(format!("  {label:8} {value}"), style)
        })
        .collect();
    lines.extend([
        Line::raw(""),
        Line::raw("  Tab/↑↓ field · ←→/Space toggle · Enter export · Esc cancel"),
    ]);
    frame.render_widget(Paragraph::new(lines), inner);
    if m.focus == ExportField::Path && inner.width > 11 && inner.height > 0 {
        frame.set_cursor_position(Position::new(
            inner.x + 11 + cursor.saturating_sub(skipped) as u16,
            inner.y,
        ));
    }
}
