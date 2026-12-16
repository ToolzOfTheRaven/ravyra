//! Warm-gothic color palette and shared styles for the TUI (design notes §8).
//!
//! Default theme is Cherry (warm candlelit plum). Users can switch via
//! `/theme` (persisted in settings.yaml) among Cherry|Purple|Green|Blue|Orange.
//! `PIXY_THEME=light` flips to light variants, `NO_COLOR` strips every color
//! (bold/underline still carry meaning), and terminals without truecolor
//! support get a nearest-16-color fallback. All colors must flow through
//! `tint()` so those guarantees hold everywhere.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use ratatui::style::{Color, Modifier, Style};

/// Selectable UI color theme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeName {
    #[default]
    Cherry,
    Purple,
    Green,
    Blue,
    Orange,
}

impl ThemeName {
    pub const ALL: [ThemeName; 5] = [
        ThemeName::Cherry,
        ThemeName::Purple,
        ThemeName::Green,
        ThemeName::Blue,
        ThemeName::Orange,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ThemeName::Cherry => "Cherry",
            ThemeName::Purple => "Purple",
            ThemeName::Green => "Green",
            ThemeName::Blue => "Blue",
            ThemeName::Orange => "Orange",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            "cherry" | "default" | "red" | "pink" => Some(ThemeName::Cherry),
            "purple" | "violet" => Some(ThemeName::Purple),
            "green" | "sage" => Some(ThemeName::Green),
            "blue" | "cyan" => Some(ThemeName::Blue),
            "orange" | "amber" => Some(ThemeName::Orange),
            _ => None,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            ThemeName::Cherry => 0,
            ThemeName::Purple => 1,
            ThemeName::Green => 2,
            ThemeName::Blue => 3,
            ThemeName::Orange => 4,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => ThemeName::Purple,
            2 => ThemeName::Green,
            3 => ThemeName::Blue,
            4 => ThemeName::Orange,
            _ => ThemeName::Cherry,
        }
    }
}

#[derive(Clone, Copy)]
struct Palette {
    bg: Color,
    accent: Color,
    accent_strong: Color,
    border_accent: Color,
    border: Color,
    text: Color,
    dim: Color,
    gold: Color,
    red: Color,
    ok: Color,
    warn: Color,
    surface: Color,
    code_bg: Color,
}

#[allow(clippy::too_many_arguments)]
const fn p(
    bg: (u8, u8, u8),
    accent: (u8, u8, u8),
    accent_strong: (u8, u8, u8),
    border_accent: (u8, u8, u8),
    border: (u8, u8, u8),
    text: (u8, u8, u8),
    dim: (u8, u8, u8),
    gold: (u8, u8, u8),
    red: (u8, u8, u8),
    ok: (u8, u8, u8),
    warn: (u8, u8, u8),
    surface: (u8, u8, u8),
    code_bg: (u8, u8, u8),
) -> Palette {
    Palette {
        bg: Color::Rgb(bg.0, bg.1, bg.2),
        accent: Color::Rgb(accent.0, accent.1, accent.2),
        accent_strong: Color::Rgb(accent_strong.0, accent_strong.1, accent_strong.2),
        border_accent: Color::Rgb(border_accent.0, border_accent.1, border_accent.2),
        border: Color::Rgb(border.0, border.1, border.2),
        text: Color::Rgb(text.0, text.1, text.2),
        dim: Color::Rgb(dim.0, dim.1, dim.2),
        gold: Color::Rgb(gold.0, gold.1, gold.2),
        red: Color::Rgb(red.0, red.1, red.2),
        ok: Color::Rgb(ok.0, ok.1, ok.2),
        warn: Color::Rgb(warn.0, warn.1, warn.2),
        surface: Color::Rgb(surface.0, surface.1, surface.2),
        code_bg: Color::Rgb(code_bg.0, code_bg.1, code_bg.2),
    }
}

