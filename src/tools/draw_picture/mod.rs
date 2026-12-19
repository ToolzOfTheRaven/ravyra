//! The `draw_picture` tool: a persistent raster studio the model can paint op by op.
//!
//! This is a Rust port of Pixy's pi-agent `draw_picture` extension. The raster
//! engine lives in [`raster`], colors/palettes/font in [`color`], and the
//! 37-action dispatcher plus undo/persistence in [`store`]. One canvas is kept
//! per Pixy home directory and survives restarts; `batch` is the intended way
//! to build a detailed picture in a handful of tool calls.

pub mod color;
pub mod raster;
pub mod store;

use anyhow::Result;
use base64::Engine as _;
use serde_json::{json, Map, Value};

use super::ToolContext;
use store::DrawingStore;

/// State file inside `Config::home` (not the pi-agent location).
const STATE_FILE: &str = "draw-picture-state.json";

/// Lazily load the drawing studio and run one draw action.
///
/// The returned object follows Pixy's tool-result contract: `output` holds the
/// model-visible text, `details` holds compact structured facts, and `image`
/// (when present) is a base64 PNG that the agent turns into an `image_url`
/// part — it is deliberately never part of `output` so it cannot leak into the
/// text transcript or a tool card.
pub fn run(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    if ctx.drawing.is_none() {
        let path = ctx.config.home.join(STATE_FILE);
        ctx.drawing = Some(
            DrawingStore::load(path.clone(), ctx.config.workdir.clone())
                .unwrap_or_else(|| DrawingStore::new(path, ctx.config.workdir.clone())),
        );
    }
    let store = ctx
        .drawing
        .as_mut()
        .expect("drawing store initialized above");
    let out = store.run(call)?;

    let mut result = json!({
        "ok": true,
        "output": out.text,
        "details": out.details,
    });
    if let Some(png) = out.image {
        if ctx.config.model_supports_images {
            result["image"] = json!(base64::engine::general_purpose::STANDARD.encode(png));
        } else {
            result["output"] = json!(format!(
                "{}\nPNG rendered, but this model is not image-capable — no image was attached. \
                 Use action=save to write the PNG to a file.",
                result["output"].as_str().unwrap_or("")
            ));
        }
    }
    Ok(result)
}

