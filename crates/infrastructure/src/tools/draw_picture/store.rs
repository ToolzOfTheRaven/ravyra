//! Action dispatcher and persistent state for `draw_picture`.
//!
//! One [`DrawingStore`] is owned by `ToolContext` and loaded from
//! `~/.ravyra/draw-picture-state.json` on first use, so the painting survives
//! sessions exactly like the original pi extension. Every mutating action is
//! one undo step; `batch` collapses many actions into a single step so the
//! model can build a detailed picture in a few tool calls.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use base64::Engine;
use serde_json::{Value, json};

use super::color::{BlendMode, Rect, Rgba, Symmetry, clamp, format_color_full, parse_color};
use super::raster::{
    Canvas, DEFAULT_BACKGROUND, Histogram, MAX_DIMENSION, MIN_DIMENSION, PngResult, adjust_region,
    blur_region, copy_region, decode_rle, draw_text, drop_shadow, encode_rle, flip_canvas,
    outline_region, paint_dither, paint_gradient, paint_noise, region_histogram,
    render_ascii_preview, render_png, replace_color, rotate_arbitrary, rotate_canvas,
};

/// Result of one draw action: text for the model plus an optional PNG.
#[derive(Debug)]
pub struct DrawOutput {
    pub text: String,
    pub details: Value,
    pub image: Option<Vec<u8>>,
}

impl DrawOutput {
    fn text(text: impl Into<String>, details: Value) -> Self {
        Self {
            text: text.into(),
            details,
            image: None,
        }
    }
}

/// Undo depth is per-pass in practice: a pass-based workflow (block-in ->
/// solids -> values -> detail) wants to step back several passes when a
/// structure is wrong. 16 steps / 32MB ran out after roughly one and a half
/// real passes on a portrait-sized canvas, which forced repainting mistakes
/// instead of stepping back past them.
const UNDO_LIMIT: usize = 64;
const UNDO_BUDGET_BYTES: usize = 64 * 1024 * 1024;
const PREVIEW_COLS: usize = 72;
const MAX_BATCH_OPS: usize = 500;

const ACTIONS: &[&str] = &[
    "new",
    "pixel",
    "pixels",
    "rect",
    "erase",
    "line",
    "polyline",
    "curve",
    "circle",
    "ellipse",
    "polygon",
    "fill",
    "gradient",
    "dither",
    "noise",
    "sprite",
    "text",
    "outline",
    "shadow",
    "blur",
    "adjust",
    "copy",
    "flip",
    "rotate",
    "replace",
    "symmetry",
    "round_rect",
    "arc",
    "spray",
    "resize",
    "crop",
    "import",
    "pick",
    "vignette",
    "settings",
    "palette",
    "palette_preset",
    "palette_show",
    "palette_clear",
    "inspect",
    "status",
    "view",
    "save",
    "clear",
    "undo",
    "redo",
    "batch",
];

const MUTATING_ACTIONS: &[&str] = &[
    "pixel",
    "pixels",
    "rect",
    "erase",
    "line",
    "polyline",
    "curve",
    "circle",
    "ellipse",
    "polygon",
    "fill",
    "gradient",
    "dither",
    "noise",
    "sprite",
    "text",
    "outline",
    "shadow",
    "blur",
    "adjust",
    "copy",
    "flip",
    "rotate",
    "replace",
    "symmetry",
    "round_rect",
    "arc",
    "spray",
    "resize",
    "crop",
    "import",
    "vignette",
    "settings",
    "palette",
    "palette_preset",
    "palette_clear",
    "clear",
    "new",
    "undo",
    "redo",
];

const BATCH_FORBIDDEN: &[&str] = &[
    "batch",
    "undo",
    "redo",
    "view",
    "save",
    "status",
    "inspect",
    "palette_show",
];

/// Persistent painting studio.
pub struct DrawingStore {
    pub canvas: Option<Canvas>,
    background: Rgba,
    /// Pristine copy of the backdrop pixels `erase` restores from.
    ///
    /// `erase` used to fill with `background`, one flat color, which stamped a
    /// dead rectangle over any non-flat backdrop — a gradient, a vignette, a
    /// sky — while the receipt claimed it had restored the background. There is
    /// no color that can stand in for "whatever was here", so this keeps it.
    backdrop: Option<Vec<u8>>,
    operations: u64,
    undo: Vec<Canvas>,
    redo: Vec<Canvas>,
    state_path: PathBuf,
    workdir: PathBuf,
    in_batch: bool,
}

impl DrawingStore {
    /// Create an empty store whose state will be written to `state_path`.
    pub fn new(state_path: PathBuf, workdir: PathBuf) -> Self {
        Self {
            canvas: None,
            background: DEFAULT_BACKGROUND,
            backdrop: None,
            operations: 0,
            undo: Vec::new(),
            redo: Vec::new(),
            state_path,
            workdir,
            in_batch: false,
        }
    }

    /// Load persisted state, returning `None` when missing or corrupt.
    pub fn load(state_path: PathBuf, workdir: PathBuf) -> Option<Self> {
        let text = std::fs::read_to_string(&state_path).ok()?;
        let state: Value = serde_json::from_str(&text).ok()?;
        if state["version"].as_i64() != Some(1) {
            return None;
        }
        let width = usize::try_from(state["width"].as_i64()?).ok()?;
        let height = usize::try_from(state["height"].as_i64()?).ok()?;
        let background = rgba_from_value(&state["background"])?;
        let mut store = Self::new(state_path, workdir);
        store.background = background;
        store.operations = state["operations"].as_u64().unwrap_or(0);
        store.canvas = match state["encoding"].as_str()? {
            "raw" => {
                let b64 = state["data"].as_str()?;
                let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
                Some(Canvas::from_raw(width, height, background, &bytes).ok()?)
            }
            _ => {
                let flat: Vec<u64> = serde_json::from_value(state["data"].clone()).ok()?;
                Some(Canvas::from_rle(width, height, background, &flat).ok()?)
            }
        };
        if let Some(palette) = state["palette"].as_object() {
            for (name, value) in palette {
                if let Some(raw) = value.as_str().and_then(parse_color) {
                    store.canvas_mut().palette.insert(name.clone(), raw);
                }
            }
        }
        if let Some(mode) = state["symmetry"]
            .as_str()
            .and_then(|s| Symmetry::parse(s).ok())
        {
            store.canvas_mut().symmetry = mode;
        }
        // Older state files have no backdrop; leaving it `None` sends `erase`
        // down its flat-background fallback instead of guessing. A backdrop that
        // fails to decode is dropped the same way rather than aborting the load.
        let backdrop = state["backdrop"]
            .as_array()
            .and_then(|flat| serde_json::from_value::<Vec<u64>>(Value::Array(flat.clone())).ok());
        if let Some(pixels) = backdrop {
            let mut restored = vec![0u8; width * height * 4];
            if decode_rle(&pixels, width * height, &mut restored).is_ok() {
                store.backdrop = Some(restored);
            }
        }
        Some(store)
    }

    fn canvas_mut(&mut self) -> &mut Canvas {
        self.canvas.as_mut().expect("canvas checked by caller")
    }

    /// Validate and run one action, returning an error result instead of
    /// aborting the agent loop (P3: errors are prompts for the next call).
    pub fn run(&mut self, params: &Value) -> Result<DrawOutput> {
        let action = params["action"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("'action' is required — one of: {}", ACTIONS.join(", ")))?;
        if !ACTIONS.contains(&action) {
            anyhow::bail!(
                "unknown action '{action}' — expected one of: {}",
                ACTIONS.join(", ")
            );
        }
        if action == "batch" {
            return self.act_batch(params);
        }

        let mutating = MUTATING_ACTIONS.contains(&action);
        let record_undo = mutating && !matches!(action, "new" | "undo" | "redo");
        if record_undo {
            self.push_undo();
        }
        let undo_len = self.undo.len();
        let redo_len = self.redo.len();
        let before_canvas = self.canvas.as_ref().map(Canvas::clone_with_settings);
        let before_background = self.background;

        match self.dispatch(params) {
            Ok(output) => {
                if mutating {
                    self.operations += 1;
                    // Only for real paint ops: `undo`/`redo`/`new` must not
                    // re-record the backdrop, or stepping back would bake the
                    // state being stepped *out of* in as the thing to restore.
                    if record_undo {
                        self.refresh_backdrop(params);
                    }
                    self.persist()?;
                }
                Ok(output)
            }
            Err(error) => {
                // Roll back a partially applied action: the state the model
                // sees after an error must be the state before the attempt.
                // Without this, a failed sprite/text op could leave half its
                // pixels painted while promising an undo step that never happened.
                self.canvas = before_canvas;
                self.background = before_background;
                self.undo.truncate(undo_len);
                self.redo.truncate(redo_len);
                Err(error)
            }
        }
    }

