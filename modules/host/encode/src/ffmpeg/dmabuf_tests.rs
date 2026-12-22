#![allow(unsafe_code)]

use super::*;
use libloading::Library;
use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::process::{Command, Stdio};
use std::ptr;
use vibeshine_sdk::encoder::{ColorRange, FrameRate};
use vibeshine_sdk::lifecycle::ProviderScope;
use vibeshine_sdk::stream::dmabuf::{DmaBufFrame, DmaBufPlane, FrameColor};

fn acquire_fence(dma_buf: &OwnedFd) -> OwnedFd {
    #[repr(C)]
    struct ExportFence {
        flags: u32,
        fd: i32,
    }
    const EXPORT_SYNC_FILE: rustix::ioctl::Opcode =
        rustix::ioctl::opcode::read_write::<ExportFence>(b'b', 2);
    let mut fence = ExportFence { flags: 1, fd: -1 };
    // SAFETY: the kernel writes the new sync-file descriptor into this ABI struct.
    unsafe {
        rustix::ioctl::ioctl(
            dma_buf,
            rustix::ioctl::Updater::<EXPORT_SYNC_FILE, _>::new(&mut fence),
        )
    }
    .expect("export a DMA-BUF acquire fence");
    assert!(fence.fd >= 0);
    unsafe { OwnedFd::from_raw_fd(fence.fd) }
}

fn cpu_write(dma_buf: &OwnedFd, end: bool) {
    const DMA_BUF_SYNC: rustix::ioctl::Opcode = rustix::ioctl::opcode::write::<u64>(b'b', 0);
    let flags = 2u64 | if end { 4 } else { 0 }; // DMA_BUF_SYNC_WRITE | START/END
    assert_eq!(
        unsafe { libc::ioctl(dma_buf.as_raw_fd(), DMA_BUF_SYNC as _, &flags) },
        0
    );
}