/// Tool schema injected into the system prompt. Description-as-interface: the
/// guide tells the model what to do, when not to do it, and how to recover,
/// with `batch` presented as the default path to a detailed image.
///
/// Parameters are inserted one at a time instead of through one giant `json!`
/// literal: a 40-key nested macro blows serde_json's default recursion limit.
pub fn schema() -> Value {
    let mut parameters = Map::new();
    let mut add = |key: &str, description: &str| {
        parameters.insert(key.to_string(), json!(description));
    };

    add("action", "string, required — one of: new, pixel, pixels, rect, round_rect, line, polyline, curve, arc, circle, ellipse, polygon, fill, gradient, dither, noise, spray, sprite, text, outline, shadow, blur, adjust, copy, flip, rotate, replace, symmetry, resize, crop, import, pick, vignette, settings, palette, palette_preset, palette_show, palette_clear, inspect, status, view, save, clear, undo, redo, batch. Start with new; view to inspect; save to write a PNG.");
    add("ops", "array, for batch — full draw-action objects, e.g. [{\"action\":\"rect\",...}]; max 500; cannot contain batch/undo/redo/view/save/status/inspect/palette_show. A failing op rolls the whole batch back.");
    add("width", "integer 8-1024, for new — canvas width; choose from the subject (256-512 scene, up to 1024 detailed)");
    add(
        "height",
        "integer 8-1024, for new — canvas height; any aspect ratio",
    );
    add(
        "background",
        "string, for new — background color, default #101018; palette keys work",
    );
    add("x", "number — x coordinate (top-left origin); for shadow: horizontal offset; for gradient/noise/dither/blur/outline/inspect: region origin");
    add(
        "y",
        "number — y coordinate (grows down); for shadow: vertical offset",
    );
    add("x2", "number, for line — end x; for copy — destination x");
    add("y2", "number, for line — end y; for copy — destination y");
    add("w", "number — region width for rect and the region actions; defaults to the remaining canvas width");
    add(
        "h",
        "number — region height; defaults to the remaining canvas height",
    );
    add(
        "rx",
        "number, for ellipse — horizontal radius (defaults to radius)",
    );
    add(
        "ry",
        "number, for ellipse — vertical radius (defaults to radius)",
    );
    add(
        "radius",
        "number >= 1, for circle/ellipse; for blur: softness fallback",
    );
    add(
        "angle",
        "number degrees — ellipse rotation; gradient linear direction; rotate arbitrary rotation",
    );
    add("color", "string — paint color: hex, name, or palette key");
    add(
        "color2",
        "string — second color: gradient/dither/replace destination, outline/shadow target",
    );
    add(
        "direction",
        "string, for gradient — horizontal | vertical | diagonal | radial",
    );
    add(
        "pattern",
        "string, for dither — checker | dots | horizontal | vertical | bayer",
    );
    add(
        "density",
        "number 0-1, for dither (default 0.5) / noise (default 0.3)",
    );
    add("seed", "integer, for noise — repeatable random seed");
    add(
        "rows",
        "array of strings, for sprite — character grid; '.' and ' ' are transparent",
    );
    add(
        "palette",
        "object, for sprite — char -> color map merged over the canvas palette",
    );
    add(
        "text",
        "string, for text — label in the built-in 3x5 font; '\\n' starts a new line",
    );
    add(
        "name",
        "string, for palette/palette_clear/palette_preset — entry or preset name",
    );
    add("preset", "string, for palette_preset — db16 | pico8 | gameboy (and other built-in presets via palette_show)");
    add("scale", "integer 1-16 — pixel magnification for sprite/text/view/save (view auto-scales small canvases)");
    add("filled", "boolean — rect/circle/ellipse/polygon: true = filled (polygon defaults true), false = outline");
    add("thickness", "number 0.5-64 — stroke width (default 1)");
    add(
        "softness",
        "number, for shadow (default 4) / blur (default 2) — softness radius",
    );
    add(
        "smooth",
        "boolean, for polyline/polygon — smooth corners with Chaikin subdivision",
    );
    add(
        "diagonal",
        "boolean, for fill/outline — include diagonal neighbors",
    );
    add(
        "antialias",
        "boolean, default true — false gives crisp pixel-art edges",
    );
    add("points", "array — [[x,y], ...] for polyline/polygon/curve (curve takes 3 or 4); [[x,y,color], ...] for pixels; 'inspect' samples points");
    add("path", "string, for save — PNG path relative to the working directory (default drawing.png); must stay inside it");
    add("blend", "string — normal | replace | multiply | screen | overlay | add | subtract | darken | lighten (default normal)");
    add(
        "opacity",
        "number 0-1 or 0-100 — per-op opacity (default 1)",
    );
    add(
        "mode",
        "string, for symmetry — off | x | y | xy; mirrors all following strokes",
    );
    add(
        "flip",
        "string, for flip/copy — horizontal | vertical | both",
    );
    add(
        "turn",
        "string, for rotate — cw | ccw | 180 (default cw); use angle for arbitrary rotation",
    );
    add(
        "tolerance",
        "number 0-255 — per-channel tolerance for fill/replace/outline/shadow (default 0)",
    );
    add(
        "limit",
        "integer 1-32, for inspect — number of colors to list (default 12)",
    );
    add(
        "grid",
        "integer 0-64, for view/save — magenta grid every N pixels (0 = off)",
    );
    add("brightness", "number -100..100, for adjust");
    add("contrast", "number -100..100, for adjust");
    add("saturation", "number -100..100, for adjust");
    add("hue", "number degrees, for adjust — hue rotation");
    add("smooth", "boolean — for resize/import: bilinear sampling (default true); false = nearest-neighbor for pixel art");
    add(
        "start",
        "number degrees, for arc — start angle (0 = right; positive angles go clockwise on screen)",
    );
    add(
        "end",
        "number degrees, for arc — end angle (default 360; start/end make a full ring)",
    );
    drop(add);

    json!({
        "tool": "draw_picture",
        "description": "Paint a persistent RGBA raster canvas op by op — shapes (incl. round_rect/arc), gradients, textures (incl. spray), sprites, text, effects (incl. vignette), transforms (incl. resize/crop/import), color picking, undo/redo and PNG export. Use it for ANY drawing or painting request, not just pixel art. Start with action=new and choose width/height yourself to fit the subject (32-64 icon, 64-128 sprite, 256-512 scene, up to 1024 for detail). Then build the picture in a few LARGE batch calls: background/block-in → detail → view → corrective batch → save. batch applies up to 500 actions in one call with one undo step; it is the cheapest way to get high detail. Coordinates: origin top-left, x right, y down. Colors: hex (#rgb/#rrggbb/#rrggbbaa), a name (red, skin, transparent...), or a palette key. view attaches a PNG when the model supports images; otherwise use save. status/inspect report layout and colors. Errors name the violated rule and the exact fix. The canvas persists across sessions in ~/.pixy.",
        "parameters": parameters,
    })
}
