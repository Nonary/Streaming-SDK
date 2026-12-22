//! Exercise real DMA-BUF conversion and independently decode the NVENC output.
//! The fixture's only DRM resources are offscreen allocations.
use super::{DmaBufFrame, DmaPath, Error, FrameColor, Kind};
use crate::nvenc::{ID, Session};
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::ptr::null_mut;
use std::sync::{Arc, Mutex};
use vibeshine_sdk::encoder::{
    BitDepth, Chroma, Codec, ColorSpace, EncoderConfig, EncoderControl, EncoderFrame,
    EncoderSession, FrameKind, FrameRate, RtxHdrSettings, SubmitResult,
};
use vibeshine_sdk::lifecycle::ProviderScope;
use vibeshine_sdk::logging::{Diagnostic, FailureAction, Logger};
use vibeshine_sdk::outcome::Decision;
use vibeshine_sdk::stream::dmabuf::DmaBufPlane;

type Handle = *mut c_void;
const SIZE: u32 = 128;
const WIDTH: u32 = 640;
const HEIGHT: u32 = 360;

struct GbmBuffer {
    device: Handle,
    buffer: Handle,
    destroy_device: unsafe extern "C" fn(Handle),
    destroy_buffer: unsafe extern "C" fn(Handle),
}

impl Drop for GbmBuffer {
    fn drop(&mut self) {
        // SAFETY: The device and buffer were opened in this fixture and no
        // other owner will destroy them.
        unsafe {
            if !self.buffer.is_null() {
                (self.destroy_buffer)(self.buffer);
            }
            (self.destroy_device)(self.device);
        }
    }
}

fn test_frame(source_node: &str, ten_bit: bool) -> DmaBufFrame {
    test_frame_with_rgb(source_node, ten_bit, |colour| colour)
}

fn test_frame_with_rgb(
    source_node: &str,
    ten_bit: bool,
    transform: impl Fn([u32; 3]) -> [u32; 3],
) -> DmaBufFrame {
    let render = OpenOptions::new()
        .read(true)
        .write(true)
        .open(source_node)
        .unwrap();
    let gbm = unsafe { libloading::Library::new("libgbm.so.1") }.unwrap();
    macro_rules! gbm {
        ($name:literal, $signature:ty) => {
            // SAFETY: The test passes live platform-owned handles to exact GBM ABI signatures.
            *unsafe { gbm.get::<$signature>(concat!($name, "\0").as_bytes()) }.unwrap()
        };
    }
    let create_device = gbm!("gbm_create_device", unsafe extern "C" fn(i32) -> Handle);
    let destroy_device = gbm!("gbm_device_destroy", unsafe extern "C" fn(Handle));
    let create_buffer = gbm!(
        "gbm_bo_create",
        unsafe extern "C" fn(Handle, u32, u32, u32, u32) -> Handle
    );
    let destroy_buffer = gbm!("gbm_bo_destroy", unsafe extern "C" fn(Handle));
    let map = gbm!(
        "gbm_bo_map",
        unsafe extern "C" fn(Handle, u32, u32, u32, u32, u32, *mut u32, *mut Handle) -> Handle
    );
    let unmap = gbm!("gbm_bo_unmap", unsafe extern "C" fn(Handle, Handle));
    let fd = gbm!(
        "gbm_bo_get_fd_for_plane",
        unsafe extern "C" fn(Handle, i32) -> i32
    );
    let offset = gbm!(
        "gbm_bo_get_offset",
        unsafe extern "C" fn(Handle, i32) -> u32
    );
    let pitch = gbm!(
        "gbm_bo_get_stride_for_plane",
        unsafe extern "C" fn(Handle, i32) -> u32
    );
    let modifier = gbm!("gbm_bo_get_modifier", unsafe extern "C" fn(Handle) -> u64);
    let fourcc = u32::from_le_bytes(if ten_bit { *b"AR30" } else { *b"XR24" });
    let device = unsafe { create_device(render.as_raw_fd()) };
    assert!(!device.is_null(), "open offscreen renderer");
    let allocation = GbmBuffer {
        buffer: unsafe { create_buffer(device, SIZE, SIZE, fourcc, (1 << 0) | (1 << 4)) },
        device,
        destroy_buffer,
        destroy_device,
    };
    assert!(
        !allocation.buffer.is_null(),
        "allocate offscreen packed RGB"
    );
    let mut stride = 0;
    let mut mapped = null_mut();
    let pixels = unsafe {
        map(
            allocation.buffer,
            0,
            0,
            SIZE,
            SIZE,
            2,
            &mut stride,
            &mut mapped,
        )
    };
    assert!(!pixels.is_null());
    assert!(stride >= SIZE * 4);
    for y in 0..SIZE {
        let [red, green, blue] = transform(match y / (SIZE / 4) {
            0 => [0, 0, 0],
            1 => [1023, 0, 0],
            2 => [0, 0, 1023],
            _ => [1023, 1023, 1023],
        });
        let packed: u32 = if ten_bit {
            0xc000_0000 | red << 20 | green << 10 | blue
        } else {
            0xff00_0000 | (red >> 2) << 16 | (green >> 2) << 8 | (blue >> 2)
        };
        // SAFETY: each row is inside the mapped GBM allocation through unmap.
        let row = unsafe {
            std::slice::from_raw_parts_mut(
                pixels.cast::<u8>().add(y as usize * stride as usize),
                SIZE as usize * 4,
            )
        };
        for pixel in row.as_chunks_mut::<4>().0 {
            *pixel = packed.to_le_bytes();
        }
    }
    unsafe { unmap(allocation.buffer, mapped) };
    let raw = unsafe { fd(allocation.buffer, 0) };
    assert!(raw >= 0, "export offscreen buffer");
    let dma_buf = unsafe { OwnedFd::from_raw_fd(raw) };
    let acquire_fence = export_fence(&dma_buf);
    DmaBufFrame {
        width: SIZE,
        height: SIZE,
        fourcc,
        modifier: unsafe { modifier(allocation.buffer) },
        sequence: 7,
        timestamp_ns: 1234,
        color: if ten_bit {
            FrameColor::Bt2020Pq([0; 32])
        } else {
            FrameColor::Srgb
        },
        gamma_lut: None,
        planes: vec![DmaBufPlane {
            dma_buf,
            acquire_fence: Some(acquire_fence),
            offset: unsafe { offset(allocation.buffer, 0) },
            pitch: unsafe { pitch(allocation.buffer, 0) },
        }],
    }
}

