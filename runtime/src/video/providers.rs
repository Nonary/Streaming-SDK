//! Select code and preferences once, then open device-dependent modules on
//! the viewer thread with the negotiated format. No file access per frame.
use super::*;
use crate::plugins::packaged::Slot;
use crate::plugins::{
    Filter,
    native::{Factories, Plugins, VideoFilter, VideoRenderer},
    packaged::Preferences,
};

#[cfg(streaming_media)]
use crate::plugins::native::{VideoDraw, VideoSource};

#[derive(Default)]
pub(crate) struct Providers {
    pub(super) decoder: Option<Factory<VideoDecoder>>,
    pub(super) renderer: Option<Factory<VideoRenderer>>,
    pub(super) filters: Factories<VideoFilter>,
    #[cfg(streaming_media)]
    pub(super) draws: Factories<VideoDraw>,
    #[cfg(streaming_media)]
    pub(super) sources: Factories<VideoSource>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(super) isolated: Vec<crate::plugins::sandbox::local::SelectedFilter>,
    pub(super) post: Vec<Box<dyn PostProcess>>,
    #[cfg(streaming_media)]
    pub(super) pacing: Option<crate::plugins::packaged::Arranged>,
    #[cfg(streaming_media)]
    pub(super) repair: Option<Factory<crate::plugins::native::VideoRepair>>,
}

impl Providers {
    pub fn select(prefs: &mut Preferences, selected: Option<Filter>) -> Result<Self> {
        let mut post: Vec<Box<dyn PostProcess>> = Vec::new();
        let packaged = prefs.arrange(Slot::VideoFilter)?;
        let stages = streaming_client_plugins::FilterStages::try_from((selected, &packaged))?;
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        crate::plugins::sandbox::check_local(&stages.local)?;
        if stages.grayscale {
            post.push(Box::new(Grayscale::from_preferences(prefs)?));
        }
        if let Some(lut) = stages.table {
            for id in stages.signed {
                println!("[post-process] verified {id}");
            }
            post.push(lut);
        }
        let renderer = Factory::<VideoRenderer>::select(prefs)?;
        #[cfg(streaming_media)]
        let pacing = if renderer.is_none() && cfg!(windows) {
            prefs
                .arrange(Slot::Pacing)
                .and_then(|p| {
                    if p.plugins.is_empty() {
                        Err("missing packaged video-pacing/1 provider".into())
                    } else {
                        Ok(p)
                    }
                })
                .map_err(|e| {
                    crate::incident::warn(
                        "pacing.load",
                        "Pacing plugin unavailable",
                        e,
                        "Using standard DXGI without adaptive or fixed frame pacing",
                    )
                })
                .ok()
        } else if renderer.is_none() {
            Some(prefs.arrange(Slot::Pacing)?).filter(|p| !p.plugins.is_empty())
        } else {
            None
        };
        #[cfg(streaming_media)]
        let repair = Factory::<crate::plugins::native::VideoRepair>::select(prefs)?;
        #[cfg(streaming_media)]
        if renderer.is_some() && repair.is_some() {
            return Err(if cfg!(windows) {
                "FSR Frame Smoothing requires the linked Windows DXGI renderer"
            } else if cfg!(target_os = "linux") {
                "FSR Frame Smoothing requires the built-in Vulkan or SDL OpenGL renderer"
            } else {
                "Frame smoothing requires the built-in SDL OpenGL or OpenGL ES renderer"
            }
            .into());
        }
        // A package renderer owns its surfaces. SDL's dummy backend has no
        // graphics context at all. Inspect only metadata in these cases,
        // because loading a library already runs its constructors. The
        // offscreen driver, unlike dummy, can provide an OpenGL context.
        let can_draw = renderer.is_none()
            && cfg!(streaming_media)
            && !(cfg!(sdl_presenter) && std::env::var("SDL_VIDEODRIVER").as_deref() == Ok("dummy"));
        if !can_draw && !prefs.arrange(Slot::VideoDraw)?.plugins.is_empty() {
            crate::incident::warn(
                "video.draw.load",
                "Draw plugins unavailable",
                "video-draw/1 requires a built-in DXGI, OpenGL or Vulkan presenter",
                "Continuing with the plain picture",
            );
        }
        // Nobody else looks at a source.
        #[cfg(streaming_media)]
        let draws = if can_draw {
            Factories::<VideoDraw>::select(prefs)?
        } else {
            Default::default()
        };
        #[cfg(streaming_media)]
        let sources = if !draws.is_empty() {
            Factories::<VideoSource>::select(prefs)?
        } else {
            Default::default()
        };
        Ok(Self {
            decoder: Factory::<VideoDecoder>::select(prefs)?,
            renderer,
            filters: Factories::<VideoFilter>::load(Slot::VideoFilter, packaged)?,
            #[cfg(streaming_media)]
            draws,
            #[cfg(streaming_media)]
            sources,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            isolated: stages.local,
            post,
            #[cfg(streaming_media)]
            pacing,
            #[cfg(streaming_media)]
            repair,
        })
    }

