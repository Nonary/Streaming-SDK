//! IOSurface-backed fixtures for the native VideoToolbox probe.
#![allow(unsafe_code)]

use std::{ffi::c_void, num::NonZeroUsize, ptr, sync::Arc};
use vibeshine_sdk::{
    encoder::{
        ColorInfo, ColorRange, EncoderError, EncoderErrorKind, EncoderResult, NativeFormat,
        NativeFrame, NativeResource, PixelFormat,
    },
    lifecycle::CleanupFailure,
    logging::Logger,
};

type Reference = *const c_void;

#[repr(C)]
struct DictionaryCallbacks {
    version: isize,
    retain: Option<unsafe extern "C" fn(Reference, Reference) -> Reference>,
    release: Option<unsafe extern "C" fn(Reference, Reference)>,
    describe: Option<unsafe extern "C" fn(Reference) -> Reference>,
    equal: Option<unsafe extern "C" fn(Reference, Reference) -> u8>,
}

#[repr(C)]
struct DictionaryKeyCallbacks {
    common: DictionaryCallbacks,
    hash: Option<unsafe extern "C" fn(Reference) -> usize>,
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    #[link_name = "kCFTypeDictionaryKeyCallBacks"]
    static KEY_CALLBACKS: DictionaryKeyCallbacks;
    #[link_name = "kCFTypeDictionaryValueCallBacks"]
    static VALUE_CALLBACKS: DictionaryCallbacks;
    fn CFDictionaryCreate(
        allocator: Reference,
        keys: *const Reference,
        values: *const Reference,
        count: isize,
        key_callbacks: *const DictionaryKeyCallbacks,
        value_callbacks: *const DictionaryCallbacks,
    ) -> Reference;
    fn CFRelease(value: Reference);
}

#[link(name = "CoreVideo", kind = "framework")]
unsafe extern "C" {
    #[link_name = "kCVPixelBufferIOSurfacePropertiesKey"]
    static IOSURFACE_PROPERTIES_KEY: Reference;
    fn CVPixelBufferCreate(
        allocator: Reference,
        width: usize,
        height: usize,
        format: u32,
        attributes: Reference,
        image: *mut Reference,
    ) -> i32;
    fn CVPixelBufferLockBaseAddress(image: Reference, flags: u64) -> i32;
    fn CVPixelBufferUnlockBaseAddress(image: Reference, flags: u64) -> i32;
    fn CVPixelBufferGetPlaneCount(image: Reference) -> usize;
    fn CVPixelBufferGetBaseAddressOfPlane(image: Reference, plane: usize) -> *mut u8;
    fn CVPixelBufferGetBytesPerRowOfPlane(image: Reference, plane: usize) -> usize;
    fn CVPixelBufferGetWidthOfPlane(image: Reference, plane: usize) -> usize;
    fn CVPixelBufferGetHeightOfPlane(image: Reference, plane: usize) -> usize;
}

struct OwnedCf(NonZeroUsize);

impl OwnedCf {
    fn new(value: Reference, reason: &'static str) -> EncoderResult<Self> {
        NonZeroUsize::new(value as usize)
            .map(Self)
            .ok_or_else(|| failure(reason))
    }

    fn raw(&self) -> Reference {
        self.0.get() as Reference
    }
}

impl Drop for OwnedCf {
    fn drop(&mut self) {
        // SAFETY: the Core Foundation or Core Video Create functions yielded
        // this sole owning reference, and references can be released on any
        // thread after the immutable image's consumers finish.
        unsafe { CFRelease(self.raw()) };
    }
}

/// An initialized immutable frame can qualify an async encoder across
/// several submissions without allocating a full-size IOSurface each time.
pub(super) struct ProbeImage {
    image: Arc<OwnedCf>,
    width: u32,
    height: u32,
    format: PixelFormat,
    color: ColorInfo,
}

impl ProbeImage {
    pub(super) fn new(
        width: u32,
        height: u32,
        format: PixelFormat,
        color: ColorInfo,
        logger: &Logger,
    ) -> EncoderResult<Self> {
        let image = Arc::new(make_image(width, height, format, color, logger)?);
        Ok(Self {
            image,
            width,
            height,
            format,
            color,
        })
    }

