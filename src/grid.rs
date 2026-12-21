use std::io::Cursor;

use anyhow::{bail, Context, Result};
use png::{BitDepth, ColorType, Decoder, Encoder};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct DiffReport {
    pub width: u32,
    pub height: u32,
    pub total_pixels: u64,
    pub changed_pixels: u64,
    pub diff_percent: f64,
    pub identical: bool,
    pub changed_bbox: Option<[u32; 4]>,
}

/// Decode a PNG into `(width, height, rgba_bytes)`.
pub fn decode_png_rgba(input_png: &[u8]) -> Result<(usize, usize, Vec<u8>)> {
    let decoder = Decoder::new(Cursor::new(input_png));
    let mut reader = decoder
        .read_info()
        .context("failed to decode screenshot PNG")?;
    let mut buf = vec![0; reader.output_buffer_size()];
    let info = reader
        .next_frame(&mut buf)
        .context("failed to read PNG frame")?;
    let bytes = &buf[..info.buffer_size()];
    let width = info.width as usize;
    let height = info.height as usize;
    let rgba = to_rgba(bytes, info.color_type, info.bit_depth, width, height)?;
    Ok((width, height, rgba))
}

fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    {
        let mut encoder = Encoder::new(&mut out, width, height);
        encoder.set_color(ColorType::Rgba);
        encoder.set_depth(BitDepth::Eight);
        let mut writer = encoder.write_header().context("failed to encode PNG")?;
        writer
            .write_image_data(rgba)
            .context("failed to write PNG pixels")?;
    }
    Ok(out)
}

/// Read `(width, height)` from a PNG header without decoding the full pixel buffer.
pub fn png_dimensions(input_png: &[u8]) -> Result<(u32, u32)> {
    let decoder = Decoder::new(Cursor::new(input_png));
    let reader = decoder.read_info().context("failed to read PNG header")?;
    Ok((reader.info().width, reader.info().height))
}

/// Parse a `X,Y,W,H` crop rectangle string.
pub fn parse_crop_rect(raw: &str) -> Result<(u32, u32, u32, u32)> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.len() != 4 {
        bail!("invalid crop rect {raw:?}: expected X,Y,W,H (e.g. 100,80,640,480)");
    }
    let x: u32 = parts[0].parse().context("invalid crop X")?;
    let y: u32 = parts[1].parse().context("invalid crop Y")?;
    let w: u32 = parts[2].parse().context("invalid crop W")?;
    let h: u32 = parts[3].parse().context("invalid crop H")?;
    if w == 0 || h == 0 {
        bail!("crop width and height must be > 0");
    }
    Ok((x, y, w, h))
}

/// Crop a PNG to `(x, y, w, h)` clamped cleanly to the image bounds.
pub fn crop_png(input_png: &[u8], x: u32, y: u32, w: u32, h: u32) -> Result<Vec<u8>> {
    let (img_w, img_h, rgba) = decode_png_rgba(input_png)?;
    let x0 = (x as usize).min(img_w.saturating_sub(1));
    let y0 = (y as usize).min(img_h.saturating_sub(1));
    let cw = (w as usize).min(img_w.saturating_sub(x0));
    let ch = (h as usize).min(img_h.saturating_sub(y0));
    if cw == 0 || ch == 0 {
        bail!("crop rectangle ({x},{y},{w},{h}) is outside image dimensions ({img_w}x{img_h})");
    }
    let mut cropped = Vec::with_capacity(cw * ch * 4);
    for row in y0..(y0 + ch) {
        let start = (row * img_w + x0) * 4;
        let end = start + cw * 4;
        cropped.extend_from_slice(&rgba[start..end]);
    }
    encode_png_rgba(cw as u32, ch as u32, &cropped)
}

