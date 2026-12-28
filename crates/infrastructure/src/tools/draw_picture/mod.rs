//! The `draw_picture` tool: a persistent raster studio the model can paint op by op.
//!
//! This is a Rust port of Ravyra's pi-agent `draw_picture` extension. The raster
//! engine lives in [`raster`], colors/palettes/font in [`color`], and the
//! 37-action dispatcher plus undo/persistence in [`store`]. One canvas is kept
//! per Ravyra home directory and survives restarts; `batch` is the intended way
//! to build a detailed picture in a handful of tool calls.

pub mod color;
pub mod raster;
pub mod store;

use anyhow::Result;
use base64::Engine as _;
use serde_json::{Map, Value, json};

use super::ToolContext;
use store::DrawingStore;

/// State file inside `Config::home` (not the pi-agent location).
const STATE_FILE: &str = "draw-picture-state.json";

/// Artist's fundamentals appended to the tool description.
///
/// The tool contract says *how* to drive the canvas; this says *what to draw*.
/// It lives here rather than in the global system prompt because it only
/// matters at the moment a picture is being made, and because it belongs next
/// to the actions these rules lean on (`batch`, `view`, `symmetry`). Kept terse
/// on purpose: every rule has to earn its tokens.
const ART_RULES: &str = "

=== ART RULES ===
Workflow, in passes: block-in big silhouettes -> break into solids (sphere/box/cylinder/egg) -> refine the silhouette out of them -> lay in 3-5 values -> detail last and sparing. Squint to check the value masses. Fix proportion errors early; detail never hides a broken structure.
Light: pick ONE direction before anything else and keep it. Light side lightest, core shadow next, cast shadow darkest. Warm light with cool shadows, or the reverse - never grey.
Faces (Loomis): skull = ball + jaw wedge, cranium centre high. Eyes sit at the VERTICAL MIDPOINT of the head, not the top. Five eyes across, one eye-width of gap. Nose base about halfway eyes-to-chin, mouth about 1/3 down from nose to chin. Draw a brow+midline cross-curve to place both eyes when the head tilts. Draw far-side features first. Hair is one mass shape, not strands.
Animals: egg ribcage + box/sphere pelvis + tube neck, then refine. Anchor with the spine curve and limb joints, not the outline. Front legs bend back, hind legs bend forward. Fur and feathers follow the form in sweeps - never a fuzzy outline hugging the edge. Silhouette plus ear/tail/muzzle ratio carries the species; settle head shape and eye placement before detail.
Plants: one master axis curve first, then grow branches along it. Plants are asymmetrical - never mirror them. Leaves alternate along the stem, grouped in clusters of 3 and overlapping so they read as masses. Vary line weight: thick stems to thin tips. Bark is short vertical broken lines. Darker and denser behind, lighter and sparser in front.
`symmetry` is for machines only. Faces, animals and plants are not mirror-symmetric - mirroring them is the fastest way to make a picture look fake.";

