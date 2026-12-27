//! Float64 reference conversion, derived from the BT.709 definition:
//! E'Y = Kr R + Kg G + Kb B with Kr = 0.2126 and Kb = 0.0722,
//! E'Cb = (B - E'Y) / (2 (1 - Kb)), E'Cr = (R - E'Y) / (2 (1 - Kr)).
//! 8-bit quantisation: limited Y = 219 E'Y + 16, C = 224 E'C + 128;
//! full Y = 255 E'Y, C = 255 E'C + 128.

const KR: f64 = 0.2126;
const KB: f64 = 0.0722;
const KG: f64 = 1.0 - KR - KB;

/// Returns R, G, B as 8-bit codes.
pub fn rgb(y: u8, cb: u8, cr: u8, full: bool) -> [u8; 3] {
    let (black, luma, chroma) = if full { (0.0, 255.0, 255.0) } else { (16.0, 219.0, 224.0) };
    let ey = (f64::from(y) - black) / luma;
    let pb = (f64::from(cb) - 128.0) / chroma;
    let pr = (f64::from(cr) - 128.0) / chroma;
    // Invert the two colour-difference equations, then solve luma for G.
    let r = ey + 2.0 * (1.0 - KR) * pr;
    let b = ey + 2.0 * (1.0 - KB) * pb;
    let g = (ey - KR * r - KB * b) / KG;
    [r, g, b].map(|v| (v.clamp(0.0, 1.0) * 255.0).round() as u8)
}
