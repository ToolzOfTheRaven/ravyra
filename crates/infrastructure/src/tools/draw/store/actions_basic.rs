//! Basic drawing actions (shapes, paint, text, sprites).

use anyhow::{Result, anyhow};
use serde_json::{Value, json};

use super::super::color::{BlendMode, Rect, clamp, format_color_full, parse_color};
use super::super::raster::{
    Canvas, DEFAULT_BACKGROUND, MAX_DIMENSION, MIN_DIMENSION, draw_text, paint_dither,
    paint_gradient, paint_noise, text_extent,
};
use super::{
    DrawOutput, DrawingStore, optional_number, scale_or_fail, string_or_fail, thickness_or_fail,
};

impl DrawingStore {
    pub(super) fn act_new(&mut self, params: &Value) -> Result<DrawOutput> {
        let action = "new";
        let width = Self::number_or_fail(
            params,
            "width",
            action,
            Some(MIN_DIMENSION as f64),
            Some(MAX_DIMENSION as f64),
        )? as usize;
        let height = Self::number_or_fail(
            params,
            "height",
            action,
            Some(MIN_DIMENSION as f64),
            Some(MAX_DIMENSION as f64),
        )? as usize;
        let inherited = self
            .canvas
            .as_ref()
            .map(|c| c.palette.clone())
            .unwrap_or_default();
        let background = match params["background"].as_str() {
            Some(raw) => {
                let resolved = self
                    .canvas
                    .as_ref()
                    .and_then(|c| c.lookup_color(raw))
                    .or_else(|| parse_color(raw));
                resolved.ok_or_else(|| anyhow!("background is not a valid color: '{raw}'"))?
            }
            None => DEFAULT_BACKGROUND,
        };
        let mut canvas = Canvas::new(width, height, background)?;
        canvas.palette = inherited.clone();
        self.canvas = Some(canvas);
        // A fresh canvas is nothing but its backdrop, so it seeds the buffer.
        self.backdrop = self.canvas.as_ref().map(|c| c.data.clone());
        self.background = background;
        self.operations = 0;
        self.undo.clear();
        self.redo.clear();
        let kept = if inherited.is_empty() {
            String::new()
        } else {
            format!(", kept {} palette color(s)", inherited.len())
        };
        Ok(DrawOutput::text(
            format!(
                "new canvas {width}x{height}, background {}{kept}",
                format_color_full(background)
            ),
            json!({"action": "new", "width": width, "height": height, "background": format_color_full(background)}),
        ))
    }

    pub(super) fn act_pixel(&mut self, params: &Value) -> Result<DrawOutput> {
        let color = {
            let canvas = self.begin_paint(params)?;
            let color = Self::color_or_fail(canvas, params, "color", None)?;
            let x = Self::number_or_fail(params, "x", "pixel", None, None)?;
            let y = Self::number_or_fail(params, "y", "pixel", None, None)?;
            if !canvas.set_pixel(x as f64, y as f64, color, 1.0) {
                anyhow::bail!(
                    "({x}, {y}) is outside the {}x{} canvas",
                    canvas.width,
                    canvas.height
                );
            }
            color
        };
        let (x, y) = (
            Self::number_or_fail(params, "x", "pixel", None, None)?,
            Self::number_or_fail(params, "y", "pixel", None, None)?,
        );
        Ok(DrawOutput::text(
            format!("pixel ({x}, {y}) -> {}", format_color_full(color)),
            json!({"action": "pixel", "x": x, "y": y}),
        ))
    }

    pub(super) fn act_pixels(&mut self, params: &Value) -> Result<DrawOutput> {
        let points = Self::points_or_fail(params, 1)?;
        let shared = Self::optional_color(self.ensure_canvas()?, params, "color")?;
        let canvas = self.begin_paint(params)?;
        let mut painted = 0;
        let mut skipped = 0;
        for point in &points {
            let raw = match (&point.color, shared) {
                (Some(raw), _) => raw.clone(),
                (None, Some(color)) => format_color_full(color),
                (None, None) => anyhow::bail!(
                    "action 'pixels' needs 'color' or a third element in each point: [x, y, color]"
                ),
            };
            let color = canvas.resolve_color(&raw)?;
            if canvas.set_pixel(point.x, point.y, color, 1.0) {
                painted += 1;
            } else {
                skipped += 1;
            }
        }
        let suffix = if skipped > 0 {
            format!(", skipped {skipped} outside the canvas")
        } else {
            String::new()
        };
        Ok(DrawOutput::text(
            format!("painted {painted} pixel(s){suffix}"),
            json!({"action": "pixels", "painted": painted, "skipped": skipped}),
        ))
    }

