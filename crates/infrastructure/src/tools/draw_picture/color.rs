//! Colors, palettes, the pixel font, and small math helpers for `draw_picture`.
//!
//! Everything here is shared by the raster engine and the action dispatcher.
//! The color model is a plain `[r, g, b, a]` byte tuple — the same shape the
//! TypeScript extension uses — so hex strings, named colors and palette keys
//! all resolve through one function.

use std::collections::BTreeMap;

/// RGBA color with 8 bits per channel.
pub type Rgba = [u8; 4];

/// Axis-aligned integer rectangle (top-left origin, `w`/`h` positive).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Alpha compositing mode applied by every paint operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlendMode {
    Normal,
    Replace,
    Multiply,
    Screen,
    Overlay,
    Add,
    Subtract,
    Darken,
    Lighten,
}

impl BlendMode {
    /// Parse a blend name, failing with the full valid set as a remedy.
    pub fn parse(value: Option<&serde_json::Value>) -> anyhow::Result<Self> {
        let Some(value) = value else {
            return Ok(Self::Normal);
        };
        // `blend: true` (the old boolean flag) means normal compositing.
        let name = match value {
            serde_json::Value::Bool(_) => "normal".to_string(),
            serde_json::Value::String(name) => name.trim().to_ascii_lowercase(),
            other => anyhow::bail!(
                "blend must be one of {}, got {other}",
                Self::all_names().join("|")
            ),
        };
        match name.as_str() {
            "normal" => Ok(Self::Normal),
            "replace" => Ok(Self::Replace),
            "multiply" => Ok(Self::Multiply),
            "screen" => Ok(Self::Screen),
            "overlay" => Ok(Self::Overlay),
            "add" => Ok(Self::Add),
            "subtract" => Ok(Self::Subtract),
            "darken" => Ok(Self::Darken),
            "lighten" => Ok(Self::Lighten),
            _ => anyhow::bail!(
                "blend must be one of {}, got '{name}'",
                Self::all_names().join("|")
            ),
        }
    }

    /// All accepted names, in display order.
    pub fn all_names() -> &'static [&'static str] {
        &[
            "normal", "replace", "multiply", "screen", "overlay", "add", "subtract", "darken",
            "lighten",
        ]
    }
}

/// Mirroring applied to every pixel painted on the canvas.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Symmetry {
    Off,
    X,
    Y,
    Xy,
}

impl Symmetry {
    /// Parse a symmetry mode; the error lists the four accepted values.
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self::Off),
            "x" => Ok(Self::X),
            "y" => Ok(Self::Y),
            "xy" => Ok(Self::Xy),
            other => anyhow::bail!(
                "symmetry mode must be one of off|x|y|xy, got '{other}' — \
                 pass mode=off to turn mirroring off"
            ),
        }
    }

    /// Stable name for persistence and status output.
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::X => "x",
            Self::Y => "y",
            Self::Xy => "xy",
        }
    }
}

/// Named colors — deliberately broad so the model rarely needs to invent hex.
static NAMED_COLORS: &[(&str, Rgba)] = &[
    ("black", [0, 0, 0, 255]),
    ("white", [255, 255, 255, 255]),
    ("red", [224, 36, 36, 255]),
    ("green", [34, 177, 76, 255]),
    ("blue", [29, 94, 224, 255]),
    ("yellow", [250, 204, 21, 255]),
    ("cyan", [59, 195, 224, 255]),
    ("magenta", [219, 39, 119, 255]),
    ("orange", [249, 115, 22, 255]),
    ("pink", [236, 72, 153, 255]),
    ("purple", [147, 51, 234, 255]),
    ("brown", [139, 69, 19, 255]),
    ("gray", [128, 128, 128, 255]),
    ("grey", [128, 128, 128, 255]),
    ("darkgray", [64, 64, 64, 255]),
    ("lightgray", [192, 192, 192, 255]),
    ("darkred", [127, 29, 29, 255]),
    ("darkgreen", [20, 83, 45, 255]),
    ("darkblue", [30, 58, 138, 255]),
    ("skin", [255, 213, 170, 255]),
    ("transparent", [0, 0, 0, 0]),
    ("navy", [24, 38, 84, 255]),
    ("teal", [0, 128, 128, 255]),
    ("lime", [130, 200, 40, 255]),
    ("olive", [110, 110, 40, 255]),
    ("maroon", [110, 20, 40, 255]),
    ("gold", [230, 180, 40, 255]),
    ("silver", [192, 192, 200, 255]),
    ("violet", [150, 80, 220, 255]),
    ("sky", [110, 190, 240, 255]),
    ("salmon", [240, 128, 110, 255]),
    ("tan", [210, 180, 140, 255]),
    ("beige", [235, 225, 200, 255]),
    ("crimson", [190, 20, 50, 255]),
    ("coral", [245, 130, 100, 255]),
    ("mint", [150, 230, 190, 255]),
    ("lavender", [200, 180, 240, 255]),
    ("charcoal", [40, 40, 48, 255]),
    ("cream", [250, 245, 220, 255]),
    ("steel", [110, 130, 150, 255]),
    ("rust", [160, 70, 30, 255]),
    ("sand", [220, 200, 160, 255]),
    ("forest", [30, 110, 60, 255]),
    ("ocean", [30, 110, 160, 255]),
    ("night", [20, 20, 35, 255]),
    ("ink", [15, 15, 20, 255]),
    ("blood", [140, 15, 15, 255]),
    ("ivory", [255, 250, 235, 255]),
    ("peach", [250, 200, 170, 255]),
    ("moss", [90, 120, 50, 255]),
    ("slate", [80, 90, 105, 255]),
];

