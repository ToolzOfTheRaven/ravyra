//! Action dispatcher and persistent state for `draw`.
//!
//! One [`DrawingStore`] is owned by `ToolContext` and loaded from
//! `~/.ravyra/draw-state.json` on first use (falling back once to the legacy
//! `draw-picture-state.json`), so the painting survives sessions exactly like
//! the original pi extension. Every mutating action is one undo step; `batch`
//! collapses many actions into a single step so the model can build a detailed
//! picture in a few tool calls.

use std::path::PathBuf;

use anyhow::{Result, anyhow};
use base64::Engine;
use serde_json::{Value, json};

use super::color::{BlendMode, Rect, Rgba, Symmetry, clamp, parse_color};
use super::raster::{Canvas, DEFAULT_BACKGROUND, decode_rle};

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
pub(super) const PREVIEW_COLS: usize = 72;
const MAX_BATCH_OPS: usize = 500;

/// Every action the dispatcher accepts, in catalogue order.
///
/// `pub(crate)` because `help.rs` keeps a per-action reference catalogue that
/// a test checks stays in sync with this list.
pub(crate) const ACTIONS: &[&str] = &[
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
    "help",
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
    "help",
];

/// Actions whose paint settings are meant to *persist* rather than be scoped.
///
/// `settings` exists to change them, `new` builds a canvas that starts clean,
/// and `undo`/`redo` restore a canvas that carries its own settings — restoring
/// a snapshot over any of those would clobber state the action just installed.
const PAINT_SETTINGS_PERSIST: &[&str] = &["settings", "new", "undo", "redo"];

/// Paint ops whose `0px` receipt means the draw missed the canvas entirely.
///
/// `erase` and the modify-in-place effects explain their own empty results, and
/// `blur`/`adjust` report `affected` rather than `painted`, so none of those
/// belong here.
const ZERO_PAINT_WARN_ACTIONS: &[&str] = &[
    "pixels",
    "rect",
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
    "round_rect",
    "arc",
    "spray",
    "copy",
    "replace",
    "import",
];

