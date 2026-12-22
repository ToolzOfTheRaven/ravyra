//! The `view_image` tool: show an image file to the model.
//!
//! `read` refuses binaries, so an image on disk is invisible to the agent
//! unless the user pastes it into the chat. This closes that gap: it decodes a
//! PNG/JPEG/GIF/WebP from the workdir, normalizes it to RGBA PNG, and returns
//! it through the same `image` payload channel `draw_picture::view` uses —
//! which `agent::tool_result_message` turns into an `image_url` part.
//!
//! The tool is only *advertised* when the configured model is image-capable
//! (`ToolContext::image_support`), so a text-only model never sees a tool it
//! cannot use. Calls that still arrive anyway fail with the reason and the
//! setting that would enable it, instead of silently dropping the image.

use anyhow::{Context, Result};
use base64::Engine as _;
use image::GenericImageView as _;
use serde_json::{json, Value};
use std::path::Path;

use super::ToolContext;

/// Same ceiling as user-attached images (`agent::MAX_IMAGE_BYTES`): a vision
/// request that large degrades retrieval anyway, and base64 inflates it 4/3.
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

/// Longest edge kept when downscaling for the model. Vision encoders tile the
/// image, so a 6000px screenshot costs a fortune and adds no signal.
///
/// Shared: user-attached images go through [`downscale_for_vision`] with the
/// same bound, so an image the agent looks at and an image the user pasted
/// arrive with the same amount of detail. One number, one policy.
pub const MAX_EDGE: u32 = 1568;

/// Ceiling on decoded pixel data, checked against the dimensions the decoder
/// reports *before* any pixels are allocated. The byte cap above only bounds
/// the compressed file, which says nothing about the buffer a small PNG can
/// expand into: a few hundred KB can describe 40000x40000 and 6.4GB of RGBA.
const MAX_DECODED_BYTES: u64 = 64 * 1024 * 1024;

/// Strict per-edge decode limit. The edge bound alone does not cap memory
/// (32768x32768 RGBA is 4GiB), so `MAX_DECODED_BYTES` is checked against the
/// dimensions the decoder reports, and `max_alloc` bounds the spend.
const MAX_DECODE_DIMENSION: u32 = 32768;

/// Show one image file from the workdir as a vision input.
pub fn run(ctx: &mut ToolContext, call: &Value) -> Result<Value> {
    if !ctx.image_support() {
        return Err(no_vision_error());
    }
    let path = ctx.resolve_path(call)?;
    let max_edge = max_edge_param(call)?;
    let loaded = load_image(&path)?;

    // Downscale only for genuinely oversized images: resampling a small PNG
    // would blur it for no benefit, and the model may need the fine detail.
    let (png, width, height, rescaled_from) = if needs_resize(loaded.width, loaded.height, max_edge)
    {
        let (width, height) = fit_inside(loaded.width, loaded.height, max_edge);
        let rgba = image::imageops::resize(
            &loaded.rgba,
            width,
            height,
            image::imageops::FilterType::Lanczos3,
        );
        (
            encode_rgba(width, height, &rgba)?,
            width,
            height,
            Some((loaded.width, loaded.height)),
        )
    } else {
        (
            encode_rgba(loaded.width, loaded.height, &loaded.rgba)?,
            loaded.width,
            loaded.height,
            None,
        )
    };

    let details = json!({
        "path": path.to_string_lossy(),
        "format": loaded.format,
        "width": width,
        "height": height,
        "bytes": png.len(),
        // Source dimensions whenever a resample happened, so a consumer can
        // tell "1568 because the original was 4000" from "1568 because it
        // already was 1568" without parsing the text receipt.
        "rescaled_from": rescaled_from.map(|(w, h)| json!([w, h])),
    });
    // The receipt states the source size whenever a resample happened, so the
    // model knows detail was dropped and can ask for a larger max_edge (P8).
    let text = match rescaled_from {
        Some((src_w, src_h)) => format!(
            "{} {}x{} -> {}x{} (max edge {max_edge}) {} — {} bytes, attached as PNG",
            loaded.format.to_uppercase(),
            src_w,
            src_h,
            width,
            height,
            path.display(),
            png.len()
        ),
        None => format!(
            "{} {}x{} {} — {} bytes, attached as PNG",
            loaded.format.to_uppercase(),
            width,
            height,
            path.display(),
            png.len()
        ),
    };
    Ok(json!({
        "ok": true,
        "output": text,
        "details": details,
        "image": base64::engine::general_purpose::STANDARD.encode(png),
    }))
}

