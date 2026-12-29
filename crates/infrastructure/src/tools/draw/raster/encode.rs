//! RLE/PNG encoding, scaling, and ASCII/histogram previews.

use std::collections::HashMap;
use std::io::Write;

use anyhow::Result;
use flate2::{Compression, write::ZlibEncoder};

use super::super::color::{Rect, Rgba, clamp_int, clamp_rect, color_key};
use super::Canvas;

/// Encode runs as `[count, r, g, b, a, ...]`.
pub fn encode_rle(data: &[u8]) -> Vec<u64> {
    let mut flat = Vec::new();
    if data.is_empty() {
        return flat;
    }
    let mut run = 1u64;
    for i in (4..data.len()).step_by(4) {
        if data[i..i + 4] == data[i - 4..i] {
            run += 1;
            continue;
        }
        flat.extend_from_slice(&[
            run,
            data[i - 4] as u64,
            data[i - 3] as u64,
            data[i - 2] as u64,
            data[i - 1] as u64,
        ]);
        run = 1;
    }
    let last = data.len() - 4;
    flat.extend_from_slice(&[
        run,
        data[last] as u64,
        data[last + 1] as u64,
        data[last + 2] as u64,
        data[last + 3] as u64,
    ]);
    flat
}

/// Decode RLE runs into raw RGBA bytes, validating the run budget.
pub fn decode_rle(flat: &[u64], pixel_count: usize, out: &mut [u8]) -> Result<()> {
    let mut offset = 0usize;
    for run in flat.as_chunks::<5>().0 {
        let count = run[0] as usize;
        if count == 0 || offset + count > pixel_count || run[1..].iter().any(|v| *v > 255) {
            anyhow::bail!("corrupt RLE data: run length or color out of bounds");
        }
        for _ in 0..count {
            let base = offset * 4;
            for c in 0..4 {
                out[base + c] = run[c + 1] as u8;
            }
            offset += 1;
        }
    }
    if offset != pixel_count {
        anyhow::bail!("corrupt RLE data: pixel count mismatch");
    }
    Ok(())
}

