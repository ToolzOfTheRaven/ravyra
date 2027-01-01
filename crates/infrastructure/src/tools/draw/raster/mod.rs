//! The RGBA raster engine behind `draw`.
//!
//! Every paint operation funnels through [`Canvas::set_pixel`], so blending,
//! opacity, antialias coverage and symmetry apply uniformly to primitives,
//! fills, sprites and text. Effects and transforms live here too; the action
//! dispatcher in `super` only parses arguments and formats receipts.

use anyhow::{Result, anyhow};

use super::color::{
    BlendMode, Palette, Rect, Rgba, Symmetry, blend_channel, chaikin, clamp, clamp_rect,
    colors_equal, colors_within, distance_to_segment, palette_preset, parse_color, points_bbox,
    sample_bezier,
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
            for (channel, &src) in color.iter().enumerate() {
                let dst = self.data[index + channel] as f64;
                self.data[index + channel] = (dst + (src as f64 - dst) * k).round() as u8;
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
        for (channel, &src) in color.iter().enumerate().take(3) {
            let dst = self.data[index + channel] as f64;
            let blended = blend_channel(self.blend, dst as u8, src);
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

mod encode;
mod ops;

pub use encode::*;
pub use ops::*;

#[cfg(test)]
mod tests;
