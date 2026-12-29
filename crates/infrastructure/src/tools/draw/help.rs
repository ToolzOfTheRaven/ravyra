//! On-demand action reference for the `draw` tool.
//!
//! The always-injected schema carries the contract, the action names and the
//! art rules; per-action parameter caveats live here instead of in every system
//! prompt. `help` is the single source for "which keys does this action take,
//! where is its anchor, and what does a valid call look like", so the model can
//! look up one action at the moment it is about to use it.

use anyhow::Result;

/// The family an action belongs to, used to group the catalogue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Canvas,
    Shapes,
    Paint,
    Effects,
    Transform,
    Color,
    Inspect,
    Session,
}

impl Group {
    fn title(self) -> &'static str {
        match self {
            Self::Canvas => "Canvas",
            Self::Shapes => "Shapes",
            Self::Paint => "Paint & textures",
            Self::Effects => "Effects",
            Self::Transform => "Transforms & paint state",
            Self::Color => "Color & palettes",
            Self::Inspect => "Inspect",
            Self::Session => "Files & history",
        }
    }
}

/// One action's reference card.
pub struct Entry {
    pub name: &'static str,
    pub group: Group,
    pub summary: &'static str,
    /// Canonical parameter list, in the order a model should supply them.
    pub params: &'static str,
    /// A copy-pasteable action object.
    pub example: &'static str,
    /// Anchor/default gotchas worth stating next to the parameters.
    pub notes: &'static str,
}

