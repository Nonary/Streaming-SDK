//! Protocol-independent host selection, viewer requirements and session I/O.
//! The linked GameStream plugin and the public C adapter implement these roles.
use super::*;
use crate::{Catalog, Discovery, HostStatus};
use crate::{
    desktop::{Link, Live},
    local_audio::{Format, Output},
    plugins::{native::protocol, packaged::Preferences},
    video::{Mode, Profile},
};
use std::sync::mpsc::{self, Receiver, SyncSender};

pub(crate) trait HostProvider {
    fn discover(&self) -> Result<Discovery>;
    fn status(&self, address: &str) -> Result<HostStatus>;
    fn pair_host(&self, address: &str, show_pin: &dyn Fn(&str)) -> Result<()>;
    fn catalog(&self, address: &str) -> Result<Catalog>;
    fn cover(&self, address: &str, id: &str, identity_hex: &str) -> Result<Vec<u8>>;
    fn quit(&self, address: &str, id: &str, identity_hex: &str) -> Result<()>;
    fn command(&mut self, args: &[&str]) -> Result<()>;
    fn authorize(
        self: Box<Self>,
        address: &str,
        app: &str,
        options: &mut Options,
        preferences: &mut Preferences,
    ) -> Result<Box<dyn SessionProvider>>;
}

pub(crate) trait SessionProvider: Send {
    fn negotiate(&mut self, options: &mut Options) -> Result<Plan>;
    fn open_outputs(
        &mut self,
        _: &Options,
        _: Arc<crate::viewer::Viewer>,
    ) -> Option<Box<dyn Outputs>> {
        None
    }
    fn desktop(&self, allow_input: bool) -> Link;
    fn run(self: Box<Self>, io: StreamIo<'_>) -> Result<()>;
}

pub(crate) trait Outputs {
    fn host_fallback(&self) -> bool;
    fn update(&mut self, muted: bool, elapsed: Option<Duration>);
}

#[derive(Default)]
pub(crate) struct Plan {
    pub video: Option<Mode>,
    pub resume: bool,
    #[cfg(sdl_controllers)]
    pub attributes: Option<crate::input::AttributeSize>,
    pub interrupt: Option<fn()>,
    pub stage: Option<fn(&mut i32)>,
}

pub(crate) fn select(prefs: &mut Preferences) -> Result<Box<dyn HostProvider>> {
    Ok(protocol::select(prefs)?.unwrap_or_else(|| Box::new(gamestream::Host)))
}

pub(crate) fn host_operation(name: &str) -> bool {
    crate::plugins::sdk_worker::host::known_command(name)
}

pub(crate) fn command(args: &[&str]) -> Result<()> {
    select(&mut crate::plugins::preferences())?.command(args)
}

// The selected protocol supplies bytes. The SDL device remains on the
// viewer thread. A selected native output can instead take the data view
// directly on the session worker without this extra copy.
pub(crate) type Sound = SyncSender<(Format, Vec<i16>)>;
pub(super) struct Playout {
    queue: Receiver<(Format, Vec<i16>)>,
    device: Option<(Format, Box<dyn Output>)>,
}
pub(super) fn sound() -> (Sound, Playout) {
    let (tx, queue) = mpsc::sync_channel(8);
    (
        tx,
        Playout {
            queue,
            device: None,
        },
    )
}
impl Playout {
    pub(super) fn drain(&mut self, muted: bool) -> Result<()> {
        if muted && let Some((_, device)) = self.device.as_mut() {
            device.clear();
        }
        for (format, mut pcm) in self.queue.try_iter().take(8) {
            if muted {
                continue;
            }
            if self.device.as_ref().is_none_or(|(f, _)| *f != format) {
                self.device.take();
                self.device = Some((format, crate::local_audio::sdl_output(format)?));
            }
            format.process(&mut pcm);
            self.device.as_mut().unwrap().1.submit(&pcm)?;
        }
        Ok(())
    }
}

pub(crate) struct StreamIo<'a> {
    pub cancellation: &'a Cancellation,
    pub progress: &'a ConnectionProgress,
    pub desktop: &'a Link,
    pub pad: crate::input::Intent,
    pub pads: crate::input::LaunchPads,
    #[cfg(sdl_controllers)]
    pub pad_feed: crate::input::PadFeed,
    pub launcher_plugins: Option<&'a [crate::plugins::ActivePlugin]>,
    pub sound: Sound,
    pub video: Option<Profile>,
}