fn export_fence(dma_buf: &OwnedFd) -> OwnedFd {
    use rustix::ioctl::{Updater, ioctl, opcode};
    #[repr(C)]
    struct ExportFence {
        flags: u32,
        fd: i32,
    }
    const EXPORT_SYNC_FILE: rustix::ioctl::Opcode = opcode::read_write::<ExportFence>(b'b', 2);
    let mut exported = ExportFence { flags: 1, fd: -1 };
    // SAFETY: The Linux DMA-BUF ioctl returns a privately owned sync-file fd.
    unsafe { ioctl(dma_buf, Updater::<EXPORT_SYNC_FILE, _>::new(&mut exported)) }.unwrap();
    assert!(exported.fd >= 0);
    unsafe { OwnedFd::from_raw_fd(exported.fd) }
}

fn decode(input_format: &str, pixel_format: &str, packet: &[u8]) -> Vec<u8> {
    let mut ffmpeg = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-f",
            input_format,
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            pixel_format,
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ffmpeg is required by native NVENC qualification");
    ffmpeg.stdin.take().unwrap().write_all(packet).unwrap();
    let output = ffmpeg.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "decode failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn decoded_sample(decoded: &[u8], x: usize, y: usize, ten_bit: bool) -> i32 {
    let sample = y * WIDTH as usize + x;
    if ten_bit {
        i32::from(u16::from_le_bytes(
            decoded[sample * 2..sample * 2 + 2].try_into().unwrap(),
        ))
    } else {
        i32::from(decoded[sample])
    }
}

#[test]
#[ignore = "requires the selected NVIDIA CUDA render device"]
fn native_probe_qualifies_the_effective_dmabuf_input() {
    use crate::nvenc::NvencProvider;
    use vibeshine_sdk::encoder::EncoderProvider;

    let node = std::env::var("VIBESHINE_NVENC_RENDER_NODE").expect("set the NVIDIA render node");
    let routes = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&routes);
    let logger = Logger::with_diagnostics(move |event| {
        if let Diagnostic::Log(log) = event {
            observed.lock().unwrap().push(log.message.clone());
        }
        Ok(())
    });
    for (codec, depth, space) in [
        (Codec::H264, BitDepth::Eight, ColorSpace::Bt709),
        (Codec::Hevc, BitDepth::Ten, ColorSpace::Bt2020Pq),
    ] {
        let mut config = hdr_fixture_config(node.clone());
        config.codec = codec;
        config.bit_depth = depth;
        config.color.space = space;
        let mut scope = ProviderScope::new(logger.clone());
        NvencProvider.probe(ID, &config, &scope.context()).unwrap();
        scope.finish();
    }
    let routes = routes.lock().unwrap();
    assert!(
        routes
            .iter()
            .any(|message| message.contains("through EGL and CUDA")
                || message.contains("directly into CUDA"))
    );
    assert!(
        routes
            .iter()
            .any(|message| message.contains("P010 color planes rendered with OpenGL"))
    );
}

#[cfg(vibeshine_ffmpeg_cuda)]
#[test]
#[ignore = "requires NVIDIA CUDA and FFmpeg NVENC on the selected render device"]
fn legacy_probe_after_native_dma_buf_rejection_on_another_worker() {
    use crate::{FfmpegProvider, NvencProvider};
    use vibeshine_sdk::encoder::EncoderProvider;

    let node = std::env::var("VIBESHINE_NVENC_RENDER_NODE").expect("set the NVIDIA render node");
    let mut config = hdr_fixture_config(node);
    config.codec = Codec::H264;
    config.bit_depth = BitDepth::Eight;
    config.color.space = ColorSpace::Bt709;

    let native = config.clone();
    std::thread::spawn(move || {
        let mut scope = ProviderScope::new(Logger::stderr("nvenc-retirement-fixture"));
        NvencProvider.probe(ID, &native, &scope.context()).unwrap();
        let mut session = Session::open(ID, &native, &scope.context()).unwrap();
        let mut frame = session
            .device
            .as_ref()
            .unwrap()
            .probe_dmabuf(&native)
            .unwrap();
        // Keep valid frame metadata and force the kernel to reject EGL's import.
        frame.planes[0].dma_buf = std::fs::File::open("/dev/null").unwrap().into();
        let error = session.submit(EncoderFrame::DmaBuf(frame)).unwrap_err();
        assert_eq!(error.kind(), Kind::Unsupported);
        session.cleanup().unwrap();
        scope.finish();
    })
    .join()
    .unwrap();

    std::thread::spawn(move || {
        let mut scope = ProviderScope::new(Logger::stderr("ffmpeg-nvenc-recovery-fixture"));
        FfmpegProvider::for_backends(&["nvenc_legacy"])
            .probe("nvenc_legacy", &config, &scope.context())
            .unwrap();
        scope.finish();
    })
    .join()
    .unwrap();
}