    fn dispatch(&mut self, params: &Value) -> Result<DrawOutput> {
        match action_str(params)? {
            "new" => self.act_new(params),
            "pixel" => self.act_pixel(params),
            "pixels" => self.act_pixels(params),
            "rect" => self.act_rect(params),
            "erase" => self.act_erase(params),
            "line" => self.act_line(params),
            "polyline" => self.act_polyline(params),
            "curve" => self.act_curve(params),
            "circle" => self.act_circle(params),
            "ellipse" => self.act_ellipse(params),
            "polygon" => self.act_polygon(params),
            "fill" => self.act_fill(params),
            "gradient" => self.act_gradient(params),
            "dither" => self.act_dither(params),
            "noise" => self.act_noise(params),
            "sprite" => self.act_sprite(params),
            "text" => self.act_text(params),
            "outline" => self.act_outline(params),
            "shadow" => self.act_shadow(params),
            "blur" => self.act_blur(params),
            "adjust" => self.act_adjust(params),
            "copy" => self.act_copy(params),
            "flip" => self.act_flip(params),
            "rotate" => self.act_rotate(params),
            "replace" => self.act_replace(params),
            "symmetry" => self.act_symmetry(params),
            "round_rect" => self.act_round_rect(params),
            "arc" => self.act_arc(params),
            "spray" => self.act_spray(params),
            "resize" => self.act_resize(params),
            "crop" => self.act_crop(params),
            "import" => self.act_import(params),
            "pick" => self.act_pick(params),
            "vignette" => self.act_vignette(params),
            "settings" => self.act_settings(params),
            "palette" => self.act_palette(params),
            "palette_preset" => self.act_palette_preset(params),
            "palette_show" => self.act_palette_show(),
            "palette_clear" => self.act_palette_clear(params),
            "inspect" => self.act_inspect(params),
            "status" => self.act_status(),
            "view" => self.act_view(params),
            "save" => self.act_save(params),
            "clear" => self.act_clear(),
            "undo" => self.act_undo(),
            "redo" => self.act_redo(),
            "batch" => anyhow::bail!("batch cannot contain another batch"),
            other => anyhow::bail!("unknown action '{other}'"),
        }
    }

    // --- undo / redo / batch ------------------------------------------------

    fn push_undo(&mut self) {
        if let Some(canvas) = &self.canvas {
            self.undo.push(canvas.clone_with_settings());
            self.redo.clear();
            self.trim_undo();
        }
    }

    fn trim_undo(&mut self) {
        while self.undo.len() > UNDO_LIMIT {
            self.undo.remove(0);
        }
        let mut bytes: usize = self.undo.iter().map(|c| c.data.len()).sum();
        while !self.undo.is_empty() && bytes > UNDO_BUDGET_BYTES {
            bytes -= self.undo.remove(0).data.len();
        }
    }

    fn act_batch(&mut self, params: &Value) -> Result<DrawOutput> {
        let ops = params["ops"]
            .as_array()
            .filter(|ops| !ops.is_empty())
            .ok_or_else(|| {
                anyhow!("action 'batch' needs 'ops': a non-empty array of draw actions")
            })?;
        if ops.len() > MAX_BATCH_OPS {
            anyhow::bail!(
                "batch is limited to {MAX_BATCH_OPS} ops (got {}) — split it into several batches",
                ops.len()
            );
        }
        if self.in_batch {
            anyhow::bail!("batch cannot contain another batch");
        }
        for (index, op) in ops.iter().enumerate() {
            let name = op["action"].as_str().unwrap_or("");
            if !ACTIONS.contains(&name) {
                anyhow::bail!(
                    "batch op {} has unknown action '{}' — expected one of: {}",
                    index + 1,
                    name,
                    ACTIONS.join(", ")
                );
            }
            if BATCH_FORBIDDEN.contains(&name) {
                anyhow::bail!(
                    "batch op {}: '{name}' cannot run inside a batch (batch/undo/redo/view/save/status/inspect/palette_show are not paintable)",
                    index + 1
                );
            }
        }

        let before = self.canvas.as_ref().map(Canvas::clone_with_settings);
        let before_background = self.background;
        let before_operations = self.operations;
        let before_undo = self.undo.clone();
        let before_redo = self.redo.clone();
        let mut notes: Vec<String> = Vec::new();
        let mut completed = 0usize;
        self.in_batch = true;
        for op in ops {
            let output = self.dispatch(op).map_err(|error| {
                // Restore the pre-batch state on any failure: a batch is one
                // atomic undo step, never a half-applied picture.
                self.canvas = before.clone();
                self.background = before_background;
                self.operations = before_operations;
                self.undo = before_undo.clone();
                self.redo = before_redo.clone();
                self.in_batch = false;
                anyhow!(
                    "batch rolled back at op {}/{} ({}): {error}",
                    completed + 1,
                    ops.len(),
                    action_str(op).unwrap_or("?")
                )
            })?;
            // Batches dispatch straight past `run`, so the backdrop has to be
            // refreshed here too or a batched gradient never becomes one.
            self.refresh_backdrop(op);
            notes.push(output.text.lines().next().unwrap_or("").to_string());
            completed += 1;
        }
        self.in_batch = false;
        if let Some(canvas) = before {
            self.undo.push(canvas);
            self.trim_undo();
        }
        self.redo.clear();
        self.operations = before_operations + 1;
        self.persist()?;

        let shown = if notes.len() > 40 {
            let mut trimmed: Vec<String> = notes[..40].to_vec();
            trimmed.push(format!("… +{} more ops", notes.len() - 40));
            trimmed
        } else {
            notes
        };
        Ok(DrawOutput::text(
            format!(
                "batch: {completed} op(s) applied in one undo step\n{}",
                shown.join("\n")
            ),
            json!({"action": "batch", "ops": completed, "undoDepth": self.undo.len()}),
        ))
    }

    // --- parameter helpers --------------------------------------------------

    fn ensure_canvas(&self) -> Result<&Canvas> {
        self.canvas.as_ref().ok_or_else(|| {
            anyhow!(
                "no canvas yet — start with action 'new' and choose width/height (and optional background) that fit the image you want to create"
            )
        })
    }

    fn ensure_canvas_mut(&mut self) -> Result<&mut Canvas> {
        self.canvas.as_mut().ok_or_else(|| {
            anyhow!(
                "no canvas yet — start with action 'new' and choose width/height (and optional background) that fit the image you want to create"
            )
        })
    }

    /// Apply per-call paint settings, then hand out the canvas.
    fn begin_paint(&mut self, params: &Value) -> Result<&mut Canvas> {
        let blend = BlendMode::parse(params.get("blend"))?;
        let raw_opacity = optional_number(params, "opacity", 1.0)?;
        let opacity = clamp(
            if raw_opacity > 1.0 {
                raw_opacity / 100.0
            } else {
                raw_opacity
            },
            0.0,
            1.0,
        );
        let antialias = params["antialias"].as_bool().unwrap_or(true);
        let canvas = self.ensure_canvas_mut()?;
        canvas.blend = blend;
        canvas.opacity = opacity;
        canvas.antialias = antialias;
        Ok(canvas)
    }

    /// Parameter helpers are free functions so they can be called while the
    /// canvas is mutably borrowed by `begin_paint` (P4: validate before paint,
    /// but without fighting the borrow checker).
    fn number_or_fail(
        params: &Value,
        key: &str,
        action: &str,
        min: Option<f64>,
        max: Option<f64>,
    ) -> Result<i32> {
        let value = coerce_number(&params[key])
            .ok_or_else(|| anyhow!("action '{action}' needs a number for '{key}'"))?;
        let number = value.round() as i32;
        if let Some(min) = min
            && (number as f64) < min
        {
            anyhow::bail!("'{key}' must be >= {} (got {number})", min as i32);
        }
        if let Some(max) = max
            && (number as f64) > max
        {
            anyhow::bail!("'{key}' must be <= {} (got {number})", max as i32);
        }
        Ok(number)
    }

    fn xywh_or_fail(params: &Value, action: &str) -> Result<(i32, i32, i32, i32)> {
        let x = Self::number_or_fail(params, "x", action, None, None)?;
        let y = Self::number_or_fail(params, "y", action, None, None)?;
        let w = Self::number_or_fail(params, "w", action, Some(1.0), None)?;
        let h = Self::number_or_fail(params, "h", action, Some(1.0), None)?;
        Ok((x, y, w, h))
    }

    fn color_or_fail(
        canvas: &Canvas,
        params: &Value,
        key: &str,
        fallback: Option<Rgba>,
    ) -> Result<Rgba> {
        let action = action_str(params).unwrap_or("?");
        let Some(raw) = params[key].as_str() else {
            return fallback.ok_or_else(|| {
                anyhow!("action '{action}' needs '{key}' (hex like #ff00aa, a color name, or a palette key)")
            });
        };
        canvas.resolve_color(raw)
    }

