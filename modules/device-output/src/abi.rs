//! C ABI for the per-contact converters. The host retains the approved
//! monitor, frame ordering, slot lifetime, device handles and final writes.
#![allow(unsafe_code)]
#[cfg(feature = "host")]
use super::POINTER;
use super::{Contact, Phase, Tool};
#[cfg(feature = "host")]
use std::io;

pub const MOUSE: u8 = 0;
pub const TOUCH: u8 = 1;
pub const PEN: u8 = 2;

#[repr(C)]
#[derive(Default)]
pub struct Request {
    pub bounds: [i32; 4],
    pub x: u16,
    pub y: u16,
    pub pressure: u16,
    pub rotation: u16,
    pub major: u16,
    pub minor: u16,
    pub primary_x: u16,
    pub primary_y: u16,
    pub tracking: i32,
    pub kind: u8,
    pub phase: u8,
    pub touching: u8,
    pub eraser: u8,
    pub buttons: u8,
    pub tilt: u8,
    pub slot: u8,
    pub primary: u8,
}

impl Request {
    pub fn mouse(x: u16, y: u16) -> Self {
        Self {
            kind: MOUSE,
            x,
            y,
            ..Default::default()
        }
    }
    pub fn contact(index: usize, c: Contact, phase: Phase) -> Self {
        let (kind, eraser, buttons) = match c.tool {
            Tool::Touch(_) => (TOUCH, 0, 0),
            Tool::Pen { eraser, buttons } => (PEN, eraser as u8, buttons),
        };
        Self {
            kind,
            slot: index as u8,
            phase: phase as u8,
            touching: c.touching as u8,
            x: c.sample.x,
            y: c.sample.y,
            pressure: c.sample.pressure,
            rotation: c.sample.rotation.unwrap_or(u16::MAX),
            tilt: c.sample.tilt.unwrap_or(u8::MAX),
            major: c.sample.major,
            minor: c.sample.minor,
            eraser,
            buttons,
            ..Default::default()
        }
    }
    pub(crate) fn decode(&self) -> Option<(Contact, Phase)> {
        let phase = match self.phase {
            0 => Phase::Hover,
            1 => Phase::Down,
            2 => Phase::Up,
            3 => Phase::Move,
            4 => Phase::Cancel,
            5 => Phase::Buttons,
            6 => Phase::Leave,
            7 => Phase::CancelAll,
            _ => return None,
        };
        let tool = match self.kind {
            TOUCH => Tool::Touch(u32::from(self.slot)),
            PEN => Tool::Pen {
                eraser: self.eraser != 0,
                buttons: self.buttons,
            },
            _ => return None,
        };
        Some((
            Contact {
                tool,
                touching: self.touching != 0,
                sample: super::Sample {
                    x: self.x,
                    y: self.y,
                    pressure: self.pressure,
                    rotation: (self.rotation != u16::MAX).then_some(self.rotation),
                    tilt: (self.tilt != u8::MAX).then_some(self.tilt),
                    major: self.major,
                    minor: self.minor,
                },
            },
            phase,
        ))
    }
}

#[cfg(feature = "host")]
use super::platform::{Response, convert, valid};
#[cfg(feature = "host")]
pub type Convert = unsafe extern "C" fn(*const Request, *mut Response) -> i32;

#[cfg(feature = "host")]
struct Loaded {
    convert: Convert,
    _library: libloading::Library,
}

#[cfg(feature = "host")]
#[derive(Default)]
pub struct Pointer(Option<Loaded>);
#[cfg(feature = "host")]
impl Pointer {
    /// Capture one signed implementation for the pointer helper's lifetime.
    pub fn selected() -> streaming_updates::Result<Self> {
        let provider = streaming_updates::open_recovering(&POINTER, |image| {
            // SAFETY: Only explicit native publisher pins authorize this target
            // and contract. Hold the library through the last synchronous call.
            unsafe {
                let lib = libloading::Library::new(image.path)?;
                let convert = *lib.get::<Convert>(b"streaming_pointer_output_v1")?;
                Ok(Self(Some(Loaded {
                    convert,
                    _library: lib,
                })))
            }
        })?;
        Ok(provider.unwrap_or_default())
    }
    pub fn is_updated(&self) -> bool {
        self.0.is_some()
    }

    pub fn convert(&self, request: &Request) -> io::Result<Response> {
        let response = if let Some(loaded) = &self.0 {
            let mut result = Response::default();
            // SAFETY: Both fixed-size C records remain borrowed for the call.
            if unsafe { (loaded.convert)(request, &mut result) } != 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            result
        } else {
            convert(request).ok_or(io::ErrorKind::InvalidData)?
        };
        if !valid(request, &response) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(response)
    }
}
