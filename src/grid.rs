use std::io::Cursor;

use anyhow::{Context, Result};
use png::{BitDepth, ColorType, Decoder, Encoder};

/// Overlay a crisp 100px coordinate grid with pixel labels onto a PNG image in memory.
pub fn overlay_grid_png(input_png: &[u8]) -> Result<Vec<u8>> {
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

    let mut rgba = to_rgba(bytes, info.color_type, info.bit_depth, width, height)?;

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

    let mut out = Vec::new();
    {
        let mut encoder = Encoder::new(&mut out, info.width, info.height);
        encoder.set_color(ColorType::Rgba);
        encoder.set_depth(BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .context("failed to encode grid PNG")?;
        writer
            .write_image_data(&rgba)
            .context("failed to write grid PNG pixels")?;
    }
    Ok(out)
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

    #[test]
    fn draws_grid_on_valid_png() {
        let width = 320u32;
        let height = 240u32;
        let pixels = vec![30u8; (width * height * 4) as usize];
        let mut raw = Vec::new();
        {
            let mut enc = Encoder::new(&mut raw, width, height);
            enc.set_color(ColorType::Rgba);
            enc.set_depth(BitDepth::Eight);
            let mut w = enc.write_header().unwrap();
            w.write_image_data(&pixels).unwrap();
        }
        let with_grid = overlay_grid_png(&raw).unwrap();
        assert_ne!(with_grid, raw);
        let dec = Decoder::new(Cursor::new(&with_grid));
        let reader = dec.read_info().unwrap();
        assert_eq!(reader.info().width, width);
        assert_eq!(reader.info().height, height);
    }
}