    /// Resolve a color from `primary`, falling back to the legacy `alias` key.
    ///
    /// The gradient schema once documented `from`/`to` while the implementation
    /// only read `color`/`color2`, so a model that followed the docs lost a turn
    /// to a rollback. Both names work now, and a missing color names both.
    fn color_or_alias(canvas: &Canvas, params: &Value, primary: &str, alias: &str) -> Result<Rgba> {
        let action = action_str(params).unwrap_or("?");
        for key in [primary, alias] {
            if let Some(raw) = params[key].as_str() {
                return canvas.resolve_color(raw);
            }
        }
        anyhow::bail!(
            "action '{action}' needs '{primary}' (alias '{alias}'): hex like #ff00aa, a color name, or a palette key"
        )
    }

    fn optional_color(canvas: &Canvas, params: &Value, key: &str) -> Result<Option<Rgba>> {
        match params[key].as_str() {
            Some(raw) => Ok(Some(canvas.resolve_color(raw)?)),
            None => Ok(None),
        }
    }

    /// Region from x/y/w/h, defaulting to the whole canvas.
    fn rect_or_canvas(canvas: &Canvas, params: &Value) -> Result<Rect> {
        let x = optional_number(params, "x", 0.0)? as i32;
        let y = optional_number(params, "y", 0.0)? as i32;
        let w = match params.get("w") {
            None => canvas.width as i32 - x,
            Some(_) => optional_number(params, "w", 0.0)? as i32,
        };
        let h = match params.get("h") {
            None => canvas.height as i32 - y,
            Some(_) => optional_number(params, "h", 0.0)? as i32,
        };
        if w <= 0 || h <= 0 {
            anyhow::bail!("region width and height must be positive (got {w}x{h})");
        }
        Ok(super::color::clamp_rect(
            Rect { x, y, w, h },
            canvas.width,
            canvas.height,
        ))
    }

    /// Re-record the backdrop after a paint op that replaced the whole canvas.
    ///
    /// Only an *opaque, non-combining* full-canvas paint counts: that is an op
    /// establishing the backdrop (a sky gradient, a base wash), not one laying
    /// a translucent layer on top of existing artwork. Refreshing on the latter
    /// would bake the artwork into the backdrop and make `erase` restore it.
    fn refresh_backdrop(&mut self, params: &Value) {
        let Some(canvas) = self.canvas.as_ref() else {
            return;
        };
        if !Self::establishes_backdrop(canvas, params) {
            return;
        }
        self.backdrop = Some(canvas.data.clone());
    }

    /// True when `params` describes a paint covering the entire canvas opaquely.
    fn establishes_backdrop(canvas: &Canvas, params: &Value) -> bool {
        let opacity = match optional_number(params, "opacity", 1.0) {
            Ok(value) if value > 1.0 => value / 100.0,
            Ok(value) => value,
            Err(_) => return false,
        };
        if opacity < 1.0 {
            return false;
        }
        let combining = params
            .get("blend")
            .and_then(Value::as_str)
            .is_some_and(|raw| !matches!(raw.to_ascii_lowercase().as_str(), "normal" | "replace"));
        if combining {
            return false;
        }
        let width = canvas.width as f64;
        let height = canvas.height as f64;
        let x = optional_number(params, "x", 0.0).unwrap_or(0.0) as i32;
        let y = optional_number(params, "y", 0.0).unwrap_or(0.0) as i32;
        let w = optional_number(params, "w", width).unwrap_or(width) as i32;
        let h = optional_number(params, "h", height).unwrap_or(height) as i32;
        x <= 0 && y <= 0 && x + w >= canvas.width as i32 && y + h >= canvas.height as i32
    }

    /// Re-derive the backdrop after a geometry transform.
    ///
    /// `resize`/`crop`/`rotate` change how coordinates map to pixels, so a stale
    /// buffer would restore the wrong pixels — and on a square canvas it would
    /// do so silently, because the length guard still passes. Running the
    /// backdrop through the same transform keeps `erase` honest instead of
    /// dropping back to a flat fill it would then have to warn about.
    fn transform_backdrop(&mut self, transform: impl FnOnce(&Canvas) -> Canvas) {
        let Some(data) = self.backdrop.clone() else {
            return;
        };
        let Some(canvas) = self.canvas.as_ref() else {
            return;
        };
        let (width, height, background) = (canvas.width, canvas.height, canvas.background);
        let Ok(source) = Canvas::from_raw(width, height, background, &data) else {
            return;
        };
        let result = transform(&source);
        let fits = self
            .canvas
            .as_ref()
            .map(|canvas| canvas.width == result.width && canvas.height == result.height)
            .unwrap_or(false);
        if fits {
            self.backdrop = Some(result.data);
        }
    }

    fn required_rect(canvas: &Canvas, params: &Value) -> Result<Rect> {
        let action = action_str(params).unwrap_or("?");
        let x = Self::number_or_fail(params, "x", action, None, None)?;
        let y = Self::number_or_fail(params, "y", action, None, None)?;
        let w = Self::number_or_fail(params, "w", action, Some(1.0), None)?;
        let h = Self::number_or_fail(params, "h", action, Some(1.0), None)?;
        if x < 0 || y < 0 || x + w > canvas.width as i32 || y + h > canvas.height as i32 {
            anyhow::bail!(
                "region ({x},{y}) {w}x{h} does not fit the {}x{} canvas",
                canvas.width,
                canvas.height
            );
        }
        Ok(Rect { x, y, w, h })
    }

    fn points_or_fail(params: &Value, minimum: usize) -> Result<Vec<Point>> {
        let action = action_str(params).unwrap_or("?");
        let raw = params["points"].as_array().ok_or_else(|| {
            anyhow!("action '{action}' needs 'points': at least {minimum} [x, y] pairs")
        })?;
        if raw.len() < minimum {
            anyhow::bail!(
                "action '{action}' needs 'points': at least {minimum} [x, y] pairs (got {})",
                raw.len()
            );
        }
        raw.iter()
            .enumerate()
            .map(|(index, point)| {
                let pair = point.as_array().ok_or_else(|| {
                    anyhow!("points[{index}] must be [x, y] numbers (optionally [x, y, color])")
                })?;
                if pair.len() < 2 {
                    anyhow::bail!(
                        "points[{index}] must be [x, y] numbers (optionally [x, y, color])"
                    );
                }
                let x = pair[0].as_f64().filter(|v| v.is_finite());
                let y = pair[1].as_f64().filter(|v| v.is_finite());
                let (Some(x), Some(y)) = (x, y) else {
                    anyhow::bail!(
                        "points[{index}] must be [x, y] numbers (optionally [x, y, color])"
                    );
                };
                let color = pair.get(2).and_then(Value::as_str).map(str::to_string);
                Ok(Point { x, y, color })
            })
            .collect()
    }

    fn parse_axis(params: &Value, fallback: &str) -> Result<(&'static str, &'static str)> {
        let raw = params["flip"]
            .as_str()
            .or_else(|| params["turn"].as_str())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        match raw.as_str() {
            "" => Ok(axis_pair(fallback)),
            "h" | "x" | "horizontal" => Ok(("h", "n")),
            "v" | "y" | "vertical" => Ok(("n", "v")),
            "both" | "hv" | "xy" => Ok(("h", "v")),
            _ => anyhow::bail!("flip must be horizontal|vertical|both, got '{raw}'"),
        }
    }

    // --- canvas + primitives ------------------------------------------------

