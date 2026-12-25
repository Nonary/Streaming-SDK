//! Bounded operator diagnostics. The collector never makes policy decisions.
mod journal;

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    io,
    path::Path,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use vibeshine_sdk::trace::{self, Event, Notice, Outcome, Track};

const MAX_ACTIVE: usize = 1024;
const MAX_WARNINGS: usize = 60;
const MAX_SLOW: usize = 60;
const MAX_INCIDENTS: usize = MAX_WARNINGS + MAX_SLOW;
const MAX_STAGES: usize = 12;
const MAX_FLOW_CALLS: usize = 6;
const REPORT_INTERVAL: Duration = Duration::from_millis(100);
const WINDOW: Duration = Duration::from_secs(10);
const WINDOW_COUNT: usize = 180;

#[derive(Clone, Serialize, Deserialize)]
struct Stage {
    name: String,
    elapsed_us: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct ProviderCall {
    plugin: String,
    operation: String,
    queued_us: u64,
    running_us: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Action {
    id: u64,
    parent: Option<u64>,
    #[serde(default)]
    flow: Option<u64>,
    instance: u64,
    plugin: String,
    operation: String,
    track: Kind,
    at_ms: u64,
    budget_us: u64,
    elapsed_us: u64,
    queued_us: u64,
    running: bool,
    overdue: bool,
    outcome: Option<State>,
    stages: Vec<Stage>,
    #[serde(default)]
    calls: Vec<ProviderCall>,
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Plugin,
    Input,
    Video,
}

impl From<Track> for Kind {
    fn from(track: Track) -> Self {
        match track {
            Track::Plugin => Self::Plugin,
            Track::Input => Self::Input,
            Track::Video => Self::Video,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Completed,
    Failed,
    Idle,
    Interrupted,
    TimedOut,
    Discarded,
    Replaced,
    Busy,
    LastObservedRunning,
    ObservationLost,
}

impl From<Outcome> for State {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Completed => Self::Completed,
            Outcome::Failed => Self::Failed,
            Outcome::Idle => Self::Idle,
            Outcome::Interrupted => Self::Interrupted,
            Outcome::TimedOut => Self::TimedOut,
            Outcome::Discarded => Self::Discarded,
            Outcome::Replaced => Self::Replaced,
            Outcome::Busy => Self::Busy,
        }
    }
}

struct Live {
    action: Action,
    queued: Instant,
    terminal_lost: Arc<AtomicBool>,
    published: bool,
}

impl Live {
    fn observe(&mut self, now: Instant) {
        let action = &mut self.action;
        action.elapsed_us = micros(now.saturating_duration_since(self.queued));
        if !action.running {
            action.queued_us = action.elapsed_us;
        }
        action.overdue = action.elapsed_us >= action.budget_us;
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Warning {
    plugin: String,
    level: String,
    message: String,
    operation: Option<String>,
    reason: Option<String>,
    outcome: Option<String>,
    audit_id: Option<u64>,
}

impl From<Notice> for Warning {
    fn from(notice: Notice) -> Self {
        Self {
            plugin: notice.plugin.to_string(),
            level: notice.level,
            message: notice.message,
            operation: notice.operation,
            reason: notice.reason,
            outcome: notice.outcome,
            audit_id: notice.audit_id,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Incident {
    Slow {
        run: String,
        action: Action,
        count: u64,
        first_ms: u64,
        last_ms: u64,
    },
    Warning {
        run: String,
        warning: Warning,
        action_id: Option<u64>,
        first_ms: u64,
        last_ms: u64,
        count: u64,
    },
}

#[derive(Clone, Serialize)]
struct WorkerStage {
    instance: u64,
    plugin: String,
    name: String,
    at_ms: u64,
}

#[derive(Clone, Default, Serialize)]
struct Timing {
    observed: u64,
    completed: u64,
    failed: u64,
    interrupted: u64,
    discarded: u64,
    replaced: u64,
    over_budget: u64,
    max_us: u64,
}

#[derive(Clone, Default, Serialize)]
struct Window {
    at_ms: u64,
    input: Timing,
    video: Timing,
    plugin: Timing,
}

#[derive(Clone, Serialize)]
pub struct Snapshot {
    schema: u8,
    run: String,
    observed_ms: u64,
    dropped: u64,
    history_healthy: bool,
    active: Vec<Action>,
    incidents: Vec<Incident>,
    worker_stages: Vec<WorkerStage>,
    timing: Vec<Window>,
}

#[derive(Clone)]
pub struct Diagnostics(Arc<Mutex<Arc<Snapshot>>>);

static DIAGNOSTICS: OnceLock<Diagnostics> = OnceLock::new();

impl Diagnostics {
    pub fn current() -> Option<&'static Self> {
        DIAGNOSTICS.get()
    }

    pub fn start(log_directory: &Path) -> io::Result<Self> {
        let history = journal::Journal::start(log_directory.join("diagnostics"))?;
        let (events, dropped) =
            trace::install(8192).ok_or_else(|| io::Error::other("diagnostics already started"))?;
        let start = Instant::now();
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let run = format!("{}-{}", wall.as_nanos(), std::process::id());
        let collector = Collector::new(start, millis(wall), run);
        let diagnostics = Self(Arc::new(Mutex::new(Arc::new(collector.snapshot(0, false)))));
        let publish = diagnostics.clone();
        std::thread::Builder::new()
            .name("plugin-diagnostics".into())
            .spawn(move || {
                collector.run(events, &dropped, history, &publish);
            })?;
        let _ = DIAGNOSTICS.set(diagnostics.clone());
        Ok(diagnostics)
    }

    pub fn snapshot(&self) -> Arc<Snapshot> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

struct Collector {
    start: Instant,
    wall_ms: u64,
    run: String,
    active: BTreeMap<u64, Live>,
    incidents: VecDeque<Incident>,
    stages: VecDeque<WorkerStage>,
    windows: VecDeque<Window>,
    window: Window,
    omitted: u64,
    changed: bool,
}

impl Collector {
    fn new(start: Instant, wall_ms: u64, run: String) -> Self {
        Self {
            start,
            wall_ms,
            run,
            active: BTreeMap::new(),
            incidents: VecDeque::new(),
            stages: VecDeque::new(),
            windows: VecDeque::new(),
            window: Window {
                at_ms: wall_ms,
                ..Window::default()
            },
            omitted: 0,
            changed: false,
        }
    }

    fn at(&self, now: Instant) -> u64 {
        self.wall_ms
            .saturating_add(millis(now.saturating_duration_since(self.start)))
    }

    fn run(
        mut self,
        events: Receiver<Event>,
        dropped: &std::sync::atomic::AtomicU64,
        history: journal::Journal,
        output: &Diagnostics,
    ) {
        let mut next = Instant::now();
        let mut checkpoint = next;
        loop {
            let timeout = next.saturating_duration_since(Instant::now());
            match events.recv_timeout(timeout) {
                Ok(event) => self.record(event),
                Err(RecvTimeoutError::Timeout) => (),
                Err(RecvTimeoutError::Disconnected) => break,
            }
            let now = Instant::now();
            if now < next {
                continue;
            }
            if let Some(retained) = history.take_restored() {
                self.restore(retained);
            }
            self.tick(now);
            if now >= checkpoint && self.changed && history.restored() {
                history.save(self.incidents.iter().cloned().collect());
                self.changed = false;
                checkpoint = now + Duration::from_secs(1);
            }
            let snapshot = self.snapshot(dropped.load(Ordering::Relaxed), history.healthy());
            *output.0.lock().unwrap_or_else(|e| e.into_inner()) = Arc::new(snapshot);
            next = now + REPORT_INTERVAL;
        }
    }

    fn restore(&mut self, mut retained: VecDeque<Incident>) {
        for item in &mut retained {
            if let Incident::Slow { action, .. } = item
                && action.outcome.is_none()
            {
                action.outcome = Some(State::LastObservedRunning);
            }
        }
        retained.append(&mut self.incidents);
        self.incidents = retained;
        self.trim();
    }

    fn snapshot(&self, dropped: u64, history_healthy: bool) -> Snapshot {
        let mut active: Vec<_> = self
            .active
            .values()
            .map(|live| live.action.clone())
            .collect();
        active.sort_by_key(|action| (action.overdue, action.elapsed_us));
        active.reverse();
        Snapshot {
            schema: 1,
            run: self.run.clone(),
            observed_ms: self.at(Instant::now()),
            dropped: dropped.saturating_add(self.omitted),
            history_healthy,
            active,
            incidents: self.incidents.iter().rev().cloned().collect(),
            worker_stages: self.stages.iter().rev().cloned().collect(),
            timing: self
                .windows
                .iter()
                .cloned()
                .chain([self.window.clone()])
                .collect(),
        }
    }

    fn record(&mut self, event: Event) {
        match event {
            Event::Queued {
                id,
                parent,
                flow,
                instance,
                plugin,
                operation,
                track,
                budget,
                at,
                terminal_lost,
            } => {
                if self.active.len() >= MAX_ACTIVE {
                    self.omitted = self.omitted.saturating_add(1);
                    return;
                }
                self.active.insert(
                    id,
                    Live {
                        action: Action {
                            id,
                            parent,
                            flow,
                            instance,
                            plugin: plugin.to_string(),
                            operation: operation.to_string(),
                            track: track.into(),
                            at_ms: self.at(at),
                            budget_us: micros(budget),
                            elapsed_us: 0,
                            queued_us: 0,
                            running: false,
                            overdue: false,
                            outcome: None,
                            stages: Vec::new(),
                            calls: Vec::new(),
                        },
                        queued: at,
                        terminal_lost,
                        published: false,
                    },
                );
            }
            Event::Started { id, at } => {
                if let Some(live) = self.active.get_mut(&id) {
                    live.observe(at);
                    live.action.running = true;
                }
            }
            Event::Stage { id, name, at } => {
                if let Some(live) = self.active.get_mut(&id) {
                    if live.action.stages.len() == MAX_STAGES {
                        live.action.stages.remove(0);
                    }
                    live.action.stages.push(Stage {
                        name: name.into(),
                        elapsed_us: micros(at.saturating_duration_since(live.queued)),
                    });
                }
            }
            Event::Finished { id, outcome, at } => self.finish(id, outcome.into(), at),
            Event::Warning { action, notice, at } => {
                self.warning(action, notice.into(), self.at(at))
            }
            Event::WorkerStage {
                instance,
                plugin,
                name,
                at,
            } => {
                self.stages.retain(|stage| stage.instance != instance);
                if self.stages.len() == 32 {
                    self.stages.pop_front();
                }
                self.stages.push_back(WorkerStage {
                    instance,
                    plugin: plugin.to_string(),
                    name,
                    at_ms: self.at(at),
                });
            }
        }
    }

    fn finish(&mut self, id: u64, state: State, now: Instant) {
        let Some(mut live) = self.active.remove(&id) else {
            return;
        };
        live.observe(now);
        live.action.outcome = Some(state);
        let timing = match live.action.track {
            Kind::Input => &mut self.window.input,
            Kind::Video => &mut self.window.video,
            Kind::Plugin => &mut self.window.plugin,
        };
        timing.observed += 1;
        match state {
            State::Completed => timing.completed += 1,
            State::Failed | State::TimedOut => timing.failed += 1,
            State::Interrupted | State::ObservationLost => timing.interrupted += 1,
            State::Discarded => timing.discarded += 1,
            State::Replaced => timing.replaced += 1,
            _ => {}
        }
        timing.over_budget += u64::from(live.action.overdue);
        timing.max_us = timing.max_us.max(live.action.elapsed_us);
        if live.action.track == Kind::Plugin
            && live.action.running
            && let Some(flow) = live.action.flow
        {
            self.attach_call(flow, &live.action);
        }
        if live.published
            || matches!(state, State::Failed | State::TimedOut | State::Interrupted)
            || (live.action.overdue && !matches!(state, State::Busy | State::Idle))
        {
            self.record_slow(live.action);
        }
    }

    fn attach_call(&mut self, flow: u64, action: &Action) {
        let calls = if let Some(live) = self.active.get_mut(&flow) {
            &mut live.action.calls
        } else {
            let Some(calls) = self
                .incidents
                .iter_mut()
                .rev()
                .find_map(|incident| match incident {
                    Incident::Slow { run, action, .. } if run == &self.run && action.id == flow => {
                        Some(&mut action.calls)
                    }
                    _ => None,
                })
            else {
                return;
            };
            self.changed = true;
            calls
        };
        let running_us = action.elapsed_us.saturating_sub(action.queued_us);
        let position = calls.partition_point(|existing| existing.running_us > running_us);
        if position < MAX_FLOW_CALLS {
            calls.insert(
                position,
                ProviderCall {
                    plugin: action.plugin.clone(),
                    operation: action.operation.clone(),
                    queued_us: action.queued_us,
                    running_us,
                },
            );
            calls.truncate(MAX_FLOW_CALLS);
        }
    }

    fn tick(&mut self, now: Instant) {
        let mut slow = Vec::new();
        let mut lost = Vec::new();
        for (&id, live) in &mut self.active {
            if live.terminal_lost.load(Ordering::Acquire) {
                lost.push(id);
                continue;
            }
            live.observe(now);
            if live.action.overdue && !live.published {
                live.published = true;
                slow.push(live.action.clone());
            }
        }
        for action in slow {
            self.record_slow(action);
        }
        for id in lost {
            self.finish(id, State::ObservationLost, now);
        }
        for incident in &mut self.incidents {
            if let Incident::Slow {
                run,
                action,
                last_ms,
                ..
            } = incident
                && run == &self.run
                && action.outcome.is_none()
                && let Some(live) = self.active.get(&action.id)
                && live.action.elapsed_us.saturating_sub(action.elapsed_us) >= 1_000_000
            {
                *action = live.action.clone();
                *last_ms = action.at_ms.saturating_add(action.elapsed_us / 1000);
                self.changed = true;
            }
        }
        let now_ms = self.at(now);
        if now_ms.saturating_sub(self.window.at_ms) >= millis(WINDOW) {
            self.windows.push_back(std::mem::replace(
                &mut self.window,
                Window {
                    at_ms: now_ms,
                    ..Window::default()
                },
            ));
            if self.windows.len() >= WINDOW_COUNT {
                self.windows.pop_front();
            }
        }
    }

    fn record_slow(&mut self, mut action: Action) {
        self.incidents.retain(|item| {
            !matches!(item, Incident::Slow {
            run, action: previous, ..
        } if run == &self.run && previous.id == action.id)
        });
        let last_ms = action.at_ms.saturating_add(action.elapsed_us / 1000);
        let mut first_ms = action.at_ms;
        let mut count: u64 = 1;
        if action.track != Kind::Plugin && action.outcome.is_some() {
            let stage = longest_step(&action);
            let similar = self.incidents.iter().rposition(|item| {
                matches!(item, Incident::Slow {
                run, action: previous, last_ms: last, ..
            } if run == &self.run && previous.track == action.track
                && previous.instance == action.instance && previous.operation == action.operation
                && previous.outcome == action.outcome && last_ms.saturating_sub(*last) <= 2_000
                && longest_step(previous) == stage)
            });
            if let Some(Incident::Slow {
                action: worst,
                count: seen,
                first_ms: first,
                ..
            }) = similar.and_then(|index| self.incidents.remove(index))
            {
                first_ms = first.min(first_ms);
                count = seen.saturating_add(1);
                if worst.elapsed_us > action.elapsed_us {
                    action = worst;
                }
            }
        }
        self.incidents.push_back(Incident::Slow {
            run: self.run.clone(),
            action,
            count,
            first_ms,
            last_ms,
        });
        self.trim();
        self.changed = true;
    }

    fn warning(&mut self, action_id: Option<u64>, warning: Warning, at_ms: u64) {
        let previous = self.incidents.iter().rposition(|item| {
            matches!(item, Incident::Warning {
            run, warning: previous, last_ms, ..
        } if run == &self.run && previous == &warning && at_ms.saturating_sub(*last_ms) <= 30_000)
        });
        let (first_ms, count) = match previous.and_then(|index| self.incidents.remove(index)) {
            Some(Incident::Warning {
                first_ms, count, ..
            }) => (first_ms, count.saturating_add(1)),
            _ => (at_ms, 1),
        };
        self.incidents.push_back(Incident::Warning {
            run: self.run.clone(),
            warning,
            action_id,
            first_ms,
            last_ms: at_ms,
            count,
        });
        self.trim();
        self.changed = true;
    }

    fn trim(&mut self) {
        let mut warnings = 0;
        let mut slow = 0;
        for index in (0..self.incidents.len()).rev() {
            let (count, limit) = match self.incidents[index] {
                Incident::Warning { .. } => (&mut warnings, MAX_WARNINGS),
                Incident::Slow { .. } => (&mut slow, MAX_SLOW),
            };
            *count += 1;
            if *count > limit {
                self.incidents.remove(index);
            }
        }
    }
}

fn longest_step(action: &Action) -> Option<&str> {
    let mut previous: u64 = 0;
    action
        .stages
        .iter()
        .map(|stage| {
            let elapsed = stage.elapsed_us.saturating_sub(previous);
            previous = stage.elapsed_us;
            (elapsed, stage.name.as_str())
        })
        .max_by_key(|(elapsed, _)| *elapsed)
        .map(|(_, name)| name)
}

fn micros(duration: Duration) -> u64 {
    duration.as_micros().try_into().unwrap_or(u64::MAX)
}

fn millis(duration: Duration) -> u64 {
    duration.as_millis().try_into().unwrap_or(u64::MAX)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::{fs, sync::mpsc, thread};
    use vibeshine::stream_layers::InputLayer;
    use vibeshine_sdk::{
        logging::{FailureAction, Logger},
        outcome::Decision,
        stream::{InputEvent, InputHooks, InputProvider, ProviderResult},
    };

    fn await_snapshot(
        diagnostics: &Diagnostics,
        predicate: impl Fn(&Snapshot) -> bool,
    ) -> Arc<Snapshot> {
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let snapshot = diagnostics.snapshot();
            if predicate(&snapshot) {
                return snapshot;
            }
            assert!(
                Instant::now() < deadline,
                "{}",
                serde_json::to_string(&*snapshot).unwrap()
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn a_live_worker_reports_its_queue_hook_warning_and_recovery() {
        struct Device {
            entered: mpsc::Sender<()>,
            release: Option<mpsc::Receiver<()>>,
            applied: mpsc::Sender<InputEvent>,
        }

        impl InputProvider for Device {
            fn apply(&mut self, event: InputEvent, decision: &mut Decision) -> ProviderResult<()> {
                if let Some(release) = self.release.take() {
                    trace::stage("device.wait");
                    self.entered.send(()).unwrap();
                    release.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                self.applied.send(event).unwrap();
                decision.fulfill(());
                Ok(())
            }
        }

        let path =
            std::env::temp_dir().join(format!("vibeshine-diagnostics-{}", std::process::id()));
        let diagnostics = Diagnostics::start(&path).unwrap();
        let (entered, stall) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let (applied, received) = mpsc::channel();
        let logger = Logger::with_diagnostics(|_| Err(io::ErrorKind::BrokenPipe.into()))
            .with_owner("fixture.input");
        let layer = InputLayer::start_with_context(logger, move |_| {
            let device = Device {
                entered,
                release: Some(blocked),
                applied,
            };
            let mut hooks = InputHooks::default();
            let logger = Logger::with_diagnostics(|_| Ok(())).with_owner("fixture.hook");
            hooks.push_named("fixture.hook", move |event, next, _| {
                if matches!(event, InputEvent::PointerMove { .. }) {
                    let _ = logger.record_warning(
                        vibeshine_sdk::logging::Warning::new(
                            "Fixture warning",
                            "A simulated device is waiting",
                            "Input remains queued",
                        )
                        .for_operation("input.apply", FailureAction::Degrade)
                        .with_audit_id(17),
                    );
                }
                next.call(event)
            });
            Ok(hooks.wrap(device))
        })
        .unwrap();

        let event = InputEvent::PointerMove { dx: 3, dy: 8 };
        let trace = trace::Trace::bind("fixture.control");
        let flow = trace.queue("fixture.delivery", Track::Input, Duration::from_millis(8));
        let first = {
            let _scope = flow.enter();
            layer.submit(event).unwrap()
        };
        stall.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = layer.submit(event).unwrap();
        let running = await_snapshot(&diagnostics, |snapshot| {
            snapshot.active.iter().any(|row| {
                row.plugin == "fixture.input"
                    && row.operation == "input.apply"
                    && row.running
                    && row.overdue
            }) && snapshot.active.iter().any(|row| {
                row.plugin == "fixture.input"
                    && row.operation == "input.apply"
                    && !row.running
                    && row.overdue
            })
        });
        let parent = running
            .active
            .iter()
            .find(|row| {
                row.plugin == "fixture.input" && row.operation == "input.apply" && row.running
            })
            .unwrap();
        let hook = running
            .active
            .iter()
            .find(|row| row.plugin == "fixture.hook")
            .unwrap();
        assert_eq!(hook.parent, Some(parent.id));
        let provider = running
            .active
            .iter()
            .find(|row| row.operation == "provider.call" && row.parent == Some(hook.id))
            .unwrap();
        assert_eq!(provider.plugin, "fixture.input");
        assert!(
            provider
                .stages
                .iter()
                .any(|stage| stage.name == "device.wait")
        );
        assert!(running.incidents.iter().any(|row| matches!(row,
            Incident::Warning { warning, action_id, .. } if warning.audit_id == Some(17)
                && *action_id == Some(hook.id))));
        assert!(first.try_wait().is_none());
        assert!(second.try_wait().is_none());
        release.send(()).unwrap();
        first.wait().unwrap();
        flow.finish(Outcome::Completed);
        second.wait().unwrap();
        assert_eq!(
            received.recv_timeout(Duration::from_secs(1)).unwrap(),
            event
        );
        assert_eq!(
            received.recv_timeout(Duration::from_secs(1)).unwrap(),
            event
        );

        let recovered = await_snapshot(&diagnostics, |snapshot| {
            snapshot.incidents.iter().any(|row| {
                matches!(row, Incident::Slow { action, .. } if action.id == parent.id
                && action.outcome == Some(State::Completed))
            })
        });
        assert!(!recovered.active.iter().any(|entry| entry.id == parent.id));
        assert!(recovered.incidents.iter().any(|row| matches!(row,
            Incident::Warning { warning, count: 2, .. } if warning.audit_id == Some(17))));
        await_snapshot(&diagnostics, |snapshot| {
            snapshot.incidents.iter().any(|row| {
                matches!(row, Incident::Slow { action, .. } if action.track == Kind::Input
                && action.calls.iter().any(|call| call.plugin == "fixture.input"
                    && call.operation == "provider.call"))
            })
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        let dir = path.join("diagnostics");
        while !journal::contains(&dir, parent.id) {
            assert!(
                Instant::now() < deadline,
                "completed incident did not reach the journal"
            );
            thread::sleep(Duration::from_millis(25));
        }
        drop(layer);
        let _ = fs::remove_dir_all(path);
    }

    #[test]
    fn restart_retains_an_unresolved_call_at_its_last_observed_age() {
        let at = Instant::now();
        let mut previous = Collector::new(at, 1, "previous".into());
        previous.record(Event::Queued {
            id: 1,
            parent: None,
            flow: None,
            instance: 2,
            plugin: Arc::from("fixture"),
            operation: Arc::from("fixture.blocked"),
            track: Track::Plugin,
            budget: Duration::from_millis(10),
            at,
            terminal_lost: Arc::new(AtomicBool::new(false)),
        });
        previous.record(Event::Started { id: 1, at });
        previous.tick(at + Duration::from_millis(1100));
        let mut restarted = Collector::new(at, 2, "next".into());
        restarted.restore(previous.incidents);
        assert!(restarted.active.is_empty());
        assert!(
            matches!(restarted.incidents.back(), Some(Incident::Slow { action, run, .. })
            if run == "previous" && action.elapsed_us == 1_100_000
                && action.outcome == Some(State::LastObservedRunning))
        );
    }

    #[test]
    fn a_lost_terminal_event_does_not_leave_an_action_running() {
        let now = Instant::now();
        let mut collector = Collector::new(now, 1, "test".into());
        collector.record(Event::Queued {
            id: 1,
            parent: None,
            flow: None,
            instance: 2,
            plugin: Arc::from("fixture"),
            operation: Arc::from("fixture.call"),
            track: Track::Plugin,
            budget: Duration::from_millis(10),
            at: now,
            terminal_lost: Arc::new(AtomicBool::new(true)),
        });
        collector.tick(now + Duration::from_secs(1));
        assert!(collector.active.is_empty());
        assert!(
            matches!(collector.incidents.back(), Some(Incident::Slow { action, .. })
            if action.outcome == Some(State::ObservationLost))
        );
    }
}
