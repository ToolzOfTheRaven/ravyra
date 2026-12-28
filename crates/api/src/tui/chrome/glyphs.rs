//! Terminal glyph sets: Unicode by default, ASCII fallback (design notes §8).
//!
//! No terminal exposes a standard way to query installed fonts, so "Nerd
//! Font detection" here is env-driven: `RAVYRA_GLYPHS=ascii|unicode` forces a
//! set, and auto mode falls back to ASCII for C/POSIX locales — the honest
//! signal that exotic glyphs usually render as tofu boxes.

use std::sync::atomic::{AtomicU8, Ordering};

const AUTO: u8 = 0;
const UNICODE: u8 = 1;
const ASCII: u8 = 2;
static MODE: AtomicU8 = AtomicU8::new(AUTO);

/// Resolve the glyph mode from the environment; call once at startup.
pub fn configure() {
    let mode = match std::env::var("RAVYRA_GLYPHS").ok().as_deref() {
        Some("ascii") => ASCII,
        Some("unicode") | Some("nerd") => UNICODE,
        _ => AUTO,
    };
    MODE.store(mode, Ordering::Relaxed);
}

/// True when decorative glyphs should degrade to plain ASCII.
fn ascii() -> bool {
    match MODE.load(Ordering::Relaxed) {
        ASCII => true,
        UNICODE => false,
        _ => {
            let locale = std::env::var("LC_ALL")
                .or_else(|_| std::env::var("LC_CTYPE"))
                .or_else(|_| std::env::var("LANG"))
                .unwrap_or_default();
            locale.starts_with("C") || locale.starts_with("POSIX")
        }
    }
}

/// Pick between the Unicode and ASCII variant of a glyph.
fn pick(unicode: &'static str, plain: &'static str) -> &'static str {
    if ascii() { plain } else { unicode }
}

/// Braille spinner symbols, phased by elapsed time so animation needs no
/// extra state (pure view, design notes §5).
const BRAILLE: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const SPIN_ASCII: [&str; 4] = ["|", "/", "-", "\\"];

/// Spinner frame for the status bar, derived from elapsed milliseconds.
pub fn spinner(elapsed_ms: u128) -> &'static str {
    if ascii() {
        SPIN_ASCII[(elapsed_ms / 100) as usize % SPIN_ASCII.len()]
    } else {
        BRAILLE[(elapsed_ms / 100) as usize % BRAILLE.len()]
    }
}

/// List bullet.
pub fn bullet() -> &'static str {
    pick("• ", "* ")
}

/// Completed task marker.
pub fn task_done() -> &'static str {
    pick("[✓] ", "[x] ")
}

/// Open task marker.
pub fn task_open() -> &'static str {
    "[ ] "
}

/// Quote-bar prefix.
pub fn quote_bar() -> &'static str {
    pick("▌ ", "| ")
}

/// Reasoning/thinking marker.
pub fn thinking() -> &'static str {
    pick("◌", "~")
}

/// Queued tool status glyph.
pub fn queued() -> &'static str {
    pick("◌", "o")
}

/// Running tool status glyph.
pub fn running() -> &'static str {
    pick("»", ">")
}

/// Successful tool status glyph.
pub fn ok() -> &'static str {
    pick("✓", "+")
}

/// Failed tool status glyph.
pub fn err() -> &'static str {
    pick("✗", "x")
}

/// Cancelled-turn glyph.
pub fn cancelled() -> &'static str {
    pick("⏹", "[x]")
}

/// Follow-pill arrow.
pub fn pill() -> &'static str {
    pick("↓", "v")
}

/// Attachment chip glyph (bracketed-paste became a chip, §7).
pub fn clip() -> &'static str {
    pick("⌲", "[attach]")
}

/// "Path copied to clipboard" note glyph.
pub fn copied() -> &'static str {
    pick("⎘", "copied:")
}

/// "Path link" note glyph.
pub fn link() -> &'static str {
    pick("⛓", "link:")
}

/// Identity mark for a specific theme, honoring the glyph mode.
///
/// `mark()` is this with the *current* theme; the picker needs the variant so
/// every row can show its own symbol.
pub fn mark_for(t: super::theme::ThemeName) -> &'static str {
    pick(t.symbol(), t.symbol_ascii())
}