// Dark palettes.
const DARK_CHERRY: Palette = p(
    (26, 16, 22),
    (255, 111, 145),
    (233, 77, 113),
    (178, 108, 140),
    (112, 78, 96),
    (244, 233, 225),
    (166, 141, 151),
    (232, 180, 100),
    (242, 92, 92),
    (147, 199, 116),
    (255, 179, 107),
    (43, 27, 37),
    (56, 36, 48),
);
const DARK_PURPLE: Palette = p(
    (22, 16, 30),
    (196, 140, 255),
    (170, 110, 235),
    (150, 120, 190),
    (96, 78, 128),
    (240, 236, 248),
    (164, 150, 184),
    (232, 190, 120),
    (242, 96, 120),
    (150, 210, 140),
    (255, 186, 120),
    (38, 28, 52),
    (50, 38, 66),
);
const DARK_GREEN: Palette = p(
    (14, 22, 18),
    (130, 220, 160),
    (100, 200, 130),
    (110, 170, 130),
    (74, 110, 88),
    (232, 244, 236),
    (140, 170, 150),
    (230, 200, 120),
    (242, 96, 96),
    (140, 220, 150),
    (255, 190, 110),
    (24, 38, 30),
    (32, 52, 40),
);
const DARK_BLUE: Palette = p(
    (14, 20, 30),
    (120, 190, 255),
    (90, 160, 240),
    (110, 150, 200),
    (74, 98, 128),
    (232, 240, 248),
    (140, 160, 182),
    (236, 200, 120),
    (242, 96, 110),
    (140, 210, 170),
    (255, 190, 120),
    (24, 34, 48),
    (32, 46, 64),
);
const DARK_ORANGE: Palette = p(
    (28, 20, 14),
    (255, 170, 110),
    (255, 140, 80),
    (200, 140, 100),
    (120, 90, 70),
    (248, 238, 228),
    (182, 156, 136),
    (255, 214, 120),
    (242, 96, 86),
    (150, 210, 130),
    (255, 186, 100),
    (46, 32, 22),
    (62, 42, 28),
);

// Light palettes.
const LIGHT_CHERRY: Palette = p(
    (250, 243, 237),
    (214, 70, 112),
    (194, 47, 94),
    (143, 84, 112),
    (178, 150, 162),
    (58, 42, 48),
    (138, 115, 124),
    (156, 106, 26),
    (214, 69, 69),
    (62, 142, 82),
    (201, 106, 31),
    (243, 229, 222),
    (239, 223, 216),
);
const LIGHT_PURPLE: Palette = p(
    (246, 243, 252),
    (140, 82, 210),
    (120, 60, 190),
    (120, 96, 160),
    (176, 160, 196),
    (48, 40, 64),
    (122, 110, 140),
    (150, 110, 20),
    (210, 70, 90),
    (58, 140, 84),
    (196, 110, 40),
    (236, 228, 246),
    (232, 222, 244),
);
const LIGHT_GREEN: Palette = p(
    (242, 249, 244),
    (46, 150, 96),
    (30, 130, 80),
    (84, 140, 104),
    (150, 182, 160),
    (40, 56, 46),
    (110, 136, 120),
    (150, 112, 20),
    (210, 70, 70),
    (46, 140, 76),
    (196, 116, 30),
    (228, 242, 232),
    (222, 238, 228),
);
const LIGHT_BLUE: Palette = p(
    (242, 247, 252),
    (46, 126, 210),
    (30, 106, 190),
    (84, 120, 160),
    (150, 170, 190),
    (40, 52, 64),
    (110, 128, 146),
    (150, 112, 20),
    (210, 70, 80),
    (46, 140, 110),
    (196, 116, 30),
    (228, 238, 248),
    (222, 234, 246),
);
const LIGHT_ORANGE: Palette = p(
    (252, 246, 240),
    (214, 110, 40),
    (196, 90, 24),
    (160, 110, 80),
    (190, 164, 146),
    (62, 46, 38),
    (140, 120, 108),
    (150, 108, 16),
    (214, 70, 60),
    (56, 140, 78),
    (196, 106, 24),
    (246, 232, 220),
    (242, 224, 210),
);

static NO_COLOR: AtomicBool = AtomicBool::new(false);
static LIGHT: AtomicBool = AtomicBool::new(false);
static BASIC16: AtomicBool = AtomicBool::new(false);
static THEME: AtomicU8 = AtomicU8::new(0);

/// Resolve theme flags from the environment; call once at startup.
pub fn configure() {
    NO_COLOR.store(
        std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
        Ordering::Relaxed,
    );
    LIGHT.store(
        std::env::var("PIXY_THEME").is_ok_and(|v| v == "light"),
        Ordering::Relaxed,
    );
    let truecolor = std::env::var("COLORTERM").is_ok_and(|v| v == "truecolor" || v == "24bit");
    BASIC16.store(!truecolor, Ordering::Relaxed);
}