    pub fn check_display(&self, feedback: bool, oracle: bool) -> Result<()> {
        if self.renderer.is_some() && (feedback || oracle) {
            return Err(
                "Wayland feedback and RGB verification require the linked SDL renderer".into(),
            );
        }
        Ok(())
    }
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
impl PostProcess for Option<crate::plugins::sandbox::worker::Filter> {
    fn apply(&mut self, frame: &mut Frame) -> Result<()> {
        if let Some(worker) = self
            && let Err(error) = worker.apply(&mut frame.0, frame.1)
        {
            // Failed transfers never swap the frame. Stop the worker once
            // and continue with the original picture for this session.
            let reason = format!("{}: {error}", worker.owner);
            *self = None;
            crate::incident::warn(
                "video.filter.worker",
                "Local filter stopped responding",
                reason,
                "Continuing playback without the local filter",
            );
        }
        Ok(())
    }
}

const FILTER: &str = "video-filter";
impl PostProcess for Plugins<VideoFilter> {
    #[cfg(target_os = "macos")]
    fn metal_channel(&self) -> Option<NonNull<c_void>> {
        let mut stages = self.running();
        let i = stages.next()?;
        if stages.next().is_some() || self.can_redraw() {
            return None;
        }
        self[i].metal_channel()
    }

    fn apply(&mut self, frame: &mut Frame) -> Result<()> {
        let run = |filter: &mut Instance<VideoFilter>, frame: &mut Frame| -> Result<()> {
            filter.filter(&mut frame.0, &frame.1)?;
            Ok(())
        };
        for front in self.filter_stages() {
            if let Err(e) = run(&mut self[front], frame) {
                let id = self[front].id().to_string();
                if !self.turn_off(front) {
                    return Err(e);
                }
                crate::incident::warn(
                    "video.filter",
                    "Video filter turned off",
                    format!("{id}: {e}"),
                    "Remaining filters continue on the next frame",
                );
                return Ok(());
            }
        }
        if let Some(i) = self.answer(FILTER, Instance::<VideoFilter>::moves_picture) {
            frame.5 = stack(frame.5, self[i].viewport()?);
        }
        Ok(())
    }
    fn can_redraw(&self) -> bool {
        self.answer(FILTER, Instance::<VideoFilter>::can_redraw)
            .is_some()
    }
    fn redraw(&mut self, now: u64) -> Result<bool> {
        self.answer(FILTER, Instance::<VideoFilter>::can_redraw)
            .map_or(Ok(false), |i| self[i].redraw(now))
    }
    // Extra pictures come from the front alone. One made behind its back would
    // miss its effect.
    fn schedule(&mut self, meta: &FrameMeta, interval: u32, offsets: &mut [u32]) -> Result<usize> {
        self.answer(FILTER, |_| true)
            .map_or(Ok(0), |i| self[i].schedule(meta, interval, offsets))
    }
    fn extra(&mut self, frame: &mut Frame, now: u64, index: u32) -> Result<bool> {
        self.answer(FILTER, |_| true).map_or(Ok(false), |i| {
            self[i].generate(&mut frame.0, &frame.1, now, index)
        })
    }
    fn submitted(&mut self, generated: bool, accepted: bool) {
        if let Some(i) = self.answer(FILTER, |_| true) {
            self[i].submitted(generated, accepted);
        }
    }
}

pub(super) struct PackageRenderer {
    session: crate::plugins::native::RenderSession,
    trace_sample: Option<crate::diagnostics::Sample>,
    overlay: bool,
}

impl Renderer for PackageRenderer {
    fn start_trace(&mut self, _: &crate::diagnostics::Trace) {
        self.trace_sample = Some(Default::default());
    }
    fn observation(&self) -> Option<crate::diagnostics::Sample> {
        self.trace_sample
    }
    fn decoder_output(&mut self, _: &FrameMeta, _: Option<u64>) -> u64 {
        if self.trace_sample.is_some() || self.session.wants_decoder_output() {
            unsafe { ml_frame_clock() }
        } else {
            0
        }
    }