    fn act_new(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_pixel(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_pixels(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_rect(&mut self, params: &Value) -> Result<DrawOutput> {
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
    fn act_erase(&mut self, params: &Value) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
        // Snapshot before `begin_paint` takes the mutable borrow of `self`.
        let backdrop = self.backdrop.clone();
        let canvas = self.begin_paint(params)?;
        let background = canvas.background;
        let (painted, source) = match backdrop.as_deref() {
            Some(data) if data.len() == canvas.data.len() => {
                (canvas.restore_from(rect, data), "backdrop")
            }
            _ => {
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
                (painted, "background")
            }
        };
        Ok(DrawOutput::text(
            format!(
                "erased ({},{}) {}x{} back to the {source}, {painted}px",
                rect.x, rect.y, rect.w, rect.h
            ),
            json!({"action": "erase", "painted": painted, "source": source}),
        ))
    }

    fn act_line(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_polyline(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_curve(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_circle(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.begin_paint(params)?;
        let x = Self::number_or_fail(params, "x", "circle", None, None)?;
        let y = Self::number_or_fail(params, "y", "circle", None, None)?;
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
        let filled = params["filled"].as_bool().unwrap_or(false);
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

    fn act_ellipse(&mut self, params: &Value) -> Result<DrawOutput> {
        let canvas = self.begin_paint(params)?;
        let x = Self::number_or_fail(params, "x", "ellipse", None, None)?;
        let y = Self::number_or_fail(params, "y", "ellipse", None, None)?;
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
        let filled = params["filled"].as_bool().unwrap_or(false);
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

    fn act_polygon(&mut self, params: &Value) -> Result<DrawOutput> {
        let points = Self::points_or_fail(params, 3)?;
        let coords: Vec<[f64; 2]> = points.iter().map(|p| [p.x, p.y]).collect();
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let filled = params["filled"].as_bool().unwrap_or(true);
        let painted = if filled {
            super::raster::Canvas::fill_polygon(canvas, &coords, color)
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

    fn act_fill(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_gradient(&mut self, params: &Value) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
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
        Ok(DrawOutput::text(
            format!(
                "{direction} gradient ({},{}) {}x{} {}->{}, {painted}px",
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                format_color_full(from),
                format_color_full(to)
            ),
            json!({"action": "gradient", "painted": painted}),
        ))
    }

    fn act_dither(&mut self, params: &Value) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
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
        Ok(DrawOutput::text(
            format!(
                "{pattern} dither ({},{}) {}x{} density={density} {}/{}, {painted}px",
                rect.x,
                rect.y,
                rect.w,
                rect.h,
                format_color_full(color_a),
                format_color_full(color_b)
            ),
            json!({"action": "dither", "painted": painted}),
        ))
    }

    fn act_noise(&mut self, params: &Value) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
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
        Ok(DrawOutput::text(
            format!(
                "noise ({},{}) {}x{} density={density} seed={seed}, {painted}px",
                rect.x, rect.y, rect.w, rect.h
            ),
            json!({"action": "noise", "painted": painted, "seed": seed}),
        ))
    }

    fn act_sprite(&mut self, params: &Value) -> Result<DrawOutput> {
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
        let (painted, skipped) = super::raster::stamp_sprite(canvas, x, y, &rows, &palette, scale);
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

    fn act_text(&mut self, params: &Value) -> Result<DrawOutput> {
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
        Ok(DrawOutput::text(
            format!(
                "text '{}' at ({x},{y}) scale={scale} -> {}, {painted}px{unknown_note}{scale_note}",
                text.replace('\n', "\\n"),
                format_color_full(color)
            ),
            json!({"action": "text", "painted": painted, "unknown": unknown, "scale": scale}),
        ))
    }

    // --- effects ------------------------------------------------------------

    fn act_outline(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_shadow(&mut self, params: &Value) -> Result<DrawOutput> {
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
        let softness = clamp(optional_number(params, "softness", 4.0)?, 1.0, 32.0);
        let target = Self::optional_color(canvas, params, "color2")?;
        let tolerance = clamp(optional_number(params, "tolerance", 0.0)?, 0.0, 255.0);
        let painted = drop_shadow(canvas, dx, dy, color, opacity, softness, target, tolerance);
        Ok(DrawOutput::text(
            format!(
                "drop shadow offset ({dx},{dy}) softness={softness} opacity={opacity} -> {}, {painted}px",
                format_color_full(color)
            ),
            json!({"action": "shadow", "painted": painted}),
        ))
    }

    fn act_blur(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_adjust(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_copy(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_flip(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_rotate(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_replace(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_symmetry(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_round_rect(&mut self, params: &Value) -> Result<DrawOutput> {
        let (x, y, w, h) = Self::xywh_or_fail(params, "round_rect")?;
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let radius = optional_number(params, "radius", ((w.min(h)) as f64 / 5.0).max(2.0))?;
        let filled = params["filled"].as_bool().unwrap_or(true);
        let thickness = thickness_or_fail(params)?;
        let painted = super::raster::draw_round_rect(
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

    fn act_arc(&mut self, params: &Value) -> Result<DrawOutput> {
        let cx = Self::number_or_fail(params, "x", "arc", None, None)? as f64;
        let cy = Self::number_or_fail(params, "y", "arc", None, None)? as f64;
        let radius = positive_number_or_fail(params, "radius", "arc")?;
        let start = optional_number(params, "start", 0.0)?;
        let end = optional_number(params, "end", 360.0)?;
        let canvas = self.begin_paint(params)?;
        let color = Self::color_or_fail(canvas, params, "color", None)?;
        let filled = params["filled"].as_bool().unwrap_or(false);
        let thickness = thickness_or_fail(params)?;
        let painted =
            super::raster::draw_arc(canvas, cx, cy, radius, start, end, color, filled, thickness);
        let mode = if filled { "pie" } else { "arc" };
        Ok(DrawOutput::text(
            format!(
                "{mode} at ({cx},{cy}) r={radius} {start}°..{end}° -> {}, {painted}px",
                format_color_full(color)
            ),
            json!({"action":"arc","painted":painted}),
        ))
    }

    fn act_spray(&mut self, params: &Value) -> Result<DrawOutput> {
        let cx = Self::number_or_fail(params, "x", "spray", None, None)? as f64;
        let cy = Self::number_or_fail(params, "y", "spray", None, None)? as f64;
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
        let painted = super::raster::spray(canvas, cx, cy, radius, color, density, seed, falloff);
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

    fn act_resize(&mut self, params: &Value) -> Result<DrawOutput> {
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
        let resized = super::raster::resize_canvas(canvas, width, height, smooth);
        self.canvas = Some(resized);
        self.transform_backdrop(|source| {
            super::raster::resize_canvas(source, width, height, smooth)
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

    fn act_crop(&mut self, params: &Value) -> Result<DrawOutput> {
        let (x, y, w, h) = Self::xywh_or_fail(params, "crop")?;
        let canvas = self.ensure_canvas()?;
        let bg = Self::optional_color(canvas, params, "color")?.unwrap_or(canvas.background);
        let cropped = super::raster::crop_canvas(canvas, Rect { x, y, w, h }, bg);
        let (nw, nh) = (cropped.width, cropped.height);
        self.canvas = Some(cropped);
        self.transform_backdrop(|source| {
            super::raster::crop_canvas(source, Rect { x, y, w, h }, bg)
        });
        Ok(DrawOutput::text(
            format!("cropped canvas to {}x{} from ({x},{y})", nw, nh),
            json!({"action":"crop","width":nw,"height":nh,"x":x,"y":y}),
        ))
    }

    fn act_import(&mut self, params: &Value) -> Result<DrawOutput> {
        let raw = string_or_fail(params, "path", "import")?;
        let joined = if Path::new(&raw).is_absolute() {
            PathBuf::from(&raw)
        } else {
            self.workdir.join(&raw)
        };
        super::super::confine_to_workdir(&joined, &self.workdir, "path")
            .with_context(|| "draw_picture import path must stay inside the working directory")?;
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
        let painted = super::raster::import_image(canvas, &decoded, x, y, dw, dh, opacity, smooth);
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

    fn act_pick(&mut self, params: &Value) -> Result<DrawOutput> {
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
        let color =
            super::raster::average_color(canvas, rect).ok_or_else(|| anyhow!("empty region"))?;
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

    fn act_vignette(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_settings(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_palette(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_palette_preset(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_palette_show(&self) -> Result<DrawOutput> {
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
        let presets = super::color::PALETTE_PRESETS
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

    fn act_palette_clear(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_inspect(&mut self, params: &Value) -> Result<DrawOutput> {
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

    fn act_status(&self) -> Result<DrawOutput> {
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
        let body = if legend.is_empty() {
            preview
        } else {
            format!("{preview}\n{legend}")
        };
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

    fn act_view(&mut self, params: &Value) -> Result<DrawOutput> {
        let rect = Self::rect_or_canvas(self.ensure_canvas()?, params)?;
        let canvas = self.ensure_canvas()?;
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
            "canvas {}x{} · region ({},{}) {}x{} · rendered {}x{} (scale {}{suffix}) — PNG attached",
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
            "action": "view", "width": canvas.width, "height": canvas.height,
            "region": rect_json(rect), "scale": rendered.scale, "grid": grid,
            "bytes": rendered.bytes.len(),
        });
        Ok(DrawOutput {
            text,
            details,
            image: Some(rendered.bytes),
        })
    }

    fn act_save(&mut self, params: &Value) -> Result<DrawOutput> {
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
        super::super::confine_to_workdir(&joined, &self.workdir, "path")
            .with_context(|| "draw_picture save path must stay inside the working directory")?;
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
        Ok(DrawOutput::text(
            format!(
                "saved {}x{} PNG (scale {scale}) to {} ({} bytes)",
                rendered.width,
                rendered.height,
                joined.display(),
                rendered.bytes.len()
            ),
            json!({"action": "save", "path": joined.to_string_lossy(), "bytes": rendered.bytes.len(), "scale": scale}),
        ))
    }

    fn act_clear(&mut self) -> Result<DrawOutput> {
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

    fn act_undo(&mut self) -> Result<DrawOutput> {
        let previous = self.undo.pop().ok_or_else(|| anyhow!("nothing to undo"))?;
        if let Some(canvas) = self.canvas.as_ref() {
            self.redo.push(canvas.clone_with_settings());
        }
        self.background = previous.background;
        self.canvas = Some(previous);
        Ok(DrawOutput::text(
            format!(
                "undid last edit — {} undo step(s) left, {} redo step(s) available",
                self.undo.len(),
                self.redo.len()
            ),
            json!({"action": "undo", "remaining": self.undo.len(), "redo": self.redo.len()}),
        ))
    }

    fn act_redo(&mut self) -> Result<DrawOutput> {
        let next = self.redo.pop().ok_or_else(|| anyhow!("nothing to redo"))?;
        if let Some(canvas) = self.canvas.as_ref() {
            self.undo.push(canvas.clone_with_settings());
        }
        self.trim_undo();
        self.background = next.background;
        self.canvas = Some(next);
        Ok(DrawOutput::text(
            format!("redid edit — {} redo step(s) left", self.redo.len()),
            json!({"action": "redo", "redo": self.redo.len()}),
        ))
    }

    // --- persistence --------------------------------------------------------

    fn persist(&self) -> Result<()> {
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
        super::super::atomic_write(&self.state_path, &bytes)
    }
}

/// One point from `points`, with an optional per-point color.
struct Point {
    x: f64,
    y: f64,
    color: Option<String>,
}

fn action_str(params: &Value) -> Result<&str> {
    params["action"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("'action' is required — one of: {}", ACTIONS.join(", ")))
}

fn rgba_from_value(value: &Value) -> Option<Rgba> {
    let array = value.as_array()?;
    if array.len() != 4 {
        return None;
    }
    let channels: Option<Vec<u8>> = array
        .iter()
        .map(|v| v.as_u64().and_then(|n| u8::try_from(n).ok()))
        .collect();
    channels.map(|c| [c[0], c[1], c[2], c[3]])
}

fn rect_json(rect: Rect) -> Value {
    json!({"x": rect.x, "y": rect.y, "w": rect.w, "h": rect.h})
}

fn axis_pair(value: &str) -> (&'static str, &'static str) {
    match value {
        "v" => ("n", "v"),
        "both" => ("h", "v"),
        _ => ("h", "n"),
    }
}

/// Accept a JSON number or a numeric string (`"2"`).
///
/// Models emit both forms when a parameter is serialized by hand, and rejecting
/// `"2"` for `scale` is a failure with no upside.
fn coerce_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|v| v.is_finite()),
        Value::String(text) => text.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

fn optional_number(params: &Value, key: &str, fallback: f64) -> Result<f64> {
    match params.get(key) {
        None => Ok(fallback),
        Some(value) => {
            coerce_number(value).ok_or_else(|| anyhow!("'{key}' must be a number (got {value})"))
        }
    }
}

fn opt_num(params: &Value, key: &str) -> Option<f64> {
    params
        .get(key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
}

fn thickness_or_fail(params: &Value) -> Result<f64> {
    let thickness = optional_number(params, "thickness", 1.0)?;
    if !(0.5..=64.0).contains(&thickness) {
        anyhow::bail!("thickness must be a number between 0.5 and 64 (got {thickness})");
    }
    Ok(thickness)
}

fn positive_number_or_fail(params: &Value, key: &str, action: &str) -> Result<f64> {
    // Say *missing* separately from *out of range*: "needs radius between 0.01
    // and 4096 (got 0)" reads like a clamp bug, not an absent argument.
    if params.get(key).is_none() {
        anyhow::bail!("action '{action}' needs '{key}' (a number 0.01-4096)");
    }
    let value = optional_number(params, key, 0.0)?;
    if !(0.01..=4096.0).contains(&value) {
        anyhow::bail!("action '{action}' needs '{key}' between 0.01 and 4096 (got {value})");
    }
    Ok(value)
}

fn scale_or_fail(params: &Value) -> Result<i32> {
    let scale = optional_number(params, "scale", 1.0)?.round() as i32;
    if !(1..=16).contains(&scale) {
        anyhow::bail!("scale must be an integer between 1 and 16 (got {scale})");
    }
    Ok(scale)
}

fn string_or_fail(params: &Value, key: &str, action: &str) -> Result<String> {
    let value = params[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("action '{action}' needs '{key}'"))?;
    Ok(value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store over a *unique* temp dir. Keying it by pid alone (as this did)
    /// made every test share one state file, so parallel tests raced: one
    /// test's `remove_file`/save could clobber another's canvas mid-assertion.
    /// A per-test counter keeps each store's state isolated.
    fn store() -> DrawingStore {
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "ravyra-draw-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("state.json");
        let _ = std::fs::remove_file(&path);
        DrawingStore::new(path, dir)
    }

    #[test]
    fn advanced_artist_actions_paint_and_transform() {
        let mut store = store();
        store
            .run(&json!({"action":"new","width":32,"height":32}))
            .unwrap();
        let ops = json!([
            {"action":"round_rect","x":2,"y":2,"w":28,"h":28,"radius":6,"filled":true,"color":"#224466"},
            {"action":"arc","x":16,"y":16,"radius":10,"start":0,"end":270,"color":"gold","thickness":2},
            {"action":"spray","x":8,"y":8,"radius":5,"density":0.8,"seed":7,"color":"white"},
            {"action":"vignette","opacity":0.4},
            {"action":"resize","width":48,"height":48},
            {"action":"crop","x":4,"y":4,"w":32,"h":32},
        ]);
        let result = store.run(&json!({"action":"batch","ops":ops})).unwrap();
        assert_eq!(result.details["ops"], 6);
        let canvas = store.canvas.as_ref().unwrap();
        assert_eq!((canvas.width, canvas.height), (32, 32));
    }

    #[test]
    fn rect_paints_the_region_it_names() {
        // Regression: fill_rect used `left` as the start bound of BOTH loops, so
        // the row loop walked x and the column loop walked x again. Any rect with
        // x != y painted the wrong region, and x > y painted nothing at all.
        let mut store = store();
        store
            .run(&json!({"action":"new","width":64,"height":64,"background":"#000000"}))
            .unwrap();

        // x > y (the case that used to return 0px) and x < y (used to be skewed).
        for (x, y, w, h) in [(40, 8, 16, 12), (8, 40, 12, 16), (20, 20, 10, 10)] {
            store
                .run(&json!({
                    "action":"rect","x":x,"y":y,"w":w,"h":h,"filled":true,"color":"#ff0000"
                }))
                .unwrap();
            let canvas = store.canvas.as_ref().unwrap();
            for py in y..y + h {
                for px in x..x + w {
                    let index = (py as usize * canvas.width + px as usize) * 4;
                    assert_eq!(
                        &canvas.data[index..index + 3],
                        &[255, 0, 0],
                        "pixel ({px},{py}) of rect ({x},{y}) {w}x{h} was not painted"
                    );
                }
            }
        }
    }

    #[test]
    fn rect_clips_to_the_canvas_instead_of_wrapping() {
        let mut store = store();
        store
            .run(&json!({"action":"new","width":32,"height":32,"background":"#000000"}))
            .unwrap();
        let result = store
            .run(&json!({
                "action":"rect","x":28,"y":28,"w":20,"h":20,"filled":true,"color":"#00ff00"
            }))
            .unwrap();
        // Only the 4x4 overlap with the canvas may report as painted.
        assert_eq!(result.details["painted"], 16);
    }

    #[test]
    fn shadow_casts_from_the_artwork_on_any_background() {
        // Regression: the silhouette was derived from the background colour, so
        // art sitting on a contrasting surface produced no shadow at all and
        // reported 0px with no warning.
        let mut store = store();
        store
            .run(&json!({"action":"new","width":64,"height":64,"background":"#ff00ff"}))
            .unwrap();
        store
            .run(&json!({
                "action":"rect","x":10,"y":10,"w":20,"h":20,"filled":true,"color":"#0000ff"
            }))
            .unwrap();
        let result = store
            .run(&json!({
                "action":"shadow","x":6,"y":6,"color":"#000000","opacity":0.5,"softness":2
            }))
            .unwrap();
        let painted = result.details["painted"].as_i64().unwrap();
        assert!(
            painted > 0,
            "shadow painted {painted}px — a blue rect on magenta should cast one"
        );
    }

    #[test]
    fn pick_samples_the_points_it_is_given() {
        // Regression: `points` was documented but silently ignored, so every
        // call returned a whole-canvas average.
        let mut store = store();
        store
            .run(&json!({"action":"new","width":16,"height":16,"background":"#000000"}))
            .unwrap();
        store
            .run(&json!({"action":"rect","x":0,"y":0,"w":8,"h":8,"filled":true,"color":"#ff0000"}))
            .unwrap();
        let result = store
            .run(&json!({"action":"pick","points":[[2,2],[12,12]]}))
            .unwrap();
        let samples = result.details["samples"].as_array().unwrap();
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[0]["color"], "#ff0000");
        assert_eq!(samples[1]["color"], "#000000");
    }

    #[test]
    fn pick_reports_exact_and_average_colors() {
        let mut store = store();
        store
            .run(&json!({"action":"new","width":16,"height":16,"background":"#101018"}))
            .unwrap();
        store
            .run(&json!({"action":"rect","x":0,"y":0,"w":8,"h":16,"filled":true,"color":"white"}))
            .unwrap();
        let exact = store.run(&json!({"action":"pick","x":2,"y":2})).unwrap();
        assert_eq!(exact.details["color"], "#ffffff");
        let avg = store
            .run(&json!({"action":"pick","x":0,"y":0,"w":16,"h":16}))
            .unwrap();
        let color = avg.details["color"].as_str().unwrap();
        assert!(color.starts_with('#'));
    }

    #[test]
    fn needs_new_before_painting() {
        let mut store = store();
        let error = store.run(&json!({"tool": "draw_picture", "action": "rect", "x": 1, "y": 1, "w": 2, "h": 2, "color": "red"}));
        let message = error.unwrap_err().to_string();
        assert!(message.contains("action 'new'"), "{message}");
    }

    #[test]
    fn batch_builds_a_picture_in_one_undo_step() {
        let mut store = store();
        // Create the canvas first: undo snapshots the *pre-batch* canvas, so
        // a batch that also creates the canvas has nothing to roll back to.
        store
            .run(&json!({"action": "new", "width": 32, "height": 32}))
            .unwrap();
        let result = store.run(&json!({
            "action": "batch",
            "ops": [
                {"action": "rect", "x": 0, "y": 0, "w": 32, "h": 32, "filled": true, "color": "#101018"},
                {"action": "circle", "x": 16, "y": 16, "radius": 8, "filled": true, "color": "red"},
                {"action": "outline", "color": "white"}
            ]
        })).unwrap();
        assert_eq!(result.details["ops"], 3);
        assert_eq!(result.details["undoDepth"], 1);
        assert_eq!(store.canvas.as_ref().unwrap().width, 32);
        assert_eq!(store.undo.len(), 1);
        assert!(store.canvas.as_ref().unwrap().get_pixel(16, 16).is_some());

        let undone = store.run(&json!({"action": "undo"})).unwrap();
        assert!(undone.text.contains("undid last edit"));
        assert!(store.undo.is_empty());
    }

    /// The gradient schema once documented `from`/`to` while the code only read
    /// `color`/`color2`. Both spellings must work, or a model that follows the
    /// docs loses a turn to a rollback.
    #[test]
    fn gradient_accepts_both_color_spellings() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 32, "height": 32}))
            .unwrap();
        for colors in [
            json!({"color": "#ff0000", "color2": "#0000ff"}),
            json!({"from": "#ff0000", "to": "#0000ff"}),
            json!({"from": "#ff0000", "color2": "#0000ff"}),
        ] {
            let mut call = json!({"action": "gradient", "x": 0, "y": 0, "w": 32, "h": 32});
            call.as_object_mut()
                .unwrap()
                .extend(colors.as_object().unwrap().clone());
            let out = store.run(&call).unwrap_or_else(|e| panic!("{colors}: {e}"));
            assert!(out.text.contains("gradient"), "{}", out.text);
        }
        // A gradient with no colors still says which keys it wanted.
        let error = store
            .run(&json!({"action": "gradient", "x": 0, "y": 0, "w": 8, "h": 8}))
            .unwrap_err()
            .to_string();
        assert!(error.contains("'color'"), "{error}");
        assert!(error.contains("alias 'from'"), "{error}");
    }

    /// `circle` shares the radius surface with `ellipse`: `rx`/`ry` must not be
    /// rejected, and unequal radii must give an oval.
    #[test]
    fn circle_accepts_rx_and_ry() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 64, "height": 64}))
            .unwrap();
        let oval = store
            .run(&json!({
                "action": "circle", "x": 32, "y": 32, "rx": 20, "ry": 10,
                "filled": true, "color": "red"
            }))
            .unwrap();
        assert!(oval.text.contains("rx=20"), "{}", oval.text);
        // `radius` alone still works and stays circular.
        let round = store
            .run(&json!({
                "action": "circle", "x": 32, "y": 32, "radius": 8, "filled": true, "color": "red"
            }))
            .unwrap();
        assert!(round.text.contains("r=8"), "{}", round.text);
        // No radius at all is still an error, not a silent 1px dot.
        let error = store
            .run(&json!({
                "action": "circle", "x": 32, "y": 32, "filled": true, "color": "red"
            }))
            .unwrap_err()
            .to_string();
        assert!(error.contains("needs 'radius'"), "{error}");
    }

    /// `erase` is the only way to remove something: it must restore the
    /// background even when blend/opacity were left in a non-default state.
    #[test]
    fn erase_restores_the_background() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 32, "height": 32, "background": "#101020"}))
            .unwrap();
        store
            .run(&json!({
                "action": "rect", "x": 4, "y": 4, "w": 8, "h": 8, "filled": true, "color": "red"
            }))
            .unwrap();
        // A leftover low-opacity multiply blend must not ghost through.
        store
            .run(&json!({"action": "rect", "x": 0, "y": 0, "w": 32, "h": 32, "filled": true, "color": "red", "blend": "multiply", "opacity": 0.1}))
            .unwrap();
        let out = store
            .run(&json!({"action": "erase", "x": 4, "y": 4, "w": 8, "h": 8}))
            .unwrap();
        assert!(out.text.contains("erased"), "{}", out.text);
        let background = [0x10u8, 0x10, 0x20, 0xff];
        assert_eq!(
            store.canvas.as_ref().unwrap().get_pixel(8, 8),
            Some(background)
        );
        // Erasing is undoable like any other mutation.
        store.run(&json!({"action": "undo"})).unwrap();
        assert_ne!(
            store.canvas.as_ref().unwrap().get_pixel(8, 8),
            Some(background)
        );
    }

    /// The bug this replaces: `erase` filled with one flat `background`, so over
    /// a gradient backdrop it stamped a dead rectangle while the receipt claimed
    /// it had restored the background.
    #[test]
    fn erase_restores_a_gradient_backdrop() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 32, "height": 32, "background": "#101020"}))
            .unwrap();
        store
            .run(&json!({
                "action": "gradient", "direction": "vertical",
                "from": "#2b2050", "to": "#09060f"
            }))
            .unwrap();
        let backdrop_pixel = store.canvas.as_ref().unwrap().get_pixel(8, 8).unwrap();
        store
            .run(&json!({"action": "rect", "x": 4, "y": 4, "w": 8, "h": 8, "color": "red"}))
            .unwrap();
        let out = store
            .run(&json!({"action": "erase", "x": 4, "y": 4, "w": 8, "h": 8}))
            .unwrap();
        assert!(out.text.contains("backdrop"), "{}", out.text);
        assert_eq!(
            store.canvas.as_ref().unwrap().get_pixel(8, 8),
            Some(backdrop_pixel),
            "erase must put the gradient back, not a flat stand-in for it"
        );
    }

    /// A translucent wash is a layer *on top of* the artwork, not a new
    /// backdrop: refreshing on it would bake the wash in and make `erase`
    /// restore the very thing it is meant to remove.
    #[test]
    fn a_translucent_wash_does_not_become_the_backdrop() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 32, "height": 32, "background": "#101020"}))
            .unwrap();
        store
            .run(&json!({
                "action": "rect", "x": 0, "y": 0, "w": 32, "h": 32, "filled": true,
                "color": "red", "blend": "multiply", "opacity": 0.1
            }))
            .unwrap();
        store
            .run(&json!({"action": "rect", "x": 4, "y": 4, "w": 8, "h": 8, "color": "red"}))
            .unwrap();
        store
            .run(&json!({"action": "erase", "x": 4, "y": 4, "w": 8, "h": 8}))
            .unwrap();
        assert_eq!(
            store.canvas.as_ref().unwrap().get_pixel(8, 8),
            Some([0x10u8, 0x10, 0x20, 0xff]),
            "the backdrop is still the fresh-canvas fill, wash or no wash"
        );
    }

    /// Undo has to reach back several passes, not one and a half.
    #[test]
    fn undo_reaches_back_across_many_steps() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 32, "height": 32}))
            .unwrap();
        for index in 0..20 {
            store
                .run(&json!({
                    "action": "rect", "x": index, "y": 0, "w": 2, "h": 2,
                    "filled": true, "color": "red"
                }))
                .unwrap();
        }
        assert!(
            store.undo.len() >= 20,
            "20 steps must be undoable, got {}",
            store.undo.len()
        );
        for _ in 0..20 {
            store.run(&json!({"action": "undo"})).unwrap();
        }
        assert!(store.undo.is_empty());
        assert_eq!(store.canvas.as_ref().unwrap().content_bounds(), None);
    }

    #[test]
    fn batch_rolls_back_on_a_failed_op() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 32, "height": 32}))
            .unwrap();
        let before = store.canvas.as_ref().unwrap().data.clone();
        let error = store.run(&json!({
            "action": "batch",
            "ops": [
                {"action": "rect", "x": 1, "y": 1, "w": 4, "h": 4, "filled": true, "color": "red"},
                {"action": "circle", "x": 2, "y": 2}
            ]
        })).unwrap_err().to_string();
        assert!(error.contains("rolled back at op 2"), "{error}");
        assert_eq!(store.canvas.as_ref().unwrap().data, before);
    }

    #[test]
    fn state_persists_and_reloads() {
        let mut store = store();
        let path = store.state_path.clone();
        let workdir = store.workdir.clone();
        store.run(&json!({
            "action": "batch",
            "ops": [
                {"action": "new", "width": 32, "height": 32, "background": "#101018"},
                {"action": "palette_preset", "preset": "db16"},
                {"action": "rect", "x": 2, "y": 2, "w": 8, "h": 8, "filled": true, "color": "c6"},
                {"action": "symmetry", "mode": "xy"}
            ]
        })).unwrap();
        let restored = DrawingStore::load(path, workdir).unwrap();
        let canvas = restored.canvas.as_ref().unwrap();
        assert_eq!((canvas.width, canvas.height), (32, 32));
        assert_eq!(canvas.symmetry, Symmetry::Xy);
        assert!(canvas.palette.contains_key("c6"));
        assert_eq!(canvas.get_pixel(2, 2), Some([208, 70, 72, 255]));
    }

    /// The backdrop has to ride along in the state file: without it a reloaded
    /// canvas silently loses the fix and `erase` falls back to a flat fill.
    #[test]
    fn a_gradient_backdrop_survives_a_reload() {
        let mut store = store();
        let path = store.state_path.clone();
        let workdir = store.workdir.clone();
        store
            .run(&json!({"action": "new", "width": 32, "height": 32, "background": "#101020"}))
            .unwrap();
        store
            .run(&json!({
                "action": "gradient", "direction": "vertical",
                "from": "#2b2050", "to": "#09060f"
            }))
            .unwrap();
        let backdrop_pixel = store.canvas.as_ref().unwrap().get_pixel(8, 8).unwrap();

        let mut restored = DrawingStore::load(path, workdir).expect("state should reload");
        let buffer = restored
            .backdrop
            .as_ref()
            .expect("the gradient backdrop should have persisted");
        let index = (8 * 32 + 8) * 4;
        assert_eq!(
            &buffer[index..index + 4],
            &backdrop_pixel,
            "the reloaded backdrop must hold the gradient, not the flat background"
        );

        // And it is still usable: a shape painted on top erases back to it.
        restored
            .run(&json!({"action": "rect", "x": 4, "y": 4, "w": 8, "h": 8, "color": "red"}))
            .unwrap();
        let out = restored
            .run(&json!({"action": "erase", "x": 4, "y": 4, "w": 8, "h": 8}))
            .unwrap();
        assert!(out.text.contains("backdrop"), "{}", out.text);
        assert_eq!(
            restored.canvas.as_ref().unwrap().get_pixel(8, 8),
            Some(backdrop_pixel)
        );
    }

    #[test]
    fn view_returns_a_png_without_keeping_base64_in_state() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 16, "height": 16}))
            .unwrap();
        let output = store.run(&json!({"action": "view"})).unwrap();
        let png = output.image.expect("view attaches a PNG");
        assert_eq!(&png[..4], b"\x89PNG");
        assert!(output.details["bytes"].as_u64().unwrap() > 0);
        let raw = std::fs::read_to_string(&store.state_path).unwrap();
        assert!(!raw.contains("base64"));
    }

