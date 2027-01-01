//! Recovery state belongs to one admitted stream, across capture workers.
//! A provider opening successfully does not establish that it has a picture.
use super::*;
use crate::capture::desktop::{self, Observation};
use crate::moonlight::extensions::Bindings;

const POLL: Duration = Duration::from_millis(250);
const OBSERVATION_LEASE: Duration = Duration::from_millis(1500);
const DESKTOP_GRACE: Duration = Duration::from_secs(3);
const COOLDOWN: Duration = Duration::from_secs(5);
const STALL: Duration = Duration::from_secs(2);
const FRAME_WAIT: Duration = Duration::from_millis(950);

impl WindowsRoute {
    pub(super) fn duplication(self) -> bool {
        matches!(
            self.0,
            CaptureRoute::DesktopDuplication
                | CaptureRoute::DesktopDuplicationCpu
                | CaptureRoute::DesktopDuplicationHdr
        )
    }

    fn compatible(self, ddx: bool) -> impl Iterator<Item = WindowsRoute> {
        capture_routes(ddx, self.0.hdr())
            .filter(move |route| route.0.hdr() == self.0.hdr() && route.cpu() == self.cpu())
    }
}

#[derive(Default)]
struct Saver {
    candidate: Option<(bool, Instant)>,
    last: Option<Instant>,
    positive: Option<Instant>,
    cooldown: Option<Instant>,
    episode: bool,
    attempted: bool,
}

impl Saver {
    fn observe(&mut self, now: Instant, running: Option<bool>, startup: bool) {
        if self
            .last
            .replace(now)
            .is_some_and(|last| now.duration_since(last) > OBSERVATION_LEASE)
        {
            self.candidate = None;
        }
        let Some(running) = running else {
            self.candidate = None;
            return;
        };
        if running {
            self.positive = Some(now);
        }
        if self.candidate.is_none_or(|(value, _)| value != running) {
            self.candidate = Some((running, now));
        }
        if !(startup && running) && now.duration_since(self.candidate.unwrap().1) < POLL {
            return;
        }
        if running && !self.episode && self.cooldown.is_none_or(|end| now >= end) {
            self.episode = true;
            self.attempted = false;
        } else if !running && self.episode {
            self.episode = false;
            self.cooldown = Some(now + COOLDOWN);
        }
    }

    fn holding(&self, now: Instant) -> bool {
        self.episode
            && self
                .positive
                .is_some_and(|t| now.duration_since(t) <= OBSERVATION_LEASE)
    }
}

type Layer = CaptureLayer<SessionFrame>;
type Replacement = (Layer, SessionFrame);

#[derive(Clone, Copy, PartialEq, Debug)]
enum Reason {
    Secure,
    Saver,
    Refresh,
    Restore,
    Stale,
    Failure,
}

struct Probe {
    route: WindowsRoute,
    reason: Reason,
    result: mpsc::Receiver<Result<Replacement, LayerError>>,
    cancel: Arc<AtomicBool>,
}

impl Drop for Probe {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub(in crate::moonlight::media) enum Update {
    Keep,
    Retire,
    Switch(Box<Replacement>),
}

pub(in crate::moonlight::media) struct Recovery {
    active: WindowsRoute,
    source_live: Option<Arc<AtomicBool>>,
    preferred: WindowsRoute,
    secure: bool,
    grace: Option<Instant>,
    saver: Saver,
    next_poll: Instant,
    retry: Instant,
    last_fresh: Instant,
    replayed: bool,
    pending_since: Option<Instant>,
    empty_since: Option<Instant>,
    next_route: Option<WindowsRoute>,
    probe: Option<Probe>,
}

impl Drop for Recovery {
    fn drop(&mut self) {
        self.retire_source();
    }
}

impl Recovery {
    /// Windows Graphics Capture keeps producing frames even when nobody calls
    /// TryGetNextFrame. Retire it and any probe while a local source is live.
    /// Reopen the same verified route on the first poll after the handoff.
    pub(in crate::moonlight::media) fn suspend(&mut self, now: Instant) {
        self.retire_source();
        self.probe = None;
        self.pending_since = None;
        self.empty_since = None;
        self.replayed = false;
        self.retry = now;
        self.next_poll = now;
        self.next_route = Some(self.active);
    }

    pub(super) fn new(active: WindowsRoute, ddx: bool, initial: Observation, now: Instant) -> Self {
        let mut saver = Saver::default();
        saver.observe(now, initial.saver, true);
        saver.attempted = saver.episode;
        Self {
            active,
            source_live: None,
            preferred: active
                .compatible(ddx)
                .next()
                .expect("current route is compatible"),
            secure: initial.secure == Some(true),
            grace: None,
            saver,
            next_poll: now,
            retry: if active.duplication() == ddx && active.0 != CaptureRoute::Gdi {
                now
            } else {
                now + COOLDOWN
            },
            last_fresh: now,
            replayed: false,
            pending_since: None,
            empty_since: None,
            next_route: None,
            probe: None,
        }
    }

    pub(super) fn with_source_lease(mut self, active: Arc<AtomicBool>) -> Self {
        self.source_live = Some(active);
        self
    }