/// Why the tool is unavailable, plus the one setting that changes it (P3/P6).
fn no_vision_error() -> anyhow::Error {
    anyhow::anyhow!(
        "view_image is unavailable: the current model is not image-capable, so an attached image would be dropped before it reaches the model. Set the vision setting to 'on' (or switch to a vision-capable model) to enable it. To inspect an image without vision, use bash (`file`, `identify` from ImageMagick, or `exiftool`)."
    )
}

/// Validate the optional `max_edge` parameter before any work happens (P4).
///
/// The range check runs on the full `u64`, not on a `u32` cast of it: casting
/// first would let a value like 4294967360 wrap to 64 and sail through the
/// `64..=MAX_EDGE` bound.
fn max_edge_param(call: &Value) -> Result<u32> {
    match call.get("max_edge") {
        None | Some(Value::Null) => Ok(MAX_EDGE),
        Some(value) => {
            let edge = value.as_u64().with_context(|| {
                format!(
                    "'max_edge' must be an integer between 64 and {MAX_EDGE} (got {})",
                    value
                )
            })?;
            anyhow::ensure!(
                (64..=MAX_EDGE as u64).contains(&edge),
                "'max_edge' must be between 64 and {MAX_EDGE} (got {edge}) — smaller values save vision tokens but lose detail"
            );
            Ok(edge as u32)
        }
    }
}

/// A decoded image, normalized to 8-bit RGBA.
#[derive(Debug)]
struct DecodedImage {
    format: &'static str,
    width: u32,
    height: u32,
    rgba: image::RgbaImage,
}

/// Decode `path`, rejecting directories and non-images with a remedy.
fn load_image(path: &Path) -> Result<DecodedImage> {
    let meta = std::fs::metadata(path).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => anyhow::anyhow!(
            "{} does not exist. Find the real path with bash (`ls` or `find . -name '*.png'`), or create the image with `draw_picture`.",
            path.display()
        ),
        _ => anyhow::anyhow!("reading {}: {err}", path.display()),
    })?;
    if meta.is_dir() {
        anyhow::bail!(
            "{} is a directory, not an image. List it with bash (`ls {}`) and pass one image file.",
            path.display(),
            path.display()
        );
    }
    if meta.len() > MAX_IMAGE_BYTES {
        anyhow::bail!(
            "{} is {} bytes, above the {MAX_IMAGE_BYTES} byte ceiling. Downscale it with bash (`convert {} -resize 1568x small.png`) or view a smaller copy.",
            path.display(),
            meta.len(),
            path.display()
        );
    }
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    load_image_from_bytes_named(&bytes, &path.display().to_string())
}

