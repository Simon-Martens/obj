//! Curated Dark and Light RGB color palettes for the interactive TUI.

use ratatui::style::Color;

/// Complete semantic color palette for all TUI surfaces, text, badges, and syntax.
#[derive(Clone, Copy, Debug)]
pub struct Theme {
    pub is_light: bool,
    pub bg: Color,
    pub surface: Color,
    pub selected_bg: Color,
    pub badge_bg: Color,
    pub border: Color,
    pub text: Color,
    pub dim: Color,
    pub faint: Color,
    pub accent: Color,
    pub accent_bg: Color,
    pub green: Color,
    pub amber: Color,
    pub red: Color,
    pub violet: Color,
    pub match_fg: Color,
    pub match_bg: Color,
    pub key_fg: Color,
    pub string_fg: Color,
    pub number_fg: Color,
    pub bool_fg: Color,
}

impl Theme {
    /// Deep-slate high-contrast dark palette tuned for long reading sessions.
    pub const DARK: Self = Self {
        is_light: false,
        bg: Color::Rgb(15, 20, 27),
        surface: Color::Rgb(22, 29, 39),
        selected_bg: Color::Rgb(30, 44, 62),
        badge_bg: Color::Rgb(28, 37, 50),
        border: Color::Rgb(45, 58, 76),
        text: Color::Rgb(230, 237, 243),
        dim: Color::Rgb(145, 160, 178),
        faint: Color::Rgb(92, 108, 126),
        accent: Color::Rgb(86, 198, 245),
        accent_bg: Color::Rgb(22, 54, 72),
        green: Color::Rgb(68, 204, 114),
        amber: Color::Rgb(235, 182, 72),
        red: Color::Rgb(244, 104, 104),
        violet: Color::Rgb(183, 148, 246),
        match_fg: Color::Rgb(15, 20, 27),
        match_bg: Color::Rgb(235, 182, 72),
        key_fg: Color::Rgb(125, 185, 242),
        string_fg: Color::Rgb(158, 217, 152),
        number_fg: Color::Rgb(242, 176, 116),
        bool_fg: Color::Rgb(196, 155, 246),
    };

    /// Crisp daylight palette with accessible contrast on white/paper terminals.
    pub const LIGHT: Self = Self {
        is_light: true,
        bg: Color::Rgb(248, 250, 252),
        surface: Color::Rgb(238, 243, 249),
        selected_bg: Color::Rgb(219, 234, 254),
        badge_bg: Color::Rgb(226, 234, 244),
        border: Color::Rgb(196, 208, 222),
        text: Color::Rgb(17, 24, 39),
        dim: Color::Rgb(75, 89, 108),
        faint: Color::Rgb(136, 149, 167),
        accent: Color::Rgb(2, 112, 173),
        accent_bg: Color::Rgb(214, 236, 250),
        green: Color::Rgb(21, 128, 61),
        amber: Color::Rgb(175, 92, 8),
        red: Color::Rgb(204, 41, 41),
        violet: Color::Rgb(109, 40, 217),
        match_fg: Color::Rgb(17, 24, 39),
        match_bg: Color::Rgb(253, 224, 71),
        key_fg: Color::Rgb(3, 105, 161),
        string_fg: Color::Rgb(22, 118, 56),
        number_fg: Color::Rgb(180, 83, 9),
        bool_fg: Color::Rgb(124, 58, 237),
    };

    /// Return the dark or light palette based on `light`.
    pub const fn for_mode(light: bool) -> Self {
        if light { Self::LIGHT } else { Self::DARK }
    }
}

/// Detect light terminal backgrounds from `COLORFGBG` when present; defaults to dark.
pub fn detect_light_terminal() -> bool {
    let Ok(val) = std::env::var("COLORFGBG") else {
        return false;
    };
    val.rsplit(';')
        .next()
        .and_then(|code| code.parse::<u8>().ok())
        .is_some_and(|bg| bg >= 7)
}
