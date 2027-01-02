//! Opt-in 10 ms PCM pipeline. The audio owner copies fixed-size packets
//! and never waits for a broker, a worker, a database or a completion. Only
//! the matching, still authorized result may replace a queued packet.
use super::*;
use crate::client::stream::Session;
use std::sync::{Weak, atomic::AtomicU64};
use streaming_host_sdk::{
    interfaces::extensions::MAX_PARTICIPANTS,
    logging::{FailureAction, Warning},
    session::processing::PCM_FILTER,
};
use streaming_security::session::Play;

// A desktop source can emit two 5 ms packets in one 10 ms read. Let both
// reach the worker before consuming either reply. Never wait in capture.
const WINDOW_FRAMES: usize = 480;
const _: () = assert!(MAX_PARTICIPANTS <= u8::BITS as usize);
const MAX_DISPATCH: Duration = Duration::from_millis(25);

#[derive(Default)]
pub(in crate::moonlight::extensions) struct PcmFilter {
    candidates: Vec<Stage>,
    selected: Option<(Arc<Route>, SyncSender<Job>)>,
}

struct Stage {
    graph: Arc<SessionInterfaces>,
    grants: Arc<[Grant]>,
    participant: Grant,
    lease: PlanLease,
    retry: Option<Instant>,
}

struct Route {
    live: Availability,
    leases: Vec<PlanLease>,
    frames: usize,
    next: AtomicU64,
    in_use: AtomicBool,
    missed: AtomicBool,
}

impl Route {
    fn active(&self) -> bool {
        self.leases.iter().any(PlanLease::active) && self.live.can_offer()
    }

    // Never hand out a queued packet that still depends on a retired stage.
    fn valid(&self, applied: u8) -> bool {
        self.leases
            .iter()
            .enumerate()
            .all(|(i, lease)| applied & (1 << i) == 0 || lease.active())
    }
}

#[derive(Clone, Copy)]
struct Packet {
    first: u64,
    applied: u8,
    samples: [[i16; 2]; WINDOW_FRAMES],
}

struct Job {
    input: Packet,
    deadline: Instant,
    open: Arc<AtomicBool>,
    reply: SyncSender<Packet>,
}

impl Job {
    fn current(&self, route: &Route) -> bool {
        self.open.load(Ordering::Acquire)
            && (route.frames as u64..=WINDOW_FRAMES as u64).contains(
                &route
                    .next
                    .load(Ordering::Acquire)
                    .wrapping_sub(self.input.first),
            )
            && route.active()
    }
}

impl PcmFilter {
    pub(in crate::moonlight::extensions) fn register(
        &mut self,
        graph: &Arc<SessionInterfaces>,
        grants: &[Grant],
        stream: &StreamInfo,
        subject: &Subject,
    ) {
        // hook_grants follows the operator's declaration order. Ignore the
        // invocation grant itself and endpoints outside this PLAY's scope.
        let grants: Arc<[Grant]> = grants.into();
        for participant in grants.iter() {
            if self.candidates.len() > MAX_PARTICIPANTS {
                break;
            }
            if let Some(lease) = graph.plan_lease_for_play(
                PCM_FILTER.name(),
                &participant.interface,
                participant.major,
                &participant.operation,
                stream,
                subject,
            ) {
                self.candidates.push(Stage {
                    graph: graph.clone(),
                    grants: grants.clone(),
                    participant: participant.clone(),
                    lease,
                    retry: None,
                });
            }
        }
    }

    pub(in crate::moonlight::extensions) fn start(
        &mut self,
        stream: StreamInfo,
        subject: &Subject,
        play: Arc<AtomicBool>,
        session: &Weak<Session>,
        deadline: Instant,
    ) {
        let stages = std::mem::take(&mut self.candidates);
        if stages.is_empty() || !stream.audio || !matches!(stream.audio_duration_ms, 5 | 10) {
            return;
        }
        let Some(source) = Source::for_play(subject, session, false, 0) else {
            return;
        };
        let logger = streaming_host_module_state::diagnostic_logger(crate::log_owner::SESSION);
        // A partial scan can hide an exclusive writer or a ninth stage.
        // Do not publish a prefix after the shared preparation budget expires.
        let refuse = if Instant::now() >= deadline {
            Some("The PLAY budget expired before desktop audio filter selection completed")
        } else if stages.len() > MAX_PARTICIPANTS
            || (stages.len() > 1 && stages.iter().any(|s| s.graph.exclusive_pcm_filter()))
        {
            Some("The PLAY exceeds the participant limit or conflicts with an exclusive filter")
        } else {
            None
        };
        if let Some(reason) = refuse {
            let _ = logger.log_warning(
                "Desktop audio filter skipped",
                reason,
                "The host retains the original mix and applies the remaining audio plans",
            );
            return;
        }
        let route = Arc::new(Route {
            live: Availability {
                play,
                source: Some(source),
                #[cfg(any(windows, test))]
                desktop: Arc::default(),
            },
            leases: stages.iter().map(|s| s.lease.clone()).collect(),
            frames: stream.audio_duration_ms as usize * 48,
            next: AtomicU64::default(),
            in_use: AtomicBool::default(),
            missed: AtomicBool::default(),
        });
        let (send, receive) = mpsc::sync_channel(WINDOW_FRAMES / route.frames);
        let worker = route.clone();
        let log = logger.clone();
        let subject = subject.clone();
        match std::thread::Builder::new()
            .name("session-pcm-filter".into())
            .spawn(move || run(worker, receive, stages, stream, subject, log))
        {
            Ok(_) => self.selected = Some((route, send)),
            Err(_) => {
                let _ = logger.log_warning(
                    "Desktop audio filter unavailable",
                    "The host could not start the processing thread",
                    "The host retains the original mix and applies the remaining audio plans",
                );
            }
        }
    }