/// Decode image bytes under the shared limits. `label` names the source in
/// error messages — a path for `view_image`, a file name for attachments.
///
/// Split out from `load_image` so the attachment path decodes with exactly the
/// same byte cap, dimension cap and format whitelist instead of a second copy
/// that can drift.
fn load_image_from_bytes_named(bytes: &[u8], label: &str) -> Result<DecodedImage> {
    // Sniff the format from the bytes, not the extension: a mislabeled `.png`
    // that is really a JPEG would otherwise fail deep inside a decoder.
    let format = image::guess_format(bytes).map_err(|err| {
        anyhow::anyhow!(
            "{label} is not a decodable image ({err}). Supported: PNG, JPEG, GIF, WebP. Check what it really is with bash (`file {label}`)."
        )
    })?;
    let format_name = match format {
        image::ImageFormat::Png => "png",
        image::ImageFormat::Jpeg => "jpeg",
        image::ImageFormat::Gif => "gif",
        image::ImageFormat::WebP => "webp",
        other => anyhow::bail!(
            "{label} uses {other:?}, which is not enabled in this build. Supported: PNG, JPEG, GIF, WebP."
        ),
    };

    // Decode under explicit limits. `load_from_memory` uses the decoder's
    // defaults, which bound nothing about the dimensions: a few hundred KB of
    // PNG can describe a huge canvas, and `max_alloc` is only a budget the
    // decoder spends down — it does not stop one oversized allocation. The
    // strict width/height checks are what actually fire before pixels are
    // allocated, so they carry the real protection.
    // `Limits` is `#[non_exhaustive]`, so every field is assigned individually:
    // neither a struct literal nor `..base` syntax is allowed outside the crate.
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    limits.max_image_width = Some(MAX_DECODE_DIMENSION);
    limits.max_image_height = Some(MAX_DECODE_DIMENSION);
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    reader.limits(limits);
    let decoded = reader
        .decode()
        .map_err(|err| decode_error_named(label, err))?;
    let (width, height) = decoded.dimensions();
    anyhow::ensure!(
        width > 0 && height > 0,
        "{label} decoded to an empty image ({width}x{height})"
    );
    // RGBA is the widest layout `to_rgba8` can produce, so this is the true
    // worst case for the buffer we are about to own.
    let decoded_bytes = u64::from(width)
        .saturating_mul(u64::from(height))
        .saturating_mul(4);
    anyhow::ensure!(
        decoded_bytes <= MAX_DECODED_BYTES,
        "{label} decodes to {width}x{height}, which is {decoded_bytes} bytes of RGBA — above the {MAX_DECODED_BYTES} byte decode ceiling. Downscale it first with bash (`convert {label} -resize 1568x small.png`) and view that."
    );
    let rgba = decoded.to_rgba8();
    Ok(DecodedImage {
        format: format_name,
        width,
        height,
        rgba,
    })
}

/// Turn a decode failure into a remedy. A limits rejection is a size problem,
/// not a corruption problem, so it gets its own wording instead of the generic
/// "not a decodable image" that would send the model hunting for the wrong fix.
fn decode_error_named(label: &str, err: image::ImageError) -> anyhow::Error {
    if matches!(err, image::ImageError::Limits(_)) {
        return anyhow::anyhow!(
            "{label} decodes to more than {MAX_DECODED_BYTES} bytes of pixel data. That is a size limit, not a corrupt file — downscale it with bash (`convert {label} -resize 1568x small.png`) and view the smaller copy."
        );
    }
    anyhow::anyhow!("decoding {label}: {err}. Check what it really is with bash (`file {label}`).")
}

/// True when either edge exceeds `max_edge`.
fn needs_resize(width: u32, height: u32, max_edge: u32) -> bool {
    width > max_edge || height > max_edge
}

/// Downscale an image so its longest edge fits [`MAX_EDGE`], returning the
/// PNG bytes plus the dimensions they describe.
///
/// This is the shared vision-boundary resize: `view_image` uses it for what
/// the agent opens, and the agent uses it for what the user attaches. Both
/// paths used to differ — attachments were base64-encoded at full size, so a
/// 6000px screenshot cost the server a fortune in vision tokens and could be
/// rejected outright by its own tile limits, while the same file opened with
/// `view_image` arrived at 1568px. Same image, two different amounts of detail.
///
/// Small images are returned **unchanged**: re-encoding a 200px PNG through
/// RGBA would blur fine detail the model may need, for no saving. Callers that
/// cannot decode the bytes (GIF, or anything the decoder refuses) keep the
/// original payload rather than failing the turn — a slightly oversized image
/// beats no image at all.
pub fn downscale_for_vision(bytes: &[u8]) -> Result<(Vec<u8>, &'static str, u32, u32)> {
    let decoded = load_image_from_bytes_named(bytes, "attached image")?;
    // Small enough to keep: hand back the original bytes, with the MIME they
    // actually are. Re-encoding through RGBA would blur detail for no saving,
    // and stamping "image/png" on untouched JPEG bytes would mislabel them.
    if !needs_resize(decoded.width, decoded.height, MAX_EDGE) {
        let mime = mime_of(decoded.format);
        return Ok((bytes.to_vec(), mime, decoded.width, decoded.height));
    }
    let (width, height) = fit_inside(decoded.width, decoded.height, MAX_EDGE);
    let rgba = image::imageops::resize(
        &decoded.rgba,
        width,
        height,
        image::imageops::FilterType::Lanczos3,
    );
    // Re-encoded output is always PNG, so the MIME follows the bytes we are
    // returning — not the file the bytes came from.
    Ok((
        encode_rgba(width, height, &rgba)?,
        "image/png",
        width,
        height,
    ))
}

