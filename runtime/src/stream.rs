//! Common request conversion for embedded sessions and the backend CLI.
use crate::{
    ControllerOptions, DecoderPolicy, DesktopOptions, Mode, Presentation, Result, SignedFaceMap,
    Ullm, plugins, session, timing_feed, video,
};
use std::path::{Path, PathBuf};

/// Linux VA-API device selection for the linked decoder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VaapiDevice {
    /// Try available render nodes in turn.
    Auto,
    /// Use only the specified absolute device path.
    Path(PathBuf),
}

impl VaapiDevice {
    pub(crate) fn parse_option(flag: &str) -> Option<Self> {
        if flag == "--vaapi" {
            Some(Self::Auto)
        } else {
            flag.strip_prefix("--vaapi=")
                .map(|path| Self::Path(path.into()))
        }
    }

    pub(crate) fn into_preference(
        self,
        policy: Option<DecoderPolicy>,
        profile: Option<&str>,
    ) -> Result<video::DecodePreference> {
        if policy == Some(DecoderPolicy::Software) {
            return Err("VA-API cannot be combined with a software decoder".into());
        }
        video::DecodePreference::vaapi(self, profile)
    }
}

fn parse_display_origin(value: &str) -> Result<(i32, i32)> {
    let parsed = value.split_once(',').and_then(|(x, y)| {
        if y.contains(',') {
            return None;
        }
        Some((x.parse::<i32>().ok()?, y.parse::<i32>().ok()?))
    });
    parsed.ok_or_else(|| "invalid output display origin".into())
}

pub use streaming_client_plugins::PostProcess;

/// Settings for a blocking session. Unspecified values follow the backend CLI.
///
/// ```
/// use streaming_client_runtime::{ControllerOptions, DecoderPolicy, DesktopOptions, Mode, Stream};
/// let request = Stream {
///     mode: Some(Mode::parse("1920x1080x60")?),
///     decoder: Some(DecoderPolicy::Automatic),
///     channels: Some(2),
///     controller: ControllerOptions { background: true, ..Default::default() },
///     desktop: DesktopOptions { absolute: true, ..Default::default() },
///     ..Stream::default()
/// };
/// # streaming_client_runtime::Result::Ok(())
/// ```
#[derive(Default)]
pub struct Stream {
    pub mode: Option<Mode>,
    pub bitrate_kbps: Option<u64>,
    /// Provider-specific codec name. GameStream validates its own supported profiles.
    pub profile: Option<String>,
    /// GameStream PyroWave packet pacing in Mbps.
    pub packet_pace_mbps: Option<i32>,
    /// Missing policy preserves the selected provider’s default. A hardware
    /// requirement also applies to packaged decoders.
    pub decoder: Option<DecoderPolicy>,
    /// Name of the local SDL display selected by the Linux launcher window.
    pub display_name: Option<String>,
    /// Global logical origin of the launcher display, used when SDL names differ.
    pub display_origin: Option<(i32, i32)>,
    /// Request Linux VA-API decoding for H.264, HEVC or AV1. Set [Self::decoder]
    /// to [DecoderPolicy::Hardware] to forbid software fallback.
    pub vaapi: Option<VaapiDevice>,
    /// Preset channel count. Leave audio options unset for host-only playback.
    pub channels: Option<u32>,
    /// Speaker positions instead of a channel count, e.g. `0x33`. Forwarded to the host provider.
    pub channel_mask: Option<String>,
    /// Enable stereo playback. Do not combine with a channel preset or mask.
    pub stereo: bool,
    pub host_speakers: bool,
    pub mute_inactive: bool,
    /// Request GameStream host optimization on launch.
    pub optimize: bool,
    pub presentation: Option<Presentation>,
    pub latency: Ullm,
    /// A saved six-field VRR profile or `"0"` to disable VRR.
    pub vrr: Option<String>,
    /// SDL smoothing tolerance, 250 to 2000 microseconds in 250 microsecond steps.
    pub repair_tolerance_us: Option<u32>,
    pub stats: bool,
    /// Open the live timing graph at startup.
    pub overlay: bool,
    pub layout: Option<timing_feed::StatsLayout>,
    pub timing_file: Option<PathBuf>,
    /// Absolute path for diagnostics output.
    pub trace_dir: Option<PathBuf>,
    /// Enable the Wayland feedback diagnostics on Linux.
    pub wayland_feedback: bool,
    /// Test the expected rotating RGB bars using the linked SDL renderer.
    pub verify_rgb: bool,
    pub controller: ControllerOptions,
    /// Optional player-one waveform output for GameStream. Leave unset for
    /// native DualSense playback. See [crate::HapticsOutput].
    #[cfg(sdl_controllers)]
    pub haptics: Option<crate::HapticsOutput>,
    /// Keyboard and pointer behavior. Set `grab` to 0 for off, 1 for
    /// fullscreen only or 2 for always.
    pub desktop: DesktopOptions,
    pub managed_plugins: bool,
    pub post_process: Option<PostProcess>,
    /// Cannot be combined with another controller map or the built-in swap.
    pub face_map: Option<SignedFaceMap>,
    /// Require resume (`Some(true)`), launch (`Some(false)`) or let the
    /// provider choose from the authenticated host state (`None`).
    pub resume: Option<bool>,
    /// Host identity from the selected library. [crate::Client::stream_app] sets it.
    pub library_host: Option<String>,
    /// Provider-specific JSON invocation, up to 8 KiB.
    pub invocation: Option<Vec<u8>>,
}