/// Parse `#rgb`, `#rgba`, `#rrggbb`, `#rrggbbaa` or a named color.
///
/// Returns `None` for anything else, so callers can add the palette lookup
/// and a single combined remedy.
pub fn parse_color(input: &str) -> Option<Rgba> {
    let trimmed = input.trim();
    let lowered = trimmed.to_ascii_lowercase();
    if let Some((_, color)) = NAMED_COLORS.iter().find(|(name, _)| *name == lowered) {
        return Some(*color);
    }
    let hex = lowered.strip_prefix('#').unwrap_or(&lowered);
    if hex.len() == 3 || hex.len() == 4 {
        let digits: Option<Vec<u8>> = hex
            .bytes()
            .map(|b| (b as char).to_digit(16).map(|d| d as u8 * 17))
            .collect();
        let digits = digits?;
        return Some([
            digits[0],
            digits[1],
            digits[2],
            digits.get(3).copied().unwrap_or(255),
        ]);
    }
    if hex.len() != 6 && hex.len() != 8 {
        return None;
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some([
        bytes[0],
        bytes[1],
        bytes[2],
        bytes.get(3).copied().unwrap_or(255),
    ])
}

/// `#rrggbb` (alpha omitted when opaque).
pub fn format_color(color: Rgba) -> String {
    format!("#{:02x}{:02x}{:02x}", color[0], color[1], color[2])
}

/// `#rrggbb` plus alpha when the color is not fully opaque.
pub fn format_color_full(color: Rgba) -> String {
    if color[3] == 255 {
        format_color(color)
    } else {
        format!("{}{:02x}", format_color(color), color[3])
    }
}

/// Stable key used by histograms and the ASCII preview's symbol table.
pub fn color_key(color: Rgba) -> String {
    format!("{},{},{},{}", color[0], color[1], color[2], color[3])
}

/// Coherent starter palettes for sprites and illustrations.
pub static PALETTE_PRESETS: &[(&str, &[(&str, &str)])] = &[
    (
        "db16",
        &[
            ("c0", "#140c1c"),
            ("c1", "#442434"),
            ("c2", "#30346d"),
            ("c3", "#4e4a4e"),
            ("c4", "#854c30"),
            ("c5", "#346524"),
            ("c6", "#d04648"),
            ("c7", "#757161"),
            ("c8", "#597dce"),
            ("c9", "#d27d2c"),
            ("c10", "#8595a1"),
            ("c11", "#6dc2ca"),
            ("c12", "#dad45e"),
            ("c13", "#deeed6"),
            ("c14", "#d2aa99"),
            ("c15", "#6daa2c"),
        ],
    ),
    (
        "pico8",
        &[
            ("p0", "#000000"),
            ("p1", "#1d2b53"),
            ("p2", "#7e2553"),
            ("p3", "#008751"),
            ("p4", "#ab5236"),
            ("p5", "#5f574f"),
            ("p6", "#c2c3c7"),
            ("p7", "#fff1e8"),
            ("p8", "#ff004d"),
            ("p9", "#ffa300"),
            ("p10", "#ffec27"),
            ("p11", "#00e436"),
            ("p12", "#29adff"),
            ("p13", "#83769c"),
            ("p14", "#ff77a8"),
            ("p15", "#ffccaa"),
        ],
    ),
    (
        "gameboy",
        &[
            ("g0", "#0f380f"),
            ("g1", "#306230"),
            ("g2", "#8bac0f"),
            ("g3", "#9bbc0f"),
        ],
    ),
];

/// Look up a palette preset by name.
pub fn palette_preset(name: &str) -> Option<&'static [(&'static str, &'static str)]> {
    PALETTE_PRESETS
        .iter()
        .find(|(preset, _)| *preset == name)
        .map(|(_, colors)| *colors)
}

