//! The C bridge owns the FFmpeg objects and includes the platform's struct
//! definitions. Settings, submission state and packet ownership live in Rust.
#![allow(unsafe_code)]

use super::backend::{Options, invalid};
use super::input::Pixels;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::ptr::{self, NonNull};
use vibeshine_sdk::encoder::{
    ColorInfo, ColorRange, ColorSpace, EncoderConfig, EncoderError, EncoderErrorKind,
    EncoderResult, HdrMetadata,
};
use vibeshine_sdk::lifecycle::{CleanupFailure, CleanupResult, ProviderContext};
use vibeshine_sdk::logging::FailureAction;
#[cfg(target_os = "windows")]
use vibeshine_sdk::logging::Level;

#[cfg(target_os = "windows")]
use crate::amf_gate::{self, Permit, Runtime};

include!("dispatch.rs");

#[path = "vaapi_rc.rs"]
mod vaapi_rc;

#[cfg(vibeshine_ffmpeg_cuda)]
#[path = "cuda.rs"]
mod cuda;
#[cfg(vibeshine_ffmpeg_cuda)]
pub(super) use cuda::{CudaConvert, CudaFailure};

#[cfg(vibeshine_ffmpeg_dma)]
#[path = "dmabuf.rs"]
mod dmabuf;
#[cfg(vibeshine_ffmpeg_dma)]
pub(super) use dmabuf::{DmaMetadata, DmaSubmission};

#[cfg(target_os = "linux")]
#[path = "probe_device.rs"]
mod probe_device;

#[repr(C)]
struct NativeSettings {
    width: c_int,
    height: c_int,
    fps_num: c_int,
    fps_den: c_int,
    bitrate: i64,
    buffer_size: c_int,
    slices: c_int,
    refs: c_int,
    gop: c_int,
    low_delay: c_int,
    format: *const c_char,
    hardware_format: *const c_char,
    device_type: *const c_char,
    device: *const c_char,
    d3d11_device: *mut c_void,
    matrix: c_int,
    primaries: c_int,
    transfer: c_int,
    full: c_int,
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    dma_buf_input: c_int,
}

#[repr(C)]
struct NativeOption {
    key: *const c_char,
    value: *const c_char,
    required: c_int,
}

#[repr(C)]
struct NativeHdr {
    primaries: [[u32; 2]; 3],
    white: [u32; 2],
    max_luminance: u32,
    min_luminance: u32,
    max_cll: u32,
    max_fall: u32,
}

impl From<HdrMetadata> for NativeHdr {
    fn from(value: HdrMetadata) -> Self {
        fn xy(point: vibeshine_sdk::encoder::Chromaticity) -> [u32; 2] {
            [u32::from(point.x), u32::from(point.y)]
        }
        Self {
            primaries: value.primaries.map(xy),
            white: xy(value.white_point),
            max_luminance: value.max_mastering_luminance,
            min_luminance: value.min_mastering_luminance,
            max_cll: u32::from(value.max_content_light_level),
            max_fall: u32::from(value.max_frame_average_light_level),
        }
    }
}

#[repr(C)]
struct NativePacket {
    data: *const u8,
    size: c_int,
    pts: i64,
    key: c_int,
}

#[cfg(target_os = "windows")]
#[repr(C)]
struct ProbeVideo {
    width: c_int,
    height: c_int,
    depth: c_int,
    chroma_shift: c_int,
    matrix: c_int,
    primaries: c_int,
    transfer: c_int,
    full: c_int,
    diffuse: c_int,
    highlight: c_int,
}