const MAX_INVOCATION_BYTES: usize = 8192;

pub(crate) fn validate_trace_dir(dir: &Path) -> Result<()> {
    if !dir.is_absolute() {
        return Err("diagnostics requires an absolute local directory".into());
    }
    Ok(())
}

impl Stream {
    pub(crate) fn into_options(self) -> Result<session::Options> {
        self.resolve(None)
    }

    fn validate(&self) -> Result<()> {
        if let Some(mode) = self.mode {
            mode.validate()?;
        }
        if self
            .invocation
            .as_ref()
            .is_some_and(|data| data.len() > MAX_INVOCATION_BYTES)
        {
            return Err("provider invocation too large".into());
        }
        if let Some(dir) = &self.trace_dir {
            validate_trace_dir(dir)?;
        }
        if self.desktop.grab > 2 {
            return Err("invalid mouse and keyboard request".into());
        }
        if matches!(
            (self.stereo, self.channels, &self.channel_mask),
            (true, Some(_), _) | (true, _, Some(_)) | (_, Some(_), Some(_))
        ) {
            return Err("choose one audio mode: stereo, channel count or channel mask".into());
        }
        if self
            .repair_tolerance_us
            .is_some_and(|us| !(250..=2000).contains(&us) || us % 250 != 0)
        {
            return Err("invalid frame smoothing tolerance".into());
        }
        if self
            .display_name
            .as_ref()
            .is_some_and(|name| name.is_empty() || name.len() > 256)
        {
            return Err("invalid output display name".into());
        }
        if self
            .display_origin
            .is_some_and(|(x, y)| x.unsigned_abs() > 1_000_000 || y.unsigned_abs() > 1_000_000)
        {
            return Err("invalid output display origin".into());
        }
        if !cfg!(target_os = "linux") && self.wayland_feedback {
            return Err("Wayland feedback requires Linux".into());
        }
        if !cfg!(sdl_presenter) && self.repair_tolerance_us.is_some() {
            return Err("repair tolerance requires the SDL or Vulkan presenter".into());
        }
        if cfg!(windows) && self.verify_rgb {
            return Err("DXGI does not support the SDL RGB oracle or Wayland feedback".into());
        }
        if !cfg!(windows) && self.latency == Ullm::CompositionControl {
            return Err("fixed Composition control requires Windows".into());
        }
        if cfg!(target_os = "linux")
            && self.latency == Ullm::Scheduled
            && !self.presentation.unwrap_or_default().vsync
        {
            return Err("Wayland Ultra Low Latency requires V-Sync".into());
        }
        Ok(())
    }