/// Identity mark: the active theme's symbol (🍒 🦇 🌲 🐟 🍊), replacing the
/// old hardcoded heart. Every identity chip in the UI draws this, so switching
/// theme changes the mark everywhere at once.
///
/// Emoji occupy two display cells, so callers that measure a line must use
/// `UnicodeWidthStr`, not `chars().count()`.
pub fn mark() -> &'static str {
    mark_for(super::theme::current_theme())
}

/// Tool gear.
pub fn gear() -> &'static str {
    pick("⚙", "[tool]")
}

/// Framed-picture glyph for inline image label rows.
pub fn image() -> &'static str {
    pick("🖼", "[img]")
}

/// Palette hint arrow (up).
pub fn up() -> &'static str {
    pick("↑", "^")
}

/// Palette hint arrow (down).
pub fn down() -> &'static str {
    pick("↓", "v")
}

/// Queued-message glyph (hourglass) for the status bar.
pub fn queued_msg() -> &'static str {
    pick("◷", "queue:")
}

/// User-message marker glyph.
pub fn user_marker() -> &'static str {
    pick("▸", ">")
}

/// Horizontal rule segment for markdown rendering.
pub fn rule() -> &'static str {
    pick("─", "-")
}

/// User star — marks the user's messages and the input prompt.
pub fn star() -> &'static str {
    pick("★", "*")
}

/// Conversation scrollbar thumb (one display cell wide).
pub fn scrollbar_thumb() -> &'static str {
    pick("█", "#")
}

/// Conversation scrollbar track (one display cell wide).
pub fn scrollbar_track() -> &'static str {
    pick("│", "|")
}

/// Box-drawing set for tool-call cards (design example: ┌─ [TOOL: …] ─┐).
pub struct ToolBox {
    /// Top-left corner.
    pub top_left: &'static str,
    /// Horizontal border segment.
    pub horizontal: &'static str,
    /// Top-right corner.
    pub top_right: &'static str,
    /// Vertical side border.
    pub vertical: &'static str,
    /// Bottom-left corner.
    pub bottom_left: &'static str,
    /// Bottom-right corner.
    pub bottom_right: &'static str,
}

/// The tool-card border characters, ASCII-safe in fallback mode.
pub fn tool_box() -> ToolBox {
    if ascii() {
        ToolBox {
            top_left: "+",
            horizontal: "-",
            top_right: "+",
            vertical: "|",
            bottom_left: "+",
            bottom_right: "+",
        }
    } else {
        ToolBox {
            top_left: "┌",
            horizontal: "─",
            top_right: "┐",
            vertical: "│",
            bottom_left: "└",
            bottom_right: "┘",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::theme::ThemeName;
    use super::*;
    use unicode_width::UnicodeWidthStr;

    /// Every theme owns a distinct symbol, so the identity mark always says
    /// which theme is active. A duplicate would make two themes indistinguishable.
    #[test]
    fn each_theme_has_its_own_symbol() {
        let mut seen = std::collections::HashSet::new();
        for theme in ThemeName::ALL {
            let symbol = theme.symbol();
            assert!(
                seen.insert(symbol),
                "{} shares its symbol with another theme",
                theme.label()
            );
            assert!(!symbol.is_empty(), "{} has no symbol", theme.label());
        }
    }

    /// The emoji are double-width; the ASCII fallback is not. Callers that lay
    /// out a line must measure display width, so both forms are pinned here.
    #[test]
    fn symbols_are_wide_and_ascii_fallbacks_are_narrow() {
        for theme in ThemeName::ALL {
            assert_eq!(
                UnicodeWidthStr::width(theme.symbol()),
                2,
                "{} symbol is not double-width",
                theme.label()
            );
            assert!(
                theme.symbol_ascii().is_ascii(),
                "{} ascii fallback is not ascii",
                theme.label()
            );
        }
    }

    /// `mark()` is `mark_for()` with the current theme, so the identity chip and
    /// the picker can never disagree about what a theme's mark is.
    #[test]
    fn mark_matches_the_active_theme() {
        assert_eq!(mark(), mark_for(super::super::theme::current_theme()));
        for theme in ThemeName::ALL {
            assert!(
                mark_for(theme) == theme.symbol() || mark_for(theme) == theme.symbol_ascii(),
                "{} mark is neither its emoji nor its fallback",
                theme.label()
            );
        }
    }
}
