//! The RGBA raster engine behind `draw_picture`.
//!
//! Every paint operation funnels through [`Canvas::set_pixel`], so blending,
//! opacity, antialias coverage and symmetry apply uniformly to primitives,
//! fills, sprites and text. Effects and transforms live here too; the action
//! dispatcher in `super` only parses arguments and formats receipts.

use std::collections::HashMap;
use std::io::Write;

use anyhow::{Result, anyhow};
use flate2::{Compression, write::ZlibEncoder};

use super::color::{
    BlendMode, Palette, Rect, Rgba, Symmetry, blend_channel, chaikin, clamp, clamp_int, clamp_rect,
    color_key, colors_equal, colors_within, distance_to_segment, glyph, hsl_to_rgb, mix_color,
    mulberry32, palette_preset, parse_color, points_bbox, rgb_to_hsl, sample_bezier,
};

/// Smallest accepted canvas side.
pub const MIN_DIMENSION: usize = 8;
/// Largest accepted canvas side.
pub const MAX_DIMENSION: usize = 1024;
/// Default dark canvas color.
pub const DEFAULT_BACKGROUND: Rgba = [16, 16, 24, 255];

/// A persistent RGBA canvas plus the per-canvas paint settings.
#[derive(Clone)]
pub struct Canvas {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
    pub background: Rgba,
    pub blend: BlendMode,
    pub opacity: f64,
    pub antialias: bool,
    pub symmetry: Symmetry,
    pub palette: Palette,
}