fn picture(adapter: &str, width: u32, height: u32, depth: BitDepth, cuda: bool) -> DmaBufFrame {
    type Handle = *mut c_void;
    let render = OpenOptions::new()
        .read(true)
        .write(true)
        .open(adapter)
        .unwrap();
    let library = unsafe { Library::new("libgbm.so.1") }.unwrap();
    macro_rules! gbm {
        ($name:literal, $signature:ty) => {
            *unsafe { library.get::<$signature>(concat!($name, "\0").as_bytes()) }.unwrap()
        };
    }
    let create = gbm!("gbm_create_device", unsafe extern "C" fn(i32) -> Handle);
    let free_device = gbm!("gbm_device_destroy", unsafe extern "C" fn(Handle));
    let alloc = gbm!(
        "gbm_bo_create",
        unsafe extern "C" fn(Handle, u32, u32, u32, u32) -> Handle
    );
    let free_bo = gbm!("gbm_bo_destroy", unsafe extern "C" fn(Handle));
    let map = gbm!(
        "gbm_bo_map",
        unsafe extern "C" fn(Handle, u32, u32, u32, u32, u32, *mut u32, *mut Handle) -> Handle
    );
    let unmap = gbm!("gbm_bo_unmap", unsafe extern "C" fn(Handle, Handle));
    let export = gbm!(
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
    let device = unsafe { create(render.as_raw_fd()) };
    assert!(!device.is_null());
    let (fourcc, color, red, green, use_flags) = match depth {
        BitDepth::Eight => (
            *b"XR24",
            FrameColor::Srgb,
            [0, 0, 255, 255],
            [0, 255, 0, 255],
            (1 << 0) | (1 << 4),
        ),
        BitDepth::Ten => (
            if cuda { *b"AR30" } else { *b"XR30" },
            FrameColor::Bt2020Pq([0; 32]),
            0xfff0_0000_u32.to_le_bytes(),
            0xc00f_fc00_u32.to_le_bytes(),
            if cuda {
                (1 << 0) | (1 << 4)
            } else {
                (1 << 2) | (1 << 4)
            },
        ),
    };
    let fourcc = u32::from_le_bytes(fourcc);
    let buffer = unsafe { alloc(device, width, height, fourcc, use_flags) };
    assert!(
        !buffer.is_null(),
        "allocate {}×{} {} on {adapter}",
        width,
        height,
        String::from_utf8_lossy(&fourcc.to_le_bytes()),
    );
    let stride = unsafe { pitch(buffer, 0) };
    let offset = unsafe { offset(buffer, 0) };
    let modifier = unsafe { modifier(buffer) };
    assert!(stride >= 4 * width);
    assert_eq!(
        modifier, 0,
        "the synthetic fixture needs an explicitly linear surface"
    );
    let fd = unsafe { export(buffer, 0) };
    assert!(fd >= 0);
    // GBM transfers a new owned reference. Only this lease remains after
    // destroying the GBM producer object below.
    let dma_buf = unsafe { OwnedFd::from_raw_fd(fd) };
    let length = (offset + stride * (height - 1) + width * 4) as usize;
    let mut mapping = ptr::null_mut();
    let mut mapped_stride = 0;
    let (data, write_stride, write_offset) = if cuda {
        // Ask the RGB producer driver to finish its CPU write before the
        // other device imports and samples the shared capture image.
        let data = unsafe {
            map(
                buffer,
                0,
                0,
                width,
                height,
                2,
                &mut mapped_stride,
                &mut mapping,
            )
        };
        assert!(!data.is_null());
        assert!(mapped_stride >= width * 4);
        (data, mapped_stride, 0)
    } else {
        let size = unsafe { libc::lseek(fd, 0, libc::SEEK_END) };
        assert!(size >= length as i64);
        let data = unsafe {
            libc::mmap(
                ptr::null_mut(),
                length,
                libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        assert_ne!(data, libc::MAP_FAILED);
        cpu_write(&dma_buf, false);
        (data, stride, offset)
    };
    let middle_red = match depth {
        BitDepth::Eight => [0, 0, 128, 255],
        BitDepth::Ten => 0xe000_0000_u32.to_le_bytes(),
    };
    for y in 0..height {
        let row = unsafe {
            std::slice::from_raw_parts_mut(
                data.cast::<u8>()
                    .add((write_offset + write_stride * y) as usize),
                (4 * width) as usize,
            )
        };
        for (x, pixel) in row.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *pixel = if x >= width as usize / 2 {
                green
            } else if y >= height / 2 {
                middle_red
            } else {
                red
            };
        }
    }
    if cuda {
        unsafe { unmap(buffer, mapping) };
    } else {
        cpu_write(&dma_buf, true);
        assert_eq!(unsafe { libc::munmap(data, length) }, 0);
    }
    let frame = DmaBufFrame {
        width,
        height,
        fourcc,
        modifier,
        sequence: 19,
        timestamp_ns: 27_000,
        color,
        gamma_lut: None,
        planes: vec![DmaBufPlane {
            acquire_fence: Some(acquire_fence(&dma_buf)),
            dma_buf,
            pitch: stride,
            offset,
        }],
    };
    unsafe {
        free_bo(buffer);
        free_device(device);
    }
    frame
}

#[test]
#[ignore = "requires a render node and FFmpeg H.264 decode"]
#[cfg(vibeshine_ffmpeg_dma)]
fn qualify_gpu_dmabuf() {
    let (adapter, backend) = selected_dma_backend();
    for geometry in [(320, 180), (256, 256)] {
        verify_picture(
            &adapter,
            &adapter,
            backend,
            geometry,
            Codec::H264,
            BitDepth::Eight,
            false,
        );
    }
}

#[cfg(vibeshine_ffmpeg_dma)]
fn selected_dma_backend() -> (String, Backend) {
    let adapter = std::env::var("VIBESHINE_FFMPEG_ADAPTER").expect("select a render node");
    let backend = match std::env::var("VIBESHINE_FFMPEG_QUALIFY").as_deref() {
        Ok("vaapi") if cfg!(vibeshine_ffmpeg_vaapi_dma) => Backend::Vaapi,
        Ok("vulkan") if cfg!(vibeshine_ffmpeg_vulkan_dma) => Backend::Vulkan,
        _ => panic!("select vaapi or vulkan"),
    };
    (adapter, backend)
}

#[test]
#[ignore = "requires a VA-API or Vulkan Video render node with H.264 encoding"]
#[cfg(vibeshine_ffmpeg_dma)]
fn qualify_gpu_dmabuf_backpressure_preserves_input() {
    let (adapter, backend) = selected_dma_backend();
    let (width, height) = (320, 180);
    let mut config = EncoderConfig::new(
        Codec::H264,
        width,
        height,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        6_000_000,
        FrameKind::DmaBuf,
    );
    config.adapter = Some(adapter.clone());
    let lifetime = ProviderScope::new(Logger::stderr("ffmpeg-dmabuf-backpressure"));
    let mut session = Session::open(backend, &config, &lifetime.context()).unwrap();
    let new_frame = |sequence| {
        let mut frame = picture(&adapter, width, height, BitDepth::Eight, false);
        frame.sequence = sequence;
        frame.timestamp_ns = sequence * 16_666_667;
        frame
    };
    let mut submitted = Vec::new();
    for sequence in 1..=32 {
        let frame = new_frame(sequence);
        submitted.push((frame.sequence, frame.timestamp_ns));
        assert!(matches!(
            session.submit(EncoderFrame::DmaBuf(frame)).unwrap(),
            SubmitResult::Accepted
        ));
        if session.native().unwrap().has_deferred() {
            break;
        }
    }
    assert!(
        session.native().unwrap().has_deferred(),
        "the encoder queue needs to reject a native send"
    );

    let mut frame = new_frame(submitted.len() as u64 + 1);
    let remaining = (frame.sequence, frame.timestamp_ns);
    // A deliberately unsignaled pipe makes any premature fence wait visible.
    // Restore the source's real sync-file before the actual retry.
    let actual_fence = frame.planes[0].acquire_fence.take();
    let (fence_reader, _signal) = std::io::pipe().unwrap();
    let fence_fd = fence_reader.as_raw_fd();
    let image_fd = frame.planes[0].dma_buf.as_raw_fd();
    frame.planes[0].acquire_fence = Some(fence_reader.into());
    let SubmitResult::Busy(EncoderFrame::DmaBuf(mut retry)) =
        session.submit(EncoderFrame::DmaBuf(frame)).unwrap()
    else {
        panic!(
            "backpressure must return the untouched DMA-BUF before waiting on its producer fence"
        );
    };
    assert_eq!((retry.sequence, retry.timestamp_ns), remaining);
    assert_eq!(retry.planes[0].dma_buf.as_raw_fd(), image_fd);
    assert_eq!(
        retry.planes[0].acquire_fence.as_ref().unwrap().as_raw_fd(),
        fence_fd
    );

    let mut output = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while session.native().unwrap().has_deferred() {
        if let Some(unit) = session.poll().unwrap() {
            output.push(unit);
        }
        assert!(
            Instant::now() < deadline,
            "timed out submitting the deferred hardware frame"
        );
    }
    retry.planes[0].acquire_fence = actual_fence;
    assert!(matches!(
        session.submit(EncoderFrame::DmaBuf(retry)).unwrap(),
        SubmitResult::Accepted
    ));
    submitted.push(remaining);
    loop {
        match session.drain().unwrap() {
            DrainResult::Output(unit) => output.push(unit),
            DrainResult::Complete => break,
            DrainResult::Pending if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(1))
            }
            DrainResult::Pending => panic!("timed out draining accepted hardware frames"),
        }
    }
    assert!(session.dma_fallback.is_none());
    assert!(output[0].keyframe);
    assert!(session.native().unwrap().decodes(&output[0].bytes));
    assert_eq!(
        output
            .iter()
            .map(|unit| (unit.sequence, unit.timestamp_ns))
            .collect::<Vec<_>>(),
        submitted
    );
}

