//! Opt-in native GPU qualification through the ordinary encoder SDK.
#![allow(unsafe_code)]

use std::{
    num::NonZeroUsize,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    time::{Duration, Instant},
};
use vibeshine_sdk::{
    encoder::{
        AccessUnit, BitDepth, Chroma, Codec, ColorInfo, ColorRange, ColorSpace, DrainResult,
        EncoderConfig, EncoderFrame, EncoderProvider, EncoderSession, FrameKind, FrameRate,
        NativeFormat, NativeFrame, NativeResource, NativeSync, PixelFormat, SubmitResult,
        TuningValue,
    },
    lifecycle::ProviderScope,
    logging::Logger,
};
use windows::{
    Win32::{
        Foundation::HANDLE,
        Graphics::{
            Direct3D11::{
                D3D11_BIND_SHADER_RESOURCE, D3D11_FENCE_FLAG_SHARED, D3D11_RESOURCE_MISC_SHARED,
                D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11Device5, ID3D11DeviceContext4,
                ID3D11Fence, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{
                    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
                },
                DXGI_SHARED_RESOURCE_READ, IDXGIResource1,
            },
        },
    },
    core::{Interface, PCWSTR},
};

const SEQUENCE: u64 = 17;
const TIMESTAMP_NS: u64 = 283_616_667;

#[cfg(vibeshine_ffmpeg)]
#[test]
fn probe_checks_coded_pq_and_sample_luminance() {
    // libaom Main 10-bit 4:2:0, 64×64, with BT.2020 PQ and limited-range
    // luma samples 490 and 723 for the two halves.
    let packet = [
        0x12, 0x00, 0x0a, 0x0d, 0x00, 0x00, 0x00, 0x02, 0xaf, 0xff, 0x9b, 0x5f, 0x2a, 0x12, 0x20,
        0x12, 0x08, 0x32, 0x13, 0x10, 0x00, 0xa0, 0x00, 0x00, 0x02, 0x40, 0x00, 0x80, 0x09, 0x11,
        0x38, 0x9a, 0xfb, 0xa5, 0x7a, 0x0f, 0x25, 0xe0,
    ];
    let mut config = EncoderConfig::new(
        Codec::Av1,
        64,
        64,
        FrameRate {
            numerator: 60,
            denominator: 1,
        },
        8_000_000,
        FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::Rgba16Float)),
    );
    config.bit_depth = BitDepth::Ten;
    config.color.space = ColorSpace::Bt2020Pq;
    assert!(crate::ffmpeg::windows_probe_decodes(&config, &packet));

    // x265 Main 10 with the same BT.2020 PQ input samples as the AV1 fixture.
    let hevc = [
        0x00, 0x00, 0x00, 0x01, 0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x02, 0x20, 0x00, 0x00, 0x03,
        0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e, 0x95, 0x94, 0x09, 0x00, 0x00,
        0x00, 0x01, 0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03,
        0x00, 0x00, 0x03, 0x00, 0x1e, 0xa0, 0x20, 0x81, 0x04, 0xd9, 0x65, 0x65, 0x4a, 0x4c, 0x2e,
        0x6a, 0x12, 0x20, 0x12, 0x08, 0x00, 0x00, 0x03, 0x00, 0x08, 0x00, 0x00, 0x03, 0x00, 0xc8,
        0x40, 0x00, 0x00, 0x00, 0x01, 0x44, 0x01, 0xc0, 0x73, 0xc0, 0x89, 0x00, 0x00, 0x01, 0x28,
        0x01, 0xac, 0x76, 0x0d, 0x9f, 0x86, 0xe6, 0x2e, 0xfc, 0x83, 0x06, 0xe0,
    ];
    config.codec = Codec::Hevc;
    assert!(crate::ffmpeg::windows_probe_decodes(&config, &hevc));
    config.bit_depth = BitDepth::Eight;
    assert!(!crate::ffmpeg::windows_probe_decodes(&config, &hevc));
    config.codec = Codec::Av1;
    config.bit_depth = BitDepth::Ten;

    // Keep the sequence header and code 80 nits across the whole picture.
    let mut clipped = packet[..17].to_vec();
    clipped.extend([
        0x32, 0x0d, 0x10, 0x00, 0xa0, 0x00, 0x00, 0x02, 0x40, 0x00, 0x00, 0x03, 0xce, 0x62, 0x80,
    ]);
    assert_eq!(
        crate::d3d11::probe::scrgb_luma(ColorRange::Limited),
        (490, 723)
    );
    assert!(!crate::ffmpeg::windows_probe_decodes(&config, &clipped));
    config.input = FrameKind::Native(NativeFormat::D3d11Texture(PixelFormat::P010));
    assert!(crate::ffmpeg::windows_probe_decodes(&config, &clipped));
    config.bit_depth = BitDepth::Eight;
    assert!(!crate::ffmpeg::windows_probe_decodes(&config, &packet));
    config.bit_depth = BitDepth::Ten;
    config.color.space = ColorSpace::Bt709;
    assert!(!crate::ffmpeg::windows_probe_decodes(&config, &packet));
}