impl Canvas {
    /// Allocate a canvas filled with `background`.
    pub fn new(width: usize, height: usize, background: Rgba) -> Result<Self> {
        if width < MIN_DIMENSION || height < MIN_DIMENSION {
            anyhow::bail!(
                "canvas dimensions must be integers >= {MIN_DIMENSION} (got {width}x{height})"
            );
        }
        if width > MAX_DIMENSION || height > MAX_DIMENSION {
            anyhow::bail!(
                "canvas dimensions must be <= {MAX_DIMENSION} (got {width}x{height}) — \
                 split the artwork into regions or lower width/height"
            );
        }
        let mut data = vec![0u8; width * height * 4];
        for pixel in data.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&background);
        }
        Ok(Self {
            width,
            height,
            data,
            background,
            blend: BlendMode::Normal,
            opacity: 1.0,
            antialias: true,
            symmetry: Symmetry::Off,
            palette: Palette::new(),
        })
    }

    /// Restore a canvas from raw pixel bytes (state-file fallback).
    pub fn from_raw(width: usize, height: usize, background: Rgba, bytes: &[u8]) -> Result<Self> {
        let mut canvas = Self::new(width, height, background)?;
        if bytes.len() != canvas.data.len() {
            anyhow::bail!("corrupt state: raw pixel data length mismatch");
        }
        canvas.data.copy_from_slice(bytes);
        Ok(canvas)
    }

    /// Restore a canvas from RLE runs of `[count, r, g, b, a]`.
    pub fn from_rle(width: usize, height: usize, background: Rgba, flat: &[u64]) -> Result<Self> {
        let mut canvas = Self::new(width, height, background)?;
        decode_rle(flat, width * height, &mut canvas.data)?;
        Ok(canvas)
    }

    /// Resolve a color string: palette key (bare or `@`-prefixed), hex or name.
    pub fn resolve_color(&self, input: &str) -> Result<Rgba> {
        let trimmed = input.trim();
        let key = trimmed
            .strip_prefix('@')
            .unwrap_or(trimmed)
            .to_ascii_lowercase();
        if let Some(color) = self.palette.get(&key) {
            return Ok(*color);
        }
        parse_color(trimmed).ok_or_else(|| {
            anyhow!(
                "unknown color '{input}' — use hex like #ff00aa, a color name, or a palette \
                 entry (add one with action=palette or action=palette_preset)"
            )
        })
    }

    /// Resolve a color without failing (used for optional arguments).
    pub fn lookup_color(&self, input: &str) -> Option<Rgba> {
        self.resolve_color(input).ok()
    }

    /// Register a palette entry under a short reusable key.
    pub fn set_palette(&mut self, name: &str, color: &str) -> Result<Rgba> {
        let key = name
            .trim()
            .strip_prefix('@')
            .unwrap_or(name)
            .to_ascii_lowercase();
        let valid = (1..=24).contains(&key.len())
            && key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-.".contains(&b));
        if !valid {
            anyhow::bail!(
                "palette name '{name}' must be 1-24 chars of a-z 0-9 _ . - (got '{key}')"
            );
        }
        let resolved = self.resolve_color(color)?;
        self.palette.insert(key, resolved);
        Ok(resolved)
    }

    /// Load all colors of a preset into the palette.
    pub fn load_preset(&mut self, name: &str) -> Result<usize> {
        let colors = palette_preset(name).ok_or_else(|| {
            anyhow!(
                "unknown palette preset '{name}' — available: {} (pass preset=<name>)",
                super::color::preset_names().join(", ")
            )
        })?;
        for (key, value) in colors {
            if let Some(color) = parse_color(value) {
                self.palette.insert((*key).to_string(), color);
            }
        }
        Ok(colors.len())
    }

    /// Pixel at an integer position, or `None` when outside the canvas.
    pub fn get_pixel(&self, x: i32, y: i32) -> Option<Rgba> {
        if x < 0 || y < 0 || x >= self.width as i32 || y >= self.height as i32 {
            return None;
        }
        let index = (y as usize * self.width + x as usize) * 4;
        Some([
            self.data[index],
            self.data[index + 1],
            self.data[index + 2],
            self.data[index + 3],
        ])
    }

    /// Paint one pixel, honoring symmetry, blending, opacity and coverage.
    pub fn set_pixel(&mut self, x: f64, y: f64, color: Rgba, coverage: f64) -> bool {
        if !x.is_finite() || !y.is_finite() {
            return false;
        }
        let px = x.round() as i32;
        let py = y.round() as i32;
        if px < 0 || py < 0 || px >= self.width as i32 || py >= self.height as i32 {
            return false;
        }
        let covered = if self.antialias {
            clamp(coverage, 0.0, 1.0)
        } else if coverage >= 0.5 {
            1.0
        } else {
            0.0
        };
        if covered <= 0.0 {
            return false;
        }

        let xs: &[i32] = match self.symmetry {
            Symmetry::X | Symmetry::Xy => &[px, self.width as i32 - 1 - px],
            _ => &[px],
        };
        let ys: &[i32] = match self.symmetry {
            Symmetry::Y | Symmetry::Xy => &[py, self.height as i32 - 1 - py],
            _ => &[py],
        };
        let mut painted = false;
        for &mx in xs {
            for &my in ys {
                if mx < 0 || my < 0 || mx >= self.width as i32 || my >= self.height as i32 {
                    continue;
                }
                self.composite_at((my as usize * self.width + mx as usize) * 4, color, covered);
                painted = true;
            }
        }
        painted
    }

    fn composite_at(&mut self, index: usize, color: Rgba, coverage: f64) {
        let k = clamp(coverage * self.opacity, 0.0, 1.0);
        if k <= 0.0 {
            return;
        }
        if self.blend == BlendMode::Replace {
            let dst_alpha = self.data[index + 3] as f64 / 255.0;
            for channel in 0..4 {
                let dst = self.data[index + channel] as f64;
                self.data[index + channel] =
                    (dst + (color[channel] as f64 - dst) * k).round() as u8;
            }
            let src_alpha = color[3] as f64 / 255.0;
            self.data[index + 3] =
                ((dst_alpha + (src_alpha - dst_alpha) * k) * 255.0).round() as u8;
            return;
        }

        let sa = (color[3] as f64 / 255.0) * k;
        if sa <= 0.0 {
            return;
        }
        let da = self.data[index + 3] as f64 / 255.0;
        let out_a = sa + da * (1.0 - sa);
        if out_a <= 0.0 {
            self.data[index..index + 4].fill(0);
            return;
        }
        let keep = da * (1.0 - sa);
        for channel in 0..3 {
            let dst = self.data[index + channel] as f64;
            let blended = blend_channel(self.blend, dst as u8, color[channel]);
            self.data[index + channel] = ((blended * sa + dst * keep) / out_a)
                .round()
                .clamp(0.0, 255.0) as u8;
        }
        self.data[index + 3] = (out_a * 255.0).round().clamp(0.0, 255.0) as u8;
    }

    fn stroke_coverage(&self, distance: f64, thickness: f64) -> f64 {
        let half = 0.5_f64.max(thickness / 2.0);
        if !self.antialias {
            if distance <= half { 1.0 } else { 0.0 }
        } else {
            clamp(half + 0.5 - distance, 0.0, 1.0)
        }
    }

    /// Filled rectangle or (thick) outline.
    #[allow(clippy::too_many_arguments)] // geometry + paint stay positional; a params struct adds ceremony, not clarity.
    pub fn fill_rect(
        &mut self,
        x: f64,
        y: f64,
        w: f64,
        h: f64,
        color: Rgba,
        filled: bool,
        thickness: f64,
    ) -> i32 {
        let left = x.round() as i32;
        let top = y.round() as i32;
        let right = (x + w).round() as i32;
        let bottom = (y + h).round() as i32;
        if right <= left || bottom <= top {
            return 0;
        }
        if !filled {
            let points = [
                [left as f64, top as f64],
                [(right - 1) as f64, top as f64],
                [(right - 1) as f64, (bottom - 1) as f64],
                [left as f64, (bottom - 1) as f64],
                [left as f64, top as f64],
            ];
            return self.stroke_polyline(&points, color, thickness, false, false);
        }
        let mut painted = 0;
        // Clip against the canvas on each axis independently: the row loop walks
        // y between top/bottom, the column loop walks x between left/right.
        // Sharing `left` as both bounds silently painted the wrong region for
        // any rect with x != y, and nothing at all once x > y.
        let y0 = top.max(0);
        let y1 = bottom.min(self.height as i32);
        let x0 = left.max(0);
        let x1 = right.min(self.width as i32);
        for py in y0..y1 {
            for px in x0..x1 {
                if self.set_pixel(px as f64, py as f64, color, 1.0) {
                    painted += 1;
                }
            }
        }
        painted
    }

    /// Antialiased straight line of arbitrary thickness.
    pub fn draw_line(
        &mut self,
        x0: f64,
        y0: f64,
        x1: f64,
        y1: f64,
        color: Rgba,
        thickness: f64,
    ) -> i32 {
        let pad = (thickness / 2.0).ceil() as i32 + 2;
        let min_x = 0.max((x0.min(x1)).floor() as i32 - pad);
        let max_x = (self.width as i32 - 1).min((x0.max(x1)).ceil() as i32 + pad);
        let min_y = 0.max((y0.min(y1)).floor() as i32 - pad);
        let max_y = (self.height as i32 - 1).min((y0.max(y1)).ceil() as i32 + pad);
        let mut painted = 0;
        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let distance = distance_to_segment(px as f64, py as f64, x0, y0, x1, y1);
                let coverage = self.stroke_coverage(distance, thickness);
                if coverage > 0.0 && self.set_pixel(px as f64, py as f64, color, coverage) {
                    painted += 1;
                }
            }
        }
        painted
    }

    /// Polyline through points, optionally Chaikin-smoothed and closed.
    pub fn stroke_polyline(
        &mut self,
        points: &[[f64; 2]],
        color: Rgba,
        thickness: f64,
        smooth: bool,
        closed: bool,
    ) -> i32 {
        if points.is_empty() {
            return 0;
        }
        let mut path = points.to_vec();
        if smooth && path.len() >= 3 {
            if closed {
                path.push(path[0]);
            }
            path = chaikin(&path, 2);
            if closed {
                path.pop();
            }
        }
        if path.len() == 1 {
            return i32::from(self.set_pixel(path[0][0], path[0][1], color, 1.0));
        }
        let mut painted = 0;
        let segments = if closed { path.len() } else { path.len() - 1 };
        for i in 0..segments {
            let [ax, ay] = path[i];
            let [bx, by] = path[(i + 1) % path.len()];
            painted += self.draw_line(ax, ay, bx, by, color, thickness);
        }
        // Round caps keep thick joints from pinching.
        if thickness > 1.0 {
            for [px, py] in &path {
                painted += self.draw_circle(*px, *py, thickness / 2.0, color, true, thickness);
            }
        }
        painted
    }

    /// Filled polygon with analytic horizontal and 4x vertical antialiasing.
    pub fn fill_polygon(&mut self, points: &[[f64; 2]], color: Rgba) -> i32 {
        if points.len() < 3 {
            return 0;
        }
        let bbox = points_bbox(points);
        // `points_bbox` stores integer spans, so the inclusive pixel range is
        // [x, x + w] / [y, y + h] clamped to the canvas.
        let min_y = 0.max(bbox.y);
        let max_y = (self.height as i32 - 1).min(bbox.y + bbox.h);
        let min_x = 0.max(bbox.x);
        let max_x = (self.width as i32 - 1).min(bbox.x + bbox.w);
        if max_x < min_x || max_y < min_y {
            return 0;
        }
        let width = (max_x - min_x + 1) as usize;
        let mut row = vec![0f32; width];
        let mut painted = 0;
        for py in min_y..=max_y {
            row.fill(0.0);
            for sub in 0..4 {
                let scan_y = py as f64 + (sub as f64 + 0.5) / 4.0;
                let mut crossings = Vec::new();
                let mut j = points.len() - 1;
                for i in 0..points.len() {
                    let [xi, yi] = points[i];
                    let [xj, yj] = points[j];
                    if (yi <= scan_y && yj > scan_y) || (yj <= scan_y && yi > scan_y) {
                        crossings.push(xi + ((scan_y - yi) / (yj - yi)) * (xj - xi));
                    }
                    j = i;
                }
                crossings.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
                for pair in crossings.as_chunks::<2>().0 {
                    let (xa, xb) = (pair[0], pair[1]);
                    let from = min_x.max(xa.floor() as i32);
                    let to = max_x.min((xb.ceil() as i32) - 1);
                    for px in from..=to {
                        let overlap = (xb.min(px as f64 + 1.0) - xa.max(px as f64)).max(0.0);
                        row[(px - min_x) as usize] += (overlap * 0.25) as f32;
                    }
                }
            }
            for px in min_x..=max_x {
                let coverage = row[(px - min_x) as usize];
                if coverage > 0.0
                    && self.set_pixel(
                        px as f64,
                        py as f64,
                        color,
                        clamp(coverage as f64, 0.0, 1.0),
                    )
                {
                    painted += 1;
                }
            }
        }
        painted
    }

    /// Circle by pixel-center distance; `filled` paints a disc.
    pub fn draw_circle(
        &mut self,
        cx: f64,
        cy: f64,
        radius: f64,
        color: Rgba,
        filled: bool,
        thickness: f64,
    ) -> i32 {
        self.draw_ellipse(cx, cy, radius, radius, color, filled, thickness, 0.0)
    }

    /// Ellipse, optionally rotated by `angle_deg`.
    #[allow(clippy::too_many_arguments)] // geometry + paint stay positional, same rationale as fill_rect.
    pub fn draw_ellipse(
        &mut self,
        cx: f64,
        cy: f64,
        rx: f64,
        ry: f64,
        color: Rgba,
        filled: bool,
        thickness: f64,
        angle_deg: f64,
    ) -> i32 {
        let ax = 0.01_f64.max(rx.abs());
        let ay = 0.01_f64.max(ry.abs());
        let rad = angle_deg * std::f64::consts::PI / 180.0;
        let (cos, sin) = (rad.cos(), rad.sin());
        let reach = (ax.max(ay) + thickness).ceil() as i32;
        let min_x = 0.max(cx.floor() as i32 - reach);
        let max_x = (self.width as i32 - 1).min(cx.ceil() as i32 + reach);
        let min_y = 0.max(cy.floor() as i32 - reach);
        let max_y = (self.height as i32 - 1).min(cy.ceil() as i32 + reach);
        let scale = ax.min(ay);
        let mut painted = 0;
        for py in min_y..=max_y {
            for px in min_x..=max_x {
                let dx = px as f64 - cx;
                let dy = py as f64 - cy;
                let lx = (dx * cos + dy * sin) / ax;
                let ly = (-dx * sin + dy * cos) / ay;
                let radial = lx.hypot(ly);
                let distance = (radial - 1.0) * scale;
                let coverage = if filled {
                    if self.antialias {
                        clamp(0.5 - distance, 0.0, 1.0)
                    } else if distance <= 0.5 {
                        1.0
                    } else {
                        0.0
                    }
                } else {
                    self.stroke_coverage(distance.abs(), thickness)
                };
                if coverage > 0.0 && self.set_pixel(px as f64, py as f64, color, coverage) {
                    painted += 1;
                }
            }
        }
        painted
    }

    /// Quadratic or cubic Bézier, sampled then stroked.
    pub fn draw_curve(
        &mut self,
        points: &[[f64; 2]],
        color: Rgba,
        thickness: f64,
        steps: usize,
    ) -> i32 {
        if points.len() < 3 {
            return self.stroke_polyline(points, color, thickness, false, false);
        }
        self.stroke_polyline(
            &sample_bezier(points, steps),
            color,
            thickness,
            false,
            false,
        )
    }

    /// Flood fill with channel tolerance; returns the number of pixels painted.
    pub fn flood_fill(
        &mut self,
        x: f64,
        y: f64,
        color: Rgba,
        tolerance: f64,
        diagonal: bool,
    ) -> Result<i32> {
        let (start_x, start_y) = (x.round() as i32, y.round() as i32);
        let start = self.get_pixel(start_x, start_y).ok_or_else(|| {
            anyhow!(
                "fill point ({start_x}, {start_y}) is outside the {}x{} canvas",
                self.width,
                self.height
            )
        })?;
        if tolerance == 0.0 && colors_equal(start, color) {
            anyhow::bail!(
                "fill point ({start_x}, {start_y}) already has that color — nothing to fill; \
                 pick a different color or a point inside the region you want to recolor"
            );
        }
        let mut visited = vec![false; self.width * self.height];
        let mut stack = vec![start_y as usize * self.width + start_x as usize];
        visited[stack[0]] = true;
        let neighbors: &[(i32, i32)] = if diagonal {
            &[
                (1, 0),
                (-1, 0),
                (0, 1),
                (0, -1),
                (1, 1),
                (1, -1),
                (-1, 1),
                (-1, -1),
            ]
        } else {
            &[(1, 0), (-1, 0), (0, 1), (0, -1)]
        };
        let mut painted = 0;
        while let Some(index) = stack.pop() {
            let px = (index % self.width) as i32;
            let py = (index / self.width) as i32;
            let Some(current) = self.get_pixel(px, py) else {
                continue;
            };
            if !colors_within(start, current, tolerance) {
                continue;
            }
            if self.set_pixel(px as f64, py as f64, color, 1.0) {
                painted += 1;
            }
            for &(dx, dy) in neighbors {
                let nx = px + dx;
                let ny = py + dy;
                if nx < 0 || ny < 0 || nx >= self.width as i32 || ny >= self.height as i32 {
                    continue;
                }
                let next = ny as usize * self.width + nx as usize;
                if visited[next] {
                    continue;
                }
                visited[next] = true;
                if let Some(sample) = self.get_pixel(nx, ny)
                    && colors_within(start, sample, tolerance)
                {
                    stack.push(next);
                }
            }
        }
        Ok(painted)
    }

    /// Clone pixel data and paint settings (used by undo/redo and transforms).
    pub fn clone_with_settings(&self) -> Self {
        Self {
            data: self.data.clone(),
            ..self.clone()
        }
    }

    /// Fill the whole canvas back with the background color.
    pub fn clear(&mut self) {
        for pixel in self.data.as_chunks_mut::<4>().0 {
            pixel.copy_from_slice(&self.background);
        }
    }

    /// Copy `rect` back from a same-layout pixel buffer, bypassing blend and
    /// opacity entirely.
    ///
    /// `erase` needs a hard copy rather than a paint: blending the backdrop
    /// back in would leave a ghost of whatever was being removed, and an
    /// erased region must land on the *actual* pixels that were there — a
    /// gradient backdrop, for one — not on one flat color standing in for it.
    pub fn restore_from(&mut self, rect: Rect, source: &[u8]) -> i32 {
        let r = clamp_rect(rect, self.width, self.height);
        if r.w <= 0 || r.h <= 0 || source.len() != self.data.len() {
            return 0;
        }
        let mut painted = 0;
        for y in r.y..r.y + r.h {
            for x in r.x..r.x + r.w {
                let index = (y as usize * self.width + x as usize) * 4;
                self.data[index..index + 4].copy_from_slice(&source[index..index + 4]);
                painted += 1;
            }
        }
        painted
    }

    /// Tight bounding box of pixels that differ from the background.
    pub fn content_bounds(&self) -> Option<Rect> {
        let (mut min_x, mut min_y) = (self.width as i32, self.height as i32);
        let (mut max_x, mut max_y) = (-1, -1);
        for y in 0..self.height {
            for x in 0..self.width {
                let index = (y * self.width + x) * 4;
                let differs = (0..4).any(|c| self.data[index + c] != self.background[c]);
                if !differs {
                    continue;
                }
                min_x = min_x.min(x as i32);
                min_y = min_y.min(y as i32);
                max_x = max_x.max(x as i32);
                max_y = max_y.max(y as i32);
            }
        }
        (max_x >= 0).then_some(Rect {
            x: min_x,
            y: min_y,
            w: max_x - min_x + 1,
            h: max_y - min_y + 1,
        })
    }
}