#[test]
#[ignore = "requires a 10-bit capable VA-API render device and FFmpeg HEVC decode"]
#[cfg(vibeshine_ffmpeg_vaapi_dma)]
fn qualify_vaapi_hdr_dmabuf() {
    let adapter = std::env::var("VIBESHINE_FFMPEG_ADAPTER").expect("select a render node");
    verify_picture(
        &adapter,
        &adapter,
        Backend::Vaapi,
        (320, 180),
        Codec::Hevc,
        BitDepth::Ten,
        false,
    );
}

#[test]
#[ignore = "requires writable VA-API NV12/P010 planes and FFmpeg H.264/HEVC decode"]
#[cfg(vibeshine_ffmpeg_vaapi_dma)]
fn qualify_vaapi_dmabuf_applies_capture_gamma() {
    let adapter = std::env::var("VIBESHINE_FFMPEG_ADAPTER").expect("select a render node");
    for (codec, depth) in [(Codec::H264, BitDepth::Eight), (Codec::Hevc, BitDepth::Ten)] {
        verify_picture(
            &adapter,
            &adapter,
            Backend::Vaapi,
            (320, 180),
            codec,
            depth,
            true,
        );
    }
}

#[test]
#[ignore = "requires an EGL/GBM render device and an independent FFmpeg decoder"]
fn qualify_software_dmabuf_applies_capture_gamma() {
    let adapter = std::env::var("VIBESHINE_FFMPEG_ADAPTER").expect("select a render node");
    for (codec, depth) in [(Codec::H264, BitDepth::Eight), (Codec::Hevc, BitDepth::Ten)] {
        verify_picture(
            &adapter,
            &adapter,
            Backend::Software,
            (320, 180),
            codec,
            depth,
            true,
        );
    }
}

