//! Exercise the platform capture hook as an external host would.
#![cfg(any(
    windows,
    target_os = "android",
    target_os = "macos",
    target_os = "linux"
))]

use vibeshine_sdk::{
    encoder::{BitDepth, Chroma, Codec},
    lifecycle::{ProviderContext, ProviderScope},
    logging::Logger,
    outcome::Completion,
    session::{CaptureFrame, StreamHooks, StreamInfo},
    stream::{CaptureHooks, frame_observation},
};

struct Observer;

impl StreamHooks for Observer {
    fn capture(
        &self,
        stream: &StreamInfo,
        _: &ProviderContext,
        hooks: &mut CaptureHooks<CaptureFrame>,
    ) {
        let size = (stream.width, stream.height);
        hooks.after(move |reply| {
            if let Ok(Some(frame)) = reply {
                #[cfg(target_os = "linux")]
                assert_eq!((frame.width, frame.height), size);
                #[cfg(not(target_os = "linux"))]
                assert_eq!(frame.dimensions(), size);
            }
        });
    }
}

fn round_trip(frame: Option<CaptureFrame>) -> Option<CaptureFrame> {
    let stream = StreamInfo {
        session_id: 1,
        generation: 1,
        resuming: false,
        app_id: 1,
        width: 64,
        height: 32,
        fps: 60,
        bitrate_bps: 1_000_000,
        codec: Codec::H264,
        bit_depth: BitDepth::Eight,
        chroma: Chroma::Yuv420,
        hdr_requested: false,
        audio: false,
        audio_duration_ms: 5,
        controller: false,
        haptics_pcm: false,
    };
    let scope = ProviderScope::new(Logger::stderr("capture"));
    let mut hooks = CaptureHooks::default();
    Observer.capture(&stream, &scope.context(), &mut hooks);
    assert_eq!(hooks.len(), 1);
    scope.started();
    let mut pending = frame;
    let call = Completion::run(|decision| {
        hooks.run((), decision, frame_observation, |(), d| {
            d.fulfill(Ok(pending.take()))
        })
    });
    call.decision.check_result(call.result.is_ok()).unwrap();
    call.result.unwrap()
}

#[test]
fn capture_hook_preserves_idle() {
    assert!(round_trip(None).is_none());
}

#[cfg(not(target_os = "linux"))]
#[test]
fn capture_hook_preserves_cpu_pixels_and_timestamp() {
    use vibeshine_sdk::stream::{BlackFrames, CaptureProvider};
    let mut source = BlackFrames::new(64, 32, || 77);
    let input = Completion::run(|d| source.capture(d));
    input.decision.check_result(input.result.is_ok()).unwrap();
    let output = round_trip(input.result.unwrap()).unwrap();
    output.validate().unwrap();
    assert_eq!(output.timestamp_ns(), 77);
    let CaptureFrame::Cpu(cpu) = output else {
        panic!("expected CPU pixels")
    };
    assert_eq!(cpu.bytes, [0, 0, 0, 255].repeat(64 * 32));
}

#[cfg(target_os = "android")]
#[test]
fn image_reader_plane_crosses_the_android_capture_hook() {
    use vibeshine_sdk::stream::android::Rgba8888;
    let image = Rgba8888 {
        width: 64,
        height: 32,
        pixel_stride: 4,
        row_stride: 260,
        color: None,
    };
    let input = image.frame(&[23; 260 * 32 - 4][..], 7, 123).unwrap();
    let frame = round_trip(Some(input)).unwrap();
    frame.validate().unwrap();
    assert_eq!((frame.sequence(), frame.timestamp_ns()), (7, 123));
    let CaptureFrame::Cpu(output) = frame else {
        panic!("expected CPU pixels")
    };
    assert_eq!(output.bytes, [23; 64 * 32 * 4]);
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod macos {
    use super::*;
    use std::{ffi::c_void, num::NonZeroUsize, ptr, sync::Arc};
    use vibeshine_sdk::encoder::{NativeFormat, NativeFrame, NativeResource, PixelFormat};

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        fn CVPixelBufferCreate(
            allocator: *const c_void,
            width: usize,
            height: usize,
            format: u32,
            attributes: *const c_void,
            output: *mut *const c_void,
        ) -> i32;
        fn CVPixelBufferGetWidth(buffer: *const c_void) -> usize;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFRelease(value: *const c_void);
    }

    struct Buffer(NonZeroUsize);

    impl Drop for Buffer {
        fn drop(&mut self) {
            // SAFETY: sole owning reference returned by CVPixelBufferCreate.
            unsafe { CFRelease(self.0.get() as *const c_void) };
        }
    }

    #[test]
    fn core_video_capture_lease_survives_async_read() {
        let mut image = ptr::null();
        let bgra = u32::from_be_bytes(*b"BGRA");
        // SAFETY: Core Video writes a retained buffer on success.
        let status =
            unsafe { CVPixelBufferCreate(ptr::null(), 64, 32, bgra, ptr::null(), &mut image) };
        assert_eq!(status, 0);
        let handle = NonZeroUsize::new(image as usize).unwrap();
        let owner = Arc::new(Buffer(handle));
        let released = Arc::downgrade(&owner);
        // SAFETY: the buffer remains immutable and owned until the final read.
        let resource = unsafe { NativeResource::from_cv_pixel_buffer(handle, owner) };
        let frame = CaptureFrame::Native(NativeFrame {
            width: 64,
            height: 32,
            format: NativeFormat::CvPixelBuffer(PixelFormat::Bgra8),
            color: None,
            sequence: 1,
            timestamp_ns: 42,
            subresource_index: 0,
            resource,
        });
        let output = round_trip(Some(frame)).unwrap();
        output.validate().unwrap();
        let CaptureFrame::Native(native) = output else {
            panic!("expected a leased pixel buffer")
        };
        let lease = native.resource.retain();
        let handle = native.resource.handle();
        drop(native);
        assert!(released.upgrade().is_some());
        std::thread::spawn(move || {
            // SAFETY: the lease pins this buffer for this metadata query.
            let width = unsafe { CVPixelBufferGetWidth(handle.get() as *const c_void) };
            assert_eq!(width, 64);
            drop(lease);
        })
        .join()
        .unwrap();
        assert!(released.upgrade().is_none());
    }
}