    pub(super) fn frame(&self, sequence: u64, timestamp_ns: u64) -> NativeFrame {
        // SAFETY: all submissions retain the same immutable CVPixelBuffer.
        // No probe writes after its successful initial unlock.
        let resource =
            unsafe { NativeResource::from_cv_pixel_buffer(self.image.0, self.image.clone()) };
        NativeFrame {
            width: self.width,
            height: self.height,
            format: NativeFormat::CvPixelBuffer(self.format),
            color: Some(self.color),
            sequence,
            timestamp_ns,
            subresource_index: 0,
            resource,
        }
    }
}

fn make_image(
    width: u32,
    height: u32,
    format: PixelFormat,
    color: ColorInfo,
    logger: &Logger,
) -> EncoderResult<OwnedCf> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(failure(
            "The Core Video probe requires nonzero even dimensions",
        ));
    }

    let full = color.range == ColorRange::Full;
    let (pixel_type, bytes_per_sample) = match (format, full) {
        (PixelFormat::Nv12, false) => (*b"420v", 1),
        (PixelFormat::Nv12, true) => (*b"420f", 1),
        (PixelFormat::P010, false) => (*b"x420", 2),
        (PixelFormat::P010, true) => (*b"xf20", 2),
        _ => {
            return Err(EncoderError::new(
                EncoderErrorKind::Unsupported,
                "The native Core Video probe supports NV12 or P010",
            ));
        }
    };

    // SAFETY: the documented IOSurface properties key refers to a CFString.
    // Empty properties request default IOSurface allocation. The standard
    // CFType callbacks retain the key and property dictionary.
    let buffer = unsafe {
        let properties = OwnedCf::new(
            CFDictionaryCreate(
                ptr::null(),
                ptr::null(),
                ptr::null(),
                0,
                &KEY_CALLBACKS,
                &VALUE_CALLBACKS,
            ),
            "Could not allocate Core Video IOSurface properties",
        )?;
        let attributes = OwnedCf::new(
            CFDictionaryCreate(
                ptr::null(),
                &IOSURFACE_PROPERTIES_KEY,
                &properties.raw(),
                1,
                &KEY_CALLBACKS,
                &VALUE_CALLBACKS,
            ),
            "Could not allocate Core Video pixel buffer attributes",
        )?;
        let mut buffer = ptr::null();
        if CVPixelBufferCreate(
            ptr::null(),
            width as usize,
            height as usize,
            u32::from_be_bytes(pixel_type),
            attributes.raw(),
            &mut buffer,
        ) != 0
        {
            return Err(failure(
                "Core Video could not allocate a native probe surface",
            ));
        }
        OwnedCf::new(buffer, "Core Video returned no native probe surface")?
    };

    // SAFETY: buffer is an owning pixel buffer allocated above. Explicitly
    // unlock even when plane validation fails, before any lease is exported.
    if unsafe { CVPixelBufferLockBaseAddress(buffer.raw(), 0) } != 0 {
        return Err(failure(
            "Core Video could not lock the probe surface for initialization",
        ));
    }
    let filled = fill(
        &buffer,
        width as usize,
        height as usize,
        bytes_per_sample,
        full,
    );
    let unlocked = unsafe { CVPixelBufferUnlockBaseAddress(buffer.raw(), 0) };
    if unlocked != 0 {
        CleanupFailure::new("Core Video refused to end CPU access to the associated IOSurface")
            .warn(
                logger,
                "Could not unlock the Core Video probe image",
                "The probe releases the image and keeps any earlier failure.",
            );
    }
    filled?;
    if unlocked != 0 {
        return Err(failure(
            "The Core Video probe surface is unavailable for encoding",
        ));
    }

    Ok(buffer)
}