    fn submit(&mut self, frame: &Frame, id: u64, _: Option<&mut Oracle>) -> Result<Submission> {
        // video-render/1 only exposes handoff. Never infer display timing
        // or renderer preparation time from a successful callback.
        if let Some(sample) = &mut self.trace_sample {
            *sample = frame.trace_sample(id);
            sample.submitted_us = unsafe { ml_frame_clock() };
        }
        self.session
            .submit(&frame.0, &frame.1, frame.4, id, self.overlay)
    }
    fn toggle_overlay(&mut self) {
        self.overlay = !self.overlay;
    }
    fn reset_timing(&mut self) {
        self.session.reset();
    }
    fn enable_feedback(&mut self) {}
    fn suspend_feedback(&mut self) {}
    fn poll_feedback(&mut self) {}
}

pub(super) fn with_renderer<T>(
    factory: Factory<VideoRenderer>,
    decoder: Option<Factory<VideoDecoder>>,
    fixture: bool,
    preference: &DecodePreference,
    config: &OutputConfig,
    run: impl FnOnce(&mut Playback<'_>) -> Result<T>,
) -> Result<T> {
    let mode = config.mode;
    let presentation = config.presentation.unwrap_or(Presentation {
        window: mode::WindowMode::Windowed,
        ..Default::default()
    });
    #[cfg(windows)]
    dxgi::prepare_window();
    let sdl = sdl2::init()?;
    let video = sdl.video()?;
    require_display(fixture, video.current_video_driver())?;
    let mut builder = video.window(crate::application().name, mode.width, mode.height);
    builder.allow_highdpi();
    position_window_on_display(
        &video,
        &mut builder,
        config.display_name.as_deref(),
        config.display_origin,
    );
    if config.hide_until_connected {
        builder.hidden();
    }
    if factory.opengl() {
        prepare_opengl(&video, &mut builder);
    }
    if factory.vulkan() {
        builder.vulkan();
    }
    let window_mode = if video.current_video_driver() == "android" {
        mode::WindowMode::Borderless
    } else {
        presentation.effective_window(false)
    };
    match window_mode {
        mode::WindowMode::Windowed => builder.resizable(),
        mode::WindowMode::Borderless => builder.fullscreen_desktop(),
        mode::WindowMode::Fullscreen => builder.fullscreen(),
    };
    // The host retains the window and event pump through renderer close.
    let window = builder.build()?;
    let mut events = sdl.event_pump()?;
    let mut decoder = Decoder::selected(decoder, preference, mode, config.decoder)?;
    let renderer = PackageRenderer {
        trace_sample: None,
        session: factory.renderer(mode, preference.profile(), &window, presentation)?,
        overlay: false,
    };
    let mut playback = Playback::new(
        window.clone(),
        Box::new(renderer),
        &mut events,
        &mut decoder,
    );
    run(&mut playback)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::plugins::packaged::Slot;

    fn build(
        root: &std::path::Path,
        name: &str,
        version: &str,
        supports: Option<&str>,
        dependencies: bool,
    ) {
        let mut binding = serde_json::json!({"id":format!("core.video-filter.{name}"), "name":name,
            "version":version, "contract":"video-filter/1"});
        let mut build = std::process::Command::new("cc");
        build
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "-std=c11",
                "-fPIC",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-shared",
                "native/tests/filter_pair.c",
            ])
            .arg(format!("-DLOG=\"{}/log\"", root.display()));
        if dependencies {
            binding["source"] = serde_json::json!(format!("https://github.com/example/{name}"));
            binding["claims"] = serde_json::json!({"video-filter":"stackable"});
        }
        if let Some(range) = supports {
            if dependencies {
                binding["optionalDependencies"] =
                    serde_json::json!({"https://github.com/example/back":range});
            } else {
                binding["supports"] = serde_json::json!({"core.video-filter.back":range});
            }
            build.arg("-DFRONT");
        }
        std::fs::write(
            root.join(format!("video-filter.{name}.json")),
            binding.to_string(),
        )
        .unwrap();
        assert!(
            build
                .arg("-o")
                .arg(root.join(format!("core.video-filter.{name}.so")))
                .status()
                .unwrap()
                .success()
        );
    }

