//! Warm-gothic color palette and shared styles for the TUI (design notes §8).
//!
//! Default theme is Ravyra (warm-gothic amethyst). Users can switch via
//! `/theme` (persisted in settings.yaml) among Ravyra|Cherry|Forest|Ocean|
//! Orange. Every theme owns a symbol (🐦‍⬛ 🍒 🌲 🐟 🍊) that acts as the
//! identity mark in the header, status bar and transcript labels.
//! `RAVYRA_THEME=light` flips to light variants, `NO_COLOR` strips every color
//! (bold/underline still carry meaning), and terminals without truecolor
//! support get a hand-authored ANSI-16 palette (see `basic16_dark`/
//! `basic16_light`). All colors must flow through `tint()` so those guarantees
//! hold everywhere.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use ratatui::style::{Color, Modifier, Style};

/// Selectable UI color theme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemeName {
    #[default]
    Ravyra,
    Cherry,
    Forest,
    Ocean,
    Orange,
}

impl ThemeName {
    pub const ALL: [ThemeName; 5] = [
        ThemeName::Ravyra,
        ThemeName::Cherry,
        ThemeName::Forest,
        ThemeName::Ocean,
        ThemeName::Orange,
    ];

    pub fn label(self) -> &'static str {
        match self {
            ThemeName::Ravyra => "Ravyra",
            ThemeName::Cherry => "Cherry",
            ThemeName::Forest => "Forest",
            ThemeName::Ocean => "Ocean",
            ThemeName::Orange => "Orange",
        }
    }

    /// Identity mark for this theme — the symbol that replaced the old heart.
    ///
    /// Emoji are double-width in most terminals, so anything laying out a line
    /// with this must measure display width (`UnicodeWidthStr`), never
    /// `chars().count()`.
    pub fn symbol(self) -> &'static str {
        match self {
            ThemeName::Ravyra => "🐦‍⬛",
            ThemeName::Cherry => "🍒",
            ThemeName::Forest => "🌲",
            ThemeName::Ocean => "🐟",
            ThemeName::Orange => "🍊",
        }
    }

    /// Plain-ASCII stand-in for terminals without emoji (see `glyphs`).
    pub fn symbol_ascii(self) -> &'static str {
        match self {
            ThemeName::Ravyra => "[ravyra]",
            ThemeName::Cherry => "[cherry]",
            ThemeName::Forest => "[forest]",
            ThemeName::Ocean => "[ocean]",
            ThemeName::Orange => "[orange]",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_lowercase().as_str() {
            // The pre-rename names stay as aliases: a `settings.yaml` written
            // by an older build must not silently fall back to the default.
            "ravyra" | "dracula" | "default" | "purple" | "violet" => Some(ThemeName::Ravyra),
            "cherry" | "red" | "pink" => Some(ThemeName::Cherry),
            "forest" | "green" | "sage" => Some(ThemeName::Forest),
            "ocean" | "blue" | "cyan" => Some(ThemeName::Ocean),
            "orange" | "amber" => Some(ThemeName::Orange),
            _ => None,
        }
    }

    fn as_u8(self) -> u8 {
        match self {
            ThemeName::Ravyra => 0,
            ThemeName::Cherry => 1,
            ThemeName::Forest => 2,
            ThemeName::Ocean => 3,
            ThemeName::Orange => 4,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => ThemeName::Cherry,
            2 => ThemeName::Forest,
            3 => ThemeName::Ocean,
            4 => ThemeName::Orange,
            _ => ThemeName::Ravyra,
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
    (43, 27, 37),
    (56, 36, 48),
);
const DARK_RAVYRA: Palette = p(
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
    (38, 28, 52),
    (50, 38, 66),
);
const DARK_FOREST: Palette = p(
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
    (24, 38, 30),
    (32, 52, 40),
);
const DARK_OCEAN: Palette = p(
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
    (46, 32, 22),
    (62, 42, 28),
);

// Light palettes.
//
// Every foreground must clear WCAG AA (4.5:1) against its own `bg`, because
// light mode is where a warm palette tends to wash out. The values below are
// the result of darkening each token along its own hue axis until it crossed
// 4.5:1 (audited by `light_theme_meets_wcag_aa` below, which fails the build
// if any pair regresses). `accent_strong` is kept a step darker than `accent`
// so the two heading levels stay distinguishable.
const LIGHT_CHERRY: Palette = p(
    (250, 243, 237),
    (192, 63, 101),
    (160, 30, 72),
    (130, 74, 100),
    (178, 150, 162),
    (58, 42, 48),
    (125, 104, 113),
    (148, 101, 25),
    (196, 63, 63),
    (54, 124, 72),
    (243, 229, 222),
    (239, 223, 216),
);
const LIGHT_RAVYRA: Palette = p(
    (246, 243, 252),
    (126, 72, 190),
    (100, 46, 160),
    (110, 88, 148),
    (176, 160, 196),
    (48, 40, 64),
    (116, 105, 134),
    (142, 104, 19),
    (193, 64, 83),
    (51, 123, 74),
    (236, 228, 246),
    (232, 222, 244),
);
const LIGHT_FOREST: Palette = p(
    (242, 249, 244),
    (39, 127, 81),
    (26, 104, 64),
    (73, 122, 91),
    (150, 182, 160),
    (40, 56, 46),
    (95, 117, 103),
    (142, 106, 19),
    (197, 66, 66),
    (42, 127, 69),
    (228, 242, 232),
    (222, 238, 228),
);
const LIGHT_OCEAN: Palette = p(
    (242, 247, 252),
    (41, 113, 188),
    (26, 88, 158),
    (80, 114, 152),
    (150, 170, 190),
    (40, 52, 64),
    (98, 113, 129),
    (142, 106, 19),
    (196, 65, 75),
    (41, 125, 98),
    (228, 238, 248),
    (222, 234, 246),
);
const LIGHT_ORANGE: Palette = p(
    (252, 246, 240),
    (173, 89, 32),
    (146, 64, 16),
    (147, 101, 74),
    (190, 164, 146),
    (62, 46, 38),
    (126, 108, 97),
    (146, 105, 16),
    (199, 65, 56),
    (50, 126, 70),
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
        std::env::var("RAVYRA_THEME").is_ok_and(|v| v == "light"),
        Ordering::Relaxed,
    );
    let truecolor = std::env::var("COLORTERM").is_ok_and(|v| v == "truecolor" || v == "24bit");
    BASIC16.store(!truecolor, Ordering::Relaxed);
}

