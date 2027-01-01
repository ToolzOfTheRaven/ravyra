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
    let error = store.run(
        &json!({"tool": "draw", "action": "rect", "x": 1, "y": 1, "w": 2, "h": 2, "color": "red"}),
    );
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
    assert!(undone.text.contains("undid 1 edit"));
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
    let error = store
        .run(&json!({
            "action": "batch",
            "ops": [
                {"action": "rect", "x": 1, "y": 1, "w": 4, "h": 4, "filled": true, "color": "red"},
                {"action": "circle", "x": 2, "y": 2}
            ]
        }))
        .unwrap_err()
        .to_string();
    assert!(error.contains("rolled back at op 2"), "{error}");
    assert_eq!(store.canvas.as_ref().unwrap().data, before);
}

#[test]
fn state_persists_and_reloads() {
    let mut store = store();
    let path = store.state_path.clone();
    let workdir = store.workdir.clone();
    store
        .run(&json!({
            "action": "batch",
            "ops": [
                {"action": "new", "width": 32, "height": 32, "background": "#101018"},
                {"action": "palette_preset", "preset": "db16"},
                {"action": "rect", "x": 2, "y": 2, "w": 8, "h": 8, "filled": true, "color": "c6"},
                {"action": "symmetry", "mode": "xy"}
            ]
        }))
        .unwrap();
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
        .run(&json!({"action": "adjust", "x": 10, "y": 10, "w": 20, "h": 20, "brightness": -50}))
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

/// An op that cannot change a pixel must fail rather than report success
/// (ToDo P2-1). `opacity: 0` skips every pixel in `composite_at`, so the old
/// behavior burned an op slot and told the caller the picture had changed.
#[test]
fn an_op_that_cannot_paint_a_pixel_fails_instead_of_reporting_success() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 16, "height": 16, "background": "#ffffff"}))
        .unwrap();

    let err = store
        .run(&json!({
            "action": "rect", "x": 0, "y": 0, "w": 8, "h": 8, "color": "red", "opacity": 0
        }))
        .expect_err("zero opacity paints nothing and must not succeed");
    assert!(
        err.to_string().contains("paints nothing"),
        "the error must name the cause: {err}"
    );

    // The same canvas still paints once the opacity is real, so the guard is
    // about the op, not about the canvas being wedged.
    store
        .run(&json!({
            "action": "rect", "x": 0, "y": 0, "w": 8, "h": 8, "color": "red", "opacity": 0.5
        }))
        .expect("a real opacity still paints");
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

#[test]
fn help_action_serves_catalogue_and_single_entry() {
    let mut store = store();
    let all = store.run(&json!({"action": "help"})).unwrap();
    assert!(all.text.contains("gradient"));
    assert!(all.text.contains("batch"));

    let one = store
        .run(&json!({"action": "help", "about": "gradient"}))
        .unwrap();
    assert!(one.text.contains("gradient"));

    assert!(
        store
            .run(&json!({"action": "help", "about": "nope"}))
            .is_err()
    );
}

#[test]
fn undo_and_redo_honour_the_steps_parameter() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 16, "height": 16}))
        .unwrap();
    for color in ["red", "green", "blue"] {
        store
            .run(&json!({"action": "rect", "x": 0, "y": 0, "w": 4, "h": 4, "filled": true, "color": color}))
            .unwrap();
    }
    assert_eq!(store.undo.len(), 3);

    let undone = store.run(&json!({"action": "undo", "steps": 2})).unwrap();
    assert!(undone.text.contains("undid 2 edit(s)"));
    assert_eq!(store.undo.len(), 1);
    assert_eq!(store.redo.len(), 2);

    let redone = store.run(&json!({"action": "redo", "steps": 1})).unwrap();
    assert!(redone.text.contains("redid 1 edit(s)"));
    assert_eq!(store.redo.len(), 1);
    assert_eq!(store.undo.len(), 2);

    // Asking for more than the stack holds steps back what exists and says so.
    let capped = store.run(&json!({"action": "undo", "steps": 5})).unwrap();
    assert!(capped.text.contains("only 2 available"));
    assert_eq!(store.undo.len(), 0);

    assert!(store.run(&json!({"action": "undo", "steps": 0})).is_err());
    assert!(store.run(&json!({"action": "undo", "steps": 1.5})).is_err());
}