/// Compare two PNG screenshots pixel-by-pixel (with a tiny channel tolerance for anti-aliasing jitter).
/// Optionally produces a visual diff PNG highlighting changed pixels in magenta over a dimmed backdrop.
pub fn diff_png(
    baseline_png: &[u8],
    current_png: &[u8],
    tolerance: u8,
    generate_visual: bool,
) -> Result<(DiffReport, Option<Vec<u8>>)> {
    let (bw, bh, b_rgba) = decode_png_rgba(baseline_png)?;
    let (cw, ch, c_rgba) = decode_png_rgba(current_png)?;
    if bw != cw || bh != ch {
        bail!(
            "cannot diff screenshots with different dimensions (baseline {}x{}, current {}x{})",
            bw,
            bh,
            cw,
            ch
        );
    }

    let total_pixels = (bw as u64) * (bh as u64);
    let mut changed_pixels = 0u64;
    let mut min_x = usize::MAX;
    let mut min_y = usize::MAX;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut visual = if generate_visual {
        Vec::with_capacity(cw * ch * 4)
    } else {
        Vec::new()
    };

    for y in 0..ch {
        for x in 0..cw {
            let idx = (y * cw + x) * 4;
            let dr = b_rgba[idx].abs_diff(c_rgba[idx]);
            let dg = b_rgba[idx + 1].abs_diff(c_rgba[idx + 1]);
            let db = b_rgba[idx + 2].abs_diff(c_rgba[idx + 2]);
            let changed = dr > tolerance || dg > tolerance || db > tolerance;
            if changed {
                changed_pixels += 1;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
                if generate_visual {
                    visual.extend_from_slice(&[255, 56, 152, 255]);
                }
            } else if generate_visual {
                // Dim unchanged pixels so changes jump out immediately.
                visual.extend_from_slice(&[
                    c_rgba[idx] / 3,
                    c_rgba[idx + 1] / 3,
                    c_rgba[idx + 2] / 3,
                    255,
                ]);
            }
        }
    }

    let diff_percent = if total_pixels == 0 {
        0.0
    } else {
        ((changed_pixels as f64) * 10000.0 / (total_pixels as f64)).round() / 100.0
    };
    let changed_bbox = if changed_pixels > 0 {
        Some([
            min_x as u32,
            min_y as u32,
            (max_x - min_x + 1) as u32,
            (max_y - min_y + 1) as u32,
        ])
    } else {
        None
    };

    let report = DiffReport {
        width: cw as u32,
        height: ch as u32,
        total_pixels,
        changed_pixels,
        diff_percent,
        identical: changed_pixels == 0,
        changed_bbox,
    };
    let visual_png = if generate_visual {
        Some(encode_png_rgba(cw as u32, ch as u32, &visual)?)
    } else {
        None
    };
    Ok((report, visual_png))
}

/// Overlay a crisp 100px coordinate grid with pixel labels onto a PNG image in memory.
pub fn overlay_grid_png(input_png: &[u8]) -> Result<Vec<u8>> {
    let (width, height, mut rgba) = decode_png_rgba(input_png)?;

    // Subtle semi-transparent cyan/white 100px grid lines with dark shadow for contrast on any theme.
    for x in (100..width).step_by(100) {
        for y in 0..height {
            if x > 0 {
                blend_pixel(&mut rgba, width, x - 1, y, [0, 0, 0, 90]);
            }
            blend_pixel(&mut rgba, width, x, y, [56, 224, 255, 130]);
        }
        draw_label(&mut rgba, width, height, x + 4, 6, &x.to_string());
    }

    for y in (100..height).step_by(100) {
        for x in 0..width {
            if y > 0 {
                blend_pixel(&mut rgba, width, x, y - 1, [0, 0, 0, 90]);
            }
            blend_pixel(&mut rgba, width, x, y, [56, 224, 255, 130]);
        }
        draw_label(&mut rgba, width, height, 6, y + 4, &y.to_string());
    }

    encode_png_rgba(width as u32, height as u32, &rgba)
}

