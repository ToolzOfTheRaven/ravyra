//! Paint operations, effects, and canvas transforms.

use std::collections::HashMap;

use super::super::color::{
    Rect, Rgba, clamp, clamp_rect, colors_equal, colors_within, glyph, hsl_to_rgb, mix_color,
    mulberry32, rgb_to_hsl,
};
use super::Canvas;

/// Gradient across a region (linear, rotated linear, or radial).
pub fn paint_gradient(
    canvas: &mut Canvas,
    rect: Rect,
    from: Rgba,
    to: Rgba,
    direction: &str,
    angle_deg: Option<f64>,
) -> i32 {
    let r = clamp_rect(rect, canvas.width, canvas.height);
    let cx = r.x as f64 + r.w as f64 / 2.0;
    let cy = r.y as f64 + r.h as f64 / 2.0;
    let radial = direction == "radial";
    let (mut vx, mut vy) = match direction {
        "vertical" => (0.0, 1.0),
        "diagonal" => (
            std::f64::consts::FRAC_1_SQRT_2,
            std::f64::consts::FRAC_1_SQRT_2,
        ),
        _ => (1.0, 0.0),
    };
    if let Some(angle) = angle_deg
        && !radial
    {
        let rad = angle * std::f64::consts::PI / 180.0;
        vx = rad.cos();
        vy = rad.sin();
    }
    let corners = [
        (r.x as f64, r.y as f64),
        ((r.x + r.w) as f64, r.y as f64),
        (r.x as f64, (r.y + r.h) as f64),
        ((r.x + r.w) as f64, (r.y + r.h) as f64),
    ];
    let mut min_proj = f64::INFINITY;
    let mut max_proj = f64::NEG_INFINITY;
    for (px, py) in corners {
        let proj = px * vx + py * vy;
        min_proj = min_proj.min(proj);
        max_proj = max_proj.max(proj);
    }
    let span = (max_proj - min_proj).abs().max(f64::EPSILON);
    // A radial gradient fades over the *inscribed* circle, not the corner
    // distance. Using the corner radius leaves t < 1 at the edge midpoints, so
    // the fade never completes and the region shows a hard square edge — which
    // is exactly what you see when fading a glow to transparent.
    let max_radius = if radial {
        ((r.w.min(r.h)) as f64 / 2.0).max(f64::EPSILON)
    } else {
        corners
            .iter()
            .map(|(px, py)| (px - cx).hypot(py - cy))
            .fold(0.0f64, |a, b| a.max(b))
            .max(f64::EPSILON)
    };

    let mut painted = 0;
    for py in r.y..r.y + r.h {
        for px in r.x..r.x + r.w {
            let t = if radial {
                ((px as f64 + 0.5 - cx).hypot(py as f64 + 0.5 - cy)) / max_radius
            } else {
                (((px as f64 + 0.5) * vx + (py as f64 + 0.5) * vy) - min_proj) / span
            };
            if canvas.set_pixel(px as f64, py as f64, mix_color(from, to, t), 1.0) {
                painted += 1;
            }
        }
    }
    painted
}

/// Ordered dither / checker / line texture between two colors.
pub fn paint_dither(
    canvas: &mut Canvas,
    rect: Rect,
    color_a: Rgba,
    color_b: Rgba,
    pattern: &str,
    density: f64,
) -> i32 {
    const BAYER4: [usize; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];
    let r = clamp_rect(rect, canvas.width, canvas.height);
    let threshold = clamp(density, 0.0, 1.0);
    let mut painted = 0;
    for py in r.y..r.y + r.h {
        for px in r.x..r.x + r.w {
            let (px_u, py_u) = (px as usize, py as usize);
            let mask = match pattern {
                "checker" => ((px_u + py_u) & 1) as f64,
                "dots" => {
                    if px_u % 2 == 0 && py_u % 2 == 0 {
                        0.0
                    } else {
                        1.0
                    }
                }
                "horizontal" => (py_u & 1) as f64,
                "vertical" => (px_u & 1) as f64,
                _ => (BAYER4[(py_u & 3) * 4 + (px_u & 3)] as f64 + 0.5) / 16.0,
            };
            let color = if mask < threshold { color_b } else { color_a };
            if canvas.set_pixel(px as f64, py as f64, color, 1.0) {
                painted += 1;
            }
        }
    }
    painted
}

/// Seeded noise texture; optionally mixes in a second color.
pub fn paint_noise(
    canvas: &mut Canvas,
    rect: Rect,
    color: Rgba,
    density: f64,
    seed: u32,
    color2: Option<Rgba>,
) -> i32 {
    let r = clamp_rect(rect, canvas.width, canvas.height);
    let mut random = mulberry32(seed);
    let mut painted = 0;
    for py in r.y..r.y + r.h {
        for px in r.x..r.x + r.w {
            let a = random();
            let b = random();
            if a < density {
                let chosen = if color2.is_some_and(|_| b < 0.5) {
                    color2.unwrap()
                } else {
                    color
                };
                if canvas.set_pixel(px as f64, py as f64, chosen, 1.0) {
                    painted += 1;
                }
            }
        }
    }
    painted
}

