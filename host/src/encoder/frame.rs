use std::any::Any;
use std::fmt;
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex};

use super::{EncoderError, EncoderErrorKind, EncoderResult};
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
use crate::stream::dmabuf::{DmaBufFrame, FrameColor};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum ColorSpace {
    Srgb,
    Bt601,
    Bt709,
    Bt2020,
    Bt2020Pq,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum ColorRange {
    Limited,
    Full,
}

/// CIE 1931 coordinates in 1/50,000 increments.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "json", serde(deny_unknown_fields))]
pub struct Chromaticity {
    pub x: u16,
    pub y: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "json", serde(deny_unknown_fields))]
pub struct HdrMetadata {
    /// Red, green and blue primaries in that order.
    pub primaries: [Chromaticity; 3],
    pub white_point: Chromaticity,
    /// Mastering luminance in 1/10,000 cd/m² increments.
    pub min_mastering_luminance: u32,
    pub max_mastering_luminance: u32,
    /// Content light levels in cd/m².
    pub max_content_light_level: u16,
    pub max_frame_average_light_level: u16,
}

impl HdrMetadata {
    /// Parse static PQ metadata from DRM `hdr_output_metadata`, in the
    /// host's byte order. HDMI encodes maximum mastering luminance in whole nits.
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    pub fn from_drm_pq(bytes: &[u8; 32]) -> Option<Self> {
        if bytes[..4] != [0; 4] || bytes[4] != 2 || bytes[5] != 0 {
            return None;
        }
        let read = |i| u16::from_ne_bytes([bytes[i], bytes[i + 1]]);
        let point = |i| Chromaticity {
            x: read(i),
            y: read(i + 2),
        };
        Some(Self {
            primaries: [point(6), point(10), point(14)],
            white_point: point(18),
            min_mastering_luminance: u32::from(read(24)),
            max_mastering_luminance: u32::from(read(22)) * 10_000,
            max_content_light_level: read(26),
            max_frame_average_light_level: read(28),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "json", serde(deny_unknown_fields))]
pub struct ColorInfo {
    pub space: ColorSpace,
    pub range: ColorRange,
    pub hdr: Option<HdrMetadata>,
}

impl Default for ColorInfo {
    fn default() -> Self {
        Self {
            space: ColorSpace::Bt709,
            range: ColorRange::Limited,
            hdr: None,
        }
    }
}

/// CPU storage formats and the pixel layouts of native surfaces. All packed
/// multibyte CPU formats are little-endian. P010 stores the sample in the high
/// bits of each word and the planar 10-bit formats store it in the low bits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum PixelFormat {
    Rgba8,
    Bgra8,
    Rgb10a2,
    Bgr10a2,
    Rgba16Float,
    Nv12,
    P010,
    I420,
    I444,
    I420P10,
    I444P10,
}

impl PixelFormat {
    fn planes(self) -> &'static [(usize, usize, usize)] {
        match self {
            Self::Rgba8 | Self::Bgra8 | Self::Rgb10a2 | Self::Bgr10a2 => &[(1, 1, 4)],
            Self::Rgba16Float => &[(1, 1, 8)],
            Self::Nv12 => &[(1, 1, 1), (2, 2, 2)],
            Self::P010 => &[(1, 1, 2), (2, 2, 4)],
            Self::I420 => &[(1, 1, 1), (2, 2, 1), (2, 2, 1)],
            Self::I444 => &[(1, 1, 1), (1, 1, 1), (1, 1, 1)],
            Self::I420P10 => &[(1, 1, 2), (2, 2, 2), (2, 2, 2)],
            Self::I444P10 => &[(1, 1, 2), (1, 1, 2), (1, 1, 2)],
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "json", serde(deny_unknown_fields))]
pub struct CpuPlane {
    pub offset: usize,
    pub stride: usize,
}

pub struct CpuFrame {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub color: Option<ColorInfo>,
    pub sequence: u64,
    pub timestamp_ns: u64,
    pub bytes: Vec<u8>,
    pub planes: Vec<CpuPlane>,
}

impl fmt::Debug for CpuFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CpuFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("format", &self.format)
            .field("sequence", &self.sequence)
            .field("timestamp_ns", &self.timestamp_ns)
            .field("byte_len", &self.bytes.len())
            .field("planes", &self.planes)
            .finish()
    }
}

