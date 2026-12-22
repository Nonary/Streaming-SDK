//! CRTC calibration is bound to a completed presentation. Atomic DRM
//! property queries are only issued before acquiring a framebuffer lease.
#![allow(unsafe_code)]

use super::{invalid_data, plane, uapi};
use crate::VirtualFrame;
use rustix::io::Errno;
use rustix::ioctl::{Updater, ioctl, opcode};
use std::{io, os::fd::OwnedFd};
use vibeshine_sdk::{
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    stream::dmabuf::{GammaLut, GammaLutSource, MAX_GAMMA_LUT_ENTRIES},
};

const DRM_MODE_OBJECT_CRTC: u32 = 0xCCCC_CCCC;
const DRM_MODE_PROP_BLOB: u32 = 1 << 4;
type Entry = [u16; 4];

#[repr(C)]
struct PropertyBlob {
    id: u32,
    length: u32,
    data: u64,
}

const GET_PROPERTY_BLOB: rustix::ioctl::Opcode = opcode::read_write::<PropertyBlob>(b'd', 0xAC);

#[derive(PartialEq)]
enum Kernel {
    Unknown,
    Supported,
    Legacy,
}

pub(super) struct CaptureGamma {
    card: u32,
    crtc: u32,
    kernel: Kernel,
    read_buffer: Vec<Entry>,
    cached: Option<GammaLut>,
    legacy: Option<io::Result<Option<u32>>>,
    missing: Option<Decision>,
    logger: Logger,
}

impl CaptureGamma {
    pub fn new(device: &OwnedFd, card: u32, crtc: u32, legacy: bool, logger: Logger) -> Self {
        Self {
            card,
            crtc,
            kernel: Kernel::Unknown,
            read_buffer: Vec::new(),
            cached: None,
            legacy: legacy.then(|| gamma_property(device, crtc)),
            missing: None,
            logger,
        }
    }

    /// This sample is usable only when the caller subsequently proves that
    /// the observed presentation and all sampled state remained stable.
    pub fn before_legacy_export(&self, device: &OwnedFd) -> Option<io::Result<Option<GammaLut>>> {
        if self.kernel == Kernel::Supported {
            return None;
        }
        let property = match self.legacy.as_ref()? {
            Ok(Some(property)) => *property,
            Ok(None) => return Some(Ok(None)),
            Err(error) => {
                return Some(Err(io::Error::new(
                    error.kind(),
                    "the selected CRTC gamma property could not be identified",
                )));
            }
        };
        Some(legacy_blob(device, self.card, self.crtc, property))
    }

    pub fn attach(
        &mut self,
        device: &OwnedFd,
        frame: &mut VirtualFrame,
        stable_legacy: Option<io::Result<Option<GammaLut>>>,
    ) -> Decision {
        let fallback = || {
            stable_legacy.unwrap_or_else(|| Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the installed DRM driver cannot verify CRTC calibration for this publication-time frame lease",
        )))
        };
        let result = if self.kernel == Kernel::Legacy {
            fallback()
        } else {
            self.read_buffer.resize(MAX_GAMMA_LUT_ENTRIES, [0; 4]);
            match uapi::frame_gamma(device, self.crtc, frame, &mut self.read_buffer) {
                Ok(reply) => {
                    self.kernel = Kernel::Supported;
                    Ok(reply.map(|(blob, count)| self.lut(blob, count)))
                }
                Err(error)
                    if self.kernel == Kernel::Unknown
                        && [Errno::NOTTY, Errno::INVAL, Errno::OPNOTSUPP].iter().any(
                            |unsupported| error.raw_os_error() == Some(unsupported.raw_os_error()),
                        ) =>
                {
                    self.kernel = Kernel::Legacy;
                    self.read_buffer = Vec::new();
                    fallback()
                }
                Err(error) => Err(error),
            }
        };
        self.record_result(frame, result)
    }

    fn record_result(
        &mut self,
        frame: &mut VirtualFrame,
        result: io::Result<Option<GammaLut>>,
    ) -> Decision {
        match result {
            Ok(lut) => {
                frame.gamma_lut = lut;
                self.missing = None;
                Decision::fulfilled()
            }
            Err(error) => {
                frame.gamma_lut = None;
                let reason = error.to_string();
                if let Some(decision) = &self.missing
                    && decision
                        .explanation()
                        .is_some_and(|warning| warning.reason == reason)
                {
                    return decision.clone();
                }
                let decision = Decision::explained(
                    &self.logger,
                    Warning::new(
                        "Virtual Screen CRTC calibration could not be verified",
                        &reason,
                        "The frame is sent without a gamma lookup table.",
                    )
                    .for_operation("virtual_screen.calibration", FailureAction::Degrade),
                );
                self.missing = Some(decision.clone());
                decision
            }
        }
    }

    fn lut(&mut self, blob_id: u32, count: usize) -> GammaLut {
        let source = GammaLutSource {
            drm_card: self.card,
            crtc_id: self.crtc,
            blob_id,
        };
        let entries = &self.read_buffer[..count];
        if let Some(previous) = &self.cached
            && previous.source() == source
            && previous.entries().len() == count
            && previous
                .entries()
                .iter()
                .zip(entries)
                .all(|(previous, current)| previous[..] == current[..3])
        {
            return previous.clone();
        }
        let lut = GammaLut::new(source, rgb_entries(entries)).expect("validated frame gamma reply");
        self.cached = Some(lut.clone());
        lut
    }
}