#[test]
#[ignore = "requires an NVIDIA CUDA device, a DRM source renderer and FFmpeg"]
fn p010_matches_canary_gl_sampling_and_clears_cuda_padding() {
    use super::{CU_MEMORYTYPE_DEVICE, CU_MEMORYTYPE_HOST, Copy2d};
    use std::mem::zeroed;
    use vibeshine_sdk::encoder::ColorRange;

    let node = std::env::var("VIBESHINE_NVENC_RENDER_NODE").expect("set the NVIDIA render node");
    let source = std::env::var("VIBESHINE_NVENC_SOURCE_NODE").unwrap_or_else(|_| node.clone());
    let mut config = hdr_fixture_config(node);
    config.color.space = ColorSpace::Bt709;
    config.color.range = ColorRange::Full;
    let scope = ProviderScope::new(Logger::stderr("nvenc-canary-p010"));
    let mut session = Session::open(ID, &config, &scope.context()).unwrap();
    let width = config.width as usize;
    let height = config.height as usize;

    for (index, (ten_bit, gray)) in [(false, 512), (true, 514)].into_iter().enumerate() {
        let mut frame = test_frame_with_rgb(&source, ten_bit, |_| [gray; 3]);
        frame.color = FrameColor::Srgb;
        frame.sequence += index as u64;
        frame.timestamp_ns += index as u64;
        session.control(EncoderControl::RequestKeyframe).unwrap();
        assert!(matches!(
            session.submit(EncoderFrame::DmaBuf(frame)).unwrap(),
            SubmitResult::Accepted
        ));
        let packet = session.poll().unwrap().unwrap();
        let device = session.device.as_ref().unwrap();
        assert_eq!(device.route, Some(DmaPath::GlP010));

        let mut pixels = vec![0u16; width * (height + height / 2)];
        // SAFETY: Test-only readback after the encoded frame completes. The
        // device retains the pitched P010 input until the session closes.
        assert_eq!(
            unsafe {
                (device.copy)(&Copy2d {
                    src_type: CU_MEMORYTYPE_DEVICE,
                    src_device: device.pointer,
                    src_pitch: device.pitch,
                    dst_type: CU_MEMORYTYPE_HOST,
                    dst_host: pixels.as_mut_ptr().cast(),
                    dst_pitch: width * 2,
                    width_in_bytes: width * 2,
                    height: height + height / 2,
                    ..zeroed()
                })
            },
            0
        );
        assert!(pixels.iter().all(|word| word & 63 == 0));
        assert_eq!(pixels[(height / 2) * width + width / 2] >> 6, 515);
        assert_eq!(pixels[(height / 2) * width + 32], 0);
        let chroma = width * (height + height / 4);
        assert_eq!(
            &pixels[chroma + width / 2..chroma + width / 2 + 2],
            &[512 << 6; 2]
        );
        assert_eq!(&pixels[chroma + 32..chroma + 34], &[511 << 6; 2]);
        let decoded = decode("hevc", "yuv420p10le", &packet.bytes);
        assert!((decoded_sample(&decoded, width / 2, height / 2, true) - 515).abs() <= 6);
    }
}

#[test]
#[ignore = "requires an NVIDIA CUDA device, a DRM source renderer and FFmpeg"]
fn gpu_dmabuf_without_cpu_readback() {
    let node = std::env::var("VIBESHINE_NVENC_RENDER_NODE").expect("set the NVIDIA render node");
    let source = std::env::var("VIBESHINE_NVENC_SOURCE_NODE").unwrap_or_else(|_| node.clone());
    let hdr_source =
        std::env::var("VIBESHINE_NVENC_HDR_SOURCE_NODE").unwrap_or_else(|_| source.clone());
    for (codec, chroma, ten_bit) in [
        (Codec::H264, Chroma::Yuv420, false),
        (Codec::Hevc, Chroma::Yuv420, true),
        (Codec::Hevc, Chroma::Yuv444, true),
    ] {
        let mut config = EncoderConfig::new(
            codec,
            WIDTH,
            HEIGHT,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            5_000_000,
            FrameKind::DmaBuf,
        );
        config.adapter = Some(node.clone());
        config.chroma = chroma;
        if ten_bit {
            config.bit_depth = BitDepth::Ten;
            config.color.space = ColorSpace::Bt2020Pq;
        }
        let scope = ProviderScope::new(Logger::stderr("nvenc-gpu-dmabuf-qualification"));
        let mut session = Session::open(ID, &config, &scope.context()).unwrap();
        let (input, pixel, expected) = match (chroma, ten_bit) {
            (_, false) => ("h264", "yuv420p", [16, 63, 32, 235]),
            (Chroma::Yuv420, true) => ("hevc", "yuv420p10le", [64, 294, 116, 940]),
            (Chroma::Yuv444, true) => ("hevc", "yuv444p10le", [64, 294, 116, 940]),
        };
        for index in 0..2 {
            let mut frame = test_frame(if ten_bit { &hdr_source } else { &source }, ten_bit);
            frame.sequence += index;
            frame.timestamp_ns += index;
            session.control(EncoderControl::RequestKeyframe).unwrap();
            assert!(matches!(
                session.submit(EncoderFrame::DmaBuf(frame)).unwrap(),
                SubmitResult::Accepted
            ));
            let packet = session.poll().unwrap().unwrap();
            assert_eq!(
                (packet.sequence, packet.timestamp_ns, packet.keyframe),
                (7 + index, 1234 + index, true)
            );
            let route = session.device.as_ref().unwrap().route;
            assert!(
                matches!(route, Some(DmaPath::Direct | DmaPath::Gl | DmaPath::GlP010)),
                "GPU input route: {route:?}"
            );
            let decoded = decode(input, pixel, &packet.bytes);
            assert_eq!(
                decoded_sample(&decoded, 32, 135, ten_bit),
                0,
                "letterbox luma"
            );
            for (row, expected) in [45, 135, 225, 315].into_iter().zip(expected) {
                let actual = decoded_sample(&decoded, WIDTH as usize / 2, row, ten_bit);
                assert!(
                    (actual - expected).abs() <= 8,
                    "{codec:?} {chroma:?}, row {row}: expected {expected}, got {actual}"
                );
            }
        }
    }
}

