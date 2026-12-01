//! Headless `ratatui::Buffer` to plain-text and true-color SVG snapshot renderer.

use std::fmt::Write as _;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::{Color, Modifier};

use crate::tui::app::App;
use crate::tui::theme::Theme;
use crate::tui::view;

const CELL_W: f64 = 8.4;
const CELL_H: f64 = 18.0;
const FONT_SIZE: f64 = 13.5;
const BASELINE: f64 = 13.5;
const PAD_X: f64 = 14.0;
const PAD_Y: f64 = 14.0;

/// Render `app` headlessly at `(width, height)` into a `ratatui::Buffer`.
pub fn render_buffer(app: &mut App, width: u16, height: u16) -> Buffer {
    assert!(width > 0 && height > 0);
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("TestBackend terminal init");
    terminal
        .draw(|frame| view::draw(frame, app))
        .expect("TestBackend draw");
    terminal.backend().buffer().clone()
}

/// Dump `buffer` as plain UTF-8 lines (trimming trailing spaces per row) for assertions.
pub fn buffer_to_plain_text(buffer: &Buffer) -> String {
    let area = buffer.area;
    let mut out = String::with_capacity((area.width as usize + 1) * area.height as usize);
    for y in 0..area.height {
        let mut line = String::with_capacity(area.width as usize);
        for x in 0..area.width {
            let sym = buffer[(x, y)].symbol();
            if !sym.is_empty() {
                line.push_str(sym);
            }
        }
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

/// Convert a rendered `ratatui::Buffer` into a crisp, self-contained true-color SVG screenshot.
pub fn buffer_to_svg(buffer: &Buffer, light_theme: bool) -> String {
    let theme = Theme::for_mode(light_theme);
    let default_bg = color_to_hex(theme.bg, light_theme, false);
    let default_fg = color_to_hex(theme.text, light_theme, true);
    let border_hex = color_to_hex(theme.border, light_theme, true);

    let cols = buffer.area.width as usize;
    let rows = buffer.area.height as usize;
    let total_w = cols as f64 * CELL_W + PAD_X * 2.0;
    let total_h = rows as f64 * CELL_H + PAD_Y * 2.0;

    let mut svg = String::with_capacity(cols * rows * 28);
    let _ = writeln!(
        svg,
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{total_w:.1}" height="{total_h:.1}" viewBox="0 0 {total_w:.1} {total_h:.1}">"##
    );
    let _ = writeln!(
        svg,
        r##"<rect x="0.5" y="0.5" width="{:.1}" height="{:.1}" rx="8" fill="{default_bg}" stroke="{border_hex}" stroke-width="1"/>"##,
        total_w - 1.0,
        total_h - 1.0,
    );
    let _ = writeln!(
        svg,
        r##"<g font-family="Cascadia Mono, Adwaita Mono, DejaVu Sans Mono, monospace" font-size="{FONT_SIZE}" text-rendering="geometricPrecision">"##
    );

    // Pass 1: horizontally merged background rectangles.
    for y in 0..rows {
        let mut x = 0usize;
        while x < cols {
            let cell = &buffer[(x as u16, y as u16)];
            let (fg_c, bg_c) =
                resolved_colors(cell.fg, cell.bg, cell.modifier, light_theme, &theme);
            let _ = fg_c;
            if bg_c == default_bg {
                x += 1;
                continue;
            }
            let start = x;
            x += 1;
            while x < cols {
                let next = &buffer[(x as u16, y as u16)];
                let (_, next_bg) =
                    resolved_colors(next.fg, next.bg, next.modifier, light_theme, &theme);
                if next_bg != bg_c {
                    break;
                }
                x += 1;
            }
            let rx = PAD_X + start as f64 * CELL_W;
            let ry = PAD_Y + y as f64 * CELL_H;
            let rw = (x - start) as f64 * CELL_W + 0.3;
            let _ = writeln!(
                svg,
                r##"<rect x="{rx:.2}" y="{ry:.2}" width="{rw:.2}" height="{:.2}" fill="{bg_c}"/>"##,
                CELL_H + 0.3,
            );
        }
    }

    // Pass 2: styled text runs preserving exact cell grid alignment.
    for y in 0..rows {
        let ty = PAD_Y + y as f64 * CELL_H + BASELINE;
        let mut x = 0usize;
        while x < cols {
            let cell = &buffer[(x as u16, y as u16)];
            let sym = cell.symbol();
            if sym.is_empty() || sym == " " {
                x += 1;
                continue;
            }
            let (fg, _) = resolved_colors(cell.fg, cell.bg, cell.modifier, light_theme, &theme);
            let mods = cell.modifier;
            let start_x = x;
            let mut run = String::new();
            let mut run_cols = 0usize;
            while x < cols {
                let c = &buffer[(x as u16, y as u16)];
                let s = c.symbol();
                if s.is_empty() {
                    x += 1;
                    run_cols += 1;
                    continue;
                }
                let (cfg, _) = resolved_colors(c.fg, c.bg, c.modifier, light_theme, &theme);
                if cfg != fg || c.modifier != mods {
                    break;
                }
                // Break runs on long gaps of spaces so positions stay exact.
                if s == " " {
                    let next_non_space =
                        (x + 1 < cols) && buffer[((x + 1) as u16, y as u16)].symbol() != " ";
                    if !next_non_space {
                        break;
                    }
                }
                run.push_str(s);
                x += 1;
                run_cols += 1;
            }
            let _ = run_cols;
            if run.trim().is_empty() {
                continue;
            }
            let tx = PAD_X + start_x as f64 * CELL_W;
            let weight = if mods.contains(Modifier::BOLD) {
                r#" font-weight="700""#
            } else {
                ""
            };
            let style = if mods.contains(Modifier::ITALIC) {
                r#" font-style="italic""#
            } else {
                ""
            };
            let deco = if mods.contains(Modifier::UNDERLINED) {
                r#" text-decoration="underline""#
            } else {
                ""
            };
            let opacity = if mods.contains(Modifier::DIM) {
                r#" opacity="0.62""#
            } else {
                ""
            };
            let fill = if fg == default_fg { &default_fg } else { &fg };
            let _ = writeln!(
                svg,
                r##"<text x="{tx:.2}" y="{ty:.2}" fill="{fill}"{weight}{style}{deco}{opacity} xml:space="preserve">{}</text>"##,
                xml_escape(&run),
            );
        }
    }

    svg.push_str("</g>\n</svg>\n");
    svg
}

fn resolved_colors(
    fg: Color,
    bg: Color,
    mods: Modifier,
    light: bool,
    theme: &Theme,
) -> (String, String) {
    let (f, b) = if mods.contains(Modifier::REVERSED) {
        (bg, fg)
    } else {
        (fg, bg)
    };
    let fg_hex = match f {
        Color::Reset => color_to_hex(theme.text, light, true),
        other => color_to_hex(other, light, true),
    };
    let bg_hex = match b {
        Color::Reset => color_to_hex(theme.bg, light, false),
        other => color_to_hex(other, light, false),
    };
    (fg_hex, bg_hex)
}

fn color_to_hex(color: Color, light: bool, is_fg: bool) -> String {
    match color {
        Color::Rgb(r, g, b) => format!("#{r:02x}{g:02x}{b:02x}"),
        Color::Black => "#111827".into(),
        Color::Red | Color::LightRed => "#f46868".into(),
        Color::Green | Color::LightGreen => "#44cc72".into(),
        Color::Yellow | Color::LightYellow => "#ebb648".into(),
        Color::Blue | Color::LightBlue => "#56c6f5".into(),
        Color::Magenta | Color::LightMagenta => "#b794f6".into(),
        Color::Cyan | Color::LightCyan => "#56c6f5".into(),
        Color::Gray => "#91a0b2".into(),
        Color::DarkGray => "#5c6c7e".into(),
        Color::White => "#e6edf3".into(),
        Color::Indexed(n) => indexed_color_hex(n),
        Color::Reset => {
            if light {
                if is_fg {
                    "#111827".into()
                } else {
                    "#f8fafc".into()
                }
            } else if is_fg {
                "#e6edf3".into()
            } else {
                "#0f141b".into()
            }
        }
    }
}

fn indexed_color_hex(n: u8) -> String {
    match n {
        0..=15 => "#91a0b2".into(),
        16..=231 => {
            let v = n - 16;
            let r = (v / 36) * 51;
            let g = ((v / 6) % 6) * 51;
            let b = (v % 6) * 51;
            format!("#{r:02x}{g:02x}{b:02x}")
        }
        232..=255 => {
            let g = 8 + (n - 232) * 10;
            format!("#{g:02x}{g:02x}{g:02x}")
        }
    }
}

fn xml_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}
