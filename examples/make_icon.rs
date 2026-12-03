//! Draws the app's icon and writes it as PNGs and a Windows `.ico` with the standard sizes:
//! `cargo run --example make_icon -- <packaging/icons folder>`.
//!
//! An original drawing: a rounded square in a blue-to-violet diagonal, with a white gate (an arch
//! on two posts over a base line) and a dot passing through it. Each size is drawn from the
//! shapes themselves, as signed distances, with four by four samples a pixel, so the small sizes
//! are not a big picture shrunk. The `.ico` holds 16, 24, 32, 48 and 64 as bitmaps and 128 and
//! 256 as PNG, which every Windows since Vista, the resource compiler and Inno Setup take.

use std::path::Path;

const SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];

/// The distance from `(x, y)` to a rounded box centred at `(cx, cy)` with half sizes `hw`, `hh`
/// and corner radius `r`; negative inside.
fn rbox(x: f32, y: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let qx = (x - cx).abs() - (hw - r);
    let qy = (y - cy).abs() - (hh - r);
    let out = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    out + qx.max(qy).min(0.0) - r
}

/// The distance to a segment from `a` to `b`.
fn segment(x: f32, y: f32, a: (f32, f32), b: (f32, f32)) -> f32 {
    let (px, py) = (x - a.0, y - a.1);
    let (dx, dy) = (b.0 - a.0, b.1 - a.1);
    let t = ((px * dx + py * dy) / (dx * dx + dy * dy)).clamp(0.0, 1.0);
    ((px - dx * t).powi(2) + (py - dy * t).powi(2)).sqrt()
}

/// The white mark on a unit square: the gate's stroke, as a distance (negative inside).
fn gate(x: f32, y: f32) -> f32 {
    let w = 0.075; // half the stroke
    let (cx, top, r) = (0.5, 0.47, 0.2);
    // The arch: the upper half of a ring.
    let arch = if y <= top { (((x - cx).powi(2) + (y - top).powi(2)).sqrt() - r).abs() } else { f32::MAX };
    let left = segment(x, y, (cx - r, top), (cx - r, 0.74));
    let right = segment(x, y, (cx + r, top), (cx + r, 0.74));
    let base = segment(x, y, (0.2, 0.76), (0.8, 0.76));
    arch.min(left).min(right).min(base) - w
}

fn dot(x: f32, y: f32) -> f32 {
    ((x - 0.5).powi(2) + (y - 0.52).powi(2)).sqrt() - 0.07
}

/// RGBA pixels of the icon at `n` by `n`.
fn draw(n: u32) -> Vec<u8> {
    let mut out = vec![0u8; (n * n * 4) as usize];
    let s = 4;
    let top = [0x1f_u8, 0x6f, 0xeb];
    let bottom = [0x7b_u8, 0x3f, 0xe4];
    for py in 0..n {
        for px in 0..n {
            let (mut bg, mut fg) = (0.0f32, 0.0f32);
            let mut t_sum = 0.0;
            for sy in 0..s {
                for sx in 0..s {
                    let x = (px as f32 + (sx as f32 + 0.5) / s as f32) / n as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / s as f32) / n as f32;
                    // A margin of 1/16 at large sizes, less at small ones, as the system's do.
                    let m = if n <= 24 { 0.0 } else { 0.03 };
                    if rbox(x, y, 0.5, 0.5, 0.5 - m, 0.5 - m, 0.22) <= 0.0 {
                        bg += 1.0;
                        if gate(x, y) <= 0.0 || dot(x, y) <= 0.0 {
                            fg += 1.0;
                        }
                    }
                    t_sum += (x + y) / 2.0;
                }
            }
            let k = (s * s) as f32;
            let (a, f) = (bg / k, if bg > 0.0 { fg / bg } else { 0.0 });
            let t = t_sum / k;
            let base: Vec<f32> = (0..3).map(|i| top[i] as f32 + (bottom[i] as f32 - top[i] as f32) * t).collect();
            let o = ((py * n + px) * 4) as usize;
            for i in 0..3 {
                out[o + i] = (base[i] + (255.0 - base[i]) * f).round() as u8;
            }
            out[o + 3] = (a * 255.0).round() as u8;
        }
    }
    out
}

fn png_bytes(n: u32, rgba: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut enc = png::Encoder::new(&mut bytes, n, n);
    enc.set_color(png::ColorType::Rgba);
    enc.set_depth(png::BitDepth::Eight);
    let mut w = enc.write_header().unwrap();
    w.write_image_data(rgba).unwrap();
    drop(w);
    bytes
}

/// A 32-bit bitmap entry of an `.ico`: the header, the pixels bottom-up in BGRA, and the
/// one-bit mask (all shown: the alpha decides).
fn bmp_entry(n: u32, rgba: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    let mask_row = (n.div_ceil(32) * 4) as usize;
    b.extend_from_slice(&40u32.to_le_bytes());
    b.extend_from_slice(&(n as i32).to_le_bytes());
    b.extend_from_slice(&((n * 2) as i32).to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&32u16.to_le_bytes());
    b.extend_from_slice(&0u32.to_le_bytes());
    b.extend_from_slice(&(n * n * 4 + (mask_row as u32 * n)).to_le_bytes());
    b.extend_from_slice(&[0u8; 16]);
    for y in (0..n).rev() {
        for x in 0..n {
            let o = ((y * n + x) * 4) as usize;
            b.extend_from_slice(&[rgba[o + 2], rgba[o + 1], rgba[o], rgba[o + 3]]);
        }
    }
    b.extend(std::iter::repeat_n(0u8, mask_row * n as usize));
    b
}

fn main() {
    let dir = std::env::args().nth(1).expect("the icons folder");
    let dir = Path::new(&dir);
    std::fs::create_dir_all(dir).unwrap();
    let mut entries = Vec::new();
    for n in SIZES {
        let rgba = draw(n);
        let png = png_bytes(n, &rgba);
        std::fs::write(dir.join(format!("model-gateway-{n}.png")), &png).unwrap();
        entries.push((n, if n >= 128 { png } else { bmp_entry(n, &rgba) }));
    }
    let mut ico = Vec::new();
    ico.extend_from_slice(&[0, 0, 1, 0]);
    ico.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    let mut offset = 6 + 16 * entries.len() as u32;
    for (n, data) in &entries {
        let side = if *n >= 256 { 0 } else { *n as u8 };
        ico.extend_from_slice(&[side, side, 0, 0]);
        ico.extend_from_slice(&1u16.to_le_bytes());
        ico.extend_from_slice(&32u16.to_le_bytes());
        ico.extend_from_slice(&(data.len() as u32).to_le_bytes());
        ico.extend_from_slice(&offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for (_, data) in &entries {
        ico.extend_from_slice(data);
    }
    std::fs::write(dir.join("model-gateway.ico"), ico).unwrap();
    println!("wrote {} sizes and model-gateway.ico to {}", SIZES.len(), dir.display());
}