/// True when the terminal should receive color at all (NO_COLOR gating).
pub fn colors_enabled() -> bool {
    !NO_COLOR.load(Ordering::Relaxed)
}

/// The standard 16 ANSI colors for the no-truecolor fallback.
const BASIC16_RGB: [(u8, u8, u8); 16] = [
    (0, 0, 0),
    (128, 0, 0),
    (0, 128, 0),
    (128, 128, 0),
    (0, 0, 128),
    (128, 0, 128),
    (0, 128, 128),
    (192, 192, 192),
    (128, 128, 128),
    (255, 0, 0),
    (0, 255, 0),
    (255, 255, 0),
    (0, 0, 255),
    (255, 0, 255),
    (0, 255, 255),
    (255, 255, 255),
];

/// Nearest of the 16 ANSI colors by squared RGB distance.
fn nearest_basic16(color: Color) -> Color {
    let Color::Rgb(r, g, b) = color else {
        return color;
    };
    let mut best = 0usize;
    let mut best_dist = i32::MAX;
    for (i, (br, bg_, bb)) in BASIC16_RGB.iter().enumerate() {
        let dist = (r as i32 - *br as i32).pow(2)
            + (g as i32 - *bg_ as i32).pow(2)
            + (b as i32 - *bb as i32).pow(2);
        if dist < best_dist {
            best_dist = dist;
            best = i;
        }
    }
    Color::Indexed(best as u8)
}

/// Final color for output: NO_COLOR → Reset, no truecolor → nearest 16.
fn tint(color: Color) -> Color {
    if NO_COLOR.load(Ordering::Relaxed) {
        return Color::Reset;
    }
    if BASIC16.load(Ordering::Relaxed) {
        return nearest_basic16(color);
    }
    color
}

fn palette() -> Palette {
    let name = ThemeName::from_u8(THEME.load(Ordering::Relaxed));
    match (LIGHT.load(Ordering::Relaxed), name) {
        (false, ThemeName::Cherry) => DARK_CHERRY,
        (false, ThemeName::Purple) => DARK_PURPLE,
        (false, ThemeName::Green) => DARK_GREEN,
        (false, ThemeName::Blue) => DARK_BLUE,
        (false, ThemeName::Orange) => DARK_ORANGE,
        (true, ThemeName::Cherry) => LIGHT_CHERRY,
        (true, ThemeName::Purple) => LIGHT_PURPLE,
        (true, ThemeName::Green) => LIGHT_GREEN,
        (true, ThemeName::Blue) => LIGHT_BLUE,
        (true, ThemeName::Orange) => LIGHT_ORANGE,
    }
}

pub fn current_theme() -> ThemeName {
    ThemeName::from_u8(THEME.load(Ordering::Relaxed))
}

pub fn set_theme(name: ThemeName) {
    THEME.store(name.as_u8(), Ordering::Relaxed);
}

pub fn set_theme_name(name: &str) -> Option<ThemeName> {
    let t = ThemeName::from_name(name)?;
    set_theme(t);
    Some(t)
}

// --- color accessors (for the few call sites that need a bare color) ---

/// Page background.
pub fn bg() -> Color {
    tint(palette().bg)
}
/// Main accent color.
pub fn pink() -> Color {
    tint(palette().accent)
}
/// Muted accent.
pub fn dim() -> Color {
    tint(palette().dim)
}
/// Raised surface background (header bar, input pane).
pub fn surface() -> Color {
    tint(palette().surface)
}

// --- shared styles ---
// Every style resolves theme + light/dark + terminal capability via tint().

pub fn tagline() -> Style {
    Style::default().fg(tint(palette().border_accent))
}

pub fn pixy_label() -> Style {
    Style::default()
        .fg(tint(palette().accent))
        .add_modifier(Modifier::BOLD)
}

pub fn chat_border() -> Style {
    Style::default().fg(tint(palette().border))
}

pub fn user_text() -> Style {
    Style::default().fg(tint(palette().text))
}

pub fn user_label() -> Style {
    Style::default()
        .fg(tint(palette().gold))
        .add_modifier(Modifier::BOLD)
}

pub fn tool_text() -> Style {
    Style::default().fg(tint(palette().dim))
}

pub fn status_bar() -> Style {
    Style::default()
        .fg(tint(palette().text))
        .bg(tint(palette().surface))
}