    pub(super) fn act_rect(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.begin_paint(params)?;
        let x = Self::number_or_fail(params, "x", "rect", None, None)?;
        let y = Self::number_or_fail(params, "y", "rect", None, None)?;
        let w = Self::number_or_fail(params, "w", "rect", Some(1.0), None)?;
        let h = Self::number_or_fail(params, "h", "rect", Some(1.0), None)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        // Filled by default, matching `polygon`. Outlining a rect you named by
        // size and color is almost never the intent — it silently paints 4 lines
        // instead of a shape.
        let filled = params["filled"].as_bool().unwrap_or(true);
        let thickness = thickness_or_fail(params)?;
        let painted = canvas.fill_rect(
            x as f64, y as f64, w as f64, h as f64, color, filled, thickness,
        );
        Ok(DrawOutput::text(
            format!(
                "{} rect ({x},{y}) {w}x{h} -> {}, {painted}px",
                if filled { "filled" } else { "outline" },
                format_color_full(color)
            ),
            json!({"action": "rect", "painted": painted}),
        ))
    }

    /// Restore the backdrop over a region - the one way to *remove* something.
    ///
    /// Without this a mis-placed shape can only be painted over, which leaves
    /// tonal seams and forces repeated repaints of the same area. Restored by
    /// copying the recorded backdrop pixels back, bypassing blend and opacity
    /// so neither the erased shape nor leftover paint settings can ghost
    /// through. Falls back to a flat `background` fill only when no backdrop
    /// was ever recorded (a canvas loaded from an older state file), and says
    /// so in the receipt rather than implying a restoration that did not happen.
    pub(super) fn act_erase(&mut self, params: &Value) -> Result<DrawOutput> {
        let (rect, clamped) = Self::rect_or_canvas_noted(self.ensure_canvas()?, params)?;
        // Snapshot before `begin_paint` takes the mutable borrow of `self`.
        let backdrop = self.backdrop.clone();
        let canvas = self.begin_paint(params)?;
        let background = canvas.background;
        // Copy the region as it is *now*, so the receipt can tell "restored the
        // backdrop" apart from "copied pixels that were already there". A
        // backdrop holding the shape being erased restores faithfully and
        // changes nothing visible, which used to read as a clean success.
        let before = region_bytes(canvas, rect);
        let (painted, source) = match backdrop.as_deref() {
            Some(data) if data.len() == canvas.data.len() => {
                (canvas.restore_from(rect, data), "backdrop")
            }
            _ => {
                // Force a flat replacement for this op only; with `settings`
                // now inherited, leaving these on the canvas would silently
                // change every following paint.
                let (blend, opacity) = (canvas.blend, canvas.opacity);
                canvas.blend = BlendMode::Replace;
                canvas.opacity = 1.0;
                let painted = canvas.fill_rect(
                    rect.x as f64,
                    rect.y as f64,
                    rect.w as f64,
                    rect.h as f64,
                    background,
                    true,
                    1.0,
                );
                canvas.blend = blend;
                canvas.opacity = opacity;
                (painted, "background")
            }
        };
        // D1's honesty half: a restore that changed no pixel did no visible
        // work, and saying so beats reporting `ok` over a no-op. The usual cause
        // is a backdrop that already holds the shape being erased.
        let unchanged = painted > 0 && region_bytes(canvas, rect) == before;
        let no_op = if unchanged {
            " WARNING: the region already matched the backdrop, so this changed no \
             visible pixel. If the shape is still there, the backdrop holds it too — \
             repaint the area instead of erasing it."
        } else {
            ""
        };
        let note = format!("{}{no_op}", clamped.unwrap_or_default());
        Ok(DrawOutput::text(
            format!(
                "erased ({},{}) {}x{} back to the {source}, {painted}px{note}",
                rect.x, rect.y, rect.w, rect.h
            ),
            json!({"action": "erase", "painted": painted, "source": source,
                   "unchanged": unchanged}),
        ))
    }

