//! A small stream-local luma HUD. FPS is application submission rate, not scanout.
use super::Frame;
use std::time::Duration;
fn glyph(c: u8) -> [u8; 5] {
    match c {
        b'0' => [7, 5, 5, 5, 7],
        b'1' => [2, 6, 2, 2, 7],
        b'2' => [7, 1, 7, 4, 7],
        b'3' => [7, 1, 7, 1, 7],
        b'4' => [5, 5, 7, 1, 1],
        b'5' | b'S' => [7, 4, 7, 1, 7],
        b'6' => [7, 4, 7, 5, 7],
        b'7' => [7, 1, 2, 2, 2],
        b'8' => [7, 5, 7, 5, 7],
        b'9' => [7, 5, 7, 1, 7],
        b'U' => [5, 5, 5, 5, 7],
        b'B' => [6, 5, 6, 5, 6],
        b'M' => [5, 7, 7, 5, 5],
        b'I' => [7, 2, 2, 2, 7],
        b'T' => [7, 2, 2, 2, 2],
        b'F' => [7, 4, 6, 4, 4],
        b'P' => [6, 5, 6, 4, 4],
        b'D' => [6, 5, 5, 5, 6],
        b'E' => [7, 4, 6, 4, 7],
        b'C' => [7, 4, 4, 4, 7],
        _ => [0; 5],
    }
}
fn lines(decoded: u64, submitted: u64, elapsed: Duration) -> [String; 2] {
    let fps = (submitted as f64 / elapsed.as_secs_f64().max(0.001)).round() as u64;
    [
        format!("SUBMIT FPS {fps}"),
        format!("DEC {decoded} SUB {submitted}"),
    ]
}

pub(super) fn draw(f: &mut Frame, decoded: u64, submitted: u64, elapsed: Duration) {
    let w = f.3.width as usize;
    for (row, text) in lines(decoded, submitted, elapsed).iter().enumerate() {
        for (i, c) in text.bytes().take((w - 8) / 8).enumerate() {
            let g = glyph(c);
            for y in 0..10 {
                for x in 0..8 {
                    let bright = x < 6 && g[y / 2] & (4 >> (x / 2)) != 0;
                    let off = (4 + row * 12 + y) * w + 4 + i * 8 + x;
                    if f.2.ten() {
                        let v: u16 = if bright { 940 } else { 64 };
                        f.0[2 * off..2 * off + 2].copy_from_slice(&v.to_le_bytes())
                    } else {
                        f.0[off] = if bright { 235 } else { 16 }
                    }
                }
            }
        }
    }
}