/// CRC32 table, built once on first PNG write.
fn crc32(bytes: &[u8]) -> u32 {
    use std::sync::OnceLock;
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (n, entry) in table.iter_mut().enumerate() {
            let mut c = n as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xedb88320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *entry = c;
        }
        table
    });
    let mut crc = 0xffff_ffffu32;
    for byte in bytes {
        crc = table[((crc ^ *byte as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    crc ^ 0xffff_ffff
}

fn png_chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    let mut checksum = Vec::with_capacity(4 + data.len());
    checksum.extend_from_slice(kind);
    checksum.extend_from_slice(data);
    out.extend_from_slice(&crc32(&checksum).to_be_bytes());
}

/// Minimal RGBA, 8-bit, non-interlaced PNG encoder (zlib via flate2).
pub fn encode_png(width: usize, height: usize, rgba: &[u8]) -> Result<Vec<u8>> {
    let stride = width * 4;
    let mut raw = Vec::with_capacity((stride + 1) * height);
    for row in rgba.chunks_exact(stride) {
        raw.push(0); // filter type: none
        raw.extend_from_slice(row);
    }
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&raw)?;
    let compressed = encoder.finish()?;

    let mut out = Vec::with_capacity(compressed.len() + 128);
    out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(width as u32).to_be_bytes());
    ihdr.extend_from_slice(&(height as u32).to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    png_chunk(&mut out, b"IHDR", &ihdr);
    png_chunk(&mut out, b"IDAT", &compressed);
    png_chunk(&mut out, b"IEND", &[]);
    Ok(out)
}

/// Nearest-neighbour magnification with an optional magenta guide grid.
pub fn scale_rgba(
    width: usize,
    height: usize,
    rgba: &[u8],
    scale: usize,
    grid: usize,
) -> (usize, usize, Vec<u8>) {
    let factor = scale.max(1);
    let out_w = width * factor;
    let out_h = height * factor;
    let mut out = vec![0u8; out_w * out_h * 4];
    for y in 0..out_h {
        let sy = y / factor;
        for x in 0..out_w {
            let sx = x / factor;
            let src = (sy * width + sx) * 4;
            let dst = (y * out_w + x) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    if grid >= 1 && factor >= 2 {
        for gy in (0..height).step_by(grid) {
            let y = gy * factor;
            for x in 0..out_w {
                out[(y * out_w + x) * 4..(y * out_w + x) * 4 + 4]
                    .copy_from_slice(&[255, 0, 255, 255]);
            }
        }
        for gx in (0..width).step_by(grid) {
            let x = gx * factor;
            for y in 0..out_h {
                out[(y * out_w + x) * 4..(y * out_w + x) * 4 + 4]
                    .copy_from_slice(&[255, 0, 255, 255]);
            }
        }
    }
    (out_w, out_h, out)
}

/// Rendered PNG plus the effective scale, returned by `view`/`save`.
pub struct PngResult {
    pub bytes: Vec<u8>,
    pub width: usize,
    pub height: usize,
    pub scale: usize,
}

fn auto_scale(width: usize, height: usize) -> usize {
    (512 / width.max(height).max(1)).clamp(1, 8)
}

/// Render a canvas region to PNG, with optional magnify and guide grid.
pub fn render_png(
    canvas: &Canvas,
    region: Rect,
    scale: Option<f64>,
    grid: usize,
) -> Result<PngResult> {
    const MAX_PREVIEW_SIDE: usize = 1024;
    let region = clamp_rect(region, canvas.width, canvas.height);
    let mut cropped = vec![0u8; (region.w as usize) * (region.h as usize) * 4];
    for y in 0..region.h as usize {
        let src = ((region.y as usize + y) * canvas.width + region.x as usize) * 4;
        let dst = y * region.w as usize * 4;
        cropped[dst..dst + region.w as usize * 4]
            .copy_from_slice(&canvas.data[src..src + region.w as usize * 4]);
    }
    let mut scale = scale
        .map(|value| clamp_int(value, 1, 32) as usize)
        .unwrap_or_else(|| auto_scale(region.w as usize, region.h as usize))
        .clamp(1, 32);
    while scale > 1 && region.w.max(region.h) as usize * scale > MAX_PREVIEW_SIDE {
        scale -= 1;
    }
    let grid = grid.clamp(0, 64);
    let (width, height, data) =
        scale_rgba(region.w as usize, region.h as usize, &cropped, scale, grid);
    Ok(PngResult {
        bytes: encode_png(width, height, &data)?,
        width,
        height,
        scale,
    })
}

/// One entry of a region's color histogram.
#[derive(Clone, Debug)]
pub struct ColorCount {
    pub count: usize,
    pub hex: String,
}

/// Color census of a region, used by `inspect` and `status`.
#[derive(Clone, Debug)]
pub struct Histogram {
    pub total: usize,
    pub unique: usize,
    pub top: Vec<ColorCount>,
}

/// Count colors in a region, keeping the most frequent `limit` entries.
pub fn region_histogram(canvas: &Canvas, rect: Rect, limit: usize) -> Histogram {
    use std::collections::HashMap;

    let r = clamp_rect(rect, canvas.width, canvas.height);
    let mut counts: HashMap<String, (Rgba, usize)> = HashMap::new();
    for py in r.y..r.y + r.h {
        for px in r.x..r.x + r.w {
            let index = (py as usize * canvas.width + px as usize) * 4;
            let color = [
                canvas.data[index],
                canvas.data[index + 1],
                canvas.data[index + 2],
                canvas.data[index + 3],
            ];
            counts
                .entry(super::super::color::color_key(color))
                .and_modify(|entry| entry.1 += 1)
                .or_insert((color, 1));
        }
    }
    let unique = counts.len();
    let mut top: Vec<ColorCount> = counts
        .into_values()
        .map(|(color, count)| ColorCount {
            hex: super::super::color::format_color_full(color),
            count,
        })
        .collect();
    top.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.hex.cmp(&b.hex)));
    top.truncate(limit.max(1));
    Histogram {
        total: (r.w as usize) * (r.h as usize),
        unique,
        top,
    }
}

/// Downsample into a character grid: one symbol per distinct color, with a legend.
///
/// Each cell takes the *most common* sampled color rather than an average, so
/// thin outlines and small details survive the downsample.
pub fn render_ascii_preview(canvas: &Canvas, max_cols: usize) -> (String, String) {
    const INDEX_CHARS: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let max_cols = max_cols.max(8).min(canvas.width);
    let cols = max_cols.max(1);
    let rows = ((cols * canvas.height) / (canvas.width * 2)).max(1);
    let cell_w = canvas.width as f64 / cols as f64;
    let cell_h = canvas.height as f64 / rows as f64;

    let bg_key = color_key(canvas.background);
    let mut symbols: HashMap<String, String> = HashMap::new();
    symbols.insert(bg_key.clone(), " ".to_string());
    let mut legend: Vec<String> = Vec::new();

    let mut lines = Vec::with_capacity(rows);
    for cy in 0..rows {
        let mut line = String::with_capacity(cols);
        for cx in 0..cols {
            let x0 = (cx as f64 * cell_w).floor() as i32;
            let y0 = (cy as f64 * cell_h).floor() as i32;
            let x1 = (((cx + 1) as f64 * cell_w).floor() as i32 - 1)
                .min(canvas.width as i32 - 1)
                .max(x0);
            let y1 = (((cy + 1) as f64 * cell_h).floor() as i32 - 1)
                .min(canvas.height as i32 - 1)
                .max(y0);
            let mx = (x0 + x1) / 2;
            let my = (y0 + y1) / 2;
            let samples = [
                [mx, my],
                [x0, y0],
                [x1, y0],
                [x0, y1],
                [x1, y1],
                [(x0 + mx) / 2, (y0 + my) / 2],
                [(mx + x1) / 2, (my + y1) / 2],
            ];
            let mut counts: HashMap<String, (Rgba, usize)> = HashMap::new();
            for [sx, sy] in samples {
                if let Some(color) = canvas.get_pixel(sx, sy) {
                    let key = color_key(color);
                    counts
                        .entry(key)
                        .and_modify(|entry| entry.1 += 1)
                        .or_insert((color, 1));
                }
            }
            let best = counts
                .values()
                .max_by_key(|entry| entry.1)
                .map(|entry| entry.0);
            let Some(color) = best else {
                line.push(' ');
                continue;
            };
            let key = color_key(color);
            let symbol = if let Some(symbol) = symbols.get(&key) {
                symbol.clone()
            } else if symbols.len() - 1 < INDEX_CHARS.len() {
                let symbol = (INDEX_CHARS[symbols.len() - 1] as char).to_string();
                symbols.insert(key, symbol.clone());
                legend.push(format!(
                    "{symbol}:{}",
                    super::super::color::format_color_full(color)
                ));
                symbol
            } else {
                "?".to_string()
            };
            line.push_str(&symbol);
        }
        lines.push(line);
    }
    let legend_text = if legend.is_empty() {
        String::new()
    } else {
        format!(
            "bg:{} {}",
            super::super::color::format_color_full(canvas.background),
            legend.join(" ")
        )
    };
    (lines.join("\n"), legend_text)
}
