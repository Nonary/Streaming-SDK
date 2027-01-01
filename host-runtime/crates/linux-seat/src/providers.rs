use crate::{native::Display, warn};
use std::collections::BTreeSet;
use streaming_host_sdk::{
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    stream::{CaptureProvider, InputEvent, InputProvider, ProviderResult, dmabuf::DmaBufFrame},
};
use streaming_host_virtual_screen::VirtualScreenCapture;

pub struct Screen {
    source: VirtualScreenCapture,
    first: bool,
    sampled: std::time::Instant,
    pictures: u32,
    size: (u32, u32),
    logger: Logger,
    editor: Option<Composition>,
}

// DRM reports only new presentations. The viewer still has its own UI to
// render while a game is paused. Retain only private, unedited pixels, never
// the scanout lease or a previously composited overlay.
struct Composition {
    display: Display,
    edit: streaming_host_sdk::stream::LocalEditor,
    original: Option<Vec<u8>>,
    sequence: u64,
    last: std::time::Instant,
}

impl Composition {
    fn render(
        &mut self,
        frame: Option<&DmaBufFrame>,
        (w, h): (u32, u32),
    ) -> std::io::Result<Option<DmaBufFrame>> {
        let now = std::time::Instant::now();
        if let Some(frame) = frame {
            self.original = self.display.calibrated_pixels(frame);
            if self.original.is_none() {
                return Err(std::io::Error::other("Could not copy private picture"));
            }
        } else if self.last.elapsed() < std::time::Duration::from_millis(250) {
            return Ok(None);
        }
        let Some(mut pixels) = self.original.clone() else {
            return Ok(None);
        };
        self.last = now;
        self.sequence = self.sequence.wrapping_add(1);
        let stamp = frame.map_or_else(
            || {
                let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
                t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64
            },
            |frame| frame.timestamp_ns,
        );
        (self.edit)(self.sequence, stamp, w, h, &mut pixels)?;
        self.display
            .upload(self.sequence, stamp, &pixels)
            .map(Some)
            .ok_or_else(|| std::io::Error::other("Could not upload private picture"))
    }
}

impl Screen {
    pub fn open(logger: Logger, w: u32, h: u32, _fps: u32) -> ProviderResult<Self> {
        let source = VirtualScreenCapture::open_seat(logger.clone()).inspect_err(|_| {
            warn("The assigned private Virtual Screen did not open through its capture broker")
        })?;
        Ok(Self {
            source,
            first: true,
            sampled: std::time::Instant::now(),
            pictures: 0,
            size: (w, h),
            logger,
            editor: None,
        })
    }
}

impl CaptureProvider for Screen {
    type Frame = DmaBufFrame;
    fn set_local_editor(&mut self, editor: streaming_host_sdk::stream::LocalEditor) -> bool {
        let (w, h) = self.size;
        let Some(display) = std::env::var("SEAT_RENDER_NODE")
            .ok()
            .and_then(|node| Display::open(w, h, Some(&node)))
        else {
            warn("The local editor could not open a private copy of the virtual frame");
            return false;
        };
        self.editor = Some(Composition {
            display,
            edit: editor,
            original: None,
            sequence: 0,
            last: std::time::Instant::now(),
        });
        true
    }

    fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<Self::Frame>> {
        let frame = self.source.capture(decision)?;
        if let Some(frame) = frame.as_ref() {
            if (frame.width, frame.height) != self.size {
                *decision = Decision::explained(
                &self.logger,
                Warning::new(
                    "Private display mode changed",
                    "The virtual connector no longer matches this desktop",
                    "The mismatched frame is withheld and capture can reopen only on this seat.",
                )
                .for_operation("multiseat.capture", FailureAction::FailOperation),
            );
                return Err("Unexpected private display dimensions".into());
            }
            if self.first {
                self.first = false;
                self.sampled = std::time::Instant::now();
                let pq = matches!(
                    frame.color,
                    streaming_host_sdk::stream::dmabuf::FrameColor::Bt2020Pq(_)
                );
                if pq {
                    self.editor = None;
                }
                let _ = self.logger.info(format!(
                    "VDisplay DMA-BUF {}x{} fourcc={:?} BT2020_PQ={pq} LUT={} fence={}",
                    frame.width,
                    frame.height,
                    frame.fourcc.to_le_bytes(),
                    frame.gamma_lut.is_some(),
                    frame.planes[0].acquire_fence.is_some()
                ));
            }
            self.pictures += 1;
            let elapsed = self.sampled.elapsed().as_secs_f64();
            if elapsed >= 10.0 {
                let _ = self.logger.info(format!(
                    "VDisplay capture {:.2} fps over {elapsed:.2}s",
                    f64::from(self.pictures) / elapsed
                ));
                self.pictures = 0;
                self.sampled = std::time::Instant::now();
            }
        }
        let Some(editor) = &mut self.editor else {
            return Ok(frame);
        };
        match editor.render(frame.as_ref(), self.size) {
            Ok(result) => Ok(result),
            Err(_) => {
                *decision = Decision::explained(
                    &self.logger,
                    Warning::new(
                        "Local frame processing interrupted",
                        "The private SDR frame could not be copied or edited",
                        "This picture is discarded. The leased scanout remains unchanged.",
                    )
                    .for_operation("multiseat.capture", FailureAction::Degrade),
                );
                Ok(None)
            }
        }
    }
    fn cleanup(&mut self) -> streaming_host_sdk::lifecycle::CleanupResult {
        self.source.cleanup()
    }
}