    /// The CLI has an order-independent selection parser shared with video-fixture.
    /// Both paths verify the same plugin contracts before opening a connection.
    fn resolve(self, cli_selection: Option<plugins::Selection<'_>>) -> Result<session::Options> {
        self.validate()?;
        let vrr = self
            .vrr
            .as_deref()
            .map(video::VrrSettings::parse)
            .transpose()?;
        if !cfg!(any(windows, target_os = "linux"))
            && (vrr.is_some_and(|v| v.0[0] == 1) || self.latency != Ullm::Off)
        {
            return Err("VRR and Ultra Low Latency require Windows or Linux".into());
        }
        self.latency.validate(
            self.presentation.unwrap_or_default().vsync,
            vrr.is_some_and(|v| v.0[0] == 1),
        )?;
        let decoder = match self.vaapi {
            Some(device) => device.into_preference(self.decoder, self.profile.as_deref())?,
            // Let the host provider interpret opaque codec names during negotiation.
            None => video::DecodePreference::default(),
        };
        let selection = match cli_selection {
            Some(selection) => selection,
            None => plugins::Selection::for_request(
                self.managed_plugins,
                self.face_map.as_ref(),
                self.post_process.as_ref(),
            )?,
        };
        let mut options = session::Options::default();
        options.pad = self.controller.into();
        #[cfg(sdl_controllers)]
        {
            options.haptics = self.haptics;
        }
        options.desktop = self.desktop;
        options.mode = self.mode;
        options.display_name = self.display_name;
        options.display_origin = self.display_origin;
        options.profile_name = self.profile;
        options.bitrate_kbps = self.bitrate_kbps;
        options.pace = self.packet_pace_mbps;
        options.channels = self.channels;
        options.channel_layout = self.channel_mask;
        options.stereo = self.stereo;
        options.host_speakers = self.host_speakers;
        options.mute_inactive = self.mute_inactive;
        options.optimize = self.optimize;
        options.presentation = self.presentation;
        options.decoder = decoder;
        options.decoder_policy = self.decoder;
        options.ultra_low_latency = self.latency;
        options.stats = self.stats || self.layout.is_some();
        options.overlay = self.overlay;
        options.layout = self.layout.unwrap_or_default();
        options.timing_file = self.timing_file;
        options.trace_dir = self.trace_dir;
        options.verify_rgb = self.verify_rgb;
        options.wayland_feedback = self.wayland_feedback;
        #[cfg(sdl_presenter)]
        {
            options.repair_tolerance_us = self.repair_tolerance_us;
        }
        options.resume_requested = self.resume;
        options.invocation = self.invocation;
        options.library_host = self.library_host;
        options.vrr = vrr;
        let (selected, managed) =
            selection.resolve(plugins::manager(), plugins::stream_supports_face_maps())?;
        options.apply_plugins(selected, managed)?;
        Ok(options)
    }

