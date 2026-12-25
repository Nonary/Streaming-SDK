use crate::control::Result;

pub const MAX_PIXELS: u32 = 3840 * 2160;

/// Requested mode only. Validate before allocating buffers or contacting a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    pub width: u32,
    pub height: u32,
    pub fps: i32,
}
impl Default for Mode {
    fn default() -> Self {
        Self {
            width: 1280,
            height: 720,
            fps: 60,
        }
    }
}
impl Mode {
    pub fn parse(value: &str) -> Result<Self> {
        let (width, rest) = value.split_once('x').ok_or("expected WIDTHxHEIGHTxFPS")?;
        let (height, fps) = rest.split_once('x').ok_or("missing frame rate")?;
        let (width, height, fps) = (width.parse()?, height.parse()?, fps.parse()?);
        let mode = Self { width, height, fps };
        mode.validate()?;
        Ok(mode)
    }

    pub(crate) fn validate(self) -> Result<()> {
        let Self { width, height, fps } = self;
        if !(256..=8192).contains(&width)
            || !(256..=8192).contains(&height)
            || !(10..=9999).contains(&fps)
        {
            return Err("mode outside 256–8192 pixels per dimension or 10–9999 FPS".into());
        }
        if width * height > MAX_PIXELS {
            return Err("requested size exceeds this decoder's 4K frame allocation limit".into());
        }
        Ok(())
    }
    pub fn pixels(self) -> usize {
        (self.width * self.height) as usize
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn composition_control_requires_fixed_vsync() {
        assert_eq!(Ullm::default(), Ullm::Off);
        assert_eq!(Ullm::parse("--ultra-low-latency"), Some(Ullm::Scheduled));
        assert_eq!(Ullm::parse("--fixed-composition-control"), Some(Ullm::CompositionControl));
        assert_eq!(Ullm::parse("--ultra-low-latency=unknown"), None);
        for vsync in [false, true] {
            for vrr in [false, true] {
                assert_eq!(Ullm::CompositionControl.validate(vsync, vrr).is_ok(), vsync && !vrr);
                assert!(Ullm::Scheduled.validate(vsync, vrr).is_ok());
            }
        }
    }
    #[test]
    fn mode_limits_and_chroma_layout() {
        for invalid in [
            "10x720x60",
            "8192x8192x120",
            "1280x720x0",
            "800x600x10000",
            "1280x720x60x1",
        ] {
            assert!(Mode::parse(invalid).is_err());
        }
        let mode = Mode::parse("1001x701x116").unwrap();
        assert_eq!(
            crate::video::Profile::H264.size(mode),
            1001 * 701 + 2 * 501 * 351
        );
        assert_eq!(
            crate::video::Profile::parse("hevc10-444")
                .unwrap()
                .size(mode),
            6 * 1001 * 701
        );
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DecoderPolicy {
    #[default]
    Automatic,
    Software,
    Hardware,
}
impl DecoderPolicy {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "auto" => Ok(Self::Automatic),
            "software" => Ok(Self::Software),
            "hardware" => Ok(Self::Hardware),
            _ => Err("unrecognized decoder policy".into()),
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    Fullscreen,
    Borderless,
    Windowed,
}
#[derive(Debug, Clone, Copy)]
pub struct Presentation {
    pub window: WindowMode,
    pub vsync: bool,
    pub pacing: bool,
}

// Values also cross the backend-private ml_dxgi_open binding (M7UllmRequest).
#[repr(i32)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Ullm {
    #[default]
    Off = 0,
    Scheduled = 1,
    /// Diagnostic A/B only. Same Composition presenter, ordinary fixed slot planner.
    CompositionControl = 3,
}

impl Ullm {
    pub fn parse(flag: &str) -> Option<Self> {
        match flag {
            "--ultra-low-latency" => Some(Self::Scheduled),
            "--fixed-composition-control" => Some(Self::CompositionControl),
            _ => None,
        }
    }
    pub fn validate(self, vsync: bool, vrr: bool) -> Result<()> {
        if self == Self::CompositionControl && (!vsync || vrr) {
            return Err("fixed Composition control requires V-Sync on and VRR off".into());
        }
        Ok(())
    }
}
impl Default for Presentation {
    fn default() -> Self {
        Self {
            window: WindowMode::Borderless,
            vsync: true,
            pacing: true,
        }
    }
}
impl Presentation {
    pub fn parse(s: &str) -> Result<Self> {
        let fields: Vec<_> = s.split(',').collect();
        let [window, vsync, pacing] = fields.as_slice() else {
            return Err("expected window-mode,vsync,pacing".into());
        };
        let flag = |s: &str| match s {
            "0" => Ok(false),
            "1" => Ok(true),
            _ => Err("invalid presentation flag"),
        };
        Ok(Self {
            window: match *window {
                "fullscreen" => WindowMode::Fullscreen,
                "borderless" => WindowMode::Borderless,
                "windowed" => WindowMode::Windowed,
                _ => return Err("unknown stream display mode".into()),
            },
            vsync: flag(vsync)?,
            pacing: flag(pacing)?,
        })
    }
    pub fn effective_window(self, vrr: bool) -> WindowMode {
        if vrr {
            WindowMode::Borderless
        } else {
            self.window
        }
    }
}