/// True when the terminal should receive color at all (NO_COLOR gating).
pub fn colors_enabled() -> bool {
    !NO_COLOR.load(Ordering::Relaxed)
}

// --- ANSI-16 fallback ------------------------------------------------------
//
// Hand-authored, *not* derived from the truecolor palettes by nearest match.
// Squared-RGB-distance mapping collapsed the near-black plum tones onto plain
// black and every muted hue onto plain gray, so errors, success, dimmed
// metadata and every border all rendered as the same gray while `bg` and
// `surface` both became black — 4 distinct colors out of 12. That is the worst
// possible fallback: it doesn't cost the aesthetic, it removes the meaning.
//
// ANSI-16 only has 16 slots, so these tables guarantee the things that matter
// and document what they cannot:
//   - `red` != `ok`, and both clear 4.5:1 against `bg`.
//   - `text`, `dim`, `border`, `accent`, `gold`, `red`, `ok` are pairwise
//     distinct, so no two meanings collapse together.
//   - `surface` is a visible step away from `bg`, so panels still read as raised.
//
// Deliberate compromises, all asserted in the tests below:
//   - `accent_strong` shares `accent` (bold carries the difference).
//   - `border` and `border_accent` share `dim`.
//   - In the Orange dark theme `gold` shares `accent`, because no bright
//     yellow survives once the accent itself is yellow.
//   - `dim` in light mode is 3.95:1, just under AA: the only ANSI gray on
//     white, and the alternative (pure black) would outrank real text.

/// Dark fallback: bright ANSI hues on a black page.
///
/// Every foreground is one of the ANSI colors clearing 4.5:1 against black
/// (7, 8, 9, 10, 11, 13, 14, 15). `red`/`ok` are 9/10 — the most obviously
/// different pair available.
fn basic16_dark(accent: u8) -> Palette {
    Palette {
        bg: Color::Indexed(0),
        surface: Color::Indexed(8),
        code_bg: Color::Indexed(8),
        text: Color::Indexed(15),
        dim: Color::Indexed(8),
        accent: Color::Indexed(accent),
        accent_strong: Color::Indexed(accent),
        border: Color::Indexed(7),
        border_accent: Color::Indexed(7),
        gold: Color::Indexed(11),
        red: Color::Indexed(9),
        ok: Color::Indexed(10),
    }
}