fn fill(
    buffer: &OwnedCf,
    width: usize,
    height: usize,
    bytes_per_sample: usize,
    full: bool,
) -> EncoderResult<()> {
    if unsafe { CVPixelBufferGetPlaneCount(buffer.raw()) } != 2 {
        return Err(failure(
            "The Core Video probe surface did not return two planes",
        ));
    }
    let (black, white, neutral) = match (bytes_per_sample, full) {
        (1, false) => (16_u16, 235_u16, 128_u16),
        (1, true) => (0, 255, 128),
        (2, false) => (64 << 6, 940 << 6, 512 << 6),
        (2, true) => (0, 1023 << 6, 512 << 6),
        _ => unreachable!("validated sample width"),
    };

    for (plane, channels, columns, rows) in [(0, 1, width, height), (1, 2, width / 2, height / 2)] {
        let row_bytes = columns
            .checked_mul(channels * bytes_per_sample)
            .ok_or_else(|| failure("The Core Video probe row length exceeds addressable memory"))?;
        // SAFETY: the buffer is CPU-write-locked. Verify the plane's layout
        // before treating each active row as a mutable slice.
        let (base, stride, plane_width, plane_height) = unsafe {
            (
                CVPixelBufferGetBaseAddressOfPlane(buffer.raw(), plane),
                CVPixelBufferGetBytesPerRowOfPlane(buffer.raw(), plane),
                CVPixelBufferGetWidthOfPlane(buffer.raw(), plane),
                CVPixelBufferGetHeightOfPlane(buffer.raw(), plane),
            )
        };
        if base.is_null()
            || stride < row_bytes
            || plane_width != columns
            || plane_height != rows
            || stride
                .checked_mul(rows)
                .is_none_or(|total| total > isize::MAX as usize)
        {
            return Err(failure(
                "Core Video returned an inconsistent probe plane layout",
            ));
        }
        for y in 0..rows {
            let line = unsafe { std::slice::from_raw_parts_mut(base.add(y * stride), row_bytes) };
            for (x, sample) in line.chunks_exact_mut(bytes_per_sample).enumerate() {
                let value = if plane == 1 {
                    neutral
                } else if x < columns / 2 {
                    black
                } else {
                    white
                };
                sample.copy_from_slice(&value.to_le_bytes()[..bytes_per_sample]);
            }
        }
    }
    Ok(())
}

fn failure(reason: &'static str) -> EncoderError {
    EncoderError::new(EncoderErrorKind::Unavailable, reason)
}

#[test]
#[ignore = "requires a macOS host with hardware VideoToolbox and independent FFmpeg tools"]
fn native_videotoolbox_iosurface_roundtrip() {
    use std::time::{Duration, Instant};
    use vibeshine_sdk::{
        encoder::{
            BitDepth, Codec, ColorSpace, DrainResult, EncoderConfig, EncoderFrame, EncoderProvider,
            FrameKind, FrameRate, SubmitResult,
        },
        lifecycle::ProviderScope,
    };

    let provider = crate::FfmpegProvider::for_backends(&["videotoolbox"]);
    let scope = ProviderScope::new(Logger::stderr("videotoolbox-qualification"));
    let context = scope.context();
    let width = 320;
    let height = 180;
    let sequence = 17;
    let timestamp_ns = 283_616_667;

    for (codec, format, hdr, luma) in [
        (Codec::H264, PixelFormat::Nv12, false, (16, 235, 8)),
        (Codec::Hevc, PixelFormat::P010, true, (64, 940, 14)),
    ] {
        let mut config = EncoderConfig::new(
            codec,
            width,
            height,
            FrameRate {
                numerator: 60_000,
                denominator: 1001,
            },
            8_000_000,
            FrameKind::Native(NativeFormat::CvPixelBuffer(format)),
        );
        if hdr {
            config.bit_depth = BitDepth::Ten;
            config.color.space = ColorSpace::Bt2020Pq;
        }
        provider
            .probe("videotoolbox", &config, &context)
            .expect("probe native VideoToolbox input");
        let mut session = provider
            .open("videotoolbox", &config, &context)
            .expect("open native VideoToolbox");
        let image = ProbeImage::new(width, height, format, config.color, context.logger())
            .expect("allocate and initialize IOSurface fixture");
        let frame = image.frame(sequence, timestamp_ns);
        drop(image);
        assert!(matches!(
            session
                .submit(EncoderFrame::Native(frame))
                .expect("submit native frame"),
            SubmitResult::Accepted
        ));

        let mut packet = session.poll().expect("poll native coded frame");
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(Instant::now() < deadline, "VideoToolbox did not drain");
            match session.drain().expect("drain coded VideoToolbox frame") {
                DrainResult::Output(unit) => {
                    assert!(
                        packet.replace(unit).is_none(),
                        "one native submission produced multiple access units"
                    );
                }
                DrainResult::Pending => std::thread::sleep(Duration::from_millis(1)),
                DrainResult::Complete => break,
            }
        }
        session.cleanup().expect("retire VideoToolbox");
        let packet = packet.expect("one native submission produced no access unit");
        assert!(packet.keyframe && crate::bitstream::key_headers(codec, &packet.bytes));
        assert_eq!(
            (packet.sequence, packet.timestamp_ns),
            (sequence, timestamp_ns)
        );
        crate::test_decode::decode_and_verify("videotoolbox", &config, luma, &packet.bytes);
    }
}
