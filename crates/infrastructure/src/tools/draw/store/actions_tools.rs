//! Transform/inspection/palette/export actions and persistence.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use base64::Engine as _;
use serde_json::{Value, json};

use super::super::color::{BlendMode, Rect, Rgba, Symmetry, clamp, format_color_full};
use super::super::help;
use super::super::raster::{
    Canvas, Histogram, MAX_DIMENSION, MIN_DIMENSION, PngResult, adjust_region, blur_region,
    copy_region, drop_shadow, encode_rle, flip_canvas, outline_region, region_histogram,
    render_ascii_preview, render_png, replace_color, rotate_arbitrary, rotate_canvas,
};
use super::{
    DrawOutput, DrawingStore, PREVIEW_COLS, coerce_number, opt_num, optional_number,
    positive_number_or_fail, rect_json, string_or_fail, thickness_or_fail,
};

impl DrawingStore {
    pub(super) fn act_outline(&mut self, params: &Value) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
        let canvas = self.begin_paint(params)?;
        // The tool description lists `color2` as the outline target but never
        // mentions `color`, so a caller following the docs verbatim gets a bare
        // "needs 'color'". Name both roles instead.
        let color = Self::color_or_fail(canvas, params, "color", None).map_err(|error| {
            anyhow!(
                "{error} — for outline, 'color' is the line to draw and 'color2' is the colour \
                 to trace around (omit 'color2' to trace around all non-background content)"
            )
        })?;
        let target = Self::optional_color(canvas, params, "color2")?;
        let tolerance = clamp(optional_number(params, "tolerance", 0.0)?, 0.0, 255.0);
        let thickness = optional_number(params, "thickness", 1.0)?
            .round()
            .clamp(1.0, 8.0);
        let painted = outline_region(
            canvas,
            rect,
            color,
            target,
            tolerance,
            thickness,
            params["diagonal"].as_bool().unwrap_or(false),
        );
        let subject = match target {
            None => "non-background content".to_string(),
            Some(t) => format_color_full(t),
        };
        // An outline that painted nothing is a silent no-op unless it says so.
        // The usual cause is a subject that fills the whole region (a background
        // gradient, for instance), which leaves no outside edge to trace.
        let warning = if painted == 0 {
            " WARNING: painted 0px — there is no edge to trace. If the whole region is \
             subject, pass color2=<color> to outline that color instead, or narrow the \
             region with x/y/w/h."
        } else {
            ""
        };
        Ok(DrawOutput::text(
            format!(
                "outline {}px around {subject} -> {}, {painted}px{warning}",
                thickness as i32,
                format_color_full(color)
            ),
            json!({"action": "outline", "painted": painted, "warning": painted == 0}),
        ))
    }

    pub(super) fn act_shadow(&mut self, params: &Value) -> Result<DrawOutput> {
        let dx = optional_number(params, "x", 2.0)? as i32;
        let dy = optional_number(params, "y", 2.0)? as i32;
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", Some([0, 0, 0, 255]))?;
        let raw_opacity = optional_number(params, "opacity", 0.5)?;
        let opacity = clamp(
            if raw_opacity > 1.0 {
                raw_opacity / 100.0
            } else {
                raw_opacity
            },
            0.0,
            1.0,
        );
        // `drop_shadow` scales each pixel's own coverage by `opacity`, and
        // `composite_at` multiplies by the canvas copy `begin_paint` stored —
        // leaving both there squared the strength (0.5 became 0.25). Same fix
        // `vignette` already carries.
        canvas.opacity = 1.0;
        let softness = clamp(optional_number(params, "softness", 4.0)?, 1.0, 32.0);
        let target = Self::optional_color(canvas, params, "color2")?;
        let tolerance = clamp(optional_number(params, "tolerance", 0.0)?, 0.0, 255.0);
        let painted = drop_shadow(canvas, dx, dy, color, opacity, softness, target, tolerance);
        // `shadow`'s x/y are the OFFSET the shadow falls by, not a region origin,
        // so a region-shaped call reads like a shape that drew nothing. Name the
        // keys that were dropped, the way `spray` does.
        let ignored = ["w", "h"]
            .iter()
            .filter(|key| params.get(**key).is_some())
            .map(|key| key.to_string())
            .collect::<Vec<_>>()
            .join("/");
        let ignored_note = if ignored.is_empty() {
            String::new()
        } else {
            format!(
                " (ignored {ignored}: shadow x/y is the OFFSET the shadow falls by, not a region origin)"
            )
        };
        // "0px" alone cannot separate "your params are wrong" from "there was
        // nothing here to cast from", which is the real cause nearly every time:
        // shadowing an empty canvas. Name the fix instead of reporting a success
        // that changed nothing.
        let empty_note = if painted == 0 {
            " WARNING: painted 0px, so the picture is unchanged. A shadow needs artwork \n\
             already on the canvas to cast *from* — draw the subject first, then shadow it. \n\
             If the subject is one specific color, pass color2=<color> to cast only from that."
        } else {
            ""
        };
        Ok(DrawOutput::text(
            format!(
                "drop shadow offset ({dx},{dy}) softness={softness} opacity={opacity} -> {}, {painted}px{ignored_note}{empty_note}",
                format_color_full(color)
            ),
            json!({"action": "shadow", "painted": painted, "offset": [dx, dy],
                   "warning": painted == 0}),
        ))
    }

    pub(super) fn act_blur(&mut self, params: &Value) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
        let canvas = self.begin_paint(params)?;
        let fallback = optional_number(params, "softness", 2.0)?;
        let radius = optional_number(params, "radius", fallback)?;
        if !(1.0..=64.0).contains(&radius) {
            anyhow::bail!("blur radius must be between 1 and 64 (got {radius})");
        }
        let affected = blur_region(canvas, rect, radius);
        Ok(DrawOutput::text(
            format!(
                "blurred ({},{}) {}x{} radius={} ({affected}px)",
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                radius.round() as i32
            ),
            json!({"action": "blur", "affected": affected}),
        ))
    }

    pub(super) fn act_adjust(&mut self, params: &Value) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
        let canvas = self.begin_paint(params)?;
        let keys = ["brightness", "contrast", "saturation", "hue"];
        let mut parts = Vec::new();
        for key in keys {
            if params.get(key).is_some() {
                parts.push(format!("{key}={}", optional_number(params, key, 0.0)?));
            }
        }
        if parts.is_empty() {
            anyhow::bail!(
                "action 'adjust' needs at least one of brightness, contrast, saturation, hue"
            );
        }
        // Feather defaults to a quarter of the smaller region edge, so a grade
        // fades in from the border instead of stopping dead at the rectangle. A
        // tenth was too narrow to read as anything but a step.
        let feather = optional_number(params, "feather", 0.0)?.max(0.0);
        let feather = if feather > 0.0 {
            feather.min(rect.w.min(rect.h) as f64 / 2.0)
        } else {
            rect.w.min(rect.h) as f64 / 4.0
        };
        let affected = adjust_region(
            canvas,
            rect,
            opt_num(params, "brightness"),
            opt_num(params, "contrast"),
            opt_num(params, "saturation"),
            opt_num(params, "hue"),
            feather,
        );
        Ok(DrawOutput::text(
            format!(
                "adjusted ({}) on ({},{}) {}x{} feather={} ({affected}px)",
                parts.join(" "),
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                feather.round() as i32
            ),
            json!({"action": "adjust", "affected": affected}),
        ))
    }

    // --- transforms ---------------------------------------------------------

    pub(super) fn act_copy(&mut self, params: &Value) -> Result<DrawOutput> {
        let source = Self::required_rect(self.ensure_canvas()?, params)?;
        let canvas = self.begin_paint(params)?;
        let dest_x = Self::number_or_fail(params, "x2", "copy", None, None)?;
        let dest_y = Self::number_or_fail(params, "y2", "copy", None, None)?;
        let raw = params["flip"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let flip = match raw.as_str() {
            "" | "none" => ("n", "n"),
            "h" | "x" | "horizontal" => ("h", "n"),
            "v" | "y" | "vertical" => ("n", "v"),
            "both" | "hv" | "xy" => ("h", "v"),
            _ => anyhow::bail!("copy flip must be horizontal|vertical|both, got '{raw}'"),
        };
        let painted = copy_region(canvas, source, dest_x, dest_y, flip);
        let suffix = if flip.0 != "n" || flip.1 != "n" {
            format!(" flip={}{}", flip.0, flip.1).replace("nn", "both")
        } else {
            String::new()
        };
        Ok(DrawOutput::text(
            format!(
                "copied ({},{}) {}x{} -> ({dest_x},{dest_y}){suffix}, {painted}px",
                source.x, source.y, source.w, source.h
            ),
            json!({"action": "copy", "painted": painted}),
        ))
    }

    pub(super) fn act_flip(&mut self, params: &Value) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
        let canvas = self.begin_paint(params)?;
        let axis = Self::parse_axis(params, "h")?;
        let painted = flip_canvas(canvas, rect, axis.0 == "h", axis.1 == "v");
        let label = if axis.0 == "h" && axis.1 == "v" {
            "both"
        } else if axis.0 == "h" {
            "h"
        } else {
            "v"
        };
        Ok(DrawOutput::text(
            format!(
                "flipped {label} ({},{}) {}x{} ({painted}px)",
                rect.x, rect.y, rect.w, rect.h
            ),
            json!({"action": "flip", "axis": label, "painted": painted}),
        ))
    }

    pub(super) fn act_rotate(&mut self, params: &Value) -> Result<DrawOutput> {
        if params.get("angle").is_some() {
            let angle = optional_number(params, "angle", 0.0)?;
            let canvas = self.begin_paint(params)?;
            self.canvas = Some(rotate_arbitrary(canvas, angle));
            self.transform_backdrop(|source| rotate_arbitrary(source, angle));
            let size = self.ensure_canvas()?;
            return Ok(DrawOutput::text(
                format!(
                    "rotated {angle}° around the center ({}x{})",
                    size.width, size.height
                ),
                json!({"action": "rotate", "angle": angle, "width": size.width, "height": size.height}),
            ));
        }
        let raw = params["turn"]
            .as_str()
            .unwrap_or("90")
            .trim()
            .to_ascii_lowercase();
        let turns = match raw.as_str() {
            "cw" | "90" | "right" | "clockwise" => 1,
            "ccw" | "270" | "left" | "counterclockwise" | "-90" => 3,
            "180" | "flip" => 2,
            "0" | "none" => 0,
            _ => anyhow::bail!("rotate turn must be cw|ccw|180 (or pass 'angle'), got '{raw}'"),
        };
        let canvas = self.begin_paint(params)?;
        self.canvas = Some(rotate_canvas(canvas, turns));
        self.transform_backdrop(|source| rotate_canvas(source, turns));
        let size = self.ensure_canvas()?;
        let degrees = turns * 90;
        let suffix = if degrees == 90 || degrees == 270 {
            format!(" (canvas is now {}x{})", size.width, size.height)
        } else {
            String::new()
        };
        Ok(DrawOutput::text(
            format!("rotated {degrees}°{suffix}"),
            json!({"action": "rotate", "degrees": degrees, "width": size.width, "height": size.height}),
        ))
    }

    pub(super) fn act_replace(&mut self, params: &Value) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
        let canvas = self.begin_paint(params)?;
        let from = Self::color_or_fail(canvas, params, "color", None)?;
        let to = Self::color_or_fail(canvas, params, "color2", None)?;
        let tolerance = clamp(optional_number(params, "tolerance", 0.0)?, 0.0, 255.0);
        let painted = replace_color(canvas, rect, from, to, tolerance);
        let suffix = if tolerance > 0.0 {
            format!(" (tolerance {tolerance})")
        } else {
            String::new()
        };
        Ok(DrawOutput::text(
            format!(
                "replaced {} with {}{suffix} in ({},{}) {}x{}, {painted}px",
                format_color_full(from),
                format_color_full(to),
                rect.x,
                rect.y,
                rect.w,
                rect.h
            ),
            json!({"action": "replace", "painted": painted}),
        ))
    }

    pub(super) fn act_symmetry(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.begin_paint(params)?;
        let mode = Symmetry::parse(params["mode"].as_str().unwrap_or(""))?;
        canvas.symmetry = mode;
        let explanation = match mode {
            Symmetry::Off => "symmetry off — every stroke is drawn once, no mirroring",
            Symmetry::X => "mirroring across the vertical center line (left <-> right)",
            Symmetry::Y => "mirroring across the horizontal center line (top <-> bottom)",
            Symmetry::Xy => "mirroring both axes (4-way)",
        };
        // Only the mirroring modes carry the follow-up warning; repeating it on
        // `off` contradicted the mode it was reporting.
        let message = if mode == Symmetry::Off {
            explanation.to_string()
        } else {
            format!("{explanation} — all following strokes mirror automatically until symmetry off")
        };
        Ok(DrawOutput::text(
            message,
            json!({"action": "symmetry", "mode": mode.name()}),
        ))
    }

    // --- palette registry ---------------------------------------------------

    pub(super) fn act_round_rect(&mut self, params: &Value) -> Result<DrawOutput> {
        let (x, y, w, h) = Self::xywh_or_fail(params, "round_rect")?;
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let radius = optional_number(params, "radius", ((w.min(h)) as f64 / 5.0).max(2.0))?;
        let filled = params["filled"].as_bool().unwrap_or(true);
        let thickness = thickness_or_fail(params)?;
        let painted = super::super::raster::draw_round_rect(
            canvas, x as f64, y as f64, w as f64, h as f64, radius, color, filled, thickness,
        );
        let mode = if filled { "filled" } else { "outlined" };
        Ok(DrawOutput::text(
            format!(
                "round_rect {mode} ({x},{y}) {w}x{h} r={radius} -> {}, {painted}px",
                format_color_full(color)
            ),
            json!({"action":"round_rect","painted":painted}),
        ))
    }

    pub(super) fn act_arc(&mut self, params: &Value) -> Result<DrawOutput> {
        let (cx, cy) = Self::center_xy(params, "arc")?;
        let radius = positive_number_or_fail(params, "radius", "arc")?;
        let start = optional_number(params, "start", 0.0)?;
        let end = optional_number(params, "end", 360.0)?;
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let filled = params["filled"].as_bool().unwrap_or(false);
        let thickness = thickness_or_fail(params)?;
        let painted = super::super::raster::draw_arc(
            canvas, cx, cy, radius, start, end, color, filled, thickness,
        );
        let mode = if filled { "pie" } else { "arc" };
        Ok(DrawOutput::text(
            format!(
                "{mode} at ({cx},{cy}) r={radius} {start}°..{end}° -> {}, {painted}px",
                format_color_full(color)
            ),
            json!({"action":"arc","painted":painted}),
        ))
    }

    pub(super) fn act_spray(&mut self, params: &Value) -> Result<DrawOutput> {
        let (cx, cy) = Self::center_xy(params, "spray")?;
        // Default radius: spray is a brush, and forcing an explicit size just
        // made the common "spray some texture" call fail.
        let radius = optional_number(params, "radius", 8.0)?;
        if !(0.01..=4096.0).contains(&radius) {
            anyhow::bail!("action 'spray' needs 'radius' between 0.01 and 4096 (got {radius})");
        }
        let density = clamp(optional_number(params, "density", 0.25)?, 0.0, 1.0);
        // 0 keeps the old flat speckle; higher thins the dots toward the rim so
        // the brush reads as an airbrush instead of a hard fuzz disc.
        let falloff = clamp(optional_number(params, "falloff", 0.5)?, 0.0, 1.0);
        let seed = match params.get("seed") {
            Some(_) => Self::number_or_fail(params, "seed", "spray", None, None)? as u32,
            None => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(1),
        };
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        // `spray` takes a brush CENTER, so a region-sized call lands somewhere
        // other than the caller meant. Say which keys were dropped.
        let ignored = ["w", "h"]
            .iter()
            .filter(|key| params.get(**key).is_some())
            .map(|key| key.to_string())
            .collect::<Vec<_>>()
            .join("/");
        let ignored_note = if ignored.is_empty() {
            String::new()
        } else {
            format!(" (ignored {ignored}: spray x/y is the brush CENTER, not a region origin)")
        };
        let painted =
            super::super::raster::spray(canvas, cx, cy, radius, color, density, seed, falloff);
        Ok(DrawOutput::text(
            format!(
                "spray at ({cx},{cy}) r={radius} density={density} falloff={falloff} seed={seed} -> {}, {painted}px{ignored_note}",
                format_color_full(color)
            ),
            // Report the footprint too: spray takes a center point while most
            // actions take a region, and a receipt that says only "5px" hides
            // that the caller meant a band.
            json!({"action":"spray","painted":painted,"seed":seed,
                   "center":[cx,cy],"radius":radius}),
        ))
    }

    pub(super) fn act_resize(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.ensure_canvas()?;
        let width = Self::number_or_fail(
            params,
            "width",
            "resize",
            Some(MIN_DIMENSION as f64),
            Some(MAX_DIMENSION as f64),
        )? as usize;
        let height = Self::number_or_fail(
            params,
            "height",
            "resize",
            Some(MIN_DIMENSION as f64),
            Some(MAX_DIMENSION as f64),
        )? as usize;
        let smooth = params["smooth"].as_bool().unwrap_or(true);
        let resized = super::super::raster::resize_canvas(canvas, width, height, smooth);
        self.canvas = Some(resized);
        self.transform_backdrop(|source| {
            super::super::raster::resize_canvas(source, width, height, smooth)
        });
        Ok(DrawOutput::text(
            format!(
                "resized canvas to {}x{} ({})",
                width,
                height,
                if smooth { "smooth" } else { "nearest" }
            ),
            json!({"action":"resize","width":width,"height":height,"smooth":smooth}),
        ))
    }

    pub(super) fn act_crop(&mut self, params: &Value) -> Result<DrawOutput> {
        let (x, y, w, h) = Self::xywh_or_fail(params, "crop")?;
        let canvas = self.ensure_canvas()?;
        let bg = Self::optional_color(canvas, params, "color")?.unwrap_or(canvas.background);
        let cropped = super::super::raster::crop_canvas(canvas, Rect { x, y, w, h }, bg);
        let (nw, nh) = (cropped.width, cropped.height);
        self.canvas = Some(cropped);
        self.transform_backdrop(|source| {
            super::super::raster::crop_canvas(source, Rect { x, y, w, h }, bg)
        });
        Ok(DrawOutput::text(
            format!("cropped canvas to {}x{} from ({x},{y})", nw, nh),
            json!({"action":"crop","width":nw,"height":nh,"x":x,"y":y}),
        ))
    }

    pub(super) fn act_import(&mut self, params: &Value) -> Result<DrawOutput> {
        let raw = string_or_fail(params, "path", "import")?;
        let joined = if Path::new(&raw).is_absolute() {
            PathBuf::from(&raw)
        } else {
            self.workdir.join(&raw)
        };
        super::super::super::confine_to_workdir(&joined, &self.workdir, "path")
            .with_context(|| "draw import path must stay inside the working directory")?;
        let bytes =
            std::fs::read(&joined).with_context(|| format!("reading {}", joined.display()))?;
        let format = image::guess_format(&bytes)
            .map_err(|e| anyhow!("{} is not a supported image ({e})", joined.display()))?;
        let decoded = image::load_from_memory_with_format(&bytes, format)
            .map_err(|e| anyhow!("decoding {}: {e}", joined.display()))?
            .to_rgba8();
        let (sw, sh) = decoded.dimensions();
        let x = optional_number(params, "x", 0.0)? as i32;
        let y = optional_number(params, "y", 0.0)? as i32;
        let dw = params
            .get("w")
            .and_then(Value::as_f64)
            .map(|v| v.round() as i32);
        let dh = params
            .get("h")
            .and_then(Value::as_f64)
            .map(|v| v.round() as i32);
        let opacity = clamp(optional_number(params, "opacity", 1.0)?, 0.0, 1.0);
        let smooth = params["smooth"].as_bool().unwrap_or(true);
        let canvas = self.begin_paint(params)?;
        // `import_image` already scales every pixel's alpha by `opacity`; the
        // canvas copy would multiply a second time and square it (0.5 -> 0.25).
        canvas.opacity = 1.0;
        let painted =
            super::super::raster::import_image(canvas, &decoded, x, y, dw, dh, opacity, smooth);
        Ok(DrawOutput::text(
            format!(
                "imported {} ({}x{}) at ({x},{y}), {painted}px",
                joined.display(),
                sw,
                sh
            ),
            json!({"action":"import","path": joined.to_string_lossy(),"painted":painted,"source_width":sw,"source_height":sh}),
        ))
    }

    pub(super) fn act_pick(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.ensure_canvas()?;
        // `points` is advertised in the tool description, so it has to mean
        // "sample these pixels" rather than being silently dropped in favour of
        // a whole-canvas average.
        if let Some(points) = params["points"]
            .as_array()
            .filter(|points| !points.is_empty())
        {
            let mut samples = Vec::with_capacity(points.len());
            for (index, point) in points.iter().enumerate() {
                let pair = point
                    .as_array()
                    .filter(|pair| pair.len() >= 2)
                    .ok_or_else(|| {
                        anyhow!("pick point {} must be [x, y] (got {point})", index + 1)
                    })?;
                let x = coerce_number(&pair[0])
                    .ok_or_else(|| anyhow!("pick point {} needs a numeric x", index + 1))?;
                let y = coerce_number(&pair[1])
                    .ok_or_else(|| anyhow!("pick point {} needs a numeric y", index + 1))?;
                let (x, y) = (x.round() as i32, y.round() as i32);
                let color = canvas.get_pixel(x, y).ok_or_else(|| {
                    anyhow!("pick point {} ({x},{y}) is outside the canvas", index + 1)
                })?;
                samples.push(json!({"x": x, "y": y, "color": format_color_full(color)}));
            }
            let text = samples
                .iter()
                .map(|s| format!("pick ({},{}) = {}", s["x"], s["y"], s["color"]))
                .collect::<Vec<_>>()
                .join("\n");
            return Ok(DrawOutput::text(
                text,
                json!({"action":"pick","samples":samples}),
            ));
        }
        if params.get("x").is_some()
            && params.get("y").is_some()
            && params.get("w").is_none()
            && params.get("h").is_none()
        {
            let x = Self::number_or_fail(params, "x", "pick", None, None)?;
            let y = Self::number_or_fail(params, "y", "pick", None, None)?;
            let color = canvas
                .get_pixel(x, y)
                .ok_or_else(|| anyhow!("({x},{y}) is outside the canvas"))?;
            return Ok(DrawOutput::text(
                format!("pick ({x},{y}) = {}", format_color_full(color)),
                json!({"action":"pick","x":x,"y":y,"color":format_color_full(color)}),
            ));
        }
        let rect = Self::rect_or_canvas(canvas, params)?;
        let color = super::super::raster::average_color(canvas, rect)
            .ok_or_else(|| anyhow!("empty region"))?;
        Ok(DrawOutput::text(
            format!(
                "average color of ({},{}) {}x{} = {}",
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                format_color_full(color)
            ),
            json!({"action":"pick","region":rect_json(rect),"color":format_color_full(color)}),
        ))
    }

    pub(super) fn act_vignette(&mut self, params: &Value) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", Some([0, 0, 0, 255]))?;
        // 0.55 crushed the corners so hard it erased the background gradient
        // underneath; 0.35 darkens the frame without eating the picture.
        let strength = clamp(optional_number(params, "opacity", 0.35)?, 0.0, 1.0);
        // `begin_paint` already stored `opacity` on the canvas and
        // `composite_at` multiplies every pixel by it, so leaving it there
        // squared the vignette strength (0.55 became 0.30). Vignette computes
        // its own per-pixel alpha, so neutralise the canvas copy.
        canvas.opacity = 1.0;
        // `softness` is a softness radius in pixels, matching `shadow`/`blur`.
        // Clamping it to 0.05..1.0 silently turned `softness: 40` into a
        // hard-edged vignette; it is now a pixel radius normalised against the
        // region's half-edge.
        let half_edge = (rect.w.min(rect.h) as f64 / 2.0).max(1.0);
        // No `softness` keeps the old default falloff: a third of the half-edge.
        let softness_px = optional_number(params, "softness", half_edge / 3.0)?.max(0.0);
        let softness = clamp(softness_px / half_edge, 0.01, 0.95);
        let cx = rect.x as f64 + rect.w as f64 / 2.0;
        let cy = rect.y as f64 + rect.h as f64 / 2.0;
        let mut painted = 0;
        for py in rect.y..rect.y + rect.h {
            for px in rect.x..rect.x + rect.w {
                let dx = (px as f64 + 0.5 - cx) / (rect.w as f64 / 2.0).max(1.0);
                let dy = (py as f64 + 0.5 - cy) / (rect.h as f64 / 2.0).max(1.0);
                // dx/dy are each normalized by their own half-extent, so the
                // corners always sit at sqrt(2). Dividing by that spreads the
                // ramp over the whole region instead of saturating at the edge
                // midpoints, which is what made the frame go uniformly black.
                let d = (dx * dx + dy * dy).sqrt() / std::f64::consts::SQRT_2;
                let t = ((d - (1.0 - softness)) / softness).clamp(0.0, 1.0);
                let a = t * t * strength;
                if a > 0.01 && canvas.set_pixel(px as f64, py as f64, color, a) {
                    painted += 1;
                }
            }
        }
        Ok(DrawOutput::text(
            format!(
                "vignette strength={strength} softness={} -> {}, {painted}px",
                softness_px.round() as i32,
                format_color_full(color)
            ),
            json!({"action":"vignette","painted":painted,"softness":softness_px,"strength":strength}),
        ))
    }

    pub(super) fn act_settings(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.ensure_canvas_mut()?;
        if let Some(opacity) = params.get("opacity").and_then(Value::as_f64) {
            canvas.opacity = clamp(opacity, 0.0, 1.0);
        }
        if let Some(aa) = params.get("antialias").and_then(Value::as_bool) {
            canvas.antialias = aa;
        }
        if let Some(blend) = params.get("blend") {
            canvas.blend = BlendMode::parse(Some(blend))?;
        }
        if let Some(sym) = params.get("mode").and_then(Value::as_str) {
            canvas.symmetry = Symmetry::parse(sym)?;
        }
        Ok(DrawOutput::text(
            format!(
                "settings: blend={:?} opacity={} antialias={} symmetry={}",
                canvas.blend,
                canvas.opacity,
                canvas.antialias,
                canvas.symmetry.name()
            ),
            json!({"action":"settings","opacity":canvas.opacity,"antialias":canvas.antialias,"symmetry":canvas.symmetry.name()}),
        ))
    }

    pub(super) fn act_palette(&mut self, params: &Value) -> Result<DrawOutput> {
        let name = string_or_fail(params, "name", "palette")?;
        let canvas = self.ensure_canvas_mut()?;
        let color = canvas.resolve_color(params["color"].as_str().unwrap_or(""))?;
        let resolved = canvas.set_palette(&name, &format_color_full(color))?;
        let key = name.trim().trim_start_matches('@').to_ascii_lowercase();
        Ok(DrawOutput::text(
            format!(
                "palette '{key}' = {} ({} color(s)) — use '{key}' or '@{key}' as a color",
                format_color_full(resolved),
                canvas.palette.len()
            ),
            json!({"action": "palette", "name": key, "color": format_color_full(resolved)}),
        ))
    }

    pub(super) fn act_palette_preset(&mut self, params: &Value) -> Result<DrawOutput> {
        let name = params["preset"]
            .as_str()
            .or_else(|| params["name"].as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let canvas = self.ensure_canvas_mut()?;
        let count = canvas.load_preset(&name)?;
        let keys: Vec<String> = canvas.palette.keys().cloned().collect();
        Ok(DrawOutput::text(
            format!(
                "loaded palette preset '{name}' ({count} colors: {}) — use the keys directly in sprites or colors",
                keys.join(" ")
            ),
            json!({"action": "palette_preset", "preset": name, "colors": count}),
        ))
    }

    pub(super) fn act_palette_show(&self) -> Result<DrawOutput> {
        let entries: Vec<(String, Rgba)> = self
            .canvas
            .as_ref()
            .map(|c| {
                let mut entries: Vec<_> = c.palette.iter().map(|(k, v)| (k.clone(), *v)).collect();
                entries.sort_by(|a, b| a.0.cmp(&b.0));
                entries
            })
            .unwrap_or_default();
        let current = if entries.is_empty() {
            "palette is empty".to_string()
        } else {
            format!(
                "palette ({}): {}",
                entries.len(),
                entries
                    .iter()
                    .map(|(k, v)| format!("{k}={}", format_color_full(*v)))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        };
        let presets = super::super::color::PALETTE_PRESETS
            .iter()
            .map(|(name, colors)| {
                format!(
                    "{name}({}): {}",
                    colors.len(),
                    colors
                        .iter()
                        .map(|(key, _)| *key)
                        .collect::<Vec<_>>()
                        .join(" ")
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let symmetry = self
            .canvas
            .as_ref()
            .map(|c| c.symmetry.name())
            .unwrap_or("off");
        Ok(DrawOutput::text(
            format!(
                "{current}\nsymmetry: {symmetry}\npresets via action=palette_preset preset=<name>:\n{presets}"
            ),
            json!({"action": "palette_show", "count": entries.len()}),
        ))
    }

    pub(super) fn act_palette_clear(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.ensure_canvas_mut()?;
        let (removed, text) = match params["name"].as_str() {
            None => {
                let count = canvas.palette.len();
                canvas.palette.clear();
                (count, format!("cleared {count} palette color(s)"))
            }
            Some(raw) => {
                let key = raw.trim().trim_start_matches('@').to_ascii_lowercase();
                let existed = canvas.palette.remove(&key).is_some();
                (
                    usize::from(existed),
                    if existed {
                        format!("removed palette color '{key}'")
                    } else {
                        format!("palette has no color '{key}' — nothing removed")
                    },
                )
            }
        };
        Ok(DrawOutput::text(
            text,
            json!({"action": "palette_clear", "removed": removed}),
        ))
    }

    // --- inspection ---------------------------------------------------------

    pub(super) fn act_inspect(&mut self, params: &Value) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
        let canvas = self.ensure_canvas()?;
        let limit = optional_number(params, "limit", 12.0)?.round() as usize;
        if !(1..=32).contains(&limit) {
            anyhow::bail!("inspect limit must be between 1 and 32 (got {limit})");
        }
        let histogram = region_histogram(canvas, rect, limit);
        let mut lines = vec![format!(
            "region ({},{}) {}x{} · {} unique color(s) across {} px",
            rect.x, rect.y, rect.w, rect.h, histogram.unique, histogram.total
        )];
        for entry in &histogram.top {
            let percent = (entry.count as f64 / histogram.total as f64) * 100.0;
            lines.push(format!("  {}  {percent:.1}%  {}px", entry.hex, entry.count));
        }
        if params.get("points").is_some() {
            for point in Self::points_or_fail(params, 1)? {
                let color = canvas.get_pixel(point.x.round() as i32, point.y.round() as i32);
                lines.push(format!(
                    "  ({},{}) = {}",
                    point.x,
                    point.y,
                    color
                        .map(format_color_full)
                        .unwrap_or_else(|| "outside canvas".to_string())
                ));
            }
        }
        let top: Vec<Value> = histogram
            .top
            .iter()
            .map(|entry| json!({"hex": entry.hex, "count": entry.count}))
            .collect();
        Ok(DrawOutput::text(
            lines.join("\n"),
            json!({"action": "inspect", "region": rect_json(rect), "unique": histogram.unique, "total": histogram.total, "top": top}),
        ))
    }

    /// Assemble the preview + legend block shared by `status` and `view`.
    fn ascii_body(preview: String, legend: String) -> String {
        if legend.is_empty() {
            preview
        } else {
            format!("{preview}\n{legend}")
        }
    }

    pub(super) fn act_status(&self) -> Result<DrawOutput> {
        let Some(canvas) = self.canvas.as_ref() else {
            return Ok(DrawOutput::text(
                "no canvas yet — call action=new with width/height (and optional background) to create one. Choose a size that fits the subject (e.g. 64x64 icon, 256x256 scene, 512x320 landscape).",
                json!({"action": "status", "canvas": null}),
            ));
        };
        let full = Rect {
            x: 0,
            y: 0,
            w: canvas.width as i32,
            h: canvas.height as i32,
        };
        let histogram: Histogram = region_histogram(canvas, full, 1);
        let (preview, legend) = render_ascii_preview(canvas, PREVIEW_COLS);
        let bounds = canvas.content_bounds();
        let header = format!(
            "canvas {}x{} · bg {} · {} op(s) · undo {}/redo {} · symmetry {} · palette {} · {} unique color(s) · {}",
            canvas.width,
            canvas.height,
            format_color_full(self.background),
            self.operations,
            self.undo.len(),
            self.redo.len(),
            canvas.symmetry.name(),
            canvas.palette.len(),
            histogram.unique,
            bounds
                .map(|b| format!("content {}x{} at ({},{})", b.w, b.h, b.x, b.y))
                .unwrap_or_else(|| "empty".to_string()),
        );
        let body = Self::ascii_body(preview, legend);
        Ok(DrawOutput::text(
            format!("{header}\n{body}"),
            json!({
                "action": "status", "width": canvas.width, "height": canvas.height,
                "operations": self.operations, "undoDepth": self.undo.len(),
                "redoDepth": self.redo.len(), "uniqueColors": histogram.unique,
                "symmetry": canvas.symmetry.name(), "palette": canvas.palette.len(),
                "content": bounds.map(rect_json),
            }),
        ))
    }

    /// Look at the canvas: PNG when the model can see images, ASCII preview
    /// otherwise. A text-only model asked for `view` used to get "PNG attached"
    /// with no way to actually see it — the honest fallback is a character grid.
    pub(super) fn act_view(
        &mut self,
        params: &Value,
        model_supports_images: bool,
    ) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
        let canvas = self.ensure_canvas()?;

        if !model_supports_images {
            return self.view_ascii(canvas, rect, params);
        }

        let scale = if params.get("scale").is_some() {
            Some(optional_number(params, "scale", 1.0)?)
        } else {
            None
        };
        let grid = if params.get("grid").is_some() {
            optional_number(params, "grid", 0.0)?.round() as usize
        } else {
            0
        };
        let rendered: PngResult = render_png(canvas, rect, scale, grid)?;
        let suffix = if grid > 0 {
            format!(", grid {grid}")
        } else {
            String::new()
        };
        let text = format!(
            "canvas {}x{} · region ({},{}) {}x{} · rendered {}x{} (scale {}{suffix}) — \
             PNG attached: judge the image now, then keep drawing or save",
            canvas.width,
            canvas.height,
            rect.x,
            rect.y,
            rect.w,
            rect.h,
            rendered.width,
            rendered.height,
            rendered.scale
        );
        let details = json!({
            "action": "view", "mode": "png", "width": canvas.width, "height": canvas.height,
            "region": rect_json(rect), "scale": rendered.scale, "grid": grid,
            "bytes": rendered.bytes.len(),
        });
        Ok(DrawOutput {
            text,
            details,
            image: Some(rendered.bytes),
        })
    }

    /// The text-only `view`: whole-canvas character grid plus a color legend.
    ///
    /// Region/scale/grid only apply to PNG output, so when the caller passed a
    /// region the text says so instead of silently ignoring it.
    fn view_ascii(&self, canvas: &Canvas, rect: Rect, params: &Value) -> Result<DrawOutput> {
        let cols = optional_number(params, "cols", PREVIEW_COLS as f64)?.round() as usize;
        let cols = cols.clamp(8, canvas.width);
        let (preview, legend) = render_ascii_preview(canvas, cols);
        let body = Self::ascii_body(preview, legend);
        let whole = rect.x == 0
            && rect.y == 0
            && rect.w == canvas.width as i32
            && rect.h == canvas.height as i32;
        let note = if whole {
            String::new()
        } else {
            " (ASCII preview always shows the whole canvas — region/scale/grid apply to PNG \
             output only)"
                .to_string()
        };
        let text = format!(
            "canvas {}x{} · ASCII preview ({cols} cols){note}:\n{body}",
            canvas.width, canvas.height
        );
        Ok(DrawOutput::text(
            text,
            json!({
                "action": "view", "mode": "ascii",
                "width": canvas.width, "height": canvas.height,
                "cols": cols, "region": rect_json(rect),
            }),
        ))
    }

    pub(super) fn act_save(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.ensure_canvas()?;
        let requested = params["path"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("drawing.png");
        let joined = if Path::new(requested).is_absolute() {
            PathBuf::from(requested)
        } else {
            self.workdir.join(requested)
        };
        super::super::super::confine_to_workdir(&joined, &self.workdir, "path")
            .with_context(|| "draw save path must stay inside the working directory")?;
        let region = if params.get("w").is_some() || params.get("h").is_some() {
            Self::rect_or_canvas(self.ensure_canvas()?, params)?
        } else {
            Rect {
                x: 0,
                y: 0,
                w: canvas.width as i32,
                h: canvas.height as i32,
            }
        };
        let scale = optional_number(params, "scale", 1.0)?.round() as usize;
        if !(1..=32).contains(&scale) {
            anyhow::bail!("save scale must be between 1 and 32 (got {scale})");
        }
        let grid = optional_number(params, "grid", 0.0)?.round() as usize;
        let rendered = render_png(canvas, region, Some(scale as f64), grid)?;
        if let Some(parent) = joined.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(&joined, &rendered.bytes)
            .with_context(|| format!("writing {}", joined.display()))?;
        // A flat backdrop is a valid PNG and a useless file: the ops before this
        // one painted nothing, or painted off-canvas, and `save` reported a clean
        // success either way. Say so, and point at what to check.
        let empty = canvas.content_bounds().is_none();
        let empty_note = if empty {
            " WARNING: the canvas holds nothing but its background, so this PNG is a flat \n\
             {}x{} rectangle. No op before this one changed a pixel — check the earlier \n\
             receipts for 'painted 0px', and confirm the anchors (circle/ellipse/arc/spray \n\
             take a CENTER cx/cy, rect/sprite/text a top-left corner, line x/y plus x2/y2)."
                .to_string()
                .replace("{}x{}", &format!("{}x{}", canvas.width, canvas.height))
        } else {
            String::new()
        };
        Ok(DrawOutput::text(
            format!(
                "saved {}x{} PNG (scale {scale}) to {} ({} bytes){empty_note}",
                rendered.width,
                rendered.height,
                joined.display(),
                rendered.bytes.len()
            ),
            json!({"action": "save", "path": joined.to_string_lossy(), "bytes": rendered.bytes.len(),
                   "scale": scale, "empty": empty}),
        ))
    }

    pub(super) fn act_clear(&mut self) -> Result<DrawOutput> {
        // Scoped so the mutable borrow ends before the backdrop is re-recorded.
        let background = {
            let canvas = self.ensure_canvas_mut()?;
            canvas.clear();
            format_color_full(canvas.background)
        };
        // Clearing wipes the artwork, so the flat fill *is* the new backdrop.
        self.backdrop = self.canvas.as_ref().map(|c| c.data.clone());
        Ok(DrawOutput::text(
            format!("canvas cleared to background {background}"),
            json!({"action": "clear"}),
        ))
    }

    /// The action reference: the whole catalogue, or one action's card.
    ///
    /// Read-only and canvas-independent — it answers "what keys does this
    /// action take, where is its anchor" so the model never has to guess.
    pub(super) fn act_help(&self, params: &Value) -> Result<DrawOutput> {
        let about = params.get("about").and_then(Value::as_str);
        let text = help::render(about)?;
        Ok(DrawOutput::text(
            text,
            json!({"action": "help", "about": about}),
        ))
    }

    /// `steps` for undo/redo: an integer >= 1, default 1.
    fn step_count(params: &Value) -> Result<usize> {
        let steps = optional_number(params, "steps", 1.0)?;
        if !(steps >= 1.0 && steps == steps.round()) {
            anyhow::bail!("'steps' must be an integer >= 1 (got {steps})");
        }
        Ok(steps as usize)
    }

    pub(super) fn act_undo(&mut self, params: &Value) -> Result<DrawOutput> {
        let requested = Self::step_count(params)?;
        let available = self.undo.len();
        if available == 0 {
            anyhow::bail!("nothing to undo — the undo stack is empty");
        }
        let steps = requested.min(available);
        for _ in 0..steps {
            let previous = self.undo.pop().expect("loop bounded by available");
            if let Some(canvas) = self.canvas.as_ref() {
                self.redo.push(canvas.clone_with_settings());
            }
            self.background = previous.background;
            self.canvas = Some(previous);
        }
        let capped = if steps < requested {
            format!(" (requested {requested}, only {available} available)")
        } else {
            String::new()
        };
        Ok(DrawOutput::text(
            format!(
                "undid {steps} edit(s){capped} — {} undo step(s) left, {} redo step(s) available",
                self.undo.len(),
                self.redo.len()
            ),
            json!({
                "action": "undo", "steps": steps,
                "remaining": self.undo.len(), "redo": self.redo.len(),
            }),
        ))
    }

    pub(super) fn act_redo(&mut self, params: &Value) -> Result<DrawOutput> {
        let requested = Self::step_count(params)?;
        let available = self.redo.len();
        if available == 0 {
            anyhow::bail!("nothing to redo — the redo stack is empty");
        }
        let steps = requested.min(available);
        for _ in 0..steps {
            let next = self.redo.pop().expect("loop bounded by available");
            if let Some(canvas) = self.canvas.as_ref() {
                self.undo.push(canvas.clone_with_settings());
            }
            self.background = next.background;
            self.canvas = Some(next);
        }
        self.trim_undo();
        let capped = if steps < requested {
            format!(" (requested {requested}, only {available} available)")
        } else {
            String::new()
        };
        Ok(DrawOutput::text(
            format!(
                "redid {steps} edit(s){capped} — {} redo step(s) left, {} undo step(s) available",
                self.redo.len(),
                self.undo.len()
            ),
            json!({
                "action": "redo", "steps": steps,
                "redo": self.redo.len(), "remaining": self.undo.len(),
            }),
        ))
    }

    // --- persistence --------------------------------------------------------

    pub(super) fn persist(&self) -> Result<()> {
        let Some(canvas) = self.canvas.as_ref() else {
            return Ok(());
        };
        let rle = encode_rle(&canvas.data);
        let use_rle = rle.len() <= canvas.data.len();
        let palette: serde_json::Map<String, Value> = canvas
            .palette
            .iter()
            .map(|(name, color)| (name.clone(), json!(format_color_full(*color))))
            .collect();
        // Only worth writing when it actually differs from a flat fill, which
        // is the common case and would otherwise double the state file.
        let backdrop = self
            .backdrop
            .as_ref()
            .filter(|data| {
                data.len() == canvas.data.len()
                    && data
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .any(|pixel| *pixel != self.background)
            })
            .map(|data| encode_rle(data));
        let state = json!({
            "version": 1,
            "width": canvas.width,
            "height": canvas.height,
            "background": self.background,
            "backdrop": backdrop,
            "operations": self.operations,
            "encoding": if use_rle { "rle" } else { "raw" },
            "data": if use_rle {
                json!(rle)
            } else {
                json!(base64::engine::general_purpose::STANDARD.encode(&canvas.data))
            },
            "palette": palette,
            "symmetry": canvas.symmetry.name(),
        });
        if let Some(parent) = self.state_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let bytes = serde_json::to_vec(&state)?;
        super::super::super::atomic_write(&self.state_path, &bytes)
    }
}