#[test]
fn view_returns_ascii_preview_for_text_only_models() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 32, "height": 32, "background": "#101018"}))
        .unwrap();
    store
        .run(&json!({"action": "circle", "x": 16, "y": 16, "radius": 8, "filled": true, "color": "red"}))
        .unwrap();

    let text_only = store
        .run_for_model(&json!({"action": "view"}), false)
        .unwrap();
    assert!(text_only.text.contains("ASCII preview"));
    assert_eq!(text_only.details["mode"], "ascii");
    assert!(text_only.image.is_none());

    let vision = store
        .run_for_model(&json!({"action": "view"}), true)
        .unwrap();
    assert!(vision.image.is_some());
    assert_eq!(vision.details["mode"], "png");
}

/// `circle` positions itself with `x`/`y`/`radius`, so reading `x`/`y`/`w`/`h`
/// for the backdrop gate fell through to whole-canvas defaults. The shape was
/// promoted into the backdrop, and `erase` then restored the very circle it was
/// meant to remove — reporting `ok` and a real pixel count while changing
/// nothing visible.
#[test]
fn a_curved_shape_does_not_become_the_backdrop() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 64, "height": 64, "background": "#101020"}))
        .unwrap();
    store
        .run(&json!({
            "action": "circle", "x": 32, "y": 32, "radius": 14,
            "filled": true, "color": "red"
        }))
        .unwrap();
    let background = [0x10u8, 0x10, 0x20, 0xff];
    let painted = store.canvas.as_ref().unwrap().get_pixel(32, 32).unwrap();
    assert_ne!(painted, background, "the circle must be painted first");
    let out = store
        .run(&json!({"action": "erase", "x": 24, "y": 24, "w": 16, "h": 16}))
        .unwrap();
    assert_eq!(
        store.canvas.as_ref().unwrap().get_pixel(32, 32),
        Some([0x10u8, 0x10, 0x20, 0xff]),
        "erase must remove the circle, not restore it: {}",
        out.text
    );
    assert_eq!(out.details["unchanged"], false, "{}", out.text);
}

/// The same gate reached every op that does not declare `x`/`y`/`w`/`h`.
#[test]
fn every_shape_without_a_region_stays_out_of_the_backdrop() {
    for (label, op) in [
        (
            "ellipse",
            json!({
                "action": "ellipse", "x": 32, "y": 32, "rx": 16, "ry": 10,
                "filled": true, "color": "red"
            }),
        ),
        (
            "polygon",
            json!({
                "action": "polygon", "points": [[24, 24], [40, 24], [40, 40], [24, 40]],
                "filled": true, "color": "red"
            }),
        ),
    ] {
        let mut store = store();
        store
            .run(&json!({"action": "new", "width": 64, "height": 64, "background": "#101020"}))
            .unwrap();
        store.run(&op).unwrap_or_else(|e| panic!("{label}: {e}"));
        let out = store
            .run(&json!({"action": "erase", "x": 24, "y": 24, "w": 16, "h": 16}))
            .unwrap();
        assert_eq!(
            store.canvas.as_ref().unwrap().get_pixel(32, 32),
            Some([0x10u8, 0x10, 0x20, 0xff]),
            "{label} erase left the shape behind: {}",
            out.text
        );
    }
}

/// The gate must not over-narrow: a full-canvas opaque rect is still the
/// backdrop, which is what lets `erase` restore real artwork.
#[test]
fn a_full_canvas_rect_still_establishes_the_backdrop() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 32, "height": 32, "background": "#101020"}))
        .unwrap();
    store
        .run(&json!({
            "action": "rect", "x": 0, "y": 0, "w": 32, "h": 32,
            "filled": true, "color": "#2b2050"
        }))
        .unwrap();
    store
        .run(&json!({"action": "rect", "x": 8, "y": 8, "w": 8, "h": 8, "color": "red"}))
        .unwrap();
    let out = store
        .run(&json!({"action": "erase", "x": 8, "y": 8, "w": 8, "h": 8}))
        .unwrap();
    assert!(out.text.contains("backdrop"), "{}", out.text);
    assert_eq!(
        store.canvas.as_ref().unwrap().get_pixel(12, 12),
        Some([0x2bu8, 0x20, 0x50, 0xff])
    );
    assert_eq!(out.details["unchanged"], false, "{}", out.text);
}

