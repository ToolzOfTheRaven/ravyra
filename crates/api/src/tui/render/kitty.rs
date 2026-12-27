//! Kitty graphics protocol layer: renders tool-generated images inline in the
//! transcript on terminals that implement the protocol (Ghostty, kitty,
//! WezTerm). The TUI reserves placeholder rows in the chat Lines; this module
//! owns the terminal-absolute image layers anchored to those cells — transmit
//! (chunked APC), place at cell coordinates, delete off-screen placements,
//! and clean everything up on exit. Terminals without support get nothing:
//! the app renders a labeled text placeholder instead.
//!
//! Protocol facts verified against kitty's docs and graphics.c source:
//! - Transmit uses `a=t` (data only). `a=T` also displays the image at the
//!   current cursor — a stray full-size copy that destroyed the transcript.
//! - Every APC carries `q=2` (silent), so terminal acks never arrive on
//!   stdin and get parsed as key events (`;OK\i=…` garbage in the input).

use std::{
    collections::{HashMap, HashSet},
    io::{self, Write},
    sync::OnceLock,
};

use base64::Engine;

/// APC framing per the Kitty graphics protocol.
const APC_START: &str = "\x1b_G";
const APC_END: &str = "\x1b\\";
/// Binary bytes per transmit chunk (protocol limit is per-payload; 4 KiB is
/// comfortably under and keeps each APC small enough to never stall a write).
const CHUNK_BYTES: usize = 4096;
/// Hard cap on placeholder rows so one tall image cannot swallow the pane.
pub const MAX_PLACEHOLDER_ROWS: u16 = 60;
/// Fallback cell metrics when the terminal reports zeros (typical 1:2 mono).
const FALLBACK_CELL: (u16, u16) = (8, 16);

/// Source rectangle of an image placement, in pixels. `FULL` omits the crop
/// keys and displays the whole image; clipped placements select a slice so a
/// partially visible image keeps its scale instead of shrinking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageCrop {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

impl ImageCrop {
    /// Display the entire transmitted image (no x/y/w/h keys).
    pub const FULL: Self = Self {
        x: 0,
        y: 0,
        w: 0,
        h: 0,
    };
}

/// Where an image layer should sit on screen, in 0-based terminal cell
/// coordinates. Produced by the app each frame from the reserved placeholder
/// rows; `cols`/`rows` scale the image to that cell rect (the terminal
/// preserves aspect inside it) and `crop` selects the source pixels shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageAnchor {
    /// Tool-card id — doubles as the Kitty image id (unique per session).
    pub card_id: u64,
    /// Terminal row of the image's top-left cell (0-based).
    pub row: u16,
    /// Terminal column of the image's top-left cell (0-based).
    pub col: u16,
    /// Width of the cell rect the image scales to.
    pub cols: u16,
    /// Height of the cell rect the image scales to.
    pub rows: u16,
    /// Source pixels displayed inside that rect.
    pub crop: ImageCrop,
}

/// Whether this terminal can show inline images, resolved once per process
/// from the environment (never via stdin queries — protocol responses would
/// contaminate the TUI's input stream). `RAVYRA_INLINE_IMAGES=off|0|no` forces
/// off; tmux is excluded because it does not pass APC through by default.
pub fn inline_images_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(detect_inline_images)
}

fn detect_inline_images() -> bool {
    inline_images_from_env(|k| std::env::var(k).ok())
}

/// Pure core of detection so tests can drive it without touching the process
/// environment: `get` returns a variable's value if set.
fn inline_images_from_env(get: impl Fn(&str) -> Option<String>) -> bool {
    if let Some(v) = get("RAVYRA_INLINE_IMAGES") {
        return !matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "no");
    }
    if get("TMUX").is_some() {
        return false;
    }
    match get("TERM_PROGRAM") {
        Some(t) => matches!(t.as_str(), "ghostty" | "kitty" | "WezTerm"),
        None => get("KITTY_WINDOW_ID").is_some(),
    }
}

/// Cell metrics in pixels from `TIOCGWINSZ` on stdout; `(8, 16)` when the
/// terminal reports zeros. Cheap single syscall, safe to call per frame.
pub fn cell_size() -> (u16, u16) {
    #[cfg(unix)]
    {
        ioctl_cell_size().unwrap_or(FALLBACK_CELL)
    }
    #[cfg(not(unix))]
    {
        FALLBACK_CELL
    }
}

