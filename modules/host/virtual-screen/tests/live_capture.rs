#![cfg(target_os = "linux")]

use rustix::fs::{OFlags, fcntl_getfl};
use rustix::io::{FdFlags, fcntl_getfd};
use std::os::fd::AsRawFd;
use std::time::{Duration, Instant};
use vibeshine_sdk::{logging::Logger, stream::CaptureProvider};
use vibeshine_virtual_screen::{
    FrameColor, VirtualFrame, VirtualScreenCapture, VirtualScreenSource,
};

const SAMPLE_DURATION: Duration = Duration::from_secs(5);

fn setting(name: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| panic!("set {name} for the leased test output"))
}

fn next_frame(provider: &mut VirtualScreenCapture) -> VirtualFrame {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(frame) = provider
            .capture(&mut Default::default())
            .expect("capture request")
        {
            return frame;
        }
        assert!(Instant::now() < deadline, "no fresh leased frame");
    }
}

#[test]
#[ignore = "requires an already leased and continually presenting Linux sandbox output"]
fn publication_time_capture_sustains_cadence() {
    let connector = setting("VIBESHINE_TEST_CONNECTOR")
        .parse()
        .expect("a nonzero public connector number");
    assert_ne!(connector, 0);
    let size = setting("VIBESHINE_TEST_SIZE");
    let (width, height) = size.split_once('x').expect("size in WIDTHxHEIGHT form");
    let width: u32 = width.parse().expect("frame width");
    let height: u32 = height.parse().expect("frame height");
    let fourcc = setting("VIBESHINE_TEST_FOURCC");
    let format = u32::from_le_bytes(
        fourcc
            .as_bytes()
            .try_into()
            .expect("four-character DRM format"),
    );
    let color = setting("VIBESHINE_TEST_COLOR");
    assert!(matches!(color.as_str(), "srgb" | "bt2020-pq"));
    let minimum_fps: u32 = setting("VIBESHINE_TEST_MIN_FPS")
        .parse()
        .expect("minimum frames per second");
    assert_ne!(minimum_fps, 0);
    let check_metadata = |frame: &VirtualFrame| {
        assert_eq!(
            (frame.width, frame.height, frame.fourcc),
            (width, height, format)
        );
        assert!(!frame.planes.is_empty());
        assert!(frame.planes.iter().all(|plane| plane.pitch > 0));
        match (&frame.color, color.as_str()) {
            (FrameColor::Srgb, "srgb") => (),
            (FrameColor::Bt2020Pq(metadata), "bt2020-pq") => {
                assert_eq!(&metadata[..6], &[0, 0, 0, 0, 2, 0]);
            }
            (color, expected) => panic!("expected {expected} metadata, received {color:?}"),
        }
    };

    let mut capture = VirtualScreenCapture::open(
        VirtualScreenSource {
            card: None,
            connector,
        },
        Logger::stderr("vibeshine.virtual-screen.live-test"),
    )
    .expect("open the leased sandbox output as its assigned OS user");
    let held = next_frame(&mut capture);
    check_metadata(&held);
    assert!(held.timestamp_ns > 0 && held.sequence > 0);
    for plane in &held.planes {
        let dma_buf = &plane.dma_buf;
        assert_eq!(
            fcntl_getfl(dma_buf).unwrap() & OFlags::ACCMODE,
            OFlags::RDONLY
        );
        assert!(fcntl_getfd(dma_buf).unwrap().contains(FdFlags::CLOEXEC));
        let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", dma_buf.as_raw_fd()))
            .expect("read the exported DMA-BUF descriptor information");
        assert!(
            fdinfo.lines().any(|line| {
                line.split_once(':').is_some_and(|(name, value)| {
                    name == "exp_name" && value.trim() == "vibeshine_drm"
                })
            }),
            "expected a Vibeshine DRM DMA-BUF: {fdinfo}"
        );
    }
    let mut sequence = held.sequence;
    let mut timestamp = held.timestamp_ns;
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        capture
            .capture(&mut Default::default())
            .expect("capture while holding a lease")
            .is_none()
    );
    drop(held);

    let resumed = next_frame(&mut capture);
    check_metadata(&resumed);
    assert!(resumed.sequence > sequence && resumed.timestamp_ns > timestamp);
    sequence = resumed.sequence;
    timestamp = resumed.timestamp_ns;
    drop(resumed);

    let deadline = Instant::now() + SAMPLE_DURATION;
    let (mut frames, mut empty, mut largest_gap) = (0, 0, 0);
    while Instant::now() < deadline {
        let Some(frame) = capture
            .capture(&mut Default::default())
            .expect("sustained capture")
        else {
            empty += 1;
            continue;
        };
        check_metadata(&frame);
        assert!(frame.sequence > sequence && frame.timestamp_ns > timestamp);
        largest_gap = largest_gap.max(frame.sequence - sequence);
        sequence = frame.sequence;
        timestamp = frame.timestamp_ns;
        frames += 1;
    }
    println!(
        "{frames} frames in {SAMPLE_DURATION:?}, {empty} empty requests, largest sequence gap {largest_gap}"
    );
    assert!(
        frames >= u64::from(minimum_fps) * SAMPLE_DURATION.as_secs(),
        "capture did not sustain the requested {minimum_fps} frames per second"
    );
}

#[test]
#[ignore = "requires a leased Linux test output presenting with a known gamma LUT"]
fn leased_frame_preserves_the_exact_crtc_gamma_blob() {
    let connector = setting("VIBESHINE_TEST_CONNECTOR").parse().unwrap();
    let card = setting("VIBESHINE_TEST_GAMMA_CARD").parse().unwrap();
    let crtc = setting("VIBESHINE_TEST_GAMMA_CRTC").parse().unwrap();
    let count: usize = setting("VIBESHINE_TEST_GAMMA_ENTRIES").parse().unwrap();
    let expected: [u16; 3] = setting("VIBESHINE_TEST_GAMMA_FIRST")
        .split(',')
        .map(|channel| channel.parse().unwrap())
        .collect::<Vec<_>>()
        .try_into()
        .expect("three comma-separated RGB16 values");
    let mut capture = VirtualScreenCapture::open(
        VirtualScreenSource {
            card: Some(card),
            connector,
        },
        Logger::stderr("vibeshine.virtual-screen.live-gamma-test"),
    )
    .expect("open the leased sandbox output with calibration transfer");
    let first = next_frame(&mut capture);
    let gamma = first
        .gamma_lut
        .as_ref()
        .expect("leased frame has a calibrated LUT");
    let source = gamma.source();
    assert_eq!((source.drm_card, source.crtc_id), (card, crtc));
    assert_ne!(source.blob_id, 0);
    assert_eq!(gamma.entries().len(), count);
    assert_eq!(gamma.sample([0; 3]), expected);
    let snapshot = gamma.clone();
    let sequence = first.sequence;
    drop(first);

    let next = next_frame(&mut capture);
    assert!(next.sequence > sequence);
    assert_eq!(next.gamma_lut.as_ref(), Some(&snapshot));
    println!(
        "Virtual-{connector} published {count} calibrated RGB16 entries from CRTC {crtc}, blob {}",
        source.blob_id
    );
}