    pub(super) fn act_line(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.begin_paint(params)?;
        let x = Self::number_or_fail(params, "x", "line", None, None)?;
        let y = Self::number_or_fail(params, "y", "line", None, None)?;
        let x2 = Self::number_or_fail(params, "x2", "line", None, None)?;
        let y2 = Self::number_or_fail(params, "y2", "line", None, None)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let painted = canvas.draw_line(
            x as f64,
            y as f64,
            x2 as f64,
            y2 as f64,
            color,
            thickness_or_fail(params)?,
        );
        Ok(DrawOutput::text(
            format!(
                "line ({x},{y})->({x2},{y2}) -> {}, {painted}px",
                format_color_full(color)
            ),
            json!({"action": "line", "painted": painted}),
        ))
    }

    pub(super) fn act_polyline(&mut self, params: &Value) -> Result<DrawOutput> {
        let points = Self::points_or_fail(params, 2)?;
        let coords: Vec<[f64; 2]> = points.iter().map(|p| [p.x, p.y]).collect();
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let smooth = params["smooth"].as_bool().unwrap_or(false);
        let painted =
            canvas.stroke_polyline(&coords, color, thickness_or_fail(params)?, smooth, false);
        let suffix = if smooth { " (smoothed)" } else { "" };
        Ok(DrawOutput::text(
            format!(
                "polyline {} point(s){suffix} -> {}, {painted}px",
                coords.len(),
                format_color_full(color)
            ),
            json!({"action": "polyline", "painted": painted, "points": coords.len()}),
        ))
    }

    pub(super) fn act_curve(&mut self, params: &Value) -> Result<DrawOutput> {
        let points = Self::points_or_fail(params, 3)?;
        if points.len() > 4 {
            anyhow::bail!("curve accepts 3 points (quadratic) or 4 points (cubic)");
        }
        let coords: Vec<[f64; 2]> = points.iter().map(|p| [p.x, p.y]).collect();
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let painted = canvas.draw_curve(&coords, color, thickness_or_fail(params)?, 96);
        let kind = if coords.len() == 3 {
            "quadratic"
        } else {
            "cubic"
        };
        Ok(DrawOutput::text(
            format!(
                "{kind} curve through {} control points -> {}, {painted}px",
                coords.len(),
                format_color_full(color)
            ),
            json!({"action": "curve", "painted": painted}),
        ))
    }

    pub(super) fn act_circle(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.begin_paint(params)?;
        let (x, y) = Self::center_xy(params, "circle")?;
        let x = x as i32;
        let y = y as i32;
        // `rx`/`ry` are accepted so circle and ellipse share one parameter
        // surface: reaching for them on a circle should give a shape, not a
        // rollback. Unequal radii make it an oval, which is what was asked.
        // No radius at all must still fail loudly: a silent 1px dot is worse
        // than an error, because it looks like the shape was drawn.
        if ["radius", "rx", "ry"]
            .iter()
            .all(|key| params.get(*key).is_none())
        {
            anyhow::bail!(
                "action 'circle' needs 'radius' (or 'rx'/'ry' for an oval) — pass a number >= 1"
            );
        }
        let radius = optional_number(params, "radius", 1.0)?;
        let rx = optional_number(params, "rx", radius)?;
        let ry = optional_number(params, "ry", radius)?;
        if rx < 1.0 || ry < 1.0 {
            anyhow::bail!(
                "action 'circle' needs a radius >= 1 (got rx={rx}, ry={ry}) - pass radius, or rx/ry for an oval"
            );
        }
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        // Filled by default, matching rect/round_rect/polygon: an unqualified
        // `circle` with a color means a disc, not a thin ring.
        let filled = params["filled"].as_bool().unwrap_or(true);
        let angle = optional_number(params, "angle", 0.0)?;
        let painted = canvas.draw_ellipse(
            x as f64,
            y as f64,
            rx,
            ry,
            color,
            filled,
            thickness_or_fail(params)?,
            angle,
        );
        let oval = if rx != ry {
            format!(" rx={rx} ry={ry}")
        } else {
            format!(" r={rx}")
        };
        Ok(DrawOutput::text(
            format!(
                "{} circle ({x},{y}){oval} -> {}, {painted}px",
                if filled { "filled" } else { "outline" },
                format_color_full(color)
            ),
            json!({"action": "circle", "painted": painted}),
        ))
    }

