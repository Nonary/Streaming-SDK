//! Session-local video layers. No plugin owns transport or pairing state.
use super::*;
#[cfg(target_os = "macos")]
use super::bench;

pub(super) trait PostProcess {
    fn apply(&mut self, frame: &mut Frame) -> Result<()>;
    fn can_redraw(&self) -> bool { false }
    fn redraw(&mut self, _now: u64) -> Result<bool> { Ok(false) }
    fn schedule(&mut self, _: &FrameMeta, _: u32, _: &mut [u32]) -> Result<usize> {
        Ok(0)
    }
    fn extra(&mut self, _frame: &mut Frame, _now: u64, _index: u32) -> Result<bool> {
        Ok(false)
    }
    fn submitted(&mut self, _generated: bool, _accepted: bool) {}

    #[cfg(linux_pyrowave)]
    // False keeps the entire ordered chain on CPU planes. Applying an
    // earlier layer in the final shader would reverse the declared order.
    fn vulkan(&self, _: &mut vulkan::Filters, _: Profile) -> bool { false }
}

pub(super) struct Grayscale(u32);
crate::plugins::builtin!(
    Grayscale,
    "grayscale",
    "Grayscale",
    "post-process/1",
    Self::settings
);
impl Grayscale {
    fn settings() -> Vec<crate::plugins::manifest::Setting> {
        vec![crate::plugins::manifest::Setting {
            key: "strength".into(),
            label: "Desaturation (%)".into(),
            help: "Applies when Grayscale is on. At 100% all color is removed.".into(),
            kind: "integer".into(),
            default: 100.into(),
            min: Some(0),
            max: Some(100),
            choices: Vec::new(),
        }]
    }

    pub(super) fn from_preferences(
        prefs: &mut crate::plugins::packaged::Preferences,
    ) -> Result<Self> {
        let config = prefs.linked(Self::MODULE)?;
        Ok(Self(
            config["strength"]
                .as_u64()
                .ok_or("invalid grayscale strength")? as u32,
        ))
    }
}

impl PostProcess for Grayscale {
    #[cfg(linux_pyrowave)]
    fn vulkan(&self, filters: &mut vulkan::Filters, _: Profile) -> bool {
        filters.desaturate = self.0;
        true
    }

    fn apply(&mut self, frame: &mut Frame) -> Result<()> {
        if self.0 == 0 {
            return Ok(());
        }
        let mix = |sample, neutral| ((100 - self.0) * sample + self.0 * neutral + 50) / 100;
        if frame.2.ten() {
            for uv in frame.0[frame.3.pixels() * 2..].as_chunks_mut::<2>().0 {
                let sample = u16::from_le_bytes(*uv);
                uv.copy_from_slice(&(mix(u32::from(sample), 512) as u16).to_le_bytes());
            }
        } else {
            let chroma = &mut frame.0[frame.3.pixels()..];
            if self.0 == 100 {
                chroma.fill(128);
            } else {
                for uv in chroma {
                    *uv = mix(u32::from(*uv), 128) as u8;
                }
            }
        }
        Ok(())
    }
}

impl PostProcess for crate::plugins::LumaLut {
    #[cfg(linux_pyrowave)]
    fn vulkan(&self, filters: &mut vulkan::Filters, profile: Profile) -> bool {
        filters.luma = Some(self.video_table(profile.ten()));
        true
    }

    fn apply(&mut self, frame: &mut Frame) -> Result<()> {
        let ten = frame.2.ten();
        let bytes = frame.3.pixels() * if ten { 2 } else { 1 };
        self.map_luma(&mut frame.0[..bytes], ten);
        Ok(())
    }
}