#[cfg(all(feature = "native-nvenc", target_pointer_width = "64"))]
#[test]
#[ignore = "requires the requested hardware, Windows driver and independent FFmpeg tools"]
fn native_nvenc_shared_texture_roundtrip() {
    qualify(&crate::NvencProvider, "nvenc", 0x10de);
}

#[test]
#[ignore = "requires the requested hardware, Windows driver and independent FFmpeg tools"]
fn native_amf_shared_texture_roundtrip() {
    qualify(&crate::amf::NativeAmf, crate::amf::ID, 0x1002);
}

#[cfg(vibeshine_ffmpeg)]
#[test]
#[ignore = "requires the AMD Windows runtime, linked FFmpeg, and independent FFmpeg tools"]
fn ffmpeg_amf_shared_texture_roundtrip() {
    qualify(&crate::FfmpegProvider::default(), "amdvce_ffmpeg", 0x1002);
}

#[cfg(vibeshine_ffmpeg)]
#[test]
#[ignore = "requires Intel Windows graphics, linked FFmpeg with QSV, and independent FFmpeg tools"]
fn ffmpeg_quicksync_shared_texture_roundtrip() {
    qualify(&crate::FfmpegProvider::default(), "quicksync", 0x8086);
}

fn qualify(provider: &dyn EncoderProvider, route: &str, vendor_id: u32) {
    let adapter = std::env::var("VIBESHINE_TEST_WINDOWS_ENCODER_ADAPTER")
        .expect("set the exact dxgi:<high>:<low> adapter");
    let codec = match std::env::var("VIBESHINE_TEST_WINDOWS_ENCODER_CODEC")
        .as_deref()
        .unwrap_or("h264")
    {
        "h264" => Codec::H264,
        "hevc" => Codec::Hevc,
        "av1" => Codec::Av1,
        _ => panic!("codec must be h264, hevc or av1"),
    };
    let hdr = match std::env::var("VIBESHINE_TEST_WINDOWS_ENCODER_INPUT")
        .as_deref()
        .unwrap_or("bgra8")
    {
        "bgra8" => false,
        "scrgb" => true,
        _ => panic!("input must be bgra8 or scrgb"),
    };
    let depth = match std::env::var("VIBESHINE_TEST_WINDOWS_ENCODER_DEPTH")
        .as_deref()
        .unwrap_or(if hdr { "10" } else { "8" })
    {
        "8" => BitDepth::Eight,
        "10" => BitDepth::Ten,
        _ => panic!("depth must be 8 or 10"),
    };
    assert!(
        !hdr || (depth == BitDepth::Ten && codec != Codec::H264),
        "scRGB requires HEVC or AV1 Main10"
    );

    let pixel = if hdr {
        PixelFormat::Rgba16Float
    } else {
        PixelFormat::Bgra8
    };
    let format = NativeFormat::D3d11Texture(pixel);
    let size =
        std::env::var("VIBESHINE_TEST_WINDOWS_ENCODER_SIZE").unwrap_or_else(|_| "320x180".into());
    let (width, height) = size.split_once('x').expect("size must be WIDTHxHEIGHT");
    let width = width.parse().expect("parse capture width");
    let height = height.parse().expect("parse capture height");
    assert!(width > 0 && height > 0 && width % 2 == 0 && height % 2 == 0);
    let mut config = EncoderConfig::new(
        codec,
        width,
        height,
        FrameRate {
            numerator: 60_000,
            denominator: 1001,
        },
        8_000_000,
        FrameKind::Native(format),
    );
    config.adapter = Some(adapter.clone());
    config.bit_depth = depth;
    config.chroma = match std::env::var("VIBESHINE_TEST_WINDOWS_ENCODER_CHROMA")
        .as_deref()
        .unwrap_or("420")
    {
        "420" => Chroma::Yuv420,
        "444" => Chroma::Yuv444,
        _ => panic!("chroma must be 420 or 444"),
    };
    if hdr {
        config.color.space = ColorSpace::Bt2020Pq;
    }
    let lookahead = (vendor_id == 0x1002)
        .then(|| std::env::var("VIBESHINE_TEST_WINDOWS_AMF_LOOKAHEAD").ok())
        .flatten()
        .map(|value| {
            value
                .parse::<u8>()
                .expect("lookahead must be an integer from 1 to 8")
        });
    if let Some(depth) = lookahead {
        assert!((1..=8).contains(&depth));
        assert_eq!(
            config.bit_depth,
            BitDepth::Eight,
            "AMF PreAnalysis uses NV12"
        );
        assert_eq!(config.chroma, Chroma::Yuv420, "AMF PreAnalysis uses NV12");
        config
            .tuning
            .insert("amd_preanalysis".into(), TuningValue::Bool(true));
        config.tuning.insert(
            "amd_pa_lookahead_depth".into(),
            TuningValue::Integer(depth.into()),
        );
    }
    let (device, context) = crate::d3d11::open(Some(&adapter), vendor_id)
        .expect("open encoder's exact adapter for synthetic capture");
    let context: ID3D11DeviceContext4 = context.cast().expect("D3D11 fence context");
    let (frame, capture_fence) = shared_frame(&device, &config, format, hdr, 0);

    let logger = Logger::stderr("windows-native-encode-qualification");
    let mut probe_scope = ProviderScope::new(logger.clone());
    let probe = provider.probe(route, &config, &probe_scope.context());
    probe_scope.finish();
    if let Err(error) = &probe {
        eprintln!("{route} probe failed: {error}");
    }
    let scope = ProviderScope::new(logger);
    let mut session = provider
        .open(route, &config, &scope.context())
        .expect("open encoder");

    let pending = match session
        .submit(frame)
        .expect("submit unsignaled capture frame")
    {
        SubmitResult::Busy(frame) => frame,
        SubmitResult::Accepted => panic!("encoder accepted a capture frame before its fence"),
    };
    assert_eq!(pending.sequence(), SEQUENCE);
    assert_eq!(pending.timestamp_ns(), TIMESTAMP_NS);

    let mut packets = Vec::new();
    signal_capture(&context, &capture_fence);
    submit_ready(&mut *session, pending, &mut packets);
    let submitted = lookahead.map_or(1, |depth| u64::from(depth) + 3);
    for index in 1..submitted {
        let (frame, fence) = shared_frame(&device, &config, format, hdr, index);
        signal_capture(&context, &fence);
        submit_ready(&mut *session, frame, &mut packets);
    }
    if lookahead.is_some() {
        let deadline = Instant::now() + Duration::from_secs(2);
        while packets.is_empty() && Instant::now() < deadline {
            packets.extend(session.poll().expect("poll the primed lookahead queue"));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(
            !packets.is_empty(),
            "AMF PreAnalysis failed to emit after its lookahead queue was primed"
        );
    }

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "encoder did not drain");
        match session.drain().expect("drain coded frame") {
            DrainResult::Output(unit) => packets.push(unit),
            DrainResult::Pending => std::thread::sleep(Duration::from_millis(1)),
            DrainResult::Complete => break,
        }
    }
    session.cleanup().expect("retire Windows encoder");
    drop(session);

    assert_eq!(
        packets.len(),
        submitted as usize,
        "match every accepted sequence to a coded frame"
    );
    for (index, packet) in (0..submitted).zip(&packets) {
        assert_eq!((packet.sequence, packet.timestamp_ns), timing(index));
    }
    let first = &packets[0];
    assert!(first.keyframe && crate::bitstream::key_headers(codec, &first.bytes));
    decode_and_verify(route, &config, first);
    probe.expect("qualify the negotiated route");
}

