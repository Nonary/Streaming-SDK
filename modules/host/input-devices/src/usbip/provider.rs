use super::{DualSenseDevice, PadHandle, SessionPcm, pcm_input::Routes};
use std::{
    collections::BTreeMap,
    io,
    time::{Duration, Instant},
};
use vibeshine_sdk::{
    lifecycle::{CleanupFailure, CleanupResult},
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    stream::{
        GamepadCapabilities, GamepadEffect, GamepadFeedback, InputEvent, InputProvider,
        MotionSensor, ProviderResult,
    },
};

/// A receiver owns the export until it is closed or dropped. Implement this for
/// another OS attachment mechanism or an application-owned transport.
pub trait Attachment: Send {
    fn finished(&self) -> bool;
    fn close(&mut self) -> io::Result<()>;
}

struct Slot<A> {
    attachment: A,
    handle: PadHandle,
    caps: GamepadCapabilities,
    started: Instant,
    pending: Option<Decision>,
}

/// Wrap an existing input provider. Call after checking grants, and clean up
/// on revocation. One independently owned USB device per client slot.
pub struct UsbIpGamepads<P, F, A> {
    desktop: P,
    logger: Logger,
    attach: F,
    slots: BTreeMap<u8, Slot<A>>,
    failed: BTreeMap<u8, (Option<Instant>, Decision)>,
    feedback: Vec<GamepadFeedback>,
    capabilities: BTreeMap<u8, GamepadCapabilities>,
    pcm_negotiated: bool,
    routes: Option<Routes>,
    closed: bool,
}