encoder_api! {
    fn vibe_has_codec(name: *const c_char) -> c_int;
    fn vibe_encoder_open(
        encoder: *mut *mut c_void,
        name: *const c_char,
        settings: *const NativeSettings,
        options: *const NativeOption,
        option_count: usize,
        vaapi_policy: *const vaapi_rc::Policy,
        codec_open_failed: *mut c_int,
        #[cfg(target_os = "windows")] amf_main10_compatibility: *mut c_int,
    ) -> c_int;
    fn vibe_encoder_free(encoder: *mut c_void);
    fn vibe_encoder_submit(
        encoder: *mut c_void,
        planes: *const *const u8,
        strides: *const c_int,
        format: *const c_char,
        input_full: c_int,
        input_matrix: c_int,
        width: c_int,
        height: c_int,
        pts: i64,
        force_key: c_int,
        hdr: *const NativeHdr,
    ) -> c_int;
    fn vibe_encoder_flush(encoder: *mut c_void) -> c_int;
    fn vibe_encoder_retire_svt(encoder: *mut c_void) -> c_int;
    fn vibe_encoder_poll(encoder: *mut c_void, packet: *mut NativePacket) -> c_int;
    fn vibe_encoder_has_deferred(encoder: *const c_void) -> c_int;
    fn vibe_encoder_decode_probe(encoder: *mut c_void, data: *const u8, size: c_int) -> c_int;
    #[cfg(target_os = "windows")]
    fn vibe_windows_decode_probe(
        codec: c_int,
        expected: *const ProbeVideo,
        data: *const u8,
        size: c_int,
    ) -> c_int;
    #[cfg(target_os = "windows")]
    fn vibe_encoder_qualify_d3d11(encoder: *mut c_void, texture: *mut c_void) -> c_int;
    #[cfg(target_os = "windows")]
    fn vibe_encoder_submit_d3d11(
        encoder: *mut c_void,
        texture: *mut c_void,
        owner: *mut c_void,
        release: unsafe extern "C" fn(*mut c_void, *mut u8),
        pts: i64,
        force_key: c_int,
        hdr: *const NativeHdr,
    ) -> c_int;
    #[cfg(target_os = "macos")]
    fn vibe_encoder_submit_cv(
        encoder: *mut c_void,
        handle: usize,
        lease: *mut c_void,
        release: unsafe extern "C" fn(*mut c_void, *mut u8),
        pts: i64,
        force_key: c_int,
        hdr: *const NativeHdr,
    ) -> c_int;
}

#[cfg(target_os = "windows")]
pub(crate) fn windows_probe_decodes(config: &EncoderConfig, bytes: &[u8]) -> bool {
    use vibeshine_sdk::encoder::{BitDepth, Chroma, Codec};

    let codec = match config.codec {
        Codec::Hevc => 0,
        Codec::Av1 => 1,
        Codec::H264 | Codec::PyroWave => return false,
    };
    let (Ok(width), Ok(height), Ok(size)) = (
        i32::try_from(config.width),
        i32::try_from(config.height),
        i32::try_from(bytes.len()),
    ) else {
        return false;
    };
    let full = config.color.range == ColorRange::Full;
    let (matrix, primaries, transfer) = color_triplet(config.color.space);
    let (diffuse, highlight) = if crate::d3d11::probe::is_scrgb_hdr(config) {
        crate::d3d11::probe::scrgb_luma(config.color.range)
    } else {
        (0, 0)
    };
    let expected = ProbeVideo {
        width,
        height,
        depth: if config.bit_depth == BitDepth::Ten {
            10
        } else {
            8
        },
        chroma_shift: i32::from(config.chroma == Chroma::Yuv420),
        matrix,
        primaries,
        transfer,
        full: i32::from(full),
        diffuse: i32::from(diffuse),
        highlight: i32::from(highlight),
    };
    // SAFETY: both borrowed buffers remain valid for the synchronous decoder.
    unsafe { vibe_windows_decode_probe(codec, &expected, bytes.as_ptr(), size) != 0 }
}

pub(super) struct Settings {
    pub codec: &'static CStr,
    pub format: &'static CStr,
    pub hardware_format: Option<&'static CStr>,
    pub device_type: Option<&'static CStr>,
    pub device: Option<CString>,
    #[cfg(target_os = "windows")]
    pub d3d11_device: *mut c_void,
    pub options: Options,
    pub slices: i32,
    pub gop: i32,
    pub low_delay: bool,
    pub bitrate: i64,
    pub buffer: i32,
}

pub(super) struct NativeEncoder(
    NonNull<c_void>,
    #[cfg(target_os = "windows")] Option<AmdLifecycle>,
);

#[cfg(target_os = "windows")]
struct AmdLifecycle {
    runtime: Runtime,
    initializing: Option<Permit>,
}

#[cfg(target_os = "macos")]
pub(super) type CvLease =
    std::sync::Arc<std::sync::Mutex<Option<vibeshine_sdk::encoder::NativeFrame>>>;

#[cfg(target_os = "macos")]
pub(super) enum CvSubmission {
    Accepted(CvLease),
    Busy(vibeshine_sdk::encoder::NativeFrame),
}

