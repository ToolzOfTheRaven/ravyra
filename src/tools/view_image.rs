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
use serde_json::{json, Value};
use std::path::Path;

use super::ToolContext;

/// Same ceiling as user-attached images (`agent::MAX_IMAGE_BYTES`): a vision
/// request that large degrades retrieval anyway, and base64 inflates it 4/3.
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;

/// Longest edge kept when downscaling for the model. Vision encoders tile the
/// image, so a 6000px screenshot costs a fortune and adds no signal.
const MAX_EDGE: u32 = 1568;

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
fn max_edge_param(call: &Value) -> Result<u32> {
    match call.get("max_edge") {
        None | Some(Value::Null) => Ok(MAX_EDGE),
        Some(value) => {
            let edge = value.as_u64().with_context(|| {
                format!(
                    "'max_edge' must be an integer between 64 and {MAX_EDGE} (got {})",
                    value
                )
            })? as u32;
            anyhow::ensure!(
                (64..=MAX_EDGE).contains(&edge),
                "'max_edge' must be between 64 and {MAX_EDGE} (got {edge}) — smaller values save vision tokens but lose detail"
            );
            Ok(edge)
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

    // Sniff the format from the bytes, not the extension: a mislabeled `.png`
    // that is really a JPEG would otherwise fail deep inside a decoder.
    let format = image::guess_format(&bytes).map_err(|err| {
        anyhow::anyhow!(
            "{} is not a decodable image ({err}). Supported: PNG, JPEG, GIF, WebP. Check what it really is with bash (`file {}`).",
            path.display(),
            path.display()
        )
    })?;
    let format_name = match format {
        image::ImageFormat::Png => "png",
        image::ImageFormat::Jpeg => "jpeg",
        image::ImageFormat::Gif => "gif",
        image::ImageFormat::WebP => "webp",
        other => anyhow::bail!(
            "{} uses {other:?}, which is not enabled in this build. Supported: PNG, JPEG, GIF, WebP.",
            path.display()
        ),
    };

    let decoded = image::load_from_memory(&bytes)
        .map_err(|err| anyhow::anyhow!("decoding {}: {err}", path.display()))?
        .to_rgba8();
    let (width, height) = decoded.dimensions();
    anyhow::ensure!(
        width > 0 && height > 0,
        "{} decoded to an empty image ({width}x{height})",
        path.display()
    );
    Ok(DecodedImage {
        format: format_name,
        width,
        height,
        rgba: decoded,
    })
}

/// True when either edge exceeds `max_edge`.
fn needs_resize(width: u32, height: u32, max_edge: u32) -> bool {
    width > max_edge || height > max_edge
}

/// Largest integer scale keeping both edges within `max_edge`.
fn fit_inside(width: u32, height: u32, max_edge: u32) -> (u32, u32) {
    let scale = (max_edge as f64 / width.max(height) as f64).min(1.0);
    let scale = if scale >= 1.0 { 1.0 } else { scale };
    (
        (width as f64 * scale).round().max(1.0) as u32,
        (height as f64 * scale).round().max(1.0) as u32,
    )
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
        let dir = std::env::temp_dir().join(format!("pixy-vi-{}", std::process::id()));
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
        let dir = std::env::temp_dir().join(format!("pixy-vi-bad-{}", std::process::id()));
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
}