#[test]
#[ignore = "requires an NVIDIA CUDA device, a DRM source renderer and FFmpeg"]
fn unavailable_gpu_conversion_warns_once_and_keeps_nvenc_running() {
    let node = std::env::var("VIBESHINE_NVENC_RENDER_NODE").expect("set the NVIDIA render node");
    let source = std::env::var("VIBESHINE_NVENC_SOURCE_NODE").unwrap_or_else(|_| node.clone());
    let mut config = EncoderConfig::new(
        Codec::H264,
        WIDTH,
        HEIGHT,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        5_000_000,
        FrameKind::DmaBuf,
    );
    config.adapter = Some(node);
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_diagnostics({
        let warnings = Arc::clone(&warnings);
        move |record| {
            if let Diagnostic::Warning(warning) = record {
                warnings.lock().unwrap().push(warning.clone());
            }
            Ok(())
        }
    });
    let scope = ProviderScope::new(logger);
    let mut session = Session::open(ID, &config, &scope.context()).unwrap();
    session.device.as_mut().unwrap().gpu = Some(Err(Error::new(
        Kind::Unsupported,
        "Synthetic device lacks CUDA graphics interoperability",
    )
    .with_audit_id(731)));
    for index in 0..2 {
        let mut frame = test_frame(&source, false);
        frame.sequence += index;
        session.control(EncoderControl::RequestKeyframe).unwrap();
        let mut decision = Decision::default();
        assert!(matches!(
            session
                .submit_reported(EncoderFrame::DmaBuf(frame), &mut decision)
                .unwrap(),
            SubmitResult::Accepted
        ));
        decision.check_result(true).unwrap();
        let warning = decision.explanation().unwrap();
        assert_eq!(warning.action, FailureAction::UseFallback);
        assert_eq!(warning.audit_id, Some(731));
        assert!(warning.reason.contains("interoperability"));
        assert!(warning.outcome.contains("CPU staging"));
        let packet = session.poll().unwrap().unwrap();
        assert_eq!(packet.sequence, 7 + index);
        assert_eq!(
            session.device.as_ref().unwrap().route,
            Some(DmaPath::Staged)
        );
        let decoded = decode("h264", "yuv420p", &packet.bytes);
        assert!((decoded_sample(&decoded, WIDTH as usize / 2, 135, false) - 63).abs() <= 8);
    }
    let warnings = warnings.lock().unwrap();
    let fallback: Vec<_> = warnings
        .iter()
        .filter(|warning| warning.operation == "encoder.nvenc.dma_buf")
        .collect();
    assert_eq!(fallback.len(), 1);
    assert_eq!(fallback[0].action, FailureAction::UseFallback);
    assert!(fallback[0].reason.contains("interoperability"));
    assert!(fallback[0].outcome.contains("CPU staging"));
}

fn hdr_fixture_config(node: String) -> EncoderConfig {
    let mut config = EncoderConfig::new(
        Codec::Hevc,
        WIDTH,
        HEIGHT,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        5_000_000,
        FrameKind::DmaBuf,
    );
    config.adapter = Some(node);
    config.bit_depth = BitDepth::Ten;
    config.color.space = ColorSpace::Bt2020Pq;
    config
}

fn hdr_fixture_frame(session: &mut Session, source: &str, sequence: u64) -> (Vec<u8>, Decision) {
    decode_hdr_fixture_frame(session, test_frame(source, false), sequence)
}

fn decode_hdr_fixture_frame(
    session: &mut Session,
    mut frame: DmaBufFrame,
    sequence: u64,
) -> (Vec<u8>, Decision) {
    frame.sequence = sequence;
    frame.timestamp_ns = 16_666_667 * sequence;
    session.control(EncoderControl::RequestKeyframe).unwrap();
    let mut decision = Decision::default();
    assert!(matches!(
        session
            .submit_reported(EncoderFrame::DmaBuf(frame), &mut decision)
            .unwrap(),
        SubmitResult::Accepted
    ));
    decision.check_result(true).unwrap();
    let packet = session.poll().unwrap().unwrap();
    assert_eq!(
        (packet.sequence, packet.timestamp_ns, packet.keyframe),
        (sequence, 16_666_667 * sequence, true)
    );
    assert!(matches!(
        session.device.as_ref().unwrap().route,
        Some(DmaPath::Direct | DmaPath::Gl | DmaPath::GlP010)
    ));
    let source_format = if session.params.codec == Codec::Av1 {
        "obu"
    } else {
        "hevc"
    };
    let decoded_format = if session.params.chroma == Chroma::Yuv444 {
        "yuv444p10le"
    } else {
        "yuv420p10le"
    };
    (
        decode(source_format, decoded_format, &packet.bytes),
        decision,
    )
}