    /// Malformed parameters fail closed with the violated rule named, so the
    /// model's recovery is one step (paper P3).
    #[test]
    fn malformed_params_fail_with_the_violated_rule() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 32, "height": 32}))
            .unwrap();

        // Unknown action lists every valid one.
        let error = store
            .run(&json!({"action": "squircle"}))
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown action 'squircle'"), "{error}");
        assert!(error.contains("undo, redo, batch"), "{error}");

        // Non-enum string params name the allowed set (colors first: the
        // color check runs before the direction check).
        let error = store
            .run(&json!({
                "action": "gradient", "direction": "sideways",
                "color": "#ff0000", "color2": "#0000ff"
            }))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("horizontal|vertical|diagonal|radial"),
            "{error}"
        );

        // Missing numeric params say which key is missing.
        let error = store
            .run(&json!({"action": "circle", "x": 4, "y": 4}))
            .unwrap_err()
            .to_string();
        assert!(error.contains("radius"), "{error}");

        // A nested batch is refused before anything mutates.
        let error = store
            .run(&json!({
                "action": "batch",
                "ops": [{"action": "batch", "ops": []}]
            }))
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot run inside a batch"), "{error}");
    }

    /// Save stays inside the working directory like every other file path in
    /// the tool layer, and writes a real PNG on success.
    #[test]
    fn save_confines_to_the_workdir_and_writes_a_png() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 16, "height": 16}))
            .unwrap();

        let error = store
            .run(&json!({"action": "save", "path": "../evil.png"}))
            .unwrap_err()
            .to_string();
        assert!(error.contains("inside the working directory"), "{error}");

        let saved = store
            .run(&json!({"action": "save", "path": "out/art.png"}))
            .unwrap();
        assert!(saved.text.contains("saved 16x16 PNG"), "{}", saved.text);
        let png = std::fs::read(store.workdir.join("out/art.png")).unwrap();
        assert_eq!(&png[..4], b"\x89PNG");
    }

    // The following five tests each reproduce a real failed call: every one of
    // them used to error out on an argument that should have been optional.

    #[test]
    fn rect_fills_without_an_explicit_filled_flag() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 16, "height": 16}))
            .unwrap();
        let out = store
            .run(&json!({
                "action": "rect", "x": 2, "y": 2, "w": 4, "h": 4, "color": "red"
            }))
            .unwrap();
        assert!(out.text.starts_with("filled rect"), "{}", out.text);
        // A filled 4x4 is 16px; the old outline default painted a thin frame.
        assert_eq!(out.details["painted"], 16);
    }

    #[test]
    fn dither_accepts_a_single_color() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 16, "height": 16}))
            .unwrap();
        let out = store
            .run(&json!({
                "action": "dither", "pattern": "checker", "color": "red", "density": 0.5
            }))
            .unwrap();
        assert_eq!(out.details["painted"], 256);
    }

    #[test]
    fn spray_defaults_its_brush_radius() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 32, "height": 32}))
            .unwrap();
        let out = store
            .run(&json!({
                "action": "spray", "x": 16, "y": 16, "color": "red", "seed": 3
            }))
            .unwrap();
        assert!(out.details["painted"].as_i64().unwrap() > 0, "{}", out.text);
        assert_eq!(out.details["radius"].as_f64(), Some(8.0));
    }

    #[test]
    fn numeric_strings_are_accepted_for_numbers() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 16, "height": 16}))
            .unwrap();
        let out = store
            .run(&json!({
                "action": "text", "x": 1, "y": 1, "text": "HI",
                "color": "white", "scale": "2"
            }))
            .unwrap();
        assert!(out.details["painted"].as_i64().unwrap() > 0, "{}", out.text);
    }

    #[test]
    fn a_missing_radius_says_it_is_missing_not_out_of_range() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 16, "height": 16}))
            .unwrap();
        let error = store
            .run(&json!({"action": "arc", "x": 8, "y": 8, "color": "red"}))
            .unwrap_err()
            .to_string();
        assert!(error.contains("needs 'radius'"), "{error}");
    }

    /// A region grade used to stop dead at the rectangle edge, so a local
    /// brightness change read as a pasted-on box. The default feather ramps it
    /// in from the border instead.
    #[test]
    fn a_region_grade_fades_in_instead_of_showing_a_seam() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 40, "height": 40, "background": "#808080"}))
            .unwrap();
        store
            .run(
                &json!({"action": "adjust", "x": 10, "y": 10, "w": 20, "h": 20, "brightness": -50}),
            )
            .unwrap();
        let canvas = store.canvas.as_ref().unwrap();
        // Inside the region: darkened.
        assert!(canvas.get_pixel(20, 20).unwrap()[0] < 100);
        // Just outside the border: untouched, so the ramp is what bridges them.
        assert!(canvas.get_pixel(9, 20).unwrap()[0] > 120);
        // The first pixel *inside* the region is the feather's weakest point,
        // not a full jump to the graded value.
        let edge = canvas.get_pixel(10, 20).unwrap()[0] as f64;
        assert!(edge > 120.0, "no feather at the border: {edge}");
        // The ramp must be gradual, not a step: walking inward from the border
        // the value falls monotonically and no single pixel jumps most of the
        // way from the untouched to the graded level.
        let ramp: Vec<f64> = (10..=15)
            .map(|x| canvas.get_pixel(x, 20).unwrap()[0] as f64)
            .collect();
        for pair in ramp.windows(2) {
            assert!(pair[1] <= pair[0], "ramp is not monotonic: {ramp:?}");
        }
        let biggest_step = ramp
            .windows(2)
            .map(|p| (p[0] - p[1]).abs())
            .fold(0.0, f64::max);
        assert!(
            biggest_step < 60.0,
            "the feather is a step, not a ramp: biggest step {biggest_step}"
        );
    }

    /// `vignette softness` is a pixel radius. Clamping it to 0..1 silently
    /// turned `softness: 40` into a hard-edged vignette.
    #[test]
    fn vignette_softness_is_a_pixel_radius_and_survives_large_values() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 32, "height": 32, "background": "#ffffff"}))
            .unwrap();
        // `opacity` is pinned: this test is about the softness ramp, not about
        // whatever the default strength happens to be.
        let out = store
            .run(&json!({
                "action": "vignette", "color": "black", "softness": 40, "opacity": 0.55
            }))
            .unwrap();
        assert_eq!(
            out.details["softness"].as_f64().unwrap(),
            40.0,
            "{}",
            out.text
        );
        let canvas = store.canvas.as_ref().unwrap();
        // The center stays clear and the corner darkens, with a gradient between
        // rather than a uniform tint.
        assert!(canvas.get_pixel(16, 16).unwrap()[0] > 200);
        assert!(canvas.get_pixel(1, 1).unwrap()[0] < 160);
    }

    /// The vignette ramp saturated at the edge MIDPOINTS, so everything outside
    /// the inscribed circle came out uniformly black and erased the background
    /// gradient underneath. Corners must now be the darkest point, with the edge
    /// midpoints noticeably lighter.
    #[test]
    fn vignette_darkens_corners_more_than_edge_midpoints() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 64, "height": 64, "background": "#ffffff"}))
            .unwrap();
        let out = store
            .run(&json!({"action": "vignette", "color": "black"}))
            .unwrap();
        assert_eq!(
            out.details["strength"].as_f64().unwrap(),
            0.35,
            "default strength is no longer hot enough to crush the picture: {}",
            out.text
        );
        let canvas = store.canvas.as_ref().unwrap();
        let corner = canvas.get_pixel(1, 1).unwrap()[0] as f64;
        let edge_midpoint = canvas.get_pixel(32, 1).unwrap()[0] as f64;
        let center = canvas.get_pixel(32, 32).unwrap()[0] as f64;
        assert!(center > 250.0, "the center must stay clear, got {center}");
        assert!(
            corner < edge_midpoint - 40.0,
            "corner {corner} should be far darker than edge midpoint {edge_midpoint}"
        );
    }

    /// `spray` gave every dot equal probability, so a glow came out as a static
    /// cloud with a hard visible rim. `falloff` thins the dots toward the edge.
    #[test]
    fn spray_falloff_thins_the_rim() {
        let ring_pixels = |falloff: f64| -> i32 {
            let mut store = store();
            store
                .run(&json!({
                    "action": "new", "width": 64, "height": 64, "background": "#000000"
                }))
                .unwrap();
            store
                .run(&json!({
                    "action": "spray", "x": 32, "y": 32, "radius": 24,
                    "density": 0.5, "falloff": falloff, "seed": 11, "color": "red"
                }))
                .unwrap();
            let canvas = store.canvas.as_ref().unwrap();
            let mut ring = 0;
            for y in 0..64 {
                for x in 0..64 {
                    let dx = x as f64 - 32.0;
                    let dy = y as f64 - 32.0;
                    let d = (dx * dx + dy * dy).sqrt();
                    if (22.0..=24.0).contains(&d) && canvas.get_pixel(x, y).unwrap()[0] > 0 {
                        ring += 1;
                    }
                }
            }
            ring
        };
        let soft = ring_pixels(1.0);
        let flat = ring_pixels(0.0);
        assert!(flat > 0, "the flat brush painted nothing at all");
        assert!(
            soft * 2 < flat,
            "falloff=1 should thin the outer rim hard: soft {soft} vs flat {flat}"
        );
    }

    /// The built-in font is 3x5, so scale=1 is a 5px label — unreadable specks
    /// on a scene-sized canvas. The receipt has to name the fix rather than let
    /// the model discover it by squinting at the PNG.
    #[test]
    fn text_warns_about_scale_only_when_the_glyphs_will_be_too_small() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 320, "height": 320}))
            .unwrap();
        let tiny = store
            .run(&json!({
                "action": "text", "x": 10, "y": 10, "text": "RAVYRA", "color": "white"
            }))
            .unwrap();
        assert!(tiny.text.contains("WARNING"), "{}", tiny.text);
        assert!(tiny.text.contains("scale 2-4"), "{}", tiny.text);

        let legible = store
            .run(&json!({
                "action": "text", "x": 10, "y": 40, "text": "RAVYRA",
                "color": "white", "scale": 3
            }))
            .unwrap();
        assert!(!legible.text.contains("WARNING"), "{}", legible.text);

        // On an icon-sized canvas scale=1 is the right call, so stay quiet.
        store
            .run(&json!({"action": "new", "width": 32, "height": 32}))
            .unwrap();
        let icon = store
            .run(&json!({
                "action": "text", "x": 2, "y": 2, "text": "HI", "color": "white"
            }))
            .unwrap();
        assert!(!icon.text.contains("WARNING"), "{}", icon.text);
    }

    /// An outline that finds no edge is a silent no-op unless the receipt says
    /// so — the usual cause is a subject filling the whole region.
    #[test]
    fn an_outline_that_paints_nothing_says_so() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 16, "height": 16, "background": "#101018"}))
            .unwrap();
        store
            .run(&json!({
                "action": "gradient", "color": "#2b2f4a", "color2": "#0d0f1a",
                "direction": "vertical"
            }))
            .unwrap();
        let out = store
            .run(&json!({"action": "outline", "color": "black"}))
            .unwrap();
        assert_eq!(out.details["painted"].as_i64().unwrap(), 0);
        assert!(
            out.details["warning"].as_bool().unwrap(),
            "a 0px outline must flag itself: {}",
            out.text
        );
        assert!(out.text.contains("WARNING"), "{}", out.text);
    }

    /// `spray` takes a brush center, so a region-sized call silently dropped
    /// w/h. The receipt now names what it ignored.
    #[test]
    fn spray_reports_the_region_keys_it_ignored() {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 32, "height": 32}))
            .unwrap();
        let out = store
            .run(&json!({
                "action": "spray", "x": 16, "y": 16, "w": 60, "h": 60,
                "color": "cyan", "radius": 3, "seed": 1
            }))
            .unwrap();
        assert!(out.text.contains("ignored w/h"), "{}", out.text);
        assert!(out.text.contains("CENTER"), "{}", out.text);
    }
    #[test]
    fn original_probing_session_geometry() {
        // The exact rects from the original probing session, which reported
        // 8000 / 0 / 6000 / 18000 px for identical 100x80 rects.
        let mut store = store();
        store
            .run(&json!({"action":"new","width":512,"height":512,"background":"#101018"}))
            .unwrap();
        for (i, (x, y)) in [(20, 20), (140, 20), (140, 120), (20, 120)]
            .iter()
            .enumerate()
        {
            let r = store.run(&json!({"action":"rect","x":x,"y":y,"w":100,"h":80,"filled":true,"color":"#00ff00"})).unwrap();
            assert_eq!(
                r.details["painted"], 8000,
                "rect {i} at ({x},{y}) painted {} px",
                r.details["painted"]
            );
        }
        let canvas = store.canvas.as_ref().unwrap();
        let green = canvas
            .data
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[1] > 200 && p[0] < 50)
            .count();
        assert_eq!(green, 32000, "expected 4 rects x 8000px, got {green}");
    }
}