/// Catalogue of every action the dispatcher accepts.
///
/// Kept in sync with `store::ACTIONS` by a test; add the entry here whenever an
/// action is added there.
pub const ENTRIES: &[Entry] = &[
    // --- canvas -------------------------------------------------------------
    Entry {
        name: "new",
        group: Group::Canvas,
        summary: "Create a fresh canvas (resets undo and the palette)",
        params: "width, height (8-1024), background (color, default #101018)",
        example: r##"{"action":"new","width":256,"height":256,"background":"#101018"}"##,
        notes: "Start here. Pick a size from the subject: 32-64 icon, 64-128 sprite, 256-512 scene, up to 1024 for detail.",
    },
    Entry {
        name: "resize",
        group: Group::Canvas,
        summary: "Rescale the whole canvas",
        params: "width, height (8-1024), smooth (bool, default true)",
        example: r##"{"action":"resize","width":512,"height":512,"smooth":true}"##,
        notes: "false = nearest-neighbor, for crisp pixel art.",
    },
    Entry {
        name: "crop",
        group: Group::Canvas,
        summary: "Cut the canvas down to a region",
        params: "x, y, w, h (required), color (fill for exposed edge)",
        example: r##"{"action":"crop","x":16,"y":16,"w":128,"h":128}"##,
        notes: "x/y is the top-left corner; w/h must be positive.",
    },
    Entry {
        name: "import",
        group: Group::Canvas,
        summary: "Composite an image file onto the canvas",
        params: "path (required), x, y, w, h (destination), opacity, smooth",
        example: r##"{"action":"import","path":"ref.png","x":0,"y":0,"w":128,"h":128}"##,
        notes: "Path stays inside the working directory; omit w/h to use the source size.",
    },
    Entry {
        name: "clear",
        group: Group::Canvas,
        summary: "Fill the canvas with its background color",
        params: "(none)",
        example: r##"{"action":"clear"}"##,
        notes: "Resets the backdrop for erase; undo brings the artwork back.",
    },
    // --- shapes -------------------------------------------------------------
    Entry {
        name: "pixel",
        group: Group::Shapes,
        summary: "Paint one pixel",
        params: "x, y (top-left origin), color (required)",
        example: r##"{"action":"pixel","x":10,"y":20,"color":"#ffcc00"}"##,
        notes: "Outside-canvas coordinates are an error.",
    },
    Entry {
        name: "pixels",
        group: Group::Shapes,
        summary: "Paint many individual pixels in one op",
        params: "points ([[x,y,color], ...] or [[x,y], ...] with shared color), color",
        example: r##"{"action":"pixels","points":[[10,10,"red"],[11,10,"gold"],[10,11,"red"]]}"##,
        notes: "Points outside the canvas are skipped and counted in the receipt.",
    },
    Entry {
        name: "rect",
        group: Group::Shapes,
        summary: "Filled or outlined rectangle",
        params: "x, y (top-left), w, h, color (required), filled (default true), thickness",
        example: r##"{"action":"rect","x":20,"y":30,"w":80,"h":40,"color":"#335577"}"##,
        notes: "Pass filled:false for an outline.",
    },
    Entry {
        name: "round_rect",
        group: Group::Shapes,
        summary: "Rectangle with rounded corners",
        params: "x, y (top-left), w, h, color (required), radius, filled (default true), thickness",
        example: r##"{"action":"round_rect","x":20,"y":30,"w":80,"h":40,"radius":8,"color":"#335577"}"##,
        notes: "radius defaults to min(w,h)/5.",
    },
    Entry {
        name: "line",
        group: Group::Shapes,
        summary: "Straight stroke between two points",
        params: "x, y (start), x2, y2 (end), color (required), thickness",
        example: r##"{"action":"line","x":10,"y":10,"x2":90,"y2":60,"color":"white","thickness":2}"##,
        notes: "Use polyline for multi-segment paths.",
    },
    Entry {
        name: "polyline",
        group: Group::Shapes,
        summary: "Multi-segment open path",
        params: "points ([[x,y], ...], >=2), color (required), thickness, smooth (bool)",
        example: r##"{"action":"polyline","points":[[10,60],[40,20],[80,60]],"color":"#cccccc","smooth":true}"##,
        notes: "smooth=true rounds corners with Chaikin subdivision.",
    },
    Entry {
        name: "curve",
        group: Group::Shapes,
        summary: "Bezier curve through 3 or 4 control points",
        params: "points ([[x,y], ...], 3 or 4), color (required), thickness",
        example: r##"{"action":"curve","points":[[10,80],[40,10],[90,80]],"color":"gold","thickness":2}"##,
        notes: "3 points = quadratic, 4 points = cubic.",
    },
    Entry {
        name: "circle",
        group: Group::Shapes,
        summary: "Circle or oval centred on a point",
        params: "cx, cy (or x, y) = CENTER, radius (or rx, ry), color (required), filled (default true), thickness, angle",
        example: r##"{"action":"circle","cx":128,"cy":96,"radius":40,"color":"#dd7744"}"##,
        notes: "Filled by default, like rect; pass filled:false for a ring. rx != ry makes an oval.",
    },
    Entry {
        name: "ellipse",
        group: Group::Shapes,
        summary: "Rotatable ellipse centred on a point",
        params: "cx, cy (or x, y) = CENTER, rx, ry (or radius), color (required), angle, filled (default true), thickness",
        example: r##"{"action":"ellipse","cx":128,"cy":96,"rx":50,"ry":25,"angle":-20,"color":"#dd7744"}"##,
        notes: "angle is in degrees; filled by default.",
    },
    Entry {
        name: "polygon",
        group: Group::Shapes,
        summary: "Closed filled or outlined polygon",
        params: "points ([[x,y], ...], >=3), color (required), filled (default true), thickness, smooth (bool)",
        example: r##"{"action":"polygon","points":[[64,20],[110,90],[18,90]],"color":"#448855"}"##,
        notes: "smooth=true rounds the outline; filled polygons ignore smooth.",
    },
    Entry {
        name: "arc",
        group: Group::Shapes,
        summary: "Arc or pie slice centred on a point",
        params: "cx, cy (or x, y) = CENTER, radius, start, end (degrees), color (required), filled (default false = arc), thickness",
        example: r##"{"action":"arc","cx":64,"cy":64,"radius":30,"start":0,"end":270,"color":"gold","thickness":2}"##,
        notes: "0 degrees points right; positive angles go clockwise on screen. filled:true makes a pie.",
    },
    Entry {
        name: "erase",
        group: Group::Shapes,
        summary: "Restore a region to the backdrop (the only way to remove paint)",
        params: "x, y, w, h (region; defaults to whole canvas)",
        example: r##"{"action":"erase","x":20,"y":20,"w":40,"h":40}"##,
        notes: "Restores whatever was there before the current layer (even a gradient), not a flat color.",
    },
    // --- paint --------------------------------------------------------------
    Entry {
        name: "fill",
        group: Group::Paint,
        summary: "Flood-fill contiguous pixels matching the seed color",
        params: "x, y (seed point), color (required), tolerance (0-255), diagonal (bool)",
        example: r##"{"action":"fill","x":10,"y":10,"color":"#336699","tolerance":8}"##,
        notes: "tolerance>0 catches near-matches; diagonal includes corner neighbors.",
    },
    Entry {
        name: "gradient",
        group: Group::Paint,
        summary: "Color ramp over a region",
        params: "color, color2 (or from, to); x, y, w, h (region); direction (horizontal|vertical|diagonal|radial), angle",
        example: r##"{"action":"gradient","color":"#1b2a4a","color2":"#e08855","direction":"vertical"}"##,
        notes: "Omitting the region covers the whole canvas; radial fades over the inscribed circle, so use a square region for a round glow. A full-canvas opaque gradient becomes the backdrop for erase.",
    },
    Entry {
        name: "dither",
        group: Group::Paint,
        summary: "Two-color patterned fill",
        params: "x, y, w, h (region), color, color2, pattern (checker|dots|horizontal|vertical|bayer), density (0-1)",
        example: r##"{"action":"dither","x":0,"y":0,"w":128,"h":128,"color":"#224466","color2":"#6688aa","pattern":"bayer","density":0.5}"##,
        notes: "color2 defaults to the background.",
    },
    Entry {
        name: "noise",
        group: Group::Paint,
        summary: "Speckled texture over a region",
        params: "x, y, w, h (region), color, density (0-1), seed",
        example: r##"{"action":"noise","x":0,"y":0,"w":128,"h":128,"color":"#aaaaaa","density":0.3,"seed":7}"##,
        notes: "Same seed reproduces the same texture.",
    },
    Entry {
        name: "spray",
        group: Group::Paint,
        summary: "Airbrush dots around a brush centre",
        params: "cx, cy (or x, y) = brush CENTER, radius (default 8), color (required), density (0-1), falloff (0-1), seed",
        example: r##"{"action":"spray","cx":128,"cy":80,"radius":40,"color":"#ffddaa","density":0.35,"falloff":0.9}"##,
        notes: "falloff 0 = flat speckle; anything above 0 thins the rim on a smoothstep, so 0.3-1.0 all read as a soft edge (glow/haze). w/h are ignored.",
    },
    Entry {
        name: "sprite",
        group: Group::Paint,
        summary: "Stamp a character-grid sprite",
        params: "x, y (top-left), rows (array of strings), palette (char -> color), scale",
        example: r##"{"action":"sprite","x":32,"y":32,"rows":["..aa..",".abba.","..bb.."],"palette":{"a":"#ffcc00","b":"#884400"},"scale":4}"##,
        notes: "'.' and ' ' are transparent; palette merges over canvas palette keys.",
    },
    Entry {
        name: "text",
        group: Group::Paint,
        summary: "Render a label in the built-in 3x5 pixel font",
        params: "x, y (top-left), text (string, '\\n' = newline), color (required), scale (1-16)",
        example: r##"{"action":"text","x":32,"y":40,"text":"HELLO","color":"white","scale":3}"##,
        notes: "Pass scale 2-4 on canvases larger than ~96px; scale=1 is ~5px tall.",
    },
    // --- effects ------------------------------------------------------------
    Entry {
        name: "outline",
        group: Group::Effects,
        summary: "Trace a border around a color or around non-background content",
        params: "color (line color, required), color2 (target color; omit for all non-background), x, y, w, h, thickness, tolerance, diagonal",
        example: r##"{"action":"outline","color":"#140c1c","color2":"#dd7744","thickness":2}"##,
        notes: "Note the inversion: color is the outline, color2 is what gets outlined.",
    },
    Entry {
        name: "shadow",
        group: Group::Effects,
        summary: "Drop shadow offset from matching pixels",
        params: "x, y (offset, default 2,2), color (default black), color2 (target), opacity, softness, tolerance",
        example: r##"{"action":"shadow","x":4,"y":6,"color":"black","opacity":0.5,"softness":4}"##,
        notes: "x/y is the offset here, not a position; color2 limits which pixels cast a shadow.",
    },
    Entry {
        name: "blur",
        group: Group::Effects,
        summary: "Soften a region",
        params: "x, y, w, h (region), radius (1-64), softness (fallback for radius)",
        example: r##"{"action":"blur","x":0,"y":0,"w":128,"h":128,"radius":3}"##,
        notes: "Omit the region to blur the whole canvas.",
    },
    Entry {
        name: "adjust",
        group: Group::Effects,
        summary: "Color-grade a region",
        params: "brightness (-100..100), contrast (-100..100), saturation (-100..100), hue (degrees), x, y, w, h, feather",
        example: r##"{"action":"adjust","brightness":10,"contrast":15,"saturation":-20,"feather":12}"##,
        notes: "At least one grade is required; feather softens the region border.",
    },
    Entry {
        name: "vignette",
        group: Group::Effects,
        summary: "Darken the edges of a region",
        params: "x, y, w, h (region), color (default black), opacity (strength, default 0.35), softness (pixels)",
        example: r##"{"action":"vignette","opacity":0.35,"softness":40}"##,
        notes: "strength is passed via opacity; softness is a pixel falloff radius, not 0-1.",
    },
    // --- transforms & state -------------------------------------------------
    Entry {
        name: "copy",
        group: Group::Transform,
        summary: "Copy a region to another position, optionally flipped",
        params: "x, y, w, h (source, required), x2, y2 (destination, required), flip (horizontal|vertical|both)",
        example: r##"{"action":"copy","x":0,"y":0,"w":32,"h":32,"x2":64,"y2":0,"flip":"horizontal"}"##,
        notes: "Source is x/y/w/h; destination is x2/y2 only.",
    },
    Entry {
        name: "flip",
        group: Group::Transform,
        summary: "Flip the whole canvas",
        params: "flip (horizontal|vertical|both)",
        example: r##"{"action":"flip","flip":"horizontal"}"##,
        notes: "Also mirrors the recorded backdrop for erase.",
    },
    Entry {
        name: "rotate",
        group: Group::Transform,
        summary: "Rotate the whole canvas",
        params: "turn (cw|ccw|180), angle (arbitrary degrees)",
        example: r##"{"action":"rotate","turn":"cw"}"##,
        notes: "Arbitrary angle uses angle instead of turn; 90-degree turns keep dimensions.",
    },
    Entry {
        name: "replace",
        group: Group::Transform,
        summary: "Swap one color for another in a region",
        params: "color (from, required), color2 (to, required), x, y, w, h, tolerance (0-255)",
        example: r##"{"action":"replace","color":"#224466","color2":"#446688","tolerance":10}"##,
        notes: "Use tolerance to catch slightly varied pixels.",
    },
    Entry {
        name: "symmetry",
        group: Group::Transform,
        summary: "Turn mirroring on or off for all following strokes",
        params: "mode (off|x|y|xy)",
        example: r##"{"action":"symmetry","mode":"off"}"##,
        notes: "Sticky: mirrors every subsequent stroke until turned off. For machines only, not organic subjects.",
    },
    Entry {
        name: "settings",
        group: Group::Transform,
        summary: "Set default blend, opacity, antialias and symmetry for following paints",
        params: "blend, opacity (0-1 or 0-100), antialias (bool), mode (symmetry)",
        example: r##"{"action":"settings","blend":"multiply","opacity":0.5,"antialias":true}"##,
        notes: "Per-op values override these defaults; paint with no blend/opacity/antialias inherits them.",
    },
    // --- color --------------------------------------------------------------
    Entry {
        name: "palette",
        group: Group::Color,
        summary: "Define a named color usable as a color value or sprite key",
        params: "name (required), color (required)",
        example: r##"{"action":"palette","name":"sky","color":"#88bbee"}"##,
        notes: "Use the key (or @key) in any color parameter, including sprite palettes.",
    },
    Entry {
        name: "palette_preset",
        group: Group::Color,
        summary: "Load a built-in palette",
        params: "preset (or name); see palette_show for the full list",
        example: r##"{"action":"palette_preset","preset":"db16"}"##,
        notes: "Named keys become available immediately in color and sprite parameters.",
    },
    Entry {
        name: "palette_show",
        group: Group::Color,
        summary: "List current palette keys and available presets",
        params: "(none)",
        example: r##"{"action":"palette_show"}"##,
        notes: "Read-only; cannot run inside batch.",
    },
    Entry {
        name: "palette_clear",
        group: Group::Color,
        summary: "Remove one palette entry or all entries",
        params: "name (entry name, or omit to clear all)",
        example: r##"{"action":"palette_clear","name":"sky"}"##,
        notes: "Does not alter pixels already painted.",
    },
    Entry {
        name: "pick",
        group: Group::Color,
        summary: "Sample a pixel, several points, or a region's average color",
        params: "points ([[x,y], ...]) OR x, y (single pixel) OR x, y, w, h (average)",
        example: r##"{"action":"pick","points":[[10,10],[64,64]]}"##,
        notes: "Omit all coordinates to average the whole canvas.",
    },
    // --- inspect ------------------------------------------------------------
    Entry {
        name: "status",
        group: Group::Inspect,
        summary: "Canvas stats plus an ASCII preview",
        params: "(none)",
        example: r##"{"action":"status"}"##,
        notes: "Shows size, content bounds, unique colors, symmetry, palette and undo depth.",
    },
    Entry {
        name: "inspect",
        group: Group::Inspect,
        summary: "Histogram of the top colors in a region, plus optional point samples",
        params: "x, y, w, h (region), limit (1-32, default 12), points ([[x,y], ...])",
        example: r##"{"action":"inspect","x":0,"y":0,"w":64,"h":64,"limit":8}"##,
        notes: "Use points to check exact pixel colors.",
    },
    Entry {
        name: "view",
        group: Group::Inspect,
        summary: "Look at the canvas: PNG when vision is on, ASCII preview otherwise",
        params: "x, y, w, h (region), scale, grid, cols (ASCII width for text-only models)",
        example: r##"{"action":"view"}"##,
        notes: "Every batch should end with view so you can judge the result before saving.",
    },
    Entry {
        name: "help",
        group: Group::Inspect,
        summary: "List actions by family, or get the exact parameters and an example for one",
        params: "about (optional action name)",
        example: r##"{"action":"help","about":"gradient"}"##,
        notes: "Use this whenever unsure of an action's keys or anchor point.",
    },
    // --- session ------------------------------------------------------------
    Entry {
        name: "save",
        group: Group::Session,
        summary: "Write the canvas to a PNG file",
        params: "path (default drawing.png, inside workdir), x, y, w, h (region), scale (1-32), grid",
        example: r##"{"action":"save","path":"drawing.png"}"##,
        notes: "Use view to inspect before saving.",
    },
    Entry {
        name: "undo",
        group: Group::Session,
        summary: "Step back one or more edits",
        params: "steps (integer >= 1, default 1)",
        example: r##"{"action":"undo","steps":3}"##,
        notes: "A batch is one undo step; pass steps to step back a whole pass at once.",
    },
    Entry {
        name: "redo",
        group: Group::Session,
        summary: "Re-apply one or more undone edits",
        params: "steps (integer >= 1, default 1)",
        example: r##"{"action":"redo","steps":2}"##,
        notes: "Any new edit clears the redo stack.",
    },
    Entry {
        name: "batch",
        group: Group::Session,
        summary: "Apply up to 500 paint actions atomically in one undo step",
        params: "ops (non-empty array of action objects; max 500)",
        example: r##"{"action":"batch","ops":[{"action":"rect","x":0,"y":0,"w":256,"h":256,"color":"#223355"},{"action":"circle","cx":128,"cy":96,"radius":40,"color":"gold"}]}"##,
        notes: "Default way to build detail. Cannot contain batch/undo/redo/view/save/status/inspect/palette_show/help; one bad op rolls the whole batch back.",
    },
];

