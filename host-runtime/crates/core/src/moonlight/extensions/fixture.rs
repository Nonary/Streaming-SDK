use super::*;
use crate::moonlight::Mode;
use std::time::Duration;

pub(super) fn config() -> Config {
    Config {
        mode: Mode::parse("1280x720x60").unwrap(),
        encoding_millihz: None,
        bitrate_bps: 7_000_000,
        packet_size: 1024,
        min_fec: 1,
        fec_percentage: 10,
        ping_token: [23; 16],
        connect_data: 0x1245789,
        audio_duration_ms: 5,
        audio_encrypted: true,
        haptics_pcm: true,
        capture_timing: false,
        delivery_reports: false,
        hdr_requested: false,
        rtx_hdr: None,
        video: Default::default(),
        pyrowave: None,
    }
}

pub(super) fn settings() -> StreamSettings {
    StreamSettings {
        audio: true,
        controller: true,
        sink: None,
        local_audio: false,
        #[cfg(target_os = "macos")]
        macos_output: None,
    }
}

pub(super) fn bind(extensions: &Extensions, retained: Option<u64>) -> (Bindings, Watch) {
    extensions.begin(
        config(),
        &settings(),
        1,
        retained,
        Instant::now() + Duration::from_secs(2),
    )
}