/// A region truncated at the canvas edge used to report only the clamped size,
/// so a 120-wide gradient asked for at x=160 on a 256-wide canvas read as if 96
/// had been requested. The receipt has to name the trim.
#[test]
fn a_clamped_region_names_the_trim() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 256, "height": 256}))
        .unwrap();
    let out = store
        .run(&json!({
            "action": "gradient", "direction": "horizontal",
            "x": 160, "y": 0, "w": 120, "h": 64,
            "color": "#ff0000", "color2": "#0000ff"
        }))
        .unwrap();
    assert!(out.text.contains("WARNING"), "{}", out.text);
    assert!(out.text.contains("clamped"), "{}", out.text);
    // The trim is reported against the request, not silently absorbed.
    assert!(out.text.contains("160"), "{}", out.text);
    assert!(out.text.contains("120"), "{}", out.text);

    // A region that fits is not flagged.
    let fits = store
        .run(&json!({
            "action": "gradient", "direction": "horizontal",
            "x": 8, "y": 8, "w": 32, "h": 32,
            "color": "#ff0000", "color2": "#0000ff"
        }))
        .unwrap();
    assert!(!fits.text.contains("WARNING"), "{}", fits.text);
}

/// `falloff` rejection at the rim equalled `falloff` exactly, so 0.15 kept 85%
/// of its rim dots: no gradient, just grain that read as dirt on the lens.
/// The low end is amplified now, so even a gentle falloff thins visibly.
#[test]
fn a_low_falloff_thins_the_rim_instead_of_reading_as_grain() {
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
    let flat = ring_pixels(0.0);
    let gentle = ring_pixels(0.15);
    let mid = ring_pixels(0.5);
    let soft = ring_pixels(1.0);
    assert!(flat > 0, "the flat brush painted nothing at all");
    // The property D5 is about: each value thins further than the one before.
    // A fixed "half the rim" threshold cannot hold, because `spray`'s
    // oversample deliberately cancels thinning so overall density stays put.
    assert!(gentle < flat, "0.15 must thin vs flat: {gentle} vs {flat}");
    assert!(mid < gentle, "0.5 must thin past 0.15: {mid} vs {gentle}");
    assert!(soft < mid, "1.0 must thin furthest: {soft} vs {mid}");
}

/// A no-op erase must say so rather than report success over unchanged pixels.
#[test]
fn an_erase_that_changes_nothing_says_so() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 32, "height": 32, "background": "#101020"}))
        .unwrap();
    // Nothing painted here, so restoring the backdrop cannot change a pixel.
    let out = store
        .run(&json!({"action": "erase", "x": 4, "y": 4, "w": 8, "h": 8}))
        .unwrap();
    assert_eq!(out.details["unchanged"], true, "{}", out.text);
    assert!(out.text.contains("WARNING"), "{}", out.text);
}

/// The audit's exact D1 repro: one batch, circle then round_rect, each erased.
/// Both must now punch a hole. The circle used to survive because it declares no
/// `x`/`y`/`w`/`h`, so the backdrop coverage gate defaulted to "whole canvas"
/// and baked the circle into the very backdrop erase restores from.
#[test]
fn the_audit_repro_erases_a_circle_and_a_round_rect_alike() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 256, "height": 256, "background": "#000000"}))
        .unwrap();
    store
        .run(&json!({
            "action": "batch",
            "ops": [
                {"action": "circle", "cx": 70, "cy": 70, "radius": 50,
                 "color": "#ffffff", "filled": true},
                {"action": "erase", "x": 55, "y": 55, "w": 30, "h": 30},
                {"action": "round_rect", "x": 20, "y": 150, "w": 80, "h": 80,
                 "radius": 20, "color": "#ffffff", "filled": true},
                {"action": "erase", "x": 45, "y": 175, "w": 30, "h": 30}
            ]
        }))
        .unwrap();
    let background = [0u8, 0, 0, 255];
    let canvas = store.canvas.as_ref().unwrap();
    // (70,70) is the circle centre, inside the erased 30x30 window.
    assert_eq!(
        canvas.get_pixel(70, 70),
        Some(background),
        "the circle must be erased, not restored from a backdrop holding it"
    );
    // (60,190) is inside the round_rect's erased window.
    assert_eq!(
        canvas.get_pixel(60, 190),
        Some(background),
        "the round_rect must still erase cleanly"
    );
    // The subjects survive outside the holes: erase cut a hole, it did not
    // delete the whole shape.
    assert_ne!(canvas.get_pixel(70, 30), Some(background));
    assert_ne!(canvas.get_pixel(30, 160), Some(background));
}