/// Format the catalogue, or a single action's reference card.
///
/// Unknown names return an error that suggests the closest action rather than
/// dumping the whole list on the model.
pub fn render(about: Option<&str>) -> Result<String> {
    let Some(requested) = about.filter(|s| !s.trim().is_empty()) else {
        return Ok(catalogue());
    };
    let key = requested.trim().to_ascii_lowercase();
    if let Some(entry) = ENTRIES.iter().find(|entry| entry.name == key) {
        return Ok(card(entry));
    }
    let suggestion = ENTRIES
        .iter()
        .min_by_key(|entry| levenshtein(entry.name, &key))
        .map(|entry| entry.name);
    match suggestion {
        Some(name) if levenshtein(name, &key) <= 3 => anyhow::bail!(
            "unknown action '{requested}' — did you mean '{name}'? Call help with about='{name}' for its parameters"
        ),
        _ => anyhow::bail!(
            "unknown action '{requested}' — call help with no 'about' to list all actions"
        ),
    }
}

/// Structural constraints no single action card would surface.
///
/// Both were discovered the hard way — by wasting a turn on a composition the
/// tool cannot express — so they are stated in the catalogue header rather than
/// left implied by the absence of a `z_order` or `clip` parameter.
const CONSTRAINTS: &str = "Structural constraints (the tool cannot do these — plan around them):\
  - Paint order IS the only z-order. No layer stack, no reordering, no\
    move-to-front/back. Anything drawn later lands on top, unconditionally, so\
    author back-to-front: background, solids, values, detail. To fix an overlap\
    you repaint; you cannot reorder.\
  - There is no clipping. No op confines later paint to a shape, so form shading\
    must be authored as geometry that fits inside the form (a shadow polygon\
    inside a sphere), not painted freely and clipped to it.\
  - Regions clamp to the canvas edge and the receipt says so when it happens.";