pub struct Input {
    pub(super) display: Display,
    logger: Logger,
    held: BTreeSet<(u8, u8)>,
    wheel: [i32; 2],
    unsupported: Option<Decision>,
    pads: Option<crate::pads::Pads>,
}

impl Input {
    pub fn open(logger: Logger) -> ProviderResult<Self> {
        let (w, h) = crate::size()?;
        let display = Display::open(w, h, None).ok_or_else(|| {
            warn("The private X server has no working XTEST extension");
            std::io::Error::other("No private input provider")
        })?;
        let pads = crate::pads::Pads::open();
        if pads.is_some() {
            let _ = logger.info("Private Linux gamepad output: launch mask and controller arrival select each slot, signed 16-bit sticks, Y inverted");
        }
        Ok(Self {
            display,
            logger,
            held: BTreeSet::new(),
            wheel: [0; 2],
            unsupported: None,
            pads,
        })
    }
    fn press(&mut self, kind: u8, code: u8, pressed: bool) -> bool {
        if !self.display.event(kind + u8::from(!pressed), code, 0, 0) {
            return false;
        }
        if pressed {
            self.held.insert((kind, code));
        } else {
            self.held.remove(&(kind, code));
        }
        true
    }
    fn scroll(&mut self, axis: usize, value: i32) -> bool {
        let distance = self.wheel[axis] + value.clamp(-3840, 3840);
        self.wheel[axis] = distance % 120;
        let code = if axis == 0 {
            if distance > 0 { 4 } else { 5 }
        } else if distance > 0 {
            7
        } else {
            6
        };
        (0..distance.abs() / 120).all(|_| self.press(4, code, true) && self.press(4, code, false))
    }
}
impl InputProvider for Input {
    fn apply(&mut self, event: InputEvent, decision: &mut Decision) -> ProviderResult<()> {
        let delivered = match event {
            InputEvent::PointerMove { dx, dy } => self.display.event(
                6,
                1,
                dx.clamp(-32767, 32767) as i16,
                dy.clamp(-32767, 32767) as i16,
            ),
            InputEvent::Key { usage, pressed } => streaming_host_input_devices::evdev(usage)
                .and_then(|code| u8::try_from(code).ok()?.checked_add(8))
                .is_some_and(|code| self.press(2, code, pressed)),
            InputEvent::PointerButton { usage, pressed } => [1, 2, 3, 8, 9]
                .get(usize::from(usage).wrapping_sub(1))
                .is_some_and(|code| self.press(4, *code, pressed)),
            InputEvent::Scroll {
                vertical,
                horizontal,
            } => self.scroll(0, vertical) && self.scroll(1, horizontal),
            _ => {
                let kind = match &event {
                    InputEvent::GamepadTouch { .. } => "touch",
                    InputEvent::GamepadMotion { .. } => "motion",
                    InputEvent::GamepadBattery { .. } => "battery",
                    InputEvent::GamepadState { .. } => "state",
                    InputEvent::GamepadArrival { .. } | InputEvent::GamepadConnected { .. } => {
                        "arrival"
                    }
                    _ => "other",
                };
                let slot = event.controller_slot();
                let failure = match &mut self.pads {
                    Some(pads) => match pads.apply(event) {
                        Ok(()) => {
                            decision.fulfill(());
                            return Ok(());
                        }
                        Err(error) => Some(error.kind()),
                    },
                    None => None,
                };
                *decision = self
                    .unsupported
                    .get_or_insert_with(|| {
                        let reason = match failure {
                            Some(error) => format!("Private gamepad slot {slot:?} rejected {kind} ({error:?})"),
                            None => format!("Private gamepad service unavailable for slot {slot:?} ({kind})"),
                        };
                        Decision::explained(
                            &self.logger,
                            Warning::new(
                                "Private controller unavailable",
                                &reason,
                                "The affected report is skipped without forwarding it to the console",
                            )
                            .for_operation("multiseat.input", FailureAction::Degrade),
                        )
                    })
                    .clone();
                return Ok(());
            }
        };
        if delivered {
            decision.fulfill(());
            return Ok(());
        }
        *decision = Decision::explained(
            &self.logger,
            Warning::new(
                "Private input failed",
                "XTEST did not acknowledge this event or the key is unmapped",
                "The event was skipped and no console device was opened",
            )
            .for_operation("multiseat.input", FailureAction::FailOperation),
        );
        Err("Private input unavailable".into())
    }
    fn poll_feedback(
        &mut self,
        decision: &mut Decision,
    ) -> ProviderResult<Vec<streaming_host_sdk::stream::GamepadFeedback>> {
        if let Some(pads) = &mut self.pads {
            match pads.feedback() {
                Ok(batch) => return Ok(decision.fulfill(batch)),
                Err(_) => {
                    *decision = Decision::explained(
                        &self.logger,
                        Warning::new(
                            "Private rumble unavailable",
                            "The seat controller did not return a valid feedback batch",
                            "Only this seat loses controller feedback",
                        )
                        .for_operation("multiseat.feedback", FailureAction::Degrade),
                    );
                    return Ok(Vec::new());
                }
            }
        }
        Ok(decision.fulfill(Vec::new()))
    }
    fn cleanup(&mut self) -> streaming_host_sdk::lifecycle::CleanupResult {
        let mut ok = self.pads.as_mut().is_none_or(crate::pads::Pads::reset);
        for (kind, code) in std::mem::take(&mut self.held) {
            ok &= self.display.event(kind + 1, code, 0, 0);
        }
        if ok {
            Ok(())
        } else {
            Err(streaming_host_sdk::lifecycle::CleanupFailure::new(
                "The worker could not release all private keys and gamepads",
            ))
        }
    }
}