    #[test]
    fn only_the_newer_filter_has_to_know_about_the_other() -> Result<()> {
        exercise_filters(false)
    }

    #[test]
    fn stacked_filters_honor_optional_peer_versions_and_fallback() -> Result<()> {
        exercise_filters(true)
    }

    fn exercise_filters(dependencies: bool) -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let mode = Mode {
            width: 16,
            height: 16,
            fps: 60,
        };
        let open = |picks: &[(&str, &str)]| {
            Factories::<VideoFilter>::load(
                Slot::VideoFilter,
                Slot::VideoFilter.arranged(root, picks)?,
            )?
            .filter(mode, Profile::H264)
        };
        let run = |filters: &mut Plugins<VideoFilter>, value: u8| -> Result<u8> {
            let mut frame = Frame::new(
                vec![0; Profile::H264.size(mode)],
                FrameMeta::default(),
                Profile::H264,
                mode,
                0,
                None,
            );
            frame.0[0] = value;
            filters.apply(&mut frame)?;
            Ok(frame.0[0])
        };
        let log =
            || std::mem::take(&mut std::fs::read_to_string(root.join("log")).unwrap_or_default());

        // Each works alone.
        build(root, "back", "1.4.0", None, dependencies);
        assert_eq!(run(&mut open(&[])?, 5)?, 6);
        build(root, "front", "1.0.0", Some("^1.2"), dependencies);
        std::fs::rename(root.join("video-filter.back.json"), root.join("away"))?;
        assert_eq!(run(&mut open(&[])?, 5)?, 50);
        std::fs::rename(root.join("away"), root.join("video-filter.back.json"))?;

        // Together there is nothing to ask. The one behind opens first and
        // closes last, since the front may call it all that time.
        std::fs::remove_file(root.join("log"))?;
        let mut both = open(&[])?;
        assert_eq!(run(&mut both, 5)?, 60);
        // When the front fails, the other one takes over from the next picture.
        assert_eq!(run(&mut both, 200)?, 200);
        assert_eq!(run(&mut both, 200)?, 201);
        assert_eq!(run(&mut both, 5)?, 6);
        drop(both);
        assert_eq!(log(), "back open\nfront open\nfront close\nback close\n");

        // An update of the other one that the front was not made for. The user
        // has to pick, and until then neither changes the picture.
        build(root, "back", "2.0.0", None, dependencies);
        assert_eq!(run(&mut open(&[])?, 5)?, 5);
        assert_eq!(
            run(&mut open(&[(FILTER, "core.video-filter.back")])?, 5)?,
            6
        );
        assert_eq!(
            run(&mut open(&[(FILTER, "core.video-filter.front")])?, 5)?,
            50
        );

        // The plugin itself can still say no, such as for a version it knows
        // to be broken. That counts as failing to open.
        build(root, "back", "1.5.0", None, dependencies);
        assert_eq!(run(&mut open(&[])?, 5)?, 6);
        Ok(())
    }
}