    #[cfg(windows)]
    pub(in crate::moonlight::extensions) fn enabled(&self) -> bool {
        self.selected.is_some()
    }

    #[cfg(windows)]
    pub(in crate::moonlight::extensions) fn bind_desktop(&self, source: &Arc<AtomicBool>) {
        if let Some((route, _)) = &self.selected {
            if !streaming_host_module_state::media_observers::eligible_user_session()
                .unwrap_or(false)
            {
                source.store(false, Ordering::Release);
            }
            route.live.bind(source.clone());
        }
    }

    pub(in crate::moonlight::extensions) fn open(
        &self,
    ) -> Option<impl FnMut(&mut [[i16; 2]]) + Send + use<>> {
        let (route, queue) = self.selected.as_ref()?;
        if !route.leases.iter().any(PlanLease::active) || route.in_use.swap(true, Ordering::AcqRel)
        {
            return None;
        }
        let mut endpoint = Endpoint {
            route: route.clone(),
            queue: queue.clone(),
            slots: (0..WINDOW_FRAMES / route.frames)
                .map(|_| {
                    let (reply, receive) = mpsc::sync_channel(1);
                    Slot {
                        reply,
                        receive,
                        previous: None,
                    }
                })
                .collect(),
            next: 0,
            open: Arc::new(AtomicBool::new(true)),
        };
        Some(move |mix: &mut [[i16; 2]]| endpoint.apply(mix))
    }
}

struct Endpoint {
    route: Arc<Route>,
    queue: SyncSender<Job>,
    open: Arc<AtomicBool>,
    slots: Vec<Slot>,
    next: usize,
}

// A separate one-deep mailbox per position prevents a delayed reply from
// displacing the next position. All storage is allocated when capture opens.
struct Slot {
    reply: SyncSender<Packet>,
    receive: Receiver<Packet>,
    previous: Option<Packet>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.open.store(false, Ordering::Release);
        self.route.in_use.store(false, Ordering::Release);
    }
}

impl Endpoint {
    fn clear(&mut self) {
        for slot in &mut self.slots {
            slot.previous = None;
        }
        self.next = 0;
    }

    fn apply(&mut self, mix: &mut [[i16; 2]]) {
        let route = &self.route;
        if mix.len() != route.frames || !route.active() {
            self.clear();
            return;
        }
        let slot = &mut self.slots[self.next];
        let completed = slot.receive.try_recv().ok();
        let mut input = Packet {
            applied: 0,
            first: route.next.fetch_add(route.frames as u64, Ordering::AcqRel),
            samples: [[0; 2]; WINDOW_FRAMES],
        };
        input.samples[..mix.len()].copy_from_slice(mix);
        let request = Job {
            input,
            deadline: Instant::now() + MAX_DISPATCH,
            open: self.open.clone(),
            reply: slot.reply.clone(),
        };
        match self.queue.try_send(request) {
            Err(TrySendError::Disconnected(_)) => {
                self.clear();
                return;
            }
            Err(TrySendError::Full(_)) => route.missed.store(true, Ordering::Release),
            Ok(()) => {}
        }
        // No late reply can spill into another packet, PLAY or source reopen.
        let previous = slot.previous.replace(input);
        self.next = (self.next + 1) % self.slots.len();
        if !route.active() {
            self.clear();
            return;
        }
        if let Some(original) = previous {
            let output = completed
                .filter(|p| p.first == original.first && route.valid(p.applied))
                .unwrap_or_else(|| {
                    route.missed.store(true, Ordering::Release);
                    original
                });
            mix.copy_from_slice(&output.samples[..route.frames]);
        } else {
            // Prime exactly 10 ms of fixed latency, only after opt-in.
            mix.fill([0; 2]);
        }
    }
}