/// S1: `begin_paint` wrote per-op paint settings straight onto the canvas and
/// never restored them, so a rect drawn at 50% left the canvas at 50% and every
/// later op came out washed out while its receipt still named the requested
/// color. Nothing errored, so the only way to catch it was `pick`.
#[test]
fn per_op_paint_settings_do_not_leak_into_later_ops() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 64, "height": 64, "background": "#000000"}))
        .unwrap();
    store
        .run(&json!({
            "action": "rect", "x": 4, "y": 4, "w": 8, "h": 8,
            "color": "#ffffff", "opacity": 0.5
        }))
        .unwrap();
    let faded = store.canvas.as_ref().unwrap().get_pixel(6, 6).unwrap();
    assert!(
        faded[0] < 255,
        "the 50% rect should not be pure white: {faded:?}"
    );

    // Same spot, no opacity: must be opaque, not still carrying the 50%.
    store
        .run(&json!({
            "action": "rect", "x": 4, "y": 4, "w": 8, "h": 8, "color": "#ffffff"
        }))
        .unwrap();
    let solid = store.canvas.as_ref().unwrap().get_pixel(6, 6).unwrap();
    assert_eq!(solid[0], 255, "the second rect must be opaque: {solid:?}");
    assert_eq!(store.canvas.as_ref().unwrap().opacity, 1.0);
}

/// S6: the report read identical *pixel counts* as proof the per-op antialias
/// flag was ignored, but counts cannot see alpha — a hard edge and an
/// antialiased one cover the same pixels at different opacity.
///
/// The probe that works is the *intermediate* colors a soft rim produces, not
/// partial alpha: source-over onto an opaque backdrop stays opaque, so alpha
/// never drops below 255 whatever the coverage. Each variant gets a *fresh*
/// canvas, because drawing the soft circle over the hard one proves nothing —
/// white composited over opaque white is white at any coverage.
#[test]
fn per_op_antialias_changes_the_render_and_does_not_stick() {
    // Backdrop is #000000 and the paint is #ffffff, so a red channel that is
    // neither is a partially covered edge pixel.
    let soft_rim = |data: &[u8]| {
        data.as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] != 0 && px[0] != 255)
            .count()
    };
    let render = |antialias: bool| {
        let mut painted = store();
        painted
            .run(&json!({
                "action": "new", "width": 64, "height": 64, "background": "#000000"
            }))
            .unwrap();
        painted
            .run(&json!({
                "action": "circle", "cx": 32, "cy": 32, "radius": 12,
                "color": "#ffffff", "antialias": antialias
            }))
            .unwrap();
        painted
    };

    assert_eq!(
        soft_rim(&render(false).canvas.as_ref().unwrap().data),
        0,
        "antialias=false must paint only pure color or nothing"
    );
    assert!(
        soft_rim(&render(true).canvas.as_ref().unwrap().data) > 0,
        "antialias=true must leave a soft rim of partial coverage"
    );

    // The per-op flag dies with its op: a canvas set to hard stays hard.
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 64, "height": 64, "background": "#000000"}))
        .unwrap();
    store
        .run(&json!({"action": "settings", "antialias": false}))
        .unwrap();
    store
        .run(&json!({
            "action": "circle", "cx": 32, "cy": 32, "radius": 12,
            "color": "#ffffff", "antialias": true
        }))
        .unwrap();
    assert!(
        !store.canvas.as_ref().unwrap().antialias,
        "the per-op antialias must be restored, not left on the canvas"
    );
}

/// S2: a shape drawn entirely off-canvas returned `0px` with an ordinary
/// success receipt, which reads as "drawn but invisible" rather than "not drawn".
#[test]
fn a_shape_drawn_off_canvas_says_it_painted_nothing() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 32, "height": 32}))
        .unwrap();
    let outside = store
        .run(&json!({
            "action": "circle", "cx": 500, "cy": 500, "radius": 8, "color": "#ff0000"
        }))
        .unwrap();
    assert_eq!(outside.details["painted"], 0);
    assert!(outside.text.contains("WARNING"), "{}", outside.text);
    assert!(outside.details["warning"].is_string());

    let inside = store
        .run(&json!({
            "action": "circle", "cx": 16, "cy": 16, "radius": 8, "color": "#ff0000"
        }))
        .unwrap();
    assert!(!inside.text.contains("WARNING"), "{}", inside.text);
}

