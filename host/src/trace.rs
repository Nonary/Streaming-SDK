//! Optional diagnostics. Timing records carry labels and outcomes, never operation payloads.
use std::cell::RefCell;
use std::sync::{
    Arc, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, SyncSender},
};
use std::time::{Duration, Instant};

static RECORDER: OnceLock<Recorder> = OnceLock::new();
thread_local! {
    static CURRENT: RefCell<Option<Context>> = const { RefCell::new(None) };
}

struct Recorder {
    sender: SyncSender<Event>,
    next_id: AtomicU64,
    dropped: Arc<AtomicU64>,
}

impl Recorder {
    fn id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn send(&self, event: Event) -> bool {
        if self.sender.try_send(event).is_ok() {
            return true;
        }
        self.dropped.fetch_add(1, Ordering::Relaxed);
        false
    }
}

#[doc(hidden)]
pub fn install(capacity: usize) -> Option<(Receiver<Event>, Arc<AtomicU64>)> {
    let (sender, receiver) = mpsc::sync_channel(capacity);
    let dropped = Arc::new(AtomicU64::new(0));
    RECORDER
        .set(Recorder {
            sender,
            next_id: AtomicU64::new(1),
            dropped: dropped.clone(),
        })
        .ok()?;
    Some((receiver, dropped))
}

/// A host-bound plugin instance. Bind once when constructing the adapter.
#[derive(Clone, Default)]
pub struct Trace(Option<Identity>);

#[derive(Clone)]
struct Identity {
    recorder: &'static Recorder,
    plugin: Arc<str>,
    instance: u64,
}

#[derive(Clone)]
struct Context {
    identity: Identity,
    action: u64,
    flow: Option<u64>,
    outcome: Outcome,
}

#[doc(hidden)]
#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Track {
    Plugin,
    Input,
    Video,
}

#[doc(hidden)]
#[derive(Clone, Copy)]
pub enum Outcome {
    Completed,
    Failed,
    Idle,
    Interrupted,
    TimedOut,
    Discarded,
    Replaced,
    Busy,
}

#[doc(hidden)]
pub struct Notice {
    pub plugin: Arc<str>,
    pub level: String,
    pub message: String,
    pub operation: Option<String>,
    pub reason: Option<String>,
    pub outcome: Option<String>,
    pub audit_id: Option<u64>,
}

#[doc(hidden)]
pub enum Event {
    Queued {
        id: u64,
        parent: Option<u64>,
        flow: Option<u64>,
        instance: u64,
        plugin: Arc<str>,
        operation: Arc<str>,
        track: Track,
        budget: Duration,
        at: Instant,
        terminal_lost: Arc<AtomicBool>,
    },
    Started {
        id: u64,
        at: Instant,
    },
    Stage {
        id: u64,
        name: &'static str,
        at: Instant,
    },
    WorkerStage {
        instance: u64,
        plugin: Arc<str>,
        name: String,
        at: Instant,
    },
    Finished {
        id: u64,
        outcome: Outcome,
        at: Instant,
    },
    Warning {
        action: Option<u64>,
        notice: Notice,
        at: Instant,
    },
}

impl Trace {
    pub fn bind(plugin: &str) -> Self {
        Self(RECORDER.get().map(|recorder| Identity {
            recorder,
            plugin: Arc::from(plugin),
            instance: recorder.id(),
        }))
    }

    pub fn action(&self, operation: &str, budget: Duration) -> Activity {
        self.queue(operation, Track::Plugin, budget)
    }

    #[doc(hidden)]
    pub fn queue(&self, operation: &str, track: Track, budget: Duration) -> Activity {
        self.queue_at(operation, track, budget, Instant::now())
    }

    #[doc(hidden)]
    pub fn enabled(&self) -> bool {
        self.0.is_some()
    }