fn catalogue() -> String {
    let mut lines = vec![
        "draw actions by family — call help with about=<action> for exact parameters and an example."
            .to_string(),
    ];
    for group in [
        Group::Canvas,
        Group::Shapes,
        Group::Paint,
        Group::Effects,
        Group::Transform,
        Group::Color,
        Group::Inspect,
        Group::Session,
    ] {
        lines.push(String::new());
        lines.push(format!("[{}]", group.title()));
        for entry in ENTRIES.iter().filter(|entry| entry.group == group) {
            lines.push(format!("  {:<16} {}", entry.name, entry.summary));
        }
    }
    lines.push(String::new());
    lines.push(CONSTRAINTS.to_string());
    lines.join("\n")
}

fn card(entry: &Entry) -> String {
    format!(
        "{} — {}\nparams: {}\nnotes: {}\nexample: {}",
        entry.name, entry.summary, entry.params, entry.notes, entry.example
    )
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_covers_every_dispatched_action() {
        let mut names: Vec<&str> = ENTRIES.iter().map(|entry| entry.name).collect();
        let mut dispatched: Vec<&str> = crate::tools::draw::store::ACTIONS.to_vec();
        names.sort_unstable();
        dispatched.sort_unstable();
        assert_eq!(names, dispatched);
        assert_eq!(
            names.len(),
            names.iter().collect::<std::collections::HashSet<_>>().len()
        );
    }

    #[test]
    fn every_example_is_valid_json_with_matching_action() {
        for entry in ENTRIES {
            let value: serde_json::Value = serde_json::from_str(entry.example)
                .unwrap_or_else(|e| panic!("{} example is invalid JSON: {e}", entry.name));
            assert_eq!(
                value["action"], entry.name,
                "{} example has the wrong action",
                entry.name
            );
        }
    }

    #[test]
    fn catalogue_groups_and_lists_all_actions() {
        let text = render(None).unwrap();
        for entry in ENTRIES {
            assert!(
                text.contains(entry.name),
                "catalogue missing {}",
                entry.name
            );
        }
        assert!(text.contains("[Shapes]"));
    }

    #[test]
    fn single_action_card_shows_params_notes_and_example() {
        let text = render(Some("gradient")).unwrap();
        assert!(text.contains("direction"));
        assert!(text.contains("backdrop"));
        assert!(text.contains(r#""action":"gradient""#));
    }

    #[test]
    fn unknown_action_suggests_a_near_match() {
        let err = render(Some("gradinet")).unwrap_err().to_string();
        assert!(err.contains("gradient"), "suggestion missing: {err}");
        let err = render(Some("zzzzzz")).unwrap_err().to_string();
        assert!(err.contains("help with no 'about'"), "unexpected: {err}");
    }
}