/// Accent chip inside the status bar (the heart).
pub fn status_accent() -> Style {
    Style::default()
        .fg(tint(palette().accent))
        .bg(tint(palette().surface))
        .add_modifier(Modifier::BOLD)
}

pub fn input_bar() -> Style {
    Style::default()
        .fg(tint(palette().text))
        .bg(tint(palette().surface))
}

pub fn error_text() -> Style {
    Style::default().fg(tint(palette().red))
}
pub fn ok_text() -> Style {
    Style::default().fg(tint(palette().ok))
}

/// Body text inside assistant messages.
pub fn body_text() -> Style {
    Style::default().fg(tint(palette().text))
}

/// Heading style per level (1-6): deeper = quieter, always bold.
pub fn heading(level: u8) -> Style {
    match level {
        1 => Style::default()
            .fg(tint(palette().accent_strong))
            .add_modifier(Modifier::BOLD),
        2 => Style::default()
            .fg(tint(palette().accent))
            .add_modifier(Modifier::BOLD),
        _ => Style::default()
            .fg(tint(palette().border_accent))
            .add_modifier(Modifier::BOLD),
    }
}

/// Inline `code` chip: tinted background so it reads without color.
pub fn inline_code() -> Style {
    Style::default()
        .fg(tint(palette().accent))
        .bg(tint(palette().code_bg))
}

/// Markdown links: underlined so they don't rely on color alone.
pub fn link() -> Style {
    Style::default()
        .fg(tint(palette().gold))
        .add_modifier(Modifier::UNDERLINED)
}

/// Quote-bar prefix glyph color.
pub fn quote_bar() -> Style {
    Style::default().fg(tint(palette().border_accent))
}

/// Horizontal rule / table separator.
pub fn rule() -> Style {
    Style::default().fg(tint(palette().dim))
}

/// List bullet / task marker.
pub fn list_marker() -> Style {
    Style::default().fg(tint(palette().accent_strong))
}

/// Table cell separator.
pub fn table_border() -> Style {
    Style::default().fg(tint(palette().dim))
}

/// Table header row: bold and distinct from body rows.
pub fn table_header() -> Style {
    Style::default()
        .fg(tint(palette().accent_strong))
        .add_modifier(Modifier::BOLD)
}

/// Approval modal border: bold accent demands attention.
pub fn modal_border() -> Style {
    Style::default()
        .fg(tint(palette().accent_strong))
        .add_modifier(Modifier::BOLD)
}

/// Approval modal title: inverted accent chip.
pub fn modal_title() -> Style {
    Style::default()
        .fg(tint(palette().bg))
        .bg(tint(palette().accent_strong))
        .add_modifier(Modifier::BOLD)
}

/// Warning amber.
pub fn warn_text() -> Style {
    Style::default().fg(tint(palette().warn))
}

/// Reasoning/thinking blocks: dimmed and italic, visually distinct from answer.
pub fn reasoning_text() -> Style {
    Style::default()
        .fg(tint(palette().border_accent))
        .add_modifier(Modifier::ITALIC)
}

/// Label for thinking blocks.
pub fn reasoning_label() -> Style {
    Style::default()
        .fg(tint(palette().accent))
        .add_modifier(Modifier::BOLD | Modifier::ITALIC)
}

/// Gutter for thinking block body.
pub fn reasoning_gutter() -> Style {
    Style::default().fg(tint(palette().dim))
}

/// Follow pill: inverted accent chip.
pub fn pill() -> Style {
    Style::default()
        .fg(tint(palette().bg))
        .bg(tint(palette().accent))
        .add_modifier(Modifier::BOLD)
}

/// Attachment chip line.
pub fn chip() -> Style {
    Style::default().fg(tint(palette().border_accent))
}

/// Slash-palette selected row.
pub fn palette_selected() -> Style {
    Style::default()
        .fg(tint(palette().bg))
        .bg(tint(palette().accent))
        .add_modifier(Modifier::BOLD)
}

/// Mouse-selected text inside the transcript. Bold survives `NO_COLOR`,
/// so the selection never relies on color alone (Design Spec §8).
pub fn selection_text() -> Style {
    Style::default()
        .fg(tint(palette().bg))
        .bg(tint(palette().accent))
        .add_modifier(Modifier::BOLD)
}

/// Text cursor block inside the input pane.
pub fn cursor() -> Style {
    Style::default()
        .fg(tint(palette().bg))
        .bg(tint(palette().accent))
}