fn to_rgba(
    bytes: &[u8],
    color_type: ColorType,
    bit_depth: BitDepth,
    width: usize,
    height: usize,
) -> Result<Vec<u8>> {
    if bit_depth != BitDepth::Eight {
        anyhow::bail!("unsupported PNG bit depth: {:?}", bit_depth);
    }
    let pixels = width * height;
    let mut rgba = Vec::with_capacity(pixels * 4);
    match color_type {
        ColorType::Rgba => rgba.extend_from_slice(&bytes[..pixels * 4]),
        ColorType::Rgb => {
            for chunk in bytes[..pixels * 3].as_chunks::<3>().0 {
                rgba.extend_from_slice(&[chunk[0], chunk[1], chunk[2], 255]);
            }
        }
        ColorType::Grayscale => {
            for &g in &bytes[..pixels] {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        ColorType::GrayscaleAlpha => {
            for chunk in bytes[..pixels * 2].as_chunks::<2>().0 {
                rgba.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
        }
        other => anyhow::bail!("unsupported PNG color type: {:?}", other),
    }
    Ok(rgba)
}

fn blend_pixel(rgba: &mut [u8], width: usize, x: usize, y: usize, color: [u8; 4]) {
    let idx = (y * width + x) * 4;
    if idx + 3 >= rgba.len() {
        return;
    }
    let a = u32::from(color[3]);
    let inv = 255 - a;
    for c in 0..3 {
        let blended = (u32::from(color[c]) * a + u32::from(rgba[idx + c]) * inv) / 255;
        rgba[idx + c] = blended as u8;
    }
    rgba[idx + 3] = 255;
}

fn draw_label(rgba: &mut [u8], width: usize, height: usize, x0: usize, y0: usize, text: &str) {
    let scale = 2usize;
    let char_w = 4 * scale;
    let pad = 3usize;
    let box_w = text.len() * char_w + pad * 2;
    let box_h = 5 * scale + pad * 2;

    for dy in 0..box_h {
        for dx in 0..box_w {
            let x = x0 + dx;
            let y = y0 + dy;
            if x < width && y < height {
                blend_pixel(rgba, width, x, y, [10, 14, 20, 195]);
            }
        }
    }

    for (i, ch) in text.chars().enumerate() {
        let glyph = digit_glyph(ch);
        let gx = x0 + pad + i * char_w;
        let gy = y0 + pad;
        for (row, bits) in glyph.iter().enumerate() {
            for col in 0..3 {
                if (bits >> (2 - col)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let x = gx + col * scale + sx;
                            let y = gy + row * scale + sy;
                            if x < width && y < height {
                                blend_pixel(rgba, width, x, y, [245, 250, 255, 255]);
                            }
                        }
                    }
                }
            }
        }
    }
}

fn digit_glyph(ch: char) -> [u8; 5] {
    match ch {
        '0' => [0b111, 0b101, 0b101, 0b101, 0b111],
        '1' => [0b010, 0b110, 0b010, 0b010, 0b111],
        '2' => [0b111, 0b001, 0b111, 0b100, 0b111],
        '3' => [0b111, 0b001, 0b111, 0b001, 0b111],
        '4' => [0b101, 0b101, 0b111, 0b001, 0b001],
        '5' => [0b111, 0b100, 0b111, 0b001, 0b111],
        '6' => [0b111, 0b100, 0b111, 0b101, 0b111],
        '7' => [0b111, 0b001, 0b001, 0b010, 0b010],
        '8' => [0b111, 0b101, 0b111, 0b101, 0b111],
        '9' => [0b111, 0b101, 0b111, 0b001, 0b111],
        _ => [0; 5],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_solid_png(width: u32, height: u32, rgba_pixel: [u8; 4]) -> Vec<u8> {
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            pixels.extend_from_slice(&rgba_pixel);
        }
        encode_png_rgba(width, height, &pixels).unwrap()
    }

    #[test]
    fn draws_grid_on_valid_png() {
        let raw = make_solid_png(320, 240, [30, 30, 30, 255]);
        let with_grid = overlay_grid_png(&raw).unwrap();
        assert_ne!(with_grid, raw);
        assert_eq!(png_dimensions(&with_grid).unwrap(), (320, 240));
    }

    #[test]
    fn crops_and_diffs_pngs_accurately() {
        let base = make_solid_png(100, 80, [20, 30, 40, 255]);
        let cropped = crop_png(&base, 10, 20, 50, 40).unwrap();
        assert_eq!(png_dimensions(&cropped).unwrap(), (50, 40));

        let (same_report, _) = diff_png(&base, &base, 0, false).unwrap();
        assert!(same_report.identical);
        assert_eq!(same_report.changed_pixels, 0);
        assert_eq!(same_report.changed_bbox, None);

        // Mutate a 10x10 region in the center and verify bbox & visual diff output.
        let mut mod_pixels = vec![0u8; 100 * 80 * 4];
        for y in 0..80 {
            for x in 0..100 {
                let idx = (y * 100 + x) * 4;
                if (20..30).contains(&x) && (15..25).contains(&y) {
                    mod_pixels[idx..idx + 4].copy_from_slice(&[200, 210, 220, 255]);
                } else {
                    mod_pixels[idx..idx + 4].copy_from_slice(&[20, 30, 40, 255]);
                }
            }
        }
        let changed = encode_png_rgba(100, 80, &mod_pixels).unwrap();
        let (rep, vis) = diff_png(&base, &changed, 2, true).unwrap();
        assert!(!rep.identical);
        assert_eq!(rep.changed_pixels, 100);
        assert_eq!(rep.changed_bbox, Some([20, 15, 10, 10]));
        assert_eq!(png_dimensions(&vis.unwrap()).unwrap(), (100, 80));

        assert_eq!(
            parse_crop_rect("10, 20, 300, 200").unwrap(),
            (10, 20, 300, 200)
        );
        assert!(parse_crop_rect("10,20,0,100").is_err());
    }
}