/// Palette names of every preset, for error remedies.
pub fn preset_names() -> Vec<&'static str> {
    PALETTE_PRESETS.iter().map(|(name, _)| *name).collect()
}

/// 3x5 pixel font glyphs, top row first; `/` separates rows.
static PIXEL_FONT: &[(&str, &str)] = &[
    (" ", "000/000/000/000/000"),
    ("A", "111/101/111/101/101"),
    ("B", "110/101/110/101/110"),
    ("C", "111/100/100/100/111"),
    ("D", "110/101/101/101/110"),
    ("E", "111/100/110/100/111"),
    ("F", "111/100/110/100/100"),
    ("G", "111/100/101/101/111"),
    ("H", "101/101/111/101/101"),
    ("I", "111/010/010/010/111"),
    ("J", "001/001/001/101/010"),
    ("K", "101/101/110/101/101"),
    ("L", "100/100/100/100/111"),
    ("M", "101/111/101/101/101"),
    ("N", "101/111/111/101/101"),
    ("O", "111/101/101/101/111"),
    ("P", "110/101/110/100/100"),
    ("Q", "111/101/101/111/001"),
    ("R", "110/101/110/101/101"),
    ("S", "111/100/111/001/111"),
    ("T", "111/010/010/010/010"),
    ("U", "101/101/101/101/111"),
    ("V", "101/101/101/101/010"),
    ("W", "101/101/101/111/101"),
    ("X", "101/101/010/101/101"),
    ("Y", "101/101/010/010/010"),
    ("Z", "111/001/010/100/111"),
    ("0", "111/101/101/101/111"),
    ("1", "010/110/010/010/111"),
    ("2", "111/001/111/100/111"),
    ("3", "111/001/111/001/111"),
    ("4", "101/101/111/001/001"),
    ("5", "111/100/111/001/111"),
    ("6", "111/100/111/101/111"),
    ("7", "111/001/010/010/010"),
    ("8", "111/101/111/101/111"),
    ("9", "111/101/111/001/111"),
    (".", "000/000/000/000/010"),
    (",", "000/000/000/010/100"),
    ("!", "010/010/010/000/010"),
    ("?", "110/001/010/000/010"),
    (":", "000/010/000/010/000"),
    ("-", "000/000/111/000/000"),
    ("_", "000/000/000/000/111"),
    ("+", "000/010/111/010/000"),
    ("/", "001/001/010/100/100"),
    ("'", "010/010/000/000/000"),
    ("\"", "101/101/000/000/000"),
    ("(", "001/010/010/010/001"),
    (")", "100/010/010/010/100"),
    ("<", "001/010/100/010/001"),
    (">", "100/010/001/010/100"),
    ("=", "000/111/000/111/000"),
    ("#", "101/111/101/111/101"),
    ("*", "101/010/111/010/101"),
    ("%", "101/001/010/100/101"),
    ("&", "010/101/010/101/011"),
    ("@", "011/101/111/100/011"),
];

/// Glyph rows for one uppercase character, or `None` when unsupported.
pub fn glyph(character: char) -> Option<&'static str> {
    let mut buf = [0u8; 4];
    let text = character.to_uppercase().collect::<String>();
    let first = text.chars().next()?;
    let needle = first.encode_utf8(&mut buf);
    PIXEL_FONT
        .iter()
        .find(|(key, _)| *key == needle)
        .map(|(_, rows)| *rows)
}

/// Deterministic PRNG (mulberry32) so seeded noise is reproducible.
pub fn mulberry32(seed: u32) -> impl FnMut() -> f64 {
    let mut state = seed;
    move || {
        state = state.wrapping_add(0x6d2b79f5);
        let mut t = state;
        t = (t ^ (t >> 15)).wrapping_mul(t | 1);
        t ^= t.wrapping_add((t ^ (t >> 7)).wrapping_mul(t | 61));
        ((t ^ (t >> 14)) as f64) / 4294967296.0
    }
}

