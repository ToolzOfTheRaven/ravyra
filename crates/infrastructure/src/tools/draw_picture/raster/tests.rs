use super::*;

fn canvas() -> Canvas {
    Canvas::new(32, 16, DEFAULT_BACKGROUND).unwrap()
}

#[test]
fn rle_round_trips_a_solid_canvas() {
    let mut canvas = canvas();
    canvas.set_palette("red", "#ff0000").unwrap();
    canvas.fill_rect(2.0, 2.0, 4.0, 3.0, [255, 0, 0, 255], true, 1.0);
    let runs = encode_rle(&canvas.data);
    let mut restored = Canvas::new(32, 16, DEFAULT_BACKGROUND).unwrap();
    decode_rle(&runs, 32 * 16, &mut restored.data).unwrap();
    assert_eq!(restored.data, canvas.data);
    assert!(runs.len() * 4 <= canvas.data.len());
}

#[test]
fn png_has_valid_signature_and_ihdr_dimensions() {
    let rgba = [1u8, 2, 3, 255].repeat(64);
    let bytes = encode_png(8, 8, &rgba).unwrap();
    assert_eq!(
        &bytes[..8],
        &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]
    );
    assert_eq!(
        u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]),
        8
    );
    assert_eq!(&bytes[12..16], b"IHDR");
}

#[test]
fn symmetry_and_blending_apply_to_every_pixel() {
    let mut canvas = canvas();
    canvas.symmetry = Symmetry::Xy;
    canvas.set_pixel(0.0, 0.0, [255, 0, 0, 255], 1.0);
    assert_eq!(canvas.get_pixel(31, 0), Some([255, 0, 0, 255]));
    assert_eq!(canvas.get_pixel(0, 15), Some([255, 0, 0, 255]));
    assert_eq!(canvas.get_pixel(31, 15), Some([255, 0, 0, 255]));
    canvas.symmetry = Symmetry::Off;
    canvas.blend = BlendMode::Normal;
    canvas.set_pixel(5.0, 5.0, [255, 0, 0, 128], 1.0);
    let pixel = canvas.get_pixel(5, 5).unwrap();
    // Source-over onto the opaque background: the red channel blends in
    // (~50% of 255 over the dark bg) while the result stays opaque.
    assert!(pixel[0] > 100, "red blended in: {pixel:?}");
    assert!(
        pixel[1] < 60 && pixel[2] < 60,
        "green/blue stay low: {pixel:?}"
    );
    assert_eq!(pixel[3], 255, "opaque background keeps the pixel opaque");
}

#[test]
fn flood_fill_respects_tolerance_and_reports_empty_regions() {
    let mut canvas = canvas();
    canvas.fill_rect(0.0, 0.0, 8.0, 8.0, [255, 0, 0, 255], true, 1.0);
    assert_eq!(
        canvas
            .flood_fill(2.0, 2.0, [0, 0, 255, 255], 0.0, false)
            .unwrap(),
        64
    );
    assert!(
        canvas
            .flood_fill(2.0, 2.0, [0, 0, 255, 255], 0.0, false)
            .is_err()
    );
    assert!(
        canvas
            .flood_fill(100.0, 2.0, [0, 0, 255, 255], 0.0, false)
            .is_err()
    );
}

#[test]
fn preview_marks_filled_pixels_and_lists_their_colors() {
    let mut canvas = canvas();
    canvas.fill_rect(0.0, 0.0, 16.0, 8.0, [255, 0, 0, 255], true, 1.0);
    let (text, legend) = render_ascii_preview(&canvas, 16);
    assert!(text.lines().count() >= 1);
    assert!(text.contains('0'));
    assert!(legend.contains("#ff0000"));
}

#[test]
fn rotate_90_swaps_dimensions_and_keeps_pixels() {
    let mut canvas = canvas();
    canvas.set_pixel(0.0, 0.0, [255, 0, 0, 255], 1.0);
    let rotated = rotate_canvas(&canvas, 1);
    assert_eq!((rotated.width, rotated.height), (16, 32));
    assert_eq!(rotated.get_pixel(15, 0), Some([255, 0, 0, 255]));
    canvas.set_pixel(0.0, 0.0, [0, 0, 255, 255], 1.0);
    let rotated = rotate_canvas(&canvas, 1);
    assert_eq!(rotated.get_pixel(15, 0), Some([0, 0, 255, 255]));
}

/// A radial glow must reach its end color at the region edge, not stop at
/// ~71% and leave a square. This is the bug that made a glow-to-transparent
/// gradient show a hard box edge.
#[test]
fn radial_gradient_reaches_the_end_color_at_the_edge() {
    let mut canvas = Canvas::new(32, 32, [0, 0, 0, 255]).unwrap();
    let rect = Rect {
        x: 0,
        y: 0,
        w: 32,
        h: 32,
    };
    paint_gradient(
        &mut canvas,
        rect,
        [255, 255, 255, 255],
        [0, 0, 0, 255],
        "radial",
        None,
    );
    // Center is the start color. The edge column is a pixel *center* at
    // t~0.97, so it lands near — but not exactly on — the end color. What
    // matters is that it is far past the 0.71 the corner radius used to stop
    // at, which is what produced the visible square edge.
    assert!(canvas.get_pixel(16, 16).unwrap()[0] > 200);
    let edge = canvas.get_pixel(31, 16).unwrap()[0] as f64;
    assert!(edge < 16.0, "edge did not fade to the end color: {edge}");
}