    #[doc(hidden)]
    pub fn queue_at(
        &self,
        operation: &str,
        track: Track,
        budget: Duration,
        at: Instant,
    ) -> Activity {
        let Some(identity) = self.0.clone() else {
            return Activity(None);
        };
        let id = identity.recorder.id();
        let (parent, inherited_flow) = CURRENT.with_borrow(|current| {
            current
                .as_ref()
                .map_or((None, None), |context| (Some(context.action), context.flow))
        });
        let flow = if track == Track::Plugin {
            inherited_flow
        } else {
            Some(id)
        };
        let terminal_lost = Arc::new(AtomicBool::new(false));
        identity.recorder.send(Event::Queued {
            id,
            parent,
            flow,
            instance: identity.instance,
            plugin: identity.plugin.clone(),
            operation: Arc::from(operation),
            track,
            budget,
            at,
            terminal_lost: terminal_lost.clone(),
        });
        Activity(Some((
            Context {
                identity,
                action: id,
                flow,
                outcome: Outcome::Completed,
            },
            terminal_lost,
        )))
    }

    pub(crate) fn hook(&self) -> Activity {
        if self.0.is_some() {
            self.action("hook.call", Duration::from_secs(1))
        } else {
            current_trace().action("hook.call", Duration::from_secs(1))
        }
    }

    #[doc(hidden)]
    pub fn worker_stage(&self, name: Option<String>, omitted: u32) {
        if let Some(identity) = &self.0 {
            if omitted != 0 {
                identity
                    .recorder
                    .dropped
                    .fetch_add(u64::from(omitted), Ordering::Relaxed);
            }
            if let Some(name) = name {
                identity.recorder.send(Event::WorkerStage {
                    instance: identity.instance,
                    plugin: identity.plugin.clone(),
                    name,
                    at: Instant::now(),
                });
            }
        }
    }
}

#[doc(hidden)]
#[derive(Default)]
pub struct Activity(Option<(Context, Arc<AtomicBool>)>);

impl Activity {
    pub fn enter(&self) -> Entered {
        let Some((context, _)) = &self.0 else {
            return Entered(None, std::marker::PhantomData);
        };
        context.identity.recorder.send(Event::Started {
            id: context.action,
            at: Instant::now(),
        });
        self.context()
    }

    pub fn context(&self) -> Entered {
        let previous = self
            .0
            .as_ref()
            .map(|(context, _)| CURRENT.replace(Some(context.clone())));
        Entered(previous, std::marker::PhantomData)
    }

    pub fn mark(&self, name: &'static str) {
        if let Some((context, _)) = &self.0 {
            mark(context, name);
        }
    }

    pub fn finish(mut self, outcome: Outcome) {
        self.complete(outcome);
    }

    pub fn result<T, E>(self, result: &Result<T, E>) {
        self.finish(if result.is_ok() {
            Outcome::Completed
        } else {
            Outcome::Failed
        });
    }

    fn complete(&mut self, outcome: Outcome) {
        if let Some((context, terminal_lost)) = self.0.take() {
            let delivered = context.identity.recorder.send(Event::Finished {
                id: context.action,
                outcome,
                at: Instant::now(),
            });
            if !delivered {
                terminal_lost.store(true, Ordering::Release);
            }
        }
    }
}

impl Drop for Activity {
    fn drop(&mut self) {
        self.complete(Outcome::Interrupted);
    }
}

/// Restores the parent context on the originating thread, including on unwind.
pub struct Entered(Option<Option<Context>>, std::marker::PhantomData<*const ()>);

impl Entered {
    pub fn outcome(&self) -> Outcome {
        if self.0.is_some() {
            return CURRENT.with_borrow(|current| {
                current
                    .as_ref()
                    .map_or(Outcome::Completed, |action| action.outcome)
            });
        }
        Outcome::Completed
    }
}

#[doc(hidden)]
pub fn observe_outcome(outcome: Outcome) {
    CURRENT.with_borrow_mut(|current| {
        if let Some(action) = current {
            action.outcome = outcome;
        }
    });
}

impl Drop for Entered {
    fn drop(&mut self) {
        if let Some(previous) = self.0.take() {
            CURRENT.set(previous);
        }
    }
}

fn mark(context: &Context, name: &'static str) {
    context.identity.recorder.send(Event::Stage {
        id: context.action,
        name,
        at: Instant::now(),
    });
}