// SDL feedback is optional. A future native presenter must own its own
// swapchain and report correlated display feedback separately from submit.
pub(super) trait Renderer {
    fn composition_active(&self) -> bool { false }
    fn overlap_input_with_decode(&self) -> bool { false }
    fn prepare_handoff(&mut self, _: &Frame, _: u64, _: bool) -> Result<()> { Ok(()) }
    fn queue_horizon_us(&self) -> u64 { 0 }
    fn vrr_active(&self) -> bool { false }
    fn ullm_rate_limit_hz(&self) -> Option<i32> { None }
    fn start_trace(&mut self, _: &crate::diagnostics::Trace) {}
    fn observation(&self) -> Option<crate::diagnostics::Sample> {
        None
    }
    fn resolve_trace(&self, _: u64, _: &mut crate::diagnostics::Sample) -> bool { true }
    fn timing_snapshot(&self) -> Option<tsuki_sdk::timing_feed::TimingSnapshot> { None }
    #[cfg(sdl_presenter)]
    fn configure_stats(&mut self, _: tsuki_sdk::timing_feed::StatsLayout, _: bool) -> Result<()> { Ok(()) }
    fn native_stats(&mut self, _: bool) -> bool { false }
    // Takes decoded surfaces instead of the downloaded planes in Frame.
    #[cfg(metal_direct)]
    fn direct(&self) -> Option<&metal::Direct> { None }
    fn check_next_upload(&mut self) {}
    fn decoder_output(&mut self, _: &FrameMeta) -> u64 { 0 }
    #[cfg(windows)]
    fn receive_pyro_planes(&mut self, _: NonNull<c_void>, _: u64, _: &mut FrameMeta, _: &AccessUnit) -> i32 { 0 }
    fn handoff_ready(&mut self) -> Result<bool> { Ok(true) }
    fn wait_for_handoff(&self) {}
    // Read-only generation for renderers that can use a partial picture.
    fn packet_header(&self) -> Option<u64> { None }
    fn idle_timeout(&self, limit: Duration) -> Duration { limit }
    fn on_idle(&mut self) -> Result<()> { Ok(()) }
    fn before_decode(&mut self, _: &AccessUnit) -> Result<bool> { Ok(false) }
    fn local_skip(&mut self, _: &Frame) -> Option<crate::diagnostics::Sample> { None }
    fn reset_timing(&mut self) {}
    // Draw plugins live with the renderer that owns their graphics device.
    fn can_redraw(&self) -> bool { false }
    fn redraw(&mut self, _now: u64) -> Result<bool> { Ok(false) }
    /// How they moved the picture during the last submit.
    fn viewport(&self) -> Option<crate::desktop::provider::Viewport> { None }
    /// What they show that takes input, topmost first.
    fn panels(&self) -> &[crate::desktop::Panel] { &[] }
    /// The user clicked this one.
    fn raise(&mut self, _panel: String) {}
    fn submit(&mut self, frame: &Frame, id: u64, oracle: Option<&mut Oracle>)
    -> Result<Submission>;
    fn toggle_overlay(&mut self);
    fn enable_feedback(&mut self);
    fn suspend_feedback(&mut self);
    fn poll_feedback(&mut self);
}
pub(super) struct SdlRenderer<'a> {
    pub(super) trace_sample: Option<crate::diagnostics::Sample>,
    #[cfg(sdl_presenter)]
    pub(super) scheduled: bool,
    #[cfg(sdl_presenter)]
    pub(super) adaptive: bool,
    #[cfg(sdl_presenter)]
    pub(super) auto_feedback: bool,
    #[cfg(sdl_presenter)]
    pub(super) hud: sdl_hud::Hud,
    #[cfg(sdl_presenter)]
    pub(super) repair: Option<&'a mut smoothing::Smoothing>,
    #[cfg(sdl_presenter)]
    pub(super) drawing: Option<drawing::GlDrawing>,
    pub(super) overlay: SubmitGraph,
    #[cfg(metal_direct)]
    pub(super) metal: Option<metal::Direct>,
    pub(super) canvas: &'a mut Canvas<Window>,
    pub(super) texture: Texture<'a>,
    pub(super) feedback: Option<WaylandFeedback>,
}
#[cfg(not(windows))]
crate::plugins::builtin!(SdlRenderer<'_>, "sdl-render", "SDL renderer", "video-render/1");

impl Renderer for SdlRenderer<'_> {
    fn start_trace(&mut self, _: &crate::diagnostics::Trace) {
        self.trace_sample = Some(Default::default());
    }
    fn observation(&self) -> Option<crate::diagnostics::Sample> {
        self.trace_sample
    }
    #[cfg(sdl_presenter)]
    fn viewport(&self) -> Option<crate::desktop::provider::Viewport> {
        self.drawing.as_ref()?.plugins.viewport
    }
    #[cfg(sdl_presenter)]
    fn panels(&self) -> &[crate::desktop::Panel] {
        self.drawing.as_ref().map_or(&[], |d| &d.plugins.panels)
    }
    #[cfg(sdl_presenter)]
    fn raise(&mut self, panel: String) {
        if let Some(d) = &mut self.drawing { d.plugins.raise = Some(panel); }
    }
    #[cfg(sdl_presenter)]
    fn can_redraw(&self) -> bool {
        self.drawing.as_ref().is_some_and(|d| d.plugins.can_redraw())
    }
    #[cfg(sdl_presenter)]
    fn redraw(&mut self, now: u64) -> Result<bool> {
        Ok(self.drawing.as_mut().is_some_and(|d| d.plugins.redraw(now)))
    }
    #[cfg(metal_direct)]
    fn direct(&self) -> Option<&metal::Direct> { self.metal.as_ref() }
    #[cfg(sdl_presenter)]
    fn composition_active(&self) -> bool { self.scheduled }
    #[cfg(sdl_presenter)]
    fn vrr_active(&self) -> bool { self.adaptive }
    #[cfg(sdl_presenter)]
    fn configure_stats(&mut self, layout: tsuki_sdk::timing_feed::StatsLayout, feed: bool) -> Result<()> {
        self.hud.configure(layout, feed)?;
        if feed {
            sdl_hud::Hud::open_tracker(self.canvas.window(), &mut self.feedback, &mut self.auto_feedback);
        }
        Ok(())
    }
    #[cfg(sdl_presenter)]
    fn timing_snapshot(&self) -> Option<tsuki_sdk::timing_feed::TimingSnapshot> {
        let presenter = match self.canvas.info().name {
            "opengl" => "sdl-opengl",
            "opengles2" => "sdl-opengles2",
            "metal" => "sdl-metal",
            "software" => "sdl-software",
            _ => "sdl",
        };
        self.hud.snapshot(self.canvas.window(), presenter, self.feedback.as_ref())
    }
    #[cfg(sdl_presenter)]
    fn native_stats(&mut self, enabled: bool) -> bool {
        self.hud.visibility(enabled, self.canvas.window(), &mut self.feedback, &mut self.auto_feedback);
        true
    }
    #[cfg(sdl_presenter)]
    fn decoder_output(&mut self, meta: &FrameMeta) -> u64 {
        let now = unsafe { ml_frame_clock() };
        unsafe { sdl_hud::ml_stats_decode(now, meta.reassembled_us, meta.decode_submit_us) };
        now
    }
    #[cfg(sdl_presenter)]
    fn reset_timing(&mut self) {
        #[cfg(metal_direct)]
        if let Some(direct) = &self.metal { direct.reset(); }
        self.hud.reset();
        if let Some(d) = &mut self.drawing { d.reset(); }
        if let Some(repair) = &mut self.repair {
            repair.reset();
        }
    }
    fn submit(
        &mut self,
        frame: &Frame,
        id: u64,
        mut oracle: Option<&mut Oracle>,
    ) -> Result<Submission> {
        #[cfg(sdl_presenter)]
        let mut start = unsafe { ml_frame_clock() };
        if let Some(sample) = &mut self.trace_sample {
            *sample = frame.trace_sample(id);
        }
        #[cfg(target_os = "macos")]
        let mut bench = bench::Probe::start();
        // The planes in frame.0 are stale while a surface is pending. They
        // must never be uploaded, not even if it belongs to another frame.
        #[cfg(metal_direct)]
        let direct = self.metal.as_ref().filter(|direct| direct.pending());
        #[cfg(metal_direct)]
        let downloaded = direct.is_none();
        #[cfg(not(metal_direct))]
        let downloaded = true;
        if downloaded {
            #[cfg(target_os = "macos")]
            let upload = bench.upload();
            #[cfg(not(target_os = "macos"))]
            let upload = true;
            if upload {
                self.texture
                    .update(None, &frame.0, frame.3.width as usize)?;
            }
            #[cfg(target_os = "macos")]
            bench.lap(bench::UPDATE);
        }
        #[cfg(target_os = "macos")]
        bench.hold();
        self.canvas.clear();
        #[cfg(target_os = "macos")]
        let destination = bench.destination(self.canvas)?;
        #[cfg(not(target_os = "macos"))]
        let destination = None;
        if downloaded {
            self.canvas.copy(&self.texture, None, destination)?;
        }
        #[cfg(metal_direct)]
        let mut drawn = true;
        #[cfg(metal_direct)]
        if let Some(direct) = direct {
            match direct.draw(self.canvas, &frame.1, destination) {
                Ok(metal::Drawn::Picture) => {}
                // Presenting lets SDL finish its pass and find a new drawable.
                Ok(metal::Drawn::NoPass) => drawn = false,
                Err(error) => {
                    // Leave the previous picture on screen.
                    direct.fail(&error.to_string())?;
                    return Ok(Submission::Skipped);
                }
            }
        }
        #[cfg(target_os = "macos")]
        bench.lap(bench::DRAW);
        // A generated picture has no source time, so FSR must not see it.
        #[cfg(sdl_presenter)]
        let mut repair = self.repair.as_deref_mut().filter(|_| !frame.1.generated());
        #[cfg(sdl_presenter)]
        let reconstructed = repair.as_mut().is_some_and(|repair|
            repair.prepare(frame, id, self.canvas.window(), self.adaptive, false));
        #[cfg(sdl_presenter)]
        if let Some(d) = &mut self.drawing
            && !d.draw(&frame.1, id, repair.as_ref().map_or(0, |r| r.target))
        {
            self.drawing = None;
            crate::incident::warn("video.draw.frame", "Draw plugins disabled",
                "OpenGL drawing failed", "Continuing with the plain picture");
        }
        let verified = match oracle.as_deref_mut() {
            Some(o) => o.draw(self.canvas)?,
            None => false,
        };
        // Draw only after both motion references have been captured.
        #[cfg(sdl_presenter)]
        let top = self.hud.draw(self.canvas, self.feedback.as_ref());
        #[cfg(not(sdl_presenter))]
        let top = 0;
        if let Err(e) = self.overlay.draw(self.canvas, top) {
            eprintln!("[overlay] submit graph disabled: {e}; video continues");
            self.overlay.enabled = false;
        }
        #[cfg(sdl_presenter)]
        let present = {
            let gate = self.feedback.as_ref().filter(|_| !self.auto_feedback);
            if gate.is_some() {
                unsafe { sdl2::sys::SDL_RenderFlush(self.canvas.raw()); }
            }
            if let Some(sample) = &mut self.trace_sample {
                sample.prepared_us = unsafe { ml_frame_clock() };
            }
            wayland_pacing::wait_for_slot(
                gate, self.scheduled, &mut self.hud, repair.as_deref_mut(),
                frame, reconstructed, 0, &mut start,
            )
        };
        if let Some(f) = &self.feedback {
            unsafe { ml_feedback_request(f.0.as_ptr(), id) }
        }
        #[cfg(sdl_presenter)]
        let submit = unsafe { ml_frame_clock() };
        #[cfg(target_os = "macos")]
        bench.resume();
        self.canvas.present();
        #[cfg(target_os = "macos")]
        bench.presented();
        #[cfg(metal_direct)]
        if !drawn {
            unsafe { sdl_hud::ml_stats_render(ml_frame_clock(), frame.4, start, submit, 0, -1) };
            return Ok(Submission::Skipped);
        }
        #[cfg(sdl_presenter)]
        {
            if let Some(sample) = &mut self.trace_sample {
                sample.target_us = present;
                sample.submitted_us = submit;
                sample.adaptive_eligible = self.adaptive.into();
                sample.interpolated = reconstructed.into();
            }
            if let Some(repair) = &mut repair {
                repair.submitted(submit, present);
            }
            if let Some(f) = &self.feedback && !self.auto_feedback {
                unsafe { wayland_pacing::ml_feedback_commit(f.0.as_ptr(), id, submit, 0) };
            }
            let repair = repair.map_or(-1, |_| i32::from(reconstructed));
            unsafe { sdl_hud::ml_stats_render(ml_frame_clock(), frame.4, start, submit, 1, repair) };
            // A reconstructed phase has no single host capture timestamp.
            self.hud.record(id, submit, present, start, submit);
            self.hud.sample(id, submit, (!reconstructed).then_some(&frame.1), false);
        }
        if verified {
            oracle.unwrap().presented()
        }
        Ok(Submission::Accepted)
    }
    fn toggle_overlay(&mut self) {
        self.overlay = SubmitGraph {
            enabled: !self.overlay.enabled,
            ..Default::default()
        };
    }
    fn enable_feedback(&mut self) {
        WaylandFeedback::enable_logging(self.canvas.window(), &mut self.feedback);
    }
    fn suspend_feedback(&mut self) {
        #[cfg(sdl_presenter)]
        self.hud.reset();
        if let Some(f) = &self.feedback {
            unsafe { ml_feedback_suspend(f.0.as_ptr()) }
        }
    }
    fn poll_feedback(&mut self) {
        if let Some(f) = &self.feedback {
            #[cfg(sdl_presenter)]
            self.hud.poll(f, false);
            #[cfg(not(sdl_presenter))]
            unsafe { ml_feedback_poll(f.0.as_ptr()) }
        }
    }
}
// Diagnostic layer, not a pacing input. Graph heights are milliseconds
// between CPU submit calls (capped at 64), never measured scanout times.
#[derive(Default)]
pub(super) struct SubmitGraph {
    pub(super) enabled: bool,
    last: Option<Instant>,
    intervals: VecDeque<u8>,
}
impl SubmitGraph {
    pub(super) fn record(&mut self) -> Option<&[u8]> {
        if !self.enabled { return None; }
        let now = Instant::now();
        if let Some(last) = self.last.replace(now) {
            if self.intervals.len() == 100 {
                self.intervals.pop_front();
            }
            self.intervals
                .push_back((now - last).as_millis().min(64) as u8);
        }
        Some(self.intervals.make_contiguous())
    }
    fn draw(&mut self, c: &mut Canvas<Window>, top: i32) -> Result<()> {
        let Some(intervals) = self.record() else { return Ok(()) };
        let original = c.draw_color();
        let result = (|| -> Result<()> {
            use sdl2::rect::Rect;
            c.set_draw_color(Color::RGB(15, 17, 24));
            c.fill_rect(Rect::new(8, top + 8, 204, 70))?;
            c.set_draw_color(Color::RGB(89, 177, 250));
            for (i, &v) in intervals.iter().enumerate() {
                if v > 0 {
                    c.fill_rect(Rect::new(
                        10 + 2 * i as i32,
                        top + 75 - i32::from(v),
                        2,
                        u32::from(v),
                    ))?;
                }
            }
            Ok(())
        })();
        c.set_draw_color(original);
        result
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grayscale_preserves_luma_and_neutralizes_both_planes() {
        let mut f = Frame(
            vec![19; FRAME_BYTES],
            Default::default(),
            Profile::H264,
            Mode::default(),
            0,
            None,
        );
        Grayscale(100).apply(&mut f).unwrap();
        assert!(f.0[..LUMA_BYTES].iter().all(|&v| v == 19));
        assert!(f.0[LUMA_BYTES..].iter().all(|&v| v == 128));
    }

    #[test]
    fn grayscale_blends_chroma_on_odd_sized_ten_bit_and_full_color_frames() {
        let mode = Mode {
            width: 3,
            height: 3,
            fps: 60,
        };
        for format in ["hevc10", "hevc10-444", "h264", "h264-444"] {
            let profile = Profile::parse(format).unwrap();
            let depth = if profile.ten() { 2 } else { 1 };
            let mut f = Frame(
                vec![0; profile.size(mode)],
                Default::default(),
                profile,
                mode,
                0,
                None,
            );
            let (y, uv) = f.0.split_at_mut(mode.pixels() * depth);
            y.fill(2);
            for sample in uv.chunks_mut(depth) {
                sample[0] = 42;
            }
            let original = f.0.clone();
            Grayscale(0).apply(&mut f).unwrap();
            assert_eq!(f.0, original);
            Grayscale(50).apply(&mut f).unwrap();
            let (y, uv) = f.0.split_at(mode.pixels() * depth);
            assert!(y.iter().all(|&v| v == 2));
            if profile.ten() {
                assert!(
                    uv.as_chunks::<2>()
                        .0
                        .iter()
                        .all(|v| u16::from_le_bytes(*v) == 277)
                );
            } else {
                assert!(uv.iter().all(|&v| v == 85));
            }
        }
    }
}