/// Encode runs as `[count, r, g, b, a, ...]`.
pub fn encode_rle(data: &[u8]) -> Vec<u64> {
    let mut flat = Vec::new();
    if data.is_empty() {
        return flat;
    }
    let mut run = 1u64;
    for i in (4..data.len()).step_by(4) {
        if data[i..i + 4] == data[i - 4..i] {
            run += 1;
            continue;
        }
        flat.extend_from_slice(&[
            run,
            data[i - 4] as u64,
            data[i - 3] as u64,
            data[i - 2] as u64,
            data[i - 1] as u64,
        ]);
        run = 1;
    }
    let last = data.len() - 4;
    flat.extend_from_slice(&[
        run,
        data[last] as u64,
        data[last + 1] as u64,
        data[last + 2] as u64,
        data[last + 3] as u64,
    ]);
    flat
}

/// Decode RLE runs into raw RGBA bytes, validating the run budget.
pub fn decode_rle(flat: &[u64], pixel_count: usize, out: &mut [u8]) -> Result<()> {
    let mut offset = 0usize;
    for run in flat.as_chunks::<5>().0 {
        let count = run[0] as usize;
        if count == 0 || offset + count > pixel_count || run[1..].iter().any(|v| *v > 255) {
            anyhow::bail!("corrupt RLE data: run length or color out of bounds");
        }
        for _ in 0..count {
            let base = offset * 4;
            for c in 0..4 {
                out[base + c] = run[c + 1] as u8;
            }
            offset += 1;
        }
    }
    if offset != pixel_count {
        anyhow::bail!("corrupt RLE data: pixel count mismatch");
    }
    Ok(())
}

