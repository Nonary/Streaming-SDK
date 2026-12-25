//! One connection, matching the lifetime of the pinned common-c transport.
//! No foreign plugin code runs on receive threads or while the mutex is held.
use super::*;
use crate::control::Paired;
use crate::plugins::{
    client_protocol::Protocol,
    native::{
        Instance, Stream,
        extra::LocalFeedback,
        hooks::{Arrival, Counters, Decoded, Event, Presentation, Send as Packet},
    },
    packaged::Selection,
};
use std::sync::{atomic::AtomicU64, mpsc};
mod negotiation;
pub(crate) use negotiation::Plan;
use negotiation::{Answer, Message};

static ACTIVE: Mutex<Option<Active>> = Mutex::new(None);
static ENABLED: AtomicBool = AtomicBool::new(false);
static CONTENTION: AtomicU64 = AtomicU64::new(0);
static METRICS: Mutex<Option<Metrics>> = Mutex::new(None);
static SAMPLING: AtomicBool = AtomicBool::new(false);
#[derive(Default)]
struct Metrics {
    totals: Counters,
    frame: Option<u32>,
    recovered: bool,
    next: Option<u32>,
}
fn measure(update: impl FnOnce(&mut Metrics)) {
    if SAMPLING.load(Ordering::Relaxed)
        && let Ok(mut slot) = METRICS.lock()
        && let Some(m) = slot.as_mut()
    {
        update(m)
    }
}
fn snapshot() -> Counters {
    METRICS
        .lock()
        .ok()
        .and_then(|s| s.as_ref().map(|m| m.totals))
        .unwrap_or_default()
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn m7_count(kind: u32, value: u32) {
    measure(|m| {
        let t = &mut m.totals;
        match kind {
            0 => {
                t.wire_bytes += u64::from(value);
                t.datagrams += 1;
            }
            1 => t.invalid += 1,
            2 => t.late += 1,
            3 => t.reordered += 1,
            4 => t.duplicates += 1,
            5 => t.idr_requests += 1,
            6 => t.rfi_requests += 1,
            _ => (),
        }
    })
}
pub fn ingress(depth: usize, dropped: u64) {
    measure(|m| {
        m.totals.queue_depth = depth as u64;
        m.totals.queue_drops = dropped;
    })
}
pub fn skipped() {
    measure(|m| m.totals.skipped += 1)
}
pub fn decode_error() {
    measure(|m| m.totals.decode_errors += 1)
}

static RTT: AtomicU64 = AtomicU64::new(0);
struct Active {
    listeners: Vec<Listener>,
    server: serde_json::Value,
    local_feedback: Option<(Instant, LocalFeedback)>,
    plan: Plan,
    answer: Answer,
}
/// One hook's queue. A slow hook only loses its own events.
struct Listener {
    owners: u16,
    samples: bool,
    units: bool,
    queued: Arc<AtomicU64>,
    inbox: Arc<AtomicU64>,
    tx: mpsc::SyncSender<Event>,
    dropped: Arc<AtomicU64>,
}
impl Active {
    fn sample(&self, event: Event) {
        for l in self.listeners.iter().filter(|l| l.samples) {
            l.emit(event.clone());
        }
    }
}
impl Listener {
    fn emit(&self, e: Event) {
        // Reserve capacity for inbound control even if the sample queue fills.
        let (depth, limit) = if matches!(e, Event::Message(..)) {
            (&self.inbox, 16)
        } else {
            (&self.queued, 8)
        };
        if depth.fetch_add(1, Ordering::Relaxed) >= limit || self.tx.try_send(e).is_err() {
            depth.fetch_sub(1, Ordering::Relaxed);
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}
fn post(deliver: impl FnOnce(&Active)) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let Ok(guard) = ACTIVE.try_lock() else {
        discontinuity();
        return;
    };
    if let Some(active) = guard.as_ref() {
        deliver(active)
    }
}

unsafe extern "C" {
    pub(crate) fn ml_frame_clock() -> u64;
}
#[derive(Default)]
pub(super) struct Negotiated {
    pub flags: u32,
    pub fields: Vec<(String, i32)>,
    pub max_h264_level: u32,
    pub capture_conflict: bool,
}
pub(super) fn describe(sdp: &str, reserved: &[u16], pyro: bool) -> Negotiated {
    if let Ok(mut state) = ACTIVE.lock()
        && let Some(active) = state.as_mut()
    {
        active.answer = active.plan.negotiate(sdp, reserved, pyro, &active.server);
        Negotiated {
            flags: active.answer.flags,
            fields: active.answer.fields.clone(),
            max_h264_level: active.plan.max_h264_level.unwrap_or_default().into(),
            capture_conflict: active.answer.messages.iter().any(|m| reserved.contains(&m.id)),
        }
    } else {
        Negotiated::default()
    }
}
pub(super) fn message(kind: u16, body: &[u8]) {
    post(|a| {
        let Some(m) = a.answer.messages.iter()
            .find(|m| m.id == kind && m.receive && m.accepts(body.len())) else { return };
        for l in a.listeners.iter().filter(|l| m.belongs(l.owners)) {
            l.emit(Event::Message(kind, body.to_vec()));
        }
    });
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn m7_block(
    frame: u32,
    index: u32,
    count: u32,
    data: u32,
    parity: u32,
    got: u32,
    fec: u32,
    outcome: u32,
) {
    measure(|m| {
        let Some(t) = m.totals.outcomes.get_mut(outcome as usize) else {
            return;
        };
        for (sum, n) in t.iter_mut().zip([1, data, parity, got, fec]) {
            *sum += u64::from(n);
        }
        if m.frame != Some(frame) {
            m.frame = Some(frame);
            m.recovered = false;
            if let Some(next) = m.next {
                let skipped = frame.wrapping_sub(next);
                if skipped < (1 << 31) {
                    m.totals.frames_lost += u64::from(skipped);
                }
            }
        }
        // Until the final block arrives, a jump to a newer frame also
        // loses this partially observed frame.
        m.next = Some(frame);
        m.recovered |= outcome == 2;
        if outcome == 0 || index + 1 == count {
            if outcome == 0 {
                m.totals.frames_lost += 1;
            } else {
                m.totals.frames_complete += 1;
                m.totals.frames_recovered += u64::from(m.recovered);
            }
            m.next = Some(frame.wrapping_add(1));
        }
    });
    post(|a| {
        a.sample(Event::Block([
            frame, index, count, data, parity, got, fec, outcome,
        ]))
    })
}
#[unsafe(no_mangle)]
pub(super) extern "C" fn m7_rtt(rtt: u32, var: u32) {
    RTT.store((u64::from(var) << 32) | u64::from(rtt), Ordering::Relaxed)
}
pub fn discontinuity() {
    if ENABLED.load(Ordering::Relaxed) {
        CONTENTION.fetch_add(1, Ordering::Relaxed);
    }
}
pub fn arrival(seq: u32, rtp: u32, idr: bool, first_us: u64, assembled_us: u64, body: &[u8]) {
    measure(|m| m.totals.assembled += 1);
    post(|a| {
        let times = RTT.load(Ordering::Relaxed);
        let arrival = Arrival {
            frame: seq,
            rtp,
            idr: idr.into(),
            bytes: body.len() as u32,
            rtt_ms: times as u32,
            variance_ms: (times >> 32) as u32,
            first_us,
            assembled_us,
        };
        for l in a.listeners.iter().filter(|l| l.samples || l.units) {
            // Skip even the copy when the observer cannot accept a frame.
            if l.queued.load(Ordering::Relaxed) >= 8 {
                l.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            l.emit(Event::Arrival(arrival, if l.units { body.to_vec() } else { Vec::new() }));
        }
    })
}
pub fn decoded(frame: u32, rtp: u32, submitted_us: u64) {
    if !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let output_us = unsafe { ml_frame_clock() };
    measure(|m| {
        m.totals.decoded += 1;
        m.totals.decode_us += output_us.saturating_sub(submitted_us);
    });
    post(|a| {
        a.sample(Event::Decoded(Decoded {
            frame,
            rtp,
            submitted_us,
            output_us,
        }))
    })
}
pub fn submitted(id: u64, tags: [u32; 4], accepted: bool) {
    post(|a| {
        a.sample(Event::Presentation(Presentation {
            id,
            frame: tags[0],
            rtp: tags[1],
            accepted: accepted.into(),
            time_us: unsafe { ml_frame_clock() },
            ..Default::default()
        }))
    })
}
#[unsafe(no_mangle)]
extern "C" fn m7_presentation(
    id: u64,
    time_us: u64,
    observed_us: u64,
    kind: u32,
    present_refresh: u32,
    sync_refresh: u32,
) {
    post(|a| {
        a.sample(Event::Presentation(Presentation {
            id,
            time_us,
            observed_us,
            kind,
            present_refresh,
            sync_refresh,
            ..Default::default()
        }))
    })
}

fn permitted(kind: u32, len: usize, owners: u16) -> Option<Message> {
    ACTIVE
        .lock()
        .ok()?
        .as_ref()?
        .answer
        .messages
        .iter()
        .find(|m| m.send && m.key() == kind && m.accepts(len) && m.belongs(owners))
        .cloned()
}

pub fn audio(clock: crate::plugins::native::hooks::Clock) {
    if clock.rate != 0
        && (1..=unsafe { ml_frame_clock() }).contains(&clock.time_us)
        && let Ok(mut slot) = ACTIVE.lock()
        && let Some(a) = slot.as_mut()
    {
        a.sample(Event::Clock(clock));
    }
}

pub fn offer_feedback(pulse: LocalFeedback) {
    if (1..=250).contains(&pulse.duration_ms)
        && let Ok(mut slot) = ACTIVE.lock()
        && let Some(a) = slot.as_mut()
    {
        a.local_feedback = Some((Instant::now(), pulse));
    }
}

pub fn take_feedback() -> Option<(Instant, LocalFeedback)> {
    ACTIVE.try_lock().ok()?.as_mut()?.local_feedback.take()
}

pub(super) struct Live(Vec<Arc<Cancellation>>);
impl Drop for Live {
    fn drop(&mut self) {
        self.0.iter().for_each(|stop| stop.stop());
    }
}

type Review = mpsc::SyncSender<(Vec<u8>, mpsc::SyncSender<i32>)>;

/// One hook on its own thread. Everything here is private to it, including
/// the cancellation: that tracks only one request in flight.
struct Worker {
    owners: u16,
    stop: Arc<Cancellation>,
    out: mpsc::Receiver<Packet>,
    results: mpsc::Sender<Event>,
    begin: Option<mpsc::SyncSender<Vec<u8>>>,
    done: mpsc::Receiver<()>,
}
#[derive(Default)]
struct Workers(Vec<Worker>);
impl Drop for Workers {
    fn drop(&mut self) {
        for w in &mut self.0 {
            w.stop.stop();
            w.begin.take();
        }
        let deadline = Instant::now() + Duration::from_millis(150);
        for w in &self.0 {
            let _ = w.done.recv_timeout(deadline.saturating_duration_since(Instant::now()));
        }
    }
}

pub(super) struct Session {
    review: Vec<Review>,
    connected: bool,
    workers: Workers,
}
impl Session {
    pub fn start(
        selections: Vec<Selection>,
        mode: crate::video::Mode,
        profile: crate::video::Profile,
        protocol: Arc<Protocol>,
        host: Arc<Paired>,
        app: u32,
        fields: Option<&[u8]>,
    ) -> Result<Self> {
        let plan = protocol.transport().clone();
        let check = protocol.check_prepare();
        if selections.is_empty() && (check || plan.needs_worker()) {
            return Err("transport bindings require a session-hooks provider".into());
        }
        CONTENTION.store(0, Ordering::Relaxed);
        let mut workers = Workers::default();
        let mut review = Vec::new(); // dropped first, so a waiting hook can close
        let mut listeners = Vec::new();
        for selection in selections {
            let id = selection.provider.id().to_owned();
            let share = protocol.share(&id);
            let (tx, rx) = mpsc::sync_channel(24);
            let (send, out) = mpsc::sync_channel(8);
            let (begin, start) = mpsc::sync_channel::<Vec<u8>>(1);
            let (asked, inspect) = mpsc::sync_channel::<(Vec<u8>, mpsc::SyncSender<i32>)>(1);
            let (results, receipts) = mpsc::channel();
            let (ended, done) = mpsc::sync_channel(1);
            let (open, ready) = mpsc::sync_channel(1);
            let listener = Listener {
                owners: share.owners,
                samples: share.plan.samples,
                units: share.plan.units,
                queued: Default::default(),
                inbox: Default::default(),
                tx,
                dropped: Default::default(),
            };
            let stop = Arc::new(Cancellation::default());
            let cancelled = stop.clone();
            let losses = listener.dropped.clone();
            let pending = listener.queued.clone();
            let messages = listener.inbox.clone();
            let owners = share.owners;
            let samples = share.plan.samples;
            let interval = share.plan.poll_interval();
            let poll = !interval.is_zero();
            let capacity = crate::control::routes::proposal_capacity(protocol.routes());
            let (protocol, host) = (protocol.clone(), host.clone());
            thread::Builder::new()
                .name("session-hooks".into())
                .spawn(move || {
                    let mut hook = match Instance::<Stream>::start(selection, mode, profile) {
                        Ok(h) => h,
                        Err(e) => {
                            let _ = open.send(Err(e));
                            return;
                        }
                    };
                    let reviews = share.reviews && hook.can_prepare();
                    if open.send(Ok(reviews)).is_err() {
                        return;
                    }
                    if reviews {
                        let Ok((reply, decision)) = inspect.recv() else {
                            return;
                        };
                        let _ = decision.send(hook.prepare(&reply));
                    }
                    let Ok(context) = start.recv() else { return };
                    hook.connected(&context);
                    let mut buffer = if poll { vec![0; capacity] } else { Vec::new() };
                    let mut last: Option<Instant> = None;
                    let mut missed = 0;
                    while !cancelled.stopped() {
                        let contention = CONTENTION.load(Ordering::Relaxed);
                        hook.gap(losses.swap(0, Ordering::Relaxed) + contention - missed);
                        missed = contention;
                        for receipt in receipts.try_iter() {
                            hook.dispatch(receipt);
                        }
                        if poll && last.is_none_or(|t| t.elapsed() >= interval) {
                            if samples {
                                hook.counters(snapshot);
                            }
                            hook.poll(
                                unsafe { ml_frame_clock() },
                                &mut buffer,
                                &send,
                                |id, len| {
                                    permitted(id, len, owners).is_some_and(|m| {
                                        m.recheck.is_none_or(|(key, values)| {
                                            host.still_advertised(
                                                &protocol, app, &key, &values, &cancelled,
                                            )
                                        })
                                    })
                                },
                                |bytes| {
                                    let call = serde_json::from_slice(bytes)?;
                                    let result =
                                        host.connected_call(&protocol, app, &call, &cancelled)?;
                                    Ok(serde_json::to_vec(&result)?)
                                },
                            );
                            last = Some(Instant::now());
                        }
                        // Avoid adding an arbitrary interval to an Instant.
                        // Service receipts even with infrequent provider polls.
                        let idle = Duration::from_secs(1);
                        let wait =
                            last.map_or(idle, |t| interval.saturating_sub(t.elapsed()).min(idle));
                        match rx.recv_timeout(wait) {
                            Ok(event) => {
                                let depth = if matches!(event, Event::Message(..)) {
                                    &messages
                                } else {
                                    &pending
                                };
                                depth.fetch_sub(1, Ordering::Relaxed);
                                if !cancelled.stopped() {
                                    hook.dispatch(event)
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            Err(_) => (),
                        }
                    }
                    drop(hook);
                    let _ = ended.send(());
                })?;
            workers.0.push(Worker { owners, stop, out, results, begin: Some(begin), done });
            // A hook can check a preparation, so a broken one stops the start.
            let reviews = ready.recv_timeout(Duration::from_secs(2))
                .map_err(|_| "no reply".into())
                .and_then(|opened| opened)
                .map_err(|e| format!("{id} could not start: {e}"))?;
            if reviews {
                review.push(asked);
            }
            listeners.push(listener);
        }
        if check && review.is_empty() {
            return Err("missing prepare callback".into());
        }
        let mut state = ACTIVE.lock().map_err(|_| "transport hooks unavailable")?;
        if state.is_some() {
            return Err("transport hooks already active".into());
        }
        let server = fields
            .and_then(|b| serde_json::from_slice(b).ok())
            .unwrap_or_default();
        let (samples, worker) = (plan.samples, !listeners.is_empty());
        *METRICS.lock().map_err(|_| "counters unavailable")? = samples.then(Metrics::default);
        SAMPLING.store(samples, Ordering::Release);
        *state = Some(Active {
            listeners,
            server,
            local_feedback: None,
            plan,
            answer: Answer::default(),
        });
        RTT.store(0, Ordering::Relaxed);
        ENABLED.store(worker, Ordering::Release);
        Ok(Self { review, connected: false, workers })
    }

    /// 1 to go on, 0 if nothing was prepared. Plugins that disagree abort, so
    /// whatever was prepared is released.
    pub fn review(&mut self, reply: Vec<u8>) -> Result<i32> {
        let mut decision = None;
        for ask in std::mem::take(&mut self.review) {
            let (tx, rx) = mpsc::sync_channel(1);
            ask.send((reply.clone(), tx))?;
            let next = rx.recv_timeout(Duration::from_secs(2))?;
            decision = Some(if decision.is_none_or(|last| last == next) { next } else { -1 });
        }
        decision.ok_or_else(|| "no prepare callback".into())
    }
    pub fn connected(&mut self, mut context: serde_json::Value) -> Result<Live> {
        if std::mem::replace(&mut self.connected, true) {
            return Err("already connected".into());
        }
        if !self.workers.0.is_empty() {
            let active = ACTIVE.lock().map_err(|_| "transport hooks unavailable")?;
            let a = &active.as_ref().ok_or("missing connection")?.answer;
            context["flags"] = a.flags.into();
            context["answer"] = serde_json::to_value(
                a.fields
                    .iter()
                    .cloned()
                    .collect::<std::collections::BTreeMap<_, _>>(),
            )?;
            for w in &mut self.workers.0 {
                context["messages"] = serde_json::json!(
                    a.messages.iter().filter(|m| m.belongs(w.owners)).map(Message::key).collect::<Vec<_>>());
                let begin = w.begin.take().ok_or("already connected")?;
                begin.send(serde_json::to_vec(&context)?)?;
            }
        }
        Ok(Live(self.workers.0.iter().map(|w| w.stop.clone()).collect()))
    }
    pub fn drain(&self) {
        self.drain_with(|kind, data, message| {
            let delivery = if message.unsequenced { 2 } else { message.reliable.into() };
            super::extended::message(kind, data, message.group, delivery)
        });
    }

    fn drain_with(&self, mut send: impl FnMut(u16, &[u8], &Message) -> bool) {
        for w in self.workers.0.iter().filter(|w| !w.stop.stopped()) {
            for packet in w.out.try_iter().take(8) {
                let ok = permitted(packet.kind, packet.body.len(), w.owners)
                    .is_some_and(|m| send(m.id, &packet.body, &m));
                let _ = w.results.send(Event::Sent(packet.tag, ok));
            }
        }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        ENABLED.store(false, Ordering::Release);
        SAMPLING.store(false, Ordering::Release);
        for w in &self.workers.0 {
            w.stop.stop();
        }
        self.review.clear();
        if let Ok(mut state) = ACTIVE.lock() {
            state.take();
        }
        // Workers wait for their hooks to close as they drop.
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[cfg(target_os = "linux")]
    #[test]
    fn packaged_worker_observes_negotiated_connection_and_scoped_reply() -> Result<()> {
        use crate::{
            control::protocol_tests::Peer,
            plugins::{native::extension_fixture, packaged::Slot},
        };
        let _guard = super::super::tests::TRANSPORT.lock().unwrap();
        let tmp = tempfile::tempdir()?;
        let selection = extension_fixture(tmp.path(), Slot::SessionHooks)?;
        // Zero means unknown, and the clock counts from its first use.
        while unsafe { ml_frame_clock() } == 0 {}
        let protocol = Protocol::fixture(br#"{"extensions":{
          "server_fields":["Entry"],"repeated":["Entry"],"list_limits":{"Entry":16},
          "routes":[{"operation":"sample","method":"GET","path":"sample","scope":"connected","write":false,"max_reply":128}],
          "transport":{"max_h264_level":42,"samples":true,"units":true,"poll_ms":2,"channels":[
            {"offer":"x-sample.flags","mask":16,"value":16,"flags":128,"answer":{"x-ml-video.sample":-1},
             "messages":[{"id":24576,"receive":true,"max":2,"exact":true,"reliable":true},
                         {"id":24577,"send":true,"max":2,"exact":true,"reliable":false,"group":7},
                         {"id":24577,"variant":1,"send":true,"max":2,"exact":true,"reliable":true,"group":8},
                         {"id":24579,"send":true,"max":72,"exact":true,"reliable":false,"unsequenced":true}]},
             {"offer":"server.Entry","messages":[{"id":24578,"send":true,"max":1,"group":8,"reliable":true}]}]}
        }}"#,&[]);
        let (peer, host) = Peer::paired()?;
        let mut session = Session::start(
            vec![selection],
            Default::default(),
            crate::video::Profile::H264,
            Arc::new(protocol),
            Arc::new(host),
            42,
            Some(br#"{"fields":{"Entry":["0","1","2","3","4","5","6","7","8"]}}"#),
        )?;
        let sdp = super::super::tests::read_announce(c"7.1.431.-1", &[]);
        assert!(sdp.contains("a=x-ml-video.sample:-1 "), "{sdp}");
        assert!(sdp.contains("a=x-nv-video[0].maxH264Level:42 "));
        assert!(sdp.lines().any(|s| {
            s.strip_prefix("a=x-ml-general.featureFlags:")
                .is_some_and(|n| n.trim().parse::<u32>().unwrap() & 128 != 0)
        }));
        let path = tmp.path().join("events");
        let data = [1, 99];
        message(24576, &data[..1]);
        message(24577, &data[..2]);
        m7_count(0, 1420);
        for i in 1..=6 {
            m7_count(i, 1);
        }
        ingress(3, 2);
        m7_block(42, 0, 1, 6, 2, 5, 1, 2);
        m7_rtt(15, 3);
        arrival(42, 90, true, 20, 22, &data);
        decoded(42, 90, 33);
        submitted(77, [42, 90, 0, 0], true);
        m7_presentation(77, 88, 89, 1, 0, 0);
        let mut report = crate::local_audio::WorkerReport::default();
        report.clock = crate::plugins::native::hooks::Clock {
            position: 240,
            time_us: crate::local_audio::shared_clock(),
            rate: 48000,
            discontinuity: 7,
        };
        report.feedback.duration_ms = 12;
        let mut ipc = Vec::new();
        crate::local_audio::write_report(&mut ipc, report)?;
        crate::local_audio::read_report(&mut ipc.as_slice())?;
        assert!((1..=12).contains(&take_feedback().unwrap().1.duration_ms));
        ipc[16..20].fill(0);
        ipc[30..].fill(0);
        crate::local_audio::read_report(&mut ipc.as_slice())?;
        assert!(take_feedback().is_none());
        for _ in 0..10 {
            m7_block(1, 1, 1, 1, 1, 1, 1, 1);
        }
        // A full sample queue cannot consume a control message reservation.
        message(24576, &data[..2]);
        let live = session.connected(json!({"app":42}))?;
        peer.reply("serverinfo","<hostname>test</hostname><uniqueid>fixture</uniqueid><PairStatus>1</PairStatus><appversion>7.1.0.0</appversion><state>TEST_SERVER_BUSY</state><currentgame>42</currentgame>")?;
        peer.reply("sample", "ok")?;
        let base = "<hostname>test</hostname><uniqueid>fixture</uniqueid><PairStatus>1</PairStatus><appversion>7.1.0.0</appversion><state>TEST_SERVER_BUSY</state><currentgame>42</currentgame>";
        let entries = (0..9)
            .map(|i| format!("<Entry>{i}</Entry>"))
            .collect::<String>();
        peer.reply("serverinfo", &format!("{base}{entries}"))?;
        peer.reply(
            "serverinfo",
            &format!("{base}{}", entries.replace(">8<", ">changed<")),
        )?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            session.drain_with(|id, bytes, reliable| {
                match id {
                    24577 => {
                        assert_eq!(bytes, &[17, 18]);
                        assert_eq!(reliable.group, if reliable.reliable { 8 } else { 7 });
                    }
                    24578 => {
                        assert_eq!(bytes, &[8]);
                        assert!(reliable.reliable && reliable.group == 8);
                    }
                    24579 => {
                        assert_eq!(bytes.len(), 72);
                        assert!(reliable.unsequenced && !reliable.reliable);
                    }
                    _ => panic!("unexpected control message"),
                }
                true
            });
            let events = std::fs::read_to_string(&path)?;
            if events.contains("datagram") && events.contains("clock") {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        drop(live);
        drop(session);
        let events = std::fs::read_to_string(&path)?;
        for event in [
            "open",
            "connected",
            "received",
            "block",
            "gap",
            "totals",
            "unit",
            "decoded",
            "submitted",
            "display",
            "refused",
            "reply",
            "sent",
            "variant",
            "selection",
            "changed",
            "datagram",
            "clock",
            "close",
        ] {
            assert_eq!(
                events.lines().filter(|e| *e == event).count(),
                1,
                "{event}: {events}"
            );
        }
        assert!(!events.contains("invalid"));
        let empty = describe("", &[], false);
        assert_eq!(empty.flags, 0);
        assert_eq!(empty.max_h264_level, 0);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn hooks_share_a_connection_without_sharing_messages_or_delays() -> Result<()> {
        use crate::{control::protocol_tests::Peer, plugins::packaged::Slot};
        let _guard = super::super::tests::TRANSPORT.lock().unwrap();
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let hold = root.join("hold");
        // a and b have protocol files of their own. c came without one. d is
        // like c, but refuses preparations. b hangs in its sample callback.
        std::thread::scope(|scope| {
            for (name, own, other, prepare) in
                [("a", 6000, 6001, 1), ("b", 6001, 6000, 1), ("c", 6001, 6000, 1), ("d", 6001, 6000, 0)]
            {
                let hold = if name == "b" { hold.to_str().unwrap() } else { "" };
                scope.spawn(move || {
                    let id = format!("core.session-hooks.{name}");
                    let binding = json!({"id": id, "name": name, "contract": "session-hooks/1"});
                    std::fs::write(root.join(format!("session-hooks.{name}.json")), binding.to_string()).unwrap();
                    let status = std::process::Command::new("cc")
                        .current_dir(env!("CARGO_MANIFEST_DIR"))
                        .args(["-std=gnu11", "-fPIC", "-Wall", "-Wextra", "-Werror", "-shared", "-Inative"])
                        .arg(format!("-DNAME=\"{name}\""))
                        .arg(format!("-DLOG=\"{}/{name}\"", root.display()))
                        .arg(format!("-DHOLD=\"{hold}\""))
                        .args([format!("-DOWN={own}"), format!("-DOTHER={other}"), format!("-DPREPARE={prepare}")])
                        .args(["native/tests/session_hook.c", "-o"])
                        .arg(root.join(format!("{id}.so")))
                        .status().unwrap();
                    assert!(status.success());
                });
            }
        });
        let message = |id: u16| json!([{"id":id,"max":4,"send":true,"receive":true,"reliable":true}]);
        let mut protocol = Protocol::fixtures(&[
            ("a", json!({"extensions":{"check_prepare":true,
                "routes":[{"operation":"hold","path":"hold","scope":"prepare","method":"GET","write":true,"max_reply":64},
                          {"operation":"free","path":"free","scope":"release","method":"GET","write":true,"max_reply":64}],
                "transport":{"units":true,"poll_ms":2,"channels":[{"offer":"x-a","value":1,"messages":message(6000)}]}}})),
            ("b", json!({"extensions":{"transport":{"samples":true,"poll_ms":2,
                "channels":[{"offer":"x-b","value":1,"messages":message(6001)}]}}})),
        ], &[], &[], &[])?;
        protocol.bind(serde_json::from_value(json!({
            "prepare":{"operation":"hold","write":true}, "release":{"operation":"free","write":true}}))?)?;
        let protocol = Arc::new(protocol);
        let (_peer, host) = Peer::paired()?;
        let host = Arc::new(host);
        let open = |names: &[&str]| {
            let hooks = Slot::SessionHooks.arranged(root, &[])?.plugins.into_iter()
                .filter(|s| names.iter().any(|n| s.provider.id().ends_with(&format!(".{n}")))).collect();
            Session::start(hooks, Default::default(), crate::video::Profile::H264,
                protocol.clone(), host.clone(), 42, None)
        };
        let log = |name: &str| std::fs::read_to_string(root.join(name)).unwrap_or_default();
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let deadline = Instant::now() + Duration::from_millis(1500);
            while !done() {
                assert!(Instant::now() < deadline, "{what}: a={} b={} c={}", log("a"), log("b"), log("c"));
                thread::sleep(Duration::from_millis(2));
            }
        };

        // Disagreement aborts, which releases what the host prepared.
        assert_eq!(open(&["a", "d"])?.review(b"{}".to_vec())?, -1);
        assert_eq!(open(&["d"])?.review(b"{}".to_vec())?, 0);
        assert!(open(&["b"]).err().unwrap().to_string().contains("missing prepare"));
        assert!(ACTIVE.lock().unwrap().is_none());
        for name in ["a", "b", "d"] {
            std::fs::remove_file(root.join(name))?;
        }

        let mut session = open(&["a", "b", "c"])?;
        assert_eq!(session.review(b"{}".to_vec())?, 1);
        describe("a=x-a:1\na=x-b:1", &[], false);
        let live = session.connected(json!({"app":42}))?;
        let mut sent = Vec::new();
        for _ in 0..500 {
            session.drain_with(|id, _, _| { sent.push(id); true });
            if ["a", "b", "c"].iter().all(|n| log(n).contains("own sent")) {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        sent.sort_unstable();
        assert_eq!(sent, [6000, 6000, 6001, 6001]);
        assert!(log("a").contains("other refused") && log("b").contains("other refused"));
        assert!(log("c").contains("other sent"));
        assert!(log("a").contains("\"messages\":[6000]") && log("b").contains("\"messages\":[6001]"));
        assert!(log("c").contains("\"messages\":[6000,6001]"));

        // b now hangs. The other two go on receiving, frame after frame.
        arrival(42, 90, true, 20, 22, &[1, 2]);
        wait("b hangs", &|| log("b").contains("sample"));
        for i in 0..12 {
            arrival(43 + i, 90, false, 20, 22, &[1, 2]);
            wait("units", &|| log("a").matches("unit").count() == i as usize + 2);
        }
        decoded(42, 90, 33);
        super::message(6000, &[1]);
        super::message(6001, &[1]);
        wait("their messages", &|| log("a").contains("got 6000") && log("c").contains("got 6001"));
        assert!(!log("b").contains("got"));
        std::fs::write(&hold, "")?;
        wait("b goes on", &|| log("b").contains("got 6001"));
        // Eight waited in its queue. It lost only its own.
        assert_eq!(log("b").matches("sample").count(), 9);
        drop(live);
        drop(session);
        for name in ["a", "b", "c"] {
            assert!(log(name).ends_with("close\n"), "{}", log(name));
            assert_eq!(log(name).matches("prepare").count(), usize::from(name != "b"));
        }
        assert!(!log("a").contains("got 6001") && !log("a").contains("sample"));
        assert!(!log("a").contains("decoded") && log("c").contains("decoded"));
        assert!(!log("b").contains("got 6000") && !log("b").contains("unit"));
        Ok(())
    }
}