/// Actions whose `x`/`y`/`w`/`h` name a paint region, and so are the only ones
/// that can re-record the backdrop from a declared coverage.
///
/// Deliberately narrow. `circle` positions itself with `cx`/`cy`/`radius`,
/// `polygon` with `points`, `line` with `x2`/`y2` — reading `x`/`y`/`w`/`h` for
/// those falls through to whole-canvas defaults, passes the coverage gate, and
/// promotes whatever the op drew into the backdrop. Modify-in-place actions
/// (`blur`, `adjust`, `flip`, `outline`, `replace`) are excluded on purpose too:
/// they edit existing pixels rather than replacing them, so the backdrop stays
/// the pre-edit reference `erase` restores to.
const BACKDROP_REGION_ACTIONS: &[&str] =
    &["rect", "round_rect", "erase", "gradient", "dither", "noise"];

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
        self.run_for_model(params, true)
    }

    /// Run one action with the caller's vision capability, so `view` can return
    /// an ASCII preview to a model that cannot receive images.
    pub fn run_for_model(
        &mut self,
        params: &Value,
        model_supports_images: bool,
    ) -> Result<DrawOutput> {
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

        match self.dispatch(params, model_supports_images) {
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

    /// Run one action with its per-op paint settings scoped to that action.
    ///
    /// `blend`, `opacity` and `antialias` passed on an op used to be written
    /// straight onto the canvas and never restored, so the *next* op silently
    /// inherited them: a rect drawn at 50% left the canvas at 50%, and the
    /// following full-opacity rect came out washed out while its receipt still
    /// reported the colour that had been requested. Nothing errored, so the only
    /// way to catch it was `pick`. Snapshot and restore around every action so
    /// an op's paint settings die with that op.
    fn dispatch(&mut self, params: &Value, model_supports_images: bool) -> Result<DrawOutput> {
        let action = action_str(params)?;
        let saved = if PAINT_SETTINGS_PERSIST.contains(&action) {
            None
        } else {
            Some(self.paint_settings())
        };
        let mut result = self.dispatch_action(params, model_supports_images)?;
        if let (Some((blend, opacity, antialias)), Some(canvas)) = (saved, self.canvas.as_mut()) {
            canvas.blend = blend;
            canvas.opacity = opacity;
            canvas.antialias = antialias;
        }
        self.warn_on_empty_paint(action, &mut result);
        Ok(result)
    }

    /// Current paint settings, or the defaults a fresh canvas would start with.
    fn paint_settings(&self) -> (BlendMode, f64, bool) {
        self.canvas
            .as_ref()
            .map(|c| (c.blend, c.opacity, c.antialias))
            .unwrap_or((BlendMode::Normal, 1.0, true))
    }

    /// Append a WARNING when a paint op reported zero pixels.
    ///
    /// A shape drawn entirely off-canvas returned `0px` with an ordinary success
    /// receipt, which reads as "drawn, but invisible" rather than "not drawn".
    /// Ops that already explain their own empty result are left alone.
    fn warn_on_empty_paint(&self, action: &str, result: &mut DrawOutput) {
        if !ZERO_PAINT_WARN_ACTIONS.contains(&action)
            || result.details["painted"].as_i64() != Some(0)
            || result.text.contains("WARNING")
        {
            return;
        }
        let (width, height) = self
            .canvas
            .as_ref()
            .map(|c| (c.width as i32, c.height as i32))
            .unwrap_or((0, 0));
        result.text.push_str(&format!(
            " WARNING: painted 0px, so this op changed nothing on the {}x{} canvas. \
             Check the anchor: circle/ellipse/arc/spray take a CENTER (cx/cy), line takes \
             x/y plus x2/y2, rect/round_rect/sprite/text take a top-left corner — a shape \
             entirely outside those bounds paints nothing.",
            width, height
        ));
        result.details["warning"] = json!("zero pixels painted");
    }

    fn dispatch_action(
        &mut self,
        params: &Value,
        model_supports_images: bool,
    ) -> Result<DrawOutput> {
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
            "view" => self.act_view(params, model_supports_images),
            "help" => self.act_help(params),
            "save" => self.act_save(params),
            "clear" => self.act_clear(),
            "undo" => self.act_undo(params),
            "redo" => self.act_redo(params),
            "batch" => anyhow::bail!("batch cannot contain another batch"),
            other => anyhow::bail!("unknown action '{other}'"),
        }
    }

    // --- undo / redo / batch ------------------------------------------------

    pub(super) fn push_undo(&mut self) {
        if let Some(canvas) = &self.canvas {
            self.undo.push(canvas.clone_with_settings());
            self.redo.clear();
            self.trim_undo();
        }
    }

    pub(super) fn trim_undo(&mut self) {
        while self.undo.len() > UNDO_LIMIT {
            self.undo.remove(0);
        }
        let mut bytes: usize = self.undo.iter().map(|c| c.data.len()).sum();
        while !self.undo.is_empty() && bytes > UNDO_BUDGET_BYTES {
            bytes -= self.undo.remove(0).data.len();
        }
    }

    pub(super) fn act_batch(&mut self, params: &Value) -> Result<DrawOutput> {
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
                    "batch op {}: '{name}' cannot run inside a batch ({})",
                    index + 1,
                    BATCH_FORBIDDEN.join("/")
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
            let output = self.dispatch(op, true).map_err(|error| {
                // Restore the pre-batch state on any failure: a batch is one
                // atomic undo step, never a half-applied picture.
                self.canvas = before.clone();
                self.background = before_background;
                self.operations = before_operations;
                self.undo = before_undo.clone();
                self.redo = before_redo.clone();
                self.in_batch = false;
                // Name the offending op so a 500-op batch does not cost the
                // model a turn guessing which call failed.
                let raw = serde_json::to_string(op).unwrap_or_else(|_| "<unprintable>".into());
                let shown = if raw.len() > 300 {
                    format!("{}…", &raw[..300])
                } else {
                    raw
                };
                anyhow!(
                    "batch rolled back at op {}/{} ({}): {error}\nfailing op: {shown}",
                    completed + 1,
                    ops.len(),
                    action_str(op).unwrap_or("?")
                )
            })?;
            // Batches dispatch straight past `run`, so the backdrop has to be
            // refreshed here too or a batched gradient never becomes one.
            self.refresh_backdrop(op);
            // Every line, not just the first: `pick` returns one line per
            // sampled point, and keeping only the first silently dropped the
            // remaining samples inside a batch while the standalone call
            // reported all of them.
            notes.push(cap_op_lines(&output.text));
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

    pub(super) fn ensure_canvas(&self) -> Result<&Canvas> {
        self.canvas.as_ref().ok_or_else(|| {
            anyhow!(
                "no canvas yet — start with action 'new' and choose width/height (and optional background) that fit the image you want to create"
            )
        })
    }

    pub(super) fn ensure_canvas_mut(&mut self) -> Result<&mut Canvas> {
        self.canvas.as_mut().ok_or_else(|| {
            anyhow!(
                "no canvas yet — start with action 'new' and choose width/height (and optional background) that fit the image you want to create"
            )
        })
    }

    /// Normalize `opacity` (0-1 or 0-100) to 0-1.
    pub(super) fn normalize_opacity(raw: f64) -> f64 {
        clamp(if raw > 1.0 { raw / 100.0 } else { raw }, 0.0, 1.0)
    }

    /// Apply any per-call paint settings, then hand out the canvas.
    ///
    /// Parameters omitted from an op inherit the canvas defaults set by
    /// `settings` instead of resetting them, so `settings` actually governs
    /// following strokes. A brand-new canvas still starts at normal/1/true.
    pub(super) fn begin_paint(&mut self, params: &Value) -> Result<&mut Canvas> {
        let blend = match params.get("blend") {
            Some(value) => Some(BlendMode::parse(Some(value))?),
            None => None,
        };
        let opacity = match params.get("opacity") {
            Some(_) => Some(Self::normalize_opacity(optional_number(
                params, "opacity", 1.0,
            )?)),
            None => None,
        };
        let antialias = params
            .get("antialias")
            .map(|value| value.as_bool().unwrap_or(true));
        // An op that cannot change a pixel is a mistake, not a result: it burns
        // an op slot, counts toward `batch`'s 500, and reports success while the
        // picture stays exactly as it was (ToDo P2-1). Zero opacity is the one
        // case provable before the color is even resolved — `composite_at`
        // returns on `k <= 0.0` for every pixel — so it fails here, with the fix.
        if let Some(opacity) = opacity
            && opacity <= 0.0
        {
            anyhow::bail!(
                "opacity 0 paints nothing — every pixel is skipped, so this op would report \
                 success without changing the picture. Raise `opacity`, or drop the op if you \
                 meant to leave the canvas alone"
            );
        }
        let canvas = self.ensure_canvas_mut()?;
        if let Some(blend) = blend {
            canvas.blend = blend;
        }
        if let Some(opacity) = opacity {
            canvas.opacity = opacity;
        }
        if let Some(antialias) = antialias {
            canvas.antialias = antialias;
        }
        Ok(canvas)
    }

    /// Center coordinates for `circle`/`ellipse`/`arc`/`spray`.
    ///
    /// `cx`/`cy` make the anchor explicit; `x`/`y` remain accepted as aliases
    /// for callers following the older schema.
    pub(super) fn center_xy(params: &Value, action: &str) -> Result<(f64, f64)> {
        let read = |primary: &str, alias: &str| -> Result<f64> {
            let key = if params.get(primary).is_some() {
                primary
            } else {
                alias
            };
            let value = coerce_number(&params[key]).ok_or_else(|| {
                anyhow!("action '{action}' needs '{primary}' (or '{alias}') for its center")
            })?;
            Ok(value.round())
        };
        Ok((read("cx", "x")?, read("cy", "y")?))
    }

    /// Parameter helpers are free functions so they can be called while the
    /// canvas is mutably borrowed by `begin_paint` (P4: validate before paint,
    /// but without fighting the borrow checker).
    pub(super) fn number_or_fail(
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

    pub(super) fn xywh_or_fail(params: &Value, action: &str) -> Result<(i32, i32, i32, i32)> {
        let x = Self::number_or_fail(params, "x", action, None, None)?;
        let y = Self::number_or_fail(params, "y", action, None, None)?;
        let w = Self::number_or_fail(params, "w", action, Some(1.0), None)?;
        let h = Self::number_or_fail(params, "h", action, Some(1.0), None)?;
        Ok((x, y, w, h))
    }

    pub(super) fn color_or_fail(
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
    pub(super) fn color_or_alias(
        canvas: &Canvas,
        params: &Value,
        primary: &str,
        alias: &str,
    ) -> Result<Rgba> {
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

    pub(super) fn optional_color(
        canvas: &Canvas,
        params: &Value,
        key: &str,
    ) -> Result<Option<Rgba>> {
        match params[key].as_str() {
            Some(raw) => Ok(Some(canvas.resolve_color(raw)?)),
            None => Ok(None),
        }
    }

    /// Region from x/y/w/h, defaulting to the whole canvas.
    pub(super) fn rect_or_canvas(canvas: &Canvas, params: &Value) -> Result<Rect> {
        Ok(Self::rect_or_canvas_noted(canvas, params)?.0)
    }

    /// [`Self::rect_or_canvas`] plus a note naming a region clamping trimmed.
    ///
    /// Truncation changes the output: a 120-wide gradient asked for at x=160 on
    /// a 256-wide canvas paints 96 columns. A receipt reporting only the clamped
    /// size hides that, because it reads as if 96 was what was requested.
    pub(super) fn rect_or_canvas_noted(
        canvas: &Canvas,
        params: &Value,
    ) -> Result<(Rect, Option<String>)> {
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
        let requested = Rect { x, y, w, h };
        let clamped = super::color::clamp_rect(requested, canvas.width, canvas.height);
        Ok((clamped, clamp_note(requested, clamped)))
    }

    /// Re-record the backdrop after a paint op that replaced the whole canvas.
    ///
    /// Only an *opaque, non-combining* full-canvas paint counts: that is an op
    /// establishing the backdrop (a sky gradient, a base wash), not one laying
    /// a translucent layer on top of existing artwork. Refreshing on the latter
    /// would bake the artwork into the backdrop and make `erase` restore it.
    pub(super) fn refresh_backdrop(&mut self, params: &Value) {
        let Some(canvas) = self.canvas.as_ref() else {
            return;
        };
        if !Self::establishes_backdrop(canvas, params) {
            return;
        }
        self.backdrop = Some(canvas.data.clone());
    }

    /// True when `params` describes a paint covering the entire canvas opaquely.
    ///
    /// The action gate comes first and is load-bearing. Without it, any op that
    /// does not declare `x`/`y`/`w`/`h` defaults to "covers the whole canvas",
    /// which silently promoted every `circle`/`ellipse`/`polygon`/`line` into
    /// the backdrop — and `erase` then restored the very shape it was meant to
    /// remove, reporting `ok: true` and a real pixel count while changing
    /// nothing visible.
    pub(super) fn establishes_backdrop(canvas: &Canvas, params: &Value) -> bool {
        let Some(action) = params["action"].as_str() else {
            return false;
        };
        if !BACKDROP_REGION_ACTIONS.contains(&action) {
            return false;
        }
        // An outlined shape covers only its border, not the region it names.
        if params["filled"].as_bool() == Some(false) {
            return false;
        }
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
    pub(super) fn transform_backdrop(&mut self, transform: impl FnOnce(&Canvas) -> Canvas) {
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

    pub(super) fn required_rect(canvas: &Canvas, params: &Value) -> Result<Rect> {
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

    pub(super) fn points_or_fail(params: &Value, minimum: usize) -> Result<Vec<Point>> {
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

    pub(super) fn parse_axis(
        params: &Value,
        fallback: &str,
    ) -> Result<(&'static str, &'static str)> {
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
}

pub(super) struct Point {
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) color: Option<String>,
}

pub(super) fn action_str(params: &Value) -> Result<&str> {
    params["action"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("'action' is required — one of: {}", ACTIONS.join(", ")))
}

pub(super) fn rgba_from_value(value: &Value) -> Option<Rgba> {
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

pub(super) fn rect_json(rect: Rect) -> Value {
    json!({"x": rect.x, "y": rect.y, "w": rect.w, "h": rect.h})
}

/// Note naming a region that clamping trimmed to the canvas edge, or `None`.
pub(super) fn clamp_note(requested: Rect, clamped: Rect) -> Option<String> {
    if requested.x == clamped.x
        && requested.y == clamped.y
        && requested.w == clamped.w
        && requested.h == clamped.h
    {
        return None;
    }
    let mut edges = Vec::new();
    if clamped.x > requested.x {
        edges.push("left");
    }
    if clamped.y > requested.y {
        edges.push("top");
    }
    if clamped.x + clamped.w < requested.x + requested.w {
        edges.push("right");
    }
    if clamped.y + clamped.h < requested.y + requested.h {
        edges.push("bottom");
    }
    let edges = if edges.is_empty() {
        "canvas".to_string()
    } else {
        edges.join("+")
    };
    let dropped = (requested.w as i64 * requested.h as i64)
        .saturating_sub(clamped.w as i64 * clamped.h as i64);
    Some(format!(
        " WARNING: clamped to {}x{} at the {edges} canvas edge — requested \
         ({},{}) {}x{}, so {dropped}px of the requested region were dropped.",
        clamped.w, clamped.h, requested.x, requested.y, requested.w, requested.h
    ))
}

/// An op's receipt text, capped so one verbose op cannot bury the batch summary.
fn cap_op_lines(text: &str) -> String {
    const MAX_LINES: usize = 12;
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= MAX_LINES {
        return text.to_string();
    }
    let mut kept = lines[..MAX_LINES].join("\n");
    kept.push_str(&format!(
        "\n… +{} more line(s) from this op",
        lines.len() - MAX_LINES
    ));
    kept
}

pub(super) fn axis_pair(value: &str) -> (&'static str, &'static str) {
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
pub(super) fn coerce_number(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64().filter(|v| v.is_finite()),
        Value::String(text) => text.trim().parse::<f64>().ok().filter(|v| v.is_finite()),
        _ => None,
    }
}

pub(super) fn optional_number(params: &Value, key: &str, fallback: f64) -> Result<f64> {
    match params.get(key) {
        None => Ok(fallback),
        Some(value) => {
            coerce_number(value).ok_or_else(|| anyhow!("'{key}' must be a number (got {value})"))
        }
    }
}

pub(super) fn opt_num(params: &Value, key: &str) -> Option<f64> {
    params
        .get(key)
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
}

pub(super) fn thickness_or_fail(params: &Value) -> Result<f64> {
    let thickness = optional_number(params, "thickness", 1.0)?;
    if !(0.5..=64.0).contains(&thickness) {
        anyhow::bail!("thickness must be a number between 0.5 and 64 (got {thickness})");
    }
    Ok(thickness)
}

pub(super) fn positive_number_or_fail(params: &Value, key: &str, action: &str) -> Result<f64> {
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

pub(super) fn scale_or_fail(params: &Value) -> Result<i32> {
    let scale = optional_number(params, "scale", 1.0)?.round() as i32;
    if !(1..=16).contains(&scale) {
        anyhow::bail!("scale must be an integer between 1 and 16 (got {scale})");
    }
    Ok(scale)
}

pub(super) fn string_or_fail(params: &Value, key: &str, action: &str) -> Result<String> {
    let value = params[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("action '{action}' needs '{key}'"))?;
    Ok(value.to_string())
}

mod actions_basic;
mod actions_tools;
#[cfg(test)]
mod tests;