pub(super) enum State<T> {
    Ready(T),
    Busy,
    End,
}

pub(super) struct Packet {
    pub bytes: Vec<u8>,
    pub pts: i64,
    pub keyframe: bool,
}

impl NativeEncoder {
    pub fn open(
        settings: &Settings,
        config: &EncoderConfig,
        provider: &ProviderContext,
        #[cfg(target_os = "windows")] amd_startup: Option<&Permit>,
    ) -> EncoderResult<Self> {
        let (matrix, primaries, transfer) = color_triplet(config.color.space);
        let limit = |_| invalid("Dimensions or frame rate exceed the codec API range");
        let context = NativeSettings {
            width: i32::try_from(config.width).map_err(limit)?,
            height: i32::try_from(config.height).map_err(limit)?,
            fps_num: i32::try_from(config.frame_rate.numerator).map_err(limit)?,
            fps_den: i32::try_from(config.frame_rate.denominator).map_err(limit)?,
            bitrate: settings.bitrate,
            buffer_size: settings.buffer,
            slices: settings.slices,
            refs: i32::from(config.max_reference_frames),
            gop: settings.gop,
            low_delay: i32::from(settings.low_delay),
            format: settings.format.as_ptr(),
            hardware_format: settings.hardware_format.map_or(ptr::null(), CStr::as_ptr),
            device_type: settings.device_type.map_or(ptr::null(), CStr::as_ptr),
            device: settings.device.as_deref().map_or(ptr::null(), CStr::as_ptr),
            #[cfg(target_os = "windows")]
            d3d11_device: settings.d3d11_device,
            #[cfg(not(target_os = "windows"))]
            d3d11_device: ptr::null_mut(),
            matrix,
            primaries,
            transfer,
            full: i32::from(config.color.range == ColorRange::Full),
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            dma_buf_input: i32::from(config.input == vibeshine_sdk::encoder::FrameKind::DmaBuf),
        };
        let options = settings
            .options
            .iter()
            .map(|(key, (value, required))| {
                let invalid_option = |_| invalid("A codec tuning value contains an invalid byte");
                Ok((
                    CString::new(*key).map_err(invalid_option)?,
                    CString::new(value.as_str()).map_err(invalid_option)?,
                    *required,
                ))
            })
            .collect::<EncoderResult<Vec<_>>>()?;
        let options_view = options
            .iter()
            .map(|(key, value, required)| NativeOption {
                key: key.as_ptr(),
                value: value.as_ptr(),
                required: i32::from(*required),
            })
            .collect::<Vec<_>>();
        let mut vaapi = (settings.device_type == Some(c"vaapi"))
            .then(|| vaapi_rc::Configuration::from_request(config, settings.slices))
            .transpose()?;
        let attempt = |vaapi: Option<&mut vaapi_rc::Configuration>| {
            let mut raw = ptr::null_mut();
            let mut codec_open_failed = 0;
            #[cfg(target_os = "windows")]
            let mut amf_main10_compatibility = 0;
            let policy = vaapi.map(vaapi_rc::Configuration::policy);
            // String, option and callback storage stays alive through open.
            // The shim copies options and returns one owned handle on success.
            let mut open = || unsafe {
                vibe_encoder_open(
                    &mut raw,
                    settings.codec.as_ptr(),
                    &context,
                    options_view.as_ptr(),
                    options_view.len(),
                    policy.as_ref().map_or(ptr::null(), ptr::from_ref),
                    &mut codec_open_failed,
                    #[cfg(target_os = "windows")]
                    &mut amf_main10_compatibility,
                )
            };
            #[cfg(target_os = "windows")]
            let status = match amd_startup {
                Some(permit) => {
                    amf_gate::start_call(permit, open).map_err(|error| (error, false))?
                }
                None => open(),
            };
            #[cfg(not(target_os = "windows"))]
            let status = open();
            #[cfg(target_os = "windows")]
            log_amf_main10(provider, amf_main10_compatibility, status);
            #[cfg(target_os = "windows")]
            if raw.is_null()
                && let Some(permit) = amd_startup
            {
                amf_gate::check_startup(permit).map_err(|error| (error, false))?;
            }
            NonNull::new(raw)
                .map(|pointer| {
                    Self(
                        pointer,
                        #[cfg(target_os = "windows")]
                        None,
                    )
                })
                .ok_or_else(|| {
                    (
                        codec_error(
                            EncoderErrorKind::Unavailable,
                            "configuration or device creation",
                            status,
                        ),
                        codec_open_failed != 0,
                    )
                })
        };
        let mut opened = attempt(vaapi.as_mut());
        if let Err((error, true)) = &opened
            && !provider.cancellation().is_cancelled()
            && let Some(vaapi) = vaapi.as_mut()
            && vaapi.retry_normal()
        {
            error.warn_action(
                provider.logger(),
                "encoder.open",
                FailureAction::UseFallback,
                "VA-API could not open its low-power entrypoint",
                "The encoder will retry the verified normal entrypoint with compatible rate control.",
            );
            opened = attempt(Some(vaapi));
        }
        let encoder = opened.map_err(|(error, _)| match &mut vaapi {
            Some(vaapi) => vaapi.open_error(error),
            None => error,
        })?;
        if let Some(vaapi) = vaapi {
            vaapi.log_open(provider.logger());
        }
        Ok(encoder)
    }