fn signal_capture(context: &ID3D11DeviceContext4, fence: &ID3D11Fence) {
    // SAFETY: the fixture retains the capture texture, and this owning context
    // queues the fence signal after its initialization writes.
    unsafe {
        context.Signal(fence, 1).expect("signal the producer fence");
        context.Flush();
    }
}

fn submit_ready(
    session: &mut dyn EncoderSession,
    mut frame: EncoderFrame,
    packets: &mut Vec<AccessUnit>,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match session.submit(frame).expect("submit captured frame") {
            SubmitResult::Accepted => {
                packets.extend(session.poll().expect("poll coded frame"));
                return;
            }
            SubmitResult::Busy(returned) => {
                assert!(
                    Instant::now() < deadline,
                    "encoder never accepted signaled capture frame"
                );
                frame = returned;
                packets.extend(session.poll().expect("poll while waiting to retry"));
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}

fn timing(index: u64) -> (u64, u64) {
    (SEQUENCE + index, TIMESTAMP_NS + index * 16_683_333)
}

fn shared_frame(
    device: &ID3D11Device,
    config: &EncoderConfig,
    format: NativeFormat,
    hdr: bool,
    index: u64,
) -> (EncoderFrame, ID3D11Fence) {
    let bytes_per_pixel = if hdr { 8 } else { 4 };
    let (width, height) = (config.width, config.height);
    let bytes = if hdr {
        crate::d3d11::probe::scrgb_pattern(config, 0, 0)
            .expect("construct scRGB qualification samples")
            .bytes
    } else {
        let mut bytes = Vec::with_capacity((width * height * bytes_per_pixel) as usize);
        for _ in 0..height {
            for x in 0..width {
                let value = if x < width / 2 { 0 } else { 255 };
                bytes.extend_from_slice(&[value, value, value, 255]);
            }
        }
        bytes
    };
    let description = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: if hdr {
            DXGI_FORMAT_R16G16B16A16_FLOAT
        } else {
            DXGI_FORMAT_B8G8R8A8_UNORM
        },
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE).0 as u32,
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: bytes.as_ptr().cast(),
        SysMemPitch: width * bytes_per_pixel,
        SysMemSlicePitch: 0,
    };
    // SAFETY: the descriptor has one mip and one array element, and data
    // contains its complete initialization buffer through CreateTexture2D.
    // The fixture takes ownership of each exported handle exactly once.
    let (texture, handle, fence, fence_handle) = unsafe {
        let mut texture = None;
        device
            .CreateTexture2D(&description, Some(&data), Some(&mut texture))
            .expect("create the synthetic D3D11 texture");
        let texture: ID3D11Texture2D = texture.expect("shared texture");
        let share: IDXGIResource1 = texture.cast().expect("exportable D3D11 texture");
        let handle = share
            .CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0, PCWSTR::null())
            .expect("export the texture's shared NT handle");
        let handle = owned_handle(handle);
        let device: ID3D11Device5 = device.cast().expect("D3D11 shared-fence device");
        let mut fence = None;
        device
            .CreateFence(0, D3D11_FENCE_FLAG_SHARED, &mut fence)
            .expect("create capture fence");
        let fence: ID3D11Fence = fence.expect("capture fence");
        let fence_handle = fence
            .CreateSharedHandle(None, 0x1000_0000, PCWSTR::null())
            .expect("export the capture fence");
        (texture, handle, fence, owned_handle(fence_handle))
    };
    let fence_id = NonZeroUsize::new(fence_handle.as_raw_handle() as usize).unwrap();
    let texture_id = NonZeroUsize::new(handle.as_raw_handle() as usize).unwrap();
    let (sequence, timestamp_ns) = timing(index);
    let frame = NativeFrame {
        width,
        height,
        format,
        color: Some(ColorInfo {
            space: ColorSpace::Srgb,
            range: ColorRange::Full,
            hdr: None,
        }),
        sequence,
        timestamp_ns,
        subresource_index: 0,
        resource: NativeResource::new(
            texture_id,
            NativeSync::WindowsFence {
                shared_handle: fence_id,
                value: 1,
            },
            (handle, texture, fence_handle, fence.clone()),
        ),
    };
    (EncoderFrame::Native(frame), fence)
}

fn owned_handle(handle: HANDLE) -> OwnedHandle {
    assert!(!handle.is_invalid());
    // SAFETY: the fixture calls this once per newly exported owned handle.
    unsafe { OwnedHandle::from_raw_handle(handle.0) }
}

fn decode_and_verify(route: &str, config: &EncoderConfig, packet: &AccessUnit) {
    let (black, white, tolerance) = if config.color.space == ColorSpace::Bt2020Pq {
        let (diffuse, highlight) = crate::d3d11::probe::scrgb_luma(config.color.range);
        (diffuse, highlight, 20)
    } else {
        match config.bit_depth {
            BitDepth::Eight => (16, 235, 8),
            BitDepth::Ten => (64, 940, 14),
        }
    };
    crate::test_decode::decode_and_verify(route, config, (black, white, tolerance), &packet.bytes);
}