#[cfg(unix)]
fn ioctl_cell_size() -> Option<(u16, u16)> {
    let mut ws = libc::winsize {
        ws_row: 0,
        ws_col: 0,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: `ws` is a valid pointer for the ioctl's out-parameter; fd 1 is
    // the terminal the TUI draws to.
    let ok = unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) == 0 };
    if !ok || ws.ws_col == 0 || ws.ws_row == 0 || ws.ws_xpixel == 0 || ws.ws_ypixel == 0 {
        return None;
    }
    Some((
        (ws.ws_xpixel / ws.ws_col).max(1),
        (ws.ws_ypixel / ws.ws_row).max(1),
    ))
}

/// Cell rect an image of `img_w`x`img_h` pixels occupies, clamped to at most
/// `max_cols` columns (rows scale with the clamp so aspect is preserved) and
/// `MAX_PLACEHOLDER_ROWS` rows (both dimensions scale). Minimum 1x1.
pub fn cell_rect(img_w: u32, img_h: u32, cell_w: u16, cell_h: u16, max_cols: u16) -> (u16, u16) {
    let cell_w = cell_w.max(1) as u32;
    let cell_h = cell_h.max(1) as u32;
    let mut cols = img_w.div_ceil(cell_w).max(1) as u16;
    let mut rows = img_h.div_ceil(cell_h).max(1) as u16;
    if cols > max_cols && max_cols > 0 {
        rows = ((rows as u32 * max_cols as u32) / cols as u32).max(1) as u16;
        cols = max_cols;
    }
    if rows > MAX_PLACEHOLDER_ROWS {
        cols = ((cols as u32 * MAX_PLACEHOLDER_ROWS as u32) / rows as u32).max(1) as u16;
        rows = MAX_PLACEHOLDER_ROWS;
    }
    (cols, rows)
}