#[test]
#[ignore = "requires NVIDIA CUDA/EGL hardware encoding and an independent FFmpeg decoder"]
#[cfg(vibeshine_ffmpeg_cuda)]
fn qualify_legacy_nvenc_dmabuf() {
    let adapter = std::env::var("VIBESHINE_FFMPEG_ADAPTER").expect("select an NVIDIA render node");
    let source =
        std::env::var("VIBESHINE_FFMPEG_SOURCE_ADAPTER").unwrap_or_else(|_| adapter.clone());
    for (width, height, calibrated) in [(320, 180, false), (256, 256, false), (320, 180, true)] {
        for (codec, depth) in [(Codec::H264, BitDepth::Eight), (Codec::Hevc, BitDepth::Ten)] {
            verify_picture(
                &adapter,
                &source,
                Backend::Nvenc,
                (width, height),
                codec,
                depth,
                calibrated,
            );
        }
    }
    verify_picture(
        &adapter,
        &source,
        Backend::Nvenc,
        (320, 180),
        Codec::Av1,
        BitDepth::Ten,
        true,
    );
}

#[test]
#[ignore = "requires NVIDIA CUDA/EGL hardware encoding and independent FFprobe decoding"]
#[cfg(vibeshine_ffmpeg_cuda)]
fn qualify_legacy_nvenc_synthesized_hdr_metadata() {
    let adapter = std::env::var("VIBESHINE_FFMPEG_ADAPTER").expect("select an NVIDIA render node");
    for (codec, format) in [(Codec::Hevc, "hevc"), (Codec::Av1, "obu")] {
        verify_legacy_nvenc_synthesized_hdr(&adapter, codec, format);
    }
}