    pub(in crate::moonlight::media) fn retire_source(&mut self) {
        if let Some(active) = self.source_live.take() {
            active.store(false, Ordering::Release);
        }
    }

    pub(in crate::moonlight::media) fn suspend_console(&mut self) {
        self.retire_source();
        self.probe = None;
        self.pending_since = None;
        self.empty_since = None;
        self.next_poll = Instant::now();
    }

    pub(in crate::moonlight::media) fn empty(&mut self, now: Instant) {
        self.empty_since.get_or_insert(now);
    }

    pub(in crate::moonlight::media) fn delivered(&mut self, frame: &SessionFrame, now: Instant) {
        self.pending_since = None;
        self.empty_since = None;
        self.replayed = frame.replay;
        if !frame.replay {
            self.last_fresh = now;
            if self
                .probe
                .as_ref()
                .is_some_and(|probe| probe.reason == Reason::Stale)
            {
                self.probe = None;
            }
        }
    }

    fn forced(&self, now: Instant) -> bool {
        self.secure || self.grace.is_some_and(|end| now < end)
    }

    fn observe(&mut self, now: Instant, sample: Observation) -> Option<Reason> {
        if sample.switched || sample.secure != Some(false) || sample.saver == Some(true) {
            self.retire_source();
        }
        self.next_poll = now + POLL;
        let episode = self.saver.episode;
        let holding = self.saver.last.is_some_and(|last| self.saver.holding(last));
        self.saver.observe(now, sample.saver, false);
        if sample.switched || sample.secure.is_some_and(|secure| self.secure != secure) {
            self.secure = sample.secure.unwrap_or(self.secure);
            self.grace = (!self.secure).then_some(now + DESKTOP_GRACE);
            return Some(Reason::Secure);
        }
        if self.forced(now) {
            return None;
        }
        if self.grace.take().is_some() {
            self.retry = now;
        }
        if episode && !self.saver.episode {
            return Some(Reason::Refresh);
        }
        if holding && !self.saver.holding(now) {
            self.retry = now;
        }
        if self.saver.episode && !self.saver.attempted && sample.saver == Some(true) {
            self.saver.attempted = true;
            return Some(Reason::Saver);
        }
        None
    }

    fn alternate(&self) -> WindowsRoute {
        self.active
            .compatible(!self.preferred.duplication())
            .find(|route| *route != self.active && route.0 != CaptureRoute::Gdi)
            .unwrap_or(self.preferred)
    }

    fn plan(
        &mut self,
        now: Instant,
        live: bool,
        event: Option<Reason>,
    ) -> Option<(WindowsRoute, Reason)> {
        if let Some(reason) = event {
            self.probe = None;
            self.next_route = None;
            let route = if reason == Reason::Refresh {
                self.preferred
            } else {
                self.active.compatible(true).next()?
            };
            return Some((route, reason));
        }
        if self.probe.is_some() {
            return None;
        }
        if !live {
            if self.next_route.is_some() && now < self.retry {
                return None;
            }
            let route = if self.forced(now) {
                self.active.compatible(true).next()?
            } else {
                self.next_route.take().unwrap_or_else(|| self.alternate())
            };
            return Some((route, Reason::Failure));
        }
        if self.forced(now) || self.saver.holding(now) || now < self.retry {
            return None;
        }
        if self.active != self.preferred {
            return Some((self.preferred, Reason::Restore));
        }
        if self.replayed && now.duration_since(self.last_fresh) >= STALL {
            return Some((self.alternate(), Reason::Stale));
        }
        None
    }

    pub(in crate::moonlight::media) fn poll(
        &mut self,
        source: Source<'_>,
        live: bool,
        pending: bool,
        switched: bool,
        now: Instant,
    ) -> Result<Update, LayerError> {
        let event = if switched || now >= self.next_poll {
            self.observe(
                now,
                Observation {
                    switched,
                    ..desktop::observe()
                },
            )
        } else {
            None
        };
        self.advance(source, live, pending, now, event)
    }

