//! The `draw` tool: a persistent raster studio the model can paint op by op.
//!
//! This is a Rust port of Ravyra's pi-agent `draw_picture` extension. The
//! raster engine lives in [`raster`], colors/palettes/font in [`color`], the
//! action reference in [`help`], and the dispatcher plus undo/persistence in
//! [`store`]. One canvas is kept per Ravyra home directory and survives
//! restarts; `batch` is the intended way to build a detailed picture in a
//! handful of tool calls.

pub mod color;
pub mod help;
pub mod raster;
pub mod store;

use anyhow::Result;
use base64::Engine as _;
use serde_json::{Map, Value, json};

use super::ToolContext;
use store::DrawingStore;

/// State file inside `Config::home` (not the pi-agent location).
const STATE_FILE: &str = "draw-state.json";
/// Name used before the tool was renamed; loaded once so old canvases survive.
const LEGACY_STATE_FILE: &str = "draw-picture-state.json";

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

/// Load the drawing studio, migrating a legacy state file on first use, and
/// run one draw action.
///
/// The returned object follows Ravyra's tool-result contract: `output` holds the
/// model-visible text, `details` holds compact structured facts, and `image`
/// (when present) is a base64 PNG that the agent turns into an `image_url`
/// part — it is deliberately never part of `output` so it cannot leak into the
/// text transcript or a tool card.
pub fn run(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    if ctx.drawing.is_none() {
        let path = ctx.config.home.join(STATE_FILE);
        let legacy = ctx.config.home.join(LEGACY_STATE_FILE);
        let store = DrawingStore::load(path.clone(), ctx.config.workdir.clone())
            .or_else(|| DrawingStore::load(legacy, ctx.config.workdir.clone()))
            .unwrap_or_else(|| DrawingStore::new(path, ctx.config.workdir.clone()));
        ctx.drawing = Some(store);
    }
    let store = ctx
        .drawing
        .as_mut()
        .expect("drawing store initialized above");
    let out = store.run_for_model(call, ctx.config.model_supports_images)?;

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
/// Parameter entries are terse on purpose and `help` carries the exact
/// per-action reference: the always-present schema has to fit every turn, while
/// `help` is called only for the action the model is about to use. Parameters
/// are inserted one at a time instead of through one giant `json!` literal: a
/// 40-key nested macro blows serde_json's default recursion limit.
pub fn schema() -> Value {
    let mut parameters = Map::new();
    let mut add = |key: &str, description: &str| {
        parameters.insert(key.to_string(), json!(description));
    };

    add(
        "action",
        &format!(
            "string, required — one of: {}. Start with new; build detail in a few large batch calls; view to inspect; save to write a PNG. Call help with about=<action> for exact parameters, anchors and examples.",
            store::ACTIONS.join(", ")
        ),
    );
    add("about", "string, for help — action name to look up");
    add(
        "ops",
        "array, for batch — up to 500 draw-action objects; atomic, one undo step",
    );
    add(
        "width",
        "integer 8-1024, for new/resize — canvas width; choose from the subject (256-512 scene, up to 1024 detailed)",
    );
    add(
        "height",
        "integer 8-1024, for new/resize — canvas height; any aspect ratio",
    );
    add(
        "background",
        "string, for new — background color, default #101018; palette keys work",
    );
    add(
        "x",
        "number — coordinate: top-left for rect/text/sprite/pixels/fill, CENTER for circle/ellipse/arc/spray (prefer cx/cy there), offset for shadow, region origin for effects; see help",
    );
    add(
        "y",
        "number — coordinate (grows down); same per-op meaning as x; see help",
    );
    add(
        "cx",
        "number — CENTER x for circle/ellipse/arc/spray; alias for x on those actions",
    );
    add(
        "cy",
        "number — CENTER y for circle/ellipse/arc/spray; alias for y on those actions",
    );
    add("x2", "number — end x for line; destination x for copy");
    add("y2", "number — end y for line; destination y for copy");
    add(
        "w",
        "number — region width; defaults to the remaining canvas width",
    );
    add(
        "h",
        "number — region height; defaults to the remaining canvas height",
    );
    add("rx", "number — horizontal radius for circle/ellipse");
    add("ry", "number — vertical radius for circle/ellipse");
    add(
        "radius",
        "number >= 1 — circle/arc radius; brush radius for spray (default 8); blur softness fallback",
    );
    add(
        "angle",
        "number degrees — ellipse rotation; gradient direction; rotate arbitrary angle",
    );
    add(
        "color",
        "string — paint color: hex (#rgb/#rrggbb/#rrggbbaa), name, or palette key",
    );
    add(
        "color2",
        "string — second color: gradient end, replace destination, outline/shadow target, dither second color",
    );
    add(
        "direction",
        "string, for gradient — horizontal | vertical | diagonal | radial",
    );
    add(
        "pattern",
        "string, for dither — checker | dots | horizontal | vertical | bayer",
    );
    add("density", "number 0-1, for dither/noise/spray");
    add(
        "falloff",
        "number 0-1, for spray — 0 = flat speckle, >0 thins the rim toward a soft airbrush edge",
    );
    add("seed", "integer, for noise/spray — repeatable random seed");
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
        "string, for text — label in the 3x5 font; '\\n' starts a new line; pass scale 2-4 above ~96px",
    );
    add(
        "name",
        "string, for palette/palette_clear/palette_preset — entry or preset name",
    );
    add(
        "preset",
        "string, for palette_preset — db16 | pico8 | gameboy (see palette_show)",
    );
    add(
        "scale",
        "integer 1-16 — magnification for sprite/text/view/save",
    );
    add(
        "filled",
        "boolean — rect/round_rect/polygon/circle/ellipse default true (arc defaults false); false = outline only",
    );
    add("thickness", "number 0.5-64 — stroke width (default 1)");
    add(
        "softness",
        "number — shadow/blur softness radius in pixels; vignette falloff radius in pixels",
    );
    add(
        "feather",
        "number, for adjust — pixels over which the grade fades in from the region border",
    );
    add(
        "smooth",
        "boolean — Chaikin corners for polyline/polygon; bilinear sampling for resize/import (default true; false = nearest)",
    );
    add(
        "diagonal",
        "boolean, for fill/outline — include diagonal neighbors",
    );
    add("antialias", "boolean — false gives crisp pixel-art edges");
    add(
        "points",
        "array — [[x,y], ...] for polyline/polygon/curve/pick/inspect; [[x,y,color], ...] for pixels",
    );
    add(
        "path",
        "string, for save/import — path relative to the working directory; must stay inside it",
    );
    add(
        "blend",
        "string — normal | replace | multiply | screen | overlay | add | subtract | darken | lighten",
    );
    add(
        "opacity",
        "number 0-1 or 0-100 — per-op opacity (default 1); vignette strength",
    );
    add(
        "mode",
        "string, for symmetry/settings — off | x | y | xy; mirrors all following strokes",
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
        "number 0-255 — per-channel tolerance for fill/replace/outline/shadow",
    );
    add(
        "limit",
        "integer 1-32, for inspect — number of colors to list (default 12)",
    );
    add(
        "grid",
        "integer 0-64, for view/save — magenta grid every N pixels (0 = off)",
    );
    add(
        "cols",
        "integer 8-128, for view — ASCII preview width for text-only models (default 72)",
    );
    add(
        "steps",
        "integer >= 1, for undo/redo — number of steps to step back/forward (default 1)",
    );
    add("brightness", "number -100..100, for adjust");
    add("contrast", "number -100..100, for adjust");
    add("saturation", "number -100..100, for adjust");
    add("hue", "number degrees, for adjust — hue rotation");
    add(
        "start",
        "number degrees, for arc — start angle (0 = right; positive angles go clockwise on screen)",
    );
    add("end", "number degrees, for arc — end angle (default 360)");
    drop(add);

    json!({
        "tool": "draw",
        "description": format!(
            "Paint a persistent RGBA raster canvas op by op — shapes, gradients, textures, sprites, text, effects, transforms, color picking, undo/redo and PNG export. Use it for ANY drawing or painting request, not just pixel art. Start with action=new and choose width/height yourself to fit the subject (32-64 icon, 64-128 sprite, 256-512 scene, up to 1024 for detail). Then build the picture in a few LARGE batch calls: background/block-in → detail → view → corrective batch → save. batch applies up to 500 actions in one call with one undo step; it is the cheapest way to get high detail. Call help (optionally with about=<action>) for exact parameters, anchor points and examples. Coordinates: origin top-left, x right, y down; use cx/cy for center-anchored shapes. Colors: hex (#rgb/#rrggbb/#rrggbbaa), a name (red, skin, transparent...), or a palette key. Shapes have no ids and cannot be deleted — use `erase` to restore a region to the backdrop instead of repainting over a mistake. view attaches a PNG when the model supports images, otherwise returns an ASCII preview; save writes a PNG file. status/inspect report layout and colors. Errors name the violated rule and the exact fix. The canvas persists across sessions in ~/.ravyra.{ART_RULES}"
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

    #[test]
    fn schema_points_to_help_and_lists_every_action_once() {
        let schema = schema();
        assert_eq!(schema["tool"], "draw");
        assert!(schema["description"].as_str().unwrap().contains("help"));
        let listed = schema["parameters"]["action"]
            .as_str()
            .unwrap()
            .split("one of: ")
            .nth(1)
            .unwrap();
        let listed: Vec<&str> = listed.split('.').next().unwrap().split(", ").collect();
        assert_eq!(listed, store::ACTIONS);
        assert!(schema["parameters"].get("about").is_some());
        assert!(schema["parameters"].get("cx").is_some());
        assert!(schema["parameters"].get("steps").is_some());
    }

    #[test]
    fn legacy_state_file_is_named_for_migration() {
        assert_eq!(STATE_FILE, "draw-state.json");
        assert_eq!(LEGACY_STATE_FILE, "draw-picture-state.json");
    }
}