fn collect_warnings() -> (Logger, Arc<Mutex<Vec<vibeshine_sdk::logging::Warning>>>) {
    let warnings = Arc::new(Mutex::new(Vec::new()));
    let logger = Logger::with_diagnostics({
        let warnings = Arc::clone(&warnings);
        move |record| {
            if let Diagnostic::Warning(warning) = record {
                warnings.lock().unwrap().push(warning.clone());
            }
            Ok(())
        }
    });
    (logger, warnings)
}

#[test]
#[ignore = "requires an NVIDIA CUDA device, FFmpeg and an explicitly missing TrueHDR runtime"]
fn missing_nvidia_truehdr_warns_once_and_keeps_negotiated_pq() {
    let node = std::env::var("VIBESHINE_NVENC_RENDER_NODE").expect("set the NVIDIA render node");
    let source = std::env::var("VIBESHINE_NVENC_SOURCE_NODE").unwrap_or_else(|_| node.clone());
    let missing =
        std::env::var_os("VIBESHINE_TRUEHDR_RUNTIME").expect("set a missing runtime path");
    assert!(!std::path::Path::new(&missing).exists());
    let config = hdr_fixture_config(node);
    let (logger, diagnostics) = collect_warnings();
    let scope = ProviderScope::new(logger);
    let mut session = Session::open(ID, &config, &scope.context()).unwrap();
    let enabled = RtxHdrSettings {
        enabled: true,
        sdr_brightness: 100,
        ..RtxHdrSettings::default()
    };
    assert_eq!(
        session.control(EncoderControl::SetRtxHdr(enabled)).unwrap(),
        vibeshine_sdk::encoder::ControlResult::Applied
    );
    for sequence in 1..3 {
        let (output, decision) = hdr_fixture_frame(&mut session, &source, sequence);
        let warning = decision.explanation().unwrap();
        assert_eq!(warning.action, FailureAction::Degrade);
        assert_eq!(warning.operation, "encoder.nvenc.rtx_hdr");
        assert!(warning.outcome.contains("neutral SDR-to-PQ"));
        assert!(
            (decoded_sample(&output, 320, 315, true) - 571).abs() <= 8,
            "neutral HDR white at 200 nits"
        );
    }
    session
        .control(EncoderControl::SetRtxHdr(RtxHdrSettings::default()))
        .unwrap();
    let (disabled, decision) = hdr_fixture_frame(&mut session, &source, 3);
    assert_eq!(decision, Decision::fulfilled());
    assert_eq!(
        session.device.as_ref().unwrap().route,
        Some(DmaPath::GlP010)
    );
    assert!(
        (decoded_sample(&disabled, 320, 315, true) - 509).abs() <= 8,
        "neutral HDR white at 100 nits"
    );
    let diagnostics = diagnostics.lock().unwrap();
    let warning: Vec<_> = diagnostics
        .iter()
        .filter(|warning| warning.operation == "encoder.nvenc.rtx_hdr")
        .collect();
    assert_eq!(warning.len(), 1);
    assert_eq!(warning[0].action, FailureAction::Degrade);
    assert!(warning[0].reason.contains("runtime"));
    assert!(
        warning[0]
            .outcome
            .contains("retains the negotiated HDR format")
    );
}

#[test]
#[ignore = "requires NVIDIA TrueHDR, a CUDA render node and FFmpeg"]
fn native_nvenc_truehdr_synthesizes_pq_and_supports_live_disable() {
    let node = std::env::var("VIBESHINE_NVENC_RENDER_NODE").expect("set the NVIDIA render node");
    let source = std::env::var("VIBESHINE_NVENC_SOURCE_NODE").unwrap_or_else(|_| node.clone());
    let active = RtxHdrSettings {
        enabled: true,
        peak_brightness: 1400,
        ..RtxHdrSettings::default()
    };
    for (codec, chroma) in [
        (Codec::Hevc, Chroma::Yuv420),
        (Codec::Hevc, Chroma::Yuv444),
        (Codec::Av1, Chroma::Yuv420),
    ] {
        let mut config = hdr_fixture_config(node.clone());
        config.codec = codec;
        config.chroma = chroma;
        active.write_tuning(&mut config.tuning).unwrap();
        let (logger, diagnostics) = collect_warnings();
        let scope = ProviderScope::new(logger);
        let mut session = Session::open(ID, &config, &scope.context()).unwrap();

        let (synthesized, _) = hdr_fixture_frame(&mut session, &source, 1);
        if chroma == Chroma::Yuv420 {
            assert_eq!(
                session.device.as_ref().unwrap().route,
                Some(DmaPath::GlP010)
            );
        }
        session
            .control(EncoderControl::SetRtxHdr(RtxHdrSettings::default()))
            .unwrap();
        let (neutral, _) = hdr_fixture_frame(&mut session, &source, 2);
        if chroma == Chroma::Yuv420 {
            assert_eq!(
                session.device.as_ref().unwrap().route,
                Some(DmaPath::GlP010)
            );
        }
        let diagnostics = diagnostics.lock().unwrap();
        assert!(
            diagnostics
                .iter()
                .all(|warning| warning.operation != "encoder.nvenc.rtx_hdr"),
            "{codec:?} {chroma:?} synthesized via neutral conversion: {diagnostics:?}"
        );
        assert!((decoded_sample(&neutral, 320, 315, true) - 509).abs() <= 8);
        let changed = [45, 135, 225, 315]
            .into_iter()
            .filter(|row| {
                (decoded_sample(&synthesized, 320, *row, true)
                    - decoded_sample(&neutral, 320, *row, true))
                .abs()
                    > 12
            })
            .count();
        assert!(
            changed >= 2,
            "{codec:?} {chroma:?} TrueHDR should differ from neutral PQ on multiple swatches"
        );
    }
}