/// S3: `shadow`'s x/y are the OFFSET the shadow falls by, and shadowing an
/// empty canvas has nothing to cast from. Both used to report a bare `0px`.
#[test]
fn shadow_explains_an_empty_cast_and_its_offset() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 64, "height": 64, "background": "#101018"}))
        .unwrap();
    let empty = store
        .run(&json!({"action": "shadow", "x": 3, "y": 3}))
        .unwrap();
    assert_eq!(empty.details["painted"], 0);
    assert!(empty.text.contains("WARNING"), "{}", empty.text);
    assert!(empty.text.contains("cast"), "{}", empty.text);

    // Region keys shadow does not take have to be named, not dropped.
    let region = store
        .run(&json!({"action": "shadow", "x": 3, "y": 3, "w": 10, "h": 10}))
        .unwrap();
    assert!(region.text.contains("ignored w/h"), "{}", region.text);

    // With a subject on the canvas it casts, and stays quiet.
    store
        .run(&json!({
            "action": "rect", "x": 10, "y": 10, "w": 20, "h": 20, "color": "#ffffff"
        }))
        .unwrap();
    let cast = store
        .run(&json!({"action": "shadow", "x": 3, "y": 3}))
        .unwrap();
    assert!(
        cast.details["painted"].as_i64().unwrap_or(0) > 0,
        "{}",
        cast.text
    );
    assert!(!cast.text.contains("WARNING"), "{}", cast.text);
}

/// S4: a flat backdrop is a valid PNG and a useless file. `save` reported a
/// clean success over one, hiding that no earlier op changed a pixel.
#[test]
fn saving_an_untouched_canvas_warns() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 32, "height": 32}))
        .unwrap();
    let empty = store
        .run(&json!({"action": "save", "path": "empty.png"}))
        .unwrap();
    assert_eq!(empty.details["empty"], true, "{}", empty.text);
    assert!(empty.text.contains("WARNING"), "{}", empty.text);

    store
        .run(&json!({
            "action": "rect", "x": 2, "y": 2, "w": 8, "h": 8, "color": "#ff0000"
        }))
        .unwrap();
    let drawn = store
        .run(&json!({"action": "save", "path": "drawn.png"}))
        .unwrap();
    assert_eq!(drawn.details["empty"], false, "{}", drawn.text);
    assert!(!drawn.text.contains("WARNING"), "{}", drawn.text);
}

/// S5: `act_batch` kept only `output.text.lines().next()`, so `pick` inside a
/// batch returned the first sample and silently dropped the rest — while the
/// same call standalone reported all of them.
#[test]
fn batch_keeps_every_sample_a_pick_returned() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 32, "height": 32}))
        .unwrap();
    store
        .run(&json!({
            "action": "rect", "x": 0, "y": 0, "w": 32, "h": 32, "color": "#ff0000"
        }))
        .unwrap();
    let out = store
        .run(&json!({"action": "batch", "ops": [
            {"action": "pick", "points": [[1, 1], [2, 2], [3, 3]]},
            {"action": "pick", "points": [[4, 4], [5, 5]]},
        ]}))
        .unwrap();
    // The *last* point of each op is what the truncation used to eat.
    // `pick` prints `pick (x,y) = #rrggbb` — no space after the comma.
    for point in ["(3,3)", "(5,5)"] {
        assert!(
            out.text.contains(point),
            "batch dropped {point} from:\n{}",
            out.text
        );
    }
}

/// S7: an overflowing label was cut at the canvas edge and still reported
/// success; the truncation was only discoverable afterwards via `status`.
/// S9 rides along: the font is uppercase-only, so lowercase input renders as
/// capitals rather than reporting an unknown glyph.
#[test]
fn text_reports_overflow_and_the_uppercase_only_font() {
    let mut store = store();
    store
        .run(&json!({"action": "new", "width": 128, "height": 128}))
        .unwrap();
    let cut = store
        .run(&json!({
            "action": "text", "x": 2, "y": 100, "color": "#000000", "scale": 3,
            "text": "WIDE TEXT THAT OVERFLOWS"
        }))
        .unwrap();
    assert_eq!(cut.details["overflow"], true, "{}", cut.text);
    assert!(cut.text.contains("WARNING"), "{}", cut.text);

    let fits = store
        .run(&json!({
            "action": "text", "x": 2, "y": 2, "color": "#000000", "scale": 3, "text": "HI"
        }))
        .unwrap();
    assert_eq!(fits.details["overflow"], false, "{}", fits.text);
    assert!(!fits.text.contains("WARNING"), "{}", fits.text);

    // Short on purpose: the case note is what is under test here. A long
    // lowercase string overflows a 128px canvas at scale 3, which is true but
    // says nothing about the font.
    let lower = store
        .run(&json!({
            "action": "text", "x": 2, "y": 40, "color": "#000000", "scale": 3,
            "text": "abc"
        }))
        .unwrap();
    assert!(lower.text.contains("uppercase-only"), "{}", lower.text);
    assert_eq!(lower.details["overflow"], false, "{}", lower.text);
}