impl<P, F, A> UsbIpGamepads<P, F, A>
where
    F: FnMut(DualSenseDevice) -> io::Result<A>,
    A: Attachment,
{
    pub fn new(desktop: P, logger: Logger, attach: F) -> Self {
        Self {
            desktop,
            logger,
            attach,
            slots: BTreeMap::new(),
            failed: BTreeMap::new(),
            feedback: Vec::new(),
            capabilities: BTreeMap::new(),
            pcm_negotiated: false,
            routes: None,
            closed: false,
        }
    }
    /// Allow waveform haptics on this session only after transport negotiation.
    /// Each controller must independently advertise its own PCM capability.
    pub fn with_pcm(mut self, negotiated: bool) -> Self {
        self.pcm_negotiated = negotiated;
        self
    }

    /// Select application-provided game audio instead of USB audio on the
    /// native receiver. Configure before delivering any input events.
    pub fn with_pcm_input(mut self, negotiated: bool) -> (Self, SessionPcm) {
        self.pcm_negotiated = negotiated;
        let routes = Routes::default();
        let handle = routes.handle();
        self.routes = negotiated.then_some(routes);
        (self, handle)
    }

    fn remove(&mut self, pad: u8) -> io::Result<()> {
        if let Some(routes) = &self.routes {
            routes.remove(pad);
        }
        self.failed.remove(&pad);
        if let Some(mut slot) = self.slots.remove(&pad) {
            self.feedback.retain(|f| f.pad != pad);
            if slot.caps.rumble {
                self.feedback.push(GamepadFeedback {
                    pad,
                    effect: GamepadEffect::Rumble { low: 0, high: 0 },
                });
            }
            return slot.attachment.close();
        }
        Ok(())
    }

    fn failure(&mut self, pad: u8) -> Decision {
        let _ = self.remove(pad);
        let d = Decision::explained(
            &self.logger,
            Warning::new(
                "USB/IP controller unavailable",
                "The receiver could not attach or stopped reading input",
                "The host skips this controller and retries on a later state update",
            )
            .for_operation("moonlight.input", FailureAction::Degrade),
        );
        self.failed.insert(pad, (Some(Instant::now()), d.clone()));
        d
    }
    fn open(&mut self, pad: u8, caps: GamepadCapabilities) -> io::Result<()> {
        let mut bytes = [0u8; 18];
        getrandom::fill(&mut bytes).map_err(|_| io::Error::other("device identity unavailable"))?;
        let nonce = u128::from_le_bytes(bytes[..16].try_into().unwrap());
        let bus_id = format!("1-{:024x}", nonce & ((1u128 << 96) - 1));
        let mut address: [u8; 6] = bytes[12..].try_into().unwrap();
        address[5] = (address[5] & 0xfc) | 2;
        let mut native = caps;
        native.pcm_haptics &= self.routes.is_none();
        let (dev, handle) = DualSenseDevice::new(pad, &bus_id, address, native)?;
        let route = self
            .routes
            .as_ref()
            .filter(|_| caps.pcm_haptics)
            .map(|r| (r, dev.info.clone()));
        let attachment = (self.attach)(dev)?;
        if let Some((routes, info)) = route {
            routes.register(pad, handle.state.clone(), info);
        }
        self.failed.remove(&pad);
        self.slots.insert(
            pad,
            Slot {
                attachment,
                handle,
                caps,
                started: Instant::now(),
                pending: None,
            },
        );
        for (enabled, sensor) in [
            (caps.gyroscope, MotionSensor::Gyroscope),
            (caps.accelerometer, MotionSensor::Accelerometer),
        ] {
            if enabled {
                self.feedback.push(GamepadFeedback {
                    pad,
                    effect: GamepadEffect::MotionRate { sensor, hz: 100 },
                });
            }
        }
        Ok(())
    }
    fn route(&mut self, pad: u8, event: InputEvent) -> Decision {
        if pad >= 16 {
            return self.skipped("The slot is outside the controller range");
        }
        if matches!(event, InputEvent::GamepadState { active_mask, .. } if active_mask & (1 << pad) == 0)
        {
            self.capabilities.remove(&pad);
            return match self.remove(pad) {
                Ok(()) => Decision::fulfilled(),
                Err(_) => self.skipped("The receiver stopped before controller detach"),
            };
        }
        if let InputEvent::GamepadConnected {
            mut capabilities, ..
        } = event
        {
            capabilities.pcm_haptics &= self.pcm_negotiated;
            self.capabilities.insert(pad, capabilities);
        }
        let announced = self.capabilities.get(&pad).copied();
        if let Some((Some(since), d)) = self.failed.get(&pad)
            && since.elapsed() < Duration::from_secs(5)
        {
            return d.clone();
        }
        if let Some(slot) = self.slots.get(&pad) {
            if slot.attachment.finished() {
                return self.failure(pad);
            }
            if announced.is_some_and(|caps| slot.caps != caps) && self.remove(pad).is_err() {
                return self.failure(pad);
            }
        }
        if !self.slots.contains_key(&pad) {
            if matches!(
                event,
                InputEvent::GamepadTouch { .. }
                    | InputEvent::GamepadMotion { .. }
                    | InputEvent::GamepadBattery { .. }
            ) {
                return self
                    .failed
                    .entry(pad)
                    .or_insert_with(|| {
                        (
                            None,
                            Decision::explained(
                                &self.logger,
                                Warning::new(
                                    "USB/IP sample skipped",
                                    "No controller owns this slot",
                                    "Waiting for controller arrival or state",
                                )
                                .for_operation("moonlight.input", FailureAction::Degrade),
                            ),
                        )
                    })
                    .1
                    .clone();
            }
            if self
                .open(
                    pad,
                    announced.unwrap_or(GamepadCapabilities {
                        rumble: true,
                        ..Default::default()
                    }),
                )
                .is_err()
            {
                return self.failure(pad);
            }
        }
        let slot = self.slots.get_mut(&pad).unwrap();
        if slot.handle.apply(event).is_err() {
            return self.skipped("Unsupported controller event");
        }
        if slot.handle.reads() == 0 {
            return slot
                .pending
                .get_or_insert_with(|| {
                    Decision::with_explanation(
                        Warning::new(
                            "USB/IP controller attaching",
                            "The receiver has not polled the interrupt endpoint yet",
                            "The latest state is queued for the first read",
                        )
                        .for_operation("moonlight.input", FailureAction::Degrade),
                    )
                })
                .clone();
        }
        Decision::fulfilled()
    }
    fn skipped(&self, reason: &str) -> Decision {
        Decision::explained(
            &self.logger,
            Warning::new(
                "USB/IP input skipped",
                reason,
                "Other input remains available",
            )
            .for_operation("moonlight.input", FailureAction::Degrade),
        )
    }
}