impl StreamIo<'_> {
    pub fn connected(&self) -> Result<Live> {
        let capture = self.desktop.open();
        if let Some(active) = self.launcher_plugins {
            println!("ui-plugins {}", serde_json::to_string(active)?);
        }
        *self.progress.started.lock().expect("start lock") = Some(Instant::now());
        if self.video.is_none() || !super::defer_viewer(self.launcher_plugins.is_some()) {
            println!("live media connection started");
        }
        Ok(capture)
    }

    pub fn discontinuity(&self) {
        if let Some(q) = INGRESS.lock().expect("queue lock").as_mut() {
            q.break_chain();
            self.progress.request_idr.store(true, Ordering::Release);
        }
    }

    // Both transports enter the same queue. Validate the reservation before
    // copying borrowed data. Native packet assembly stays in the producer.
    pub fn ingest(
        len: usize,
        independent: bool,
        packets: usize,
        unit: impl FnOnce() -> Option<AccessUnit>,
    ) -> bool {
        let Ok(mut guard) = INGRESS.lock() else {
            return false;
        };
        let Some(q) = guard.as_mut() else {
            return false;
        };
        if !q.accepts_live(len, independent, packets) {
            q.observe();
            wire::discontinuity();
            return false;
        }
        let Some(unit) = unit() else {
            q.break_chain();
            q.observe();
            wire::discontinuity();
            return false;
        };
        wire::arrival(
            unit.sequence,
            unit.rtp,
            unit.idr,
            unit.receive_us,
            unit.reassembled_us,
            &unit.data,
        );
        q.push(unit);
        q.observe();
        drop(guard);
        #[cfg(linux_pyrowave)]
        decode_window::SUCCESSOR.arrived();
        VIDEO_AVAILABLE.notify_one();
        true
    }
}

// Exercise the production queue and focus-owned feedback slot without
// starting a decoder, creating a window or touching a controller.
#[cfg(all(test, any(target_os = "linux", all(windows, target_env = "gnu"))))]
pub(crate) fn check_ingress(pump: impl FnOnce(&StreamIo<'_>) -> i32) {
    let _guard = super::tests::TRANSPORT.lock().unwrap();
    let cancellation = Cancellation::default();
    let progress = ConnectionProgress::default();
    let link = Link::new(|_| false, || false, true);
    let _live = link.open();
    let io = StreamIo {
        cancellation: &cancellation,
        progress: &progress,
        desktop: &link,
        video: Some(Profile(0x10000, false)),
        sound: sound().0,
        pad: Default::default(),
        pads: Default::default(),
        #[cfg(sdl_controllers)]
        pad_feed: Default::default(),
        launcher_plugins: None,
    };
    *INGRESS.lock().unwrap() = Some(Queue::default());
    let status = pump(&io);
    let mut queue = INGRESS.lock().unwrap().take().unwrap();
    assert_eq!(status, 1);
    assert!(progress.request_idr.load(Ordering::Acquire));
    let pulse = link.take_feedback().unwrap().1;
    assert_eq!((pulse.low, pulse.high, pulse.duration_ms), (500, 81, 20));
    let (generation, legacy) = queue.pop().unwrap();
    assert_eq!((generation, legacy.sequence, legacy.rtp), (1, 3, 270));
    assert_eq!(legacy.data, [5, 0, 8, 0, 13, 0, 21, 255]);
    let (_, detailed) = queue.pop().unwrap();
    assert_eq!(
        (detailed.sequence, detailed.rtp, detailed.source_us),
        (4, 61000, 4123)
    );
    assert_eq!(
        (detailed.capture_host_us, detailed.critical_packets),
        (77, 1)
    );
    assert_eq!(detailed.data, legacy.data);
    assert_eq!(detailed.pyro_packets.len(), 2);
    assert_eq!(detailed.pyro_packets[1].size, 3);
    assert_eq!(detailed.pyro_packets[1].flags, 1);
    assert!(queue.empty());
}

// Sessions with no picture need neither a window nor a first-video timer.
pub(crate) fn without_video(
    session: Box<dyn SessionProvider>,
    plan: &Plan,
    signal: &AtomicBool,
    options: &Options,
) -> Result<()> {
    let cancellation = Cancellation::default();
    let progress = ConnectionProgress::default();
    let desktop = session.desktop(!options.no_input);
    let (sound, mut output) = sound();
    let io = StreamIo {
        cancellation: &cancellation,
        progress: &progress,
        desktop: &desktop,
        video: None,
        sound,
        pad: Default::default(),
        pads: Default::default(),
        #[cfg(sdl_controllers)]
        pad_feed: Default::default(),
        launcher_plugins: options.launcher_handoff.then_some(&options.managed_plugins),
    };
    thread::scope(|scope| {
        let worker = scope.spawn(move || session.run(io));
        let start = Instant::now();
        let result = loop {
            if let Err(e) = output.drain(false) {
                break Err(e);
            }
            if signal.load(Ordering::Acquire) || worker.is_finished() {
                break Ok(());
            }
            if start.elapsed() >= START_BUDGET && progress.started.lock().unwrap().is_none() {
                break Err("session startup deadline exceeded".into());
            }
            thread::sleep(POLL);
        };
        cancellation.stop();
        if let Some(interrupt) = plan.interrupt {
            interrupt();
        }
        let ended = worker.join().map_err(|_| "session worker panicked")?;
        result?;
        ended
    })
}