impl CpuFrame {
    /// Check every plane's active rows, including the last partial chroma row
    /// of odd-sized input, without requiring padding after its last active byte.
    pub fn validate(&self) -> EncoderResult<()> {
        if self.width == 0 || self.height == 0 {
            return Err(invalid_frame("Input dimensions must be positive"));
        }
        let sample_layout = self.format.planes();
        if self.planes.len() != sample_layout.len() {
            return Err(invalid_frame(
                "Input plane count does not match the pixel format",
            ));
        }
        for (plane, &(x_subsample, y_subsample, sample_bytes)) in
            self.planes.iter().zip(sample_layout)
        {
            let samples_per_row = (self.width as usize).div_ceil(x_subsample);
            let rows = (self.height as usize).div_ceil(y_subsample);
            let end = samples_per_row
                .checked_mul(sample_bytes)
                .and_then(|row_bytes| {
                    if plane.stride < row_bytes {
                        return None;
                    }
                    let last_row = plane.stride.checked_mul(rows - 1)?;
                    plane.offset.checked_add(last_row)?.checked_add(row_bytes)
                });
            if end.is_none_or(|end| end > self.bytes.len()) {
                return Err(invalid_frame(
                    "An input plane has an invalid stride or extends past the supplied bytes",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum NativeFormat {
    /// A D3D11 texture exported with a shared NT handle.
    D3d11Texture(PixelFormat),
    /// A retained, thread-transferable CVPixelBuffer reference.
    CvPixelBuffer(PixelFormat),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NativeSync {
    /// The capture provider completed writes before transfer.
    Ready,
    /// Acquire the keyed mutex before reading and release it after reads retire.
    WindowsKeyedMutex { acquire_key: u64, release_key: u64 },
    /// Wait for the supplied shared fence value before reading.
    WindowsFence {
        shared_handle: NonZeroUsize,
        value: u64,
    },
}

/// An opaque reference to the original capture owner. The last retained lease
/// releases the owner on its dropping thread.
#[derive(Clone)]
pub struct NativeResourceLease {
    _owner: Arc<Mutex<dyn Any + Send>>,
}

impl NativeResourceLease {
    fn new(owner: impl Send + 'static) -> Self {
        Self {
            _owner: Arc::new(Mutex::new(owner)),
        }
    }
}

/// One in-process, capture-owned lease. The owner retains the native surface
/// and any associated fence or lease until this value and its retained leases
/// are dropped. Keep ownership until the last asynchronous read retires.
pub struct NativeResource {
    handle: NonZeroUsize,
    synchronization: NativeSync,
    cv_pixel_buffer: bool,
    owner: NativeResourceLease,
}

impl NativeResource {
    /// Supply an OS-validated handle such as a shared D3D11 NT handle, and move
    /// in the object that keeps the handle and synchronization object valid.
    /// The owner must be safe to drop on an encoder or driver callback thread.
    pub fn new(
        handle: NonZeroUsize,
        synchronization: NativeSync,
        owner: impl Send + 'static,
    ) -> Self {
        Self {
            handle,
            synchronization,
            cv_pixel_buffer: false,
            owner: NativeResourceLease::new(owner),
        }
    }

    /// Transfer a ready Core Video pixel buffer and its capture lease.
    ///
    /// # Safety
    /// `handle` must be a live `CVPixelBufferRef`. The owner must retain the
    /// reference and its immutable pixels until dropped, and be safe to drop
    /// on an encoder or driver callback thread. No capture writes may race
    /// with the transferred lease.
    #[cfg(target_os = "macos")]
    #[allow(unsafe_code)]
    pub unsafe fn from_cv_pixel_buffer(handle: NonZeroUsize, owner: impl Send + 'static) -> Self {
        Self {
            handle,
            synchronization: NativeSync::Ready,
            cv_pixel_buffer: true,
            owner: NativeResourceLease::new(owner),
        }
    }

    pub fn handle(&self) -> NonZeroUsize {
        self.handle
    }

    pub fn synchronization(&self) -> NativeSync {
        self.synchronization
    }

    /// Pin this capture generation while an importer owns a pending read or a
    /// synchronization operation whose outcome is still uncertain. Acquisition
    /// and native handle access stay with the caller's original resource.
    pub fn retain(&self) -> NativeResourceLease {
        self.owner.clone()
    }
}

impl fmt::Debug for NativeResource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeResource").finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct NativeFrame {
    pub width: u32,
    pub height: u32,
    pub format: NativeFormat,
    pub color: Option<ColorInfo>,
    pub sequence: u64,
    pub timestamp_ns: u64,
    /// D3D11 subresource to import. CVPixelBuffer uses zero.
    pub subresource_index: u32,
    pub resource: NativeResource,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "json", derive(serde::Serialize, serde::Deserialize))]
pub enum FrameKind {
    Cpu(PixelFormat),
    DmaBuf,
    Native(NativeFormat),
}

/// A captured image and its presentation time in the source's monotonic clock.
#[derive(Debug)]
pub enum EncoderFrame {
    Cpu(CpuFrame),
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    DmaBuf(DmaBufFrame),
    Native(NativeFrame),
}

impl EncoderFrame {
    /// Retain an independent read of an immutable Core Video image. The
    /// capture owner keeps the original buffer out of its recycle pool until
    /// all readers retire. Never duplicate handles that need ownership
    /// transfer or a new synchronization operation (such as a keyed mutex).
    pub fn retain_cv_pixel_buffer(&self) -> Option<Self> {
        let Self::Native(frame) = self else {
            return None;
        };
        if !frame.resource.cv_pixel_buffer || self.validate().is_err() {
            return None;
        }
        Some(Self::Native(NativeFrame {
            resource: NativeResource {
                handle: frame.resource.handle,
                synchronization: NativeSync::Ready,
                cv_pixel_buffer: true,
                owner: frame.resource.retain(),
            },
            ..*frame
        }))
    }

    pub fn kind(&self) -> FrameKind {
        match self {
            Self::Cpu(frame) => FrameKind::Cpu(frame.format),
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            Self::DmaBuf(_) => FrameKind::DmaBuf,
            Self::Native(frame) => FrameKind::Native(frame.format),
        }
    }

    pub fn dimensions(&self) -> (u32, u32) {
        match self {
            Self::Cpu(frame) => (frame.width, frame.height),
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            Self::DmaBuf(frame) => (frame.width, frame.height),
            Self::Native(frame) => (frame.width, frame.height),
        }
    }

    pub fn sequence(&self) -> u64 {
        match self {
            Self::Cpu(frame) => frame.sequence,
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            Self::DmaBuf(frame) => frame.sequence,
            Self::Native(frame) => frame.sequence,
        }
    }

    pub fn timestamp_ns(&self) -> u64 {
        match self {
            Self::Cpu(frame) => frame.timestamp_ns,
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            Self::DmaBuf(frame) => frame.timestamp_ns,
            Self::Native(frame) => frame.timestamp_ns,
        }
    }

    pub fn color(&self) -> Option<ColorInfo> {
        match self {
            Self::Cpu(frame) => frame.color,
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            Self::DmaBuf(frame) => match frame.color {
                FrameColor::Unknown => None,
                FrameColor::Srgb => Some(ColorInfo {
                    space: ColorSpace::Srgb,
                    range: ColorRange::Full,
                    hdr: None,
                }),
                FrameColor::Bt2020Pq(bytes) => Some(ColorInfo {
                    space: ColorSpace::Bt2020Pq,
                    range: ColorRange::Full,
                    hdr: HdrMetadata::from_drm_pq(&bytes),
                }),
            },
            Self::Native(frame) => frame.color,
        }
    }

    /// Check shape before use. Native backends additionally validate the actual
    /// import, format and synchronization on the expected device.
    pub fn validate(&self) -> EncoderResult<()> {
        let (width, height) = self.dimensions();
        if width == 0 || height == 0 {
            return Err(invalid_frame("Input dimensions must be positive"));
        }
        match self {
            Self::Cpu(frame) => frame.validate(),
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            Self::DmaBuf(frame)
                if frame.planes.is_empty()
                    || frame.planes.len() > 4
                    || frame.planes.iter().any(|plane| plane.pitch == 0) =>
            {
                Err(invalid_frame("The DMA-BUF plane layout is invalid"))
            }
            Self::Native(frame)
                if matches!(frame.format, NativeFormat::CvPixelBuffer(_))
                    != frame.resource.cv_pixel_buffer =>
            {
                Err(invalid_frame(
                    "The native handle type does not match the frame format",
                ))
            }
            Self::Native(frame)
                if matches!(frame.format, NativeFormat::CvPixelBuffer(_))
                    && (frame.subresource_index != 0
                        || frame.resource.synchronization() != NativeSync::Ready) =>
            {
                Err(invalid_frame(
                    "CVPixelBuffer input must be ready and use subresource zero",
                ))
            }
            _ => Ok(()),
        }
    }
}

fn invalid_frame(reason: &str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::InvalidInput, reason)
}