    pub(super) fn act_ellipse(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.begin_paint(params)?;
        let (x, y) = Self::center_xy(params, "ellipse")?;
        let x = x as i32;
        let y = y as i32;
        let fallback = match params.get("radius") {
            None => 1.0,
            Some(_) => Self::number_or_fail(params, "radius", "ellipse", Some(1.0), None)? as f64,
        };
        let rx = optional_number(params, "rx", fallback)?;
        let ry = optional_number(params, "ry", fallback)?;
        if rx <= 0.0 || ry <= 0.0 {
            anyhow::bail!("ellipse radii rx/ry must be positive");
        }
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let filled = params["filled"].as_bool().unwrap_or(true);
        let angle = optional_number(params, "angle", 0.0)?;
        let painted = canvas.draw_ellipse(
            x as f64,
            y as f64,
            rx,
            ry,
            color,
            filled,
            thickness_or_fail(params)?,
            angle,
        );
        let suffix = if angle != 0.0 {
            format!(" angle={angle}")
        } else {
            String::new()
        };
        Ok(DrawOutput::text(
            format!(
                "{} ellipse ({x},{y}) rx={rx} ry={ry}{suffix} -> {}, {painted}px",
                if filled { "filled" } else { "outline" },
                format_color_full(color)
            ),
            json!({"action": "ellipse", "painted": painted}),
        ))
    }

    pub(super) fn act_polygon(&mut self, params: &Value) -> Result<DrawOutput> {
        let points = Self::points_or_fail(params, 3)?;
        let coords: Vec<[f64; 2]> = points.iter().map(|p| [p.x, p.y]).collect();
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let filled = params["filled"].as_bool().unwrap_or(true);
        let painted = if filled {
            super::super::raster::Canvas::fill_polygon(canvas, &coords, color)
        } else {
            canvas.stroke_polyline(
                &coords,
                color,
                thickness_or_fail(params)?,
                params["smooth"].as_bool().unwrap_or(false),
                true,
            )
        };
        Ok(DrawOutput::text(
            format!(
                "{} polygon {} vertices -> {}, {painted}px",
                if filled { "filled" } else { "outline" },
                coords.len(),
                format_color_full(color)
            ),
            json!({"action": "polygon", "painted": painted}),
        ))
    }

    pub(super) fn act_fill(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.begin_paint(params)?;
        let x = Self::number_or_fail(params, "x", "fill", None, None)?;
        let y = Self::number_or_fail(params, "y", "fill", None, None)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let tolerance = clamp(optional_number(params, "tolerance", 0.0)?, 0.0, 255.0);
        let painted = canvas.flood_fill(
            x as f64,
            y as f64,
            color,
            tolerance,
            params["diagonal"].as_bool().unwrap_or(false),
        )?;
        let suffix = if tolerance > 0.0 {
            format!(" tolerance={tolerance}")
        } else {
            String::new()
        };
        Ok(DrawOutput::text(
            format!(
                "flood fill at ({x},{y}){suffix} -> {}, {painted}px",
                format_color_full(color)
            ),
            json!({"action": "fill", "painted": painted}),
        ))
    }

    pub(super) fn act_gradient(&mut self, params: &Value) -> Result<DrawOutput> {
        let (rect, clamped) = Self::rect_or_canvas_noted(self.ensure_canvas()?, params)?;
        let canvas = self.begin_paint(params)?;
        let from = Self::color_or_alias(canvas, params, "color", "from")?;
        let to = Self::color_or_alias(canvas, params, "color2", "to")?;
        let direction = params["direction"].as_str().unwrap_or("horizontal");
        if !["horizontal", "vertical", "diagonal", "radial"].contains(&direction) {
            anyhow::bail!(
                "gradient direction must be one of horizontal|vertical|diagonal|radial, got '{direction}'"
            );
        }
        let angle = if params.get("angle").is_some() {
            Some(optional_number(params, "angle", 0.0)?)
        } else {
            None
        };
        let painted = paint_gradient(canvas, rect, from, to, direction, angle);
        let note = clamped.unwrap_or_default();
        Ok(DrawOutput::text(
            format!(
                "{direction} gradient ({},{}) {}x{} {}->{}, {painted}px{note}",
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                format_color_full(from),
                format_color_full(to)
            ),
            json!({"action": "gradient", "painted": painted, "clamped": note}),
        ))
    }