/// Clamp `value` into `[min, max]`.
pub fn clamp(value: f64, min: f64, max: f64) -> f64 {
    if value < min {
        min
    } else if value > max {
        max
    } else {
        value
    }
}

/// Clamp and round to the nearest integer.
pub fn clamp_int(value: f64, min: i32, max: i32) -> i32 {
    (clamp(value, min as f64, max as f64)).round() as i32
}

/// Clamp a region into the canvas, keeping at least one pixel in each axis.
pub fn clamp_rect(rect: Rect, width: usize, height: usize) -> Rect {
    let x = clamp_int(rect.x as f64, 0, (width.saturating_sub(1)) as i32);
    let y = clamp_int(rect.y as f64, 0, (height.saturating_sub(1)) as i32);
    Rect {
        x,
        y,
        w: clamp_int(rect.w as f64, 1, (width as i32).saturating_sub(x)),
        h: clamp_int(rect.h as f64, 1, (height as i32).saturating_sub(y)),
    }
}

/// Euclidean distance from a point to a line segment.
pub fn distance_to_segment(px: f64, py: f64, ax: f64, ay: f64, bx: f64, by: f64) -> f64 {
    let dx = bx - ax;
    let dy = by - ay;
    let length_sq = dx * dx + dy * dy;
    if length_sq <= 1e-9 {
        return (px - ax).hypot(py - ay);
    }
    let t = clamp(((px - ax) * dx + (py - ay) * dy) / length_sq, 0.0, 1.0);
    (px - (ax + t * dx)).hypot(py - (ay + t * dy))
}

/// Axis-aligned bounding box of a point list (width/height are spans, not counts).
pub fn points_bbox(points: &[[f64; 2]]) -> Rect {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for [x, y] in points {
        min_x = min_x.min(*x);
        min_y = min_y.min(*y);
        max_x = max_x.max(*x);
        max_y = max_y.max(*y);
    }
    Rect {
        x: min_x as i32,
        y: min_y as i32,
        w: (max_x - min_x) as i32,
        h: (max_y - min_y) as i32,
    }
}

/// Chaikin corner cutting: smooths a polyline without moving its ends.
pub fn chaikin(points: &[[f64; 2]], iterations: usize) -> Vec<[f64; 2]> {
    let mut current: Vec<[f64; 2]> = points.to_vec();
    for _ in 0..iterations {
        if current.len() < 2 {
            break;
        }
        let mut next = vec![current[0]];
        for pair in current.windows(2) {
            let [ax, ay] = pair[0];
            let [bx, by] = pair[1];
            next.push([ax * 0.75 + bx * 0.25, ay * 0.75 + by * 0.25]);
            next.push([ax * 0.25 + bx * 0.75, ay * 0.25 + by * 0.75]);
        }
        next.push(*current.last().unwrap());
        current = next;
    }
    current
}

/// Sample a quadratic (3 points) or cubic (4 points) Bézier curve.
pub fn sample_bezier(points: &[[f64; 2]], steps: usize) -> Vec<[f64; 2]> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let mut result = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let t = i as f64 / steps as f64;
        let u = 1.0 - t;
        let point = if points.len() == 3 {
            let [ax, ay] = points[0];
            let [bx, by] = points[1];
            let [cx, cy] = points[2];
            [
                u * u * ax + 2.0 * u * t * bx + t * t * cx,
                u * u * ay + 2.0 * u * t * by + t * t * cy,
            ]
        } else {
            let [ax, ay] = points[0];
            let [bx, by] = points[1];
            let [cx, cy] = points[2];
            let [dx, dy] = points[3];
            [
                u * u * u * ax + 3.0 * u * u * t * bx + 3.0 * u * t * t * cx + t * t * t * dx,
                u * u * u * ay + 3.0 * u * u * t * by + 3.0 * u * t * t * cy + t * t * t * dy,
            ]
        };
        result.push(point);
    }
    result
}

/// Per-channel blend result; the caller composites it with source alpha.
pub fn blend_channel(mode: BlendMode, dst: u8, src: u8) -> f64 {
    let dst = dst as f64;
    let src = src as f64;
    match mode {
        BlendMode::Multiply => (dst * src) / 255.0,
        BlendMode::Screen => 255.0 - ((255.0 - dst) * (255.0 - src)) / 255.0,
        BlendMode::Overlay => {
            if dst < 128.0 {
                (2.0 * dst * src) / 255.0
            } else {
                255.0 - (2.0 * (255.0 - dst) * (255.0 - src)) / 255.0
            }
        }
        BlendMode::Add => (dst + src).min(255.0),
        BlendMode::Subtract => (dst - src).max(0.0),
        BlendMode::Darken => dst.min(src),
        BlendMode::Lighten => dst.max(src),
        BlendMode::Normal | BlendMode::Replace => src,
    }
}