fn gamma_property(device: &OwnedFd, crtc: u32) -> io::Result<Option<u32>> {
    let mut gamma = None;
    for (id, _) in plane::Properties::read(device, crtc, DRM_MODE_OBJECT_CRTC)?.entries() {
        let (name, flags) = plane::property_identity(device, id)?;
        let end = name
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(name.len());
        if &name[..end] == b"GAMMA_LUT"
            && (flags & DRM_MODE_PROP_BLOB == 0 || gamma.replace(id).is_some())
        {
            return Err(invalid_data(
                "the selected CRTC has an invalid gamma property",
            ));
        }
    }
    Ok(gamma)
}

fn legacy_blob(
    device: &OwnedFd,
    card: u32,
    crtc: u32,
    property: u32,
) -> io::Result<Option<GammaLut>> {
    let value = plane::Properties::read(device, crtc, DRM_MODE_OBJECT_CRTC)?
        .entries()
        .find_map(|(id, value)| (id == property).then_some(value))
        .ok_or_else(|| invalid_data("the selected CRTC gamma property disappeared"))?;
    let id = u32::try_from(value).map_err(|_| invalid_data("invalid CRTC gamma blob ID"))?;
    if id == 0 {
        return Ok(None);
    }

    let mut blob = PropertyBlob {
        id,
        length: 0,
        data: 0,
    };
    // SAFETY: no data pointer is provided during the length-only ioctl.
    unsafe { ioctl(device, Updater::<GET_PROPERTY_BLOB, _>::new(&mut blob)) }?;
    let length = blob.length;
    let count = entry_count(length)?;
    let mut entries = vec![[0; 4]; count];
    blob.data = entries.as_mut_ptr() as u64;
    // SAFETY: data points to length bytes of native DRM color LUT entries.
    unsafe { ioctl(device, Updater::<GET_PROPERTY_BLOB, _>::new(&mut blob)) }?;
    if blob.id != id || blob.length != length {
        return Err(invalid_data(
            "the immutable CRTC gamma blob changed during its read",
        ));
    }
    GammaLut::new(
        GammaLutSource {
            drm_card: card,
            crtc_id: crtc,
            blob_id: id,
        },
        rgb_entries(&entries),
    )
    .map(Some)
    .ok_or_else(|| invalid_data("invalid CRTC gamma LUT"))
}

fn entry_count(length: u32) -> io::Result<usize> {
    let bytes = length as usize;
    let count = bytes / size_of::<Entry>();
    if !bytes.is_multiple_of(size_of::<Entry>()) || !(2..=MAX_GAMMA_LUT_ENTRIES).contains(&count) {
        return Err(invalid_data("invalid CRTC gamma blob length"));
    }
    Ok(count)
}

fn rgb_entries(entries: &[Entry]) -> Vec<[u16; 3]> {
    entries
        .iter()
        .map(|entry| [entry[0], entry[1], entry[2]])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_blob_parser_bounds_native_entries_and_preserves_rgb_order() {
        for invalid in [0, 8, 17, (MAX_GAMMA_LUT_ENTRIES as u32 + 1) * 8] {
            assert!(entry_count(invalid).is_err());
        }
        assert_eq!(entry_count(16).unwrap(), 2);
        assert_eq!(
            rgb_entries(&[[1, 2, 3, 4], [5, 6, 7, 8]]),
            [[1, 2, 3], [5, 6, 7]]
        );
    }

    #[test]
    fn missing_calibration_remains_with_each_frame_until_a_verified_lut_recovers() {
        let (send, warnings) = std::sync::mpsc::channel();
        let logger = Logger::with_diagnostics(move |event| {
            if let vibeshine_sdk::logging::Diagnostic::Warning(warning) = event {
                send.send(warning.clone()).unwrap();
            }
            Err(io::ErrorKind::BrokenPipe.into())
        });
        let fixture: OwnedFd = std::fs::File::open("/dev/null").unwrap().into();
        let mut gamma = CaptureGamma::new(&fixture, 0, 1, false, logger);
        let mut frame = VirtualFrame {
            width: 4,
            height: 4,
            fourcc: u32::from_le_bytes(*b"XR24"),
            modifier: 0,
            sequence: 1,
            timestamp_ns: 1000,
            color: crate::FrameColor::Srgb,
            gamma_lut: None,
            planes: vec![crate::FramePlane {
                dma_buf: fixture,
                acquire_fence: None,
                pitch: 16,
                offset: 0,
            }],
        };
        let failure = || Err(io::Error::other("the fixture cannot verify calibration"));
        let first = gamma.record_result(&mut frame, failure());
        first.validate().unwrap();
        let warning = warnings.try_recv().unwrap();
        assert_eq!(first.explanation(), Some(&warning));
        assert!(frame.gamma_lut.is_none());
        assert_eq!(gamma.record_result(&mut frame, failure()), first);
        assert!(warnings.try_recv().is_err());

        let lut = GammaLut::new(
            GammaLutSource {
                drm_card: 0,
                crtc_id: 1,
                blob_id: 2,
            },
            vec![[0; 3], [32768; 3]],
        )
        .unwrap();
        assert_eq!(
            gamma.record_result(&mut frame, Ok(Some(lut.clone()))),
            Decision::fulfilled()
        );
        assert_eq!(frame.gamma_lut, Some(lut));
        assert!(warnings.try_recv().is_err());
    }
}