impl<P: InputProvider, F, A> InputProvider for UsbIpGamepads<P, F, A>
where
    F: FnMut(DualSenseDevice) -> io::Result<A>,
    A: Attachment,
{
    fn apply(&mut self, event: InputEvent, decision: &mut Decision) -> ProviderResult<()> {
        if self.closed {
            *decision = self.skipped("The input provider has closed");
            return Ok(());
        }
        if let Some(pad) = event.controller_slot() {
            *decision = self.route(pad, event);
            Ok(())
        } else {
            self.desktop.apply(event, decision)
        }
    }
    fn poll_feedback(&mut self, decision: &mut Decision) -> ProviderResult<Vec<GamepadFeedback>> {
        if self.closed {
            return Ok(decision.fulfill(Vec::new()));
        }
        let mut out = self.desktop.poll_feedback(decision)?;
        let mut stopped = Vec::new();
        for (&pad, slot) in &self.slots {
            if slot.attachment.finished()
                || (slot.handle.reads() == 0 && slot.started.elapsed() > Duration::from_secs(10))
            {
                stopped.push(pad);
            } else {
                out.extend(
                    slot.handle
                        .feedback()
                        .into_iter()
                        .map(|effect| GamepadFeedback { pad, effect }),
                );
            }
        }
        for pad in stopped {
            *decision = self.failure(pad);
        }
        out.append(&mut self.feedback);
        Ok(out)
    }
    fn cleanup(&mut self) -> CleanupResult {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.routes = None;
        let mut failed = false;
        for (_, mut slot) in std::mem::take(&mut self.slots) {
            failed |= slot.attachment.close().is_err();
        }
        self.feedback.clear();
        self.failed.clear();
        self.capabilities.clear();
        let result = self.desktop.cleanup();
        if failed {
            return Err(CleanupFailure::new(
                "USB/IP controller worker stopped before cleanup",
            ));
        }
        result
    }
}

#[cfg(target_os = "macos")]
impl Attachment for streaming_usbip::macos::Attachment {
    fn finished(&self) -> bool {
        self.finished()
    }
    fn close(&mut self) -> io::Result<()> {
        self.close()
    }
}

#[cfg(target_os = "macos")]
pub fn macusbip_available() -> bool {
    streaming_usbip::macos::MacUsbIp::default().available()
}

#[cfg(target_os = "macos")]
pub fn with_macusbip<P: InputProvider>(desktop: P, logger: Logger) -> impl InputProvider {
    with_macusbip_pcm(desktop, logger, false)
}

/// Expose USB audio only on a negotiated session with a PCM-capable client.
#[cfg(target_os = "macos")]
pub fn with_macusbip_pcm<P: InputProvider>(
    desktop: P,
    logger: Logger,
    negotiated: bool,
) -> impl InputProvider {
    with_macusbip_source(desktop, logger, negotiated, None)
}

/// Attach native HID and deliver a session-scoped PCM handle to an application
/// that owns its game audio. Without a callback use composite USB audio.
#[cfg(target_os = "macos")]
pub fn with_macusbip_source<P: InputProvider>(
    desktop: P,
    logger: Logger,
    negotiated: bool,
    on_pcm: Option<&(dyn Fn(SessionPcm) + Send + Sync)>,
) -> impl InputProvider + use<P> {
    let receiver = streaming_usbip::macos::MacUsbIp::default();
    let provider = UsbIpGamepads::new(desktop, logger, move |dev| receiver.attach(dev));
    if let Some(callback) = on_pcm.filter(|_| negotiated) {
        let (provider, wave) = provider.with_pcm_input(negotiated);
        callback(wave);
        provider
    } else {
        provider.with_pcm(negotiated)
    }
}
