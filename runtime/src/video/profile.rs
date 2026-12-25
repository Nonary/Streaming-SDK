//! One negotiated profile drives the wire, decoder, frame layout and presenter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Profile(pub i32, pub bool);
impl Profile {
    pub const H264: Self = Self(1, false);
    pub fn parse(s: &str) -> Option<Self> {
        let (s, hdr) = s.strip_suffix("-hdr").map_or((s, false), |s| (s, true));
        let f = match s {
            "pyrowave" => 0x10000,
            "pyrowave-444" => 0x20000,
            "pyrowave10" => 0x40000,
            "pyrowave10-444" => 0x80000,
            "h264" => 1,
            "h264-444" => 4,
            "hevc" => 0x100,
            "hevc10" => 0x200,
            "hevc-444" => 0x400,
            "hevc10-444" => 0x800,
            "av1" => 0x1000,
            "av110" => 0x2000,
            "av1-444" => 0x4000,
            "av110-444" => 0x8000,
            _ => return None,
        };
        (!hdr || f & 0xcaa00 != 0).then_some(Self(f, hdr))
    }
    pub fn scm(self) -> u32 {
        match self.0 {
            0x10000 => 0x800000,
            0x20000 => 0x1000000,
            0x40000 => 0x2000000,
            0x80000 => 0x4000000,
            1 => 1,
            4 => 0x40000,
            0x100 => 0x100,
            0x200 => 0x200,
            0x400 => 0x80000,
            0x800 => 0x100000,
            0x1000 => 0x10000,
            0x2000 => 0x20000,
            0x4000 => 0x200000,
            0x8000 => 0x400000,
            _ => 0,
        }
    }
    pub fn ten(self) -> bool {
        self.0 & 0xcaa00 != 0
    }
    pub fn full(self) -> bool {
        self.0 & 0xacc04 != 0
    }
    pub fn size(self, mode: super::Mode) -> usize {
        let y = mode.pixels();
        let uv = mode.width.div_ceil(2) as usize * mode.height.div_ceil(2) as usize;
        (if self.full() { 3 * y } else { y + 2 * uv }) * (if self.ten() { 2 } else { 1 })
    }
}