fn run(
    route: Arc<Route>,
    receive: Receiver<Job>,
    mut stages: Vec<Stage>,
    stream: StreamInfo,
    subject: Subject,
    logger: Logger,
) {
    let mut window = Instant::now();
    let mut frames = 0usize;
    let count = stages.len();
    while route.live.active() && route.leases.iter().any(PlanLease::active) {
        let job = match receive.recv_timeout(MAX_AGE) {
            Ok(job) => job,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        if window.elapsed() >= Duration::from_secs(1) {
            if route.missed.swap(false, Ordering::AcqRel) {
                let _ = logger.log_warning(
                    "Desktop audio filter skipped packets",
                    "The processing queue or delivery deadline was exceeded",
                    "The original stereo packets were used",
                );
            }
            window = Instant::now();
            frames = 0;
        }
        if frames + route.frames > 48_000 + WINDOW_FRAMES
            || !job.current(&route)
            || !route.live.ready()
        {
            continue;
        }
        frames += route.frames;
        let mut result = job.input;
        for (index, stage) in stages.iter_mut().enumerate() {
            let now = Instant::now();
            if !job.current(&route) || now >= job.deadline || !route.valid(result.applied) {
                break;
            }
            if !stage.lease.active() || stage.retry.is_some_and(|at| now < at) {
                continue;
            }
            // All fragments and participants share one ceiling. Give later
            // stages the remaining time after earlier stages finish.
            let deadline = now + (job.deadline - now) / (count - index) as u32;
            let dispatch = Dispatch {
                job: &job,
                route: &route,
                play: Play {
                    stream: &stream,
                    subject: &subject,
                },
                logger: &logger,
                deadline,
            };
            match dispatch.transform(stage, result) {
                Ok(Some(mut packet)) => {
                    packet.applied |= 1 << index;
                    result = packet;
                }
                Ok(None) => {}
                // Invalid replies back off independently. A normal abstention
                // or a superseded packet never disables the next attempt.
                Err(()) if job.current(&route) => {
                    stage.retry = Some(Instant::now() + Duration::from_secs(1));
                }
                Err(()) => break,
            }
        }
        if job.current(&route)
            && route.live.ready()
            && route.valid(result.applied)
            && Instant::now() < job.deadline
        {
            let _ = job.reply.try_send(result);
        }
    }
}

struct Dispatch<'a> {
    job: &'a Job,
    route: &'a Route,
    play: Play<'a>,
    logger: &'a Logger,
    deadline: Instant,
}

impl Dispatch<'_> {
    fn transform(&self, target: &Stage, mut output: Packet) -> Result<Option<Packet>, ()> {
        let route = self.route;
        let applied = output.applied;
        let authorized = || {
            self.job.current(route)
                && target.lease.active()
                && route.valid(applied)
                && Instant::now() < self.deadline
        };
        for (i, chunk) in output.samples[..route.frames]
            .as_chunks_mut::<{ PcmObservation::MAX_FRAMES }>()
            .0
            .iter_mut()
            .enumerate()
        {
            if !authorized() || !route.live.ready() {
                return Ok(None);
            }
            let input = PcmObservation {
                stream: *self.play.stream,
                first_frame: output.first + (i * PcmObservation::MAX_FRAMES) as u64,
                samples: chunk.to_vec(),
            };
            let replies = target
                .graph
                .builtin_for_pcm_stage(
                    &target.grants,
                    &target.participant,
                    self.play,
                    route.live.delivery(),
                    &authorized,
                    self.deadline,
                )
                .map_err(|_| InterfaceError::Unavailable)
                .and_then(|host| PCM_FILTER.broadcast(&host, &input));
            // A superseded block is already accounted for by the capture
            // deadline diagnostic. Do not log it again as a grant refusal.
            if !self.job.current(route) {
                return Ok(None);
            }
            let mut accepted = None;
            SessionPlugins::report(
                self.logger,
                PCM_FILTER.name(),
                &mut Decision::default(),
                replies,
                |replacement, audit, _| {
                    let Some(samples) = replacement else {
                        accepted = Some(false);
                        return None;
                    };
                    if samples.len() != chunk.len() {
                        let mut warning = Warning::new(
                            "Desktop audio replacement rejected",
                            "The response changed the number of stereo frames",
                            "The host retains the entire input packet for this stage",
                        )
                        .for_operation(PCM_FILTER.name(), FailureAction::Degrade);
                        warning.audit_id = audit;
                        return Some(Decision::explained(self.logger, warning));
                    }
                    chunk.copy_from_slice(&samples);
                    accepted = Some(true);
                    None
                },
            );
            if !accepted.ok_or(())? {
                return Ok(None);
            }
        }
        Ok(authorized().then_some(output))
    }
}