/// Data-URI MIME for a decoded format name.
pub fn mime_of(format: &str) -> &'static str {
    match format {
        "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => "image/png",
    }
}

/// Scale `width`x`height` down so the longest edge fits `max_edge`, preserving
/// the aspect ratio. Never upscales, and never returns an edge above
/// `max_edge` (the long edge is floored, the short one rounded).
fn fit_inside(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let long = width.max(height) as f64;
    if long <= max_edge as f64 {
        return (width.max(1), height.max(1));
    }
    // Integer arithmetic, not floats. `dim * (max_edge / long)` in f64 can
    // land a hair *below* the intended value — 3000 * (1568/3000) is
    // 1567.9999…, so flooring the long edge yielded 1567 instead of 1568 and
    // silently lost a pixel of the bound. u64 math is exact here: the long
    // edge divides out to exactly `max_edge`, and only the short edge rounds.
    let long = long as u64;
    let bound = max_edge as u64;
    let scale = |dim: u32, round: bool| -> u32 {
        let dim = dim as u64;
        let value = if round {
            (dim * bound + long / 2) / long
        } else {
            (dim * bound) / long
        };
        (value as u32).clamp(1, max_edge)
    };
    if width >= height {
        (scale(width, false), scale(height, true))
    } else {
        (scale(height, true), scale(width, false))
    }
}

/// Encode RGBA pixels as a plain 8-bit PNG, reusing the studio's encoder.
fn encode_rgba(width: u32, height: u32, rgba: &image::RgbaImage) -> Result<Vec<u8>> {
    crate::tools::draw_picture::raster::encode_png(width as usize, height as usize, rgba.as_raw())
        .map_err(|err| anyhow::anyhow!("encoding PNG: {err}"))
}