#[test]
#[ignore = "requires NVENC SDK 13 support, a DRM source renderer and ffprobe"]
fn native_nvenc_signals_live_synthesized_hdr_and_native_pq_metadata() {
    use std::time::Duration;

    let node = std::env::var("VIBESHINE_NVENC_RENDER_NODE").expect("set the NVIDIA render node");
    let source = std::env::var("VIBESHINE_NVENC_SOURCE_NODE").unwrap_or_else(|_| node.clone());
    let active = RtxHdrSettings {
        enabled: true,
        peak_brightness: 1400,
        ..RtxHdrSettings::default()
    };
    let changed = RtxHdrSettings {
        peak_brightness: 1600,
        ..active
    };
    let scope = ProviderScope::new(Logger::stderr("nvenc-hdr10-metadata"));
    for (codec, format) in [(Codec::Hevc, "hevc"), (Codec::Av1, "obu")] {
        let mut config = hdr_fixture_config(node.clone());
        config.codec = codec;
        let mut session = Session::open(ID, &config, &scope.context()).unwrap();
        assert_eq!(session.api, crate::nvenc::config::Api::V13);

        let submit = |session: &mut Session, mut frame: DmaBufFrame, sequence| {
            frame.sequence = sequence;
            frame.timestamp_ns = 16_666_667 * sequence;
            assert!(matches!(
                session.submit(EncoderFrame::DmaBuf(frame)).unwrap(),
                SubmitResult::Accepted
            ));
            let packet = session.poll().unwrap().unwrap();
            assert_eq!(packet.sequence, sequence);
            assert!(
                packet.keyframe,
                "{codec:?}, sequence {sequence}: metadata did not request an IDR"
            );
            probe_hdr_picture(format, &packet.bytes)
        };
        let native_pq = || {
            let metadata = RtxHdrSettings {
                peak_brightness: 850,
                ..active
            }
            .mastering_metadata();
            let mut payload = [0; 32];
            payload[4] = 2;
            for (offset, value) in [
                (6, metadata.primaries[0].x),
                (8, metadata.primaries[0].y),
                (10, metadata.primaries[1].x),
                (12, metadata.primaries[1].y),
                (14, metadata.primaries[2].x),
                (16, metadata.primaries[2].y),
                (18, metadata.white_point.x),
                (20, metadata.white_point.y),
                (22, 850),
                (24, 1),
                (26, 850),
                (28, 212),
            ] {
                payload[offset..offset + 2].copy_from_slice(&value.to_ne_bytes());
            }
            let mut frame = test_frame(&source, true);
            frame.color = FrameColor::Bt2020Pq(payload);
            frame
        };

        assert_hdr_values(&submit(&mut session, native_pq(), 1), 850);
        session.control(EncoderControl::SetRtxHdr(active)).unwrap();
        assert_hdr_values(&submit(&mut session, test_frame(&source, false), 2), 1400);
        session.control(EncoderControl::SetRtxHdr(changed)).unwrap();
        std::thread::sleep(Duration::from_millis(275));
        assert_hdr_values(&submit(&mut session, test_frame(&source, false), 3), 1600);
        assert_hdr_values(&submit(&mut session, native_pq(), 4), 850);
        let original_without_metadata = submit(&mut session, test_frame(&source, true), 5);
        assert_no_hdr_values(&original_without_metadata);
        assert_hdr_values(&submit(&mut session, test_frame(&source, false), 6), 1600);

        session
            .control(EncoderControl::SetRtxHdr(RtxHdrSettings::default()))
            .unwrap();
        let neutral = submit(&mut session, test_frame(&source, false), 7);
        assert_no_hdr_values(&neutral);
    }
}

