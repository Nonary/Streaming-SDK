use super::*;
use streaming_client_runtime::{
    DecoderPolicy, FixtureOptions, Mode, PostProcess, Stream, VaapiDevice,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Signed {
    directory: PathBuf,
    publisher_key: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Filter {
    Grayscale,
    Signed(Signed),
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Video {
    mode: Option<String>,
    profile: Option<String>,
    decoder: Option<String>,
    vaapi: Option<String>,
    wayland_feedback: bool,
    overlay: bool,
    managed_plugins: bool,
    post_process: Option<Filter>,
}

impl Video {
    pub(super) fn options(self) -> Result<FixtureOptions> {
        Ok(FixtureOptions {
            mode: self
                .mode
                .as_deref()
                .map(Mode::parse)
                .transpose()
                .map_err(Error::invalid)?,
            profile: self.profile,
            decoder: self
                .decoder
                .as_deref()
                .map(DecoderPolicy::parse)
                .transpose()
                .map_err(Error::invalid)?,
            vaapi: self.vaapi.map(|s| {
                if s == "auto" {
                    VaapiDevice::Auto
                } else {
                    VaapiDevice::Path(s.into())
                }
            }),
            wayland_feedback: self.wayland_feedback,
            overlay: self.overlay,
            managed_plugins: self.managed_plugins,
            post_process: self.post_process.map(|p| match p {
                Filter::Grayscale => PostProcess::Grayscale,
                Filter::Signed(Signed {
                    directory,
                    publisher_key,
                }) => PostProcess::Signed {
                    directory,
                    publisher_key,
                },
            }),
        })
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Options {
    video: Video,
    bitrate_kbps: Option<u64>,
    packet_pace_mbps: Option<i32>,
    channels: Option<u32>,
    channel_mask: Option<String>,
    stereo: bool,
    host_speakers: bool,
    mute_inactive: bool,
    optimize: bool,
    presentation: Option<String>,
    latency: Option<String>,
    vrr: Option<String>,
    repair_tolerance_us: Option<u32>,
    stats: bool,
    layout: Option<serde_json::Value>,
    timing_file: Option<PathBuf>,
    trace_dir: Option<PathBuf>,
    verify_rgb: bool,
    controller: Option<String>,
    desktop: Option<String>,
    face_map: Option<Signed>,
    resume: Option<bool>,
    library_host: Option<String>,
    invocation: Option<Vec<u8>>,
    haptics: Option<String>,
}

impl Options {
    pub(super) fn stream(self, peer: Option<&Peer>) -> Result<Stream> {
        use streaming_client_runtime::{
            ControllerOptions, DesktopOptions, Presentation, SignedFaceMap, Ullm,
            timing_feed::StatsLayout,
        };
        let v = self.video.options()?;
        #[cfg(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "android",
            windows
        ))]
        let haptics = if let Some(mode) = self.haptics {
            let callback = peer
                .ok_or_else(|| Error::invalid("haptics requires peer"))?
                .clone();
            let out = streaming_client_runtime::HapticsOutput::new(move |pcm| {
                let mut bytes = Vec::with_capacity(6 + pcm.samples.len());
                bytes.extend_from_slice(&pcm.controller.to_le_bytes());
                bytes.extend_from_slice(&pcm.sequence.to_le_bytes());
                bytes.extend_from_slice(pcm.samples);
                // Late/dropped actuator samples are not a stream-failure signal.
                let _ = callback.invoke("client.haptics", &bytes);
            });
            Some(match mode.as_str() {
                "physical" => out,
                "virtual" => out.virtual_pad(),
                _ => return Err(Error::invalid("invalid haptics source")),
            })
        } else {
            None
        };
        #[cfg(not(any(
            target_os = "linux",
            target_os = "macos",
            target_os = "android",
            windows
        )))]
        if self.haptics.is_some() {
            return Err(Error::unsupported());
        }
        Ok(Stream {
            mode: v.mode,
            profile: v.profile,
            decoder: v.decoder,
            display_name: None,
            display_origin: None,
            vaapi: v.vaapi,
            wayland_feedback: v.wayland_feedback,
            overlay: v.overlay,
            managed_plugins: v.managed_plugins,
            post_process: v.post_process,
            bitrate_kbps: self.bitrate_kbps,
            packet_pace_mbps: self.packet_pace_mbps,
            channels: self.channels,
            channel_mask: self.channel_mask,
            stereo: self.stereo,
            host_speakers: self.host_speakers,
            mute_inactive: self.mute_inactive,
            optimize: self.optimize,
            presentation: self
                .presentation
                .as_deref()
                .map(Presentation::parse)
                .transpose()
                .map_err(Error::invalid)?,
            latency: match self.latency.as_deref() {
                None | Some("off") => Ullm::Off,
                Some("scheduled") => Ullm::Scheduled,
                Some("composition_control") => Ullm::CompositionControl,
                _ => return Err(Error::invalid("invalid latency policy")),
            },
            vrr: self.vrr,
            repair_tolerance_us: self.repair_tolerance_us,
            stats: self.stats,
            layout: match self.layout {
                Some(layout) => Some(StatsLayout::parse(&json(layout)?).map_err(Error::invalid)?),
                None => None,
            },
            timing_file: self.timing_file,
            trace_dir: self.trace_dir,
            verify_rgb: self.verify_rgb,
            controller: match self.controller {
                Some(s) => ControllerOptions::parse(&s)
                    .ok_or_else(|| Error::invalid("invalid controller settings"))?,
                None => Default::default(),
            },
            desktop: match self.desktop {
                Some(s) => DesktopOptions::parse(&s)
                    .ok_or_else(|| Error::invalid("invalid desktop settings"))?,
                None => Default::default(),
            },
            face_map: self.face_map.map(|s| SignedFaceMap {
                directory: s.directory,
                publisher_key: s.publisher_key,
            }),
            resume: self.resume,
            library_host: self.library_host,
            invocation: self.invocation,
            #[cfg(any(
                target_os = "linux",
                target_os = "macos",
                target_os = "android",
                windows
            ))]
            haptics,
        })
    }
}