    pub(crate) fn cli(flags: &[&str]) -> Result<session::Options> {
        let mut request = Self::default();
        let mut selection = plugins::Selection::default();
        let mut launcher_pipe = false;
        let mut launch_action = None;
        for &flag in flags {
            if selection.accept(flag)? {
                continue;
            }
            if let Some(action) = plugins::launch::Request::parse(flag)? {
                if launch_action.replace(action).is_some() {
                    return Err("Only one launch action may be selected".into());
                }
                continue;
            }
            let (name, value) = flag
                .split_once('=')
                .map_or((flag, None), |(name, value)| (name, Some(value)));
            match (name, value) {
                ("--invocation", Some(value))
                    if request.invocation.is_none() && value.len() <= 2 * MAX_INVOCATION_BYTES =>
                {
                    request.invocation = Some(hex::decode(value)?)
                }
                ("--launcher-pipe", None) if !launcher_pipe => launcher_pipe = true,
                ("--presentation", Some(value))
                    if cfg!(streaming_media) && request.presentation.is_none() =>
                {
                    request.presentation = Some(Presentation::parse(value)?)
                }
                ("--decoder", Some(value))
                    if cfg!(streaming_media) && request.decoder.is_none() =>
                {
                    request.decoder = Some(DecoderPolicy::parse(value)?)
                }
                ("--display-name", Some(value))
                    if cfg!(target_os = "linux")
                        && request.display_name.is_none()
                        && !value.is_empty()
                        && value.len() <= 256 =>
                {
                    request.display_name = Some(value.to_owned())
                }
                ("--display-origin", Some(value))
                    if cfg!(target_os = "linux") && request.display_origin.is_none() =>
                {
                    request.display_origin = Some(parse_display_origin(value)?)
                }
                ("--trace-dir", Some(value))
                    if cfg!(streaming_media) && request.trace_dir.is_none() =>
                {
                    request.trace_dir = Some(value.into())
                }
                ("--mode", Some(value)) if request.mode.is_none() => {
                    request.mode = Some(Mode::parse(value)?)
                }
                ("--packet-pace", Some(value)) if request.packet_pace_mbps.is_none() => {
                    request.packet_pace_mbps = Some(value.parse()?)
                }
                ("--bitrate", Some(value)) if request.bitrate_kbps.is_none() => {
                    request.bitrate_kbps = Some(value.parse()?)
                }
                ("--library-host", Some(value)) if request.library_host.is_none() => {
                    request.library_host = Some(String::from_utf8(hex::decode(value)?)?)
                }
                ("--launch" | "--resume", None) if request.resume.is_none() => {
                    request.resume = Some(flag == "--resume")
                }
                ("--verify-rgb", None) if !request.verify_rgb => request.verify_rgb = true,
                ("--repair-tolerance-us", Some(value)) if request.repair_tolerance_us.is_none() => {
                    request.repair_tolerance_us = Some(value.parse()?)
                }
                ("--vrr", Some(value)) if cfg!(streaming_media) && request.vrr.is_none() => {
                    request.vrr = Some(value.to_owned())
                }
                ("--profile", Some(value)) if request.profile.is_none() => {
                    request.profile = Some(value.to_owned())
                }
                (_, None)
                    if request.latency == Ullm::Off
                        && let Some(mode) = Ullm::parse(flag) =>
                {
                    request.latency = mode
                }
                ("--overlay", None) if !request.overlay => request.overlay = true,
                ("--channels", Some(value)) if request.channels.is_none() => {
                    request.channels = Some(value.parse()?)
                }
                ("--channel-mask", Some(value)) if request.channel_mask.is_none() => {
                    request.channel_mask = Some(value.to_owned())
                }
                ("--desktop", Some(value)) => {
                    request.desktop =
                        DesktopOptions::parse(value).ok_or("invalid mouse and keyboard request")?
                }
                ("--pad", Some(value)) => {
                    request.controller =
                        ControllerOptions::parse(value).ok_or("invalid controller request")?
                }
                ("--stats-layout", Some(value)) if cfg!(streaming_media) => {
                    request.layout = Some(crate::stats_layout(value)?)
                }
                ("--timing-feed", Some(value))
                    if cfg!(streaming_media) && request.timing_file.is_none() =>
                {
                    request.timing_file = Some(value.into())
                }
                ("--stats", None) => request.stats = true,
                ("--host-speakers", None) => request.host_speakers = true,
                ("--mute-inactive", None) => request.mute_inactive = true,
                ("--optimize", None) => request.optimize = true,
                ("--audio", None) if !request.stereo => request.stereo = true,
                ("--wayland-feedback", None) if !request.wayland_feedback => {
                    request.wayland_feedback = true
                }
                _ if request.vaapi.is_none()
                    && let Some(device) = VaapiDevice::parse_option(flag) =>
                {
                    request.vaapi = Some(device)
                }
                _ => return Err(crate::usage().into()),
            }
        }
        let mut options = request.resolve(Some(selection))?;
        options.launcher_handoff = launcher_pipe;
        options.launch_action = launch_action;
        Ok(options)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(streaming_media)]
    #[test]
    fn cli_and_embedding_preserve_session_settings() {
        let typed = Stream {
            mode: Some(Mode::default()),
            profile: Some("pyrowave".into()),
            packet_pace_mbps: Some(120),
            decoder: Some(DecoderPolicy::Hardware),
            display_name: cfg!(target_os = "linux").then(|| "DP-5".into()),
            display_origin: cfg!(target_os = "linux").then_some((256, 0)),
            channel_mask: Some("0x33".into()),
            host_speakers: true,
            mute_inactive: true,
            optimize: true,
            layout: Some(timing_feed::StatsLayout::default()),
            overlay: true,
            post_process: Some(PostProcess::Grayscale),
            controller: ControllerOptions {
                swap_face_buttons: true,
                force: false,
                background: true,
                mouse: true,
            },
            desktop: DesktopOptions {
                absolute: true,
                swap: true,
                reverse: true,
                grab: 2,
                trackpad: true,
            },
            resume: Some(false),
            library_host: Some("a".into()),
            invocation: Some(vec![0, 0xff]),
            ..Default::default()
        };
        let mut flags = vec![
            "--mode=1280x720x60",
            "--profile=pyrowave",
            "--packet-pace=120",
            "--decoder=hardware",
            "--channel-mask=0x33",
            "--host-speakers",
            "--mute-inactive",
            "--optimize",
            "--stats",
            "--overlay",
            "--grayscale",
            "--pad=1,0,1,1",
            "--desktop=1,1,1,2,1",
            "--launch",
            "--library-host=61",
            "--invocation=00ff",
        ];
        if cfg!(target_os = "linux") {
            flags.push("--display-name=DP-5");
            flags.push("--display-origin=256,0");
        }
        for options in [typed.into_options().unwrap(), Stream::cli(&flags).unwrap()] {
            assert_eq!(options.mode, Some(Mode::default()));
            assert_eq!(options.profile_name.as_deref(), Some("pyrowave"));
            assert_eq!(options.pace, Some(120));
            assert_eq!(options.decoder_policy, Some(DecoderPolicy::Hardware));
            assert_eq!(
                options.display_name.as_deref(),
                cfg!(target_os = "linux").then_some("DP-5")
            );
            assert_eq!(
                options.display_origin,
                cfg!(target_os = "linux").then_some((256, 0))
            );
            assert_eq!(options.channel_layout.as_deref(), Some("0x33"));
            assert!(options.host_speakers && options.mute_inactive && options.optimize);
            assert!(options.stats && options.overlay);
            assert!(matches!(options.filter, Some(plugins::Filter::Grayscale)));
            assert!(options.pad.background && options.pad.mouse && !options.pad.force);
            assert_eq!(
                options.pad.face_map,
                crate::input::FaceMap::parse(&[1, 0, 3, 2])
            );
            let desktop = options.desktop;
            assert!(desktop.absolute && desktop.swap && desktop.reverse && desktop.trackpad);
            assert_eq!(desktop.grab, 2);
            assert_eq!(options.resume_requested, Some(false));
            assert_eq!(options.library_host.as_deref(), Some("a"));
            assert_eq!(options.invocation, Some(vec![0, 0xff]));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rejects_invalid_display_names() {
        assert!(Stream::cli(&["--display-name="]).is_err());
        assert!(Stream::cli(&["--display-name=DP-5", "--display-name=DP-4"]).is_err());
        assert!(Stream::cli(&["--display-origin="]).is_err());
        assert!(Stream::cli(&["--display-origin=256"]).is_err());
        assert!(Stream::cli(&["--display-origin=256,0,1"]).is_err());
        assert!(Stream::cli(&["--display-origin=1000001,0"]).is_err());
        assert!(
            Stream {
                display_name: Some("x".repeat(257)),
                ..Default::default()
            }
            .into_options()
            .is_err()
        );
        assert!(
            Stream {
                display_origin: Some((1_000_001, 0)),
                ..Default::default()
            }
            .into_options()
            .is_err()
        );
    }

    #[test]
    fn both_entry_points_preserve_defaults_and_provider_specific_ranges() {
        let request = Stream {
            bitrate_kbps: Some(7_000_000_000),
            channels: Some(300),
            ..Default::default()
        };
        let cli = Stream::cli(&["--channels=300", "--bitrate=7000000000"]).unwrap();
        for options in [request.into_options().unwrap(), cli] {
            assert_eq!(options.channels, Some(300));
            assert_eq!(options.bitrate_kbps, Some(7_000_000_000));
            assert_eq!(options.pad.force, cfg!(windows));
            assert!(options.decoder_policy.is_none());
            assert!(!options.stereo && !options.stats && !options.launcher_handoff);
        }
    }

    #[test]
    fn only_one_linked_launch_action_can_be_requested() {
        #[cfg(feature = "multiseat")]
        {
            let stream = Stream::cli(&["--seat=console", "--library-host=61"]).unwrap();
            assert!(stream.launch_action.is_some());
            assert_eq!(stream.library_host.as_deref(), Some("a"));
            assert!(Stream::cli(&["--seat=console", "--seat=isolated"]).is_err());
        }
        #[cfg(not(feature = "multiseat"))]
        assert!(Stream::cli(&["--seat=console"]).is_err());
        assert!(Stream::cli(&["--unknown-action=console"]).is_err());
        assert!(Stream::cli(&[]).unwrap().launch_action.is_none());
    }

    #[test]
    fn fail_on_ambiguous_options_before_opening_a_session() {
        for flags in [
            ["--channels=2", "--channel-mask=3"],
            ["--audio", "--channels=2"],
            ["--audio", "--channel-mask=3"],
            ["--decoder=auto", "--decoder=hardware"],
            ["--launch", "--resume"],
            ["--ultra-low-latency", "--fixed-composition-control"],
        ] {
            assert!(Stream::cli(&flags).is_err(), "{flags:?}");
            assert!(Stream::cli(&[flags[1], flags[0]]).is_err(), "{flags:?}");
        }
        for flag in [
            "--trace-dir=relative",
            "--pad=2,0,0,1",
            "--desktop=0,0,0,3,0",
            "--decoder",
            "--audio=false",
            "--stats=no",
        ] {
            assert!(Stream::cli(&[flag]).is_err(), "{flag}");
        }
        let largest = "00".repeat(MAX_INVOCATION_BYTES);
        assert!(Stream::cli(&[&format!("--invocation={largest}")]).is_ok());
        assert!(Stream::cli(&[&format!("--invocation={largest}00")]).is_err());
    }

    #[cfg(sdl_presenter)]
    #[test]
    fn sdl_repair_tolerance_is_shared_by_typed_and_cli_sessions() {
        let stream = Stream {
            repair_tolerance_us: Some(750),
            ..Default::default()
        };
        for options in [
            stream.into_options().unwrap(),
            Stream::cli(&["--repair-tolerance-us=750"]).unwrap(),
        ] {
            assert_eq!(options.repair_tolerance_us, Some(750));
        }
        for value in [0, 251, 2250] {
            assert!(
                Stream {
                    repair_tolerance_us: Some(value),
                    ..Default::default()
                }
                .into_options()
                .is_err()
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_decoder_selection_and_presentation_are_order_independent() {
        let typed = Stream {
            decoder: Some(DecoderPolicy::Hardware),
            profile: Some("hevc".into()),
            vaapi: Some(VaapiDevice::Path("/dev/dri/renderD128".into())),
            wayland_feedback: true,
            repair_tolerance_us: Some(750),
            ..Default::default()
        };
        let cli = Stream::cli(&[
            "--decoder=hardware",
            "--vaapi=/dev/dri/renderD128",
            "--profile=hevc",
            "--wayland-feedback",
            "--repair-tolerance-us=750",
        ])
        .unwrap();
        for options in [typed.into_options().unwrap(), cli] {
            assert!(
                matches!(options.decoder, video::DecodePreference::Vaapi(VaapiDevice::Path(ref path), _)
                             if path == Path::new("/dev/dri/renderD128"))
            );
            assert_eq!(options.decoder_policy, Some(DecoderPolicy::Hardware));
            assert_eq!(
                options.decoder.profile(),
                video::Profile::parse("hevc").unwrap()
            );
            assert_eq!(options.profile_name.as_deref(), Some("hevc"));
            assert_eq!(options.repair_tolerance_us, Some(750));
            assert!(options.wayland_feedback);
        }
        for options in [
            Stream {
                vaapi: Some(VaapiDevice::Auto),
                ..Default::default()
            }
            .into_options()
            .unwrap(),
            Stream::cli(&["--vaapi"]).unwrap(),
        ] {
            assert!(matches!(
                options.decoder,
                video::DecodePreference::Vaapi(VaapiDevice::Auto, video::Profile::H264)
            ));
        }
        for profile in ["h264", "av1", "pyrowave", "provider-codec"] {
            let profile = format!("--profile={profile}");
            assert!(Stream::cli(&[&profile, "--decoder=hardware"]).is_ok());
            assert!(Stream::cli(&["--decoder=hardware", &profile]).is_ok());
        }
        assert!(Stream::cli(&["--vaapi", "--vaapi=/dev/dri/renderD128"]).is_err());
        for value in ["--profile=h264", "--profile=hevc", "--profile=av1"] {
            assert!(Stream::cli(&["--vaapi", value]).is_ok());
            assert!(Stream::cli(&[value, "--vaapi"]).is_ok());
        }
        for value in [
            "--profile=pyrowave",
            "--profile=unknown",
            "--decoder=software",
        ] {
            assert!(Stream::cli(&["--vaapi", value]).is_err());
            assert!(Stream::cli(&[value, "--vaapi"]).is_err());
        }
        assert!(Stream::cli(&["--ultra-low-latency", "--presentation=windowed,0,0"]).is_err());
        for flag in [
            "--repair-tolerance-us=251",
            "--repair-tolerance-us=2250",
            "--vaapi=relative",
            "--fixed-composition-control",
        ] {
            assert!(Stream::cli(&[flag]).is_err(), "{flag}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_rejects_linux_only_stream_flags() {
        for flag in [
            "--verify-rgb",
            "--wayland-feedback",
            "--repair-tolerance-us=250",
            "--vaapi",
        ] {
            assert!(Stream::cli(&[flag]).is_err(), "{flag}");
        }
        assert!(Stream::cli(&["--fixed-composition-control", "--decoder=software"]).is_ok());
    }
}