/// Stamp ASCII rows; `.` and space are transparent, other chars use the map.
pub fn stamp_sprite(
    canvas: &mut Canvas,
    x: i32,
    y: i32,
    rows: &[String],
    palette: &std::collections::BTreeMap<String, String>,
    scale: i32,
) -> (i32, Vec<String>) {
    let mut resolved: HashMap<String, Rgba> = HashMap::new();
    let mut skipped: Vec<String> = Vec::new();
    let mut painted = 0;
    for (row_index, line) in rows.iter().enumerate() {
        for (col, character) in line.chars().enumerate() {
            if character == '.' || character == ' ' {
                continue;
            }
            let char_key = character.to_string();
            let color = if let Some(color) = resolved.get(&char_key) {
                *color
            } else if let Some(value) = palette.get(&char_key) {
                let Ok(color) = canvas.resolve_color(value) else {
                    // The dispatcher validates the map first, so this is a
                    // defensive skip rather than a silent wrong color.
                    if !skipped.contains(&char_key) {
                        skipped.push(char_key.clone());
                    }
                    continue;
                };
                resolved.insert(char_key, color);
                color
            } else {
                if !skipped.contains(&char_key) {
                    skipped.push(char_key);
                }
                continue;
            };
            for sy in 0..scale {
                for sx in 0..scale {
                    let px = x + col as i32 * scale + sx;
                    let py = y + row_index as i32 * scale + sy;
                    if canvas.set_pixel(px as f64, py as f64, color, 1.0) {
                        painted += 1;
                    }
                }
            }
        }
    }
    (painted, skipped)
}

/// Width and height in pixels a `draw_text` label will occupy.
///
/// Lets a caller check fit *before* drawing instead of discovering the cut edge
/// through `status` afterwards. Each glyph advances 4px and each line 6px at
/// scale 1; the last column/row of gap is not part of the label, so it is
/// subtracted. Unsupported characters advance like any other glyph, so the
/// extent does not depend on which ones are in the font.
pub fn text_extent(text: &str, scale: i32) -> (i32, i32) {
    let lines: Vec<&str> = text.split('\n').collect();
    let widest = lines
        .iter()
        .map(|line| line.chars().count() as i32 * 4 * scale - scale)
        .max()
        .unwrap_or(0);
    let height = lines.len() as i32 * 6 * scale - scale;
    (widest.max(0), height.max(0))
}

/// Multiline 3x5 pixel-font label; `\n` starts a new 6px line.
///
/// Characters are uppercased before lookup: the 3x5 font is uppercase-only, so
/// lowercase input renders as capitals rather than reporting an unknown glyph.
pub fn draw_text(
    canvas: &mut Canvas,
    x: i32,
    y: i32,
    text: &str,
    color: Rgba,
    scale: i32,
) -> (i32, Vec<String>) {
    let mut unknown: Vec<String> = Vec::new();
    let mut painted = 0;
    let mut line_y = y;
    for raw_line in text.split('\n') {
        let mut pen_x = x;
        for character in raw_line.to_uppercase().chars() {
            let Some(glyph_rows) = glyph(character) else {
                if !unknown.contains(&character.to_string()) {
                    unknown.push(character.to_string());
                }
                pen_x += 4 * scale;
                continue;
            };
            for (gy, row) in glyph_rows.split('/').enumerate() {
                for (gx, bit) in row.bytes().enumerate() {
                    if bit != b'1' {
                        continue;
                    }
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = pen_x + gx as i32 * scale + sx;
                            let py = line_y + gy as i32 * scale + sy;
                            if canvas.set_pixel(px as f64, py as f64, color, 1.0) {
                                painted += 1;
                            }
                        }
                    }
                }
            }
            pen_x += 4 * scale;
        }
        line_y += 6 * scale;
    }
    (painted, unknown)
}

/// 0/1 mask of target pixels, or of everything differing from the background.
fn silhouette_mask(canvas: &Canvas, rect: Rect, target: Option<Rgba>, tolerance: f64) -> Vec<u8> {
    let mut mask = vec![0u8; canvas.width * canvas.height];
    for py in rect.y..rect.y + rect.h {
        for px in rect.x..rect.x + rect.w {
            let Some(pixel) = canvas.get_pixel(px, py) else {
                continue;
            };
            let hit = match target {
                Some(target) => colors_within(pixel, target, tolerance),
                None => !colors_equal(pixel, canvas.background),
            };
            if hit {
                mask[py as usize * canvas.width + px as usize] = 1;
            }
        }
    }
    mask
}