/// Escape sequences (pure, unit-tested): each returns the exact bytes to
/// write; row/col are 0-based screen coordinates, converted to the protocol's
/// 1-based CUP here. Transmit uses `a=t` (data only — `a=T` would additionally
/// display the image at the cursor, a stray full-size copy over the chat);
/// every command carries `q=2` so the terminal stays silent instead of acking
/// onto stdin.
pub fn transmit_chunk(image_id: u64, payload: &[u8], first: bool, last: bool) -> String {
    let mut keys = format!("a=t,i={image_id},q=2,m={}", if last { 0 } else { 1 });
    if first {
        // f=100 = PNG; only the first chunk declares the format.
        keys = format!("a=t,f=100,i={image_id},q=2,m={}", if last { 0 } else { 1 });
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(payload);
    format!("{APC_START}{keys};{b64}{APC_END}")
}

/// Place (or re-place, which replaces without flicker) image `image_id` at
/// the cell rect, showing only `crop` from the source image. CUP first because
/// the protocol places at the current cursor; `C=1` keeps the cursor untouched
/// so ratatui's diffing stays valid. `q=2` silences the placement ack — without
/// it Ghostty writes `ESC_Gi=…,p=…;OK ESC\` onto stdin, which crossterm reads
/// as key events.
pub fn place(image_id: u64, row: u16, col: u16, cols: u16, rows: u16, crop: ImageCrop) -> String {
    let cup = format!("\x1b[{};{}H", row as u32 + 1, col as u32 + 1);
    let crop_keys = if crop == ImageCrop::FULL {
        String::new()
    } else {
        format!(",x={},y={},w={},h={}", crop.x, crop.y, crop.w, crop.h)
    };
    format!("{cup}{APC_START}a=p,i={image_id},q=2,p=1{crop_keys},c={cols},r={rows},C=1{APC_END}")
}

/// Delete one placement, keeping the image data in the terminal for a later
/// re-place (scrolling back into view).
pub fn delete_placement(image_id: u64) -> String {
    format!("{APC_START}a=d,d=i,i={image_id},q=2,p=1{APC_END}")
}

/// Delete every visible placement (exit path; the terminal tears down anyway).
pub fn delete_all() -> String {
    format!("{APC_START}a=d,q=2{APC_END}")
}

/// Per-session image layer state: which images were registered/transmitted
/// and which placements are currently on screen.
pub struct Graphics {
    enabled: bool,
    /// Registered PNG bytes not yet transmitted (freed once sent — the
    /// terminal keeps the data for re-placement until it is freed).
    pending: HashMap<u64, Vec<u8>>,
    transmitted: HashSet<u64>,
    /// card_id -> last placed anchor; drives the place/delete diff. Full
    /// anchors are tracked so a moved, resized or differently cropped image
    /// re-places instead of leaving a stale layer overlapping the UI.
    placed: HashMap<u64, ImageAnchor>,
    /// Guards against a double delete-all (explicit cleanup + Drop on unwind).
    cleaned: bool,
}

/// Best-effort layer teardown on unwind (the panic path): the explicit
/// cleanup in `run_tui` covers normal exit; this covers the panic hook
/// unwinding `run_tui`'s frame. Both are guarded, so at most one
/// delete-all is ever emitted.
impl Drop for Graphics {
    fn drop(&mut self) {
        self.cleanup();
    }
}

impl Graphics {
    /// New manager; `enabled` reflects terminal capability.
    pub fn new() -> Self {
        Graphics {
            enabled: inline_images_supported(),
            pending: HashMap::new(),
            transmitted: HashSet::new(),
            placed: HashMap::new(),
            cleaned: false,
        }
    }

    /// Whether this process will emit image layers at all.
    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Cache the PNG for a card so the first visible sync can transmit it.
    pub fn register(&mut self, card_id: u64, png: Vec<u8>) {
        self.pending.insert(card_id, png);
    }

    /// Sync layers to the anchor list (visible images only — the app filters
    /// by viewport): transmit newly registered images, place/move every
    /// anchor whose position changed, delete placements that disappeared.
    pub fn sync(&mut self, anchors: &[ImageAnchor]) {
        let stdout = io::stdout();
        let mut out = stdout.lock();
        if let Err(e) = self.sync_to(anchors, &mut out) {
            // A dead stdout must never take the TUI down; degrade to text.
            // m2: routed through the sink — this runs from the render loop, so
            // stderr would write into the frame being drawn.
            ravyra_infrastructure::notify::note(format!("ravyra: inline image write failed: {e}"));
            self.enabled = false;
        }
    }

    /// Testable core of `sync` against any writer.
    pub fn sync_to(&mut self, anchors: &[ImageAnchor], out: &mut impl Write) -> io::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let mut buf: Vec<u8> = Vec::new();
        for anchor in anchors {
            self.ensure_transmitted(anchor.card_id, &mut buf)?;
            if !self.transmitted.contains(&anchor.card_id) {
                // Never registered (e.g. restored session) — nothing to show.
                continue;
            }
            if self.placed.get(&anchor.card_id).copied() != Some(*anchor) {
                write!(
                    buf,
                    "{}",
                    place(
                        anchor.card_id,
                        anchor.row,
                        anchor.col,
                        anchor.cols,
                        anchor.rows,
                        anchor.crop,
                    )
                )?;
                self.placed.insert(anchor.card_id, *anchor);
            }
        }
        self.delete_missing(anchors, &mut buf)?;
        if !buf.is_empty() {
            // Save/restore cursor around raw CUP+APC writes so ratatui's
            // cursor tracking is not desynced (which can corrupt frame state).
            out.write_all(b"\x1b7")?;
            out.write_all(&buf)?;
            out.write_all(b"\x1b8")?;
            out.flush()?;
        }
        Ok(())
    }

    /// Delete all on exit: every visible placement goes, state resets.
    /// No-op when the terminal lacks support — nothing was ever emitted.
    pub fn cleanup(&mut self) {
        if !self.enabled || self.cleaned {
            return;
        }
        self.cleaned = true;
        let stdout = io::stdout();
        let mut out = stdout.lock();
        let _ = out.write_all(b"\x1b7");
        let _ = write!(out, "{}", delete_all());
        let _ = out.write_all(b"\x1b8");
        let _ = out.flush();
        self.placed.clear();
        self.transmitted.clear();
        self.pending.clear();
    }

    /// Transmit a registered image in chunks (no-op when unregistered or
    /// already sent — the terminal keeps the data for re-placement).
    fn ensure_transmitted(&mut self, card_id: u64, out: &mut impl Write) -> io::Result<()> {
        if self.transmitted.contains(&card_id) {
            return Ok(());
        }
        let Some(png) = self.pending.remove(&card_id) else {
            return Ok(());
        };
        if png.is_empty() {
            return Ok(());
        }
        let chunks = png.chunks(CHUNK_BYTES);
        let last_idx = png.len().div_ceil(CHUNK_BYTES) - 1;
        for (i, chunk) in chunks.enumerate() {
            write!(
                out,
                "{}",
                transmit_chunk(card_id, chunk, i == 0, i == last_idx)
            )?;
        }
        self.transmitted.insert(card_id);
        Ok(())
    }

    /// Delete placements for card ids absent from the visible anchor list.
    fn delete_missing(&mut self, anchors: &[ImageAnchor], out: &mut impl Write) -> io::Result<()> {
        let gone: Vec<u64> = self
            .placed
            .keys()
            .filter(|id| !anchors.iter().any(|a| a.card_id == **id))
            .copied()
            .collect();
        for id in gone {
            write!(out, "{}", delete_placement(id))?;
            self.placed.remove(&id);
        }
        Ok(())
    }
}