    #[cfg(target_os = "windows")]
    pub(super) fn bind_amd(&mut self, amd: Option<(Runtime, Permit)>) -> EncoderResult<()> {
        if let Some((runtime, permit)) = amd {
            let eligible = amf_gate::check_startup(&permit);
            self.1 = Some(AmdLifecycle {
                runtime,
                initializing: Some(permit),
            });
            eligible?;
        }
        Ok(())
    }

    #[cfg(target_os = "windows")]
    pub(super) fn finish_amd_start(&mut self) -> EncoderResult<()> {
        if let Some(lifecycle) = &mut self.1
            && let Some(permit) = lifecycle.initializing.as_ref()
        {
            amf_gate::check_startup(permit)?;
            lifecycle.initializing.take();
        }
        Ok(())
    }

    fn observe_driver<T>(&self, operation: impl FnOnce() -> T) -> T {
        #[cfg(target_os = "windows")]
        if let Some(lifecycle) = &self.1 {
            return lifecycle.runtime.observe(operation);
        }
        operation()
    }

    pub fn submit(
        &mut self,
        pixels: &Pixels<'_>,
        pts: i64,
        keyframe: bool,
        hdr: Option<HdrMetadata>,
    ) -> EncoderResult<State<()>> {
        let hdr = hdr.map(NativeHdr::from);
        let (matrix, _, _) = color_triplet(pixels.color.space);
        // Pixels holds the source and validated active spans through this call.
        // The shim copies the pixels before returning, including on hardware routes.
        let code = self.observe_driver(|| unsafe {
            vibe_encoder_submit(
                self.0.as_ptr(),
                pixels.planes.as_ptr(),
                pixels.strides.as_ptr(),
                pixels.format.as_ptr(),
                i32::from(pixels.color.range == ColorRange::Full),
                matrix,
                pixels.width,
                pixels.height,
                pts,
                i32::from(keyframe),
                hdr.as_ref().map_or(ptr::null(), ptr::from_ref),
            )
        });
        status(code, "frame submission")
    }

    #[cfg(target_os = "windows")]
    pub fn qualify_d3d11(
        &mut self,
        texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    ) -> EncoderResult<()> {
        use windows::core::Interface;

        // The surface is an owned, independent test allocation on the codec device.
        let qualify = || unsafe { vibe_encoder_qualify_d3d11(self.0.as_ptr(), texture.as_raw()) };
        let code = match self.1.as_ref().and_then(|amd| amd.initializing.as_ref()) {
            Some(permit) => {
                let code = amf_gate::start_call(permit, qualify)?;
                amf_gate::check_startup(permit)?;
                code
            }
            None => self.observe_driver(qualify),
        };
        (code == 0).then_some(()).ok_or_else(|| {
            codec_error(
                EncoderErrorKind::Unavailable,
                "D3D11 direct input probe",
                code,
            )
        })
    }