/// Tool schema injected into the system prompt (P7: the description is the
/// whole interface).
pub fn schema() -> Value {
    json!({
        "tool": "view_image",
        "description": "Show an image file to yourself as a vision input — PNG, JPEG, GIF or WebP inside the working directory. Use it to actually look at a screenshot, a rendered UI, a sprite sheet, a generated PNG from `draw_picture` action=save, or any image the user points at. `read` refuses binaries, so this is the only way to see image bytes. The image is decoded, downscaled to a max edge of 1568px (override with max_edge, 64-1568) and attached; the reply carries format, dimensions and byte size. Paths are confined to the working directory and files above 8MB are refused with a downscale remedy. This tool only appears when the configured model is image-capable; if a call still fails that way, the vision setting is off. Example: {\"tool\": \"view_image\", \"file_path\": \"drawing.png\"}",
        "parameters": {
            "file_path": "string, required — image to show (relative paths resolve against the working directory)",
            "max_edge": "integer 64-1568, default 1568 — longest edge after downscaling; smaller saves vision tokens, larger is rejected"
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_tool_context;

    /// A tiny valid 2x1 RGBA PNG (red, blue), built by the studio encoder.
    fn sample_png() -> Vec<u8> {
        let rgba = vec![255, 0, 0, 255, 0, 0, 255, 255];
        crate::tools::draw_picture::raster::encode_png(2, 1, &rgba).unwrap()
    }

    /// A wide image the vision bound must shrink: 3000x500 RGBA.
    fn oversized_png() -> Vec<u8> {
        let (w, h) = (3000u32, 500u32);
        let pattern = [120u8, 140u8, 200u8, 255u8];
        let rgba: Vec<u8> = pattern
            .iter()
            .cycle()
            .take((w * h) as usize * 4)
            .copied()
            .collect();
        crate::tools::draw_picture::raster::encode_png(w as usize, h as usize, &rgba).unwrap()
    }

    /// Review m5: an oversized attachment must arrive at the shared vision
    /// bound, not at full size. Before this the attachment path base64-encoded
    /// the original bytes while `view_image` capped the long edge, so the same
    /// file reached the model at two resolutions.
    #[test]
    fn oversized_attachments_are_resized_to_the_shared_bound() {
        let (payload, mime, width, height) = downscale_for_vision(&oversized_png()).unwrap();
        assert_eq!((width, height), (1568, 261), "long edge fits the bound");
        assert_eq!(mime, "image/png", "re-encoded output is PNG");
        // The payload really is the smaller image, not the original bytes.
        let redecoded = image::load_from_memory(&payload).unwrap();
        assert_eq!(redecoded.dimensions(), (width, height));
    }

    /// A small attachment must be passed through untouched — re-encoding it
    /// through RGBA would blur detail the model may need, for no saving.
    #[test]
    fn small_attachments_pass_through_byte_identical() {
        let original = sample_png();
        let (payload, mime, width, height) = downscale_for_vision(&original).unwrap();
        assert_eq!(payload, original, "bytes are untouched");
        assert_eq!((width, height), (2, 1));
        assert_eq!(mime, "image/png");
    }

    /// Undecodable input must not fail the turn: the caller falls back to the
    /// original bytes and the sniffed MIME, so a GIF still reaches the model.
    #[test]
    fn undecodable_attachments_report_an_error_instead_of_panicking() {
        let err = downscale_for_vision(b"not an image at all")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("not a decodable image"),
            "says what is wrong: {err}"
        );
    }

    #[test]
    fn fit_inside_scales_the_long_edge_only() {
        assert_eq!(fit_inside(3136, 1568, 1568), (1568, 784));
        assert_eq!(fit_inside(1568, 1568, 1568), (1568, 1568));
        assert_eq!(fit_inside(800, 600, 1568), (800, 600));
        assert_eq!(fit_inside(4000, 100, 64), (64, 2));
    }

    #[test]
    fn needs_resize_only_triggers_above_the_max_edge() {
        assert!(needs_resize(2000, 10, 1568));
        assert!(needs_resize(10, 2000, 1568));
        assert!(!needs_resize(1568, 1568, 1568));
        assert!(!needs_resize(100, 100, 1568));
    }

    #[test]
    fn max_edge_param_defaults_and_validates() {
        assert_eq!(max_edge_param(&json!({})).unwrap(), 1568);
        assert_eq!(max_edge_param(&json!({"max_edge": 512})).unwrap(), 512);
        let err = max_edge_param(&json!({"max_edge": 10}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("between 64 and"), "names the range: {err}");
        let err = max_edge_param(&json!({"max_edge": 99999}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("between 64 and"), "names the range: {err}");
        let err = max_edge_param(&json!({"max_edge": "big"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("integer"), "names the type: {err}");
    }

    #[test]
    fn load_image_reads_format_and_dimensions() {
        let dir = std::env::temp_dir().join(format!("ravyra-vi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("a.png");
        std::fs::write(&png, sample_png()).unwrap();
        let decoded = load_image(&png).unwrap();
        assert_eq!(decoded.format, "png");
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(decoded.rgba.as_raw(), &[255, 0, 0, 255, 0, 0, 255, 255]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn load_image_rejects_missing_and_non_images_with_remedies() {
        let dir = std::env::temp_dir().join(format!("ravyra-vi-bad-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let err = load_image(&dir.join("nope.png")).unwrap_err().to_string();
        assert!(err.contains("does not exist"), "{err}");
        assert!(err.contains("draw_picture"), "names a remedy: {err}");

        std::fs::create_dir_all(dir.join("sub.png")).unwrap();
        let err = load_image(&dir.join("sub.png")).unwrap_err().to_string();
        assert!(err.contains("is a directory"), "{err}");

        // A mislabeled text file: sniffing must catch it, not the extension.
        std::fs::write(dir.join("fake.png"), b"not an image at all").unwrap();
        let err = load_image(&dir.join("fake.png")).unwrap_err().to_string();
        assert!(err.contains("not a decodable image"), "{err}");
        assert!(err.contains("file "), "names the bash remedy: {err}");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// The tool must be inert while vision is off, and say why (P6).
    #[test]
    fn refuses_without_image_support() {
        let (mut ctx, dir) = test_tool_context();
        assert!(!ctx.image_support());
        let err = run(&mut ctx, &json!({"file_path": "x.png"}))
            .unwrap_err()
            .to_string();
        assert!(err.contains("not image-capable"), "{err}");
        assert!(err.contains("vision"), "names the setting: {err}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn attaches_a_base64_png_when_vision_is_on() {
        let (mut ctx, dir) = test_tool_context();
        ctx.config.model_supports_images = true;
        std::fs::write(dir.join("a.png"), sample_png()).unwrap();
        let result = run(&mut ctx, &json!({"file_path": "a.png"})).unwrap();
        assert_eq!(result["ok"], json!(true));
        assert_eq!(result["details"]["format"], json!("png"));
        assert_eq!(result["details"]["width"], json!(2));
        let b64 = result["image"].as_str().expect("image payload");
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(b64)
            .unwrap();
        assert_eq!(&bytes[1..4], b"PNG", "payload is a PNG");
        std::fs::remove_dir_all(dir).ok();
    }

    /// An oversized image is downscaled, and the receipt says so (P5/P8).
    #[test]
    fn downscales_oversized_images_and_reports_it() {
        let (mut ctx, dir) = test_tool_context();
        ctx.config.model_supports_images = true;
        let rgba = vec![10u8; (1600 * 1600 * 4) as usize];
        let png = crate::tools::draw_picture::raster::encode_png(1600, 1600, &rgba).unwrap();
        std::fs::write(dir.join("big.png"), &png).unwrap();
        let result = run(&mut ctx, &json!({"file_path": "big.png"})).unwrap();
        assert_eq!(result["details"]["width"], json!(1568));
        assert_eq!(result["details"]["height"], json!(1568));
        assert!(
            result["output"].as_str().unwrap().contains("1600x1600"),
            "receipt names the source size: {}",
            result["output"]
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn schema_describes_routing_and_limits() {
        let schema = schema();
        let description = schema["description"].as_str().unwrap();
        assert!(description.contains("read"), "routes away from read");
        assert!(description.contains("1568"), "states the ceiling");
        assert!(schema["parameters"]["file_path"].is_string());
    }

    /// `max_edge` must be range-checked as a `u64`. Casting to `u32` first
    /// let values that wrap into the valid range through (regression).
    #[test]
    fn max_edge_rejects_values_that_wrap_on_a_u32_cast() {
        // 4294967296 + 64 wraps to 64, which a u32 cast would accept.
        let err = max_edge_param(&json!({"max_edge": 4294967360u64}))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("between 64 and"),
            "must reject, not wrap: {err}"
        );
        // The u32::MAX boundary and beyond are out of range too.
        assert!(max_edge_param(&json!({"max_edge": u64::from(u32::MAX)})).is_err());
        assert!(max_edge_param(&json!({"max_edge": 0})).is_err());
        // A float is not an integer, even a whole one.
        assert!(max_edge_param(&json!({"max_edge": 512.0})).is_err());
        // Valid values still work.
        assert_eq!(max_edge_param(&json!({"max_edge": 1568})).unwrap(), 1568);
        assert_eq!(max_edge_param(&json!({"max_edge": 64})).unwrap(), 64);
    }

    /// `fit_inside` must never return an edge above the limit — rounding the
    /// long edge up used to be able to slip one pixel past it (regression).
    #[test]
    fn fit_inside_never_exceeds_the_max_edge() {
        let cases = [
            (3136u32, 1568u32, 1568u32),
            (4000, 100, 64),
            (100, 4000, 64),
            (1569, 1, 1568),
            (1, 1569, 1568),
            (3000, 2999, 1568),
            (7, 7, 64), // smaller than the limit: never upscales
        ];
        for (w, h, edge) in cases {
            let (ow, oh) = fit_inside(w, h, edge);
            assert!(ow >= 1 && oh >= 1, "{w}x{h} -> {ow}x{oh} keeps both edges");
            if w > edge || h > edge {
                assert!(
                    ow <= edge && oh <= edge,
                    "{w}x{h} @ {edge} -> {ow}x{oh} must fit inside the limit"
                );
            }
            // The long edge is preserved exactly when no downscale is needed.
            if w <= edge && h <= edge {
                assert_eq!((ow, oh), (w, h), "{w}x{h} must not be resampled");
            }
        }
    }

    /// A PNG whose dimensions expand past the decode ceiling must be refused
    /// with a size remedy, not OOM the process (regression).
    #[test]
    fn refuses_images_wider_than_the_decode_limit() {
        let (mut ctx, dir) = test_tool_context();
        ctx.config.model_supports_images = true;
        // 40000px is past MAX_DECODE_DIMENSION. Building the pixels would need
        // gigabytes, so the header alone is enough to reach the dimension check:
        // the decoder validates dimensions before it reads any scanline.
        std::fs::write(dir.join("bomb.png"), png_header(40000, 40)).unwrap();
        let err = run(&mut ctx, &json!({"file_path": "bomb.png"}))
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("decode ceiling") || err.contains("downscale"),
            "must name the size limit and a remedy: {err}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    /// Minimal PNG signature + IHDR with the given dimensions. The IDAT is
    /// deliberately absent: the decoder must reject on dimensions before it
    /// reads any pixel data.
    fn png_header(width: u32, height: u32) -> Vec<u8> {
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        // A `Vec`, not an array literal: the element type of an array literal
        // is fixed by its first element, and mixing `[u8; 4]` with `[u8; 1]`
        // does not unify.
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.push(8); // bit depth
        ihdr.push(0); // color type: grayscale
        ihdr.push(0); // compression
        ihdr.push(0); // filter
        ihdr.push(0); // interlace
        out.extend_from_slice(&(ihdr.len() as u32).to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&ihdr);
        let crc = crc32(&[b"IHDR".to_vec(), ihdr].concat());
        out.extend_from_slice(&crc.to_be_bytes());
        out
    }

    /// CRC-32 (PNG's polynomial), needed for a header the decoder will validate.
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for byte in bytes {
            crc ^= *byte as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xedb8_8320 & mask);
            }
        }
        !crc
    }

    /// The receipt must expose the source dimensions programmatically, not only
    /// in prose (regression).
    #[test]
    fn details_report_the_source_dimensions_when_rescaled() {
        let (mut ctx, dir) = test_tool_context();
        ctx.config.model_supports_images = true;
        let rgba = vec![10u8; (1600 * 1600 * 4) as usize];
        let png = crate::tools::draw_picture::raster::encode_png(1600, 1600, &rgba).unwrap();
        std::fs::write(dir.join("big.png"), &png).unwrap();
        let result = run(&mut ctx, &json!({"file_path": "big.png"})).unwrap();
        assert_eq!(
            result["details"]["rescaled_from"],
            json!([1600, 1600]),
            "machine-readable source size"
        );

        // A small image is attached untouched, so the field stays null.
        let small = vec![5u8; (8 * 4 * 4) as usize];
        let png = crate::tools::draw_picture::raster::encode_png(8, 4, &small).unwrap();
        std::fs::write(dir.join("small.png"), &png).unwrap();
        let result = run(&mut ctx, &json!({"file_path": "small.png"})).unwrap();
        assert!(
            result["details"]["rescaled_from"].is_null(),
            "no resample means no source: {}",
            result["details"]
        );
        std::fs::remove_dir_all(dir).ok();
    }
}