/// CRC32 table, built once on first PNG write.
fn crc32(bytes: &[u8]) -> u32 {
    use std::sync::OnceLock;
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (n, entry) in table.iter_mut().enumerate() {
            let mut c = n as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb88320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *entry = c;
        }
        table
    });
    let mut crc = 0xffff_ffffu32;
    for byte in bytes {
        crc = table[((crc ^ *byte as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    crc ^ 0xffff_ffff
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut checksum = Vec::with_capacity(4 + data.len());
    checksum.extend_from_slice(kind);
    checksum.extend_from_slice(data);
    out.extend_from_slice(&crc32(&checksum).to_be_bytes());
}

/// Minimal RGBA, 8-bit, non-interlaced PNG encoder (zlib via flate2).
pub fn encode_png(width: usize, height: usize, rgba: &[u8]) -> Result<Vec<u8>> {
    let stride = width * 4;
    let mut raw = Vec::with_capacity((stride + 1) * height);
    for row in rgba.chunks_exact(stride) {
        raw.push(0); // filter type: none
        raw.extend_from_slice(row);
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&raw)?;
    let compressed = encoder.finish()?;

    let mut out = Vec::with_capacity(compressed.len() + 128);
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(width as u32).to_be_bytes());
    ihdr.extend_from_slice(&(height as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"IDAT", &compressed);
    png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

/// Nearest-neighbour magnification with an optional magenta guide grid.
pub fn scale_rgba(
    width: usize,
    height: usize,
    rgba: &[u8],
    scale: usize,
    grid: usize,
) -> (usize, usize, Vec<u8>) {
    let factor = scale.max(1);
    let out_w = width * factor;
    let out_h = height * factor;
    let mut out = vec![0u8; out_w * out_h * 4];
    for y in 0..out_h {
        let sy = y / factor;
        for x in 0..out_w {
            let sx = x / factor;
            let src = (sy * width + sx) * 4;
            let dst = (y * out_w + x) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    if grid >= 1 && factor >= 2 {
        for gy in (0..height).step_by(grid) {
            let y = gy * factor;
            for x in 0..out_w {
                out[(y * out_w + x) * 4..(y * out_w + x) * 4 + 4]
                    .copy_from_slice(&[255, 0, 255, 255]);
            }
        }
        for gx in (0..width).step_by(grid) {
            let x = gx * factor;
            for y in 0..out_h {
                out[(y * out_w + x) * 4..(y * out_w + x) * 4 + 4]
                    .copy_from_slice(&[255, 0, 255, 255]);
            }
        }
    }
    (out_w, out_h, out)
}

/// Rendered PNG plus the effective scale, returned by `view`/`save`.
pub struct PngResult {
    pub bytes: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub scale: usize,
}

fn auto_scale(width: usize, height: usize) -> usize {
    (512 / width.max(height).max(1)).clamp(1, 8)
}

/// Render a canvas region to PNG, with optional magnify and guide grid.
pub fn render_png(
    canvas: &Canvas,
    region: Rect,
    scale: Option<f64>,
    grid: usize,
) -> Result<PngResult> {
    const MAX_PREVIEW_SIDE: usize = 1024;
    let region = clamp_rect(region, canvas.width, canvas.height);
    let mut cropped = vec![0u8; (region.w as usize) * (region.h as usize) * 4];
    for y in 0..region.h as usize {
        let src = ((region.y as usize + y) * canvas.width + region.x as usize) * 4;
        let dst = y * region.w as usize * 4;
        cropped[dst..dst + region.w as usize * 4]
            .copy_from_slice(&canvas.data[src..src + region.w as usize * 4]);
    }
    let mut scale = scale
        .map(|value| clamp_int(value, 1, 32) as usize)
        .unwrap_or_else(|| auto_scale(region.w as usize, region.h as usize))
        .clamp(1, 32);
    while scale > 1 && region.w.max(region.h) as usize * scale > MAX_PREVIEW_SIDE {
        scale -= 1;
    }
    let grid = grid.clamp(0, 64);
    let (width, height, data) =
        scale_rgba(region.w as usize, region.h as usize, &cropped, scale, grid);
    Ok(PngResult {
        bytes: encode_png(width, height, &data)?,
        width,
        height,
        scale,
    })
}

/// One entry of a region's color histogram.
#[derive(Clone, Debug)]
pub struct ColorCount {
    pub count: usize,
    pub hex: String,
}

/// Color census of a region, used by `inspect` and `status`.
#[derive(Clone, Debug)]
pub struct Histogram {
    pub total: usize,
    pub unique: usize,
    pub top: Vec<ColorCount>,
}

/// Count colors in a region, keeping the most frequent `limit` entries.
pub fn region_histogram(canvas: &Canvas, rect: Rect, limit: usize) -> Histogram {
    use std::collections::HashMap;

    let r = clamp_rect(rect, canvas.width, canvas.height);
    let mut counts: HashMap<String, (Rgba, usize)> = HashMap::new();
    for py in r.y..r.y + r.h {
        for px in r.x..r.x + r.w {
            let index = (py as usize * canvas.width + px as usize) * 4;
            let color = [
                canvas.data[index],
                canvas.data[index + 1],
                canvas.data[index + 2],
                canvas.data[index + 3],
            ];
            counts
                .entry(super::color::color_key(color))
                .and_modify(|entry| entry.1 += 1)
                .or_insert((color, 1));
        }
    }
    let unique = counts.len();
    let mut top: Vec<ColorCount> = counts
        .into_values()
        .map(|(color, count)| ColorCount {
            hex: super::color::format_color_full(color),
            count,
        })
        .collect();
    top.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.hex.cmp(&b.hex)));
    top.truncate(limit.max(1));
    Histogram {
        total: (r.w as usize) * (r.h as usize),
        unique,
        top,
    }
}

/// Downsample into a character grid: one symbol per distinct color, with a legend.
///
/// Each cell takes the *most common* sampled color rather than an average, so
/// thin outlines and small details survive the downsample.
pub fn render_ascii_preview(canvas: &Canvas, max_cols: usize) -> (String, String) {
    const INDEX_CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let max_cols = max_cols.max(8).min(canvas.width);
    let cols = max_cols.max(1);
    let rows = ((cols * canvas.height) / (canvas.width * 2)).max(1);
    let cell_w = canvas.width as f64 / cols as f64;
    let cell_h = canvas.height as f64 / rows as f64;

    let bg_key = color_key(canvas.background);
    let mut symbols: HashMap<String, String> = HashMap::new();
    symbols.insert(bg_key.clone(), " ".to_string());
    let mut legend: Vec<String> = Vec::new();

    let mut lines = Vec::with_capacity(rows);
    for cy in 0..rows {
        let mut line = String::with_capacity(cols);
        for cx in 0..cols {
            let x0 = (cx as f64 * cell_w).floor() as i32;
            let y0 = (cy as f64 * cell_h).floor() as i32;
            let x1 = (((cx + 1) as f64 * cell_w).floor() as i32 - 1)
                .min(canvas.width as i32 - 1)
                .max(x0);
            let y1 = (((cy + 1) as f64 * cell_h).floor() as i32 - 1)
                .min(canvas.height as i32 - 1)
                .max(y0);
            let mx = (x0 + x1) / 2;
            let my = (y0 + y1) / 2;
            let samples = [
                [mx, my],
                [x0, y0],
                [x1, y0],
                [x0, y1],
                [x1, y1],
                [(x0 + mx) / 2, (y0 + my) / 2],
                [(mx + x1) / 2, (my + y1) / 2],
            ];
            let mut counts: HashMap<String, (Rgba, usize)> = HashMap::new();
            for [sx, sy] in samples {
                if let Some(color) = canvas.get_pixel(sx, sy) {
                    let key = color_key(color);
                    counts
                        .entry(key)
                        .and_modify(|entry| entry.1 += 1)
                        .or_insert((color, 1));
                }
            }
            let best = counts
                .values()
                .max_by_key(|entry| entry.1)
                .map(|entry| entry.0);
            let Some(color) = best else {
                line.push(' ');
                continue;
            };
            let key = color_key(color);
            let symbol = if let Some(symbol) = symbols.get(&key) {
                symbol.clone()
            } else if symbols.len() - 1 < INDEX_CHARS.len() {
                let symbol = (INDEX_CHARS[symbols.len() - 1] as char).to_string();
                symbols.insert(key, symbol.clone());
                legend.push(format!(
                    "{symbol}:{}",
                    super::color::format_color_full(color)
                ));
                symbol
            } else {
                "?".to_string()
            };
            line.push_str(&symbol);
        }
        lines.push(line);
    }
    let legend_text = if legend.is_empty() {
        String::new()
    } else {
        format!(
            "bg:{} {}",
            super::color::format_color_full(canvas.background),
            legend.join(" ")
        )
    };
    (lines.join("\n"), legend_text)
}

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

/// Multiline 3x5 pixel-font label; `\n` starts a new 6px line.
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
            for c in 0..3 {
                let value = ((channels[c][i] as f64 / a) * 255.0).round();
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
    let falloff = falloff.clamp(0.0, 1.0);
    let mut random = mulberry32(seed);
    let area = std::f64::consts::PI * r * r;
    // Oversample by the mean acceptance rate so a soft rim still delivers
    // roughly `density` dots per pixel instead of thinning the whole brush.
    let mean_keep = 1.0 - falloff * 0.5;
    let count = ((area * density.clamp(0.0, 1.0) / mean_keep.max(0.25)) as i32).clamp(1, 40000);
    let mut painted = 0;
    for _ in 0..count {
        let angle = random() * std::f64::consts::PI * 2.0;
        let dist = random().sqrt() * r;
        if falloff > 0.0 {
            let t = dist / r;
            if random() > 1.0 - falloff * t * t {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn canvas() -> Canvas {
        Canvas::new(32, 16, DEFAULT_BACKGROUND).unwrap()
    }

    #[test]
    fn rle_round_trips_a_solid_canvas() {
        let mut canvas = canvas();
        canvas.set_palette("red", "#ff0000").unwrap();
        canvas.fill_rect(2.0, 2.0, 4.0, 3.0, [255, 0, 0, 255], true, 1.0);
        let runs = encode_rle(&canvas.data);
        let mut restored = Canvas::new(32, 16, DEFAULT_BACKGROUND).unwrap();
        decode_rle(&runs, 32 * 16, &mut restored.data).unwrap();
        assert_eq!(restored.data, canvas.data);
        assert!(runs.len() * 4 <= canvas.data.len());
    }

    #[test]
    fn png_has_valid_signature_and_ihdr_dimensions() {
        let rgba = [1u8, 2, 3, 255].repeat(64);
        let bytes = encode_png(8, 8, &rgba).unwrap();
        assert_eq!(
            &bytes[..8],
            &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
        );
        assert_eq!(
            u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
            8
        );
        assert_eq!(&bytes[12..16], b"IHDR");
    }

    #[test]
    fn symmetry_and_blending_apply_to_every_pixel() {
        let mut canvas = canvas();
        canvas.symmetry = Symmetry::Xy;
        canvas.set_pixel(0.0, 0.0, [255, 0, 0, 255], 1.0);
        assert_eq!(canvas.get_pixel(31, 0), Some([255, 0, 0, 255]));
        assert_eq!(canvas.get_pixel(0, 15), Some([255, 0, 0, 255]));
        assert_eq!(canvas.get_pixel(31, 15), Some([255, 0, 0, 255]));
        canvas.symmetry = Symmetry::Off;
        canvas.blend = BlendMode::Normal;
        canvas.set_pixel(5.0, 5.0, [255, 0, 0, 128], 1.0);
        let pixel = canvas.get_pixel(5, 5).unwrap();
        // Source-over onto the opaque background: the red channel blends in
        // (~50% of 255 over the dark bg) while the result stays opaque.
        assert!(pixel[0] > 100, "red blended in: {pixel:?}");
        assert!(
            pixel[1] < 60 && pixel[2] < 60,
            "green/blue stay low: {pixel:?}"
        );
        assert_eq!(pixel[3], 255, "opaque background keeps the pixel opaque");
    }

    #[test]
    fn flood_fill_respects_tolerance_and_reports_empty_regions() {
        let mut canvas = canvas();
        canvas.fill_rect(0.0, 0.0, 8.0, 8.0, [255, 0, 0, 255], true, 1.0);
        assert_eq!(
            canvas
                .flood_fill(2.0, 2.0, [0, 0, 255, 255], 0.0, false)
                .unwrap(),
            64
        );
        assert!(
            canvas
                .flood_fill(2.0, 2.0, [0, 0, 255, 255], 0.0, false)
                .is_err()
        );
        assert!(
            canvas
                .flood_fill(100.0, 2.0, [0, 0, 255, 255], 0.0, false)
                .is_err()
        );
    }

    #[test]
    fn preview_marks_filled_pixels_and_lists_their_colors() {
        let mut canvas = canvas();
        canvas.fill_rect(0.0, 0.0, 16.0, 8.0, [255, 0, 0, 255], true, 1.0);
        let (text, legend) = render_ascii_preview(&canvas, 16);
        assert!(text.lines().count() >= 1);
        assert!(text.contains('0'));
        assert!(legend.contains("#ff0000"));
    }

    #[test]
    fn rotate_90_swaps_dimensions_and_keeps_pixels() {
        let mut canvas = canvas();
        canvas.set_pixel(0.0, 0.0, [255, 0, 0, 255], 1.0);
        let rotated = rotate_canvas(&canvas, 1);
        assert_eq!((rotated.width, rotated.height), (16, 32));
        assert_eq!(rotated.get_pixel(15, 0), Some([255, 0, 0, 255]));
        canvas.set_pixel(0.0, 0.0, [0, 0, 255, 255], 1.0);
        let rotated = rotate_canvas(&canvas, 1);
        assert_eq!(rotated.get_pixel(15, 0), Some([0, 0, 255, 255]));
    }

    /// A radial glow must reach its end color at the region edge, not stop at
    /// ~71% and leave a square. This is the bug that made a glow-to-transparent
    /// gradient show a hard box edge.
    #[test]
    fn radial_gradient_reaches_the_end_color_at_the_edge() {
        let mut canvas = Canvas::new(32, 32, [0, 0, 0, 255]).unwrap();
        let rect = Rect {
            x: 0,
            y: 0,
            w: 32,
            h: 32,
        };
        paint_gradient(
            &mut canvas,
            rect,
            [255, 255, 255, 255],
            [0, 0, 0, 255],
            "radial",
            None,
        );
        // Center is the start color. The edge column is a pixel *center* at
        // t~0.97, so it lands near — but not exactly on — the end color. What
        // matters is that it is far past the 0.71 the corner radius used to stop
        // at, which is what produced the visible square edge.
        assert!(canvas.get_pixel(16, 16).unwrap()[0] > 200);
        let edge = canvas.get_pixel(31, 16).unwrap()[0] as f64;
        assert!(edge < 16.0, "edge did not fade to the end color: {edge}");
    }
}