    #[cfg(target_os = "windows")]
    pub fn submit_d3d11(
        &mut self,
        texture: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
        pts: i64,
        keyframe: bool,
        hdr: Option<HdrMetadata>,
    ) -> EncoderResult<State<()>> {
        use windows::{Win32::Graphics::Direct3D11::ID3D11Texture2D, core::Interface};

        unsafe extern "C" fn release(owner: *mut c_void, _data: *mut u8) {
            // SAFETY: Each transfer carries one Box, released by the AVBuffer
            // or by the bridge when allocating the AVBuffer fails.
            unsafe { drop(Box::from_raw(owner.cast::<ID3D11Texture2D>())) };
        }

        let owner = Box::into_raw(Box::new(texture.clone())).cast();
        let hdr = hdr.map(NativeHdr::from);
        // The texture and its independent conversion output are valid on the
        // encoder's D3D11 adapter. C takes ownership of the cloned COM reference.
        let code = self.observe_driver(|| unsafe {
            vibe_encoder_submit_d3d11(
                self.0.as_ptr(),
                texture.as_raw(),
                owner,
                release,
                pts,
                i32::from(keyframe),
                hdr.as_ref().map_or(ptr::null(), ptr::from_ref),
            )
        });
        status(code, "D3D11 texture submission")
    }

    #[cfg(target_os = "macos")]
    pub fn submit_cv(
        &mut self,
        frame: vibeshine_sdk::encoder::NativeFrame,
        pts: i64,
        keyframe: bool,
        hdr: Option<HdrMetadata>,
    ) -> EncoderResult<State<CvSubmission>> {
        use std::sync::{Arc, Mutex};
        unsafe extern "C" fn release(opaque: *mut c_void, _data: *mut u8) {
            // The bridge calls this once for the AVBuffer, or once on failed allocation.
            let _ = std::panic::catch_unwind(|| unsafe {
                drop(Box::from_raw(opaque.cast::<CvLease>()))
            });
        }
        let handle = frame.resource.handle().get();
        let lease = Arc::new(Mutex::new(Some(frame)));
        let opaque = Box::into_raw(Box::new(Arc::clone(&lease))).cast();
        let hdr = hdr.map(NativeHdr::from);
        // The adapter takes ownership of the opaque Box on every return path.
        let code = unsafe {
            vibe_encoder_submit_cv(
                self.0.as_ptr(),
                handle,
                opaque,
                release,
                pts,
                i32::from(keyframe),
                hdr.as_ref().map_or(ptr::null(), ptr::from_ref),
            )
        };
        match status(code, "CVPixelBuffer submission")? {
            State::Ready(()) => Ok(State::Ready(CvSubmission::Accepted(lease))),
            State::Busy => {
                let frame = lease
                    .lock()
                    .unwrap()
                    .take()
                    .expect("unaccepted input still owns its lease");
                Ok(State::Ready(CvSubmission::Busy(frame)))
            }
            State::End => Ok(State::End),
        }
    }

    pub fn has_deferred(&self) -> bool {
        // SAFETY: The encoder still owns its prepared frames on this worker.
        unsafe { vibe_encoder_has_deferred(self.0.as_ptr()) != 0 }
    }

    pub fn flush(&mut self) -> EncoderResult<State<()>> {
        // The handle stays owned on this provider thread.
        status(
            self.observe_driver(|| unsafe { vibe_encoder_flush(self.0.as_ptr()) }),
            "drain",
        )
    }

    pub fn retire_svt(&mut self) -> CleanupResult {
        use std::time::{Duration, Instant};

        let deadline = Instant::now() + Duration::from_millis(100);
        loop {
            // SAFETY: Retirement is on the existing provider worker with
            // exclusive ownership. The host bounds its wait on that worker.
            match unsafe { vibe_encoder_retire_svt(self.0.as_ptr()) } {
                0 => return Ok(()),
                1 if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(1)),
                1 => {
                    return Err(CleanupFailure::new(
                        "SVT-AV1 did not reach end of stream before the retirement deadline",
                    ));
                }
                status => {
                    return Err(CleanupFailure::new(format!(
                        "FFmpeg could not retire SVT-AV1 (status {status})"
                    )));
                }
            }
        }
    }

    pub fn poll(&mut self) -> EncoderResult<State<Packet>> {
        let mut raw = NativePacket {
            data: ptr::null(),
            size: 0,
            pts: 0,
            key: 0,
        };
        // On success the packet remains readable until the next call on this instance.
        let code = self.observe_driver(|| unsafe { vibe_encoder_poll(self.0.as_ptr(), &mut raw) });
        match status(code, "packet read")? {
            State::Ready(()) => {
                if raw.data.is_null() || !(1..=64 * 1024 * 1024).contains(&raw.size) {
                    return Err(codec_error(
                        EncoderErrorKind::Failed,
                        "packet bounds",
                        raw.size,
                    ));
                }
                // Copy before releasing the native packet or allowing another receive.
                let bytes =
                    unsafe { std::slice::from_raw_parts(raw.data, raw.size as usize) }.to_vec();
                Ok(State::Ready(Packet {
                    bytes,
                    pts: raw.pts,
                    keyframe: raw.key != 0,
                }))
            }
            State::Busy => Ok(State::Busy),
            State::End => Ok(State::End),
        }
    }

    pub fn decodes(&self, bytes: &[u8]) -> bool {
        i32::try_from(bytes.len()).is_ok_and(|length| {
            // The separate decoder copies the borrowed packet before decoding it.
            unsafe { vibe_encoder_decode_probe(self.0.as_ptr(), bytes.as_ptr(), length) != 0 }
        })
    }
}