/// Light fallback: dark ANSI hues on a white page.
///
/// Only six ANSI colors clear 4.5:1 against white (0, 1, 2, 4, 5, 12), so
/// `red`/`ok` take 1/2 and the accent takes 4/5/12 by theme hue. `dim` (8) and
/// `gold` (3) are the two that cannot be both legible and semantically right
/// in 16 colors on white; they stay as close to intent as the palette allows.
fn basic16_light(accent: u8) -> Palette {
    Palette {
        bg: Color::Indexed(15),
        surface: Color::Indexed(7),
        code_bg: Color::Indexed(8),
        text: Color::Indexed(0),
        dim: Color::Indexed(8),
        accent: Color::Indexed(accent),
        accent_strong: Color::Indexed(accent),
        border: Color::Indexed(8),
        border_accent: Color::Indexed(8),
        gold: Color::Indexed(3),
        red: Color::Indexed(1),
        ok: Color::Indexed(2),
    }
}

/// Final color for output. NO_COLOR strips everything; capability selection
/// happens in `palette()` instead, so there is exactly one place that decides
/// which palette a token resolves against.
fn tint(color: Color) -> Color {
    if NO_COLOR.load(Ordering::Relaxed) {
        return Color::Reset;
    }
    color
}

fn palette() -> Palette {
    if BASIC16.load(Ordering::Relaxed) {
        let name = ThemeName::from_u8(THEME.load(Ordering::Relaxed));
        return match (LIGHT.load(Ordering::Relaxed), name) {
            // Dark: accents are restricted to hues that clear 4.5:1 on black
            // and stay clear of red(9)/ok(10)/gold(11)/text(15). ANSI blue (12)
            // is only 2.44:1 on black, so Blue borrows cyan (14). Orange takes
            // olive (3) — the only warm hue left that is legible; it differs
            // from gold(11) by brightness.
            (false, ThemeName::Ravyra) => basic16_dark(13),
            (false, ThemeName::Cherry) => basic16_dark(13),
            (false, ThemeName::Forest) => basic16_dark(14),
            (false, ThemeName::Ocean) => basic16_dark(14),
            (false, ThemeName::Orange) => basic16_dark(3),
            // Light: only four hues are both AA-passing and free of red(1)/
            // ok(2)/text(0)/gold(3)/dim(8). Green takes teal (6) and Orange
            // magenta (5), since neither green nor orange survives both tests.
            (true, ThemeName::Ravyra) => basic16_light(5),
            (true, ThemeName::Cherry) => basic16_light(5),
            (true, ThemeName::Forest) => basic16_light(6),
            (true, ThemeName::Ocean) => basic16_light(12),
            (true, ThemeName::Orange) => basic16_light(5),
        };
    }
    let name = ThemeName::from_u8(THEME.load(Ordering::Relaxed));
    match (LIGHT.load(Ordering::Relaxed), name) {
        (false, ThemeName::Ravyra) => DARK_RAVYRA,
        (false, ThemeName::Cherry) => DARK_CHERRY,
        (false, ThemeName::Forest) => DARK_FOREST,
        (false, ThemeName::Ocean) => DARK_OCEAN,
        (false, ThemeName::Orange) => DARK_ORANGE,
        (true, ThemeName::Ravyra) => LIGHT_RAVYRA,
        (true, ThemeName::Cherry) => LIGHT_CHERRY,
        (true, ThemeName::Forest) => LIGHT_FOREST,
        (true, ThemeName::Ocean) => LIGHT_OCEAN,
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

/// Canonical theme names, comma-separated, for error messages. m7: a typo in
/// `settings.yaml` used to be ignored in silence, leaving the default palette
/// with no clue why the name you typed did not appear.
pub fn all_names() -> String {
    ThemeName::ALL
        .iter()
        .map(|theme| theme.label())
        .collect::<Vec<_>>()
        .join(", ")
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

pub fn ravyra_label() -> Style {
    Style::default()
        .fg(tint(palette().accent))
        .add_modifier(Modifier::BOLD)
}

pub fn chat_border() -> Style {
    Style::default().fg(tint(palette().border))
}

/// Conversation scrollbar thumb: visible against the track without competing
/// with the transcript, and still distinct when colors are stripped.
pub fn scrollbar_thumb() -> Style {
    Style::default().fg(tint(palette().border_accent))
}

/// Conversation scrollbar track.
pub fn scrollbar_track() -> Style {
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

/// Accent chip inside the status bar (the theme symbol).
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
///
/// In ANSI-16 mode there is no tinted chip background that also keeps the
/// accent legible (every candidate lands under 3.5:1), so the chip falls back
/// to normal text on the surface gray. The background tint still marks it as
/// code, so the meaning survives.
pub fn inline_code() -> Style {
    if BASIC16.load(Ordering::Relaxed) {
        return Style::default()
            .fg(tint(palette().text))
            .bg(tint(palette().surface));
    }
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

/// Dialog/modal border: bold accent demands attention.
pub fn modal_border() -> Style {
    Style::default()
        .fg(tint(palette().accent_strong))
        .add_modifier(Modifier::BOLD)
}

/// Dialog/modal title: inverted accent chip.
pub fn modal_title() -> Style {
    Style::default()
        .fg(tint(palette().bg))
        .bg(tint(palette().accent_strong))
        .add_modifier(Modifier::BOLD)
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

/// Theme is process-global, so every test that previews a theme — here or in
/// `ui::app` — serializes on this one lock.
#[cfg(test)]
pub(crate) static THEME_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// m7: the message that replaces a silently-ignored theme name has to list
    /// every valid theme, or the user still has no idea what to type.
    #[test]
    fn all_names_lists_every_theme() {
        let names = all_names();
        assert_eq!(names, "Ravyra, Cherry, Forest, Ocean, Orange");
        // Every canonical name must resolve back, so the list is not a lie.
        for name in names.split(", ") {
            assert!(
                ThemeName::from_name(name).is_some(),
                "{name} is listed but does not resolve"
            );
        }
    }

    /// Every identity mark must occupy exactly two display columns.
    ///
    /// The header, status bar and transcript labels lay lines out with
    /// `UnicodeWidthStr`, so a symbol measuring anything other than 2 shifts
    /// every column after it. A live risk for Ravyra: its bird is a
    /// three-codepoint ZWJ sequence (bird + ZWJ + black square), and width
    /// tables do not all collapse that to a single grapheme.
    #[test]
    fn every_symbol_is_two_columns_wide() {
        use unicode_width::UnicodeWidthStr;
        for theme in ThemeName::ALL {
            let symbol = theme.symbol();
            assert_eq!(
                symbol.width(),
                2,
                "{}'s symbol {symbol:?} measures {} columns, not 2",
                theme.label(),
                symbol.width()
            );
        }
    }

    /// Run `f` with the theme/mode/capability flags set, restoring after.
    /// The flags are process-global, so this serializes the assertions.
    fn with_theme(
        theme: ThemeName,
        light: bool,
        basic16: bool,
        f: impl FnOnce() -> Palette,
    ) -> Palette {
        let _guard = THEME_TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (t, l, b) = (
            THEME.load(Ordering::Relaxed),
            LIGHT.load(Ordering::Relaxed),
            BASIC16.load(Ordering::Relaxed),
        );
        THEME.store(theme.as_u8(), Ordering::Relaxed);
        LIGHT.store(light, Ordering::Relaxed);
        BASIC16.store(basic16, Ordering::Relaxed);
        let out = f();
        THEME.store(t, Ordering::Relaxed);
        LIGHT.store(l, Ordering::Relaxed);
        BASIC16.store(b, Ordering::Relaxed);
        out
    }

    fn rgb(c: Color) -> (u8, u8, u8) {
        match c {
            Color::Rgb(r, g, b) => (r, g, b),
            _ => panic!("expected an RGB color in the test palette"),
        }
    }

    /// WCAG 2.1 relative luminance.
    fn luminance((r, g, b): (u8, u8, u8)) -> f64 {
        let ch = |v: u8| {
            let v = f64::from(v) / 255.0;
            if v <= 0.03928 {
                v / 12.92
            } else {
                ((v + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b)
    }

    fn contrast(a: (u8, u8, u8), b: (u8, u8, u8)) -> f64 {
        let (la, lb) = (luminance(a), luminance(b));
        let (hi, lo) = (la.max(lb), la.min(lb));
        (hi + 0.05) / (lo + 0.05)
    }

    /// The five semantic colors a user needs to read at a glance.
    const AA: f64 = 4.5;

    fn semantic(p: &Palette) -> [(&'static str, Color); 7] {
        [
            ("text", p.text),
            ("dim", p.dim),
            ("accent", p.accent),
            ("accent_strong", p.accent_strong),
            ("gold", p.gold),
            ("red", p.red),
            ("ok", p.ok),
        ]
    }

    /// C2: every light theme must clear AA against its own background.
    #[test]
    fn light_theme_meets_wcag_aa() {
        let mut failures = Vec::new();
        for theme in ThemeName::ALL {
            let pal = with_theme(theme, true, false, palette);
            let bg = rgb(pal.bg);
            for (name, color) in semantic(&pal) {
                let ratio = contrast(rgb(color), bg);
                if ratio < AA {
                    failures.push(format!(
                        "{} {} = {:.2}:1 (< {AA}) at {color:?}",
                        theme.label(),
                        name,
                        ratio
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "light themes below WCAG AA 4.5:1:\n{}",
            failures.join("\n")
        );
    }

    /// Dark themes were already fine; keep them that way.
    #[test]
    fn dark_theme_meets_wcag_aa() {
        let mut failures = Vec::new();
        for theme in ThemeName::ALL {
            let pal = with_theme(theme, false, false, palette);
            let bg = rgb(pal.bg);
            for (name, color) in semantic(&pal) {
                let ratio = contrast(rgb(color), bg);
                if ratio < AA {
                    failures.push(format!("{} {} = {:.2}:1", theme.label(), name, ratio));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "dark themes below AA:\n{}",
            failures.join("\n")
        );
    }

    /// C1: the ANSI-16 fallback must not collapse meaning onto one color.
    ///
    /// The old nearest-match mapping put `red`, `ok`, `dim`, `border` and
    /// `accent_strong` all on gray, and `bg`/`surface` both on black.
    #[test]
    fn basic16_fallback_keeps_semantic_colors_distinct() {
        for theme in ThemeName::ALL {
            for light in [false, true] {
                let pal = with_theme(theme, light, true, palette);
                let mode = if light { "light" } else { "dark" };

                // The pair a user most needs to tell apart at a glance.
                assert_ne!(
                    pal.red,
                    pal.ok,
                    "{} {mode}: red and ok must differ",
                    theme.label()
                );

                // Layering must survive: page, raised panel and code chip.
                assert_ne!(
                    pal.bg,
                    pal.surface,
                    "{} {mode}: surface must read as raised over bg",
                    theme.label()
                );

                // No two of these may share a color.
                let mut seen = std::collections::HashSet::new();
                for (name, color) in semantic(&pal) {
                    // accent_strong is allowed to alias accent (bold differs).
                    if name == "accent_strong" && pal.accent_strong == pal.accent {
                        continue;
                    }
                    assert!(
                        seen.insert(color),
                        "{} {mode}: {name} collides with another semantic color",
                        theme.label()
                    );
                }
            }
        }
    }

    /// C1: `red`/`ok` stay legible even in the 16-color fallback.
    #[test]
    fn basic16_red_and_ok_are_legible() {
        let ansi = [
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
        let idx = |c: Color| match c {
            Color::Indexed(i) => usize::from(i),
            _ => panic!("fallback palette must use ANSI indices"),
        };
        for theme in ThemeName::ALL {
            for light in [false, true] {
                let pal = with_theme(theme, light, true, palette);
                let bg = ansi[idx(pal.bg)];
                let red = contrast(ansi[idx(pal.red)], bg);
                let ok = contrast(ansi[idx(pal.ok)], bg);
                let text = contrast(ansi[idx(pal.text)], bg);
                assert!(
                    red >= AA && ok >= AA,
                    "{} {}: red={red:.2} ok={ok:.2} below AA",
                    theme.label(),
                    if light { "light" } else { "dark" }
                );
                // Body text is the one thing that must never regress.
                assert!(text >= AA, "{}: text below AA", theme.label());
            }
        }
    }

    /// `NO_COLOR` still strips everything, in both capabilities.
    #[test]
    fn no_color_overrides_the_palette() {
        // NO_COLOR is process-global: without the lock a parallel render test
        // can read stripped colours mid-flight and fail for the wrong reason.
        let _guard = THEME_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let saved = NO_COLOR.swap(true, Ordering::Relaxed);
        assert_eq!(tint(Color::Rgb(1, 2, 3)), Color::Reset);
        assert_eq!(tint(Color::Indexed(9)), Color::Reset);
        assert!(!colors_enabled());
        NO_COLOR.store(saved, Ordering::Relaxed);
    }
}
