//! Local file playback shares the linked and packaged decoders used by live sessions.
use crate::{DecoderPolicy, Mode, PostProcess, Result, VaapiDevice, plugins, video};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

/// Local playback settings for [crate::Client::play_fixture_with_options].
/// The default is a length-prefixed 1280x720 H.264 clip at 60 FPS.
///
/// ```
/// use streaming_client::{DecoderPolicy, FixtureOptions, Mode};
/// let options = FixtureOptions {
///     mode: Some(Mode::parse("1920x1080x30")?),
///     decoder: Some(DecoderPolicy::Software),
///     ..Default::default()
/// };
/// # streaming_client::Result::Ok(())
/// ```
#[derive(Default)]
pub struct FixtureOptions {
    pub mode: Option<Mode>,
    /// Codec name understood by the local viewer, e.g. `h264`, `hevc` or `av1`.
    pub profile: Option<String>,
    pub decoder: Option<DecoderPolicy>,
    /// Linux VA-API selection for H.264, HEVC or AV1.
    pub vaapi: Option<VaapiDevice>,
    pub wayland_feedback: bool,
    pub overlay: bool,
    pub managed_plugins: bool,
    pub post_process: Option<PostProcess>,
}

impl FixtureOptions {
    pub(crate) fn cli<'a>(flags: &[&'a str]) -> Result<(Self, plugins::Selection<'a>)> {
        let mut request = Self::default();
        let mut selection = plugins::Selection::default();
        for &flag in flags {
            if selection.accept(flag)? {
                continue;
            }
            match flag {
                _ if request.profile.is_none()
                    && let Some(name) = flag.strip_prefix("--profile=") =>
                {
                    request.profile = Some(name.to_owned())
                }
                _ if request.mode.is_none()
                    && let Some(value) = flag.strip_prefix("--mode=") =>
                {
                    request.mode = Some(Mode::parse(value)?)
                }
                _ if request.decoder.is_none()
                    && let Some(value) = flag.strip_prefix("--decoder=") =>
                {
                    request.decoder = Some(DecoderPolicy::parse(value)?)
                }
                "--overlay" if !request.overlay => request.overlay = true,
                "--wayland-feedback" if !request.wayland_feedback => {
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
        Ok((request, selection))
    }

    pub(crate) fn play(
        self,
        path: &Path,
        stop: &Arc<AtomicBool>,
        cli_selection: Option<plugins::Selection<'_>>,
    ) -> Result<()> {
        self.play_from(
            || {
                let file = std::fs::File::open(path)?;
                if !file.metadata()?.is_file() {
                    return Err("expected a regular fixture file".into());
                }
                Ok(std::io::BufReader::new(file))
            },
            stop,
            cli_selection,
        )
    }

    fn play_from<R: std::io::Read>(
        self,
        open: impl FnOnce() -> Result<R>,
        stop: &Arc<AtomicBool>,
        cli_selection: Option<plugins::Selection<'_>>,
    ) -> Result<()> {
        let mode = self.mode.unwrap_or_default();
        mode.validate()?;
        if stop.load(Ordering::Acquire) {
            return Err("playback cancelled".into());
        }
        if self.wayland_feedback && !cfg!(target_os = "linux") {
            return Err("Wayland feedback requires Linux".into());
        }
        let preference = match (self.vaapi, self.profile.as_deref()) {
            (Some(device), profile) => device.into_preference(self.decoder, profile)?,
            (None, Some(name)) => video::DecodePreference::explicit(name)?,
            (None, None) => video::DecodePreference::default(),
        };
        let selection = match cli_selection {
            Some(selection) => selection,
            None => plugins::Selection::for_request(
                self.managed_plugins,
                None,
                self.post_process.as_ref(),
            )?,
        };
        let (selected, _) = selection.resolve(plugins::manager(), false)?;
        video::fixture(
            open()?,
            stop,
            &preference,
            video::OutputConfig {
                mode,
                decoder: self.decoder.unwrap_or_default(),
                ..Default::default()
            },
            self.wayland_feedback,
            selected.filter,
            self.overlay,
        )
    }
}

impl crate::Client {
    /// Play a length-prefixed clip from an app asset without creating a file.
    /// Uses the same decoder, output providers and cancellation as file playback.
    pub fn play_fixture_bytes(
        &mut self,
        clip: &[u8],
        options: FixtureOptions,
        stop: &Arc<AtomicBool>,
    ) -> Result<()> {
        options.play_from(|| Ok(clip), stop, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixture_accepts_decoder_policy_and_rejects_live_only_flags() {
        let (opts, _) = FixtureOptions::cli(&[
            "--mode=1920x1080x30",
            "--profile=hevc",
            "--decoder=hardware",
            "--overlay",
        ])
        .unwrap();
        assert_eq!(opts.decoder, Some(DecoderPolicy::Hardware));
        assert_eq!(opts.profile.as_deref(), Some("hevc"));
        assert_eq!(opts.mode.unwrap().fps, 30);
        assert!(opts.overlay);
        for value in [
            "--decoder=unknown",
            "--channels=2",
            "--resume",
            "--stats",
            "--bitrate=4000",
        ] {
            assert!(FixtureOptions::cli(&[value]).is_err(), "{value}");
        }
        assert!(FixtureOptions::cli(&["--decoder=hardware", "--decoder=software"]).is_err());
    }

    #[test]
    fn incompatible_fixture_settings_are_rejected_before_opening_files() {
        let stop = Arc::new(AtomicBool::new(false));
        for flags in [
            ["--vaapi", "--decoder=software"],
            ["--decoder=software", "--vaapi"],
            ["--decoder=software", "--vaapi=/dev/dri/renderD128"],
        ] {
            let (opts, selection) = FixtureOptions::cli(&flags).unwrap();
            let err = opts
                .play(Path::new("missing"), &stop, Some(selection))
                .unwrap_err();
            assert!(err.to_string().contains("VA-API cannot be combined"));
        }
    }
}