impl Default for Graphics {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_with(pairs: &[(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(&'static str, String)> =
            pairs.iter().map(|(k, v)| (*k, v.to_string())).collect();
        move |key: &str| {
            owned
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn ghostty_and_kitty_term_programs_are_supported() {
        assert!(inline_images_from_env(env_with(&[(
            "TERM_PROGRAM",
            "ghostty"
        )])));
        assert!(inline_images_from_env(env_with(&[(
            "TERM_PROGRAM",
            "kitty"
        )])));
        assert!(inline_images_from_env(env_with(&[(
            "TERM_PROGRAM",
            "WezTerm"
        )])));
    }

    #[test]
    fn unknown_terminal_without_kitty_id_is_unsupported() {
        assert!(!inline_images_from_env(env_with(&[(
            "TERM_PROGRAM",
            "apple_terminal"
        )])));
        assert!(!inline_images_from_env(|_: &str| None));
        assert!(inline_images_from_env(env_with(&[(
            "KITTY_WINDOW_ID",
            "1"
        )])));
    }

    #[test]
    fn tmux_disables_and_explicit_override_wins() {
        assert!(!inline_images_from_env(env_with(&[
            ("TERM_PROGRAM", "ghostty"),
            ("TMUX", "/tmp/tmux-0/default,1,0"),
        ])));
        // Override on a non-kitty terminal: still on.
        assert!(inline_images_from_env(env_with(&[
            ("TERM_PROGRAM", "apple_terminal"),
            ("RAVYRA_INLINE_IMAGES", "on"),
        ])));
        // Override off on kitty: off.
        assert!(!inline_images_from_env(env_with(&[
            ("TERM_PROGRAM", "kitty"),
            ("RAVYRA_INLINE_IMAGES", "off"),
        ])));
    }

    #[test]
    fn transmit_chunk_declares_format_only_on_first_and_marks_last() {
        let first = transmit_chunk(7, &[1, 2, 3], true, false);
        // a=t, never a=T — transmit must not display at the cursor.
        assert!(first.starts_with("\x1b_Ga=t,f=100,i=7,q=2,m=1;"));
        assert!(first.ends_with("\x1b\\"));
        let last = transmit_chunk(7, &[1, 2, 3], false, true);
        assert!(last.starts_with("\x1b_Ga=t,i=7,q=2,m=0;"));
        let single = transmit_chunk(7, &[1], true, true);
        assert!(single.contains("m=0"));
        assert!(single.contains("f=100"));
    }

    #[test]
    fn chunked_payloads_concatenate_to_the_whole_image() {
        let png: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let mut bytes = Vec::new();
        let last_idx = png.len().div_ceil(CHUNK_BYTES) - 1;
        for (i, chunk) in png.chunks(CHUNK_BYTES).enumerate() {
            let apc = transmit_chunk(3, chunk, i == 0, i == last_idx);
            let body = apc.trim_start_matches(APC_START).trim_end_matches(APC_END);
            let (_, b64) = body.split_once(';').unwrap();
            bytes.extend(
                base64::engine::general_purpose::STANDARD
                    .decode(b64)
                    .unwrap(),
            );
        }
        assert_eq!(bytes, png);
        assert_eq!(last_idx, 2); // 10000 bytes -> 3 chunks
    }

    #[test]
    fn place_uses_one_based_cup_and_cursor_policy() {
        let seq = place(9, 12, 3, 40, 10, ImageCrop::FULL);
        assert!(seq.starts_with("\x1b[13;4H")); // row/col + 1
        assert!(seq.contains("a=p,i=9,q=2,p=1,c=40,r=10,C=1"));
        assert!(!seq.contains(",x=")); // FULL sends no crop keys
    }

    #[test]
    fn place_emits_source_crop_for_partially_visible_images() {
        let crop = ImageCrop {
            x: 0,
            y: 40,
            w: 160,
            h: 20,
        };
        let seq = place(9, 12, 3, 40, 5, crop);
        assert!(seq.contains(",x=0,y=40,w=160,h=20,c=40,r=5,C=1"));
    }

    #[test]
    fn delete_sequences_match_protocol_syntax() {
        assert_eq!(delete_placement(4), "\x1b_Ga=d,d=i,i=4,q=2,p=1\x1b\\");
        assert_eq!(delete_all(), "\x1b_Ga=d,q=2\x1b\\");
    }

    #[test]
    fn cell_rect_scales_to_pixels_and_clamps() {
        // 800x600 image, 10x20 cells -> 80x30 cells, unclamped.
        assert_eq!(cell_rect(800, 600, 10, 20, 100), (80, 30));
        // Narrow pane clamps cols and scales rows to keep aspect.
        assert_eq!(cell_rect(800, 600, 10, 20, 40), (40, 15));
        // Very tall image hits the row cap and scales cols down.
        let (cols, rows) = cell_rect(100, 4000, 10, 20, 1000);
        assert_eq!(rows, MAX_PLACEHOLDER_ROWS);
        assert!((1..1000).contains(&cols));
        // Tiny images still get at least one cell each way.
        assert_eq!(cell_rect(1, 1, 10, 20, 80), (1, 1));
    }

    #[test]
    fn sync_places_transmits_and_prunes_against_mock_writer() {
        let mut g = Graphics {
            enabled: true,
            pending: HashMap::new(),
            transmitted: HashSet::new(),
            placed: HashMap::new(),
            // Mock-writer tests must not let Drop's teardown emit delete-all
            // to the real stdout (protocol garbage in the test log).
            cleaned: true,
        };
        g.register(5, vec![9, 8, 7]);
        let anchors = [ImageAnchor {
            card_id: 5,
            row: 10,
            col: 2,
            cols: 30,
            rows: 8,
            crop: ImageCrop::FULL,
        }];
        let mut out = Vec::new();
        g.sync_to(&anchors, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        // Transmitted once (f=100, single chunk m=0), then placed.
        assert!(text.contains("a=t,f=100,i=5,q=2,m=0;"));
        assert!(text.contains("\x1b[11;3H"));
        assert!(text.contains("a=p,i=5,q=2,p=1,c=30,r=8,C=1"));
        // Regression guard for the double-image/destroyed-TUI bug: transmit
        // must never use the display action a=T (stray cursor copy).
        assert!(!text.contains("a=T"));
        // Second sync at the same position writes nothing new.
        let mut out2 = Vec::new();
        g.sync_to(&anchors, &mut out2).unwrap();
        assert!(out2.is_empty());
        // Moved anchor re-places; vanished anchor is deleted.
        let moved = [ImageAnchor {
            card_id: 5,
            row: 20,
            col: 2,
            cols: 30,
            rows: 8,
            crop: ImageCrop::FULL,
        }];
        let mut out3 = Vec::new();
        g.sync_to(&moved, &mut out3).unwrap();
        assert!(String::from_utf8(out3).unwrap().contains("\x1b[21;3H"));
        // Same row/cols but a different visible slice (scrolling part of the
        // image into view) must re-place with crop keys — never a stale layer.
        let cropped = [ImageAnchor {
            card_id: 5,
            row: moved[0].row,
            col: moved[0].col,
            cols: moved[0].cols,
            rows: 4,
            crop: ImageCrop {
                x: 0,
                y: 40,
                w: 160,
                h: 20,
            },
        }];
        let mut out4 = Vec::new();
        g.sync_to(&cropped, &mut out4).unwrap();
        assert!(
            String::from_utf8(out4)
                .unwrap()
                .contains(",x=0,y=40,w=160,h=20,c=30,r=4,C=1")
        );
        let mut out5 = Vec::new();
        g.sync_to(&[], &mut out5).unwrap();
        assert!(
            String::from_utf8(out5)
                .unwrap()
                .contains("a=d,d=i,i=5,q=2,p=1")
        );
    }

    #[test]
    fn unregistered_cards_are_never_placed() {
        let mut g = Graphics {
            enabled: true,
            pending: HashMap::new(),
            transmitted: HashSet::new(),
            placed: HashMap::new(),
            cleaned: true, // mock writer: no Drop teardown to the real stdout
        };
        let anchors = [ImageAnchor {
            card_id: 99,
            row: 1,
            col: 1,
            cols: 10,
            rows: 5,
            crop: ImageCrop::FULL,
        }];
        let mut out = Vec::new();
        g.sync_to(&anchors, &mut out).unwrap();
        assert!(out.is_empty());
    }
}