    fn advance(
        &mut self,
        source: Source<'_>,
        live: bool,
        pending: bool,
        now: Instant,
        event: Option<Reason>,
    ) -> Result<Update, LayerError> {
        if !pending {
            self.pending_since = None;
        }
        // IdleDesktop sends a cached picture every second. Even a completely
        // static display cannot explain two seconds of empty requests.
        let blocked =
            pending && now.duration_since(*self.pending_since.get_or_insert(now)) >= STALL;
        let silent = self
            .empty_since
            .is_some_and(|start| now.duration_since(start) >= STALL);
        if !live || event.is_some() {
            self.empty_since = None;
        } else if blocked || silent {
            self.pending_since = None;
            self.empty_since = None;
            self.probe = None;
            let _ = source.logger.log_warning(
                "Windows capture stopped responding",
                if blocked {
                    "An accepted frame request exceeded the capture deadline"
                } else {
                    "The provider stopped delivering even idle refreshes"
                },
                "The host retires that worker and retries the pinned monitor",
            );
            return Ok(Update::Retire);
        }
        if let Some((route, reason)) = self.plan(now, live, event) {
            let retire = live && (reason == Reason::Secure || route == self.active);
            if retire || reason == Reason::Saver {
                let _ = source.logger.log_warning(
                    "Windows capture is changing desktops",
                    match reason {
                        Reason::Secure => "Windows reported an input desktop transition",
                        Reason::Saver => "The screen saver is running",
                        _ => "The screen saver was dismissed",
                    },
                    "The host refreshes capture on the same pinned monitor",
                );
            }
            match source.start(route, reason) {
                Ok(probe) => self.probe = Some(probe),
                Err(error) => {
                    self.retry = now + COOLDOWN;
                    self.next_route = Some(route);
                    let _ = source.logger.log_warning(
                        "Could not start Windows capture recovery",
                        "The host could not create the recovery thread",
                        "The host waits before retrying capture on the same output",
                    );
                    if !retire {
                        return Err(error);
                    }
                }
            }
            if retire {
                return Ok(Update::Retire);
            }
        }
        let Some(probe) = self.probe.as_ref() else {
            return Ok(Update::Keep);
        };
        let result = match probe.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return Ok(Update::Keep),
            Err(mpsc::TryRecvError::Disconnected) => Err(LayerError::Interrupted),
        };
        let route = probe.route;
        let reason = probe.reason;
        self.probe = None;
        self.retry = now + COOLDOWN;
        match result {
            Ok((layer, frame)) if source.display.virtual_live() => {
                if route != self.preferred {
                    let _ = source.logger.log_warning(
                        "Windows capture selected a temporary provider",
                        match reason {
                            Reason::Stale => {
                                "Only the alternate provider confirmed advancing desktop frames"
                            }
                            Reason::Saver => "A screen saver is active",
                            Reason::Secure => "The input desktop changed",
                            _ => {
                                "The previous capture route could not supply the requested picture"
                            }
                        },
                        &format!("{} supplies the same pinned monitor", route.0.name()),
                    );
                } else {
                    let _ = source.logger.info(format!(
                        "Windows capture restored {} on the pinned monitor",
                        route.0.name()
                    ));
                }
                self.active = route;
                self.last_fresh = now;
                self.replayed = false;
                self.empty_since = None;
                self.pending_since = None;
                self.next_route = None;
                Ok(Update::Switch(Box::new((layer, frame))))
            }
            Ok(_) => Err(LayerError::Unavailable("capture")),
            Err(error) if !live => {
                let mut choices = self.active.compatible(self.preferred.duplication());
                self.next_route = Some(
                    choices
                        .find(|r| *r == route)
                        .and_then(|_| choices.next())
                        .unwrap_or(self.preferred),
                );
                self.retry = now + ROUTE_RETRY;
                Err(error)
            }
            Err(_) => {
                if reason != Reason::Stale {
                    let _ = source.logger.log_warning("Windows capture could not change providers",
                        "The candidate did not supply a compatible picture within the recovery budget",
                        "The existing worker continues capturing the selected output");
                }
                Ok(Update::Keep)
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::moonlight::media) struct Source<'a> {
    pub logger: &'a Logger,
    pub display: &'a DisplayHold,
    pub retained: &'a CaptureRetention,
    pub hooks: &'a Bindings,
    pub desktop: &'a DesktopCapture,
    pub config: Config,
}

impl Source<'_> {
    fn start(&self, route: WindowsRoute, reason: Reason) -> Result<Probe, LayerError> {
        let (send, result) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let stopped = cancel.clone();
        let logger = self.logger.clone();
        let display = self.display.clone();
        let hooks = self.hooks.clone();
        let retained = self.retained.clone();
        let desktop = self.desktop.with_startup_timeout(FRAME_WAIT);
        let config = self.config;
        // Device creation and the first GPU copy must not block media,
        // control packets, or the working fallback during a preference probe.
        thread::Builder::new()
            .name("windows-capture-recovery".into())
            .spawn(move || {
                let opened = route
                    .open(&logger, &display, &retained, &hooks, &desktop)
                    .and_then(|layer| {
                        let deadline = Instant::now() + FRAME_WAIT;
                        let mut first = None;
                        while !stopped.load(Ordering::Acquire) && Instant::now() < deadline {
                            let picture = layer
                                .request_frame()?
                                .wait_timeout(deadline.saturating_duration_since(Instant::now()))?;
                            if let Some(frame) = picture
                                && !frame.replay
                                && matching_frame(&frame, config)
                            {
                                // One initial snapshot is normal even on a completely static
                                // desktop. Require independent progress before replacing it.
                                if reason != Reason::Stale
                                    || first.is_some_and(|t| frame.timestamp_ns > t)
                                {
                                    return Ok((layer, frame));
                                }
                                first = Some(frame.timestamp_ns);
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(LayerError::TimedOut("capture"))
                    });
                let _ = send.send(opened);
            })
            .map_err(|error| LayerError::Spawn("capture", error))?;
        Ok(Probe {
            route,
            reason,
            result,
            cancel,
        })
    }
}

#[cfg(test)]
pub(super) mod tests;