    pub(super) fn act_dither(&mut self, params: &Value) -> Result<DrawOutput> {
        let (rect, clamped) = Self::rect_or_canvas_noted(self.ensure_canvas()?, params)?;
        let canvas = self.begin_paint(params)?;
        let color_a = Self::color_or_fail(canvas, params, "color", None)?;
        // `color2` defaults to the destination color the dither sits on, so a
        // one-color dither works instead of failing on a missing argument. The
        // canvas background is the honest fallback when there is no canvas yet.
        let color_b = match Self::optional_color(canvas, params, "color2")? {
            Some(color) => color,
            None => canvas.background,
        };
        let pattern = params["pattern"].as_str().unwrap_or("checker");
        if !["checker", "dots", "horizontal", "vertical", "bayer"].contains(&pattern) {
            anyhow::bail!(
                "dither pattern must be one of checker|dots|horizontal|vertical|bayer, got '{pattern}'"
            );
        }
        let density = clamp(optional_number(params, "density", 0.5)?, 0.0, 1.0);
        let painted = paint_dither(canvas, rect, color_a, color_b, pattern, density);
        let note = clamped.unwrap_or_default();
        Ok(DrawOutput::text(
            format!(
                "{pattern} dither ({},{}) {}x{} density={density} {}/{}, {painted}px{note}",
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                format_color_full(color_a),
                format_color_full(color_b)
            ),
            json!({"action": "dither", "painted": painted, "clamped": note}),
        ))
    }

    pub(super) fn act_noise(&mut self, params: &Value) -> Result<DrawOutput> {
        let (rect, clamped) = Self::rect_or_canvas_noted(self.ensure_canvas()?, params)?;
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let color2 = Self::optional_color(canvas, params, "color2")?;
        let density = clamp(optional_number(params, "density", 0.3)?, 0.0, 1.0);
        let seed = match params.get("seed") {
            Some(_) => Self::number_or_fail(params, "seed", "noise", None, None)? as u32,
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(1),
        };
        let painted = paint_noise(canvas, rect, color, density, seed, color2);
        let note = clamped.unwrap_or_default();
        Ok(DrawOutput::text(
            format!(
                "noise ({},{}) {}x{} density={density} seed={seed}, {painted}px{note}",
                rect.x, rect.y, rect.w, rect.h
            ),
            json!({"action": "noise", "painted": painted, "seed": seed, "clamped": note}),
        ))
    }

    pub(super) fn act_sprite(&mut self, params: &Value) -> Result<DrawOutput> {
        let x = Self::number_or_fail(params, "x", "sprite", None, None)?;
        let y = Self::number_or_fail(params, "y", "sprite", None, None)?;
        let rows: Vec<String> = params["rows"]
            .as_array()
            .filter(|rows| !rows.is_empty() && rows.iter().all(|row| row.is_string()))
            .ok_or_else(|| anyhow!("action 'sprite' needs 'rows': a non-empty array of strings"))?
            .iter()
            .map(|row| row.as_str().unwrap_or_default().to_string())
            .collect();
        let canvas = self.begin_paint(params)?;
        let mut palette: std::collections::BTreeMap<String, String> = canvas
            .palette
            .iter()
            .map(|(key, color)| (key.clone(), format_color_full(*color)))
            .collect();
        if let Some(extra) = params["palette"].as_object() {
            for (key, value) in extra {
                let raw = value
                    .as_str()
                    .ok_or_else(|| anyhow!("'palette' must map characters to color strings"))?;
                palette.insert(key.clone(), raw.to_string());
            }
        }
        if palette.is_empty() {
            anyhow::bail!(
                "action 'sprite' needs 'palette' (char -> color); define one with action=palette or pass it here"
            );
        }
        // Validate every referenced color before painting (P4).
        for value in palette.values() {
            canvas
                .lookup_color(value)
                .ok_or_else(|| anyhow!("sprite palette entry is not a color: '{value}'"))?;
        }
        let scale = scale_or_fail(params)?;
        let (painted, skipped) =
            super::super::raster::stamp_sprite(canvas, x, y, &rows, &palette, scale);
        let skip_note = if skipped.is_empty() {
            String::new()
        } else {
            format!(" (chars with no palette entry: {})", skipped.join(" "))
        };
        Ok(DrawOutput::text(
            format!(
                "sprite {} rows at ({x},{y}) scale={scale}, {painted}px{skip_note}",
                rows.len()
            ),
            json!({"action": "sprite", "painted": painted, "skipped": skipped}),
        ))
    }

