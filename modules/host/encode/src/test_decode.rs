//! Independent decoder checks for native GPU qualification fixtures.

use std::{
    path::PathBuf,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
use vibeshine_sdk::encoder::{BitDepth, Chroma, Codec, ColorSpace, EncoderConfig};

pub(crate) fn decode_and_verify(
    route: &str,
    config: &EncoderConfig,
    luma: (u16, u16, u16),
    bytes: &[u8],
) {
    let (width, height) = (config.width, config.height);
    let (codec_name, demuxer) = match config.codec {
        Codec::H264 => ("h264", "h264"),
        Codec::Hevc => ("hevc", "hevc"),
        Codec::Av1 => ("av1", "obu"),
        Codec::PyroWave => unreachable!(),
    };
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let location = std::env::var_os("VIBESHINE_TEST_ENCODER_OUTPUT")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join(format!(
            "vibeshine-encoder-{route}-{codec_name}-{}-{unique}",
            std::process::id()
        ));
    std::fs::create_dir(&location).expect("create isolated qualification output");
    let input = location.join(format!("frame.{demuxer}"));
    std::fs::write(&input, bytes).expect("save the independently decoded access unit");

    let mut probe = Command::new(
        std::env::var_os("VIBESHINE_TEST_FFPROBE").unwrap_or_else(|| "ffprobe".into()),
    );
    let probe = probe
        .args(["-v", "error", "-f", demuxer, "-select_streams", "v:0", "-show_entries",
            "stream=codec_name,profile,width,height,pix_fmt,color_range,color_space,color_transfer,color_primaries"])
        .arg(&input).output().expect("run ffprobe");
    assert!(
        probe.status.success(),
        "ffprobe failed for {}",
        input.display()
    );
    let properties = String::from_utf8(probe.stdout).expect("ASCII stream metadata");
    if cfg!(target_os = "windows") {
        let profile = match (config.codec, config.chroma, config.bit_depth) {
            (Codec::Hevc, Chroma::Yuv420, BitDepth::Eight) | (Codec::Av1, Chroma::Yuv420, _) => {
                Some("Main")
            }
            (Codec::Hevc, Chroma::Yuv420, BitDepth::Ten) => Some("Main 10"),
            (Codec::Hevc, Chroma::Yuv444, _) => Some("Rext"),
            (Codec::Av1, Chroma::Yuv444, _) => Some("High"),
            _ => None,
        };
        if let Some(profile) = profile {
            assert!(
                properties
                    .lines()
                    .any(|line| line.strip_prefix("profile=") == Some(profile)),
                "missing {profile} profile in {properties}"
            );
        }
    }
    let (space, transfer, primaries) = if config.color.space == ColorSpace::Bt2020Pq {
        ("bt2020nc", "smpte2084", "bt2020")
    } else {
        ("bt709", "bt709", "bt709")
    };
    let pixel = match (config.chroma, config.bit_depth) {
        (Chroma::Yuv420, BitDepth::Eight) => "yuv420p",
        (Chroma::Yuv420, BitDepth::Ten) => "yuv420p10le",
        (Chroma::Yuv444, BitDepth::Eight) => "yuv444p",
        (Chroma::Yuv444, BitDepth::Ten) => "yuv444p10le",
    };
    for expected in [
        format!("codec_name={codec_name}"),
        format!("width={width}"),
        format!("height={height}"),
        format!("pix_fmt={pixel}"),
        "color_range=tv".to_owned(),
        format!("color_space={space}"),
        format!("color_transfer={transfer}"),
        format!("color_primaries={primaries}"),
    ] {
        assert!(
            properties.lines().any(|line| line == expected),
            "missing {expected} in {properties}"
        );
    }

    let decoded =
        Command::new(std::env::var_os("VIBESHINE_TEST_FFMPEG").unwrap_or_else(|| "ffmpeg".into()))
            .args(["-v", "error", "-xerror", "-f", demuxer, "-i"])
            .arg(&input)
            .args([
                "-frames:v",
                "1",
                "-pix_fmt",
                pixel,
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .output()
            .expect("run independent FFmpeg decoder");
    assert!(
        decoded.status.success(),
        "FFmpeg failed for {}",
        input.display()
    );
    let samples = (width * height * 3) as usize
        / if config.chroma == Chroma::Yuv420 {
            2
        } else {
            1
        };
    let ten_bit = config.bit_depth == BitDepth::Ten;
    assert_eq!(decoded.stdout.len(), samples * if ten_bit { 2 } else { 1 });
    let sample = |x| {
        let index = (height / 2 * width + x) as usize;
        if ten_bit {
            u16::from_le_bytes([decoded.stdout[index * 2], decoded.stdout[index * 2 + 1]])
        } else {
            decoded.stdout[index] as u16
        }
    };
    let (black, white, tolerance) = luma;
    assert!(sample(width / 4).abs_diff(black) <= tolerance);
    assert!(sample(width * 3 / 4).abs_diff(white) <= tolerance);
    eprintln!("Qualified {route}; artifacts: {}", location.display());
}