/// Convert RGB bytes to HSL (all components in 0..=1).
pub fn rgb_to_hsl(r: u8, g: u8, b: u8) -> (f64, f64, f64) {
    let (rn, gn, bn) = (r as f64 / 255.0, g as f64 / 255.0, b as f64 / 255.0);
    let max = rn.max(gn).max(bn);
    let min = rn.min(gn).min(bn);
    let l = (max + min) / 2.0;
    if max == min {
        return (0.0, 0.0, l);
    }
    let d = max - min;
    let s = if l > 0.5 {
        d / (2.0 - max - min)
    } else {
        d / (max + min)
    };
    let h = if max == rn {
        (gn - bn) / d + if gn < bn { 6.0 } else { 0.0 }
    } else if max == gn {
        (bn - rn) / d + 2.0
    } else {
        (rn - gn) / d + 4.0
    };
    (h / 6.0, s, l)
}

fn hue_to_rgb(p: f64, q: f64, mut t: f64) -> f64 {
    if t < 0.0 {
        t += 1.0;
    }
    if t > 1.0 {
        t -= 1.0;
    }
    if t < 1.0 / 6.0 {
        p + (q - p) * 6.0 * t
    } else if t < 1.0 / 2.0 {
        q
    } else if t < 2.0 / 3.0 {
        p + (q - p) * (2.0 / 3.0 - t) * 6.0
    } else {
        p
    }
}

/// Convert HSL (0..=1 components) back to RGB bytes.
pub fn hsl_to_rgb(h: f64, s: f64, l: f64) -> [u8; 3] {
    if s == 0.0 {
        let v = (l * 255.0).round() as u8;
        return [v, v, v];
    }
    let q = if l < 0.5 {
        l * (1.0 + s)
    } else {
        l + s - l * s
    };
    let p = 2.0 * l - q;
    [
        (hue_to_rgb(p, q, h + 1.0 / 3.0) * 255.0).round() as u8,
        (hue_to_rgb(p, q, h) * 255.0).round() as u8,
        (hue_to_rgb(p, q, h - 1.0 / 3.0) * 255.0).round() as u8,
    ]
}

/// True when two colors match in every channel.
pub fn colors_equal(a: Rgba, b: Rgba) -> bool {
    a == b
}

/// True when no channel differs by more than `tolerance`.
pub fn colors_within(a: Rgba, b: Rgba, tolerance: f64) -> bool {
    (0..4).all(|i| (a[i] as f64 - b[i] as f64).abs() <= tolerance)
}

/// Linear interpolation between two colors.
pub fn mix_color(a: Rgba, b: Rgba, t: f64) -> Rgba {
    let k = clamp(t, 0.0, 1.0);
    let mut out = [0u8; 4];
    for i in 0..4 {
        out[i] = (a[i] as f64 + (b[i] as f64 - a[i] as f64) * k).round() as u8;
    }
    out
}

/// A palette registry: insertion order is not important, sorted output is.
pub type Palette = BTreeMap<String, Rgba>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_hex_shape_and_named_color() {
        assert_eq!(parse_color("#f00"), Some([255, 0, 0, 255]));
        assert_eq!(parse_color("#f008"), Some([255, 0, 0, 136]));
        assert_eq!(parse_color("#ff0000"), Some([255, 0, 0, 255]));
        assert_eq!(parse_color("#ff000080"), Some([255, 0, 0, 128]));
        assert_eq!(parse_color("  Skin "), Some([255, 213, 170, 255]));
        assert_eq!(parse_color("transparent"), Some([0, 0, 0, 0]));
        assert_eq!(parse_color("not-a-color"), None);
    }

    #[test]
    fn blends_and_hsl_round_trip_reasonably() {
        assert_eq!(blend_channel(BlendMode::Add, 200, 100), 255.0);
        assert_eq!(blend_channel(BlendMode::Multiply, 255, 100), 100.0);
        let (h, s, l) = rgb_to_hsl(224, 36, 36);
        let rgb = hsl_to_rgb(h, s, l);
        assert!(rgb[0] > 200 && rgb[1] < 60 && rgb[2] < 60);
    }
}