#[cfg(target_os = "windows")]
fn log_amf_main10(provider: &ProviderContext, compatibility: c_int, status: c_int) {
    // See enum vibe_amf_main10_result in abi.h.
    match compatibility {
        1 if status >= 0 => {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                provider.logger().log(Level::Info, "FFmpeg opened Radeon 1002:7340 HEVC Main10 with the scoped AMF 1.4.31 compatibility override")
            }));
        }
        1 => codec_error(EncoderErrorKind::Unavailable, "AMF Main10 compatibility open", status)
            .warn(
                provider.logger(),
                "encoder.open",
                "FFmpeg could not open HEVC Main10 after the AMF compatibility check",
                "The host can assess another compatible encoder.",
            ),
        2 => EncoderError::new(
            EncoderErrorKind::Unavailable,
            "FFmpeg could not retain a private AMF device context derived from the verified Radeon adapter",
        )
        .warn_action(
            provider.logger(),
            "encoder.open",
            FailureAction::Degrade,
            "FFmpeg could not apply the AMF Main10 compatibility override",
            "The encoder attempt uses the normal FFmpeg driver check.",
        ),
        _ => (),
    }
}

impl Drop for NativeEncoder {
    fn drop(&mut self) {
        // Returned handles are owned exclusively by this instance.
        let free = || unsafe { vibe_encoder_free(self.0.as_ptr()) };
        #[cfg(target_os = "windows")]
        if let Some(mut amd) = self.1.take() {
            amd.runtime.mark_retiring();
            let permit = amd
                .initializing
                .take()
                .map_or_else(|| amd.runtime.retirement(), Ok);
            match permit {
                Ok(permit) => match amf_gate::call(&permit, free) {
                    Ok(()) => {
                        if let Err(error) = amf_gate::ensure_eligible(&permit) {
                            amd.runtime.warn_stall(&error);
                        }
                    }
                    Err(error) => amd.runtime.warn_retained(&error),
                },
                Err(error) => amd.runtime.warn_retained(&error),
            }
            return;
        }
        free();
    }
}

pub(super) fn has(name: &CStr) -> bool {
    // FFmpeg accepts a NUL-terminated codec identifier and retains no reference.
    unsafe { vibe_has_codec(name.as_ptr()) != 0 }
}

fn status(code: c_int, operation: &str) -> EncoderResult<State<()>> {
    match code {
        0 => Ok(State::Ready(())),
        1 => Ok(State::Busy),
        2 => Ok(State::End),
        _ => Err(codec_error(EncoderErrorKind::Failed, operation, code)),
    }
}

fn codec_error(kind: EncoderErrorKind, operation: &str, code: c_int) -> EncoderError {
    EncoderError::new(kind, format!("FFmpeg {operation} failed with code {code}"))
}

pub(super) fn default_source() -> ColorInfo {
    ColorInfo {
        range: ColorRange::Full,
        space: ColorSpace::Srgb,
        hdr: None,
    }
}

pub(super) fn color_triplet(space: ColorSpace) -> (i32, i32, i32) {
    // FFmpeg's public AVColorSpace, AVColorPrimaries, AVColorTransferCharacteristic enums.
    match space {
        ColorSpace::Srgb => (1, 1, 13),
        ColorSpace::Bt601 => (5, 5, 6),
        ColorSpace::Bt709 => (1, 1, 1),
        ColorSpace::Bt2020 => (9, 9, 14),
        ColorSpace::Bt2020Pq => (9, 9, 16),
    }
}