    pub(super) fn act_text(&mut self, params: &Value) -> Result<DrawOutput> {
        let x = Self::number_or_fail(params, "x", "text", None, None)?;
        let y = Self::number_or_fail(params, "y", "text", None, None)?;
        let text = string_or_fail(params, "text", "text")?;
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let scale = scale_or_fail(params)?;
        let (canvas_w, canvas_h) = (canvas.width, canvas.height);
        let (painted, unknown) = draw_text(canvas, x, y, &text, color, scale);
        let unknown_note = if unknown.is_empty() {
            String::new()
        } else {
            format!(" (no glyph for: {})", unknown.join(" "))
        };
        // The built-in font is 3x5, so scale=1 is a 5px-tall label: specks on
        // anything but an icon. Name the fix rather than letting the model
        // discover it by squinting at the PNG.
        let scale_note = if scale == 1 && canvas_w.min(canvas_h) >= 96 {
            " WARNING: the 3x5 font at scale=1 is ~5px tall and reads as specks \n\
             on a canvas this size — pass scale 2-4 for legible text."
        } else {
            ""
        };
        // Overflow used to be invisible: the string was cut at the canvas edge,
        // the op still reported success, and the truncation was only discoverable
        // afterwards through `status`. Measure the label up front and say how much
        // of it falls outside.
        let (label_w, label_h) = text_extent(&text, scale);
        let right = x + label_w;
        let bottom = y + label_h;
        let overflow = right > canvas_w as i32 || bottom > canvas_h as i32 || x < 0 || y < 0;
        let overflow_note = if overflow {
            format!(
                " WARNING: the label is {label_w}x{label_h}px starting at ({x},{y}), so it \n\
                 runs past the {}x{} canvas and was cut at the edge. Shorten the string, drop \n\
                 the scale, or start further inside — the 3x5 font advances 4px per character \n\
                 and 6px per line, so width is roughly 4 * characters * scale.",
                canvas_w, canvas_h
            )
        } else {
            String::new()
        };
        // The font is uppercase-only, so lowercase input renders as capitals
        // rather than reporting an unknown glyph. Saying so beats letting the
        // model conclude the glyphs are missing.
        let case_note = if text.chars().any(|c| c.is_lowercase()) {
            " NOTE: the 3x5 font is uppercase-only, so lowercase input rendered as capitals."
        } else {
            ""
        };
        Ok(DrawOutput::text(
            format!(
                "text '{}' at ({x},{y}) scale={scale} -> {}, {painted}px{unknown_note}{scale_note}{overflow_note}{case_note}",
                text.replace('\n', "\\n"),
                format_color_full(color)
            ),
            json!({"action": "text", "painted": painted, "unknown": unknown, "scale": scale,
                   "label": [label_w, label_h], "overflow": overflow}),
        ))
    }

    // --- effects ------------------------------------------------------------
}

/// Raw bytes of a region, row-major, for before/after comparison.
///
/// `erase` needs to know whether restoring the backdrop actually changed a
/// pixel; a row-contiguous slice compares faster than walking `get_pixel`.
fn region_bytes(canvas: &Canvas, rect: Rect) -> Vec<u8> {
    let x0 = rect.x.max(0) as usize;
    let y0 = rect.y.max(0) as usize;
    let x1 = (rect.x + rect.w).max(0).min(canvas.width as i32) as usize;
    let y1 = (rect.y + rect.h).max(0).min(canvas.height as i32) as usize;
    if x1 <= x0 || y1 <= y0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity((y1 - y0) * (x1 - x0) * 4);
    for row in y0..y1 {
        let from = (row * canvas.width + x0) * 4;
        let to = (row * canvas.width + x1) * 4;
        out.extend_from_slice(&canvas.data[from..to]);
    }
    out
}