/// Draw a border around target pixels (or all non-background content).
pub fn outline_region(
    canvas: &mut Canvas,
    rect: Rect,
    outline_color: Rgba,
    target: Option<Rgba>,
    tolerance: f64,
    thickness: f64,
    diagonal: bool,
) -> i32 {
    let radius = thickness.round().clamp(1.0, 8.0) as i32;
    let mask = silhouette_mask(canvas, rect, target, tolerance);
    let mut painted = 0;
    for py in rect.y..rect.y + rect.h {
        for px in rect.x..rect.x + rect.w {
            if mask[py as usize * canvas.width + px as usize] == 1 {
                continue;
            }
            let mut near = false;
            'search: for dy in -radius..=radius {
                for dx in -radius..=radius {
                    if !diagonal && dx.abs() + dy.abs() > radius {
                        continue;
                    }
                    let nx = px + dx;
                    let ny = py + dy;
                    if nx < 0 || ny < 0 || nx >= canvas.width as i32 || ny >= canvas.height as i32 {
                        continue;
                    }
                    if mask[ny as usize * canvas.width + nx as usize] == 1 {
                        near = true;
                        break 'search;
                    }
                }
            }
            if near && canvas.set_pixel(px as f64, py as f64, outline_color, 1.0) {
                painted += 1;
            }
        }
    }
    painted
}

/// Separable box blur with clamped edges.
fn blur_float(source: &[f32], width: usize, height: usize, radius: usize) -> Vec<f32> {
    if radius < 1 {
        return source.to_vec();
    }
    let size = (radius * 2 + 1) as f32;
    let clamp_x = |x: i32| x.clamp(0, width as i32 - 1) as usize;
    let clamp_y = |y: i32| y.clamp(0, height as i32 - 1) as usize;
    let mut horizontal = vec![0f32; source.len()];
    for y in 0..height {
        let offset = y * width;
        let mut sum = 0f32;
        for dx in -(radius as i32)..=radius as i32 {
            sum += source[offset + clamp_x(dx)];
        }
        for x in 0..width {
            horizontal[offset + x] = sum / size;
            sum += source[offset + clamp_x(x as i32 + radius as i32 + 1)]
                - source[offset + clamp_x(x as i32 - radius as i32)];
        }
    }
    let mut vertical = vec![0f32; source.len()];
    for x in 0..width {
        let mut sum = 0f32;
        for dy in -(radius as i32)..=radius as i32 {
            sum += horizontal[clamp_y(dy) * width + x];
        }
        for y in 0..height {
            vertical[y * width + x] = sum / size;
            sum += horizontal[clamp_y(y as i32 + radius as i32 + 1) * width + x]
                - horizontal[clamp_y(y as i32 - radius as i32) * width + x];
        }
    }
    vertical
}

fn blur_mask(mask: &[f32], width: usize, height: usize, radius: usize) -> Vec<f32> {
    let mut source = mask.to_vec();
    for _ in 0..3 {
        source = blur_float(&source, width, height, radius);
    }
    source
}

/// Soft drop shadow offset by `(dx, dy)`, painted only where artwork is not.
#[allow(clippy::too_many_arguments)] // canvas + geometry + paint params; see fill_rect rationale.
pub fn drop_shadow(
    canvas: &mut Canvas,
    dx: i32,
    dy: i32,
    color: Rgba,
    opacity: f64,
    softness: f64,
    target: Option<Rgba>,
    tolerance: f64,
) -> i32 {
    // A shadow is cast by the artwork, not by "everything not equal to the
    // background". Deriving the silhouette from the background colour made the
    // op paint nothing at all on a canvas whose background differs from the
    // surface it sits on (e.g. art on a magenta canvas), and reported 0px
    // without explaining itself.
    let content = content_mask(canvas);
    let rect = Rect {
        x: 0,
        y: 0,
        w: canvas.width as i32,
        h: canvas.height as i32,
    };
    let mask: Vec<u8> = match target {
        Some(target) => silhouette_mask(canvas, rect, Some(target), tolerance)
            .iter()
            .zip(content.iter())
            .map(|(hit, drawn)| if *hit == 1 && *drawn == 1 { 1 } else { 0 })
            .collect(),
        None => content,
    };
    let weights: Vec<f32> = mask.iter().map(|v| *v as f32).collect();
    let radius = softness.round().clamp(1.0, 32.0) as usize;
    let blurred = blur_mask(&weights, canvas.width, canvas.height, radius);
    let mut painted = 0;
    for py in 0..canvas.height as i32 {
        for px in 0..canvas.width as i32 {
            let index = py as usize * canvas.width + px as usize;
            if mask[index] == 1 {
                continue;
            }
            let (sx, sy) = (px - dx, py - dy);
            if sx < 0 || sy < 0 || sx >= canvas.width as i32 || sy >= canvas.height as i32 {
                continue;
            }
            let coverage = blurred[sy as usize * canvas.width + sx as usize] as f64 * opacity;
            if coverage > 0.01 && canvas.set_pixel(px as f64, py as f64, color, coverage) {
                painted += 1;
            }
        }
    }
    painted
}