/// Lazily load the drawing studio and run one draw action.
///
/// The returned object follows Ravyra's tool-result contract: `output` holds the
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

    add(
        "action",
        "string, required — one of: new, pixel, pixels, rect, erase, round_rect, line, polyline, curve, arc, circle, ellipse, polygon, fill, gradient, dither, noise, spray, sprite, text, outline, shadow, blur, adjust, copy, flip, rotate, replace, symmetry, resize, crop, import, pick, vignette, settings, palette, palette_preset, palette_show, palette_clear, inspect, status, view, save, clear, undo, redo, batch. Start with new; view to inspect; save to write a PNG. Shapes have no ids and cannot be deleted — use `erase` to restore a region to the backdrop instead of repainting over a mistake. The backdrop is the canvas as it stood before the current layer of paint (a fresh fill, or any full-canvas opaque paint such as a sky gradient), so `erase` puts back what was actually there rather than one flat color.",
    );
    add(
        "ops",
        "array, for batch — full draw-action objects, e.g. [{\"action\":\"rect\",...}]; max 500; cannot contain batch/undo/redo/view/save/status/inspect/palette_show. A failing op rolls the whole batch back.",
    );
    add(
        "width",
        "integer 8-1024, for new — canvas width; choose from the subject (256-512 scene, up to 1024 detailed)",
    );
    add(
        "height",
        "integer 8-1024, for new — canvas height; any aspect ratio",
    );
    add(
        "background",
        "string, for new — background color, default #101018; palette keys work",
    );
    add(
        "x",
        "number — ANCHOR POINT, and it differs per op: rect/round_rect/text/sprite/pixel = top-LEFT corner; circle/ellipse = CENTER; gradient/noise/dither/blur/outline/inspect/vignette = region origin (top-left); spray = brush CENTER; shadow = horizontal offset only",
    );
    add(
        "y",
        "number — ANCHOR POINT (grows down); same per-op meaning as x: top-left for rect/text/sprite, CENTER for circle/ellipse, region origin for the region actions, vertical offset for shadow",
    );
    add("x2", "number, for line — end x; for copy — destination x");
    add("y2", "number, for line — end y; for copy — destination y");
    add(
        "w",
        "number — region width for rect and the region actions; defaults to the remaining canvas width",
    );
    add(
        "h",
        "number — region height; defaults to the remaining canvas height",
    );
    add(
        "rx",
        "number, for circle/ellipse — horizontal radius; on circle it defaults to radius, and rx != ry makes an oval",
    );
    add(
        "ry",
        "number, for circle/ellipse — vertical radius; on circle it defaults to radius",
    );
    add(
        "radius",
        "number >= 1, for circle (required) / ellipse (defaults rx and ry); for spray: brush radius (default 8); for blur: softness fallback",
    );
    add(
        "angle",
        "number degrees — ellipse rotation; gradient linear direction; rotate arbitrary rotation",
    );
    add(
        "color",
        "string — paint color: hex, name, or palette key. Required by rect/circle/line/polygon/gradient/dither/noise/spray/text/sprite. gradient also accepts `from` as an alias.",
    );
    add(
        "color2",
        "string — second color: gradient end / replace destination, outline/shadow target. gradient also accepts `to` as an alias. Optional for dither (defaults to the background).",
    );
    add(
        "direction",
        "string, for gradient — horizontal | vertical | diagonal | radial. Radial fades over the region's inscribed circle, so use a square region for a round glow.",
    );
    add(
        "pattern",
        "string, for dither — checker | dots | horizontal | vertical | bayer",
    );
    add(
        "density",
        "number 0-1, for dither (default 0.5) / noise (default 0.3) / spray (default 0.25)",
    );
    add(
        "falloff",
        "number 0-1, for spray (default 0.5) - rim softness: 0 = flat speckle to a hard edge, 1 = airbrush thinning toward the rim. Use 0.8-1.0 for glows and haze, 0 for grain.",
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
        "string, for text — label in the built-in 3x5 font; '\\n' starts a new line. The font is TINY: pass scale 2-4 on any canvas larger than ~96px or the glyphs render as unreadable specks.",
    );
    add(
        "name",
        "string, for palette/palette_clear/palette_preset — entry or preset name",
    );
    add(
        "preset",
        "string, for palette_preset — db16 | pico8 | gameboy (and other built-in presets via palette_show)",
    );
    add(
        "scale",
        "integer 1-16 — pixel magnification for sprite/text/view/save (view auto-scales small canvases)",
    );
    add(
        "filled",
        "boolean — rect/circle/ellipse/polygon: true = filled (rect and polygon default true), false = outline only. rect/circle/ellipse need this to fill.",
    );
    add("thickness", "number 0.5-64 — stroke width (default 1)");
    add(
        "softness",
        "number, for shadow (default 4) / blur (default 2) — softness radius in pixels; for vignette it is the falloff radius in pixels (default a third of the region's half-edge). Larger = a gentler, wider darkening.",
    );
    add(
        "feather",
        "number, for adjust — pixels over which the grade fades in from the region border (default a tenth of the smaller edge). Larger values avoid a hard rectangular seam.",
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
    add(
        "points",
        "array — [[x,y], ...] for polyline/polygon/curve (curve takes 3 or 4); [[x,y,color], ...] for pixels; 'inspect' samples points",
    );
    add(
        "path",
        "string, for save — PNG path relative to the working directory (default drawing.png); must stay inside it",
    );
    add(
        "blend",
        "string — normal | replace | multiply | screen | overlay | add | subtract | darken | lighten (default normal)",
    );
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
    add(
        "smooth",
        "boolean — for resize/import: bilinear sampling (default true); false = nearest-neighbor for pixel art",
    );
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
        "description": format!(
            "Paint a persistent RGBA raster canvas op by op — shapes (incl. round_rect/arc), gradients, textures (incl. spray), sprites, text, effects (incl. vignette), transforms (incl. resize/crop/import), color picking, undo/redo and PNG export. Use it for ANY drawing or painting request, not just pixel art. Start with action=new and choose width/height yourself to fit the subject (32-64 icon, 64-128 sprite, 256-512 scene, up to 1024 for detail). Then build the picture in a few LARGE batch calls: background/block-in → detail → view → corrective batch → save. batch applies up to 500 actions in one call with one undo step; it is the cheapest way to get high detail. Coordinates: origin top-left, x right, y down. Colors: hex (#rgb/#rrggbb/#rrggbbaa), a name (red, skin, transparent...), or a palette key. view attaches a PNG when the model supports images; otherwise use save. status/inspect report layout and colors. Errors name the violated rule and the exact fix. The canvas persists across sessions in ~/.ravyra.{ART_RULES}"
        ),
        "parameters": parameters,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The description a model actually sees, with `{ART_RULES}` interpolated.
    fn description() -> String {
        schema()["description"].as_str().unwrap().to_string()
    }

    #[test]
    fn description_carries_the_art_fundamentals() {
        let description = description();
        for rule in [
            "=== ART RULES ===",
            "block-in big silhouettes",
            "Eyes sit at the VERTICAL MIDPOINT",
            "Front legs bend back",
            "Plants are asymmetrical",
        ] {
            assert!(description.contains(rule), "missing rule: {rule}");
        }
    }

    #[test]
    fn art_rules_warn_against_mirroring_organic_subjects() {
        assert!(description().contains("`symmetry` is for machines only"));
    }

    #[test]
    fn tool_contract_still_comes_first() {
        // Mechanics before aesthetics: a model skimming the schema has to meet
        // the interface contract before the artist rules.
        let description = description();
        let contract = description.find("Paint a persistent RGBA").unwrap();
        let rules = description.find("=== ART RULES ===").unwrap();
        assert!(contract < rules);
    }

    #[test]
    fn art_rules_are_interpolated_not_leaked_as_a_placeholder() {
        let description = description();
        assert!(
            !description.contains("{ART_RULES}"),
            "the format! placeholder leaked into the description"
        );
    }
}
