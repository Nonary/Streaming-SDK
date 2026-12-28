//! Float64 reference conversion from the luma weights of BT.709 and BT.601:
//! E'Y = Kr R + Kg G + Kb B, E'Cb = (B - E'Y) / (2 (1 - Kb)),
//! E'Cr = (R - E'Y) / (2 (1 - Kr)).
//! 8-bit quantisation: limited Y = 219 E'Y + 16, C = 224 E'C + 128;
//! full Y = 255 E'Y, C = 255 E'C + 128.

/// H.273 matrix 1 is BT.709; 5 and 6 are BT.601.
#[derive(Clone, Copy)]
pub struct Space {
    pub matrix: i32,
    pub full: bool,
}

impl Space {
    pub fn name(self) -> String {
        format!(
            "{}-{}",
            if self.matrix == 1 { "709" } else { "601" },
            if self.full { "full" } else { "limited" }
        )
    }

    /// R, G, B in 8-bit code units, unrounded. Luma may be fractional.
    pub fn rgb_f64(self, y: f64, cb: f64, cr: f64) -> [f64; 3] {
        let (kr, kb) = if self.matrix == 1 {
            (0.2126, 0.0722)
        } else {
            (0.299, 0.114)
        };
        let (black, luma, chroma) = if self.full {
            (0.0, 255.0, 255.0)
        } else {
            (16.0, 219.0, 224.0)
        };
        let ey = (y - black) / luma;
        let pb = (cb - 128.0) / chroma;
        let pr = (cr - 128.0) / chroma;
        // Invert the colour-difference equations, then solve luma for G.
        let r = ey + 2.0 * (1.0 - kr) * pr;
        let b = ey + 2.0 * (1.0 - kb) * pb;
        let g = (ey - kr * r - kb * b) / (1.0 - kr - kb);
        [r, g, b].map(|v| v.clamp(0.0, 1.0) * 255.0)
    }

    pub fn rgb(self, y: u8, cb: u8, cr: u8) -> [u8; 3] {
        self.rgb_f64(y.into(), cb.into(), cr.into())
            .map(|v| v.round() as u8)
    }
}
