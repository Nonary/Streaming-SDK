//! Own the extended Sunshine session from OPTIONS until all producers have joined.
//! The caller holds the same exclusive connection lease as the stock provider.
use super::{gamestream, wire};
use crate::{control::Result, plugins::client_protocol::Attribute, video::Profile};
use std::{
    net::SocketAddr,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
mod control;
pub(crate) mod input;
mod media;
mod rtsp;
pub(crate) use input::desktop;

pub(super) struct Start<'a> {
    pub peer: SocketAddr,
    pub sealed: bool,
    pub key: [u8; 16],
    pub iv: [u8; 16],
    pub codecs: u32,
    pub profile: Profile,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: u32,
    pub pace: u32,
    pub link: u32,
    pub legacy: bool,
    pub legacy_offer: bool,
    pub audio: i32,
    pub surround: u32,
    pub attributes: &'a [Attribute],
}
pub(super) fn route(version: &str, profile: Profile, extension: bool) -> bool {
    version
        .split('.')
        .nth(3)
        .and_then(|v| v.parse::<i32>().ok())
        .is_some_and(|n| n < 0)
        && (extension || profile.0 >= 0x10000)
}
static STOP: AtomicBool = AtomicBool::new(false);
static FEATURES: AtomicU32 = AtomicU32::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false);
static LIVE: Mutex<Option<Running>> = Mutex::new(None);
static OUT: Mutex<Option<mpsc::SyncSender<Vec<Message>>>> = Mutex::new(None);
static RTT: AtomicU32 = AtomicU32::new(0);
static VAR: AtomicU32 = AtomicU32::new(0);
static HDR: Mutex<Option<[u8; 26]>> = Mutex::new(None);
struct Message {
    kind: u16,
    body: Vec<u8>,
    group: u8,
    delivery: u8,
}
struct Running {
    workers: Vec<JoinHandle<()>>,
}
impl Drop for Running {
    fn drop(&mut self) {
        STOP.store(true, Ordering::Release);
        OUT.lock().unwrap().take();
        for worker in self.workers.drain(..) {
            if worker.join().is_err() {
                eprintln!("stream worker panicked during cleanup");
            }
        }
        *HDR.lock().unwrap() = None;
        FEATURES.store(0, Ordering::Release);
        unsafe {
            ml_capture_clock_reset();
        }
        ACTIVE.store(false, Ordering::Release);
    }
}
pub(crate) fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}
pub(super) fn flags() -> u32 {
    FEATURES.load(Ordering::Acquire)
}
pub(super) fn interrupt() {
    STOP.store(true, Ordering::Release);
}
fn stopping() -> bool {
    STOP.load(Ordering::Acquire)
}
fn now() -> u64 {
    unsafe { wire::ml_frame_clock() }
}
fn failed(reason: &str) {
    if !STOP.swap(true, Ordering::AcqRel) {
        eprintln!("extended session stopped: {reason}");
        gamestream::ml_terminated(-1);
    }
}
pub(super) fn stop() {
    let old = LIVE.lock().unwrap().take();
    drop(old);
}
unsafe extern "C" {
    fn ml_capture_clock_reset();
}
pub(super) fn start(req: Start<'_>) -> Result<()> {
    if active() {
        return Err("a session already owns the transport".into());
    }
    STOP.store(false, Ordering::Release);
    ACTIVE.store(true, Ordering::Release);
    let mut live = Running {
        workers: Vec::new(),
    };
    RTT.store(0, Ordering::Relaxed);
    VAR.store(0, Ordering::Relaxed);
    unsafe {
        ml_capture_clock_reset();
    }
    gamestream::ml_stage(4, 0);
    let n = rtsp::negotiate(&req)?;
    FEATURES.store(n.features, Ordering::Release);
    gamestream::ml_stage(8, 0);
    let (tx, rx) = mpsc::sync_channel(256);
    let (ready, connected) = mpsc::sync_channel(1);
    let peer = SocketAddr::new(req.peer.ip(), n.control);
    let (token, capture, key) = (n.token, n.capture, req.key);
    live.workers.push(
        thread::Builder::new()
            .name("session-control".into())
            .spawn(move || {
                if let Err(e) = control::run(peer, token, key, capture, rx, ready) {
                    failed(&e.to_string());
                }
            })?,
    );
    connected
        .recv_timeout(Duration::from_secs(10))
        .map_err(|_| "control connection failed")?;
    *OUT.lock().unwrap() = Some(tx);
    gamestream::ml_stage(9, 0);
    media::start(&mut live, req, n)?;
    *LIVE.lock().unwrap() = Some(live);
    Ok(())
}
fn enqueue(batch: Vec<Message>) -> bool {
    !stopping()
        && OUT
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|tx| tx.try_send(batch).is_ok())
}
fn post(kind: u16, body: Vec<u8>, group: u8, delivery: u8) -> bool {
    enqueue(vec![Message {
        kind,
        body,
        group,
        delivery,
    }])
}
pub(super) fn refresh() {
    if post(0x302, vec![0; 2], 1, 1) {
        wire::m7_count(5, 1);
    }
}
pub(super) fn message(kind: u16, body: &[u8], group: u8, delivery: u8) -> bool {
    // wire::Session has already checked the live grant, exact size and direction.
    if !active()
        || body.len() > 65500
        || !matches!(group, 0 | 6..=15)
        || delivery > 2
        || matches!(kind,0..=2|0x100|0x109|0x10b|0x10e|0x200|0x201|0x204|0x206|0x301|0x302|0x307|0x350|0x5500..=0x5506|0x5601..=0x5603|0xffff)
    {
        return false;
    }
    post(kind, body.to_vec(), group, delivery)
}
#[cfg(linux_pyrowave)]
pub(crate) fn mastering() -> Option<crate::video::Mastering> {
    HDR.lock().ok()?.map(crate::video::Mastering::from_wire)
}

#[cfg(test)]
mod tests;