pub(crate) fn valid_stage(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

/// Report a named milestone in the current operation. Use static, log-safe stage names.
pub fn stage(name: &'static str) {
    if !valid_stage(name) {
        return;
    }
    let recorded = CURRENT.with_borrow(|current| {
        if let Some(context) = current {
            mark(context, name);
            true
        } else {
            false
        }
    });
    #[cfg(all(any(target_os = "linux", windows), feature = "worker"))]
    if !recorded {
        crate::logging::worker::stage(name);
    }
    #[cfg(not(all(any(target_os = "linux", windows), feature = "worker")))]
    let _ = recorded;
}

pub(crate) fn current_trace() -> Trace {
    Trace(CURRENT.with_borrow(|current| current.as_ref().map(|context| context.identity.clone())))
}

#[doc(hidden)]
pub fn warning(make_notice: impl FnOnce() -> Notice) {
    if let Some(recorder) = RECORDER.get() {
        let notice = make_notice();
        let action = CURRENT.with_borrow(|current| {
            current
                .as_ref()
                .filter(|context| context.identity.plugin == notice.plugin)
                .map(|context| context.action)
        });
        recorder.send(Event::Warning {
            action,
            notice,
            at: Instant::now(),
        });
    }
}

pub(crate) fn diagnostic(plugin: &Arc<str>, event: &crate::logging::Diagnostic) {
    use crate::logging::{Diagnostic, Level};
    if matches!(event, Diagnostic::Log(record)
        if !matches!(record.level, Level::Warn | Level::Error | Level::Fatal))
    {
        return;
    }
    warning(|| match event {
        Diagnostic::Warning(warning) => Notice {
            plugin: plugin.clone(),
            level: "warn".into(),
            message: warning.warning.clone(),
            operation: Some(warning.operation.clone()),
            reason: Some(warning.reason.clone()),
            outcome: Some(warning.outcome.clone()),
            audit_id: warning.audit_id,
        },
        Diagnostic::Failure(failure) => Notice {
            plugin: plugin.clone(),
            level: "error".into(),
            message: failure.operation.clone(),
            operation: Some(failure.operation.clone()),
            reason: Some(failure.reason.clone()),
            outcome: Some(format!("{:?}", failure.action)),
            audit_id: failure.audit_id,
        },
        Diagnostic::Log(record) => Notice {
            plugin: plugin.clone(),
            level: match record.level {
                Level::Warn => "warn",
                Level::Error => "error",
                Level::Fatal => "fatal",
                _ => unreachable!("only warning and failure logs enter diagnostics"),
            }
            .into(),
            message: record.message.clone(),
            operation: None,
            reason: None,
            outcome: None,
            audit_id: None,
        },
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "measure in a release build with this test selected"]
    fn recording_cost_at_stream_cadence() {
        let (events, dropped) = install(8192).unwrap();
        let collector = std::thread::spawn(move || {
            let mut completed = 0;
            while completed < 1240 {
                if matches!(
                    events.recv_timeout(Duration::from_secs(3)).unwrap(),
                    Event::Finished { .. }
                ) {
                    completed += 1;
                }
            }
        });

        std::thread::scope(|scope| {
            let measure = |track, rate| {
                let trace = Trace::bind("trace-benchmark");
                let cadence = Duration::from_secs(1) / rate;
                let start = Instant::now();
                let mut samples = Vec::with_capacity((rate * 2) as usize);
                for index in 0..rate * 2 {
                    std::thread::sleep(
                        (start + cadence * index).saturating_duration_since(Instant::now()),
                    );
                    let began = Instant::now();
                    let flow = trace.queue("sample", track, cadence);
                    let _context = flow.enter();
                    for stage in ["capture", "dispatch", "encode", "ready", "send"] {
                        flow.mark(stage);
                    }
                    flow.finish(Outcome::Completed);
                    samples.push(began.elapsed().as_nanos());
                }
                samples.sort_unstable();
                println!(
                    "{rate} Hz producer: median {} ns, p95 {} ns for 8 records",
                    samples[samples.len() / 2],
                    samples[samples.len() * 95 / 100]
                );
            };
            scope.spawn(move || measure(Track::Video, 120));
            scope.spawn(move || measure(Track::Input, 500));
        });
        collector.join().unwrap();
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
    }
}