/// Which pixels hold artwork, ignoring what the background happens to be.
///
/// `silhouette_mask` answers "is this pixel that colour?"; shadowing needs
/// "is this pixel part of the picture?". The canvas is opaque-backed, so the
/// background is written into every pixel at full alpha and alpha alone cannot
/// separate paper from paint — compare against the recorded background instead.
fn content_mask(canvas: &Canvas) -> Vec<u8> {
    let mut mask = vec![0u8; canvas.width * canvas.height];
    for (index, pixel) in canvas.data.as_chunks::<4>().0.iter().enumerate() {
        if !colors_equal([pixel[0], pixel[1], pixel[2], pixel[3]], canvas.background) {
            mask[index] = 1;
        }
    }
    mask
}

/// Gaussian-like box blur of a region, premultiplied to keep transparent edges clean.
pub fn blur_region(canvas: &mut Canvas, rect: Rect, radius: f64) -> i32 {
    let r = clamp_rect(rect, canvas.width, canvas.height);
    let rad = radius.round().clamp(1.0, 64.0) as usize;
    let pixels = r.w as usize * r.h as usize;
    let mut channels = vec![vec![0f32; pixels]; 4];
    for y in 0..r.h as usize {
        for x in 0..r.w as usize {
            let pixel = canvas
                .get_pixel(r.x + x as i32, r.y + y as i32)
                .unwrap_or([0, 0, 0, 0]);
            let i = y * r.w as usize + x;
            let a = pixel[3] as f32 / 255.0;
            for c in 0..3 {
                channels[c][i] = (pixel[c] as f32 / 255.0) * a;
            }
            channels[3][i] = a;
        }
    }
    for channel in &mut channels {
        let mut current = std::mem::take(channel);
        for _ in 0..2 {
            current = blur_float(&current, r.w as usize, r.h as usize, rad);
        }
        *channel = current;
    }
    for y in 0..r.h as usize {
        for x in 0..r.w as usize {
            let i = y * r.w as usize + x;
            let a = clamp(channels[3][i] as f64, 0.0, 1.0);
            let index = ((r.y as usize + y) * canvas.width + r.x as usize + x) * 4;
            if a <= 0.002 {
                canvas.data[index..index + 4].fill(0);
                continue;
            }
            for (c, channel) in channels.iter().enumerate().take(3) {
                let value = ((channel[i] as f64 / a) * 255.0).round();
                canvas.data[index + c] = value.clamp(0.0, 255.0) as u8;
            }
            canvas.data[index + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }
    r.w * r.h
}

/// Brightness / contrast / saturation / hue grading, applied in place.
pub fn adjust_region(
    canvas: &mut Canvas,
    rect: Rect,
    brightness: Option<f64>,
    contrast: Option<f64>,
    saturation: Option<f64>,
    hue: Option<f64>,
    feather: f64,
) -> i32 {
    let r = clamp_rect(rect, canvas.width, canvas.height);
    let brightness = brightness.unwrap_or(0.0) * 2.55;
    let contrast_value = clamp(contrast.unwrap_or(0.0), -100.0, 100.0);
    let contrast = (259.0 * (contrast_value + 255.0)) / (255.0 * (259.0 - contrast_value));
    let saturation = 1.0 + clamp(saturation.unwrap_or(0.0), -100.0, 100.0) / 100.0;
    let hue_shift = (hue.unwrap_or(0.0) % 360.0) / 360.0;
    let grade =
        |value: f64| clamp((value - 128.0) * contrast + 128.0 + brightness, 0.0, 255.0).round();
    // Feather ramps the adjustment from 0 at the region border to full inside it.
    // Without it a region grade stops dead at the rectangle edge, which reads as
    // a pasted-on box rather than local lighting.
    let feather = feather.max(0.0);
    for py in r.y..r.y + r.h {
        for px in r.x..r.x + r.w {
            let index = (py as usize * canvas.width + px as usize) * 4;
            let (h, s, l) = rgb_to_hsl(
                canvas.data[index],
                canvas.data[index + 1],
                canvas.data[index + 2],
            );
            let [nr, ng, nb] = hsl_to_rgb(
                (h + hue_shift + 1.0) % 1.0,
                clamp(s * saturation, 0.0, 1.0),
                l,
            );
            let graded = [nr as f64, ng as f64, nb as f64].map(&grade);
            let weight = if feather < 0.5 {
                1.0
            } else {
                let dx = (px - r.x) as f64;
                let dy = (py - r.y) as f64;
                let edge = dx
                    .min(r.w as f64 - 1.0 - dx)
                    .min(dy.min(r.h as f64 - 1.0 - dy));
                (edge / feather).clamp(0.0, 1.0)
            };
            if weight <= 0.0 {
                continue;
            }
            for (channel, target) in canvas.data[index..index + 3].iter_mut().zip(graded.iter()) {
                *channel = (*channel as f64 * (1.0 - weight) + *target * weight).round() as u8;
            }
        }
    }
    r.w * r.h
}

/// Copy a region to a destination, with optional horizontal/vertical flip.
pub fn copy_region(
    canvas: &mut Canvas,
    source: Rect,
    dest_x: i32,
    dest_y: i32,
    flip: (&str, &str),
) -> i32 {
    let snapshot = canvas.data.clone();
    let r = clamp_rect(source, canvas.width, canvas.height);
    let mut painted = 0;
    for y in 0..r.h {
        for x in 0..r.w {
            let sx = if flip.0 == "h" { r.w - 1 - x } else { x };
            let sy = if flip.1 == "v" { r.h - 1 - y } else { y };
            let src = ((r.y + sy) as usize * canvas.width + (r.x + sx) as usize) * 4;
            let dst = ((dest_y + y) as usize * canvas.width + (dest_x + x) as usize) * 4;
            if dst + 4 <= canvas.data.len()
                && dest_x + x >= 0
                && dest_y + y >= 0
                && canvas.set_pixel(
                    (dest_x + x) as f64,
                    (dest_y + y) as f64,
                    [
                        snapshot[src],
                        snapshot[src + 1],
                        snapshot[src + 2],
                        snapshot[src + 3],
                    ],
                    1.0,
                )
            {
                painted += 1;
            }
        }
    }
    painted
}

/// In-place flip of a region around the horizontal and/or vertical axis.
pub fn flip_canvas(canvas: &mut Canvas, rect: Rect, axis_x: bool, axis_y: bool) -> i32 {
    let r = clamp_rect(rect, canvas.width, canvas.height);
    let copy = canvas.data.clone();
    for y in 0..r.h {
        for x in 0..r.w {
            let sx = if axis_x { r.w - 1 - x } else { x };
            let sy = if axis_y { r.h - 1 - y } else { y };
            let src = ((r.y + sy) as usize * canvas.width + (r.x + sx) as usize) * 4;
            let dst = ((r.y + y) as usize * canvas.width + (r.x + x) as usize) * 4;
            canvas.data[dst..dst + 4].copy_from_slice(&copy[src..src + 4]);
        }
    }
    r.w * r.h
}

/// Quarter turns; swaps canvas dimensions for 90/270 degrees.
pub fn rotate_canvas(canvas: &Canvas, quarter_turns: i32) -> Canvas {
    let turns = quarter_turns.rem_euclid(4);
    if turns == 0 {
        return canvas.clone();
    }
    let swap = turns == 1 || turns == 3;
    let width = if swap { canvas.height } else { canvas.width };
    let height = if swap { canvas.width } else { canvas.height };
    let mut result = Canvas::new(width, height, canvas.background).unwrap_or_else(|_| {
        // Both sides are already within the validated source dimensions, so
        // the only failure path is impossible; keep a safe fallback.
        canvas.clone()
    });
    result.palette = canvas.palette.clone();
    result.symmetry = canvas.symmetry;
    result.blend = canvas.blend;
    result.opacity = canvas.opacity;
    result.antialias = canvas.antialias;
    for y in 0..height as i32 {
        for x in 0..width as i32 {
            let (sx, sy) = match turns {
                1 => (y, canvas.height as i32 - 1 - x),
                2 => (canvas.width as i32 - 1 - x, canvas.height as i32 - 1 - y),
                _ => (canvas.width as i32 - 1 - y, x),
            };
            let src = (sy as usize * canvas.width + sx as usize) * 4;
            let dst = (y as usize * width + x as usize) * 4;
            result.data[dst..dst + 4].copy_from_slice(&canvas.data[src..src + 4]);
        }
    }
    result
}

/// Arbitrary rotation around the center, bilinear-sampled, same dimensions.
pub fn rotate_arbitrary(canvas: &Canvas, angle_deg: f64) -> Canvas {
    let mut result = canvas.clone_with_settings();
    result.data.fill(0);
    let rad = angle_deg * std::f64::consts::PI / 180.0;
    let (cos, sin) = (rad.cos(), rad.sin());
    let cx = canvas.width as f64 / 2.0;
    let cy = canvas.height as f64 / 2.0;
    let sample = |x: f64, y: f64| {
        let (x0, y0) = (x.floor() as i32, y.floor() as i32);
        let (fx, fy) = (x - x0 as f64, y - y0 as f64);
        let a = canvas.get_pixel(x0, y0).unwrap_or([0, 0, 0, 0]);
        let b = canvas.get_pixel(x0 + 1, y0).unwrap_or([0, 0, 0, 0]);
        let c = canvas.get_pixel(x0, y0 + 1).unwrap_or([0, 0, 0, 0]);
        let d = canvas.get_pixel(x0 + 1, y0 + 1).unwrap_or([0, 0, 0, 0]);
        let top = mix_color(a, b, fx);
        let bottom = mix_color(c, d, fx);
        mix_color(top, bottom, fy)
    };
    for y in 0..canvas.height as i32 {
        for x in 0..canvas.width as i32 {
            let dx = x as f64 + 0.5 - cx;
            let dy = y as f64 + 0.5 - cy;
            let sx = dx * cos + dy * sin + cx - 0.5;
            let sy = -dx * sin + dy * cos + cy - 0.5;
            let color = sample(sx, sy);
            let index = (y as usize * canvas.width + x as usize) * 4;
            result.data[index..index + 4].copy_from_slice(&color);
        }
    }
    result
}

/// Resize the whole canvas to a new size. `smooth=true` uses bilinear
/// sampling (good for photos/painting); `false` uses nearest-neighbor (good
/// for pixel art).
pub fn resize_canvas(canvas: &Canvas, width: usize, height: usize, smooth: bool) -> Canvas {
    let mut result =
        Canvas::new(width, height, canvas.background).unwrap_or_else(|_| canvas.clone());
    result.palette = canvas.palette.clone();
    result.symmetry = canvas.symmetry;
    result.blend = canvas.blend;
    result.opacity = canvas.opacity;
    result.antialias = canvas.antialias;
    if canvas.width == 0 || canvas.height == 0 || width == 0 || height == 0 {
        return result;
    }
    let sample = |x: f64, y: f64| -> Rgba {
        let x = x.clamp(0.0, canvas.width as f64 - 1.0);
        let y = y.clamp(0.0, canvas.height as f64 - 1.0);
        if !smooth {
            return canvas
                .get_pixel(x.round() as i32, y.round() as i32)
                .unwrap_or(canvas.background);
        }
        let x0 = x.floor() as i32;
        let y0 = y.floor() as i32;
        let (fx, fy) = (x - x0 as f64, y - y0 as f64);
        let a = canvas.get_pixel(x0, y0).unwrap_or([0, 0, 0, 0]);
        let b = canvas.get_pixel(x0 + 1, y0).unwrap_or([0, 0, 0, 0]);
        let c = canvas.get_pixel(x0, y0 + 1).unwrap_or([0, 0, 0, 0]);
        let d = canvas.get_pixel(x0 + 1, y0 + 1).unwrap_or([0, 0, 0, 0]);
        mix_color(mix_color(a, b, fx), mix_color(c, d, fx), fy)
    };
    for y in 0..height as i32 {
        for x in 0..width as i32 {
            let sx = (x as f64 + 0.5) * (canvas.width as f64 / width as f64) - 0.5;
            let sy = (y as f64 + 0.5) * (canvas.height as f64 / height as f64) - 0.5;
            let color = sample(sx, sy);
            let index = (y as usize * width + x as usize) * 4;
            result.data[index..index + 4].copy_from_slice(&color);
        }
    }
    result
}

/// Crop (or extend) the canvas to `rect`. Pixels outside the source become
/// `background`.
pub fn crop_canvas(canvas: &Canvas, rect: Rect, background: Rgba) -> Canvas {
    let width = rect.w.max(1) as usize;
    let height = rect.h.max(1) as usize;
    let mut result = Canvas::new(width, height, background).unwrap_or_else(|_| canvas.clone());
    result.palette = canvas.palette.clone();
    result.symmetry = canvas.symmetry;
    result.blend = canvas.blend;
    result.opacity = canvas.opacity;
    result.antialias = canvas.antialias;
    for y in 0..height as i32 {
        for x in 0..width as i32 {
            let src = canvas
                .get_pixel(rect.x + x, rect.y + y)
                .unwrap_or(background);
            let index = (y as usize * width + x as usize) * 4;
            result.data[index..index + 4].copy_from_slice(&src);
        }
    }
    result
}

/// Rounded rectangle: fill or outline.
#[allow(clippy::too_many_arguments)]
pub fn draw_round_rect(
    canvas: &mut Canvas,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    radius: f64,
    color: Rgba,
    filled: bool,
    thickness: f64,
) -> i32 {
    let w = w.max(1.0);
    let h = h.max(1.0);
    let r = radius.clamp(0.0, (w.min(h)) / 2.0);
    let mut painted = 0;
    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    let x1 = (x + w).ceil() as i32;
    let y1 = (y + h).ceil() as i32;
    let inside = |px: f64, py: f64| -> bool {
        let dx = if px < x + r {
            x + r - px
        } else if px > x + w - r {
            px - (x + w - r)
        } else {
            0.0
        };
        let dy = if py < y + r {
            y + r - py
        } else if py > y + h - r {
            py - (y + h - r)
        } else {
            0.0
        };
        dx * dx + dy * dy <= r * r + 0.01
    };
    if filled {
        for py in y0..y1 {
            for px in x0..x1 {
                let pxf = px as f64 + 0.5;
                let pyf = py as f64 + 0.5;
                if pxf < x || pyf < y || pxf >= x + w || pyf >= y + h {
                    continue;
                }
                if inside(pxf, pyf) && canvas.set_pixel(pxf, pyf, color, 1.0) {
                    painted += 1;
                }
            }
        }
        return painted;
    }
    // Outline: sample edges.
    let t = thickness.max(0.5);
    // Straight segments
    painted += canvas.draw_line(x + r, y, x + w - r, y, color, t);
    painted += canvas.draw_line(x + w, y + r, x + w, y + h - r, color, t);
    painted += canvas.draw_line(x + w - r, y + h, x + r, y + h, color, t);
    painted += canvas.draw_line(x, y + h - r, x, y + r, color, t);
    // Corners
    let corners = [
        (x + w - r, y + r, -std::f64::consts::FRAC_PI_2, 0.0f64),
        (x + w - r, y + h - r, 0.0, std::f64::consts::FRAC_PI_2),
        (
            x + r,
            y + h - r,
            std::f64::consts::FRAC_PI_2,
            std::f64::consts::PI,
        ),
        (
            x + r,
            y + r,
            std::f64::consts::PI,
            3.0 * std::f64::consts::FRAC_PI_2,
        ),
    ];
    for (cx, cy, a0, a1) in corners {
        let arc_steps = ((a1 - a0).abs() * r.max(1.0) * 2.0).ceil() as i32;
        let arc_steps = arc_steps.clamp(8, 1024);
        let mut prev = [cx + a0.cos() * r, cy + a0.sin() * r];
        for i in 1..=arc_steps {
            let t0 = i as f64 / arc_steps as f64;
            let a = a0 + (a1 - a0) * t0;
            let cur = [cx + a.cos() * r, cy + a.sin() * r];
            painted += canvas.draw_line(prev[0], prev[1], cur[0], cur[1], color, t);
            prev = cur;
        }
    }
    painted
}

/// Arc stroke/fill. Angles in degrees, 0 = rightward, positive = clockwise in
/// screen coords (y down) which matches common image editors.
#[allow(clippy::too_many_arguments)]
pub fn draw_arc(
    canvas: &mut Canvas,
    cx: f64,
    cy: f64,
    radius: f64,
    start_deg: f64,
    end_deg: f64,
    color: Rgba,
    filled: bool,
    thickness: f64,
) -> i32 {
    let r = radius.max(0.5);
    let mut a0 = start_deg * std::f64::consts::PI / 180.0;
    let mut a1 = end_deg * std::f64::consts::PI / 180.0;
    if (a1 - a0).abs() < 0.0001 {
        return 0;
    }
    if a1 < a0 {
        std::mem::swap(&mut a0, &mut a1);
    }
    let sweep = a1 - a0;
    let steps = ((sweep.abs() * r).ceil() as i32).clamp(12, 4096);
    let mut points: Vec<[f64; 2]> = Vec::with_capacity(steps as usize + 2);
    for i in 0..=steps {
        let t = i as f64 / steps as f64;
        let a = a0 + sweep * t;
        points.push([cx + a.cos() * r, cy + a.sin() * r]);
    }
    if filled {
        let mut poly = vec![[cx, cy]];
        poly.extend(points);
        canvas.fill_polygon(&poly, color)
    } else {
        let mut painted = 0;
        for i in 0..points.len().saturating_sub(1) {
            painted += canvas.draw_line(
                points[i][0],
                points[i][1],
                points[i + 1][0],
                points[i + 1][1],
                color,
                thickness.max(0.5),
            );
        }
        painted
    }
}

/// Airbrush/spray: random dots inside a circle.
///
/// `falloff` thins the dots toward the rim (0 = flat speckle, 1 = soft-edged
/// airbrush). Without it the brush is a hard-edged fuzz disc that eats whatever
/// it lands on, which made it useless for glows and haze.
///
/// The ramp is a smoothstep in `t` with `falloff` amplified by a square root.
/// Rejection at the rim equals `falloff` exactly, so a linear curve left 0.15
/// keeping 85% of its rim dots - no visible gradient, just grain that read as
/// dirt on the lens. Amplifying the low end makes the whole 0-1 range usable as
/// a soft edge instead of reserving it for `falloff >= 0.8`.
#[allow(clippy::too_many_arguments)] // canvas + geometry + paint; see fill_rect rationale.
pub fn spray(
    canvas: &mut Canvas,
    cx: f64,
    cy: f64,
    radius: f64,
    color: Rgba,
    density: f64,
    seed: u32,
    falloff: f64,
) -> i32 {
    let r = radius.max(1.0);
    let strength = falloff.clamp(0.0, 1.0).sqrt();
    let mut random = mulberry32(seed);
    let area = std::f64::consts::PI * r * r;
    // Oversample by the mean acceptance rate so a soft rim still delivers
    // roughly `density` dots per pixel instead of thinning the whole brush.
    // Dots are placed with `dist = sqrt(u) * r`, so `t` is uniform on [0, 1]
    // and the mean of the smoothstep ramp is exactly 0.5.
    let mean_keep = 1.0 - strength * 0.5;
    let count = ((area * density.clamp(0.0, 1.0) / mean_keep.max(0.25)) as i32).clamp(1, 40000);
    let mut painted = 0;
    for _ in 0..count {
        let angle = random() * std::f64::consts::PI * 2.0;
        let dist = random().sqrt() * r;
        if strength > 0.0 {
            let t = dist / r;
            let ramp = t * t * (3.0 - 2.0 * t);
            if random() > 1.0 - strength * ramp {
                continue;
            }
        }
        let px = cx + angle.cos() * dist;
        let py = cy + angle.sin() * dist;
        if canvas.set_pixel(px, py, color, 1.0) {
            painted += 1;
        }
    }
    painted
}

/// Composite an RGBA source image onto the canvas.
#[allow(clippy::too_many_arguments)]
pub fn import_image(
    canvas: &mut Canvas,
    src: &image::RgbaImage,
    dst_x: i32,
    dst_y: i32,
    dst_w: Option<i32>,
    dst_h: Option<i32>,
    opacity: f64,
    smooth: bool,
) -> i32 {
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    let dw = dst_w.unwrap_or(sw).max(1);
    let dh = dst_h.unwrap_or(sh).max(1);
    let mut painted = 0;
    let sample = |x: f64, y: f64| -> Rgba {
        let x = x.clamp(0.0, (sw - 1).max(0) as f64);
        let y = y.clamp(0.0, (sh - 1).max(0) as f64);
        if !smooth || (dw == sw && dh == sh) {
            let p = src.get_pixel(x.round() as u32, y.round() as u32);
            return [p[0], p[1], p[2], p[3]];
        }
        let x0 = x.floor() as u32;
        let y0 = y.floor() as u32;
        let x1 = (x0 + 1).min(src.width() - 1);
        let y1 = (y0 + 1).min(src.height() - 1);
        let (fx, fy) = (x - x0 as f64, y - y0 as f64);
        let a = src.get_pixel(x0, y0).0;
        let b = src.get_pixel(x1, y0).0;
        let c = src.get_pixel(x0, y1).0;
        let d = src.get_pixel(x1, y1).0;
        mix_color(mix_color(a, b, fx), mix_color(c, d, fx), fy)
    };
    for y in 0..dh {
        for x in 0..dw {
            let sx = (x as f64 + 0.5) * (sw as f64 / dw as f64) - 0.5;
            let sy = (y as f64 + 0.5) * (sh as f64 / dh as f64) - 0.5;
            let mut color = sample(sx, sy);
            if color[3] == 0 {
                continue;
            }
            let a = (color[3] as f64 / 255.0) * opacity;
            color[3] = 255;
            if canvas.set_pixel((dst_x + x) as f64, (dst_y + y) as f64, color, a) {
                painted += 1;
            }
        }
    }
    painted
}

/// Average RGBA color over a region (including transparent pixels as-is).
pub fn average_color(canvas: &Canvas, rect: Rect) -> Option<Rgba> {
    let r = clamp_rect(rect, canvas.width, canvas.height);
    if r.w <= 0 || r.h <= 0 {
        return None;
    }
    let mut sum = [0u64; 4];
    let mut count = 0u64;
    for py in r.y..r.y + r.h {
        for px in r.x..r.x + r.w {
            if let Some(p) = canvas.get_pixel(px, py) {
                for i in 0..4 {
                    sum[i] += p[i] as u64;
                }
                count += 1;
            }
        }
    }
    if count == 0 {
        return None;
    }
    Some([
        (sum[0] / count) as u8,
        (sum[1] / count) as u8,
        (sum[2] / count) as u8,
        (sum[3] / count) as u8,
    ])
}

/// Replace all colors within tolerance of `from` in a region.
pub fn replace_color(canvas: &mut Canvas, rect: Rect, from: Rgba, to: Rgba, tolerance: f64) -> i32 {
    let r = clamp_rect(rect, canvas.width, canvas.height);
    let mut painted = 0;
    for py in r.y..r.y + r.h {
        for px in r.x..r.x + r.w {
            let index = (py as usize * canvas.width + px as usize) * 4;
            let pixel = [
                canvas.data[index],
                canvas.data[index + 1],
                canvas.data[index + 2],
                canvas.data[index + 3],
            ];
            if colors_within(pixel, from, tolerance) {
                canvas.data[index..index + 4].copy_from_slice(&to);
                painted += 1;
            }
        }
    }
    painted
}