fn probe_hdr_picture(format: &str, packet: &[u8]) -> String {
    let mut probe = Command::new("ffprobe")
        .args([
            "-v", "error", "-f", format, "-show_frames", "-show_entries",
            "frame=color_primaries,color_transfer:frame_side_data=side_data_type,max_luminance,max_content,max_average",
            "-of", "default=noprint_wrappers=1", "pipe:0",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("ffprobe is required by native NVENC metadata qualification");
    probe.stdin.take().unwrap().write_all(packet).unwrap();
    let output = probe.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let frame = String::from_utf8(output.stdout).unwrap();
    assert!(frame.contains("color_primaries=bt2020"), "{frame}");
    assert!(frame.contains("color_transfer=smpte2084"), "{frame}");
    frame
}

fn assert_hdr_values(frame: &str, peak: u32) {
    assert!(frame.contains("Mastering display metadata"), "{frame}");
    assert!(frame.contains("Content light level metadata"), "{frame}");
    let luminance = frame
        .lines()
        .find_map(|line| line.strip_prefix("max_luminance="))
        .unwrap();
    let (numerator, denominator) = luminance.split_once('/').unwrap();
    assert_eq!(
        numerator.parse::<u32>().unwrap(),
        peak * denominator.parse::<u32>().unwrap()
    );
    assert!(
        frame
            .lines()
            .any(|line| line == format!("max_content={peak}")),
        "{frame}"
    );
    assert!(
        frame
            .lines()
            .any(|line| line == format!("max_average={}", peak / 4)),
        "{frame}"
    );
}

fn assert_no_hdr_values(frame: &str) {
    assert!(!frame.contains("Mastering display metadata"), "{frame}");
    assert!(!frame.contains("Content light level metadata"), "{frame}");
}

#[test]
#[ignore = "requires an NVIDIA CUDA device, a DRM source renderer and FFmpeg"]
fn gamma_tracks_the_leased_frame_on_gpu_and_staged_fallback() {
    use vibeshine_sdk::stream::dmabuf::{GammaLut, GammaLutSource};
    let node = std::env::var("VIBESHINE_NVENC_RENDER_NODE").expect("set the NVIDIA render node");
    let source = std::env::var("VIBESHINE_NVENC_SOURCE_NODE").unwrap_or_else(|_| node.clone());
    let config = {
        let mut config = EncoderConfig::new(
            Codec::H264,
            WIDTH,
            HEIGHT,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            5_000_000,
            FrameKind::DmaBuf,
        );
        config.adapter = Some(node);
        config
    };
    let gamma = |blob_id, channel| {
        let entries = (0..=u16::MAX)
            .step_by(8)
            .map(|value| {
                let mut colour = [0, 0, 0];
                colour[channel] = value;
                colour
            })
            .collect();
        GammaLut::new(
            GammaLutSource {
                drm_card: 0,
                crtc_id: 7,
                blob_id,
            },
            entries,
        )
        .unwrap()
    };
    let red = gamma(42, 0);
    let blue = gamma(43, 2);
    for staged in [false, true] {
        let scope = ProviderScope::new(Logger::stderr("nvenc-gamma"));
        let mut session = Session::open(ID, &config, &scope.context()).unwrap();
        if staged {
            session.device.as_mut().unwrap().gpu = Some(Err(Error::new(
                Kind::Unsupported,
                "Synthetic device lacks CUDA graphics interoperability",
            )));
        }
        for (sequence, (lut, expected)) in [
            (None, 235),
            (Some(red.clone()), 63),
            (Some(red.clone()), 63),
            (None, 235),
            (Some(blue.clone()), 32),
        ]
        .into_iter()
        .enumerate()
        {
            let mut frame = test_frame(&source, false);
            frame.sequence = sequence as u64 + 1;
            let calibrated = lut.is_some();
            frame.gamma_lut = lut;
            session.control(EncoderControl::RequestKeyframe).unwrap();
            assert!(matches!(
                session.submit(EncoderFrame::DmaBuf(frame)).unwrap(),
                SubmitResult::Accepted
            ));
            let packet = session.poll().unwrap().unwrap();
            let route = session.device.as_ref().unwrap().route;
            if staged {
                assert_eq!(route, Some(DmaPath::Staged));
            } else if calibrated {
                assert!(matches!(
                    route,
                    Some(DmaPath::Gl | DmaPath::Direct | DmaPath::GlP010)
                ));
            }
            let picture = decode("h264", "yuv420p", &packet.bytes);
            let actual = decoded_sample(&picture, 320, 315, false);
            assert!(
                (actual - expected).abs() <= 5,
                "staged={staged}, sequence={sequence}, expected {expected}, got {actual}"
            );
        }
    }
}

#[test]
#[ignore = "requires NVIDIA TrueHDR, a CUDA render node and FFmpeg"]
fn gpu_gamma_is_applied_to_the_sdr_source_before_truehdr() {
    use vibeshine_sdk::stream::dmabuf::{GammaLut, GammaLutSource};
    let node = std::env::var("VIBESHINE_NVENC_RENDER_NODE").expect("set the NVIDIA render node");
    let source = std::env::var("VIBESHINE_NVENC_SOURCE_NODE").unwrap_or_else(|_| node.clone());
    let mut config = hdr_fixture_config(node);
    RtxHdrSettings {
        enabled: true,
        ..RtxHdrSettings::default()
    }
    .write_tuning(&mut config.tuning)
    .unwrap();
    let mut calibrated = test_frame(&source, false);
    calibrated.gamma_lut = GammaLut::new(
        GammaLutSource {
            drm_card: 0,
            crtc_id: 7,
            blob_id: 42,
        },
        vec![[0; 3], [u16::MAX, 0, 0]],
    );
    let reference = test_frame_with_rgb(&source, false, |[red, _, _]| [red, 0, 0]);
    let run = |frame| {
        let (logger, warnings) = collect_warnings();
        let scope = ProviderScope::new(logger);
        let mut session = Session::open(ID, &config, &scope.context()).unwrap();
        let (output, _) = decode_hdr_fixture_frame(&mut session, frame, 1);
        let warnings = warnings.lock().unwrap();
        assert!(
            warnings
                .iter()
                .all(|event| event.operation != "encoder.nvenc.rtx_hdr"),
            "{warnings:?}"
        );
        output
    };
    let corrected = run(calibrated);
    let reference = run(reference);
    for row in [45, 135, 225, 315] {
        let a = decoded_sample(&corrected, 320, row, true);
        let b = decoded_sample(&reference, 320, row, true);
        assert!(
            (a - b).abs() <= 10,
            "row {row}: LUT produced {a}, preadjusted source produced {b}"
        );
    }
}

#[test]
#[ignore = "requires an NVIDIA CUDA device, a DRM source renderer and FFmpeg"]
fn independently_decoded_scaled_gamma_matches_canary_texel_centers() {
    use vibeshine_sdk::stream::dmabuf::{GammaLut, GammaLutSource};
    let node = std::env::var("VIBESHINE_NVENC_RENDER_NODE").expect("set the NVIDIA render node");
    let source = std::env::var("VIBESHINE_NVENC_SOURCE_NODE").unwrap_or_else(|_| node.clone());
    let mut config = hdr_fixture_config(node);
    config.codec = Codec::H264;
    config.color.space = ColorSpace::Bt709;
    config.bit_depth = BitDepth::Eight;
    let table = GammaLut::new(
        GammaLutSource {
            drm_card: 0,
            crtc_id: 7,
            blob_id: 44,
        },
        vec![[0; 3], [0; 3], [u16::MAX; 3]],
    )
    .unwrap();
    for staged in [false, true] {
        let scope = ProviderScope::new(Logger::stderr("nvenc-scaled-gamma"));
        let mut session = Session::open(ID, &config, &scope.context()).unwrap();
        if staged {
            session.device.as_mut().unwrap().gpu = Some(Err(Error::new(
                Kind::Unsupported,
                "Synthetic device lacks CUDA graphics interoperability",
            )));
        }
        let mut frame = test_frame(&source, false);
        frame.gamma_lut = Some(table.clone());
        assert!(matches!(
            session.submit(EncoderFrame::DmaBuf(frame)).unwrap(),
            SubmitResult::Accepted
        ));
        assert_eq!(
            session.device.as_ref().unwrap().route == Some(DmaPath::Staged),
            staged
        );
        let unit = session.poll().unwrap().unwrap();
        let picture = decode("h264", "yuv420p", &unit.bytes);
        assert_eq!(
            decoded_sample(&picture, 32, 269, false),
            0,
            "uncalibrated viewport margin"
        );
        // Blue→white at source row 96. The luma viewport samples .322/.678
        // between the swatches, then the LUT maps red/green to 0/.356.
        // A source-space LUT instead leaves both endpoint values unchanged.
        for (row, expected) in [(269, 32), (270, 104)] {
            let actual = decoded_sample(&picture, 320, row, false);
            assert!(
                (actual - expected).abs() <= 8,
                "staged={staged}, row={row}: expected {expected}, got {actual}"
            );
        }
        let chroma_size = WIDTH as usize * HEIGHT as usize / 4;
        let plane = WIDTH as usize * HEIGHT as usize;
        for (row, expected_u, expected_v) in [(134, 240, 118), (135, 160, 125)] {
            let offset = row * WIDTH as usize / 2 + WIDTH as usize / 4;
            let u = i32::from(picture[plane + offset]);
            let v = i32::from(picture[plane + chroma_size + offset]);
            assert!(
                (u - expected_u).abs() <= 8 && (v - expected_v).abs() <= 8,
                "staged={staged}, UV row={row}: expected {expected_u}/{expected_v}, got {u}/{v}"
            );
        }
    }
}

#[test]
#[ignore = "requires an NVIDIA CUDA device, a DRM source renderer and FFmpeg"]
fn independently_decoded_scaled_neutral_hdr_filters_full_source_pq() {
    use vibeshine_sdk::encoder::TuningValue;
    use vibeshine_sdk::stream::dmabuf::{GammaLut, GammaLutSource};
    let node = std::env::var("VIBESHINE_NVENC_RENDER_NODE").expect("set the NVIDIA render node");
    let source = std::env::var("VIBESHINE_NVENC_SOURCE_NODE").unwrap_or_else(|_| node.clone());
    let mut config = hdr_fixture_config(node);
    config
        .tuning
        .insert("rtx_hdr".into(), TuningValue::Bool(true));
    RtxHdrSettings::default()
        .write_tuning(&mut config.tuning)
        .unwrap();
    let mut frame = test_frame(&source, false);
    frame.gamma_lut = GammaLut::new(
        GammaLutSource {
            drm_card: 0,
            crtc_id: 7,
            blob_id: 45,
        },
        vec![[0; 3], [0; 3], [u16::MAX; 3]],
    );
    let scope = ProviderScope::new(Logger::stderr("nvenc-scaled-neutral"));
    let mut session = Session::open(ID, &config, &scope.context()).unwrap();
    let (picture, _) = decode_hdr_fixture_frame(&mut session, frame, 1);
    assert_eq!(
        session.device.as_ref().unwrap().route,
        Some(DmaPath::GlP010)
    );
    // The full-resolution PQ blue and white yield nominal Y=237 and Y=509.
    // Filtering those RGB10 values at the donor centers gives the two mixed
    // luma values below. Applying the LUT and PQ after scaling RGB does not.
    for (row, expected) in [(268, 237), (269, 325), (270, 422), (271, 509)] {
        let actual = decoded_sample(&picture, 320, row, true);
        assert!(
            (actual - expected).abs() <= 10,
            "row {row}: expected PQ Y={expected}, got {actual}"
        );
    }
}