#[cfg(vibeshine_ffmpeg_cuda)]
fn verify_legacy_nvenc_synthesized_hdr(adapter: &str, codec: Codec, format: &str) {
    let mut config = EncoderConfig::new(
        codec,
        320,
        180,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        6_000_000,
        FrameKind::DmaBuf,
    );
    config.adapter = Some(adapter.to_owned());
    config.bit_depth = BitDepth::Ten;
    config.color.space = ColorSpace::Bt2020Pq;
    config.color.range = ColorRange::Limited;
    let initial = RtxHdrSettings {
        enabled: true,
        ..Default::default()
    };
    initial.write_tuning(&mut config.tuning).unwrap();
    let scope = ProviderScope::new(Logger::stderr("ffmpeg-nvenc-mastering-test"));
    let mut session = Session::open(Backend::Nvenc, &config, &scope.context()).unwrap();

    let encode = |session: &mut Session, sequence: u64, source_depth: BitDepth| {
        let mut frame = picture(adapter, 320, 180, source_depth, true);
        frame.sequence = sequence;
        frame.timestamp_ns = 4000 + sequence;
        assert!(matches!(
            session.submit(EncoderFrame::DmaBuf(frame)).unwrap(),
            SubmitResult::Accepted
        ));
        let deadline = Instant::now() + Duration::from_secs(2);
        let unit = loop {
            if let Some(unit) = session.poll().unwrap() {
                break unit;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!(
            (unit.sequence, unit.timestamp_ns),
            (sequence, 4000 + sequence)
        );
        unit
    };
    let side_data = |output: AccessUnit| {
        assert!(output.keyframe);
        let mut probe = Command::new("ffprobe")
            .args([
                "-v",
                "error",
                "-f",
                format,
                "-i",
                "pipe:0",
                "-show_frames",
                "-show_entries",
                "frame_side_data",
                "-of",
                "default=nw=1",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        probe
            .stdin
            .take()
            .unwrap()
            .write_all(&output.bytes)
            .unwrap();
        let result = probe.wait_with_output().unwrap();
        assert!(result.status.success());
        String::from_utf8(result.stdout).unwrap()
    };
    let expect_peak = |side_data: &str, peak: u32| {
        for kind in ["Mastering display metadata", "Content light level metadata"] {
            assert_eq!(
                side_data
                    .lines()
                    .filter(|line| line.ends_with(kind))
                    .count(),
                1,
                "{side_data}"
            );
        }
        let (red, green, white, minimum, maximum) = if codec == Codec::Hevc {
            (
                "35400/50000",
                "39850/50000",
                "15635/50000",
                "1/10000",
                format!("{}/10000", peak * 10_000),
            )
        } else {
            (
                "46399/65536",
                "52232/65536",
                "20493/65536",
                "2/16384",
                format!("{}/256", peak * 256),
            )
        };
        for field in [
            format!("red_x={red}"),
            format!("green_y={green}"),
            format!("white_point_x={white}"),
            format!("min_luminance={minimum}"),
            format!("max_luminance={maximum}"),
            format!("max_content={peak}"),
            format!("max_average={}", peak / 4),
        ] {
            assert!(
                side_data.lines().any(|line| line == field),
                "missing {field} in {side_data}"
            );
        }
    };

    expect_peak(&side_data(encode(&mut session, 100, BitDepth::Eight)), 1000);
    let updated = RtxHdrSettings {
        peak_brightness: 1600,
        ..initial
    };
    assert_eq!(
        session.control(EncoderControl::SetRtxHdr(updated)).unwrap(),
        ControlResult::Applied
    );
    let early = encode(&mut session, 101, BitDepth::Eight);
    assert!(!early.keyframe);
    assert_eq!(
        session.last_picture_hdr.metadata,
        Some(initial.mastering_metadata())
    );
    std::thread::sleep(Duration::from_millis(260));
    expect_peak(&side_data(encode(&mut session, 102, BitDepth::Eight)), 1600);
    let expect_no_synthesized_hdr = |side_data: &str| {
        assert!(
            !side_data.contains("Mastering display metadata"),
            "{side_data}"
        );
        assert!(
            !side_data.contains("Content light level metadata"),
            "{side_data}"
        );
    };
    expect_no_synthesized_hdr(&side_data(encode(&mut session, 103, BitDepth::Ten)));

    let disabled = RtxHdrSettings {
        enabled: false,
        ..updated
    };
    assert_eq!(
        session
            .control(EncoderControl::SetRtxHdr(disabled))
            .unwrap(),
        ControlResult::Applied
    );
    assert_eq!(
        session.control(EncoderControl::RequestKeyframe).unwrap(),
        ControlResult::Applied
    );
    expect_no_synthesized_hdr(&side_data(encode(&mut session, 104, BitDepth::Eight)));
    session.cleanup().unwrap();
}

fn verify_picture(
    adapter: &str,
    source_adapter: &str,
    backend: Backend,
    (input_width, input_height): (u32, u32),
    codec: Codec,
    depth: BitDepth,
    calibrated: bool,
) {
    let (width, height) = (320, 180);
    let format = match codec {
        Codec::H264 => "h264",
        Codec::Hevc => "hevc",
        Codec::Av1 => "obu",
        Codec::PyroWave => unreachable!("PyroWave has its own encoder and qualification"),
    };
    let (pixels, color, red, green, black) = match depth {
        BitDepth::Eight => (
            "yuv420p",
            ColorSpace::Bt709,
            if calibrated { 39u16 } else { 63u16 },
            173u16,
            16u16,
        ),
        BitDepth::Ten => (
            "yuv420p10le",
            ColorSpace::Bt2020Pq,
            if calibrated { 179u16 } else { 294u16 },
            658u16,
            64u16,
        ),
    };
    let mut config = EncoderConfig::new(
        codec,
        width,
        height,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        6_000_000,
        FrameKind::DmaBuf,
    );
    config.adapter = Some(adapter.to_owned());
    config.bit_depth = depth;
    config.color.space = color;
    config.color.range = ColorRange::Limited;
    if backend == Backend::Vaapi && !calibrated && depth == BitDepth::Ten {
        config.tuning.insert(
            "vaapi_strict_rc_buffer".into(),
            vibeshine_sdk::encoder::TuningValue::Bool(true),
        );
    }
    let lifetime = ProviderScope::new(Logger::stderr("ffmpeg-dmabuf-test"));
    let mut session = Session::open(backend, &config, &lifetime.context())
        .unwrap_or_else(|error| panic!("{} {depth:?} on {adapter}: {error:?}", backend.id()));
    let mut frame = picture(
        source_adapter,
        input_width,
        input_height,
        depth,
        backend == Backend::Nvenc,
    );
    if calibrated {
        use vibeshine_sdk::stream::dmabuf::{GammaLut, GammaLutSource};
        let last = if depth == BitDepth::Eight { 255 } else { 1023 };
        let mut entries = (0..=last)
            .map(|index| {
                let original = (65535 * index / last) as u16;
                [original / 2, original, original]
            })
            .collect::<Vec<_>>();
        // This one-entry peak would be missed by a coarsely resampled cube.
        entries[(last as usize).div_ceil(2)][0] = 65535;
        frame.gamma_lut = Some(
            GammaLut::new(
                GammaLutSource {
                    drm_card: 0,
                    crtc_id: 1,
                    blob_id: 1,
                },
                entries,
            )
            .unwrap(),
        );
    }
    assert!(matches!(
        session.submit(EncoderFrame::DmaBuf(frame)).unwrap(),
        SubmitResult::Accepted
    ));
    assert!(
        session.dma_fallback.is_none(),
        "the GPU DMA-BUF path must accept this fixture directly"
    );
    let unit = if let Some(unit) = session.poll().unwrap() {
        unit
    } else {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match session.drain().unwrap() {
                DrainResult::Output(unit) => break unit,
                DrainResult::Pending if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(1));
                }
                other => panic!("encoder stopped before emitting the fixture: {other:?}"),
            }
        }
    };
    assert!(unit.keyframe);
    assert_eq!((unit.sequence, unit.timestamp_ns), (19, 27_000));
    assert!(session.native().unwrap().decodes(&unit.bytes));
    let mut decoder = Command::new("ffmpeg")
        .args([
            "-v",
            "error",
            "-xerror",
            "-f",
            format,
            "-i",
            "pipe:0",
            "-frames:v",
            "1",
            "-f",
            "rawvideo",
            "-pix_fmt",
            pixels,
            "pipe:1",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut source = decoder.stdin.take().unwrap();
    let write = std::thread::spawn(move || source.write_all(&unit.bytes));
    let decoded = decoder.wait_with_output().unwrap();
    write.join().unwrap().unwrap();
    assert!(decoded.status.success());
    let samples = (width * height * 3 / 2) as usize;
    assert_eq!(
        decoded.stdout.len(),
        if depth == BitDepth::Eight {
            samples
        } else {
            samples * 2
        }
    );
    let sample = |offset: usize| {
        if depth == BitDepth::Eight {
            u16::from(decoded.stdout[offset])
        } else {
            u16::from_le_bytes(
                decoded.stdout[2 * offset..2 * offset + 2]
                    .try_into()
                    .unwrap(),
            )
        }
    };
    let luma = |x: u32, y: u32| sample((width * y + x) as usize);
    let tolerance = if depth == BitDepth::Eight { 4 } else { 16 };
    assert!(
        luma(90, 30).abs_diff(red) <= tolerance,
        "{input_width}×{input_height} {depth:?}, calibrated {calibrated}: limited red Y is {} (expected {red})",
        luma(90, 30),
    );
    if input_width == input_height {
        // Canary's CUDA converter clears the unfilled luma plane to zero.
        let black = if backend == Backend::Nvenc { 0 } else { black };
        assert!(
            luma(25, 30).abs_diff(black) <= tolerance,
            "the scaler must preserve letterbox Y {black}, got {}",
            luma(25, 30),
        );
    }
    assert!(
        luma(220, 30).abs_diff(green) <= tolerance,
        "limited green Y is {} (expected {green})",
        luma(220, 30),
    );
    if calibrated {
        let peak = if depth == BitDepth::Eight { 63 } else { 294 };
        assert!(
            luma(90, 120).abs_diff(peak) <= tolerance,
            "the nonlinear calibration peak must be preserved, got {} (expected {peak})",
            luma(90, 120)
        );
    }
    if backend == Backend::Nvenc {
        let u = (width * height + 15 * (width / 2) + 110) as usize;
        let v = u + (width * height / 4) as usize;
        let (green_u, green_v) = if depth == BitDepth::Eight {
            (42, 26)
        } else {
            (189, 100)
        };
        assert!(
            sample(u).abs_diff(green_u) <= tolerance,
            "green U is {}",
            sample(u)
        );
        assert!(
            sample(v).abs_diff(green_v) <= tolerance,
            "green V is {}",
            sample(v)
        );
    }
    session.cleanup().unwrap();
}
